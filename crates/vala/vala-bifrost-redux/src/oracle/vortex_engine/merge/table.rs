//! Retained merge hash table, unified prefetch-ring probe/insert, and reusable
//! per-worker merge scratch buffers.

use arrow::array::ArrayRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};

use super::super::agg_state::{
    AccSlot, AccWordLayout, AggKind, InlineFastPlan, InlinePayloadSpec, ScatterSpec,
};
use super::super::count_distinct::{DISTINCT_PARALLEL_THRESHOLD, DistinctPartitionChunks};
use super::super::german_str::{StrStore, table_hash};
use super::super::having::matches_all_having;
use super::super::key_layout::GroupKey;
use super::super::memory::TrackedReservation;
use super::super::output::build_output_batches;
use super::super::partitions::{FlushedPart, NUM_PARTITIONS, PartitionScatter};
use super::super::top_k::{BorrowedSortVal, StreamingTopK};
use super::MergeContext;
use super::radix::{ScatteredSlice, estimate_sb_bytes};

/// Software prefetch lookahead distance for merge hash probes.
const PREFETCH_DIST: usize = 8;

/// Reusable scratch vectors owned by one output-partition worker and shared
/// across all radix partitions it processes to avoid repeated allocator churn.
pub(crate) struct MergeScratch<K: GroupKey> {
    /// Sub-bucket index buffer for columnar scatter (`0..num_buckets`).
    pub(crate) sb_indices: Vec<u8>,
    /// Single-row unpacked [`AccSlot`] scratch for `HAVING` / [`StreamingTopK`].
    pub(crate) row_scratch: Vec<AccSlot>,
    /// Reusable 1-pass radix sub-bucket flushed buffers (`clear()`ed per partition).
    pub(crate) sb_flushed: Vec<FlushedPart<K>>,
    /// Reusable 1-pass radix sub-bucket scatter buffers (`clear()`ed per partition).
    pub(crate) sb_scattered: Vec<PartitionScatter<K>>,
}

impl<K: GroupKey> MergeScratch<K> {
    /// Creates empty reusable merge scratch buffers.
    pub(crate) fn new(num_aggs: usize) -> Self {
        Self {
            sb_indices: Vec::new(),
            row_scratch: Vec::with_capacity(num_aggs),
            sb_flushed: Vec::new(),
            sb_scattered: Vec::new(),
        }
    }

    /// Clears and sizes `sb_flushed` and `sb_scattered` to `num_buckets` while
    /// preserving all inner vector capacities across partitions.
    pub(crate) fn prepare_sb_buffers(&mut self, num_buckets: usize, scatter_spec: &ScatterSpec) {
        for fl in &mut self.sb_flushed {
            fl.clear();
        }
        for sp in &mut self.sb_scattered {
            sp.clear();
        }
        self.sb_flushed.truncate(num_buckets);
        self.sb_scattered.truncate(num_buckets);
        while self.sb_flushed.len() < num_buckets {
            self.sb_flushed.push(FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
            });
        }
        while self.sb_scattered.len() < num_buckets {
            self.sb_scattered.push(PartitionScatter::new(scatter_spec));
        }
    }

    /// Returns heap bytes retained by all reusable scratch vectors (including
    /// retained 1-pass sub-bucket capacities).
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.sb_indices
            .capacity()
            .saturating_add(
                self.row_scratch
                    .capacity()
                    .saturating_mul(size_of::<AccSlot>()),
            )
            .saturating_add(estimate_sb_bytes(&self.sb_flushed, &self.sb_scattered))
    }
}

/// Reusable merge hash table + dense key and compact word-packed accumulator storage.
pub(crate) struct MergeTable<K: GroupKey> {
    /// Open-addressed 1-hop tag table mapping key hashes to dense group indices.
    pub(crate) table: FlatTagTable<u32>,
    /// Dense group keys indexed by group slot.
    pub(crate) keys: Vec<K>,
    /// Cached 64-bit hashes indexed by group slot (populated only when `K::STORES_HASH`).
    pub(crate) hashes: Vec<u64>,
    /// Compact word-packed accumulators (`keys.len() * word_layout.stride`).
    pub(crate) acc_words: Vec<u64>,
    /// Word layout mapping each aggregate to its 1-word (8 B) or 2-word (16 B) offset.
    pub(crate) word_layout: AccWordLayout,
}

impl<K: GroupKey> MergeTable<K> {
    /// Creates an empty reusable [`MergeTable`].
    pub(crate) fn new(aggs: &[AggKind]) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            acc_words: Vec::new(),
            word_layout: AccWordLayout::new(aggs),
        }
    }

    /// Creates a [`MergeTable`] pre-allocated for `cap` groups and `aggs`.
    pub(crate) fn with_capacity(cap: usize, aggs: &[AggKind]) -> Self {
        let word_layout = AccWordLayout::new(aggs);
        let stride = word_layout.stride;
        Self {
            table: FlatTagTable::with_capacity(cap),
            keys: Vec::with_capacity(cap),
            hashes: if K::STORES_HASH {
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            },
            acc_words: Vec::with_capacity(cap * stride),
            word_layout,
        }
    }

    /// Clears all entries while retaining heap allocations for reuse across sub-buckets.
    pub(crate) fn clear(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.acc_words.clear();
    }

    /// Estimates heap bytes retained by this table and its key/hash/accumulator vectors.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.keys.capacity() * size_of::<K>()
            + self.hashes.capacity() * size_of::<u64>()
            + self.acc_words.capacity() * size_of::<u64>()
    }

    /// Probes or inserts `(key, hash)`, returning `(slot_index, inserted)`.
    #[inline]
    pub(crate) fn probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
    ) -> (usize, bool) {
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.keys.len()).expect("partition groups fit in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = if K::STORES_HASH {
            self.table.get_or_insert_with(
                th,
                |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash && keys_ref[s].eq_key(key, store)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            )
        } else {
            self.table.get_or_insert_with(
                th,
                |&slot| keys_ref[slot as usize].eq_key(key, store),
                |&slot| table_hash(keys_ref[slot as usize].hash_key(store, hasher)),
                || next_idx,
            )
        };
        if inserted {
            self.keys.push(key);
            if K::STORES_HASH {
                self.hashes.push(hash);
            }
            self.word_layout.init_group(&mut self.acc_words, aggs);
        }
        (idx as usize, inserted)
    }

    /// Shared prefetch-ring, probe/insert, and incremental memory-accounting
    /// driver over `keys`, invoking `on_slot(acc_words, word_layout, slot, row_idx)`
    /// inline after each probe.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task pool limit.
    #[inline]
    fn probe_and_update_stream(
        &mut self,
        keys_and_mask: (&[K], u128),
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
        mut on_slot: impl FnMut(&mut [u64], &AccWordLayout, usize, usize),
    ) -> DataFusionResult<()> {
        let (keys, key_mask) = keys_and_mask;
        let MergeContext {
            aggs,
            store,
            hasher,
            ..
        } = *ctx;
        let mut ring = [0u64; PREFETCH_DIST];
        let len = keys.len();
        let prime = len.min(PREFETCH_DIST);
        for (slot_i, &k) in keys[..prime].iter().enumerate() {
            let h = k.mask_key(key_mask).hash_key(store, hasher);
            ring[slot_i] = h;
            self.table.prefetch(table_hash(h));
        }
        for i in 0..len {
            let h = ring[i % PREFETCH_DIST];
            let ahead = i + PREFETCH_DIST;
            if ahead < len {
                let ah = keys[ahead].mask_key(key_mask).hash_key(store, hasher);
                ring[ahead % PREFETCH_DIST] = ah;
                self.table.prefetch(table_hash(ah));
                prefetch_slice_element(keys, ahead);
            }
            let pure_k = keys[i].mask_key(key_mask);
            let (slot, inserted) = self.probe_or_insert(pure_k, h, aggs, store, hasher);
            if inserted && self.keys.len().is_multiple_of(1024) {
                let cur_alloc = self.allocated_bytes();
                if cur_alloc > *prev_alloc {
                    *prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
            on_slot(&mut self.acc_words, &self.word_layout, slot, i);
        }
        let cur_alloc = self.allocated_bytes();
        if cur_alloc > *prev_alloc {
            *prev_alloc = cur_alloc;
            tracked.sync(base_bytes.saturating_add(cur_alloc))?;
        }
        Ok(())
    }

    /// Merges one pre-aggregated [`FlushedPart`] into `self` using the
    /// zero-allocation `[u64; PREFETCH_DIST]` hash ring buffer.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_flushed_chunk(
        &mut self,
        chunk: &FlushedPart<K>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let aggs = ctx.aggs;
        let store = ctx.store;
        let num_aggs = aggs.len();
        let is_single_count_star = num_aggs == 1 && matches!(aggs[0], AggKind::CountStar);
        if is_single_count_star {
            self.probe_and_update_stream(
                (&chunk.keys, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    acc_words[slot] = acc_words[slot].wrapping_add(chunk.accs[i].lo);
                },
            )
        } else {
            self.probe_and_update_stream(
                (&chunk.keys, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, word_layout, slot, i| {
                    if num_aggs > 0 {
                        let stride = word_layout.stride;
                        let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                        let src_base = i * num_aggs;
                        for (ai, kind) in aggs.iter().enumerate() {
                            word_layout.merge_slot(gw, ai, kind, chunk.accs[src_base + ai], store);
                        }
                    }
                },
            )
        }
    }

    /// Merges one raw [`PartitionScatter`] into `self` by borrowing it as a
    /// [`ScatteredSlice`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_scattered_chunk(
        &mut self,
        sp: &PartitionScatter<K>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        self.merge_scattered_slice(
            ScatteredSlice::from_scatter(sp),
            ctx,
            tracked,
            base_bytes,
            prev_alloc,
        )
    }

    /// Merges inline-payload keys into `self` with [`InlineFastPlan`] dispatch
    /// hoisted strictly outside the hot row loop so specialized plans execute
    /// straight-line register bit-extracts and adds with zero per-row `AggKind`
    /// or `DataType` branches.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    fn merge_scattered_inline(
        &mut self,
        keys: &[K],
        inline: &InlinePayloadSpec,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let stride = self.word_layout.stride;
        match inline.fast_plan {
            InlineFastPlan::CountStarSumI64Avg {
                count_off,
                sum_off,
                sum_shift,
                sum_kind,
                avg_sum_off,
                avg_shift,
                avg_kind,
            } => self.probe_and_update_stream(
                (keys, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    gw[count_off] = gw[count_off].wrapping_add(1);
                    let sv = sum_kind.extract_i64(raw, sum_shift);
                    gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                    gw[sum_off + 1] = 1;
                    let av = avg_kind.extract_f64(raw, avg_shift);
                    gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
                },
            ),
            InlineFastPlan::CountStarSumI64 {
                count_off,
                sum_off,
                sum_shift,
                sum_kind,
            } => self.probe_and_update_stream(
                (keys, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    gw[count_off] = gw[count_off].wrapping_add(1);
                    let sv = sum_kind.extract_i64(raw, sum_shift);
                    gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                    gw[sum_off + 1] = 1;
                },
            ),
            InlineFastPlan::CountStarAvg {
                count_off,
                avg_sum_off,
                avg_shift,
                avg_kind,
            } => self.probe_and_update_stream(
                (keys, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    gw[count_off] = gw[count_off].wrapping_add(1);
                    let av = avg_kind.extract_f64(raw, avg_shift);
                    gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
                },
            ),
            InlineFastPlan::SumI64Only {
                sum_off,
                sum_shift,
                sum_kind,
            } => self.probe_and_update_stream(
                (keys, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    let sv = sum_kind.extract_i64(raw, sum_shift);
                    gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                    gw[sum_off + 1] = 1;
                },
            ),
            InlineFastPlan::Generic => {
                let aggs = ctx.aggs;
                let agg_to_col = &ctx.scatter_spec.agg_to_col;
                let num_aggs = aggs.len();
                self.probe_and_update_stream(
                    (keys, inline.key_mask),
                    ctx,
                    tracked,
                    base_bytes,
                    prev_alloc,
                    |acc_words, word_layout, slot, i| {
                        if num_aggs > 0 {
                            let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                            let raw = keys[i].as_u128_raw();
                            inline.update_group_words_generic(
                                gw,
                                raw,
                                aggs,
                                agg_to_col,
                                word_layout,
                            );
                        }
                    },
                )
            }
        }
    }

    /// Merges one borrowed [`ScatteredSlice`] into `self` using inline-payload
    /// register extraction (when `scatter_spec.inline_payload` is active),
    /// inline 1-word updates for single-`CountStar`, or inline row-wise
    /// [`AccWordLayout::update_from_scatter`] right after `probe_or_insert`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_scattered_slice(
        &mut self,
        sp: ScatteredSlice<'_, K>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let aggs = ctx.aggs;
        let scatter_spec = ctx.scatter_spec;
        let store = ctx.store;
        let num_aggs = aggs.len();
        if let Some(inline) = &scatter_spec.inline_payload {
            return self
                .merge_scattered_inline(sp.keys, inline, ctx, tracked, base_bytes, prev_alloc);
        }
        let is_single_count_star = num_aggs == 1 && matches!(aggs[0], AggKind::CountStar);
        let has_rle = !sp.run_lens.is_empty();
        if is_single_count_star {
            self.probe_and_update_stream(
                (sp.keys, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let rl = if has_rle {
                        u64::from(sp.run_lens[i])
                    } else {
                        1
                    };
                    acc_words[slot] = acc_words[slot].wrapping_add(rl);
                },
            )
        } else {
            self.probe_and_update_stream(
                (sp.keys, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, word_layout, slot, i| {
                    if num_aggs > 0 {
                        let rl = if has_rle {
                            u64::from(sp.run_lens[i])
                        } else {
                            1
                        };
                        let stride = word_layout.stride;
                        let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                        for (ai, kind) in aggs.iter().enumerate() {
                            let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                            word_layout.update_from_scatter(gw, ai, kind, col, (i, rl), store);
                        }
                    }
                },
            )
        }
    }

    /// Merges flushed and raw scattered chunks into `self`, stream-freeing
    /// drained chunks and releasing ingest reservations when `release_ingest` is `true`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_chunks(
        &mut self,
        mut flushed: Vec<FlushedPart<K>>,
        mut scattered: Vec<PartitionScatter<K>>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        release_ingest: bool,
    ) -> DataFusionResult<()> {
        let mut prev_alloc = self.allocated_bytes();
        for chunk in flushed.drain(..) {
            let freed = chunk.allocated_bytes();
            self.merge_flushed_chunk(&chunk, ctx, tracked, base_bytes, &mut prev_alloc)?;
            drop(chunk);
            if release_ingest {
                ctx.ingest_res.release(freed);
            }
        }
        for sp in scattered.drain(..) {
            let freed = sp.allocated_bytes();
            self.merge_scattered_chunk(&sp, ctx, tracked, base_bytes, &mut prev_alloc)?;
            drop(sp);
            if release_ingest {
                ctx.ingest_res.release(freed);
            }
        }
        Ok(())
    }

    /// Deduplicates grouped `COUNT(DISTINCT)` chunks into `self`, enabling
    /// inner 64-sub-bucket parallelism only when this partition/bucket is
    /// mathematically skewed (`part_pairs >= 512K && part_pairs * NUM_PARTITIONS > total_pairs * 2`)
    /// so uniform queries never oversubscribe OS threads.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if memory reservation
    /// hits the task pool limit.
    pub(crate) fn apply_distinct(
        &mut self,
        distinct: Vec<(usize, DistinctPartitionChunks<K>, usize)>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        release_ingest: bool,
    ) -> DataFusionResult<()> {
        let ingest_opt = release_ingest.then_some(ctx.ingest_res);
        let stride = self.word_layout.stride;
        for (agg_idx, dchunks, total_distinct_pairs) in distinct {
            let part_pairs = dchunks.total_pairs();
            let is_skewed = part_pairs >= DISTINCT_PARALLEL_THRESHOLD
                && part_pairs.saturating_mul(NUM_PARTITIONS)
                    > total_distinct_pairs.saturating_mul(2);
            let parallel_threshold = if is_skewed {
                DISTINCT_PARALLEL_THRESHOLD
            } else {
                usize::MAX
            };
            let agg_off = self.word_layout.offsets[agg_idx];
            let mut prev_alloc = self.allocated_bytes();
            dchunks.dedup_with_threshold(
                ctx.store,
                ctx.hasher,
                ctx.memory_pool,
                ingest_opt,
                parallel_threshold,
                |k, delta| {
                    let h = k.hash_key(ctx.store, ctx.hasher);
                    let (slot, inserted) =
                        self.probe_or_insert(k, h, ctx.aggs, ctx.store, ctx.hasher);
                    let gw = &mut self.acc_words[slot * stride..(slot + 1) * stride];
                    AccWordLayout::add_count(gw, agg_off, delta);
                    if inserted {
                        let cur_alloc = self.allocated_bytes();
                        if cur_alloc > prev_alloc {
                            prev_alloc = cur_alloc;
                            tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    /// Emits finalized groups for a direct-path partition (with optional `HAVING`
    /// filtering, `NULL` side group, and zero-alloc Top-K).
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if memory reservation,
    /// key decoding, or `RecordBatch` construction fails.
    pub(crate) fn emit_results(
        self,
        null_group: Option<Vec<AccSlot>>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        let MergeContext {
            aggs,
            mode,
            having,
            top_k,
            num_key_cols,
            store,
            output_schema,
            ..
        } = *ctx;
        let num_aggs = aggs.len();
        let stride = self.word_layout.stride;
        let mut row_scratch = Vec::with_capacity(num_aggs);
        if let Some(spec) = top_k {
            let mut heap: StreamingTopK<Option<K>> = StreamingTopK::new(spec, num_key_cols, aggs);
            if let Some(null_accs) = null_group {
                heap.push_candidate(
                    None,
                    &null_accs,
                    |ci| key_sort_val(None, ci),
                    store,
                    tracked,
                    base_bytes,
                )?;
            }
            let mut primary_gate = heap.primary_word_threshold();
            for (gi, &k) in self.keys.iter().enumerate() {
                let gw = if stride > 0 {
                    &self.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                if let Some(gate) = primary_gate
                    && gate.rejects_words(gw, &self.word_layout)
                {
                    continue;
                }
                self.word_layout.unpack_group(gw, aggs, &mut row_scratch);
                if !having.is_empty() && !matches_all_having(having, &row_scratch, aggs) {
                    continue;
                }
                heap.push_candidate(
                    Some(k),
                    &row_scratch,
                    |ci| key_sort_val(Some(k), ci),
                    store,
                    tracked,
                    base_bytes,
                )?;
                primary_gate = heap.primary_word_threshold();
            }
            let (top_keys, top_accs) = heap.finish();
            if top_keys.is_empty() {
                return Ok(Vec::new());
            }
            let num_groups = top_keys.len();
            let key_arrays = decode_keys(&top_keys)?;
            return build_output_batches(
                output_schema,
                key_arrays,
                aggs,
                mode,
                &top_accs,
                num_groups,
                store,
            );
        }
        let mut out_keys: Vec<Option<K>> =
            Vec::with_capacity(self.keys.len() + usize::from(null_group.is_some()));
        let mut out_accs: Vec<AccSlot> =
            Vec::with_capacity((self.keys.len() + usize::from(null_group.is_some())) * num_aggs);
        let out_buf_bytes = out_keys.capacity() * size_of::<Option<K>>()
            + out_accs.capacity() * size_of::<AccSlot>();
        tracked.sync(base_bytes.saturating_add(out_buf_bytes))?;
        if let Some(null_accs) = null_group {
            out_keys.push(None);
            out_accs.extend_from_slice(&null_accs);
        }
        if having.is_empty() {
            for (gi, &k) in self.keys.iter().enumerate() {
                out_keys.push(Some(k));
                let gw = if stride > 0 {
                    &self.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                self.word_layout.unpack_group(gw, aggs, &mut row_scratch);
                out_accs.extend_from_slice(&row_scratch);
            }
        } else {
            for (gi, &k) in self.keys.iter().enumerate() {
                let gw = if stride > 0 {
                    &self.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                self.word_layout.unpack_group(gw, aggs, &mut row_scratch);
                if matches_all_having(having, &row_scratch, aggs) {
                    out_keys.push(Some(k));
                    out_accs.extend_from_slice(&row_scratch);
                }
            }
        }
        if out_keys.is_empty() {
            return Ok(Vec::new());
        }
        let num_groups = out_keys.len();
        let key_arrays = decode_keys(&out_keys)?;
        build_output_batches(
            output_schema,
            key_arrays,
            aggs,
            mode,
            &out_accs,
            num_groups,
            store,
        )
    }
}
