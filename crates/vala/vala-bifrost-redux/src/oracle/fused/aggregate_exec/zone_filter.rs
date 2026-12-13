/// Appends a mixed-zone row range `range` into `mixed_ranges`, coalescing with
/// the immediately preceding range when contiguous and pre-admitting worst-case
/// geometric capacity growth on `file_res` BEFORE pushing.
///
/// Returns `false` if `file_res` cannot admit the growth.
#[inline]
fn push_coalesced_range(
    mixed_ranges: &mut Vec<Range<u64>>,
    range: Range<u64>,
    file_res: &mut FusedReservation,
) -> bool {
    if range.start >= range.end {
        return true;
    }
    if let Some(last) = mixed_ranges.last_mut()
        && last.end == range.start
    {
        last.end = range.end;
        return true;
    }
    if mixed_ranges.len() == mixed_ranges.capacity() {
        let cur_cap = mixed_ranges.capacity();
        let next_cap = cur_cap.saturating_mul(2).max(4);
        let delta_bytes = next_cap
            .saturating_sub(cur_cap)
            .saturating_mul(size_of::<Range<u64>>());
        if file_res
            .sync_exact(file_res.reserved().saturating_add(delta_bytes))
            .is_err()
        {
            return false;
        }
    }
    mixed_ranges.push(range);
    true
}

/// Walks `layout` slot-by-slot for `SELECT COUNT(*) ... WHERE col <> 0`,
/// accumulating exact counts for all-zero (`0`) and all-nonzero
/// (`zone_rows - null_count`) zones into `exact_count` and collecting only
/// mixed/unknown zones into `mixed_ranges` (pre-admitting stats decode and
/// range-vector growth on `file_res` BEFORE allocating).
///
/// Returns `Ok(true)` when `layout` has complete contiguous `Zoned` coverage of
/// `layout.row_count()`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
/// Per-column state threaded through [`crate::vortex::evidence::visit_zoned_spans_async`]
/// by [`walk_not_eq_zero_zoned`].
struct NotEqZeroZonedWalkCtx<'a> {
    /// Opened Vortex file backing the column's `Zoned` stats segments.
    opened: &'a vortex::file::VortexFile,
    /// Vortex session for executing decoded stats arrays.
    session: &'a VortexSession,
    /// Exact count of non-zero rows from fully classified zones.
    exact_count: &'a mut u64,
    /// Coalesced file-relative row ranges for mixed/unknown zones.
    mixed_ranges: &'a mut Vec<Range<u64>>,
    /// Per-file memory reservation governing stats decode scratch and ranges.
    file_res: &'a mut FusedReservation,
    /// Cooperative query cancellation token.
    cancel: &'a CancellationToken,
}

/// Processes one `Zoned` leaf span for [`walk_not_eq_zero_zoned`].
fn visit_not_eq_zero_zoned_span<'a>(
    ctx: &'a mut NotEqZeroZonedWalkCtx<'_>,
    span: crate::vortex::evidence::ZonedSpan<'a>,
) -> futures_util::future::BoxFuture<'a, DataFusionResult<bool>> {
    Box::pin(async move {
        let cancel = ctx.cancel;
        let opened = ctx.opened;
        let session = ctx.session;
        let exact_count = &mut *ctx.exact_count;
        let mixed_ranges = &mut *ctx.mixed_ranges;
        let file_res = &mut *ctx.file_res;
        let layout = span.layout;
        let row_offset = span.row_offset;
        let zone_len = span.zone_len;
        let nzones = span.nzones;
        let span_rows = span.row_count;

        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let Some((stats, prev_reserved)) =
            read_zoned_span_stats(layout, nzones, opened, session, file_res, cancel).await?
        else {
            return Ok(false);
        };
        let stats_delta = file_res.reserved().saturating_sub(prev_reserved);
        let mut exec = session.create_execution_ctx();
        let names = stats.names();
        let col_nullable = layout.dtype().is_nullable();
        let min_col = find_stats_col(names, &["min", "vortex.min", "vortex.bounded_min"])
            .and_then(|i| ExecutedIntCol::execute(stats.unmasked_field(i), &mut exec));
        let max_col = find_stats_col(names, &["max", "vortex.max", "vortex.bounded_max"])
            .and_then(|i| ExecutedIntCol::execute(stats.unmasked_field(i), &mut exec));
        let null_col = if col_nullable {
            find_stats_col(names, &["null_count", "vortex.null_count"])
                .and_then(|i| ExecutedIntCol::execute(stats.unmasked_field(i), &mut exec))
        } else {
            None
        };

        let span_end = row_offset.saturating_add(span_rows);
        let mut span_ok = true;
        for z in 0..nzones {
            let z_start = row_offset.saturating_add((z as u64).saturating_mul(zone_len as u64));
            let z_end = z_start.saturating_add(zone_len as u64).min(span_end);
            let z_rows = z_end.saturating_sub(z_start);
            if z_rows == 0 {
                continue;
            }
            let nc = if col_nullable {
                null_col
                    .as_ref()
                    .and_then(|c| c.get_i128(z))
                    .and_then(|v| u64::try_from(v).ok())
            } else {
                Some(0)
            };
            if nc == Some(z_rows) {
                // All-null zone: `NULL <> 0` is false for every row.
                continue;
            }
            let min_v = min_col.as_ref().and_then(|c| c.get_i128(z));
            let max_v = max_col.as_ref().and_then(|c| c.get_i128(z));
            if min_v == Some(0) && max_v == Some(0) {
                // All non-null values in this zone are 0.
                continue;
            }
            if (min_v.is_some_and(|m| m > 0) || max_v.is_some_and(|m| m < 0))
                && let Some(nulls) = nc
                && let Some(non_null) = z_rows.checked_sub(nulls)
            {
                // Every non-null value in this zone is strictly non-zero.
                *exact_count = exact_count.saturating_add(non_null);
                continue;
            }
            // Mixed or unknown zone: decode only this zone's row range.
            if !push_coalesced_range(mixed_ranges, z_start..z_end, file_res) {
                span_ok = false;
                break;
            }
        }
        drop(min_col);
        drop(max_col);
        drop(null_col);
        drop(stats);
        let _ = file_res.sync_exact(file_res.reserved().saturating_sub(stats_delta));
        Ok(span_ok)
    })
}

/// Walks every `Zoned` leaf span beneath `layout` via the canonical
/// [`crate::vortex::evidence::visit_zoned_spans_async`] walker for `col <> 0`,
/// accumulating exact non-zero counts and coalesced mixed-zone row ranges.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn walk_not_eq_zero_zoned(
    layout: &LayoutRef,
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    exact_count: &mut u64,
    mixed_ranges: &mut Vec<Range<u64>>,
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<bool> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut ctx = NotEqZeroZonedWalkCtx {
        opened,
        session,
        exact_count,
        mixed_ranges,
        file_res,
        cancel,
    };
    crate::vortex::evidence::visit_zoned_spans_async(
        layout,
        &mut ctx,
        &visit_not_eq_zero_zoned_span,
    )
    .await
}

/// Outcome of attempting to answer one file via exact `Zoned` / file stats.
enum FileZonedOutcome {
    /// Entire file answered with exact accumulator contribution (no scan needed),
    /// paired with the reservation keeping `acc` governed until merged & dropped.
    Exact(ScalarAggAccumulator, FusedReservation),
    /// Part of the file was answered (`acc`), and only `narrowed_file` (with
    /// `VortexAccessPlan` row ranges for mixed zones) must be scanned.
    Partial {
        /// Exact contribution from skipped all-zero / all-nonzero zones.
        acc: ScalarAggAccumulator,
        /// Reservation governing `acc` (and any retained mixed-range bytes) until
        /// merged and dropped.
        file_res: FusedReservation,
        /// Retained bytes for `narrowed_file`'s mixed-range `VortexAccessPlan`.
        mixed_ranges_bytes: usize,
        /// Original `group_idx` for scan metrics.
        group_idx: usize,
        /// File narrowed to ONLY mixed zones.
        narrowed_file: PartitionedFile,
    },
    /// File could not be answered from stats; scan it unchanged.
    Fallback(usize, PartitionedFile),
}
