//! Mixed compressed-dictionary reconciliation (`OnPair` -> canonical UTF-8)
//! for [`WorkerKeyState`].

use datafusion::error::Result as DataFusionResult;

use crate::oracle::memory::vec_growth_bytes_for;

use super::super::super::key_layout::GroupKey;
use super::super::super::memory::TrackedReservation;
use super::super::super::partitions::{FlushedPart, PartitionScatter};
use super::super::dictionary::RedecodeCtx;
use super::{RedecodeStage, WorkerKeyState};

impl<K: GroupKey> WorkerKeyState<K> {
    /// Decodes any compressed `OnPair` [`super::super::super::german_str::GermanStr`]
    /// keys or distinct values inside this worker's already-flushed state into
    /// `ctx.arena` (tagged with `ctx.arena_id`) and re-routes moved rows to
    /// their true UTF-8 radix partition `0..plan.num_partitions`, adding
    /// `extra_base_bytes` to every reservation sync.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if `OnPair` decompression
    /// or memory reservation fails.
    pub(crate) fn redecode_compressed(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
        tracked: &mut TrackedReservation,
        extra_base_bytes: usize,
    ) -> DataFusionResult<()> {
        let mut retained = self.allocated_bytes().saturating_add(extra_base_bytes);
        self.redecode_flushed_parts(ctx, tracked, &mut retained)?;
        self.redecode_scatter_parts(ctx, tracked, &mut retained)?;
        self.sync_redecode_bytes(tracked, retained + ctx.arena.unreserved_bytes(), true)
    }

    /// Re-decodes compressed keys across every existing [`FlushedPart`] chunk
    /// and re-routes entries whose canonical UTF-8 hash moved to a new partition.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if decompression or
    /// reservation fails.
    fn redecode_flushed_parts(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
        tracked: &mut TrackedReservation,
        retained: &mut usize,
    ) -> DataFusionResult<()> {
        let num_parts = self.partition_plan.num_partitions();
        let stage_bytes = RedecodeStage::<FlushedPart<K>>::directory_bytes(num_parts);
        self.sync_redecode_bytes(
            tracked,
            *retained + ctx.arena.unreserved_bytes() + stage_bytes,
            false,
        )?;
        let mut stage = RedecodeStage::new(num_parts);
        // Append directly to final lists. Only the original prefix needs decoding.
        let original: Vec<_> = self.flushed_parts.iter().map(Vec::len).collect();
        for (p, count) in original.into_iter().enumerate() {
            for i in 0..count {
                let before = self.flushed_parts[p][i].allocated_bytes();
                let any_moved = self.redecode_flushed_chunk((p, i), ctx, &mut stage, tracked)?;
                if any_moved {
                    *retained = *retained - before + self.flushed_parts[p][i].allocated_bytes();
                    for (dst_p, fp) in stage.drain() {
                        *retained += fp.allocated_bytes();
                        let dst = &mut self.flushed_parts[dst_p];
                        *retained += vec_growth_bytes_for(dst, 1);
                        tracked.reserve_list(dst, 1)?;
                        dst.push(fp);
                    }
                }
                self.sync_redecode_bytes(
                    tracked,
                    *retained + ctx.arena.unreserved_bytes() + stage_bytes,
                    false,
                )?;
            }
        }
        Ok(())
    }

    /// Re-decodes one [`FlushedPart`] chunk at `(p, chunk_idx)`, updating the
    /// chunk in place and staging rows that move to another partition in `stage`.
    /// Returns `true` when at least one row moved partitions.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if decompression or
    /// reservation fails.
    fn redecode_flushed_chunk(
        &mut self,
        (p, chunk_idx): (usize, usize),
        ctx: &mut RedecodeCtx<'_, '_>,
        stage: &mut RedecodeStage<FlushedPart<K>>,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<bool> {
        let num_aggs = self.num_aggs;
        let plan = self.partition_plan;
        let depot = &self.depot;
        let chunk = &mut self.flushed_parts[p][chunk_idx];
        let mut any_moved = false;
        let mut kept_keys = Vec::new();
        let mut kept_accs = Vec::new();
        for i in 0..chunk.keys.len() {
            let k = chunk.keys[i];
            let (new_k, new_h, changed) =
                k.redecode_compressed(ctx.store, ctx.decoder, ctx.arena, ctx.arena_id, ctx.hasher)?;
            let dst_p = if changed {
                plan.partition_for_hash(new_h)
            } else {
                p
            };
            if dst_p != p {
                if !any_moved {
                    tracked.reserve_list(&mut kept_keys, chunk.keys.len())?;
                    tracked.reserve_list(&mut kept_accs, chunk.accs.len())?;
                    kept_keys.extend_from_slice(&chunk.keys[..i]);
                    if num_aggs > 0 {
                        kept_accs.extend_from_slice(&chunk.accs[..i * num_aggs]);
                    }
                    any_moved = true;
                }
                let dest = stage.destination(dst_p, || {
                    FlushedPart::new(Vec::new(), Vec::new(), depot.clone())
                });
                tracked.reserve_list(&mut dest.keys, 1)?;
                tracked.reserve_list(&mut dest.accs, num_aggs)?;
                dest.keys.push(new_k);
                if num_aggs > 0 {
                    let base = i * num_aggs;
                    dest.accs
                        .extend_from_slice(&chunk.accs[base..base + num_aggs]);
                }
            } else if any_moved {
                kept_keys.push(new_k);
                if num_aggs > 0 {
                    let base = i * num_aggs;
                    kept_accs.extend_from_slice(&chunk.accs[base..base + num_aggs]);
                }
            } else if changed {
                chunk.keys[i] = new_k;
            }
        }
        if any_moved {
            chunk.keys = kept_keys;
            chunk.accs = kept_accs;
        }
        Ok(any_moved)
    }

    /// Re-decodes compressed keys across every completed and active
    /// [`PartitionScatter`] block and re-routes moved rows to their canonical
    /// partition.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if decompression or
    /// reservation fails.
    fn redecode_scatter_parts(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
        tracked: &mut TrackedReservation,
        retained: &mut usize,
    ) -> DataFusionResult<()> {
        let plan = self.partition_plan;
        let num_parts = plan.num_partitions();
        let stage_bytes = RedecodeStage::<PartitionScatter<K>>::directory_bytes(num_parts);
        self.sync_redecode_bytes(
            tracked,
            *retained + ctx.arena.unreserved_bytes() + stage_bytes,
            false,
        )?;
        let mut stage = RedecodeStage::new(num_parts);
        let original: Vec<_> = self.completed_scatter_parts.iter().map(Vec::len).collect();
        for (p, completed) in original.into_iter().enumerate() {
            for index in 0..=completed {
                let block = if index == completed {
                    &mut self.scatter_parts[p]
                } else {
                    &mut self.completed_scatter_parts[p][index]
                };
                if block.keys.is_empty() {
                    continue;
                }
                let before = block.allocated_bytes();
                ctx.redecode_scatter_block(p, plan, block, &mut stage, tracked)?;
                *retained = *retained - before + block.allocated_bytes();
                for (dst, moved) in stage.drain() {
                    *retained += moved.allocated_bytes() + size_of_val(moved.cols.as_slice());
                    let list = &mut self.completed_scatter_parts[dst];
                    let additional = 1 + usize::from(!self.scatter_parts[dst].keys.is_empty());
                    *retained += vec_growth_bytes_for(list, additional);
                    tracked.reserve_list(list, additional)?;
                    list.push(moved);
                }
                self.sync_redecode_bytes(
                    tracked,
                    *retained + ctx.arena.unreserved_bytes() + stage_bytes,
                    false,
                )?;
            }
        }
        Ok(())
    }

    /// Reconciles `tracked` alongside [`Self::scatter_res`] during
    /// mixed-dictionary redecoding so `tracked.reserved() + scatter_res.size() == target_bytes`
    /// with zero double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// syncing `tracked` exceeds the query memory pool.
    fn sync_redecode_bytes(
        &mut self,
        tracked: &mut TrackedReservation,
        target_bytes: usize,
        exact: bool,
    ) -> DataFusionResult<()> {
        let pre = self.scatter_preadmit_bytes();
        let remaining_pre = if pre > target_bytes {
            let shrunk = self.shrink_scatter_preadmit(pre - target_bytes);
            pre.saturating_sub(shrunk)
        } else {
            pre
        };
        let tracked_target = target_bytes.saturating_sub(remaining_pre);
        if exact {
            tracked.sync_exact(tracked_target)
        } else {
            tracked.sync(tracked_target)
        }
    }
}
