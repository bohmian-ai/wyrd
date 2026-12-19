//! Fixed-width key lookup, run aggregation and scatter.

use super::{
    AccSlot, AggKind, FixedIntKey, IngestSwwcRunStage, IngestSwwcStage, ResolvedSegment,
    RowSelection, SegmentWorkBufs, WorkerKeyState, mix_u128, table_hash,
};
use crate::resources::memory::{flat_tag_table_next_growth_peak, vec_growth_bytes_for};

impl<K: FixedIntKey> WorkerKeyState<K> {
    /// Estimates peak additional heap bytes required if inserting one new L2
    /// group triggers `FlatTagTable::grow` (replacement peak while the old
    /// table stays live) or independent vector growth in `l2_keys`,
    /// `l2_hashes`, or `l2_accs`.
    #[inline]
    fn next_l2_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.l2_table);
        let vec_growth = vec_growth_bytes_for(&self.l2_keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.l2_hashes, 1))
            .saturating_add(vec_growth_bytes_for(&self.l2_accs, self.num_aggs));
        (table_peak, vec_growth)
    }

    /// Probes or inserts fixed-width integer `key` into the worker's bounded L2
    /// open-addressed hash table, returning `Some((slot_idx, did_hash))` or
    /// `None` if L2 capacity pre-admission fails (recording `ResourcesExhausted`
    /// in [`Self::oom_err`]).
    ///
    /// Consecutive identical keys hit [`Self::rle_last`] in registers with zero
    /// hashing and zero hash-table probing. At capacity boundaries, probes
    /// existing entries first so duplicate keys never trigger false OOM, and
    /// pre-admits any `FlatTagTable` or vector growth into [`Self::scatter_res`]
    /// before allocating.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct L2 keys exceeds `u32::MAX`.
    #[inline]
    fn l2_get_or_insert_fixed(&mut self, key: K, aggs: &[AggKind]) -> Option<(usize, bool)> {
        if self.oom_err.is_some() {
            return None;
        }
        if let Some((last_k, last_slot)) = self.rle_last
            && last_k == key
        {
            return Some((last_slot, false));
        }
        let hash = key.hash_fixed();
        let th = table_hash(hash);
        let mut table_peak = 0usize;
        let mut old_table_bytes = 0usize;
        if self.scatter_res.is_some() {
            let (tp, vec_growth) = self.next_l2_insert_peak_growth_bytes();
            table_peak = tp;
            let total_peak = tp.saturating_add(vec_growth);
            if total_peak > 0 {
                let keys_ref: &[K] = &self.l2_keys;
                let hashes_ref: &[u64] = &self.l2_hashes;
                if let Some(&existing) = self.l2_table.find(th, |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash && keys_ref[s] == key
                }) {
                    let slot = existing as usize;
                    self.rle_last = Some((key, slot));
                    return Some((slot, true));
                }
                old_table_bytes = self.l2_table.allocation_size();
                if let Some(res) = self.scatter_res.as_mut()
                    && let Err(err) = res.try_grow(total_peak)
                {
                    self.oom_err = Some(err);
                    return None;
                }
            }
        }
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let keys_ref: &[K] = &self.l2_keys;
        let hashes_ref: &[u64] = &self.l2_hashes;
        let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s] == key
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        if inserted {
            if table_peak > 0
                && old_table_bytes > 0
                && let Some(res) = self.scatter_res.as_mut()
            {
                let release = old_table_bytes.min(res.size());
                if release > 0 {
                    res.shrink(release);
                }
            }
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            if self.num_aggs > 0
                && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
            {
                // Reserve once before pushing all aggregates so `Vec::reserve`
                // matches `vec_growth_bytes_for(&self.l2_accs, self.num_aggs)`
                // without per-push power-of-two overshoot.
                self.l2_accs.reserve(self.num_aggs);
            }
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        let slot = idx as usize;
        self.rle_last = Some((key, slot));
        Some((slot, true))
    }

    /// Single-pass run-accumulating L2 ingestion for `COUNT(*)`-only (or
    /// aggregate-free) fixed-width integer plans.
    ///
    /// Collapses consecutive identical keys in registers, hashes and probes the
    /// bounded L2 table once per run, and transitions via
    /// [`Self::enter_scatter_mode`] if distinct keys reach `l2_max_entries`.
    /// Stops early if L2 pre-admission records a deferred OOM error.
    /// Returns `(consumed_rows, hashes_computed)`.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct L2 keys exceeds `u32::MAX`.
    pub(crate) fn ingest_fixed_count_star_l2(
        &mut self,
        keys: &[K],
        aggs: &[AggKind],
    ) -> (usize, usize) {
        let mut pos = 0usize;
        let mut hashes = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let start = pos;
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                pos += 1;
            }
            let Some((slot_idx, did_hash)) = self.l2_get_or_insert_fixed(k, aggs) else {
                return (start, hashes);
            };
            hashes += usize::from(did_hash);
            if self.num_aggs > 0 {
                self.l2_accs[slot_idx].lo =
                    self.l2_accs[slot_idx].lo.wrapping_add((pos - start) as u64);
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
                return (pos, hashes);
            }
        }
        (keys.len(), hashes)
    }

    /// Maps leading fixed-width `keys` into L2 slot indices in `slot_indices`
    /// without materializing an intermediate `(K, u64)` vector, bypassing
    /// hashing and probing for consecutive identical keys.
    ///
    /// Returns `(consumed_rows, hashes_computed, overflowed)`. When
    /// `overflowed` is `true`, the caller must finish updating L2 accumulators
    /// for `0..consumed_rows` and then call [`Self::enter_scatter_mode`] before
    /// scattering `&keys[consumed_rows..]`. Stops early with `overflowed = false`
    /// if L2 pre-admission records a deferred OOM error.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct L2 keys exceeds `u32::MAX`.
    pub(crate) fn prepare_fixed_l2_slots(
        &mut self,
        keys: &[K],
        aggs: &[AggKind],
        slot_indices: &mut Vec<u32>,
    ) -> (usize, usize, bool) {
        slot_indices.clear();
        slot_indices.reserve(keys.len());
        let mut hashes = 0usize;
        let mut pos = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let Some((slot_idx, did_hash)) = self.l2_get_or_insert_fixed(k, aggs) else {
                return (pos, hashes, false);
            };
            hashes += usize::from(did_hash);
            let slot_u32 = u32::try_from(slot_idx).expect("L2 slot fits in u32");
            slot_indices.push(slot_u32);
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                slot_indices.push(slot_u32);
                pos += 1;
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                return (pos, hashes, true);
            }
        }
        (keys.len(), hashes, false)
    }

    /// Scattered-mode count-only (`cols.is_empty()`) ingestion over fixed-width
    /// `keys`: collapses consecutive identical keys into `(key, run_len)` runs
    /// in registers, hashes once per run, and flushes via
    /// [`IngestSwwcRunStage`].
    ///
    /// Returns the number of key hashes actually computed.
    ///
    /// # Panics
    ///
    /// Panics if a clamped run-length chunk exceeds `u16::MAX` (unreachable).
    pub(crate) fn scatter_fixed_count_only_runs(&mut self, keys: &[K]) -> usize {
        if keys.is_empty() {
            return 0;
        }
        let Some(mut stage) = IngestSwwcRunStage::<K>::from_state(self) else {
            return 0;
        };
        let mut hashes = 0usize;
        let mut pos = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let start = pos;
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                pos += 1;
            }
            let h = k.hash_fixed();
            hashes += 1;
            let mut remaining = pos - start;
            while remaining > 0 {
                let chunk = remaining.min(usize::from(u16::MAX));
                let chunk_u16 = u16::try_from(chunk).expect("clamped to u16::MAX");
                stage.push_run(k, h, chunk_u16, self);
                remaining -= chunk;
            }
        }
        stage.flush(self);
        hashes
    }

    /// Attempts a single-pass wide-fanout (`> 256` partitions) scatter over
    /// `keys`, hashing the segment once into `work.part_indices_u16`.
    ///
    /// When every partition receives at most `records` rows, scatters the whole
    /// segment in one rollover batch. On skew (`max_cnt > records`), reuses the
    /// already-computed `work.part_indices_u16` in `records`-sized chunks so
    /// skewed segments never hash keys twice.
    ///
    /// Returns `Some(hashes)` if handled or `None` when wide routing does not
    /// apply or tight-pool speculation is declined before hashing.
    fn try_scatter_wide_fixed_single_pass(
        &mut self,
        keys: &[K],
        selection: RowSelection<'_>,
        start_offset: usize,
        resolved: ResolvedSegment<'_>,
        work: &mut SegmentWorkBufs,
    ) -> Option<usize> {
        let records = self.block_records[0];
        if self.partition_plan.num_partitions() <= 256
            || records < 64
            || keys.len() <= records
            || keys.len() > 8_192
            || !self.try_prepare_wide_routes(work, keys.len())
        {
            return None;
        }
        let mut hashes = 0usize;
        let mut prev: Option<(K, u16)> = None;
        let mut max_cnt = 0usize;
        for &key in keys {
            let p = if let Some((prev_k, prev_p)) = prev
                && prev_k == key
            {
                prev_p
            } else {
                let h = key.hash_fixed();
                hashes += 1;
                let p = u16::try_from(self.partition_plan.partition_for_hash(h))
                    .expect("partition index fits in u16");
                prev = Some((key, p));
                p
            };
            work.part_indices_u16.push(p);
            let slot = &mut work.part_counts[usize::from(p)];
            *slot += 1;
            max_cnt = max_cnt.max(*slot);
        }
        if max_cnt <= records {
            if self.roll_payload_chunk(&work.part_counts, resolved) {
                for (&key, &p) in keys.iter().zip(work.part_indices_u16.iter()) {
                    self.scatter_parts[usize::from(p)].keys.push(key);
                }
                self.scatter_cols_wide_banks(
                    start_offset,
                    0..work.part_indices_u16.len(),
                    selection,
                    resolved,
                    work,
                );
            }
            return Some(hashes);
        }
        self.scatter_wide_precomputed_chunks(
            keys,
            records,
            selection,
            start_offset,
            resolved,
            work,
        );
        Some(hashes)
    }

    /// Scatters a skewed wide-fanout segment in `records`-sized chunks directly
    /// from already-computed `work.part_indices_u16` without re-hashing keys.
    fn scatter_wide_precomputed_chunks(
        &mut self,
        keys: &[K],
        records: usize,
        selection: RowSelection<'_>,
        start_offset: usize,
        resolved: ResolvedSegment<'_>,
        work: &mut SegmentWorkBufs,
    ) {
        for offset in (0..keys.len()).step_by(records) {
            let end = (offset + records).min(keys.len());
            work.part_counts.fill(0);
            for &p in &work.part_indices_u16[offset..end] {
                work.part_counts[usize::from(p)] += 1;
            }
            if !self.roll_payload_chunk(&work.part_counts, resolved) {
                return;
            }
            for (&key, &p) in keys[offset..end]
                .iter()
                .zip(&work.part_indices_u16[offset..end])
            {
                self.scatter_parts[usize::from(p)].keys.push(key);
            }
            self.scatter_cols_wide_banks(
                start_offset + offset,
                offset..end,
                selection,
                resolved,
                work,
            );
        }
    }

    /// Scattered-mode ingestion with aggregate columns over fixed-width `keys`,
    /// reusing the partition index across consecutive identical keys to avoid
    /// redundant hashing.
    ///
    /// Returns the number of key hashes actually computed.
    ///
    /// # Panics
    ///
    /// Panics if `selection` indices starting at `start_offset` are out of
    /// bounds for `resolved`.
    pub(crate) fn scatter_fixed_slice_with_cols(
        &mut self,
        keys: &[K],
        selection: RowSelection<'_>,
        start_offset: usize,
        resolved: ResolvedSegment<'_>,
        work: &mut SegmentWorkBufs,
    ) -> usize {
        if keys.is_empty() {
            return 0;
        }
        if let Some(hashes) =
            self.try_scatter_wide_fixed_single_pass(keys, selection, start_offset, resolved, work)
        {
            return hashes;
        }
        let num_parts = self.partition_plan.num_partitions();
        let mut hashes = 0usize;
        let mut prev_narrow = None;
        let mut prev_wide = None;
        let records = self.block_records[0];
        for (idx, keys) in keys.chunks(records).enumerate() {
            let start_offset = start_offset + idx * records;
            if !self.prepare_scatter_routes(work, keys.len()) {
                return hashes;
            }

            if num_parts <= 256 {
                let prev = &mut prev_narrow;
                for &key in keys {
                    let p = if let Some((prev_k, prev_p)) = *prev
                        && prev_k == key
                    {
                        prev_p
                    } else {
                        let h = key.hash_fixed();
                        hashes += 1;
                        let p = u8::try_from(self.partition_plan.partition_for_hash(h))
                            .expect("partition index fits in u8");
                        *prev = Some((key, p));
                        p
                    };
                    work.part_indices.push(p);
                    work.part_counts[usize::from(p)] += 1;
                }
                if !self.roll_payload_chunk(&work.part_counts, resolved) {
                    return hashes;
                }
                for (&key, &p) in keys.iter().zip(work.part_indices.iter()) {
                    self.scatter_parts[usize::from(p)].keys.push(key);
                }
                match selection {
                    RowSelection::Dense => {
                        resolved.scatter_contiguous(
                            start_offset,
                            &work.part_indices,
                            &mut self.scatter_parts,
                        );
                    }
                    RowSelection::Selected(row_indices) => {
                        resolved.scatter_selected(
                            &row_indices[start_offset..start_offset + keys.len()],
                            &work.part_indices,
                            &mut self.scatter_parts,
                        );
                    }
                }
            } else {
                let prev = &mut prev_wide;
                for &key in keys {
                    let p = if let Some((prev_k, prev_p)) = *prev
                        && prev_k == key
                    {
                        prev_p
                    } else {
                        let h = key.hash_fixed();
                        hashes += 1;
                        let p = u16::try_from(self.partition_plan.partition_for_hash(h))
                            .expect("partition index fits in u16");
                        *prev = Some((key, p));
                        p
                    };
                    work.part_indices_u16.push(p);
                    work.part_counts[usize::from(p)] += 1;
                }
                if !self.roll_payload_chunk(&work.part_counts, resolved) {
                    return hashes;
                }
                for (&key, &p) in keys.iter().zip(work.part_indices_u16.iter()) {
                    self.scatter_parts[usize::from(p)].keys.push(key);
                }
                self.scatter_cols_wide_banks(
                    start_offset,
                    0..work.part_indices_u16.len(),
                    selection,
                    resolved,
                    work,
                );
            }
        }
        hashes
    }
}

impl WorkerKeyState<u128> {
    /// Single-pass SWWC scatter for `FixedU128` with inline-packed aggregate
    /// payload in the high bits: hashes `w & key_mask` to choose the radix
    /// partition (reusing the hash across consecutive identical key bits) and
    /// flushes 64 B (4 × `u128`) cache-line bursts into
    /// `scatter_parts[p].keys` with zero `part_indices` or `run_lens`.
    ///
    /// Returns the number of key hashes actually computed.
    pub(crate) fn scatter_inline_u128_segment(
        &mut self,
        packed_keys: &[u128],
        key_mask: u128,
    ) -> usize {
        let Some(mut stage) = IngestSwwcStage::<u128>::from_state(self) else {
            return 0;
        };
        let mut hashes = 0usize;
        let mut prev: Option<(u128, u64)> = None;
        for &w in packed_keys {
            let key_bits = w & key_mask;
            let h = if let Some((prev_bits, prev_h)) = prev
                && prev_bits == key_bits
            {
                prev_h
            } else {
                let h = mix_u128(key_bits);
                hashes += 1;
                prev = Some((key_bits, h));
                h
            };
            stage.push(w, h, self);
        }
        stage.flush(self);
        hashes
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<K: super::GroupKey> WorkerKeyState<K> {
    /// Returns total logical bytes written to the worker's temporary spill file.
    #[inline]
    #[must_use]
    pub fn spilled_bytes(&self) -> u64 {
        self.spill_store
            .as_ref()
            .map_or(0, super::SpillStore::bytes_written)
    }

    /// Returns total logical records written to the worker's temporary spill file.
    #[inline]
    #[must_use]
    pub fn spilled_records(&self) -> u64 {
        self.spill_store
            .as_ref()
            .map_or(0, super::SpillStore::records_spilled)
    }

    /// Probes or inserts `(key, hash)` in the worker's L2 table without
    /// exceeding [`Self::l2_max_entries`], returning a mutable slice over the
    /// group's [`AccSlot`]s on hit or admitted insert, or `None` when the L2
    /// table is at capacity and `key` is not already resident (leaving all
    /// existing entries intact).
    pub fn try_l2_find_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        dicts: &[super::BorrowedDict],
        arena: &super::StrArena,
    ) -> Option<&mut [AccSlot]> {
        if self.oom_err.is_some() {
            return None;
        }
        let store = super::StrStore::single(dicts, arena.as_slice());
        match self.probe_l2_or_record(key, hash, &store) {
            super::L2Probe::Error => return None,
            super::L2Probe::Hit(slot) => {
                self.rle_last = Some((key, slot));
                let base = slot.saturating_mul(self.num_aggs);
                return Some(&mut self.l2_accs[base..base + self.num_aggs]);
            }
            super::L2Probe::Miss => {}
        }
        if self.l2_keys.len() >= self.l2_max_entries {
            return None;
        }
        let slot = self.l2_get_or_insert(key, hash, aggs, dicts, arena)?;
        let base = slot.saturating_mul(self.num_aggs);
        Some(&mut self.l2_accs[base..base + self.num_aggs])
    }

    /// Returns the L2-resident distinct keys and their flat row-major accumulators.
    #[must_use]
    pub fn l2_keys_and_accs(&self) -> (&[K], &[AccSlot]) {
        (&self.l2_keys, &self.l2_accs)
    }
}

#[cfg(test)]
impl<K: super::GroupKey> WorkerKeyState<K> {
    /// Returns the total rows retained in raw scatter buffers and flushed parts
    /// are not counted; only raw (unaggregated) scattered keys are returned.
    pub(crate) fn scattered_key_count(&self) -> usize {
        let done: usize = self
            .completed_scatter_parts
            .iter()
            .flat_map(|v| v.iter())
            .map(|p| p.keys.len())
            .sum();
        done + self
            .scatter_parts
            .iter()
            .map(|p| p.keys.len())
            .sum::<usize>()
    }
}
