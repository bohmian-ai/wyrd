//! Locked-group worker ingestion state for the unordered `LIMIT K` semi-join
//! fast path.

use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;

use super::super::agg_state::{AccSlot, AggKind};
use super::super::german_str::{StrStore, mix_u128};
use super::super::key_layout::KeyLayout;
use super::super::memory::TrackedReservation;
use super::super::unordered_limit::{LockedFixedPlusStrTable, LockedFixedTable, LockedKeys};
use super::super::vector::{DecodedSegment, WorkerScratch, read_str_col_row, resolve_str_segment};
use super::SegmentScratchBufs;

/// Worker-local aggregation state for the locked-keys unordered-LIMIT fast path
/// (`K` fixed group slots indexed `0..K`).
pub(crate) struct LockedAggState {
    /// Shared immutable locked keys broadcast from the pilot.
    locked: Arc<LockedKeys>,
    /// Key layout matching [`Self::locked`].
    layout: KeyLayout,
    /// Flat row-major accumulator slots (`K * num_aggs`).
    accs: Vec<AccSlot>,
    /// Per-slot presence flag (`true` if at least 1 row matched this locked key).
    seen: Vec<bool>,
}

impl LockedAggState {
    /// Charges both fixed buffers to this worker before allocating either.
    /// The reservation follows the state through ingest and the final fold.
    ///
    /// # Errors
    /// Returns resource exhaustion if the slot count overflows or the grant is full.
    pub(crate) fn new(
        locked: Arc<LockedKeys>,
        layout: &KeyLayout,
        aggs: &[AggKind],
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<Self> {
        let k = locked.len();
        let slots = k.saturating_mul(aggs.len());
        let bytes = slots
            .checked_mul(size_of::<AccSlot>())
            .and_then(|accs| accs.checked_add(k))
            .filter(|&n| isize::try_from(n).is_ok())
            .ok_or_else(|| {
                datafusion::error::DataFusionError::ResourcesExhausted(
                    "Locked aggregate buffers exceed addressable memory".into(),
                )
            })?;
        tracked.try_grow_to(bytes)?;
        let mut accs = Vec::with_capacity(slots);
        for _ in 0..k {
            for a in aggs {
                accs.push(AccSlot::init(a));
            }
        }
        Ok(Self {
            locked,
            layout: layout.clone(),
            accs,
            seen: vec![false; k],
        })
    }

    /// Estimates heap bytes retained by this locked worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.accs.capacity() * size_of::<AccSlot>() + self.seen.capacity()
    }

    /// Consumes this worker state and returns its `(accs, seen)` buffers for
    /// cross-worker merging.
    pub(crate) fn into_parts(self) -> (Vec<AccSlot>, Vec<bool>) {
        (self.accs, self.seen)
    }

    /// Ingests one [`DecodedSegment`] by probing `self.locked` and updating only
    /// matched locked-key slots.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if key packing, string
    /// resolution, or aggregate input decoding fails.
    pub(crate) fn ingest_segment(
        &mut self,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        if matches!(self.locked.as_ref(), LockedKeys::Empty) {
            return Ok(());
        }
        let locked = Arc::clone(&self.locked);
        match (locked.as_ref(), &self.layout) {
            (LockedKeys::Empty, _) => {}
            (LockedKeys::U32(tbl), KeyLayout::FixedU32(schema)) => {
                let has_nulls = schema.pack_segment_u128_with_nulls(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                    &mut bufs.key_valid_buf,
                )?;
                self.probe_u32_keys(tbl, has_nulls, aggs, seg, scratch, bufs)?;
            }
            (LockedKeys::U64(tbl), KeyLayout::FixedU64(schema)) => {
                let has_nulls = schema.pack_segment_u128_with_nulls(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                    &mut bufs.key_valid_buf,
                )?;
                self.probe_u64_keys(tbl, has_nulls, aggs, seg, scratch, bufs)?;
            }
            (LockedKeys::U128(tbl), KeyLayout::FixedU128(schema)) => {
                schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
                for (r, &k) in bufs.fixed_keys.iter().enumerate() {
                    if let Some(slot) = tbl.lookup(k) {
                        self.update_slot(slot, aggs, seg, r, scratch)?;
                    }
                }
            }
            (LockedKeys::Str(tbl), KeyLayout::GermanStr(schema)) => {
                resolve_str_segment(
                    &seg.columns[schema.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                for (r, &(gs, h)) in bufs.str_keys.iter().enumerate() {
                    let found = {
                        let wstore =
                            StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                        tbl.lookup(h, gs, &wstore, &mut bufs.fp_scratch)?
                    };
                    if let Some(slot) = found {
                        self.update_slot(slot, aggs, seg, r, scratch)?;
                    }
                }
            }
            (LockedKeys::FixedPlusStr(tbl), KeyLayout::FixedPlusStr(schema)) => {
                let str_proj_col = schema.str_col.proj_col;
                schema.fixed_schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
                self.probe_fixed_plus_str_keys(tbl, str_proj_col, aggs, seg, scratch, bufs)?;
            }
            _ => unreachable!("mismatched LockedKeys and KeyLayout"),
        }
        Ok(())
    }

    /// Probes packed `u32` fixed keys in `bufs.fixed_keys` against `tbl` and
    /// updates matched accumulator slots.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if reading an aggregate
    /// column value fails.
    fn probe_u32_keys(
        &mut self,
        tbl: &LockedFixedTable<u32>,
        has_nulls: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        bufs: &SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        if has_nulls {
            for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                let found = if bufs.key_valid_buf[r] != 0 {
                    let k = u32::try_from(w).expect("FixedU32 fits in u32");
                    tbl.lookup(k)
                } else {
                    tbl.null_slot
                };
                if let Some(slot) = found {
                    self.update_slot(slot, aggs, seg, r, scratch)?;
                }
            }
        } else {
            for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                let k = u32::try_from(w).expect("FixedU32 fits in u32");
                if let Some(slot) = tbl.lookup(k) {
                    self.update_slot(slot, aggs, seg, r, scratch)?;
                }
            }
        }
        Ok(())
    }

    /// Probes packed `u64` fixed keys in `bufs.fixed_keys` against `tbl` and
    /// updates matched accumulator slots.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if reading an aggregate
    /// column value fails.
    fn probe_u64_keys(
        &mut self,
        tbl: &LockedFixedTable<u64>,
        has_nulls: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        bufs: &SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        if has_nulls {
            for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                let found = if bufs.key_valid_buf[r] != 0 {
                    let k = u64::try_from(w).expect("FixedU64 fits in u64");
                    tbl.lookup(k)
                } else {
                    tbl.null_slot
                };
                if let Some(slot) = found {
                    self.update_slot(slot, aggs, seg, r, scratch)?;
                }
            }
        } else {
            for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                let k = u64::try_from(w).expect("FixedU64 fits in u64");
                if let Some(slot) = tbl.lookup(k) {
                    self.update_slot(slot, aggs, seg, r, scratch)?;
                }
            }
        }
        Ok(())
    }

    /// Probes packed `(u128, GermanStr)` keys against `tbl`, lazily reading
    /// string column `str_proj_col` only for rows whose fixed prefix matches.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if string decoding,
    /// locked-table lookup, or aggregate update fails.
    fn probe_fixed_plus_str_keys(
        &mut self,
        tbl: &LockedFixedPlusStrTable,
        str_proj_col: usize,
        aggs: &[AggKind],
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let str_col = &seg.columns[str_proj_col];
        for (r, &fixed) in bufs.fixed_keys.iter().enumerate() {
            if !tbl.contains_fixed(fixed) {
                continue;
            }
            let (gs, sh) = read_str_col_row(str_col, r, scratch)?;
            let h = mix_u128(fixed) ^ sh.rotate_left(17);
            let found = {
                let wstore = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                tbl.lookup(h, fixed, gs, &wstore, &mut bufs.fp_scratch)?
            };
            if let Some(slot) = found {
                self.update_slot(slot, aggs, seg, r, scratch)?;
            }
        }
        Ok(())
    }

    /// Updates all accumulator slots for one matched locked-key `slot` at `row`,
    /// deriving the aggregate stride from `aggs.len()`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if reading an aggregate
    /// column value at `row` fails.
    #[inline]
    fn update_slot(
        &mut self,
        slot: usize,
        aggs: &[AggKind],
        seg: &DecodedSegment,
        row: usize,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        self.seen[slot] = true;
        let base = slot * aggs.len();
        for (ai, kind) in aggs.iter().enumerate() {
            self.accs[base + ai].update_from_segment(kind, seg, row, scratch)?;
        }
        Ok(())
    }
}
