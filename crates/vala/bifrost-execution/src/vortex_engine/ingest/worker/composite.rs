//! Composite fixed + multi-string direct L2/scatter ingestion for
//! [`WorkerKeyState<HashedGermanStr>`].

use super::super::super::agg_state::{AccSlot, AggKind, ResolvedSegment, RowSelection};
use super::super::super::german_str::{
    BorrowedDict, HashedGermanStr, StrArena, StrStore, table_hash,
};
use super::super::SegmentWorkBufs;
use super::super::composite::{
    CompositeIngestStats, CompositeLayout, CompositeProbe, CompositeRows, FixedIngestPlan,
};
use super::WorkerKeyState;

impl WorkerKeyState<HashedGermanStr> {
    /// Ingests one dense composite segment directly from resolved fixed words
    /// and dictionary handles, returning the segment's [`CompositeIngestStats`].
    ///
    /// Each row is probed once against the L2 table by `(hash, exact
    /// cross-dictionary equality)`; adjacent identical rows reuse the previous
    /// hash and slot. An owned arena record is allocated only when a probe
    /// misses and inserts a new group. Supported aggregate states (`Empty`,
    /// `CountStar`, `FixedOps`) are updated directly inside the single-probe
    /// loop without staging slot indices; unsupported layouts (`MinBytes` /
    /// `MaxBytes`) retain the exact columnar fallback. When the L2 table
    /// overflows (high-cardinality input), the remaining rows bypass L2 into the
    /// radix scatter buffers carrying their hashes, reusing `work.str_khs` as
    /// scratch for the scattered tail keys.
    pub(crate) fn ingest_composite_segment(
        &mut self,
        keys: (&CompositeRows, CompositeLayout, &[u128]),
        (plan, aggs): (&FixedIngestPlan, &[AggKind]),
        resolved: ResolvedSegment<'_>,
        (dicts, arena): (&[BorrowedDict], &mut StrArena),
        work: &mut SegmentWorkBufs,
    ) -> CompositeIngestStats {
        let (rows, layout, fixed_keys) = keys;
        let n = rows.len();
        let mut stats = CompositeIngestStats {
            rows: n,
            ..CompositeIngestStats::default()
        };
        if n == 0 {
            return stats;
        }
        let mut start_pos = 0usize;
        if !self.scattered_mode {
            let (consumed, overflowed) = self.ingest_composite_l2(
                keys,
                (plan, aggs),
                resolved,
                (dicts, arena),
                work,
                &mut stats,
            );
            start_pos = consumed;
            if overflowed {
                self.enter_scatter_mode();
            }
            if start_pos >= n {
                return stats;
            }
        }
        let mut tail_khs = std::mem::take(&mut work.str_khs);
        rows.materialize_tail(
            layout,
            fixed_keys,
            start_pos,
            arena,
            &mut stats,
            &mut tail_khs,
        );
        self.scatter_tail(
            &tail_khs,
            start_pos,
            RowSelection::Dense,
            resolved,
            (dicts, arena),
            work,
        );
        work.str_khs = tail_khs;
        stats
    }

    /// Runs the composite L2 probe-and-aggregate loop over `keys`, returning
    /// `(consumed_rows, overflowed)`.
    fn ingest_composite_l2(
        &mut self,
        keys: (&CompositeRows, CompositeLayout, &[u128]),
        (plan, aggs): (&FixedIngestPlan, &[AggKind]),
        resolved: ResolvedSegment<'_>,
        (dicts, arena): (&[BorrowedDict], &mut StrArena),
        work: &mut SegmentWorkBufs,
        stats: &mut CompositeIngestStats,
    ) -> (usize, bool) {
        let n = keys.0.len();
        let mut start_pos = 0usize;
        let mut overflowed = false;
        let mut prev_slot = 0usize;
        match plan {
            FixedIngestPlan::Empty => {
                for r in 0..n {
                    if self
                        .l2_resolve_composite_slot(
                            keys,
                            r,
                            &mut prev_slot,
                            aggs,
                            (dicts, arena),
                            stats,
                        )
                        .is_none()
                    {
                        overflowed = true;
                        break;
                    }
                    start_pos = r + 1;
                }
            }
            FixedIngestPlan::CountStar => {
                for r in 0..n {
                    let Some(slot) = self.l2_resolve_composite_slot(
                        keys,
                        r,
                        &mut prev_slot,
                        aggs,
                        (dicts, arena),
                        stats,
                    ) else {
                        overflowed = true;
                        break;
                    };
                    self.l2_accs[slot].lo = self.l2_accs[slot].lo.wrapping_add(1);
                    start_pos = r + 1;
                }
            }
            FixedIngestPlan::FixedOps(ops) => {
                let num_aggs = self.num_aggs;
                for r in 0..n {
                    let Some(slot) = self.l2_resolve_composite_slot(
                        keys,
                        r,
                        &mut prev_slot,
                        aggs,
                        (dicts, arena),
                        stats,
                    ) else {
                        overflowed = true;
                        break;
                    };
                    let base = slot * num_aggs;
                    let group_accs = &mut self.l2_accs[base..base + num_aggs];
                    for &op in ops {
                        op.update_row(group_accs, resolved, r);
                    }
                    start_pos = r + 1;
                }
            }
            FixedIngestPlan::Generic => {
                work.l2_slot_indices.clear();
                work.l2_slot_indices.reserve(n);
                for r in 0..n {
                    let Some(slot) = self.l2_resolve_composite_slot(
                        keys,
                        r,
                        &mut prev_slot,
                        aggs,
                        (dicts, arena),
                        stats,
                    ) else {
                        overflowed = true;
                        break;
                    };
                    work.l2_slot_indices
                        .push(u32::try_from(slot).expect("L2 slot fits in u32"));
                    start_pos = r + 1;
                }
                let store = StrStore::single(dicts, arena.as_slice());
                AccSlot::update_l2_from_resolved(
                    &mut self.l2_accs,
                    aggs,
                    resolved,
                    &work.l2_slot_indices,
                    RowSelection::Dense.prefix_slice(start_pos),
                    &store,
                );
            }
        }
        (start_pos, overflowed)
    }

    /// Resolves the L2 slot for composite row `r`, reusing `*prev_slot` when
    /// `r` equals row `r - 1`, or probing/inserting into L2 when room remains.
    /// Returns `None` when L2 has reached `self.l2_max_entries` and must
    /// overflow into scatter mode.
    #[inline]
    fn l2_resolve_composite_slot(
        &mut self,
        (rows, layout, fixed_keys): (&CompositeRows, CompositeLayout, &[u128]),
        r: usize,
        prev_slot: &mut usize,
        aggs: &[AggKind],
        store: (&[BorrowedDict], &mut StrArena),
        stats: &mut CompositeIngestStats,
    ) -> Option<usize> {
        if rows.same_as_prev(fixed_keys, r) {
            return Some(*prev_slot);
        }
        if self.l2_keys.len() >= self.l2_max_entries {
            return None;
        }
        let probe = rows.probe_at(fixed_keys, r);
        stats.hashes = stats.hashes.saturating_add(1);
        stats.probes = stats.probes.saturating_add(1);
        let (slot, inserted) = self.l2_probe_composite(rows, layout, probe, r, aggs, store);
        if inserted {
            stats.arena_records = stats.arena_records.saturating_add(1);
        }
        *prev_slot = slot;
        Some(slot)
    }

    /// Probes the L2 table for composite row `r` and returns `(slot, inserted)`,
    /// building the owned arena record only when the probe misses.
    #[inline]
    fn l2_probe_composite(
        &mut self,
        rows: &CompositeRows,
        layout: CompositeLayout,
        probe: CompositeProbe,
        r: usize,
        aggs: &[AggKind],
        (dicts, arena): (&[BorrowedDict], &mut StrArena),
    ) -> (usize, bool) {
        let hash = probe.hash();
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let (idx, inserted) = {
            let store = StrStore::single(dicts, arena.as_slice());
            let keys_ref: &[HashedGermanStr] = &self.l2_keys;
            let hashes_ref: &[u64] = &self.l2_hashes;
            let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
                th,
                |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash
                        && rows.eq_stored(layout, probe, r, keys_ref[s].str, &store)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            );
            (idx, inserted)
        };
        if inserted {
            let key = rows.materialize(layout, probe, r, arena);
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            if self.num_aggs > 0
                && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
            {
                self.l2_accs.reserve(self.num_aggs);
            }
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        (idx as usize, inserted)
    }
}
