// Included into `oracle/fused/grouped_exec.rs`: merge, reduction, and output
// emission for the [`CountWalk`] dictionary group engine.

/// Outcome of evaluating `spec.key_expr` on a SQL `NULL` source row.
#[derive(Default)]
struct NullSourceKeyOutcome {
    bytes: Option<Vec<u8>>,
    fp: Option<[u64; 2]>,
    fault: Option<String>,
}

/// Evaluates `spec.key_expr` on a 1-row SQL `NULL` input to detect non-null
/// derived keys such as `COALESCE(col, 'missing')`.
///
/// # Errors
///
/// Propagates builder/arrow extraction failures or [`CountWalkFallback`] when
/// non-null derived keys pair with non-`COUNT(*)` aggregates.
fn eval_null_source_key(
    spec: &FusedDictGroupSpec,
    native_prefix_pattern: Option<crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern>,
) -> DataFusionResult<NullSourceKeyOutcome> {
    if native_prefix_pattern.is_some() || spec.key_expr.is_none() {
        return Ok(NullSourceKeyOutcome::default());
    }
    let expr = spec.key_expr.as_ref().expect("checked");
    let col = build_engine_key_col_from_fn(1, spec.source_field.data_type(), 0, |_| None)?;
    match eval_expr_on_arrow_array(&col, &spec.source_field, expr) {
        Ok(out) => match arrow_bytes_at(&out, 0)? {
            Some(bytes) => {
                if !spec
                    .aggs
                    .iter()
                    .all(|a| matches!(a, DictGroupAggKind::CountStar))
                {
                    return Err(DataFusionError::External(Box::new(CountWalkFallback)));
                }
                let fp = crate::oracle::engine::key::fp128_bytes(bytes);
                Ok(NullSourceKeyOutcome {
                    bytes: Some(bytes.to_vec()),
                    fp: Some(fp),
                    fault: None,
                })
            }
            None => Ok(NullSourceKeyOutcome::default()),
        },
        Err(err) => Ok(NullSourceKeyOutcome {
            bytes: None,
            fp: None,
            fault: Some(err.to_string()),
        }),
    }
}

/// Worker-local accumulator for rows whose grouped key is SQL `NULL`.
struct NullGroupState {
    count_star: u64,
    count_nonnull: u64,
    len_sum: u128,
    len_min: u64,
    len_max: u64,
    min_rep: Option<crate::oracle::engine::key::CodeRepresentative>,
    min_bytes: Option<Vec<u8>>,
    max_rep: Option<crate::oracle::engine::key::CodeRepresentative>,
    max_bytes: Option<Vec<u8>>,
    res: Option<FusedReservation>,
}

impl Default for NullGroupState {
    fn default() -> Self {
        Self {
            count_star: 0,
            count_nonnull: 0,
            len_sum: 0,
            len_min: u64::MAX,
            len_max: 0,
            min_rep: None,
            min_bytes: None,
            max_rep: None,
            max_bytes: None,
            res: None,
        }
    }
}

impl NullGroupState {
    /// Constructs a [`NullGroupState`] whose owned extrema byte copies are admitted under `pool`.
    fn with_pool(
        name: impl Into<String>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Self {
        Self {
            res: Some(FusedReservation::new(name, pool)),
            ..Self::default()
        }
    }

    /// Adds `n` rows whose source column value is SQL `NULL`.
    fn add_source_nulls(&mut self, n: u64) {
        self.count_star = self.count_star.saturating_add(n);
    }

    /// Adds `count` rows whose source is non-null (`rep`, `len`, `orig_bytes`) and
    /// derived key is SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if extremum byte admission fails.
    fn add_derived_null_weighted(
        &mut self,
        rep: crate::oracle::engine::key::CodeRepresentative,
        count: u64,
        len: u64,
        orig_bytes: Option<&[u8]>,
    ) -> DataFusionResult<()> {
        if count == 0 {
            return Ok(());
        }
        update_null_extremum(
            &mut self.min_rep,
            &mut self.min_bytes,
            rep,
            orig_bytes,
            true,
            &mut self.res,
        )?;
        update_null_extremum(
            &mut self.max_rep,
            &mut self.max_bytes,
            rep,
            orig_bytes,
            false,
            &mut self.res,
        )?;
        self.count_star = self.count_star.saturating_add(count);
        self.count_nonnull = self.count_nonnull.saturating_add(count);
        self.len_sum = self
            .len_sum
            .saturating_add(u128::from(len).saturating_mul(u128::from(count)));
        self.len_min = self.len_min.min(len);
        self.len_max = self.len_max.max(len);
        Ok(())
    }

    /// Adds one row whose source is non-null (`rep`, `len`, `orig_bytes`) and derived key is SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if extremum byte admission fails.
    fn add_derived_null(
        &mut self,
        rep: crate::oracle::engine::key::CodeRepresentative,
        len: u64,
        orig_bytes: Option<&[u8]>,
    ) -> DataFusionResult<()> {
        self.add_derived_null_weighted(rep, 1, len, orig_bytes)
    }

    /// Merges `other` into `self`, resolving `min_rep`/`max_rep` ties via `parts`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary representative resolution errors.
    fn merge_from(
        &mut self,
        other: &Self,
        parts: &[Option<RetainedPartSource>],
        cmp_scratch: &mut RepCompareScratch,
    ) -> DataFusionResult<()> {
        if other.count_star == 0 {
            return Ok(());
        }
        self.count_star = self.count_star.saturating_add(other.count_star);
        self.count_nonnull = self.count_nonnull.saturating_add(other.count_nonnull);
        self.len_sum = self.len_sum.saturating_add(other.len_sum);
        self.len_min = self.len_min.min(other.len_min);
        self.len_max = self.len_max.max(other.len_max);
        self.min_rep = merge_opt_rep(self.min_rep, other.min_rep, parts, cmp_scratch, true)?;
        self.max_rep = merge_opt_rep(self.max_rep, other.max_rep, parts, cmp_scratch, false)?;
        Ok(())
    }
}

/// Reuses `dst`'s heap buffer while admitting capacity growth under `res` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` denies buffer growth.
fn admit_copy_bytes(
    dst: &mut Vec<u8>,
    src: &[u8],
    mut res: Option<&mut FusedReservation>,
) -> DataFusionResult<()> {
    let old_cap = dst.capacity();
    if src.len() > old_cap {
        let need = src.len() - old_cap;
        if let Some(r) = res.as_deref_mut() {
            r.try_grow(need)?;
        }
        dst.clear();
        dst.reserve_exact(src.len());
        let actual = dst.capacity();
        if actual > old_cap + need
            && let Some(r) = res
        {
            r.try_grow(actual - old_cap - need)?;
        }
    } else {
        dst.clear();
    }
    dst.extend_from_slice(src);
    Ok(())
}

/// Updates `NullGroupState`'s min/max representative bytes under `res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` denies extremum buffer growth.
fn update_null_extremum(
    rep_slot: &mut Option<crate::oracle::engine::key::CodeRepresentative>,
    bytes_slot: &mut Option<Vec<u8>>,
    rep: crate::oracle::engine::key::CodeRepresentative,
    orig_bytes: Option<&[u8]>,
    is_min: bool,
    res: &mut Option<FusedReservation>,
) -> DataFusionResult<()> {
    let should_replace = match (bytes_slot.as_deref(), orig_bytes) {
        (None, Some(_)) => true,
        (Some(cur), Some(b)) => {
            if is_min {
                b < cur
            } else {
                b > cur
            }
        }
        (None, None) if rep_slot.is_none() => {
            *rep_slot = Some(rep);
            false
        }
        _ => false,
    };
    if should_replace && let Some(b) = orig_bytes {
        admit_copy_bytes(bytes_slot.get_or_insert_with(Vec::new), b, res.as_mut())?;
        *rep_slot = Some(rep);
    }
    Ok(())
}

/// Resolves and compares two optional [`CodeRepresentative`]s lexicographically.
///
/// # Errors
///
/// Propagates dictionary representative resolution errors.
fn merge_opt_rep(
    cur: Option<crate::oracle::engine::key::CodeRepresentative>,
    cand: Option<crate::oracle::engine::key::CodeRepresentative>,
    parts: &[Option<RetainedPartSource>],
    cmp_scratch: &mut RepCompareScratch,
    is_min: bool,
) -> DataFusionResult<Option<crate::oracle::engine::key::CodeRepresentative>> {
    match (cur, cand) {
        (None, rhs) => Ok(rhs),
        (lhs, None) => Ok(lhs),
        (Some(a), Some(b)) if a == b => Ok(Some(a)),
        (Some(a), Some(b)) => {
            let want = if is_min {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            };
            Ok(Some(if cmp_scratch.compare_rep_bytes(a, b, parts)? == want {
                b
            } else {
                a
            }))
        }
    }
}

/// Surviving candidate row produced by [`OwnerFold`] / [`reduce_parted_having`]
/// for [`CountWalk`] finalization and output batch emission.
#[derive(Clone)]
struct CountWalkCandidateRow {
    is_null: bool,
    count_star: u64,
    count_nonnull: u64,
    len_sum: u64,
    len_min: u64,
    len_max: u64,
    min_rep: Option<crate::oracle::engine::key::CodeRepresentative>,
    max_rep: Option<crate::oracle::engine::key::CodeRepresentative>,
    resolved_key: Option<Vec<u8>>,
    resolved_min: Option<Vec<u8>>,
    resolved_max: Option<Vec<u8>>,
}

/// Shared immutable inputs for parallel [`CountWalk`] merge workers.
struct CountWalkMergeShared {
    stores: Vec<crate::oracle::engine::block_store::BlockStore>,
    parts_by_id: Vec<Option<RetainedPartSource>>,
    layout: Arc<EngineCountWalkLayout>,
    spec: Arc<FusedDictGroupSpec>,
    top_k: Option<DictTopKSpec>,
    global_floor: Option<RadixTopKGlobalFloor>,
    next_part: AtomicUsize,
    cancel: CancellationToken,
    cancel_flag: crate::oracle::engine::topk::CancelFlag,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    work_diag: Option<DictWorkDiagnosticCounts>,
}

/// Candidate vector paired with its governing query-owned [`FusedReservation`].
///
/// Field declaration order ensures `rows` frees its backing allocation before
/// `res` releases its memory-pool charge.
struct ReservedCandidates<T> {
    rows: Vec<T>,
    res: FusedReservation,
}

impl<T> ReservedCandidates<T> {
    /// Creates an empty candidate buffer backed by a zero-byte [`FusedReservation`].
    fn new(
        label: impl Into<String>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Self {
        Self {
            rows: Vec::new(),
            res: FusedReservation::new(label, pool),
        }
    }

    /// Pre-admits growth for one item and appends `item` to `self.rows`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on admission or allocation failure.
    fn push(&mut self, item: T, err_ctx: &str) -> DataFusionResult<()> {
        try_reserve_vec(&mut self.res, &mut self.rows, 1, false, err_ctx)?;
        self.rows.push(item);
        Ok(())
    }

    /// Admits growth on `self.rows` and appends `other.rows`, releasing `other.res`
    /// only after `other.rows` is consumed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the combined
    /// capacity fails.
    fn absorb(&mut self, other: Self, err_ctx: &str) -> DataFusionResult<()> {
        if other.rows.is_empty() {
            return Ok(());
        }
        if self.rows.is_empty() && self.rows.capacity() == 0 {
            *self = other;
            return Ok(());
        }
        try_reserve_vec(&mut self.res, &mut self.rows, other.rows.len(), false, err_ctx)?;
        self.rows.extend(other.rows);
        Ok(())
    }
}

/// Pre-admits capacity growth for `vec` against `res` before calling `try_reserve`
/// or `try_reserve_exact`, including reallocation overlap peak while old and new
/// buffers coexist.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if byte arithmetic overflows,
/// the memory pool refuses the peak reservation, or the system allocator fails.
fn try_reserve_vec<T>(
    res: &mut FusedReservation,
    vec: &mut Vec<T>,
    additional: usize,
    exact: bool,
    err_ctx: &str,
) -> DataFusionResult<()> {
    let needed = vec.len().checked_add(additional).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!("{err_ctx}: element count overflow"))
    })?;
    if needed <= vec.capacity() {
        return Ok(());
    }
    let old_bytes = vec
        .capacity()
        .checked_mul(size_of::<T>())
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!("{err_ctx}: capacity byte overflow"))
        })?;
    let next_cap = if exact {
        needed
    } else {
        let min_cap = if size_of::<T>() == 1 {
            8
        } else if size_of::<T>() <= 1_024 {
            4
        } else {
            1
        };
        vec.capacity().saturating_mul(2).max(min_cap).max(needed)
    };
    let next_bytes = next_cap.checked_mul(size_of::<T>()).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!("{err_ctx}: target byte overflow"))
    })?;
    let before = res.reserved();
    let peak_bytes = before.checked_add(next_bytes).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!("{err_ctx}: peak byte overflow"))
    })?;
    res.try_grow_to(peak_bytes)?;
    let reserve_res = if exact {
        vec.try_reserve_exact(additional)
    } else {
        vec.try_reserve(additional)
    };
    if let Err(err) = reserve_res {
        let _ = res.sync_exact(before);
        return Err(DataFusionError::ResourcesExhausted(format!(
            "{err_ctx}: {err}"
        )));
    }
    let actual_bytes = vec.capacity().checked_mul(size_of::<T>()).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!("{err_ctx}: allocated byte overflow"))
    })?;
    let target_res = before.saturating_sub(old_bytes).saturating_add(actual_bytes);
    res.sync_exact(target_res)
}

/// Admits a temporary `u64` count slice under `FusedReservation`, populates it
/// while polling `cancel` every `CANCEL_POLL_INTERVAL` steps, and feeds
/// `global_floor.observe_slice` when `global_floor` is `Some`.
///
/// # Errors
///
/// Propagates cancellation or memory-pool refusal before allocation.
fn observe_reserved_top_k_counts<T>(
    global_floor: Option<&RadixTopKGlobalFloor>,
    rows: &[T],
    mut count_of: impl FnMut(&T) -> u64,
    cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    label: &str,
) -> DataFusionResult<()> {
    use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel};

    let Some(global_floor) = global_floor else {
        return Ok(());
    };
    if rows.is_empty() {
        return Ok(());
    }
    let mut counts_res = FusedReservation::new(label, pool);
    let mut counts: Vec<u64> = Vec::new();
    try_reserve_vec(
        &mut counts_res,
        &mut counts,
        rows.len(),
        true,
        "top_k floor counts",
    )?;
    for (idx, row) in rows.iter().enumerate() {
        if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        counts.push(count_of(row));
    }
    global_floor.observe_slice(&counts);
    drop(counts);
    drop(counts_res);
    Ok(())
}

/// Output produced by one parallel partition merge worker (and combined merge
/// accumulator) carrying reservation-governed Top-K candidates or full batches.
struct MergeWorkerOut<T> {
    candidates: ReservedCandidates<T>,
    batches: Vec<RecordBatch>,
    batch_res: Vec<FusedReservation>,
}

impl<T> MergeWorkerOut<T> {
    /// Creates an empty worker/merge output backed by a zero-byte candidate reservation.
    fn new(
        label: impl Into<String>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Self {
        Self {
            candidates: ReservedCandidates::new(label, pool),
            batches: Vec::new(),
            batch_res: Vec::new(),
        }
    }

    /// Absorbs one worker's candidates and batches into `self` under reservation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if candidate admission fails.
    fn absorb_worker(&mut self, other: Self, err_ctx: &str) -> DataFusionResult<()> {
        self.candidates.absorb(other.candidates, err_ctx)?;
        self.batches.extend(other.batches);
        self.batch_res.extend(other.batch_res);
        Ok(())
    }
}

/// Resolves group key bytes (applying `key_expr` / `PrefixDelimPattern`) and
/// optional `MIN`/`MAX` payload bytes for one [`CountWalkCandidateRow`].
fn resolve_countwalk_row_bytes(
    row: &mut CountWalkCandidateRow,
    shared: &CountWalkMergeShared,
    cmp_scratch: &mut RepCompareScratch,
) -> DataFusionResult<()> {
    if !row.is_null && row.resolved_key.is_none() {
        let Some(rep) = row.min_rep else {
            return Err(DataFusionError::Internal(
                "missing representative for non-null CountWalk group".to_owned(),
            ));
        };
        let key_bytes = if rep == crate::oracle::engine::key::CodeRepresentative::new(u32::MAX, 0) {
            shared.layout.null_source_bytes.clone()
        } else if let Some(orig) = cmp_scratch.resolve_a(rep, &shared.parts_by_id)? {
            if let Some(pattern) = shared.layout.native_prefix_pattern {
                Some(
                    crate::oracle::vortex_engine::dict_eval::extract_prefix_delim_bytes(
                        orig, pattern, true,
                    )
                    .0
                    .to_vec(),
                )
            } else if let Some(expr) = shared.spec.key_expr.as_ref() {
                let col = build_engine_key_col_from_fn(
                    1,
                    shared.spec.source_field.data_type(),
                    orig.len(),
                    |_| Some(orig),
                )?;
                let out = eval_expr_on_arrow_array(&col, &shared.spec.source_field, expr)?;
                arrow_bytes_at(&out, 0)?.map(<[u8]>::to_vec)
            } else {
                Some(orig.to_vec())
            }
        } else {
            shared.layout.null_source_bytes.clone()
        };
        if let Some(bytes) = key_bytes {
            row.resolved_key = Some(bytes);
            if let Some(diag) = shared.work_diag.as_ref() {
                diag.deferred_materializations.add(1);
            }
        } else {
            row.is_null = true;
        }
    }
    if row.resolved_min.is_none()
        && let Some(rep) = row.min_rep
        && rep != crate::oracle::engine::key::CodeRepresentative::new(u32::MAX, 0)
        && shared
            .spec
            .aggs
            .iter()
            .any(|a| matches!(a, DictGroupAggKind::MinSameCol { .. }))
        && let Some(orig) = cmp_scratch.resolve_a(rep, &shared.parts_by_id)?
    {
        row.resolved_min = Some(orig.to_vec());
    }
    if row.resolved_max.is_none()
        && let Some(rep) = row.max_rep
        && rep != crate::oracle::engine::key::CodeRepresentative::new(u32::MAX, 0)
        && shared
            .spec
            .aggs
            .iter()
            .any(|a| matches!(a, DictGroupAggKind::MaxSameCol { .. }))
        && let Some(orig) = cmp_scratch.resolve_a(rep, &shared.parts_by_id)?
    {
        row.resolved_max = Some(orig.to_vec());
    }
    Ok(())
}

/// Builds one [`RecordBatch`] from `rows` charged onto `out_res`.
fn build_countwalk_output_batch(
    rows: &mut [CountWalkCandidateRow],
    shared: &CountWalkMergeShared,
    cmp_scratch: &mut RepCompareScratch,
    out_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    if rows.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(
            &shared.spec.output_schema,
        )));
    }
    let mut key_payload = 0_usize;
    for r in rows.iter_mut() {
        resolve_countwalk_row_bytes(r, shared, cmp_scratch)?;
        if !r.is_null {
            key_payload =
                key_payload.saturating_add(r.resolved_key.as_deref().map_or(0, <[u8]>::len));
        }
    }
    let est_bytes = key_payload
        .saturating_add(rows.len().saturating_mul(shared.spec.aggs.len() * 8 + 16));
    out_res.sync(est_bytes)?;

    let key_col =
        build_engine_key_col_from_fn(rows.len(), &shared.spec.key_output_type, key_payload, |i| {
            let r = &rows[i];
            (!r.is_null).then(|| r.resolved_key.as_deref().unwrap_or(&[]))
        })?;
    let mut cols = Vec::with_capacity(1 + shared.spec.aggs.len());
    cols.push(key_col);
    for agg in &shared.spec.aggs {
        cols.push(build_countwalk_agg_column(agg, rows)?);
    }

    let batch = RecordBatch::try_new(Arc::clone(&shared.spec.output_schema), cols)?;
    out_res.sync_exact(batch.get_array_memory_size())?;
    Ok(batch)
}

/// Builds one Arrow aggregate column from resolved [`CountWalkCandidateRow`]s.
fn build_countwalk_agg_column(
    agg: &DictGroupAggKind,
    rows: &[CountWalkCandidateRow],
) -> DataFusionResult<arrow::array::ArrayRef> {
    use arrow::array::{ArrayRef as ArrowArrayRef, Float64Builder, Int64Builder};

    match agg {
        DictGroupAggKind::CountStar => {
            let mut b = Int64Builder::with_capacity(rows.len());
            for r in rows {
                b.append_value(i64::try_from(r.count_star).map_err(|_| {
                    DataFusionError::Execution("group count overflows i64".to_owned())
                })?);
            }
            Ok(Arc::new(b.finish()))
        }
        DictGroupAggKind::CountSameCol => {
            let mut b = Int64Builder::with_capacity(rows.len());
            for r in rows {
                b.append_value(i64::try_from(r.count_nonnull).map_err(|_| {
                    DataFusionError::Execution("group count overflows i64".to_owned())
                })?);
            }
            Ok(Arc::new(b.finish()))
        }
        DictGroupAggKind::AvgLengthSameCol { .. } => {
            let mut b = Float64Builder::with_capacity(rows.len());
            for r in rows {
                if r.count_nonnull == 0 {
                    b.append_null();
                } else {
                    b.append_value(r.len_sum as f64 / r.count_nonnull as f64);
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DictGroupAggKind::SumLengthSameCol { output_type, .. } => {
            build_countwalk_u64_len_col(output_type, rows, |r| {
                (r.count_nonnull != 0).then_some(r.len_sum)
            })
        }
        DictGroupAggKind::MinLengthSameCol { output_type, .. } => {
            build_countwalk_u64_len_col(output_type, rows, |r| {
                (r.count_nonnull != 0).then_some(r.len_min)
            })
        }
        DictGroupAggKind::MaxLengthSameCol { output_type, .. } => {
            build_countwalk_u64_len_col(output_type, rows, |r| {
                (r.count_nonnull != 0).then_some(r.len_max)
            })
        }
        DictGroupAggKind::MinSameCol { data_type } => {
            let bytes: usize = rows
                .iter()
                .map(|r| r.resolved_min.as_deref().map_or(0, <[u8]>::len))
                .sum();
            let col: ArrowArrayRef = build_engine_key_col_from_fn(rows.len(), data_type, bytes, |i| {
                rows[i].resolved_min.as_deref()
            })?;
            Ok(col)
        }
        DictGroupAggKind::MaxSameCol { data_type } => {
            let bytes: usize = rows
                .iter()
                .map(|r| r.resolved_max.as_deref().map_or(0, <[u8]>::len))
                .sum();
            let col: ArrowArrayRef = build_engine_key_col_from_fn(rows.len(), data_type, bytes, |i| {
                rows[i].resolved_max.as_deref()
            })?;
            Ok(col)
        }
    }
}

/// Builds one typed numeric length aggregate column for `SUM`/`MIN`/`MAX(LEN(..))`.
fn build_countwalk_u64_len_col<F>(
    output_type: &DataType,
    rows: &[CountWalkCandidateRow],
    pick: F,
) -> DataFusionResult<arrow::array::ArrayRef>
where
    F: Fn(&CountWalkCandidateRow) -> Option<u64>,
{
    use arrow::array::{
        Float64Builder, Int32Builder, Int64Builder, UInt32Builder, UInt64Builder,
    };

    match output_type {
        DataType::Int32 => {
            let mut b = Int32Builder::with_capacity(rows.len());
            for r in rows {
                match pick(r) {
                    Some(v) => b.append_value(i32::try_from(v).map_err(|_| {
                        DataFusionError::Execution("length overflows i32".to_owned())
                    })?),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int64 => {
            let mut b = Int64Builder::with_capacity(rows.len());
            for r in rows {
                match pick(r) {
                    Some(v) => b.append_value(i64::try_from(v).map_err(|_| {
                        DataFusionError::Execution("length overflows i64".to_owned())
                    })?),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt32 => {
            let mut b = UInt32Builder::with_capacity(rows.len());
            for r in rows {
                match pick(r) {
                    Some(v) => b.append_value(u32::try_from(v).map_err(|_| {
                        DataFusionError::Execution("length overflows u32".to_owned())
                    })?),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt64 => {
            let mut b = UInt64Builder::with_capacity(rows.len());
            for r in rows {
                b.append_option(pick(r));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(rows.len());
            for r in rows {
                b.append_option(pick(r).map(|v| v as f64));
            }
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported length aggregate type {other:?}"
        ))),
    }
}

/// Extracts reconciled parted-`HAVING` [`CountWalkCandidateRow`]s with bounded
/// reservation and periodic cancellation polling.
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, or byte comparison errors.
fn extract_parted_having_rows(
    run_words: &[u64],
    shared: &CountWalkMergeShared,
    cmp_scratch: &mut RepCompareScratch,
    rows_res: &mut FusedReservation,
) -> DataFusionResult<Vec<CountWalkCandidateRow>> {
    use crate::oracle::engine::countwalk::{PartHavingEntry, reduce_parted_having_into};
    use crate::oracle::engine::key::CodeRepresentative;
    use crate::oracle::engine::topk::CANCEL_POLL_INTERVAL;

    let layout = &shared.layout;
    let rw = layout.desc.words;
    let count_off = layout.desc.slots[layout.count_slot].offset;
    let sum_off = layout.sum_len_slot.map(|s| layout.desc.slots[s].offset);
    let min_c_off = layout.desc.slots[layout.min_code_slot].offset;

    let n_entries = run_words.len() / rw;
    let mut entries_res =
        FusedReservation::new("FusedDictGroupExec[cw_having_entries]", &shared.pool);
    let mut entries = Vec::new();
    try_reserve_vec(
        &mut entries_res,
        &mut entries,
        n_entries,
        true,
        "countwalk parted having entries",
    )?;
    for (idx, rec) in run_words.chunks_exact(rw).enumerate() {
        if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            shared.cancel_flag.check_hot(idx)?;
        }
        entries.push(PartHavingEntry {
            key_image: [rec[0], rec[1]],
            part_id: u32::try_from(rec[2]).unwrap_or(u32::MAX),
            count: rec[count_off],
            min_rep: CodeRepresentative::from_word(rec[min_c_off]),
            rider_sum: sum_off.map_or(0, |o| rec[o]),
        });
    }
    let mut rows = Vec::new();
    reduce_parted_having_into(
        &mut entries,
        layout.parted_floor,
        &shared.cancel_flag,
        |a, b| cmp_scratch.compare_rep_bytes(a, b, &shared.parts_by_id),
        Ok,
        |w| {
            try_reserve_vec(
                rows_res,
                &mut rows,
                1,
                false,
                "countwalk parted having winners",
            )?;
            rows.push(CountWalkCandidateRow {
                is_null: false,
                count_star: w.total_count,
                count_nonnull: w.total_count,
                len_sum: w.total_rider,
                len_min: u64::MAX,
                len_max: 0,
                min_rep: Some(w.winning_rep),
                max_rep: None,
                resolved_key: None,
                resolved_min: None,
                resolved_max: None,
            });
            Ok(())
        },
    )?;
    drop(entries);
    drop(entries_res);
    Ok(rows)
}

/// Extracts surviving [`CountWalkCandidateRow`]s from raw [`OwnerFold`] run words
/// under a query-owned [`FusedReservation`].
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, or byte comparison errors.
fn extract_fold_rows(
    run_words: &[u64],
    shared: &CountWalkMergeShared,
    cmp_scratch: &mut RepCompareScratch,
) -> DataFusionResult<ReservedCandidates<CountWalkCandidateRow>> {
    use crate::oracle::engine::key::CodeRepresentative;
    use crate::oracle::engine::topk::CANCEL_POLL_INTERVAL;

    let mut rows_res = FusedReservation::new("FusedDictGroupExec[cw_rows]", &shared.pool);
    if shared.layout.use_parted_having {
        let rows = extract_parted_having_rows(run_words, shared, cmp_scratch, &mut rows_res)?;
        return Ok(ReservedCandidates {
            rows,
            res: rows_res,
        });
    }

    let layout = &shared.layout;
    let rw = layout.desc.words;
    let count_off = layout.desc.slots[layout.count_slot].offset;
    let sum_off = layout.sum_len_slot.map(|s| layout.desc.slots[s].offset);
    let min_l_off = layout.min_len_slot.map(|s| layout.desc.slots[s].offset);
    let max_l_off = layout.max_len_slot.map(|s| layout.desc.slots[s].offset);
    let min_c_off = layout.desc.slots[layout.min_code_slot].offset;
    let max_c_off = layout.max_code_slot.map(|s| layout.desc.slots[s].offset);

    let floor = layout.having_min_count.unwrap_or(0);
    let mut list = Vec::new();
    for (idx, rec) in run_words.chunks_exact(rw).enumerate() {
        if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            shared.cancel_flag.check_hot(idx)?;
        }
        let cnt = rec[count_off];
        if cnt < floor {
            continue;
        }
        try_reserve_vec(&mut rows_res, &mut list, 1, false, "countwalk fold rows")?;
        list.push(CountWalkCandidateRow {
            is_null: false,
            count_star: cnt,
            count_nonnull: cnt,
            len_sum: sum_off.map_or(0, |o| rec[o]),
            len_min: min_l_off.map_or(u64::MAX, |o| rec[o]),
            len_max: max_l_off.map_or(0, |o| rec[o]),
            min_rep: Some(CodeRepresentative::from_word(rec[min_c_off])),
            max_rep: max_c_off.map(|o| CodeRepresentative::from_word(rec[o])),
            resolved_key: None,
            resolved_min: None,
            resolved_max: None,
        });
    }
    Ok(ReservedCandidates {
        rows: list,
        res: rows_res,
    })
}

/// Applies partition Top-K pruning or emits a [`RecordBatch`] from `rows`
/// while preserving reservation ownership across worker output handoff.
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, or batch build errors.
fn finish_countwalk_partition_rows(
    (worker_idx, part_idx): (usize, usize),
    mut rows: ReservedCandidates<CountWalkCandidateRow>,
    shared: &CountWalkMergeShared,
    cmp_scratch: &mut RepCompareScratch,
    reusable_region: &mut Option<crate::oracle::engine::region::OwnerRegion>,
    out: &mut MergeWorkerOut<CountWalkCandidateRow>,
) -> DataFusionResult<()> {
    if let Some(tk) = shared.top_k {
        let floor = shared
            .global_floor
            .as_ref()
            .map_or(0, RadixTopKGlobalFloor::floor);
        rows.rows.retain(|r| r.count_star >= floor);
        if rows.rows.len() > tk.limit {
            rows.rows
                .sort_unstable_by_key(|r| std::cmp::Reverse(r.count_star));
            let cutoff = rows.rows[tk.limit - 1].count_star;
            let keep_end = rows.rows.partition_point(|r| r.count_star >= cutoff);
            rows.rows.truncate(keep_end);
        }
        observe_reserved_top_k_counts(
            shared.global_floor.as_ref(),
            &rows.rows,
            |r| r.count_star,
            &shared.cancel,
            &shared.pool,
            "FusedDictGroupExec[cw_floor_counts]",
        )?;
        out.candidates
            .absorb(rows, "countwalk worker candidates")?;
    } else if !rows.rows.is_empty() {
        let mut res = FusedReservation::new(
            format!("FusedDictGroupExec[cw_batch:{worker_idx}:{part_idx}]"),
            &shared.pool,
        );
        let batch = match build_countwalk_output_batch(&mut rows.rows, shared, cmp_scratch, &mut res) {
            Ok(b) => b,
            Err(DataFusionError::ResourcesExhausted(_)) if reusable_region.is_some() => {
                *reusable_region = None;
                build_countwalk_output_batch(&mut rows.rows, shared, cmp_scratch, &mut res)?
            }
            Err(e) => return Err(e),
        };
        drop(rows);
        out.batches.push(batch);
        out.batch_res.push(res);
    }
    Ok(())
}

/// Folds one [`CountWalk`] radix partition through [`OwnerFold`] and applies
/// [`reduce_parted_having`] when `append_part_key == true`.
fn fold_countwalk_partition(
    (worker_idx, part_idx, est): (usize, usize, usize),
    combined: &CombinedBlockStores<'_>,
    shared: &CountWalkMergeShared,
    cmp_scratch: &mut RepCompareScratch,
    reusable_region: &mut Option<crate::oracle::engine::region::OwnerRegion>,
    out: &mut MergeWorkerOut<CountWalkCandidateRow>,
) -> DataFusionResult<()> {
    use crate::oracle::engine::FoldDesc;
    use crate::oracle::engine::owner::fold_one_round_with_recovery_reusing;
    use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, RUN_OFF, ResultForm};
    use crate::oracle::engine::topk::{KeyComponent, KeyTieCmp, KeyWordOrder};

    let key_cmp = if shared.layout.use_parted_having {
        KeyTieCmp::try_composite(
            &[
                KeyComponent {
                    order: KeyWordOrder::Fingerprint128,
                    null_bit: None,
                },
                KeyComponent {
                    order: KeyWordOrder::UnsignedU64,
                    null_bit: None,
                },
            ],
            None,
        )?
    } else {
        KeyTieCmp::uniform(KeyWordOrder::Fingerprint128, None)
    };
    let owner_plan = OwnerPlan {
        fold: FoldDesc::ordinary(shared.layout.desc.clone()),
        group_key: GroupKeyKind::Bytes,
        groups: est.max(64),
        rows: None,
        pbits: COUNTWALK_PBITS,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: Some(key_cmp),
    };
    let part_u32 = u32::try_from(part_idx).unwrap_or(u32::MAX);
    let mut pending_rows: Option<ReservedCandidates<CountWalkCandidateRow>> = None;
    fold_one_round_with_recovery_reusing(
        "FusedDictGroupExec[cw_owner]",
        &owner_plan,
        combined,
        &[part_u32],
        (&shared.pool, &shared.cancel),
        reusable_region,
        |words| {
            let total_bytes = usize::try_from(words[3]).unwrap_or(0);
            if total_bytes == 0 {
                return Ok(());
            }
            let runs_end = (RUN_OFF + total_bytes) / 8;
            let rows = extract_fold_rows(&words[RUN_OFF / 8..runs_end], shared, cmp_scratch)?;
            pending_rows = Some(rows);
            Ok(())
        },
    )?;
    if let Some(rows) = pending_rows {
        finish_countwalk_partition_rows(
            (worker_idx, part_idx),
            rows,
            shared,
            cmp_scratch,
            reusable_region,
            out,
        )?;
    }
    Ok(())
}

/// Executes one parallel [`CountWalk`] merge worker claiming partitions `0..64`.
fn run_countwalk_merge_worker(
    worker_idx: usize,
    shared: Arc<CountWalkMergeShared>,
) -> DataFusionResult<MergeWorkerOut<CountWalkCandidateRow>> {
    use crate::oracle::engine::owner::PartitionInput as _;

    let combined = CombinedBlockStores { stores: &shared.stores };
    let mut cmp_scratch = RepCompareScratch::new(
        format!("FusedDictGroupExec[cw_cmp:{worker_idx}]"),
        &shared.pool,
    );
    let mut reusable_region = None;
    let mut out = MergeWorkerOut::new("FusedDictGroupExec[cw_worker_cand]", &shared.pool);
    loop {
        shared.cancel_flag.check_boundary()?;
        let part_idx = shared.next_part.fetch_add(1, Ordering::Relaxed);
        if part_idx >= COUNTWALK_PARTS {
            break;
        }
        let part_u32 = u32::try_from(part_idx).unwrap_or(u32::MAX);
        let est = combined.estimated_records(part_u32);
        if est == 0 {
            continue;
        }
        fold_countwalk_partition(
            (worker_idx, part_idx, est),
            &combined,
            &shared,
            &mut cmp_scratch,
            &mut reusable_region,
            &mut out,
        )?;
    }
    Ok(out)
}

/// Applies final Top-K selection over `candidates` (including any `null_group`).
///
/// # Errors
///
/// Propagates key resolution, batch build, or memory reservation errors.
fn reduce_and_emit_countwalk_top_k(
    mut candidates: ReservedCandidates<CountWalkCandidateRow>,
    shared: &CountWalkMergeShared,
    tk: DictTopKSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    if candidates.rows.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(
            &shared.spec.output_schema,
        )));
    }
    let sort_val = |r: &CountWalkCandidateRow| match shared.spec.aggs.get(tk.count_agg_idx) {
        Some(DictGroupAggKind::CountSameCol) => r.count_nonnull,
        _ => r.count_star,
    };
    candidates
        .rows
        .sort_unstable_by_key(|r| std::cmp::Reverse(sort_val(r)));
    let mut cmp_scratch = RepCompareScratch::new("FusedDictGroupExec[cw_topk_cmp]", pool);
    let mut out_res = FusedReservation::new("FusedDictGroupExec[cw_topk_out]", pool);

    if candidates.rows.len() > tk.limit {
        let cutoff = sort_val(&candidates.rows[tk.limit - 1]);
        let tie_start = candidates.rows.partition_point(|c| sort_val(c) > cutoff);
        let tie_end = candidates.rows.partition_point(|c| sort_val(c) >= cutoff);
        candidates.rows.truncate(tie_end);
        if tie_end > tk.limit
            && let Some(tie_order) = tk.key_tie_break
        {
            for r in &mut candidates.rows[tie_start..tie_end] {
                resolve_countwalk_row_bytes(r, shared, &mut cmp_scratch)?;
            }
            candidates.rows[tie_start..tie_end].sort_by(|a, b| cmp_cw_key_tie(a, b, tie_order));
        }
        candidates.rows.truncate(tk.limit);
    }

    if let Some(tie_order) = tk.key_tie_break {
        for r in &mut candidates.rows {
            resolve_countwalk_row_bytes(r, shared, &mut cmp_scratch)?;
        }
        candidates.rows.sort_by(|a, b| {
            sort_val(b)
                .cmp(&sort_val(a))
                .then_with(|| cmp_cw_key_tie(a, b, tie_order))
        });
    }
    let batch =
        build_countwalk_output_batch(&mut candidates.rows, shared, &mut cmp_scratch, &mut out_res)?;
    drop(candidates);
    Ok(RetainedBatches::single(batch, out_res))
}

/// Compares two resolved [`CountWalkCandidateRow`] keys under `(key_desc, nulls_first)`.
fn cmp_cw_key_tie(
    a: &CountWalkCandidateRow,
    b: &CountWalkCandidateRow,
    order: (bool, bool),
) -> std::cmp::Ordering {
    let (key_desc, nulls_first) = order;
    match (a.is_null, b.is_null) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => {
            if nulls_first {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        (false, true) => {
            if nulls_first {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
        (false, false) => {
            let ab = a.resolved_key.as_deref().unwrap_or(&[]);
            let bb = b.resolved_key.as_deref().unwrap_or(&[]);
            if key_desc { bb.cmp(ab) } else { ab.cmp(bb) }
        }
    }
}

/// Folds surviving [`NullGroupState`] into merge outputs and finalizes batches.
///
/// # Errors
///
/// Propagates memory-pool refusal, batch build, or concat errors.
fn finalize_countwalk_outputs(
    mut merged: MergeWorkerOut<CountWalkCandidateRow>,
    merged_null: &NullGroupState,
    ctx: &DictGroupScanCtx,
    merge_shared: &CountWalkMergeShared,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    if merged_null.count_star > 0 {
        let passes_having = ctx.having_count_floor.is_none_or(|hf| {
            let cnt = match ctx.spec.aggs.get(hf.count_agg_idx) {
                Some(DictGroupAggKind::CountSameCol) => merged_null.count_nonnull,
                _ => merged_null.count_star,
            };
            cnt >= hf.min_count
        });
        if passes_having {
            let null_row = CountWalkCandidateRow {
                is_null: true,
                count_star: merged_null.count_star,
                count_nonnull: merged_null.count_nonnull,
                len_sum: u64::try_from(merged_null.len_sum).unwrap_or(u64::MAX),
                len_min: merged_null.len_min,
                len_max: merged_null.len_max,
                min_rep: merged_null.min_rep,
                max_rep: merged_null.max_rep,
                resolved_key: None,
                resolved_min: None,
                resolved_max: None,
            };
            if ctx.top_k.is_some() {
                merged
                    .candidates
                    .push(null_row, "countwalk null candidate")?;
            } else {
                let mut cmp_scratch = RepCompareScratch::new("FusedDictGroupExec[cw_null_cmp]", pool);
                let mut res = FusedReservation::new("FusedDictGroupExec[cw_null]", pool);
                let batch = build_countwalk_output_batch(
                    &mut [null_row],
                    merge_shared,
                    &mut cmp_scratch,
                    &mut res,
                )?;
                merged.batches.push(batch);
                merged.batch_res.push(res);
            }
        }
    }

    if let Some(tk) = ctx.top_k {
        return reduce_and_emit_countwalk_top_k(merged.candidates, merge_shared, tk, pool);
    }
    if merged.batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }
    if merged.batches.len() == 1 {
        return Ok(RetainedBatches::from_parts(merged.batches, merged.batch_res));
    }
    let total_rows: usize = merged.batches.iter().map(RecordBatch::num_rows).sum();
    if total_rows <= 8_192 {
        let out_batch = arrow::compute::concat_batches(&ctx.spec.output_schema, &merged.batches)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let bytes = out_batch.get_array_memory_size();
        drop(merged);
        let mut out_res = FusedReservation::new("FusedDictGroupExec[cw_out]", pool);
        out_res.sync(bytes)?;
        return Ok(RetainedBatches::from_parts(vec![out_batch], vec![out_res]));
    }
    Ok(RetainedBatches::from_parts(merged.batches, merged.batch_res))
}

/// Prepared scan shared state and initial worker seed assignments.
type PreparedCountWalkScan = (Arc<CountWalkScanShared>, Vec<(usize, GroupedWorkerSeed)>);

/// Builds [`CountWalkScanShared`] and worker seed list from scan inputs.
fn prepare_countwalk_scan(
    ctx: &DictGroupScanCtx,
    filtered_config: &FileScanConfig,
    object_store: &Arc<dyn ObjectStore>,
    layout: &Arc<EngineCountWalkLayout>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<Option<PreparedCountWalkScan>> {
    use crate::oracle::engine::countwalk::countwalk_storage_words;

    let cw_words = countwalk_storage_words(layout.desc.words)?;
    let per_worker_min = (MIN_T1_WORDS + cw_words) * size_of::<u64>();
    let Some(PreparedGroupedScan {
        scheduler,
        scan_pool,
        seeds,
        parallel_row_range,
        reservation: sched_res,
    }) = PreparedGroupedScan::try_new(
        filtered_config,
        &ctx.spec.vortex_source,
        object_store,
        target_partitions,
        pool,
        per_worker_min,
        "FusedDictGroupExec[cw_sched]",
    )?
    else {
        return Ok(None);
    };
    #[cfg(test)]
    if let Some(ref hooks) = ctx.test_hooks {
        hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
    }

    let (t1_words, _) = choose_engine_worker_words(filtered_config, seeds.len(), pool);
    let shared_scan = Arc::new(CountWalkScanShared {
        scheduler,
        scan_pool,
        parallel_row_range,
        spec: Arc::clone(&ctx.spec),
        layout: Arc::clone(layout),
        object_store: Arc::clone(object_store),
        cancel: Some(exec_cancel.clone()),
        work_diag: ctx.work_diag.clone(),
        substrate: ctx.substrate.clone(),
        pool: Arc::clone(pool),
        next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        worker_count: seeds.len(),
        t1_words,
        cw_words,
        #[cfg(test)]
        worker_barrier: ctx
            .test_hooks
            .as_ref()
            .and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: ctx
            .test_hooks
            .as_ref()
            .map(|h| Arc::clone(&h.active_workers)),
    });
    drop(sched_res);
    Ok(Some((shared_scan, seeds)))
}

/// Executes [`CountWalk`] + `T1` + [`BlockStore`] + [`OwnerFold`] + optional
/// [`reduce_parted_having`] end-to-end for eligible derived/length-agg queries.
///
/// # Errors
///
/// Propagates reservation refusals, cancellation, evaluation faults, or falls
/// back cleanly when an unsupported runtime dictionary shape is encountered.
async fn execute_countwalk_group(
    ctx: &DictGroupScanCtx,
    filtered_config: &FileScanConfig,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    let (_fc_guard, _) = bind_compact_front_coded_guard(&ctx.spec, ctx.spec.key_expr.is_none());
    let scan_cancel = exec_cancel.child_token();
    let layout = Arc::new(EngineCountWalkLayout::try_new(
        &ctx.spec,
        ctx.having_count_floor,
        scan_cancel.clone(),
    )?);
    let Some((shared_scan, seeds)) = prepare_countwalk_scan(
        ctx,
        filtered_config,
        object_store,
        &layout,
        target_partitions,
        &scan_cancel,
        pool,
    )?
    else {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    };
    let worker_count = seeds.len();
    let next_part_id = Arc::clone(&shared_scan.next_part_id);
    let mut scan_join = JoinSet::new();
    for (worker_idx, seed) in seeds {
        scan_join.spawn(run_countwalk_scan_worker(
            worker_idx,
            seed,
            Arc::clone(&shared_scan),
        ));
    }
    let (stores, all_parts, merged_null) =
        join_countwalk_scan_workers(scan_join, &scan_cancel, worker_count, pool).await?;
    drop(shared_scan);

    let total_parts = usize::try_from(next_part_id.load(Ordering::Relaxed)).unwrap_or(0);
    let mut parts_by_id: Vec<Option<RetainedPartSource>> = (0..total_parts).map(|_| None).collect();
    for (part_id, src) in all_parts {
        if let Some(slot) = parts_by_id.get_mut(part_id as usize) {
            *slot = Some(src);
        }
    }

    let mut floor_res = FusedReservation::new("FusedDictGroupExec[cw_floor]", pool);
    let global_floor = if let Some(tk) = ctx.top_k {
        RadixTopKGlobalFloor::try_new_reserved_bounded(tk.limit, usize::MAX, &mut floor_res)?
    } else {
        None
    };
    let merge_cancel = exec_cancel.child_token();
    let cancel_flag = crate::oracle::engine::topk::CancelFlag::new(merge_cancel.clone());
    let merge_shared = Arc::new(CountWalkMergeShared {
        stores,
        parts_by_id,
        layout,
        spec: Arc::clone(&ctx.spec),
        top_k: ctx.top_k,
        global_floor,
        next_part: AtomicUsize::new(0),
        cancel: merge_cancel,
        cancel_flag,
        pool: Arc::clone(pool),
        work_diag: ctx.work_diag.clone(),
    });
    let merge_workers = target_partitions.clamp(1, COUNTWALK_PARTS);
    let merged = run_countwalk_merge_phase(Arc::clone(&merge_shared), merge_workers, exec_cancel).await?;
    let result = finalize_countwalk_outputs(
        merged,
        &merged_null,
        ctx,
        &merge_shared,
        pool,
    )?;
    drop((merge_shared, floor_res));
    Ok(result)
}

/// Joins spawned [`CountWalk`] scan workers and merges their `(store, parts, null_group)`.
async fn join_countwalk_scan_workers(
    mut scan_join: JoinSet<DataFusionResult<CountWalkWorkerOutput>>,
    exec_cancel: &CancellationToken,
    worker_count: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(
    Vec<crate::oracle::engine::block_store::BlockStore>,
    Vec<(u32, RetainedPartSource)>,
    NullGroupState,
)> {
    let mut stores = Vec::with_capacity(worker_count);
    let mut all_parts = Vec::new();
    let mut null_groups = Vec::new();
    let mut declines = crate::oracle::engine::countwalk::CountWalkDeclineCounts::default();
    while let Some(joined) = tokio::select! {
        biased;
        () = exec_cancel.cancelled() => {
            abort_and_drain_join_set(&mut scan_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = scan_join.join_next() => res,
    } {
        let out = match joined {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(&mut scan_join).await;
                return Err(err);
            }
            Err(join_err) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(&mut scan_join).await;
                return Err(DataFusionError::Execution(format!(
                    "countwalk worker join error: {join_err}"
                )));
            }
        };
        stores.push(out.store);
        all_parts.extend(out.parts);
        null_groups.push(out.null_group);
        declines.merge_from(&out.decline_counts);
    }
    if declines.any() {
        tracing::debug!(
            unsupported_encoding = declines.unsupported_encoding,
            missing_preparation = declines.missing_preparation,
            cardinality = declines.cardinality,
            "CountWalk scan workers recorded dictionary fallback declines"
        );
    }

    let mut max_id = 0_usize;
    for (pid, _) in &all_parts {
        max_id = max_id.max(*pid as usize + 1);
    }
    let mut parts_by_id: Vec<Option<RetainedPartSource>> = (0..max_id).map(|_| None).collect();
    let mut merged_null = NullGroupState::default();
    let mut cmp_scratch = RepCompareScratch::new("FusedDictGroupExec[cw_join_null_cmp]", pool);
    for ng in &null_groups {
        if ng.count_star > 0 && (ng.min_rep.is_some() || ng.max_rep.is_some()) {
            for (pid, src) in &all_parts {
                if let Some(slot) = parts_by_id.get_mut(*pid as usize)
                    && slot.is_none()
                {
                    *slot = Some(match src {
                        RetainedPartSource::Dict(d) => RetainedPartSource::Dict(d.clone()),
                        RetainedPartSource::Arrow(a) => RetainedPartSource::Arrow(Arc::clone(a)),
                    });
                }
            }
            break;
        }
    }
    for ng in &null_groups {
        merged_null.merge_from(ng, &parts_by_id, &mut cmp_scratch)?;
    }
    Ok((stores, all_parts, merged_null))
}

/// Joins parallel [`CountWalk`] merge workers across `0..64` partitions.
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, worker fold errors, or join errors.
async fn run_countwalk_merge_phase(
    merge_shared: Arc<CountWalkMergeShared>,
    merge_workers: usize,
    exec_cancel: &CancellationToken,
) -> DataFusionResult<MergeWorkerOut<CountWalkCandidateRow>> {
    let mut merge_join = JoinSet::new();
    for m_idx in 0..merge_workers {
        let s = Arc::clone(&merge_shared);
        merge_join.spawn(async move { run_countwalk_merge_worker(m_idx, s) });
    }
    let mut merged = MergeWorkerOut::new("FusedDictGroupExec[cw_candidates]", &merge_shared.pool);
    while let Some(joined) = tokio::select! {
        biased;
        () = exec_cancel.cancelled() => {
            merge_shared.cancel.cancel();
            abort_and_drain_join_set(&mut merge_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = merge_join.join_next() => res,
    } {
        let res = match joined {
            Ok(Ok(out)) => merged.absorb_worker(out, "countwalk merge candidates"),
            Ok(Err(err)) => Err(err),
            Err(join_err) => Err(DataFusionError::Execution(format!(
                "countwalk merge join error: {join_err}"
            ))),
        };
        if let Err(err) = res {
            merge_shared.cancel.cancel();
            abort_and_drain_join_set(&mut merge_join).await;
            return Err(err);
        }
    }
    Ok(merged)
}

#[cfg(test)]
mod fl_cw_tests {
    use super::*;
    use crate::oracle::engine::topk::CANCEL_POLL_INTERVAL;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    fn test_dict_group_spec() -> Arc<FusedDictGroupSpec> {
        let source_field = Arc::new(Field::new("k", DataType::Utf8, true));
        let table_schema = Arc::new(Schema::new(vec![Arc::clone(&source_field)]));
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let url =
            datafusion::execution::object_store::ObjectStoreUrl::parse("memory://test").expect("url");
        let source = Arc::new(vortex_datafusion::VortexSource::new(
            datafusion_datasource::TableSchema::from(table_schema),
            vortex::session::VortexSession::empty(),
        ));
        let fsc = datafusion_datasource::file_scan_config::FileScanConfigBuilder::new(
            url,
            Arc::clone(&source) as Arc<_>,
        )
        .build();
        Arc::new(FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: source,
            source_scan_col: 0,
            source_field,
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_schema,
            output_mode: AggregateOutputMode::Final,
            has_filter: false,
        })
    }

    fn make_engine_shared(
        pool: Arc<dyn MemoryPool>,
        cancel: CancellationToken,
        top_k: Option<DictTopKSpec>,
    ) -> Arc<EngineMergeShared> {
        let spec = test_dict_group_spec();
        let layout = Arc::new(EngineCountLayout::try_new(&spec, top_k, None).expect("layout"));
        Arc::new(EngineMergeShared {
            stores: Vec::new(),
            parts_by_id: Vec::new(),
            layout,
            spec,
            pbits: FRONT_LIGHT_PBITS,
            top_k,
            global_floor: None,
            next_part: AtomicUsize::new(0),
            cancel: cancel.clone(),
            cancel_flag: crate::oracle::engine::topk::CancelFlag::new(cancel),
            pool,
            work_diag: None,
            render_metrics: None,
        })
    }

    fn make_cw_shared(
        pool: Arc<dyn MemoryPool>,
        cancel: CancellationToken,
        having: Option<DictHavingCountFloor>,
    ) -> Arc<CountWalkMergeShared> {
        let spec = test_dict_group_spec();
        let layout = Arc::new(
            EngineCountWalkLayout::try_new(&spec, having, cancel.clone()).expect("cw layout"),
        );
        Arc::new(CountWalkMergeShared {
            stores: Vec::new(),
            parts_by_id: Vec::new(),
            layout,
            spec,
            top_k: None,
            global_floor: None,
            next_part: AtomicUsize::new(0),
            cancel: cancel.clone(),
            cancel_flag: crate::oracle::engine::topk::CancelFlag::new(cancel),
            pool,
            work_diag: None,
        })
    }

    #[test]
    fn test_front_light_candidates_and_counts_enforce_pool_limit() {
        let tk = DictTopKSpec {
            limit: 2,
            count_agg_idx: 0,
            key_tie_break: None,
        };
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let tight_shared =
            make_engine_shared(Arc::clone(&tight_pool), CancellationToken::new(), Some(tk));
        let rw = tight_shared.layout.desc.words;
        let count_off = tight_shared.layout.desc.slots[tight_shared.layout.count_slot].offset;
        let mut run_words = vec![0_u64; rw * 32];
        for i in 0..32 {
            run_words[i * rw + count_off] = 10;
        }
        let err = collect_partition_candidates(&run_words, &tight_shared, 0)
            .err()
            .expect("tight pool must refuse candidate vec");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tight_pool.reserved(), 0);

        let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let ok_shared =
            make_engine_shared(Arc::clone(&ok_pool), CancellationToken::new(), Some(tk));
        let mut dst = ReservedCandidates::new("test_dst", &ok_pool);
        extract_partition_top_k_candidates(&run_words, &ok_shared, tk, &mut dst)
            .expect("sufficient pool admits boundary ties");
        assert_eq!(dst.rows.len(), 32);
        assert!(dst.res.reserved() >= dst.rows.capacity() * size_of::<EngineCandidateRow>());
        drop(dst);
        assert_eq!(ok_pool.reserved(), 0);

        let mut floor_res = FusedReservation::new("test_floor", &ok_pool);
        let gf = RadixTopKGlobalFloor::try_new_reserved_bounded(2, 1024, &mut floor_res)
            .expect("floor")
            .expect("some floor");
        let counts_err = observe_reserved_top_k_counts(
            Some(&gf),
            &[1_u64; 32],
            |&v| v,
            &CancellationToken::new(),
            &tight_pool,
            "tight_counts",
        )
        .expect_err("tight pool must refuse floor counts vec");
        assert!(matches!(counts_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tight_pool.reserved(), 0);
        drop((gf, floor_res));
        assert_eq!(ok_pool.reserved(), 0);
    }

    #[test]
    fn test_front_light_collect_candidates_polls_cancel() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let shared = make_engine_shared(Arc::clone(&pool), cancel, None);
        let run_words = vec![0_u64; shared.layout.desc.words * (CANCEL_POLL_INTERVAL + 16)];
        let err = collect_partition_candidates(&run_words, &shared, 0)
            .err()
            .expect("cancelled token must abort candidate extraction");
        assert!(err.to_string().contains("query cancelled"));
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_countwalk_extract_fold_rows_enforces_pool_limit() {
        let having = Some(DictHavingCountFloor {
            count_agg_idx: 0,
            min_count: 1,
        });
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let tight_parted =
            make_cw_shared(Arc::clone(&tight_pool), CancellationToken::new(), having);
        let mut cmp_scratch = RepCompareScratch::new("test_cmp", &tight_pool);
        let rw = tight_parted.layout.desc.words;
        let run_words = vec![1_u64; rw * 16];
        let err = extract_fold_rows(&run_words, &tight_parted, &mut cmp_scratch)
            .err()
            .expect("tight pool must refuse parted having entries");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(cmp_scratch);
        assert_eq!(tight_pool.reserved(), 0);

        let tight_plain = make_cw_shared(Arc::clone(&tight_pool), CancellationToken::new(), None);
        let mut cmp_scratch = RepCompareScratch::new("test_cmp_plain", &tight_pool);
        let plain_words = vec![1_u64; tight_plain.layout.desc.words * 16];
        let err = extract_fold_rows(&plain_words, &tight_plain, &mut cmp_scratch)
            .err()
            .expect("tight pool must refuse plain fold rows");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(cmp_scratch);
        assert_eq!(tight_pool.reserved(), 0);
    }

    #[test]
    fn test_countwalk_extract_and_floor_counts_poll_cancel_and_reserve() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let shared = make_cw_shared(Arc::clone(&pool), cancel.clone(), None);
        let mut cmp_scratch = RepCompareScratch::new("test_cmp_cancel", &pool);
        let run_words = vec![1_u64; shared.layout.desc.words * (CANCEL_POLL_INTERVAL + 8)];
        let err = extract_fold_rows(&run_words, &shared, &mut cmp_scratch)
            .err()
            .expect("cancelled extract_fold_rows must return error");
        assert!(err.to_string().contains("query cancelled"));

        let mut floor_res = FusedReservation::new("test_floor", &pool);
        let gf = RadixTopKGlobalFloor::try_new_reserved_bounded(2, 1024, &mut floor_res)
            .expect("floor")
            .expect("some floor");
        let active_cancel = CancellationToken::new();
        let rows = vec![1_u64; CANCEL_POLL_INTERVAL * 2 + 5];
        let mut seen = 0_usize;
        let err = observe_reserved_top_k_counts(
            Some(&gf),
            &rows,
            |&v| {
                seen += 1;
                if seen == CANCEL_POLL_INTERVAL + 1 {
                    active_cancel.cancel();
                }
                v
            },
            &active_cancel,
            &pool,
            "test_counts",
        )
        .expect_err("mid-loop cancel must trip at next CANCEL_POLL_INTERVAL poll");
        assert!(err.to_string().contains("query cancelled"));
        drop(gf);
        drop(floor_res);
        assert_eq!(pool.reserved(), 0);
    }

    async fn build_single_file_fixture(
        rows: usize,
        distinct: usize,
    ) -> (
        Arc<dyn ObjectStore>,
        Vec<datafusion_datasource::file_groups::FileGroup>,
        arrow::datatypes::SchemaRef,
        vortex::session::VortexSession,
    ) {
        use arrow::array::StringArray;
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion_datasource::file_groups::FileGroup;
        use object_store::ObjectStoreExt as _;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjectPath;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let vals: Vec<Option<String>> = (0..rows)
            .map(|r| (r % 50 != 0).then(|| format!("https://ex.com/path/{:04}", r % distinct)))
            .collect();
        let arr = Arc::new(StringArray::from(vals));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
        let vx_arr = session.arrow().from_arrow_record_batch(rb, &schema).expect("vx");
        let mut buf = Vec::new();
        session.write_options().write(&mut buf, vx_arr.to_array_stream()).await.expect("write");
        let size = u64::try_from(buf.len()).expect("u64");
        store.put(&ObjectPath::from("single.vortex"), bytes::Bytes::from(buf).into()).await.expect("put");
        let mut pf = PartitionedFile::new("single.vortex", size);
        pf.statistics = Some(Arc::new(datafusion::common::Statistics {
            num_rows: datafusion::common::stats::Precision::Exact(rows),
            ..datafusion::common::Statistics::new_unknown(&schema)
        }));
        (store, vec![FileGroup::new(vec![pf])], schema, session)
    }

    fn collect_key_cnt_map(batches: &[RecordBatch]) -> std::collections::BTreeMap<Option<String>, i64> {
        use arrow::array::Array as _;
        let mut out = std::collections::BTreeMap::new();
        for rb in batches {
            let ks = rb.column(0).as_any().downcast_ref::<arrow::array::StringArray>().expect("k");
            let cs = rb.column(1).as_any().downcast_ref::<arrow::array::Int64Array>().expect("c");
            for i in 0..rb.num_rows() {
                let k = (!ks.is_null(i)).then(|| ks.value(i).to_owned());
                *out.entry(k).or_insert(0) += cs.value(i);
            }
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_b1_parallel_single_file_row_partitioned_scan() {
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use datafusion_datasource::file_scan_config::FileScanConfigBuilder;

        let (store, fgs, schema, session) = build_single_file_fixture(65_536, 32).await;
        let url = datafusion::execution::object_store::ObjectStoreUrl::parse("memory://test").expect("u");
        let vsrc = Arc::new(vortex_datafusion::VortexSource::new(
            datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
            session,
        ));
        let fsc = FileScanConfigBuilder::new(url.clone(), Arc::clone(&vsrc) as Arc<_>)
            .with_file_groups(fgs)
            .build();
        assert!(is_parallel_row_range_eligible(&fsc, &vsrc, &store, 4));
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let spec = FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: vsrc,
            source_scan_col: 0,
            source_field: Arc::clone(&schema.fields()[0]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Final,
            output_schema: out_schema,
            has_filter: false,
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let run = |parts: usize, hooks: Option<DictExecTestHooks>| {
            let (sp, st, u, p) = (spec.clone(), Arc::clone(&store), url.clone(), Arc::clone(&pool));
            async move {
                let rt = RuntimeEnvBuilder::new().with_memory_pool(p).build_arc().expect("rt");
                rt.register_object_store(u.as_ref(), st);
                let cfg = SessionConfig::new().with_target_partitions(parts);
                let ctx = SessionContext::new_with_config_rt(cfg, rt);
                let mut exec = FusedDictGroupExec::from_spec(sp);
                if let Some(h) = hooks {
                    exec = exec.with_test_hooks(h);
                }
                datafusion::physical_plan::collect(Arc::new(exec), ctx.task_ctx()).await.expect("collect")
            }
        };
        let hooks = DictExecTestHooks::default();
        let active = Arc::clone(&hooks.active_workers);
        let b1 = run(1, None).await;
        let b4 = run(4, Some(hooks)).await;
        assert!(active.load(Ordering::Relaxed) >= 2);
        assert_eq!(collect_key_cnt_map(&b1), collect_key_cnt_map(&b4));
        assert_eq!(pool.reserved(), 0);
    }

    fn make_cw_test_worker_shared(
        spec: &Arc<FusedDictGroupSpec>,
        pool: &Arc<dyn MemoryPool>,
        work_diag: DictWorkDiagnosticCounts,
        cancel: CancellationToken,
    ) -> Arc<CountWalkScanShared> {
        let mut lay = EngineCountWalkLayout::try_new(spec, None, cancel.clone()).expect("cw lay");
        lay.native_prefix_pattern =
            Some(crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern { strip_www: false });
        let cw_words =
            crate::oracle::engine::countwalk::countwalk_storage_words(lay.desc.words).expect("cww");
        Arc::new(CountWalkScanShared {
            scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 1)),
            scan_pool: Arc::new(SharedFileScanPool::empty()),
            parallel_row_range: false,
            spec: Arc::clone(spec),
            layout: Arc::new(lay),
            object_store: Arc::new(object_store::memory::InMemory::new()),
            cancel: Some(cancel),
            work_diag: Some(work_diag),
            substrate: DictGroupSubstrateMetrics {
                files_opened: datafusion::physical_plan::metrics::Count::new(),
                scans_built: datafusion::physical_plan::metrics::Count::new(),
                segments_scanned: datafusion::physical_plan::metrics::Count::new(),
                bytes_read: datafusion::physical_plan::metrics::Count::new(),
                input_rows: datafusion::physical_plan::metrics::Count::new(),
            },
            pool: Arc::clone(pool),
            next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            worker_count: 1,
            t1_words: 4_096,
            cw_words,
            worker_barrier: None,
            active_workers: None,
        })
    }

    #[test]
    fn test_b2_countwalk_preserves_filter_slice_and_oversized_domain() {
        use crate::oracle::engine::countwalk::PERCODE_CODE_DOMAIN;
        use crate::oracle::engine::t1::{T1, T1Plan};
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use datafusion::physical_plan::metrics::Count;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{DictArray, FilterArray, PrimitiveArray, SliceArray, VarBinViewArray};
        use vortex::array::validity::Validity;
        use vortex::mask::Mask;

        let vals = VarBinViewArray::from_iter_str(["a", "b", "c"]).into_array();
        let codes = PrimitiveArray::from_iter([0_u32, 1, 2, 0, 1, 2]).into_array();
        let dict = DictArray::try_new(codes, vals).expect("dict").into_array();
        let sliced = SliceArray::new(dict, 2..6).into_array();
        let filt = FilterArray::try_new(sliced, Mask::from_iter([true, false, true, true]))
            .expect("filt")
            .into_array();
        let mut leaves = Vec::new();
        unwrap_dict_leaves(filt, 0..3, vec![Validity::AllValid], &mut leaves).expect("unwrap");
        assert!(matches!(
            leaves.as_slice(),
            [UnwrappedDictLeaf::Dict { codes_span, .. }] if codes_span.len() == 3
        ));

        let big_n = PERCODE_CODE_DOMAIN + 10;
        let big_vals: Vec<String> = (0..big_n).map(|i| format!("https://h{}.ex/p/{i}", i % 2)).collect();
        let big_v = VarBinViewArray::from_iter_str(big_vals.iter().map(String::as_str)).into_array();
        let base_code = u32::try_from(PERCODE_CODE_DOMAIN).expect("u32");
        let big_c = PrimitiveArray::from_iter((0..200_u32).map(|i| base_code + (i % 6))).into_array();
        let mut spec = (*test_dict_group_spec()).clone();
        spec.aggs = vec![
            DictGroupAggKind::CountStar,
            DictGroupAggKind::AvgLengthSameCol {
                metric: crate::oracle::fused::dictionary::countwalk::LengthMetric::ByteLength,
            },
            DictGroupAggKind::MinSameCol { data_type: DataType::Utf8 },
        ];
        let spec = Arc::new(spec);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let work_diag = DictWorkDiagnosticCounts {
            code_domain_rows: Count::new(),
            deferred_materializations: Count::new(),
            full_string_fallback_rows: Count::new(),
        };
        let shared = make_cw_test_worker_shared(
            &spec,
            &pool,
            work_diag.clone(),
            CancellationToken::new(),
        );
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = CountWalkWorkerState {
            shared: &shared,
            t1: T1::try_open(&mut t1_buf, &shared.layout.desc, T1Plan::default()).expect("t1"),
            cw: crate::oracle::engine::countwalk::CountWalk::try_open(
                &mut cw_buf,
                shared.layout.cw_plan.clone(),
            )
            .expect("cw"),
            store: crate::oracle::engine::block_store::BlockStore::new(
                COUNTWALK_PARTS,
                shared.layout.desc.words,
                FusedReservation::new("b", &pool),
            )
            .expect("bs"),
            lane: PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
            derived_res: FusedReservation::new("d", &pool),
            derived_caches: super::DerivedDictCodeCache::new(&pool),
            seen_dicts: HashMap::new(),
            code_counter: LocalCodeCounter::new(),
            decline_counts: crate::oracle::engine::countwalk::CountWalkDeclineCounts::default(),
            local_parts: Vec::new(),
            null_group: NullGroupState::with_pool("n", &pool),
            scan_counts: WorkerScanCounts::default(),
            segments_scanned: 0,
            input_rows: 0,
            fc_scratch: None,
            live_scratch: Vec::new(),
            chunk_scratch: super::CountWalkChunkScratch::new(&pool),
        };
        assert!(w.try_consume_dict_span(&big_v, big_c, &[Validity::AllValid]).expect("ok"));
        w.flush_pending_counter().expect("flush");
        assert_eq!(work_diag.full_string_fallback_rows.value(), 0);
        assert_eq!(work_diag.code_domain_rows.value(), 200);
        w.clear_segment_derived_state();
        drop(w);
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_b3_front_light_predecode_cache_and_deferred_fp_local_counter() {
        use crate::oracle::engine::t1::{T1, T1Plan};
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::validity::Validity;

        let dict_vals: Vec<String> = (0..4_096).map(|i| format!("v-{i}")).collect();
        let vals = VarBinViewArray::from_iter_str(dict_vals.iter().map(String::as_str)).into_array();
        let c1 = PrimitiveArray::from_iter([1_u32, 2, 1]).into_array();
        let c2 = PrimitiveArray::from_iter([2_u32, 3]).into_array();
        let spec = test_dict_group_spec();
        let lay = Arc::new(EngineCountLayout::try_new(&spec, None, None).expect("lay"));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let shared = Arc::new(FrontLightScanShared {
            scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 1)),
            scan_pool: Arc::new(SharedFileScanPool::empty()),
            parallel_row_range: false,
            vortex_source: Arc::clone(&spec.vortex_source),
            file_scan_config: spec.file_scan_config.clone(),
            key_scan_cols: vec![0],
            key_fields: vec![Arc::clone(&spec.source_field)],
            layout: Arc::clone(&lay),
            object_store: Arc::new(object_store::memory::InMemory::new()),
            cancel: None,
            work_diag: None,
            substrate: None,
            pool: Arc::clone(&pool),
            next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            allow_fp_only: false,
            t1_plan: T1Plan::default(),
            pbits: FRONT_LIGHT_PBITS,
            t1_words: 4_096,
            front_words: 1_024,
            slab_depot: crate::oracle::engine::block_store::SlabDepot::new(),
            worker_barrier: None,
            active_workers: None,
        });
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
        let mut w = FrontLightWorkerState {
            shared: &shared,
            t1: T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1"),
            front: crate::oracle::engine::front_light::FrontLight::try_open(&mut fl_buf, lay.front_plan.clone()).expect("fl"),
            store: crate::oracle::engine::block_store::BlockStore::new(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("b", &pool)).expect("bs"),
            lane: PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
            dict_cache: HashMap::new(),
            tuple_part_cache: HashMap::new(),
            local_parts: Vec::new(),
            fl_code_counter: LocalCodeCounter::new(),
            fl_counter_res: FusedReservation::new("c", &pool),
            local_fp_fold: LocalFrontLightFpFold::new(),
            active_front_id_key: None,
            fc_scratch: None,
            scan_counts: WorkerScanCounts::default(),
            segments_scanned: 0,
            input_rows: 0,
            null_rows: 0,
            multi_u32_scratch: vec![[0_u32; 1_024]],
            multi_mask_scratch: vec![[false; 1_024]],
        };
        assert!(w.try_consume_single_dict_leaf(&vals, c1, &[Validity::AllValid]).expect("ok1"));
        assert!(w.try_consume_single_dict_leaf(&vals, c2, &[Validity::AllValid]).expect("ok2"));
        assert_eq!(w.dict_cache.len(), 1);
        assert!(w.dict_cache.values().next().expect("cached").binding.fingerprints_slice().is_some());
        w.flush_local_code_counter().expect("flush");
        let mut st = w.store;
        w.t1.finish(&mut st).expect("fin");
        assert!(st.total_records() <= 5);
        let _ = w.fl_counter_res.sync_exact(0);
        drop((st, w.lane, w.fl_counter_res, w.dict_cache, shared));
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_b4_batched_candidate_resolution_dedup_and_offset_top_k() {
        use arrow::array::Array as _;
        use crate::oracle::engine::key::{CodeRepresentative, fp128_bytes};
        use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
        use crate::storage::file_cache::DictFingerprintTable;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let keys: Vec<String> = (0..128).map(|i| format!("key-{i:03}")).collect();
        let fps: Vec<[u64; 2]> = keys.iter().map(|s| fp128_bytes(s.as_bytes())).collect();
        let encoded: Vec<Vec<u8>> = keys
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if i % 32 == 0 {
                    s.as_bytes().to_vec()
                } else {
                    [&[4_u8][..], &s.as_bytes()[4..]].concat()
                }
            })
            .collect();
        let vals = VarBinViewArray::from_iter_bin(encoded.iter().map(Vec::as_slice)).into_array();
        let fp_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable {
                fingerprints: fps.into_boxed_slice(),
                validity: None,
            },
            vals,
        ));
        fp_entry.reset_resolve_block_calls();
        let spec = test_dict_group_spec();
        let tk = DictTopKSpec {
            limit: 4,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let render_metrics = Arc::new(TopKRenderMetrics::default());
        let shared = EngineMergeShared {
            stores: Vec::new(),
            parts_by_id: vec![
                Some(RetainedPartSource::Dict(DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)))),
                Some(RetainedPartSource::Dict(DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)))),
            ],
            layout: Arc::new(EngineCountLayout::try_new(&spec, Some(tk), None).expect("layout")),
            spec,
            pbits: FRONT_LIGHT_PBITS,
            top_k: Some(tk),
            global_floor: None,
            next_part: AtomicUsize::new(0),
            cancel: CancellationToken::new(),
            cancel_flag: crate::oracle::engine::topk::CancelFlag::new(CancellationToken::new()),
            pool: Arc::clone(&pool),
            work_diag: None,
            render_metrics: Some(Arc::clone(&render_metrics)),
        };
        let mut rows = ReservedCandidates::new("c", &pool);
        for (pid, code, cnt) in [(0, 10, 50), (1, 10, 50), (0, 90, 40), (1, 35, 40), (0, 2, 10)] {
            rows.push(
                EngineCandidateRow {
                    is_null: false,
                    count_star: cnt,
                    count_nonnull: cnt,
                    sort_cnt: cnt,
                    rep: CodeRepresentative::new(pid, code),
                    resolved_bytes: None,
                },
                "push",
            )
            .expect("push");
        }
        rows.push(
            EngineCandidateRow {
                is_null: true,
                count_star: 45,
                count_nonnull: 0,
                sort_cnt: 45,
                rep: CodeRepresentative::new(0, 0),
                resolved_bytes: None,
            },
            "push_null",
        )
        .expect("push_null");
        let out = reduce_and_emit_engine_top_k_reserved(rows, &shared, tk, &pool).expect("emit");
        let batches = out.into_batches();
        let rb = &batches[0];
        assert_eq!(rb.num_rows(), 4);
        let ks = rb.column(0).as_any().downcast_ref::<arrow::array::StringArray>().expect("ks");
        assert_eq!(ks.value(0), "key-010");
        assert_eq!(ks.value(1), "key-010");
        assert!(ks.is_null(2));
        assert_eq!(ks.value(3), "key-035");
        assert_eq!(fp_entry.resolve_block_calls(), 3);
        assert!(render_metrics.max_compressed_restart_entries.load(Ordering::Relaxed) <= 32);
        drop((batches, shared, fp_entry));
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_countwalk_chunk_scratch_reuses_capacity_and_enforces_tight_pool() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let spec = test_dict_group_spec();
        let lay = EngineCountWalkLayout::try_new(&spec, None, CancellationToken::new()).expect("lay");
        let mut scratch = super::CountWalkChunkScratch::new(&pool);
        scratch.prepare_for_chunk(256).expect("prep1");
        scratch.reserve_arena_extra(2048).expect("arena1");
        let off = scratch.arena.len();
        scratch.arena.extend_from_slice(b"https://alpha.example/zzz");
        let end = scratch.arena.len();
        super::fold_arena_derived_bucket(
            &mut scratch,
            (&lay, false, true),
            (0, 3, 25),
            (off, end),
            Some((off, off + 13)),
        )
        .expect("fold1");
        let warm_reserved = scratch.reserved_bytes();
        assert!(warm_reserved >= 16 * 1024);
        scratch.clear_for_next_chunk();
        assert_eq!(scratch.reserved_bytes(), warm_reserved);
        scratch.prepare_for_chunk(256).expect("prep2");
        let off2 = scratch.arena.len();
        scratch.arena.extend_from_slice(b"http://alpha.example/aaa");
        let end2 = scratch.arena.len();
        super::fold_arena_derived_bucket(
            &mut scratch,
            (&lay, false, true),
            (1, 5, 24),
            (off2, end2),
            Some((off2, off2 + 13)),
        )
        .expect("fold2");
        assert_eq!(scratch.reserved_bytes(), warm_reserved);
        scratch.release_all();
        assert_eq!(pool.reserved(), 0);

        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
        let mut tiny_scratch = super::CountWalkChunkScratch::new(&tiny_pool);
        let err = tiny_scratch
            .prepare_for_chunk(1_024)
            .expect_err("tight pool must reject scratch growth");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        tiny_scratch.release_all();
        assert_eq!(tiny_pool.reserved(), 0);
    }

    #[test]
    fn test_front_light_local_fp_fold_collapses_across_batches_and_dicts() {
        use crate::oracle::engine::t1::{T1, T1Plan};
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::validity::Validity;

        let dict_a: Vec<String> = (0..4_096).map(|i| format!("url-{i}")).collect();
        let mut dict_b: Vec<String> = (0..4_096).map(|i| format!("other-{i}")).collect();
        dict_b[10] = "url-1".to_owned();
        dict_b[20] = "url-2".to_owned();
        let vals_a = VarBinViewArray::from_iter_str(dict_a.iter().map(String::as_str)).into_array();
        let vals_b = VarBinViewArray::from_iter_str(dict_b.iter().map(String::as_str)).into_array();
        let spec = test_dict_group_spec();
        let lay = Arc::new(EngineCountLayout::try_new(&spec, None, None).expect("lay"));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let shared = Arc::new(FrontLightScanShared {
            scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 1)),
            scan_pool: Arc::new(SharedFileScanPool::empty()),
            parallel_row_range: false,
            vortex_source: Arc::clone(&spec.vortex_source),
            file_scan_config: spec.file_scan_config.clone(),
            key_scan_cols: vec![0],
            key_fields: vec![Arc::clone(&spec.source_field)],
            layout: Arc::clone(&lay),
            object_store: Arc::new(object_store::memory::InMemory::new()),
            cancel: None,
            work_diag: None,
            substrate: None,
            pool: Arc::clone(&pool),
            next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            allow_fp_only: false,
            t1_plan: T1Plan::default(),
            pbits: FRONT_LIGHT_PBITS,
            t1_words: 4_096,
            front_words: 1_024,
            slab_depot: crate::oracle::engine::block_store::SlabDepot::new(),
            worker_barrier: None,
            active_workers: None,
        });
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
        let mut w = FrontLightWorkerState {
            shared: &shared,
            t1: T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1"),
            front: crate::oracle::engine::front_light::FrontLight::try_open(&mut fl_buf, lay.front_plan.clone()).expect("fl"),
            store: crate::oracle::engine::block_store::BlockStore::new(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("b", &pool)).expect("bs"),
            lane: PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
            dict_cache: HashMap::new(),
            tuple_part_cache: HashMap::new(),
            local_parts: Vec::new(),
            fl_code_counter: LocalCodeCounter::new(),
            fl_counter_res: FusedReservation::new("c", &pool),
            local_fp_fold: LocalFrontLightFpFold::new(),
            active_front_id_key: None,
            fc_scratch: None,
            scan_counts: WorkerScanCounts::default(),
            segments_scanned: 0,
            input_rows: 0,
            null_rows: 0,
            multi_u32_scratch: vec![[0_u32; 1_024]],
            multi_mask_scratch: vec![[false; 1_024]],
        };
        let ca = PrimitiveArray::from_iter([1_u32, 2, 1, 3]).into_array();
        let cb = PrimitiveArray::from_iter([10_u32, 20, 10]).into_array();
        assert!(w.try_consume_single_dict_leaf(&vals_a, ca, &[Validity::AllValid]).expect("ok_a"));
        assert!(w.try_consume_single_dict_leaf(&vals_b, cb, &[Validity::AllValid]).expect("ok_b"));
        w.flush_local_code_counter().expect("flush");
        let mut st = w.store;
        w.t1.finish(&mut st).expect("fin");
        assert!(st.total_records() <= 5);
        w.local_fp_fold.release();
        let _ = w.fl_counter_res.sync_exact(0);
        drop((st, w.lane, w.fl_counter_res, w.dict_cache, shared));
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_countwalk_borrowed_native_prefix_skips_arena_copy() {
        use crate::oracle::vortex_engine::dict_eval::{
            PrefixDelimPattern, extract_prefix_delim_bytes,
        };
        use vortex::array::arrays::VarBinViewArray;
        use vortex::mask::Mask;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut spec = (*test_dict_group_spec()).clone();
        spec.aggs.push(DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        });
        let spec = Arc::new(spec);
        let lay = EngineCountWalkLayout::try_new(&spec, None, CancellationToken::new())
            .expect("lay");
        let vals = VarBinViewArray::from_iter_str([
            "https://www.alpha.example/p1",
            "http://alpha.example/p2",
        ]);
        let dict_slice = DictValuesSlice::VarBinView {
            values: vals,
            validity: Mask::AllTrue(2),
        };
        let mut scratch = super::CountWalkChunkScratch::new(&pool);
        scratch.prepare_for_borrowed_chunk(2).expect("prep");
        let arena_bytes = scratch.arena_backing_bytes();
        let mut fc_scratch = None;
        let pat = PrefixDelimPattern { strip_www: true };
        for (code, count) in [(0_u32, 3_u64), (1_u32, 2_u64)] {
            let table = &mut scratch.table;
            super::with_dict_code_opt_bytes(&dict_slice, code, &mut fc_scratch, |opt| {
                let orig = opt.expect("valid");
                let derived = extract_prefix_delim_bytes(orig, pat, true).0;
                super::fold_derived_bucket(
                    table,
                    arena_bytes,
                    (&lay, false, true),
                    (code, count, orig.len() as u64),
                    orig,
                    derived,
                )
            })
            .expect("fold");
        }
        assert_eq!(scratch.arena.capacity(), 0);
        assert_eq!(scratch.table.buckets.len(), 1);
        assert_eq!(scratch.table.buckets[0].count, 5);
        assert_eq!(scratch.table.buckets[0].min_code, 1);
        scratch.release_all();
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_countwalk_carried_derived_unsorted_min_and_exact_bytes() {
        use crate::oracle::engine::key::fp128_bytes;
        use crate::oracle::fused::dictionary::countwalk::LengthMetric;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut spec = (*test_dict_group_spec()).clone();
        spec.aggs = vec![
            DictGroupAggKind::AvgLengthSameCol { metric: LengthMetric::CharLength },
            DictGroupAggKind::CountStar,
            DictGroupAggKind::MinSameCol { data_type: DataType::Utf8 },
        ];
        let spec = Arc::new(spec);
        let lay = EngineCountWalkLayout::try_new(&spec, None, CancellationToken::new()).expect("lay");
        let mut scratch = super::CountWalkChunkScratch::new(&pool);
        scratch.prepare_for_borrowed_chunk(4).expect("prep");

        let shape = (&lay, false, true);
        let fp_alpha = fp128_bytes(b"alpha.example");
        let fp_beta = fp128_bytes(b"beta.example");
        scratch.fold_or_carry_derived(shape, (0, 3, 28), fp_alpha, b"https://www.alpha.example/z1", b"alpha.example").expect("c0");
        scratch.fold_or_carry_derived(shape, (1, 5, 22), fp_alpha, b"http://alpha.example/a", b"alpha.example").expect("c1");
        assert!(scratch.table.buckets.is_empty(), "contiguous equal derived images stay carried");
        scratch.fold_or_carry_derived(shape, (2, 2, 20), fp_beta, b"http://beta.example/x", b"beta.example").expect("c2");
        assert_eq!(scratch.table.buckets.len(), 1);
        scratch.fold_or_carry_derived(shape, (3, 4, 23), fp_alpha, b"http://alpha.example/b", b"alpha.example").expect("c3");
        scratch.flush_carried_derived(shape).expect("flush");

        assert_eq!(scratch.table.buckets.len(), 2);
        let b0 = &scratch.table.buckets[0];
        assert_eq!(b0.count, 12);
        assert_eq!(b0.sum_len, 3 * 28 + 5 * 22 + 4 * 23);
        assert_eq!(b0.min_code, 1);
        scratch.release_all();
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn test_rep_compare_scratch_reuses_decode_buffers_and_reserves() {
        use crate::oracle::engine::key::{CodeRepresentative, fp128_bytes};
        use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
        use crate::storage::file_cache::DictFingerprintTable;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let keys = ["https://www.alpha.example/zzz", "http://alpha.example/aaa", "https://beta.example/m"];
        let fps: Vec<[u64; 2]> = keys.iter().map(|s| fp128_bytes(s.as_bytes())).collect();
        let encoded: Vec<Vec<u8>> = keys
            .iter()
            .enumerate()
            .map(|(i, s)| if i == 0 { s.as_bytes().to_vec() } else { [&[0_u8][..], s.as_bytes()].concat() })
            .collect();
        let vals = VarBinViewArray::from_iter_bin(encoded.iter().map(Vec::as_slice)).into_array();
        let fp_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable { fingerprints: fps.into_boxed_slice(), validity: None },
            vals,
        ));
        let parts = vec![Some(RetainedPartSource::Dict(DictValuesSlice::FrontCodedFingerprints(
            Arc::clone(&fp_entry),
        )))];
        let mut cmp = super::RepCompareScratch::new("test_cmp_reuse", &pool);
        assert_eq!(cmp.compare_rep_bytes(CodeRepresentative::new(0, 0), CodeRepresentative::new(0, 1), &parts).expect("cmp1"), std::cmp::Ordering::Greater);
        assert!(cmp.fc_a.is_some() && cmp.fc_b.is_some());
        let cap_after_first = cmp.buf_a.capacity() + cmp.buf_b.capacity();
        assert_eq!(cmp.res.reserved(), cap_after_first);
        assert_eq!(cmp.compare_rep_bytes(CodeRepresentative::new(0, 1), CodeRepresentative::new(0, 2), &parts).expect("cmp2"), std::cmp::Ordering::Less);
        assert_eq!(cmp.buf_a.capacity() + cmp.buf_b.capacity(), cap_after_first);
        drop(cmp);
        drop(parts);
        drop(fp_entry);
        assert_eq!(pool.reserved(), 0);

        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
        let mut tiny_cmp = super::RepCompareScratch::new("tiny", &tiny_pool);
        let vals_ok = VarBinViewArray::from_iter_bin(encoded.iter().map(Vec::as_slice)).into_array();
        let fp_ok = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable { fingerprints: vec![[1, 2]; 3].into_boxed_slice(), validity: None },
            vals_ok,
        ));
        let p_tiny = vec![Some(RetainedPartSource::Dict(DictValuesSlice::FrontCodedFingerprints(fp_ok)))];
        let err = tiny_cmp.compare_rep_bytes(CodeRepresentative::new(0, 0), CodeRepresentative::new(0, 1), &p_tiny).expect_err("oom");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(tiny_cmp);
        assert_eq!(tiny_pool.reserved(), 0);
    }

    #[test]
    fn test_fl_scoped_bypass_4w_forces_t1_flush_and_preserves_records() {
        use crate::oracle::engine::t1::{T1, T1BypassPolicy, T1Plan};
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::validity::Validity;

        let dict: Vec<String> = (0..8_192).map(|i| format!("https://ex.test/p/{i}")).collect();
        let vals = VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
        let spec = test_dict_group_spec();
        let lay = Arc::new(
            EngineCountLayout::try_new_with_config(&spec, &spec.file_scan_config, None, None, None)
                .expect("lay"),
        );
        assert_eq!(lay.desc.words, 4);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let t1_plan = T1Plan {
            pinned_partition_bits: Some(FRONT_LIGHT_PBITS),
            policy: T1BypassPolicy { declared_bypass: true, ..T1BypassPolicy::default() },
            ..T1Plan::default()
        };
        let shared = Arc::new(FrontLightScanShared {
            scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 1)),
            scan_pool: Arc::new(SharedFileScanPool::empty()), parallel_row_range: false,
            vortex_source: Arc::clone(&spec.vortex_source), file_scan_config: spec.file_scan_config.clone(),
            key_scan_cols: vec![0], key_fields: vec![Arc::clone(&spec.source_field)],
            layout: Arc::clone(&lay), object_store: Arc::new(object_store::memory::InMemory::new()),
            cancel: None, work_diag: None, substrate: None, pool: Arc::clone(&pool),
            next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)), allow_fp_only: false,
            t1_plan, pbits: FRONT_LIGHT_PBITS, t1_words: 8_192, front_words: 1_024,
            slab_depot: crate::oracle::engine::block_store::SlabDepot::new(),
            worker_barrier: None, active_workers: None,
        });
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 16_384], vec![0_u64; 1_024]);
        let mut w = FrontLightWorkerState {
            shared: &shared,
            t1: T1::try_open(&mut t1_buf, &lay.desc, t1_plan).expect("t1"),
            front: crate::oracle::engine::front_light::FrontLight::try_open(&mut fl_buf, lay.front_plan.clone()).expect("fl"),
            store: crate::oracle::engine::block_store::BlockStore::new(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("b", &pool)).expect("bs"),
            lane: PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
            dict_cache: HashMap::new(), tuple_part_cache: HashMap::new(), local_parts: Vec::new(),
            fl_code_counter: LocalCodeCounter::new(), fl_counter_res: FusedReservation::new("c", &pool),
            local_fp_fold: LocalFrontLightFpFold::new(), active_front_id_key: None, fc_scratch: None,
            scan_counts: WorkerScanCounts::default(), segments_scanned: 0, input_rows: 0, null_rows: 0,
            multi_u32_scratch: vec![[0_u32; 1_024]], multi_mask_scratch: vec![[false; 1_024]],
        };
        assert!(w.t1.is_bypass_4w_eligible());
        let codes: Vec<u32> = (0..8_192_u32).collect();
        let ca = PrimitiveArray::from_iter(codes).into_array();
        assert!(w.try_consume_single_dict_leaf(&vals, ca, &[Validity::AllValid]).expect("consume"));
        w.flush_local_code_counter().expect("flush");
        assert!(w.t1.flushes() > 0, "expected forced T1 pool flush during 4w drain");
        let mut st = w.store;
        w.t1.finish(&mut st).expect("fin");
        assert_eq!(st.total_records(), 8_192);
        w.local_fp_fold.release();
        let _ = w.fl_counter_res.sync_exact(0);
        drop((st, w.lane, w.fl_counter_res, w.dict_cache, shared));
        assert_eq!(pool.reserved(), 0);
    }
}
