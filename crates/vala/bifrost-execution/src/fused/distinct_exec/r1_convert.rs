//! Direct Round-1 pair-table deduplication and Stage-2 accumulator
//! conversion (`R2DenseSink` / `R2AccumulatorSink`) reading straight from the
//! deduplicated owner hash table without intermediate `Runs` copies.

use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use tokio_util::sync::CancellationToken;

use crate::engine::block_store::BlockStore;
use crate::engine::dense::{
    DenseAreaMeta, DenseIdentSubRequest, DenseOutcome, is_dense_identity_eligible,
    probe_dense_ident_sub,
};
use crate::engine::owner::{
    DENSE_SPAN_MAX, PartitionInput, SubState, dense_pays, fill_threshold, floor_pow2,
    table_cap_for, table_groups,
};
use crate::engine::probe::hash_fixed;
use crate::engine::region::{
    GRANT_FLOOR_BYTES, GroupKeyKind, OWNER_TABLE_CAP_DEFAULT, dense_area_bytes,
};
use crate::engine::t1::{
    BLOCK_HALVED_MIN, T1, T1_HDR_BYTES, T1PhasePlan, T1Plan, T1PushOutcome, T1State, t1_open_bytes,
    t1_request_bytes,
};
use crate::engine::topk::{CANCEL_POLL_INTERVAL, CancelFlag};
use crate::engine::{RecordDesc, SlotKind, copy_words, fold_record};
use crate::fused::memory::FusedReservation;
use crate::resources::memory::TrackedReservation;
use crate::storage::dictionary::key::{KeyHash, MAX_ROUTE_BITS, SUB_SPLIT_BITS};

use super::merge::{OwnerFoldStats, ResplitPartBatcher};
use super::plan::DistinctEngineLayout;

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
    slot_span: u32,
    total_bytes: usize,
    owner_rows: u64,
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
        let acc_bytes_usize = layout.fold.accumulator.words().checked_mul(8)?;
        let total_bytes = dense_area_bytes(slot_span, 0, acc_bytes_usize)?;
        let acc_bytes = u64::try_from(acc_bytes_usize).ok()?;
        let grant = u64::try_from(owner_dense_grant(owners, pool)).ok()?;
        if !dense_pays(u64::from(slot_span), acc_bytes, owner_rows, grant) {
            return None;
        }
        Some(Self {
            lo,
            span,
            slot_span,
            total_bytes,
            owner_rows,
        })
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
    r2_headroom: &'a mut Option<FusedReservation>,
    sink: &'a mut Option<R2StageSink>,
    stats: &'a mut OwnerFoldStats,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: &'a CancelFlag,
}

impl<P: PartitionInput> R1OwnerCtx<'_, P> {
    /// Clears the dirty prefix of `self.table` up to `need_words` and grows
    /// the slice if needed, updating `self.table_dirty_words`.
    fn prepare_table_words(&mut self, need_words: usize) {
        let dirty_prefix = need_words.min(self.table_dirty_words.min(self.table.len()));
        if dirty_prefix > 0 {
            self.table[..dirty_prefix].fill(0);
        }
        if self.table.len() < need_words {
            self.table.resize(need_words, 0);
        }
        self.table_dirty_words = self.table_dirty_words.max(need_words);
    }
}

/// Returns available pool headroom in bytes (`usize::MAX` if unbounded).
#[inline]
fn pool_available_bytes(pool: &Arc<dyn MemoryPool>) -> usize {
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()),
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    }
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
    sub: SubState,
    cap: usize,
) -> DataFusionResult<(bool, usize, usize)> {
    let pair_desc = &ctx.layout.fold.record;
    let rw = pair_desc.words();
    let need_words = cap * rw;
    ctx.prepare_table_words(need_words);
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

/// Probes one sub-partition through the shared [`probe_dense_ident_sub`]
/// owner, updating `ctx.sink`'s persistent [`DenseAreaMeta`] workspace in place
/// without clearing accumulators across fills, rereads, or splits.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, capacity below 2, missing
/// dense sink, input failure, float overflow, or 63-bit route exhaustion.
fn fold_r1_dense_ident_sub<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    sub: SubState,
    dense_records: &mut u64,
    max_active_ident_bytes: &mut usize,
) -> DataFusionResult<DenseOutcome> {
    ctx.cancel.check_boundary()?;
    let cap = table_cap_for(sub.groups, ctx.ident_fit)?;
    let need_words = cap * 2;
    ctx.prepare_table_words(need_words);

    let Some(R2StageSink::Dense(dense)) = ctx.sink.as_mut() else {
        return Err(DataFusionError::Internal(
            "dense identity fold missing active R2DenseSink".to_owned(),
        ));
    };
    DenseAreaMeta::set_ident(&mut dense.buf, true);
    let req = DenseIdentSubRequest {
        fold: &ctx.layout.fold,
        pbits: ctx.pbits,
        partition: sub.partition,
        depth: sub.depth,
        reread: sub.reread,
        sub: sub.sub,
        cap,
        full_at: fill_threshold(cap),
        cancel: ctx.cancel,
    };
    let (res, visit_res) = probe_dense_ident_sub(
        &req,
        &mut ctx.table[..need_words],
        &mut dense.buf,
        &dense.meta,
        dense_records,
        false,
        ctx.input,
    );
    *max_active_ident_bytes = (*max_active_ident_bytes).max(res.active_ident_bytes);
    visit_res?;
    if res.outcome == DenseOutcome::InvalidDomain {
        return Ok(DenseOutcome::InvalidDomain);
    }
    if !res.filled {
        return Ok(DenseOutcome::Ok);
    }
    ctx.stats.insert_failures += 1;
    if sub.should_reread() {
        return fold_r1_dense_ident_sub(
            ctx,
            sub.into_reread(),
            dense_records,
            max_active_ident_bytes,
        );
    }
    if sub.next_used_bits(ctx.pbits) > MAX_ROUTE_BITS {
        return Err(DataFusionError::ResourcesExhausted(
            "R1 dense-ident owner exhausted 63-bit route depth".to_owned(),
        ));
    }
    ctx.stats.sub_retries += 1;
    for branch in 0..8_u64 {
        if fold_r1_dense_ident_sub(
            ctx,
            sub.child(branch, res.observed_n),
            dense_records,
            max_active_ident_bytes,
        )? == DenseOutcome::InvalidDomain
        {
            return Ok(DenseOutcome::InvalidDomain);
        }
    }
    Ok(DenseOutcome::Ok)
}

/// Ordinary Round-1 pair-table deduplication + conversion for `sub`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, capacity below 2, input
/// failure, sink open/push failure, or 63-bit route exhaustion.
fn fold_r1_pair_sub_ordinary<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    sub: SubState,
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
        return fold_r1_pair_sub_ordinary(ctx, sub.into_reread());
    }
    if sub.next_used_bits(ctx.pbits) > MAX_ROUTE_BITS {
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

/// Ensures the persistent [`R2DenseSink`] is open for `spec`, returning
/// `Ok(true)` when active or `Ok(false)` if reservation headroom declined it.
///
/// # Errors
///
/// Returns [`DataFusionError`] if dense buffer allocation or header
/// initialization fails.
fn ensure_r1_dense_sink<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    spec: DenseDomainSpec,
) -> DataFusionResult<bool> {
    if matches!(ctx.sink, Some(R2StageSink::Dense(_))) {
        return Ok(true);
    }
    if ctx.dense_ident_disabled || matches!(ctx.sink, Some(R2StageSink::Ordinary(_))) {
        return Ok(false);
    }
    drop(ctx.r2_headroom.take());
    if let Some(dense) = R2DenseSink::try_open_with_spec(
        Arc::clone(ctx.layout),
        spec,
        ctx.r2_target,
        ctx.owners,
        ctx.pool,
    )? {
        *ctx.sink = Some(R2StageSink::Dense(dense));
        #[cfg(any(test, feature = "test-support"))]
        {
            ctx.stats.dense_r1_converted = true;
        }
        Ok(true)
    } else {
        ctx.dense_ident_disabled = true;
        Ok(false)
    }
}

/// Discards any tentative dense state and replays `parts[..=up_to]` through
/// the ordinary Round-1 route so no partial dense output is ever committed.
///
/// # Errors
///
/// Propagates cancellation, capacity, input, or sink errors from ordinary replay.
fn replay_invalid_domain_ordinary<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    parts: &[u32],
    up_to: usize,
    rec_bytes: usize,
) -> DataFusionResult<()> {
    // Discard affected dense state before replaying all prior
    // partitions through the ordinary route (zero partial commit).
    drop(ctx.sink.take());
    ctx.dense_ident_disabled = true;
    ctx.stats.groups_folded = 0;
    ctx.stats.records_folded = 0;
    for &replay_p in &parts[..=up_to] {
        let r_est = ctx.input.estimated_records(replay_p);
        if r_est == 0 {
            continue;
        }
        let r_root_g = table_groups(r_est, ctx.pbits, rec_bytes);
        fold_r1_pair_sub_ordinary(ctx, SubState::root(replay_p, r_est, r_root_g))?;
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
    let (store, stats, _) = fold_and_convert_owner_r1_measured(
        layout, r1_shape, input, parts, r2_target, pool, cancel,
    )?;
    Ok((store, stats))
}

/// Shared body of [`fold_and_convert_owner_r1`] that also returns the peak
/// active 2-word identity slice width observed by `probe_dense_ident_sub`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory exhaustion, overflow, or
/// route-depth saturation.
fn fold_and_convert_owner_r1_measured(
    layout: &Arc<DistinctEngineLayout>,
    r1_shape: (u8, usize),
    input: &impl PartitionInput,
    parts: &[u32],
    r2_target: (u8, usize),
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(Option<BlockStore>, OwnerFoldStats, usize)> {
    let (pbits, owners) = r1_shape;
    let mut total_assigned = 0_usize;
    let mut max_part = 0_usize;
    for &p in parts {
        let n = input.estimated_records(p);
        total_assigned = total_assigned.saturating_add(n);
        max_part = max_part.max(n);
    }
    if total_assigned == 0 {
        return Ok((None, OwnerFoldStats::default(), 0));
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

    let mut sink: Option<R2StageSink> = None;
    let mut stats = OwnerFoldStats {
        cap_bytes: table_bytes,
        scratch_reuses: u64::try_from(parts.len().saturating_sub(1)).unwrap_or(0),
        ..OwnerFoldStats::default()
    };

    let mut max_active_ident_bytes = 0_usize;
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
            r2_headroom: &mut r2_headroom,
            sink: &mut sink,
            stats: &mut stats,
            pool,
            cancel: &cancel_flag,
        };
        let mut dense_records = 0_u64;
        for (p_idx, &p) in parts.iter().enumerate() {
            let est = input.estimated_records(p);
            if est == 0 {
                continue;
            }
            let root_g = table_groups(est, pbits, rec_bytes);
            let sub = SubState::root(p, est, root_g);
            if let Some(spec) = ctx.dense_spec
                && ensure_r1_dense_sink(&mut ctx, spec)?
            {
                let outcome = fold_r1_dense_ident_sub(
                    &mut ctx,
                    sub,
                    &mut dense_records,
                    &mut max_active_ident_bytes,
                )?;
                if outcome == DenseOutcome::InvalidDomain {
                    replay_invalid_domain_ordinary(&mut ctx, parts, p_idx, rec_bytes)?;
                    continue;
                }
                if let Some(R2StageSink::Dense(dense)) = ctx.sink.as_mut() {
                    DenseAreaMeta::reset_partition_fills(&mut dense.buf);
                    ctx.stats.groups_folded = u64::from(DenseAreaMeta::groups(&dense.buf));
                    ctx.stats.records_folded = dense_records;
                }
                continue;
            }
            fold_r1_pair_sub_ordinary(&mut ctx, sub)?;
        }
    }

    drop(table);
    drop(table_res);
    drop(r2_headroom);
    let r2_store = match sink {
        Some(s) => Some(s.finish(&cancel_flag)?),
        None => None,
    };
    Ok((r2_store, stats, max_active_ident_bytes))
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

/// Observed-only dense accumulator sink backed by [`DenseAreaMeta`] and a
/// single [`FusedReservation`] charging `216 + 8 * ceil(S / 2) + 8 * S * A`.
struct R2DenseSink {
    layout: Arc<DistinctEngineLayout>,
    meta: DenseAreaMeta,
    r2_target: (u8, usize),
    owners: usize,
    pool: Arc<dyn MemoryPool>,
    buf: Vec<u64>,
    /// Charge for `buf`; declared last so `buf` drops before it releases on
    /// every exit, including `finish` and errors.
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
        Self::try_open_with_spec(Arc::clone(layout), spec, r2_target, owners, pool)
    }

    /// Opens a dense sink for an already-admitted [`DenseDomainSpec`],
    /// returning `Ok(None)` if pool headroom or reservation refuses it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if buffer allocation or header setup fails.
    fn try_open_with_spec(
        layout: Arc<DistinctEngineLayout>,
        spec: DenseDomainSpec,
        r2_target: (u8, usize),
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<Self>> {
        let avail = pool_available_bytes(pool);
        if avail / owners.max(1) < spec.total_bytes.saturating_add(64 << 10) {
            return Ok(None);
        }
        let acc_bytes =
            u64::try_from(layout.fold.accumulator.words().saturating_mul(8)).unwrap_or(u64::MAX);
        let grant = u64::try_from(owner_dense_grant(owners, pool)).unwrap_or(u64::MAX);
        if !dense_pays(u64::from(spec.slot_span), acc_bytes, spec.owner_rows, grant) {
            return Ok(None);
        }
        let mut res = FusedReservation::new("DistinctR2Dense", pool);
        if res.sync_exact(spec.total_bytes).is_err() {
            return Ok(None);
        }
        let total_words = spec.total_bytes / 8;
        let mut buf = Vec::new();
        buf.try_reserve_exact(total_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("R2 dense alloc failed: {e}"))
        })?;
        let actual_bytes = buf.capacity().saturating_mul(8);
        if actual_bytes > res.reserved() && res.sync_exact(actual_bytes).is_err() {
            return Ok(None);
        }
        buf.resize(total_words, 0);
        let meta = DenseAreaMeta::open_from_desc(&mut buf, spec.lo, spec.span, 0, &layout.fold)?;
        Ok(Some(Self {
            layout,
            meta,
            r2_target,
            owners,
            pool: Arc::clone(pool),
            buf,
            res,
        }))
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
        let n = DenseAreaMeta::groups(&self.buf) as usize;
        let start = self.meta.idx_words;
        let end = start + n * acc_rw;
        let est = u64::try_from(n.max(16)).unwrap_or(16);
        let mut ord = R2AccumulatorSink::try_open(
            Arc::clone(&self.layout),
            self.r2_target,
            est,
            self.owners,
            &self.pool,
        )?;
        ord.push_raw_accs(&self.buf[start..end], cancel)?;
        self.buf.clear();
        self.buf.shrink_to_fit();
        self.res.sync_exact(0)?;
        Ok(ord)
    }

    /// Consumes `self` into an ordinary sink via [`Self::drain_to_ordinary`].
    ///
    /// # Errors
    ///
    /// Propagates [`Self::drain_to_ordinary`] failures.
    #[cfg(test)]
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
    fn push_dedup_table_or_fallback(
        &mut self,
        table: &[u64],
        cap: usize,
        cancel: &CancelFlag,
    ) -> DataFusionResult<Option<R2AccumulatorSink>> {
        let pair_desc = &self.layout.fold.record;
        let pair_rw = pair_desc.words();
        let sentinel = pair_desc.sentinel();
        let mut miss_slot = None;

        for (slot_idx, pair) in table[..cap * pair_rw].chunks_exact(pair_rw).enumerate() {
            if slot_idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                cancel.check_hot(slot_idx)?;
            }
            if pair[sentinel] == 0 {
                continue;
            }
            if self
                .meta
                .note_pair(&mut self.buf, pair, &self.layout.fold, true)?
                == DenseOutcome::InvalidDomain
            {
                miss_slot = Some(slot_idx);
                break;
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
        let n = DenseAreaMeta::groups(&self.buf) as usize;
        let start = self.meta.idx_words;
        let end = start + n * acc_rw;
        let mut r2_store = BlockStore::new(
            r2_num_parts,
            acc_rw,
            TrackedReservation::new("DistinctR2Store", &self.pool),
        )?;
        let mut batcher =
            ResplitPartBatcher::try_new(r2_num_parts, acc_rw, "DistinctR2DenseBatch", &self.pool)?;
        let pbits = u32::from(r2_pbits);
        for (idx, acc) in self.buf[start..end].chunks_exact(acc_rw).enumerate() {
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
            phase.fit_backoff_floor(acc_desc, crate::engine::t1::T1_PHASE_MIN_BYTES);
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
    pub(in crate::fused::distinct_exec) struct CancelOnGrowthPool(
        /// Inner pool every reservation call delegates to.
        pub(in crate::fused::distinct_exec) Arc<dyn MemoryPool>,
        /// Query token cancelled on the consumer's first growth.
        pub(in crate::fused::distinct_exec) tokio_util::sync::CancellationToken,
        /// Consumer name whose growth trips the token.
        pub(in crate::fused::distinct_exec) &'static str,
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
            crate::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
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
        phase.fit_backoff_floor(&desc, crate::engine::t1::T1_PHASE_MIN_BYTES);
        let admitted = phase.admit_open_bytes(&desc, 33_696).expect("admits 33688");
        assert_eq!(admitted, 33_688);
    }

    /// Memory pool wrapper recording per-consumer growth calls and optionally
    /// refusing the first growth of one named consumer after admission.
    #[derive(Debug)]
    struct RecordingPool {
        inner: Arc<dyn MemoryPool>,
        grows: std::sync::Mutex<Vec<(String, usize)>>,
        refuse_consumer: Option<&'static str>,
        refused_attempts: std::sync::atomic::AtomicUsize,
    }

    impl RecordingPool {
        /// Creates a recording pool with a finite `limit` in bytes.
        fn new(limit: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(GreedyMemoryPool::new(limit)),
                grows: std::sync::Mutex::new(Vec::new()),
                refuse_consumer: None,
                refused_attempts: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        /// Creates a recording pool that refuses `try_grow` for `consumer`.
        fn refusing(limit: usize, consumer: &'static str) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(GreedyMemoryPool::new(limit)),
                grows: std::sync::Mutex::new(Vec::new()),
                refuse_consumer: Some(consumer),
                refused_attempts: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        /// Returns the recorded successful growth sizes for `consumer`.
        fn grows_for(&self, consumer: &str) -> Vec<usize> {
            self.grows
                .lock()
                .expect("lock")
                .iter()
                .filter(|(c, _)| *c == consumer)
                .map(|(_, n)| *n)
                .collect()
        }
    }

    impl std::fmt::Display for RecordingPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "RecordingPool({})", self.inner)
        }
    }

    impl MemoryPool for RecordingPool {
        fn name(&self) -> &'static str {
            "RecordingPool"
        }
        fn grow(&self, r: &MemoryReservation, n: usize) {
            self.grows
                .lock()
                .expect("lock")
                .push((r.consumer().name().to_owned(), n));
            self.inner.grow(r, n);
        }
        fn shrink(&self, r: &MemoryReservation, n: usize) {
            self.inner.shrink(r, n);
        }
        fn try_grow(&self, r: &MemoryReservation, n: usize) -> datafusion::error::Result<()> {
            if self.refuse_consumer == Some(r.consumer().name()) {
                self.refused_attempts
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(datafusion::error::DataFusionError::ResourcesExhausted(
                    format!("injected refusal for {}", r.consumer().name()),
                ));
            }
            self.inner.try_grow(r, n)?;
            self.grows
                .lock()
                .expect("lock")
                .push((r.consumer().name().to_owned(), n));
            Ok(())
        }
        fn reserved(&self) -> usize {
            self.inner.reserved()
        }
        fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
            self.inner.memory_limit()
        }
    }

    /// Lazy multi-block [`PartitionInput`] streaming `total_rows` true 2-word
    /// non-null pairs in fixed-size blocks without buffering the dataset.
    struct StreamingPlainInput {
        /// Total number of pair records streamed across all blocks.
        total_rows: usize,
        /// Number of records emitted per delivered block slice.
        block_rows: usize,
        /// Number of distinct groups `[0, span)`.
        span: u64,
        /// Distinct argument values cycled within each group.
        distinct_per_group: u64,
    }

    impl super::PartitionInput for StreamingPlainInput {
        /// Returns `self.total_rows` as the partition record estimate.
        fn estimated_records(&self, _: u32) -> usize {
            self.total_rows
        }

        /// Streams generated 3-word `[group, arg, sentinel]` records in chunks
        /// of `self.block_rows` until `self.total_rows` or `Break(())`.
        ///
        /// # Errors
        ///
        /// Propagates any error returned by `visitor`.
        fn visit_partition(
            &self,
            _: u32,
            visitor: &mut dyn FnMut(&[u64]) -> datafusion::error::Result<std::ops::ControlFlow<()>>,
        ) -> datafusion::error::Result<()> {
            let mut buf = Vec::with_capacity(self.block_rows * 3);
            let mut emitted = 0_usize;
            while emitted < self.total_rows {
                let take = (self.total_rows - emitted).min(self.block_rows);
                buf.clear();
                for j in 0..take {
                    let idx = (emitted + j) as u64;
                    let grp = idx % self.span;
                    let arg = (idx / self.span) % self.distinct_per_group;
                    buf.extend_from_slice(&[grp, arg, 1]);
                }
                if visitor(&buf)?.is_break() {
                    break;
                }
                emitted += take;
            }
            Ok(())
        }
    }

    /// Builds a plain non-null 2-word grouped distinct layout (2 key words,
    /// 3 record words, no flags word, 3 accumulator words).
    fn build_plain_2word_layout(
        dense_domain: Option<(i64, u32)>,
        colocated: bool,
    ) -> Arc<super::super::plan::DistinctEngineLayout> {
        use super::super::plan::{DistinctEngineLayout, KeyNullability};
        use super::super::spec::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
        use crate::fused::spec::AggregateOutputMode;
        use arrow::datatypes::DataType;
        let spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Int32)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                val_kind: DistinctValKind::I64,
                data_type: DataType::Int64,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        Arc::new(
            DistinctEngineLayout::try_new_with_nullability(
                &spec,
                None,
                (colocated, false),
                KeyNullability::ProvenNonNull,
            )
            .expect("plain non-null layout")
            .with_domain_hints(Some(32), dense_domain),
        )
    }

    /// Decodes rider-free plain 2-word accumulators `[group, sentinel, count]`.
    fn decode_plain_r2_accs(
        layout: &super::super::plan::DistinctEngineLayout,
        store: &super::BlockStore,
        parts: usize,
    ) -> std::collections::BTreeMap<i64, u64> {
        use crate::engine::owner::PartitionInput as _;
        let rw = layout.fold.accumulator.words();
        let mut out = std::collections::BTreeMap::new();
        for p in 0..parts {
            let _ = store.visit_partition(u32::try_from(p).unwrap_or(0), &mut |blk| {
                for acc in blk.chunks_exact(rw) {
                    let g = i64::from_ne_bytes(acc[0].to_ne_bytes());
                    *out.entry(g).or_insert(0) += acc[rw - 1];
                }
                Ok(std::ops::ControlFlow::Continue(()))
            });
        }
        out
    }

    /// Reference map accumulating `(distinct_uids, sum, count_star, avg_sum, avg_count)` per group.
    type RiderRefMap = std::collections::HashMap<
        Option<i64>,
        (std::collections::HashSet<i64>, i64, i64, f64, u64),
    >;

    /// Expected decoded accumulator tuple map matching `decode_r2_rider_accs`.
    type RiderOutMap = std::collections::HashMap<Option<i64>, (i64, i64, i64, f64, u64)>;

    /// Asserts true 2-word non-null identity layout, 128-byte ring size, exact
    /// active vs retained governor charges, duplicate suppression, and genuine
    /// 2-word hash-collision handling.
    fn assert_plain_dense_accounting_and_collision(cancel: &tokio_util::sync::CancellationToken) {
        use std::collections::BTreeMap;

        assert_eq!(
            core::mem::size_of::<crate::engine::dense::DenseIdentRing>(),
            128
        );
        let plain = build_plain_2word_layout(Some((0, 16)), false);
        let distinct = plain.fold.distinct.as_ref().expect("distinct");
        assert_eq!(plain.fold.record.key_words, 2);
        assert_eq!(plain.fold.record.words(), 3);
        assert_eq!(distinct.flags_word, None);
        assert_eq!(plain.fold.accumulator.key_words, 1);
        assert_eq!(plain.fold.accumulator.words(), 3);
        assert!(!plain.has_group_flags);
        assert!(super::is_dense_identity_eligible(
            &plain.fold.record,
            &plain.fold.accumulator,
            distinct,
        ));
        let mut p_in = crate::engine::owner::InMemoryPartitionInput::new(plain.fold.record.words());
        let mut blk = Vec::new();
        let home_a = super::hash_fixed::<2>(&[1, 10]).home(6, 2);
        let mut arg_b = 11_u64;
        while super::hash_fixed::<2>(&[1, arg_b]).home(6, 2) != home_a {
            arg_b += 1;
        }
        for &(g, u) in &[
            (0_u64, 1_u64),
            (1, 10),
            (1, arg_b),
            (1, 10),
            (1, arg_b),
            (15, 999),
        ] {
            blk.extend_from_slice(&[g, u, 1]);
        }
        p_in.push_block(0, blk);
        let rec_pool = RecordingPool::new(16 << 20);
        let pool: Arc<dyn MemoryPool> = rec_pool.clone();
        let (store, stats, active_ident_bytes) = super::fold_and_convert_owner_r1_measured(
            &plain,
            (2, 1),
            &p_in,
            &[0],
            (3, 8),
            &pool,
            cancel,
        )
        .expect("plain dense");
        assert!(stats.dense_r1_converted);
        let expected_dense_bytes = 216 + 8 * 16_usize.div_ceil(2) + 8 * 16 * 3;
        assert_eq!(expected_dense_bytes, 664);
        assert_eq!(
            rec_pool.grows_for("DistinctR2Dense"),
            vec![expected_dense_bytes]
        );
        // Active identity slice at cap=64 is 16*64=1024 B, served inside the
        // single retained 3-word pair backing allocation (64*24=1536 B).
        assert_eq!(active_ident_bytes, 16 * 64);
        assert_eq!(stats.cap_bytes, 64 * 24);
        assert_eq!(rec_pool.grows_for("DistinctR1PairTable"), vec![64 * 24]);
        assert!(stats.cap_bytes > active_ident_bytes);
        assert_eq!(
            decode_plain_r2_accs(&plain, store.as_ref().expect("store"), 8),
            BTreeMap::from([(0, 1), (1, 2), (15, 1)]),
            "duplicates must not increment distinct count and collisions must both count"
        );
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    /// Asserts that `groups < est` performs exactly one same-depth reread even
    /// when grant clamping leaves root and reread table capacities equal.
    fn assert_grant_clamped_reread_fires_once(cancel: &tokio_util::sync::CancellationToken) {
        use std::cell::Cell;
        use std::collections::BTreeMap;

        let plain = build_plain_2word_layout(Some((0, 16)), false);
        let mut raw = crate::engine::owner::InMemoryPartitionInput::new(3);
        let mut blk = Vec::with_capacity(8_000 * 3);
        for grp in 0..16_u64 {
            for arg in 0..500_u64 {
                blk.extend_from_slice(&[grp, arg, 1]);
            }
        }
        raw.push_block(0, blk);
        let visits = Cell::new(0_usize);
        let est_in = crate::engine::owner::recovery_tests::FixedEst {
            inner: &raw,
            est: Some(60_000),
            visits: Some(&visits),
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 << 10));
        let retries_before =
            crate::engine::owner::TABLE_RETRIES.load(std::sync::atomic::Ordering::Relaxed);
        let (store, stats) =
            super::fold_and_convert_owner_r1(&plain, (2, 2), &est_in, &[0], (3, 8), &pool, cancel)
                .expect("clamped reread");
        let retries_after =
            crate::engine::owner::TABLE_RETRIES.load(std::sync::atomic::Ordering::Relaxed);
        assert!(stats.dense_r1_converted);
        assert!(retries_after > retries_before);
        // 1 root + 1 same-depth reread + 8 child branches = 10 visits.
        assert_eq!(
            (visits.get(), stats.insert_failures, stats.sub_retries),
            (10, 2, 1)
        );
        let got = decode_plain_r2_accs(&plain, store.as_ref().expect("store"), 8);
        let exp: BTreeMap<i64, u64> = (0..16_i64).map(|g| (g, 500)).collect();
        assert_eq!(got, exp);
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    /// Streams 100,000,000 true 2-word non-null pairs lazily across multi-block
    /// chunks under a constrained grant that forces real subdivision/replay,
    /// verifying retries, exact R2 counts, folded count, and zero leaked memory.
    fn assert_streaming_2word_scale(cancel: &tokio_util::sync::CancellationToken) {
        use std::collections::BTreeMap;
        let plain = build_plain_2word_layout(Some((0, 64)), false);
        let input = StreamingPlainInput {
            total_rows: 100_000_000,
            block_rows: 65_536,
            span: 64,
            distinct_per_group: 128,
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 << 10));
        let (store, stats) =
            super::fold_and_convert_owner_r1(&plain, (2, 2), &input, &[0], (3, 8), &pool, cancel)
                .expect("streaming scale");
        assert!(stats.dense_r1_converted);
        assert!(
            stats.insert_failures >= 1,
            "expected constrained-grant fill"
        );
        assert!(stats.sub_retries >= 1, "expected constrained-grant split");
        assert_eq!(stats.records_folded, 100_000_000);
        let got = decode_plain_r2_accs(&plain, store.as_ref().expect("store"), 8);
        let exp: BTreeMap<i64, u64> = (0..64_i64).map(|g| (g, 128)).collect();
        assert_eq!(got, exp);
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    /// Finds two nonzero groups whose `route_hash.sub(2, 1)` values differ.
    fn find_sibling_groups() -> [i32; 2] {
        use super::KeyHash;
        let mut sibling_g = [0_i32; 2];
        let mut found = [false; 2];
        for g in 1_i32..16 {
            let b = usize::from(KeyHash::word(i64::from(g).cast_unsigned()).sub(2, 1) != 0);
            if !found[b] {
                sibling_g[b] = g;
                found[b] = true;
            }
        }
        assert!(found[0] && found[1]);
        sibling_g
    }

    /// Appends one rider row to `buf` and updates the reference accumulator map.
    fn push_rider_ref_row(
        layout: &super::super::plan::DistinctEngineLayout,
        buf: &mut Vec<u64>,
        expected: &mut RiderRefMap,
        row: (Option<i32>, Option<i64>, Option<i64>, Option<i16>),
    ) {
        let (grp, uid_opt, sum_opt, avg_opt) = row;
        buf.extend_from_slice(&encode_r1_rider_pair(
            layout, grp, uid_opt, sum_opt, avg_opt,
        ));
        let entry = expected.entry(grp.map(i64::from)).or_default();
        if let Some(uid) = uid_opt {
            entry.0.insert(uid);
        }
        if let Some(sv) = sum_opt {
            entry.1 += sv;
        }
        entry.2 += 1;
        if let Some(av) = avg_opt {
            entry.3 += f64::from(av);
            entry.4 += 1;
        }
    }

    /// Builds a 3-block partition 0 plus partition 1 fixture exercising deep
    /// split replay, mixed route-prefix siblings, null groups/args, and
    /// duplicate rider rows across fill boundaries.
    fn build_deep_split_fixture(
        layout: &super::super::plan::DistinctEngineLayout,
        sibling_g: [i32; 2],
    ) -> (crate::engine::owner::InMemoryPartitionInput, RiderOutMap) {
        let mut raw = crate::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
        let mut expected = RiderRefMap::new();
        let (mut b0, mut b1, mut b2) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..4_500_i64 {
            let g = if i % 41 == 0 {
                None
            } else if i % 7 == 0 {
                Some(0)
            } else if i % 3 == 0 {
                Some(sibling_g[1])
            } else {
                Some(i32::try_from(i % 16).expect("i32"))
            };
            let u = if i % 17 == 0 { None } else { Some(i % 24) };
            let s = Some((i % 13) + 1);
            let a = (i % 11 != 0).then_some(i16::try_from((i % 9) + 1).expect("i16"));
            let dst = if i < 1_500 {
                &mut b0
            } else if i < 3_000 {
                &mut b1
            } else {
                &mut b2
            };
            push_rider_ref_row(layout, dst, &mut expected, (g, u, s, a));
        }
        raw.push_block(0, b0);
        raw.push_block(0, b1);
        raw.push_block(0, b2);
        let mut p1_blk = Vec::new();
        for i in 0..200_i64 {
            let g = if i % 10 == 0 {
                None
            } else {
                Some(i32::try_from(i % 16).expect("i32"))
            };
            let u = (i % 13 != 0).then_some(10_000 + (i % 20));
            push_rider_ref_row(layout, &mut p1_blk, &mut expected, (g, u, Some(5), Some(7)));
        }
        raw.push_block(1, p1_blk);
        let exp_out = expected
            .into_iter()
            .map(|(k, (s, sum_v, cs, av_s, av_c))| {
                (
                    k,
                    (i64::try_from(s.len()).expect("len"), sum_v, cs, av_s, av_c),
                )
            })
            .collect();
        (raw, exp_out)
    }

    /// Asserts direct prefix-vs-full-key routing (`route_words == 1 < key_words == 3`)
    /// through `probe_dense_ident_sub`.
    fn assert_prefix_vs_full_key_routing(
        layout: &super::super::plan::DistinctEngineLayout,
        sibling_g: [i32; 2],
        cancel: &tokio_util::sync::CancellationToken,
    ) {
        use super::KeyHash;
        let (target_g, other_g) = (sibling_g[0], sibling_g[1]);
        let target_sub = KeyHash::word(i64::from(target_g).cast_unsigned()).sub(2, 1);
        assert_ne!(
            KeyHash::word(i64::from(other_g).cast_unsigned()).sub(2, 1),
            target_sub
        );
        let mut keep_u = 1_i64;
        while super::hash_fixed::<3>(&[
            i64::from(target_g).cast_unsigned(),
            keep_u.cast_unsigned(),
            0,
        ])
        .sub(2, 1)
            == target_sub
        {
            keep_u += 1;
        }
        let mut drop_u = 1_i64;
        while super::hash_fixed::<3>(&[
            i64::from(other_g).cast_unsigned(),
            drop_u.cast_unsigned(),
            0,
        ])
        .sub(2, 1)
            != target_sub
        {
            drop_u += 1;
        }
        let mut pfx_in =
            crate::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
        let mut pfx_blk = Vec::new();
        pfx_blk.extend_from_slice(&encode_r1_rider_pair(
            layout,
            Some(target_g),
            Some(keep_u),
            Some(42),
            Some(7),
        ));
        pfx_blk.extend_from_slice(&encode_r1_rider_pair(
            layout,
            Some(other_g),
            Some(drop_u),
            Some(99),
            Some(9),
        ));
        pfx_in.push_block(0, pfx_blk);
        let area_words =
            crate::engine::region::dense_area_bytes(17, 0, layout.fold.accumulator.words() * 8)
                .expect("area")
                / 8;
        let mut dense_buf = vec![0_u64; area_words];
        let meta = super::DenseAreaMeta::open_from_desc(&mut dense_buf, 0, 16, 0, &layout.fold)
            .expect("open meta");
        let mut ident_table = vec![0_u64; 64 * 2];
        let mut recs = 0_u64;
        let cf = super::CancelFlag::new(cancel.clone());
        let req = super::DenseIdentSubRequest {
            fold: &layout.fold,
            pbits: 2,
            partition: 0,
            depth: 1,
            reread: 0,
            sub: target_sub,
            cap: 64,
            full_at: 56,
            cancel: &cf,
        };
        let (res, visit_res) = super::probe_dense_ident_sub(
            &req,
            &mut ident_table,
            &mut dense_buf,
            &meta,
            &mut recs,
            false,
            &pfx_in,
        );
        visit_res.expect("prefix probe");
        assert_eq!(res.outcome, super::DenseOutcome::Ok);
        assert_eq!(
            (recs, super::DenseAreaMeta::groups(&dense_buf)),
            (1, 1),
            "subdivision must filter by route prefix, not full key"
        );
        let acc_g = i64::from_ne_bytes(dense_buf[meta.idx_words].to_ne_bytes());
        assert_eq!(acc_g, i64::from(target_g));
    }

    /// Asserts invalid-domain discard-before-replay, sparse-domain decline,
    /// observed `DistinctR2Dense` reservation refusal after admission, and
    /// cancellation release.
    fn assert_fallback_and_cancel_paths(
        layout: &Arc<super::super::plan::DistinctEngineLayout>,
        raw: &crate::engine::owner::InMemoryPartitionInput,
        pool2: &Arc<dyn MemoryPool>,
        cancel: &tokio_util::sync::CancellationToken,
    ) {
        use super::super::tests::{
            build_r1_rider_pair_layout_with_colocation, decode_r2_rider_accs,
        };
        use super::fold_and_convert_owner_r1;
        use std::collections::BTreeMap;

        // Invalid-domain discard-before-replay (zero partial commit).
        let mut bad_in =
            crate::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
        bad_in.push_block(
            0,
            encode_r1_rider_pair(layout, Some(2), Some(10), Some(11), Some(3)),
        );
        bad_in.push_block(
            1,
            encode_r1_rider_pair(layout, Some(2), Some(20), Some(22), Some(4)),
        );
        bad_in.push_block(
            1,
            encode_r1_rider_pair(layout, Some(2), Some(20), Some(5), Some(2)),
        );
        bad_in.push_block(
            1,
            encode_r1_rider_pair(layout, Some(77), Some(30), Some(9), Some(6)),
        );
        let (store_bad, _) =
            fold_and_convert_owner_r1(layout, (2, 1), &bad_in, &[0, 1], (3, 8), pool2, cancel)
                .expect("invalid domain replay");
        let got_bad = decode_r2_rider_accs(layout, store_bad.as_ref().expect("store_bad"), 8);
        assert_eq!(got_bad.get(&Some(2)), Some(&(2, 38, 3, 9.0, 3)));
        assert_eq!(got_bad.get(&Some(77)), Some(&(1, 9, 1, 6.0, 1)));
        drop(store_bad);
        assert_eq!(pool2.reserved(), 0);

        // Sparse domain declines dense cleanly.
        let sparse = build_plain_2word_layout(Some((0, 1_000_000)), false);
        let mut sp_in =
            crate::engine::owner::InMemoryPartitionInput::new(sparse.fold.record.words());
        sp_in.push_block(0, vec![0, 1, 1, 999_999, 2, 1]);
        let (store_sp, stats_sp) =
            fold_and_convert_owner_r1(&sparse, (2, 1), &sp_in, &[0], (3, 8), pool2, cancel)
                .expect("sparse");
        assert!(!stats_sp.dense_r1_converted);
        assert_eq!(
            decode_plain_r2_accs(&sparse, store_sp.as_ref().expect("sp"), 8),
            BTreeMap::from([(0, 1), (999_999, 1)])
        );
        drop(store_sp);
        assert_eq!(pool2.reserved(), 0);

        // Observed `DistinctR2Dense` reservation refusal AFTER admission falls
        // back cleanly to the ordinary route with zero retained bytes.
        let refusing = RecordingPool::refusing(16 << 20, "DistinctR2Dense");
        let refuse_pool: Arc<dyn MemoryPool> = refusing.clone();
        let small_dom = build_r1_rider_pair_layout_with_colocation(Some((0, 16)), true);
        let mut rf_in =
            crate::engine::owner::InMemoryPartitionInput::new(small_dom.fold.record.words());
        for i in 0..16_i32 {
            rf_in.push_block(
                0,
                encode_r1_rider_pair(&small_dom, Some(i), Some(i64::from(i)), Some(3), Some(5)),
            );
        }
        let (store_rf, stats_rf) = fold_and_convert_owner_r1(
            &small_dom,
            (2, 1),
            &rf_in,
            &[0],
            (3, 8),
            &refuse_pool,
            cancel,
        )
        .expect("refused dense fallback");
        assert!(
            refusing
                .refused_attempts
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1,
            "expected actual DistinctR2Dense reservation refusal after admission"
        );
        assert!(!stats_rf.dense_r1_converted);
        let got_rf = decode_r2_rider_accs(&small_dom, store_rf.as_ref().expect("rf"), 8);
        let exp_rf: std::collections::HashMap<Option<i64>, (i64, i64, i64, f64, u64)> =
            (0..16_i64).map(|g| (Some(g), (1, 3, 1, 5.0, 1))).collect();
        assert_eq!(got_rf, exp_rf);
        drop(store_rf);
        assert_eq!(refuse_pool.reserved(), 0);

        // Cancellation returns query cancelled and releases all reservations.
        let pre_cancel = tokio_util::sync::CancellationToken::new();
        pre_cancel.cancel();
        let Err(err) =
            fold_and_convert_owner_r1(layout, (2, 1), raw, &[0], (3, 8), pool2, &pre_cancel)
        else {
            panic!("cancelled dense fold must fail");
        };
        assert!(err.to_string().contains("query cancelled"), "{err}");
        assert_eq!(pool2.reserved(), 0);
    }

    /// Exercises `fold_and_convert_owner_r1` through the single shared
    /// `DenseAreaMeta` + 16-entry full-key hash ring owner across true 2-word
    /// non-null and 3-word nullable layouts, governor byte accounting,
    /// grant-clamped same-depth reread, streaming 100M-row scale,
    /// mixed-sibling multi-depth fill/split replay, prefix-vs-full-key routing,
    /// forced hash collisions, null groups/args, fill-depth separation,
    /// multi-partition accumulator survival, sparse/invalid domain fallback,
    /// observed reservation refusal, and cancellation.
    #[test]
    fn distinct_identity_owner_split_replay_100m() {
        use super::super::tests::{
            build_r1_rider_pair_layout_with_colocation, decode_r2_rider_accs,
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        assert_plain_dense_accounting_and_collision(&cancel);
        assert_grant_clamped_reread_fires_once(&cancel);
        assert_streaming_2word_scale(&cancel);

        let layout = build_r1_rider_pair_layout_with_colocation(Some((0, 16)), true);
        assert_eq!(layout.fold.record.route_words, 1);
        assert_eq!(layout.fold.record.key_words, 3);
        let sibling_g = find_sibling_groups();
        let (raw, exp2) = build_deep_split_fixture(&layout, sibling_g);

        let est_in = crate::engine::owner::recovery_tests::FixedEst {
            inner: &raw,
            est: Some(32),
            visits: None,
        };
        let pool2: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let (store2, stats2) = super::fold_and_convert_owner_r1(
            &layout,
            (2, 1),
            &est_in,
            &[0, 1],
            (3, 8),
            &pool2,
            &cancel,
        )
        .expect("deep split replay");
        assert!(stats2.dense_r1_converted);
        assert!(stats2.sub_retries >= 1);
        assert!(stats2.insert_failures >= 2);
        let got2 = decode_r2_rider_accs(&layout, store2.as_ref().expect("store2"), 8);
        let total_cs: i64 = got2.values().map(|v| v.2).sum();
        assert_eq!((stats2.records_folded, total_cs), (4_700, 4_700));
        assert_eq!(got2, exp2);
        drop(store2);
        assert_eq!(pool2.reserved(), 0);

        assert_prefix_vs_full_key_routing(&layout, sibling_g, &cancel);

        // Distinct fill-depth slots (`fills[0..3]`) must never alias across depths.
        let mut hdr = vec![0_u64; 32];
        super::DenseAreaMeta::advance_stream(&mut hdr, 0, 200, Some(100));
        super::DenseAreaMeta::advance_stream(&mut hdr, 1, 400, Some(300));
        super::DenseAreaMeta::advance_stream(&mut hdr, 2, 600, Some(500));
        assert_eq!(super::DenseAreaMeta::quiet_records(&hdr, 1, 0), 100);
        assert_eq!(super::DenseAreaMeta::quiet_records(&hdr, 1, 1), 300);
        assert_eq!(super::DenseAreaMeta::quiet_records(&hdr, 2, 0), 300);
        assert_eq!(super::DenseAreaMeta::quiet_records(&hdr, 2, 1), 500);
        super::DenseAreaMeta::reset_partition_fills(&mut hdr);
        assert_eq!(super::DenseAreaMeta::quiet_records(&hdr, 2, 1), 0);

        assert_fallback_and_cancel_paths(&layout, &raw, &pool2, &cancel);
    }
}
