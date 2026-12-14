//! Late global count-only reduction, boundary lexical tie-breaking, and Arrow
//! [`RecordBatch`] output emission for compact fingerprint-count Top-K
//! execution.

use super::{
    Arc, ArrayRef, BinaryBuilder, BinaryHeap, BinaryViewBuilder, CancellationToken,
    CompactConfirmedWinner, CompactTopKCandidate, CompactWinnerHeapEntry, CompactWorkerRegistry,
    DataFusionError, DataFusionResult, DataType, DictGroupAggKind, DictTopKSpec, FusedReservation,
    INLINE_STR_MAX, Int64Builder, LargeBinaryBuilder, LargeStringBuilder, MemoryPool, Ordering,
    RADIX_CANCEL_POLL_MASK, RecordBatch, SchemaRef, StringBuilder, StringViewBuilder,
    compact_winners_allocated_bytes,
};
#[cfg(test)]
use super::{
    AtomicOrdering, COMPACT_FALLBACK_DICT_SLOT, CompactTopKRenderMetrics, DictValuesSlice,
};

/// Records the maximum compressed restart-block entries decoded for a touched
/// [`DictValuesSlice::FrontCodedFingerprints`] dictionary in test metrics.
#[cfg(test)]
pub(super) fn record_front_coded_restart_metric(
    workers: &[CompactWorkerRegistry],
    worker_idx: u32,
    dict_slot: u32,
    metrics: &CompactTopKRenderMetrics,
) {
    if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
        return;
    }
    if let Some(DictValuesSlice::FrontCodedFingerprints(entry)) = workers
        .get(worker_idx as usize)
        .and_then(|w| w.registry.dicts().get(dict_slot as usize))
    {
        metrics.max_compressed_restart_entries.fetch_max(
            entry.max_decoded_compressed_views_per_call(),
            AtomicOrdering::Relaxed,
        );
    }
}

/// Borrowed execution context for [`reduce_and_emit_compact_top_k_candidates`].
pub(crate) struct CompactLateReduceCtx<'a> {
    /// Per-worker dictionary/fallback registries kept alive until after global
    /// survivor rendering completes.
    pub(crate) workers: &'a [CompactWorkerRegistry],
    /// Output emission options (null counts, aggregates, Top-K spec, schema).
    pub(crate) opts: &'a CompactEmitOpts<'a>,
    /// Optional caller-owned Vortex execution context for deferred single-block
    /// front-coded dictionary decoding.
    pub(crate) exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Optional cooperative cancellation token.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pub(crate) pool: &'a Arc<dyn MemoryPool>,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    pub(crate) render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Computes the exact global `k`-th largest count threshold across
/// `candidates` and the optional `NULL` group (`null_sort_count`) in O(N) time
/// with zero string decoding.
fn resolve_global_threshold(
    candidates: &mut [CompactTopKCandidate],
    k: usize,
    has_null: bool,
    null_sort_count: u64,
) -> u64 {
    if !has_null {
        candidates.select_nth_unstable_by(k - 1, |a, b| b.count.cmp(&a.count));
        return candidates[k - 1].count;
    }
    if k == 1 {
        let max_non_null = candidates.iter().map(|c| c.count).max().unwrap_or(0);
        return max_non_null.max(null_sort_count);
    }
    candidates.select_nth_unstable_by(k - 1, |a, b| b.count.cmp(&a.count));
    let c_k = candidates[k - 1].count;
    let c_km1 = candidates[..k - 1]
        .iter()
        .map(|c| c.count)
        .min()
        .unwrap_or(u64::MAX);
    null_sort_count.clamp(c_k, c_km1)
}

/// Allocates an owned key buffer copy of `bytes` after pre-admitting its exact
/// capacity against `render_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `render_res` or the
/// allocator refuses the key buffer.
fn alloc_owned_winner_key(
    bytes: &[u8],
    base_bytes: usize,
    block_cap_bound: usize,
    render_res: &mut FusedReservation,
    err_label: &str,
) -> DataFusionResult<Vec<u8>> {
    render_res.sync_exact(
        base_bytes
            .saturating_add(block_cap_bound)
            .saturating_add(bytes.len()),
    )?;
    let mut key_bytes = Vec::new();
    key_bytes
        .try_reserve_exact(bytes.len())
        .map_err(|e| DataFusionError::ResourcesExhausted(format!("{err_label}: {e}")))?;
    key_bytes.extend_from_slice(bytes);
    Ok(key_bytes)
}

/// Drains `heap` into an exact-capacity `Vec<CompactConfirmedWinner>`,
/// admitting the simultaneous overlap of `heap` and output vector before
/// allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `render_res` or the
/// allocator refuses the output vector.
fn drain_winner_heap_reserved(
    heap: BinaryHeap<CompactWinnerHeapEntry>,
    heap_bytes: usize,
    payload_bytes: usize,
    block_cap: usize,
    render_res: &mut FusedReservation,
) -> DataFusionResult<Vec<CompactConfirmedWinner>> {
    let out_len = heap.len();
    let out_vec_bytes = out_len.saturating_mul(size_of::<CompactConfirmedWinner>());
    render_res.sync_exact(
        heap_bytes
            .saturating_add(payload_bytes)
            .saturating_add(block_cap)
            .saturating_add(out_vec_bytes),
    )?;
    let mut out = Vec::new();
    out.try_reserve_exact(out_len).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact boundary winner output allocation failed: {e}"
        ))
    })?;
    for entry in heap {
        out.push(entry.winner);
    }
    render_res.sync_exact(
        out.capacity()
            .saturating_mul(size_of::<CompactConfirmedWinner>())
            .saturating_add(payload_bytes)
            .saturating_add(block_cap),
    )?;
    Ok(out)
}

/// Selects the lexically best `needed` candidates from `boundary_ties` (all
/// sharing `count == threshold`) using a bounded max-heap and reusable
/// `block_buf`, allocating owned `Vec<u8>` bytes only for entries that enter
/// the bounded heap.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or
/// propagates dictionary lookup errors.
fn select_boundary_tie_winners(
    boundary_ties: &[CompactTopKCandidate],
    needed: usize,
    key_descending: bool,
    ctx: &mut CompactLateReduceCtx<'_>,
    block_buf: &mut Vec<u8>,
    render_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<CompactConfirmedWinner>, usize)> {
    let heap_cap = needed.saturating_add(1);
    let heap_bytes = heap_cap.saturating_mul(size_of::<CompactWinnerHeapEntry>());
    render_res.sync_exact(heap_bytes.saturating_add(block_buf.capacity()))?;
    let mut heap_buf: Vec<CompactWinnerHeapEntry> = Vec::new();
    heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact boundary tie heap allocation failed: {e}"
        ))
    })?;
    let mut heap: BinaryHeap<CompactWinnerHeapEntry> = BinaryHeap::from(heap_buf);
    let mut payload_bytes = 0_usize;

    for (idx, &cand) in boundary_ties.iter().enumerate() {
        if (idx & RADIX_CANCEL_POLL_MASK) == 0
            && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let old_block_cap = block_buf.capacity();
        let mut block_cap_bound = old_block_cap;
        let base_bytes = heap_bytes.saturating_add(payload_bytes);
        let bytes = ctx.workers[cand.worker_idx as usize].resolve_bytes_into(
            cand.dict_slot,
            cand.code,
            &mut inline_buf,
            block_buf,
            ctx.exec_ctx.as_deref_mut(),
            &mut |peak_block_bytes| {
                block_cap_bound = block_cap_bound.max(peak_block_bytes);
                render_res.sync_exact(base_bytes.saturating_add(peak_block_bytes))
            },
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.tie_comparison_decodes
                .fetch_add(1, AtomicOrdering::Relaxed);
            record_front_coded_restart_metric(ctx.workers, cand.worker_idx, cand.dict_slot, m);
        }

        let should_insert = if heap.len() < needed {
            true
        } else if let Some(worst) = heap.peek() {
            if key_descending {
                bytes > worst.winner.key_bytes.as_slice()
            } else {
                bytes < worst.winner.key_bytes.as_slice()
            }
        } else {
            false
        };
        if !should_insert {
            if block_buf.capacity() != old_block_cap {
                render_res.sync_exact(base_bytes.saturating_add(block_buf.capacity()))?;
            }
            continue;
        }

        let key_bytes = alloc_owned_winner_key(
            bytes,
            base_bytes,
            block_cap_bound,
            render_res,
            "compact boundary winner key allocation failed",
        )?;
        let added_cap = key_bytes.capacity();
        if heap.len() == needed
            && let Some(evicted) = heap.pop()
        {
            payload_bytes = payload_bytes.saturating_sub(evicted.winner.key_bytes.capacity());
        }
        payload_bytes = payload_bytes.saturating_add(added_cap);
        heap.push(CompactWinnerHeapEntry {
            winner: CompactConfirmedWinner {
                key_bytes,
                count: cand.count,
            },
            key_descending,
        });
        render_res.sync_exact(
            heap_bytes
                .saturating_add(payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
    }

    let out = drain_winner_heap_reserved(
        heap,
        heap_bytes,
        payload_bytes,
        block_buf.capacity(),
        render_res,
    )?;
    Ok((out, payload_bytes))
}

/// Runs global count-only elimination on `all_candidates` with zero string
/// decoding, partitioning survivors in-place into `[0..strict_end]` and
/// boundary ties `[strict_end..]`.
///
/// Returns `(strict_end, boundary_non_null_needed, global_threshold)`.
fn partition_global_candidates(
    all_candidates: &mut Vec<CompactTopKCandidate>,
    k: usize,
    has_null: bool,
    null_sort_count: u64,
    key_nulls_first: bool,
    #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
) -> (usize, usize, Option<u64>) {
    let total_groups = all_candidates.len().saturating_add(usize::from(has_null));
    if total_groups <= k {
        return (all_candidates.len(), 0_usize, None);
    }
    let threshold = resolve_global_threshold(all_candidates, k, has_null, null_sort_count);
    let before_len = all_candidates.len();
    all_candidates.retain(|c| c.count >= threshold);
    #[cfg(test)]
    if let Some(m) = render_metrics {
        m.globally_eliminated_candidates.fetch_add(
            before_len.saturating_sub(all_candidates.len()),
            AtomicOrdering::Relaxed,
        );
    }
    #[cfg(not(test))]
    let _ = before_len;

    // Partition remaining candidates in-place into `[0..strict_end]`
    // (`count > threshold`) and `[strict_end..]` (`count == threshold`).
    let mut strict_end = 0_usize;
    for idx in 0..all_candidates.len() {
        if all_candidates[idx].count > threshold {
            all_candidates.swap(strict_end, idx);
            strict_end += 1;
        }
    }
    let boundary_len = all_candidates.len() - strict_end;
    let null_strict = has_null && null_sort_count > threshold;
    let null_on_boundary = has_null && null_sort_count == threshold;
    let slots_left = k
        .saturating_sub(strict_end)
        .saturating_sub(usize::from(null_strict));

    let boundary_needed = if null_on_boundary && key_nulls_first {
        slots_left.saturating_sub(1).min(boundary_len)
    } else {
        slots_left.min(boundary_len)
    };

    if boundary_len <= boundary_needed {
        // All boundary candidates survive without lexical tie-breaking.
        (all_candidates.len(), 0_usize, Some(threshold))
    } else {
        (strict_end, boundary_needed, Some(threshold))
    }
}

/// Reserves vector growth on `final_winners` and renders owned key payloads
/// for every strictly surviving candidate in `strict_candidates`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
/// propagates dictionary decode errors.
fn render_strict_winners(
    strict_candidates: &[CompactTopKCandidate],
    final_winners: &mut Vec<CompactConfirmedWinner>,
    mut winners_payload_bytes: usize,
    ctx: &mut CompactLateReduceCtx<'_>,
    block_buf: &mut Vec<u8>,
    render_res: &mut FusedReservation,
    #[cfg(test)] global_threshold: Option<u64>,
) -> DataFusionResult<()> {
    let target_winners_len = final_winners.len().saturating_add(strict_candidates.len());
    if target_winners_len > final_winners.capacity() {
        let old_vec_bytes = final_winners
            .capacity()
            .saturating_mul(size_of::<CompactConfirmedWinner>());
        let next_vec_bytes = target_winners_len.saturating_mul(size_of::<CompactConfirmedWinner>());
        // Admit old + new vector overlap before reallocating `final_winners`.
        render_res.sync_exact(
            old_vec_bytes
                .saturating_add(next_vec_bytes)
                .saturating_add(winners_payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
        final_winners
            .try_reserve_exact(target_winners_len - final_winners.len())
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact surviving winners allocation failed: {e}"
                ))
            })?;
    }
    let winners_vec_bytes = final_winners
        .capacity()
        .saturating_mul(size_of::<CompactConfirmedWinner>());
    render_res.sync_exact(
        winners_vec_bytes
            .saturating_add(winners_payload_bytes)
            .saturating_add(block_buf.capacity()),
    )?;

    for (idx, &cand) in strict_candidates.iter().enumerate() {
        if (idx & RADIX_CANCEL_POLL_MASK) == 0
            && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let mut block_cap_bound = block_buf.capacity();
        let base_bytes = winners_vec_bytes.saturating_add(winners_payload_bytes);
        let bytes = ctx.workers[cand.worker_idx as usize].resolve_bytes_into(
            cand.dict_slot,
            cand.code,
            &mut inline_buf,
            block_buf,
            ctx.exec_ctx.as_deref_mut(),
            &mut |peak_block_bytes| {
                block_cap_bound = block_cap_bound.max(peak_block_bytes);
                render_res.sync_exact(base_bytes.saturating_add(peak_block_bytes))
            },
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.output_payload_renderings
                .fetch_add(1, AtomicOrdering::Relaxed);
            if global_threshold.is_some_and(|t| cand.count < t) {
                m.eliminated_output_renderings
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            record_front_coded_restart_metric(ctx.workers, cand.worker_idx, cand.dict_slot, m);
        }
        let key_bytes = alloc_owned_winner_key(
            bytes,
            base_bytes,
            block_cap_bound,
            render_res,
            "compact surviving winner key allocation failed",
        )?;
        winners_payload_bytes = winners_payload_bytes.saturating_add(key_bytes.capacity());
        final_winners.push(CompactConfirmedWinner {
            key_bytes,
            count: cand.count,
        });
        render_res.sync_exact(
            winners_vec_bytes
                .saturating_add(winners_payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
    }
    Ok(())
}

/// Reduces key-disjoint [`CompactTopKCandidate`]s globally by count first,
/// eliminating every candidate strictly below the global `K`-th count
/// threshold with zero string decoding, resolves lexical ties only on the
/// `K`-th count boundary when required, renders output string payloads only
/// for the `<= K` final global survivors, and emits the final [`RecordBatch`]
/// in exact `(count DESC, key_tie_break)` order.
///
/// Consumes `all_candidates` and releases `all_candidates_res` as soon as
/// global survivor rendering completes, retaining emitted batch bytes on
/// `output_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
/// propagates dictionary decode / Arrow batch errors.
pub(crate) fn reduce_and_emit_compact_top_k_candidates(
    mut all_candidates: Vec<CompactTopKCandidate>,
    all_candidates_res: FusedReservation,
    mut ctx: CompactLateReduceCtx<'_>,
    output_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let top_k = ctx.opts.top_k;
    let k = top_k.limit;
    if k == 0 {
        drop(all_candidates);
        drop(all_candidates_res);
        return Ok(RecordBatch::new_empty(Arc::clone(ctx.opts.output_schema)));
    }
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let has_null = ctx.opts.has_null_group || ctx.opts.total_null_count > 0;
    if all_candidates.is_empty() && !has_null {
        drop(all_candidates);
        drop(all_candidates_res);
        return Ok(RecordBatch::new_empty(Arc::clone(ctx.opts.output_schema)));
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::oracle::vortex_engine::german_str::record_aggregate_render(!all_candidates.is_empty());
    let null_sort_count = if has_null {
        match ctx.opts.aggs.get(top_k.count_agg_idx) {
            Some(DictGroupAggKind::CountStar) => ctx.opts.total_null_count,
            Some(DictGroupAggKind::CountSameCol) => 0,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "compact Top-K count_agg_idx={} is not a COUNT aggregate",
                    top_k.count_agg_idx
                )));
            }
        }
    } else {
        0
    };
    let (key_descending, key_nulls_first) = top_k.key_tie_break.unwrap_or((false, false));

    let (strict_end, boundary_non_null_needed, global_threshold) = partition_global_candidates(
        &mut all_candidates,
        k,
        has_null,
        null_sort_count,
        key_nulls_first,
        #[cfg(test)]
        ctx.render_metrics,
    );
    #[cfg(not(test))]
    let _ = global_threshold;

    let mut render_res = FusedReservation::new("FusedDictGroupExec[compact_late_render]", ctx.pool);
    let mut block_buf: Vec<u8> = Vec::new();

    let (mut final_winners, winners_payload_bytes) = if boundary_non_null_needed > 0 {
        let (boundary_winners, boundary_payload) = select_boundary_tie_winners(
            &all_candidates[strict_end..],
            boundary_non_null_needed,
            key_descending,
            &mut ctx,
            &mut block_buf,
            &mut render_res,
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            for w in &boundary_winners {
                m.output_payload_renderings
                    .fetch_add(1, AtomicOrdering::Relaxed);
                if global_threshold.is_some_and(|t| w.count < t) {
                    m.eliminated_output_renderings
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
            }
        }
        (boundary_winners, boundary_payload)
    } else {
        (Vec::new(), 0_usize)
    };

    render_strict_winners(
        &all_candidates[..strict_end],
        &mut final_winners,
        winners_payload_bytes,
        &mut ctx,
        &mut block_buf,
        &mut render_res,
        #[cfg(test)]
        global_threshold,
    )?;

    // Release raw candidate list and temporary block decode scratch BEFORE
    // materializing the final output Arrow RecordBatch.
    drop(all_candidates);
    drop(all_candidates_res);
    drop(block_buf);
    render_res.sync_exact(compact_winners_allocated_bytes(&final_winners))?;

    let batch = merge_and_emit_compact_top_k(final_winners, ctx.opts, output_res)?;
    drop(render_res);
    Ok(batch)
}

/// Borrowed output emission options for [`merge_and_emit_compact_top_k`].
pub(crate) struct CompactEmitOpts<'a> {
    /// Total `NULL` row count across all workers (`0` when `CountSameCol`-only
    /// or no `NULL`s).
    pub(crate) total_null_count: u64,
    /// Whether at least one SQL `NULL` key was observed (tracked independently
    /// of [`Self::total_null_count`] so `COUNT(key)` emits `(NULL, 0)`).
    pub(crate) has_null_group: bool,
    /// Ordered grouped count aggregates matching `output_schema` columns `1..`.
    pub(crate) aggs: &'a [DictGroupAggKind],
    /// Count-descending Top-K specification.
    pub(crate) top_k: DictTopKSpec,
    /// Exact Arrow output schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// Exact Arrow output [`DataType`] of the group key column.
    pub(crate) key_output_type: &'a DataType,
}

/// Validates and feeds each UTF-8 candidate key into `append_opt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if any candidate key contains
/// invalid UTF-8.
fn for_each_compact_utf8(
    candidates: &[(Option<Vec<u8>>, u64, u64)],
    mut append_opt: impl FnMut(Option<&str>),
) -> DataFusionResult<()> {
    for (k, _, _) in candidates {
        match k {
            Some(bytes) => {
                let s = std::str::from_utf8(bytes).map_err(|e| {
                    DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                })?;
                append_opt(Some(s));
            }
            None => append_opt(None),
        }
    }
    Ok(())
}

/// Builds the Arrow key column for sorted compact Top-K `candidates`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 or
/// [`DataFusionError::NotImplemented`] for an unsupported key [`DataType`].
fn emit_compact_key_column(
    candidates: &[(Option<Vec<u8>>, u64, u64)],
    payload_bytes: usize,
    key_output_type: &DataType,
) -> DataFusionResult<ArrayRef> {
    let num_rows = candidates.len();
    match key_output_type {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(num_rows, payload_bytes);
            for_each_compact_utf8(candidates, |opt| builder.append_option(opt))?;
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(num_rows, payload_bytes);
            for_each_compact_utf8(candidates, |opt| builder.append_option(opt))?;
            Ok(Arc::new(builder.finish()))
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(num_rows);
            for_each_compact_utf8(candidates, |opt| builder.append_option(opt))?;
            Ok(Arc::new(builder.finish()))
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in candidates {
                builder.append_option(k.as_deref());
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in candidates {
                builder.append_option(k.as_deref());
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(num_rows);
            for (k, _, _) in candidates {
                builder.append_option(k.as_deref());
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::NotImplemented(format!(
            "unsupported compact Top-K key output type: {other:?}"
        ))),
    }
}

/// Appends the `COUNT(*)` / `COUNT(col)` Arrow columns for `candidates` into
/// `columns`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `aggs` contains a non-COUNT
/// aggregate.
fn append_compact_count_columns(
    candidates: &[(Option<Vec<u8>>, u64, u64)],
    aggs: &[DictGroupAggKind],
    columns: &mut Vec<ArrayRef>,
) -> DataFusionResult<()> {
    let num_rows = candidates.len();
    for kind in aggs {
        let mut builder = Int64Builder::with_capacity(num_rows);
        for (key_opt, _, raw_count) in candidates {
            let val = match (key_opt.is_some(), kind) {
                (true, DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol)
                | (false, DictGroupAggKind::CountStar) => *raw_count,
                (false, DictGroupAggKind::CountSameCol) => 0,
                _ => {
                    return Err(DataFusionError::Internal(
                        "non-COUNT aggregate in compact Top-K emission".to_owned(),
                    ));
                }
            };
            builder.append_value(i64::try_from(val).unwrap_or(i64::MAX));
        }
        columns.push(Arc::new(builder.finish()));
    }
    Ok(())
}

/// Merges key-disjoint exact [`CompactConfirmedWinner`]s from all owner
/// partitions plus the optional global `NULL` group (`opts.has_null_group ||
/// opts.total_null_count > 0`) into the final Top-`opts.top_k.limit`
/// [`RecordBatch`] in exact `(count DESC, key_tie_break)` order, pre-admitting
/// and retaining emitted batch bytes on `output_res`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on memory-pool refusal, UTF-8 validation error,
/// unsupported key output type, or `RecordBatch::try_new` failure.
pub(crate) fn merge_and_emit_compact_top_k(
    partition_winners: Vec<CompactConfirmedWinner>,
    opts: &CompactEmitOpts<'_>,
    output_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let top_k = opts.top_k;
    let aggs = opts.aggs;
    let output_schema = opts.output_schema;

    if top_k.limit == 0 {
        return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
    }
    let (key_descending, key_nulls_first) = top_k.key_tie_break.unwrap_or((false, false));

    // Pre-admit candidate sorting vector header before allocating.
    let cand_cap = partition_winners.len().saturating_add(1);
    let cand_vec_bytes = cand_cap.saturating_mul(size_of::<(Option<Vec<u8>>, u64, u64)>());
    output_res.sync_exact(cand_vec_bytes)?;

    // Represent global candidates with `Option<Vec<u8>>` (`None` = SQL NULL)
    // and primary sort count derived from `aggs[top_k.count_agg_idx]`.
    let mut candidates: Vec<(Option<Vec<u8>>, u64, u64)> = Vec::with_capacity(cand_cap);
    for w in partition_winners {
        // For any non-null key, both `CountStar` and `CountSameCol` equal `w.count`.
        candidates.push((Some(w.key_bytes), w.count, w.count));
    }
    if opts.has_null_group || opts.total_null_count > 0 {
        let null_sort_count = match aggs.get(top_k.count_agg_idx) {
            Some(DictGroupAggKind::CountStar) => opts.total_null_count,
            Some(DictGroupAggKind::CountSameCol) => 0,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "compact Top-K count_agg_idx={} is not a COUNT aggregate",
                    top_k.count_agg_idx
                )));
            }
        };
        candidates.push((None, null_sort_count, opts.total_null_count));
    }

    if candidates.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
    }

    candidates.sort_unstable_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if key_nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if key_nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(ka), Some(kb)) => {
                if key_descending {
                    kb.cmp(ka)
                } else {
                    ka.cmp(kb)
                }
            }
        })
    });
    candidates.truncate(top_k.limit);

    let num_rows = candidates.len();
    let payload_bytes: usize = candidates
        .iter()
        .map(|(k, _, _)| k.as_ref().map_or(0, Vec::len))
        .sum();
    let est_bytes = payload_bytes
        .saturating_add(num_rows.saturating_mul(16 + aggs.len().saturating_mul(8)))
        .saturating_add(num_rows.div_ceil(8))
        .saturating_add(256);
    output_res.sync_exact(cand_vec_bytes.saturating_add(est_bytes))?;

    let key_col = emit_compact_key_column(&candidates, payload_bytes, opts.key_output_type)?;
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(1 + aggs.len());
    columns.push(key_col);
    append_compact_count_columns(&candidates, aggs, &mut columns)?;

    let batch = RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok(batch)
}
