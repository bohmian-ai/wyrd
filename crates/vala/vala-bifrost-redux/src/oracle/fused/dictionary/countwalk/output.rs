use super::{
    AggLaneSlot, AggregateOutputMode, Arc, ArrayRef, BinaryBuilder, BinaryViewBuilder, Buffer,
    DataFusionError, DataFusionResult, DataType, DeferredStringExtremum, DerivedFpGroupKeys,
    DerivedFpRep, DictGroupAccumulator, DictGroupAggKind, DictHavingCountFloor, DictRegistry,
    DictTopKSpec, DictValuesSlice, DictWorkDiagnosticCounts, EmitBatchOpts, Float64Builder,
    FusedReservation, GroupKey, GroupKeyTable, Int32Builder, Int64Builder, LEN_MINMAX_EMPTY,
    LargeBinaryBuilder, LengthSumCount, NullBufferBuilder, OffsetBuffer, Ordering, RecordBatch,
    SchemaRef, StringArena, StringViewBuilder, UInt32Builder, UInt64Builder,
};
use crate::storage::dictionary::derive::{PrefixDelimPattern, extract_prefix_delim_bytes};

use num_traits::ToPrimitive as _;

impl DictGroupAccumulator {
    /// Selects up to `spec.limit` winning `(part_idx, group_idx)` pairs across
    /// key-disjoint `parts` ordered by `(count DESC, key_tie_break)` using a
    /// bounded max-heap of size `spec.limit` with an `O(1)` minimum-count
    /// fast-reject threshold so non-winning groups never touch `StringArena`.
    ///
    /// Pre-admits the heap and winner-index buffer against `pool` (when
    /// supplied) and reserves the heap backing fallibly before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// heap reservation or fallible allocation fails.
    pub(super) fn select_top_k_from_partitions(
        parts: &[Self],
        spec: DictTopKSpec,
        having_count_floor: Option<DictHavingCountFloor>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    ) -> DataFusionResult<Vec<(usize, usize)>> {
        let limit = spec.limit;
        let total_groups: usize = parts.iter().map(Self::len).sum();
        if limit == 0 || total_groups == 0 {
            return Ok(Vec::new());
        }
        let effective_limit = limit.min(total_groups);
        let heap_cap = effective_limit.saturating_add(1);
        let (key_descending, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));

        let heap_res = if let Some(pool) = pool {
            let mut res = crate::oracle::fused::memory::FusedReservation::new(
                "FusedDictGroupExec::top_k_heap",
                pool,
            );
            let heap_bytes = heap_cap
                .saturating_mul(std::mem::size_of::<TopKHeapEntry<'_>>())
                .saturating_add(
                    effective_limit.saturating_mul(std::mem::size_of::<(usize, usize)>()),
                );
            res.sync_exact(heap_bytes)?;
            Some(res)
        } else {
            None
        };

        let mut heap_buf: Vec<TopKHeapEntry<'_>> = Vec::new();
        heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("DictTopK heap allocation failed: {e}"))
        })?;
        let mut selector = TopKHeapSelector::new(heap_buf, limit, key_descending, key_nulls_first);

        for (part_idx, part) in parts.iter().enumerate() {
            let count_lane = match part.agg_slots.get(spec.count_agg_idx) {
                Some(AggLaneSlot::Count(lane_idx)) => &part.count_lanes[*lane_idx],
                _ => continue,
            };
            let floor_check = having_count_floor.and_then(|floor| {
                match part.agg_slots.get(floor.count_agg_idx) {
                    Some(AggLaneSlot::Count(lane_idx)) => {
                        Some((&part.count_lanes[*lane_idx], floor.min_count))
                    }
                    _ => None,
                }
            });
            for (group_idx, &count) in count_lane.iter().enumerate() {
                if let Some((floor_lane, min_count)) = floor_check
                    && floor_lane[group_idx] < min_count
                {
                    continue;
                }
                selector.consider(part_idx, part, group_idx, count)?;
            }
        }

        let out = selector.into_sorted_winners()?;
        drop(heap_res);
        Ok(out)
    }

    /// Computes Arrow heap bytes required to materialize the group key column
    /// for `rows` from `parts`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving any surviving derived
    /// dictionary representative fails.
    fn estimate_emit_key_bytes<I>(
        parts: &[Self],
        rows: I,
        key_output_type: &DataType,
    ) -> DataFusionResult<usize>
    where
        I: ExactSizeIterator<Item = (usize, usize)>,
    {
        let num_rows = rows.len();
        let is_var_bytes_key = matches!(
            key_output_type,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        );
        if !is_var_bytes_key {
            return Ok(num_rows
                .saturating_mul(8)
                .saturating_add(num_rows.div_ceil(8))
                .saturating_add(128));
        }

        let mut payload = 0_usize;
        let mut fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> = None;
        for (p_idx, g_idx) in rows {
            let part = &parts[p_idx];
            let row_len = if let Some(ref dfp) = part.derived_fp_keys {
                match dfp.reps[g_idx] {
                    DerivedFpRep::Null => 0,
                    DerivedFpRep::Owned { len, .. } => len as usize,
                    DerivedFpRep::DictCode {
                        slot,
                        code: rep_code,
                    } => match part.registry.get(slot) {
                        DictValuesSlice::FrontCodedFingerprints(fp_entry) => {
                            let scratch = fp_scratch.get_or_insert_with(|| {
                                crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(
                                    fp_entry,
                                )
                            });
                            scratch.with_entry(fp_entry, rep_code, |opt| {
                                opt.map_or(0, |b| {
                                    extract_prefix_delim_bytes(b, dfp.pattern, true).0.len()
                                })
                            })?
                        }
                        other => other.get_opt_bytes(rep_code)?.map_or(0, |b| {
                            extract_prefix_delim_bytes(b, dfp.pattern, true).0.len()
                        }),
                    },
                }
            } else {
                part.keys.keys()[g_idx].str_bytes_len(&part.registry)
            };
            payload = payload.saturating_add(row_len);
        }
        Ok(payload
            .saturating_add(num_rows.saturating_mul(16))
            .saturating_add(num_rows.div_ceil(8))
            .saturating_add(256))
    }

    /// Computes Arrow heap bytes required to materialize `rows` from `parts`
    /// into one output [`RecordBatch`] so callers can pre-admit output memory
    /// before allocating Arrow builders.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving any surviving derived
    /// dictionary representative fails (e.g. memory-pool refusal or corrupt
    /// front-coded block).
    fn estimate_emit_rows_bytes<I>(
        parts: &[Self],
        rows: I,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
    ) -> DataFusionResult<usize>
    where
        I: ExactSizeIterator<Item = (usize, usize)> + Clone,
    {
        let num_rows = rows.len();
        if num_rows == 0 || parts.is_empty() {
            return Ok(0);
        }
        let key_bytes = Self::estimate_emit_key_bytes(parts, rows.clone(), key_output_type)?;

        let mut agg_bytes = 0_usize;
        let aggs = &parts[0].aggs;
        for (agg_idx, kind) in aggs.iter().enumerate() {
            match (parts[0].agg_slots[agg_idx], kind) {
                (
                    AggLaneSlot::Count(_),
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol,
                ) => {
                    agg_bytes = agg_bytes
                        .saturating_add(num_rows.saturating_mul(8))
                        .saturating_add(64);
                }
                (
                    AggLaneSlot::Extremum(lane_idx),
                    DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. },
                ) => {
                    let mut payload = 0_usize;
                    for (p_idx, g_idx) in rows.clone() {
                        let part = &parts[p_idx];
                        let len = match &part.extremum_lanes[lane_idx][g_idx] {
                            DeferredStringExtremum::Empty => 0,
                            DeferredStringExtremum::DictRef { dict_slot, code } => {
                                part.registry.bytes_of(*dict_slot, *code).len()
                            }
                            DeferredStringExtremum::Owned(v) => v.len(),
                        };
                        payload = payload.saturating_add(len);
                    }
                    agg_bytes = agg_bytes
                        .saturating_add(payload)
                        .saturating_add(num_rows.saturating_mul(16))
                        .saturating_add(num_rows.div_ceil(8))
                        .saturating_add(256);
                }
                (AggLaneSlot::LenSum(_), DictGroupAggKind::AvgLengthSameCol { .. }) => {
                    let cols = if output_mode.is_partial() { 2 } else { 1 };
                    let per_col = num_rows
                        .saturating_mul(8)
                        .saturating_add(num_rows.div_ceil(8))
                        .saturating_add(64);
                    agg_bytes = agg_bytes.saturating_add(per_col.saturating_mul(cols));
                }
                (AggLaneSlot::LenSum(_), DictGroupAggKind::SumLengthSameCol { .. })
                | (
                    AggLaneSlot::LenMinMax(_),
                    DictGroupAggKind::MinLengthSameCol { .. }
                    | DictGroupAggKind::MaxLengthSameCol { .. },
                ) => {
                    agg_bytes = agg_bytes
                        .saturating_add(num_rows.saturating_mul(8))
                        .saturating_add(num_rows.div_ceil(8))
                        .saturating_add(64);
                }
                _ => {}
            }
        }
        Ok(key_bytes.saturating_add(agg_bytes))
    }

    /// Appends the `AVG(length(col))` column(s) for `lane_idx` to `columns` in
    /// either partial `(count, sum)` or final `Float64` mode.
    fn append_avg_length_columns<I>(
        parts: &[Self],
        rows: I,
        lane_idx: usize,
        output_mode: AggregateOutputMode,
        columns: &mut Vec<ArrayRef>,
    ) where
        I: ExactSizeIterator<Item = (usize, usize)>,
    {
        let num_rows = rows.len();
        if output_mode.is_partial() {
            let mut count_builder = UInt64Builder::with_capacity(num_rows);
            let mut sum_builder = Float64Builder::with_capacity(num_rows);
            for (p_idx, g_idx) in rows {
                let st = parts[p_idx].len_sum_lanes[lane_idx][g_idx];
                if st.count == 0 {
                    count_builder.append_null();
                    sum_builder.append_null();
                } else {
                    count_builder.append_value(st.count);
                    sum_builder.append_option(st.sum.to_f64());
                }
            }
            columns.push(Arc::new(count_builder.finish()));
            columns.push(Arc::new(sum_builder.finish()));
        } else {
            let mut avg_builder = Float64Builder::with_capacity(num_rows);
            for (p_idx, g_idx) in rows {
                let st = parts[p_idx].len_sum_lanes[lane_idx][g_idx];
                let val = (st.count > 0)
                    .then(|| {
                        let s = st.sum.to_f64()?;
                        let c = st.count.to_f64()?;
                        Some(s / c)
                    })
                    .flatten();
                avg_builder.append_option(val);
            }
            columns.push(Arc::new(avg_builder.finish()));
        }
    }

    /// Appends all aggregate output columns for `rows` into `columns`,
    /// returning the total deferred extremum materialization count.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if extremum UTF-8 validation fails, length
    /// sums overflow, or aggregate lane layouts disagree.
    fn append_aggregate_columns<I>(
        parts: &[Self],
        rows: I,
        output_mode: AggregateOutputMode,
        columns: &mut Vec<ArrayRef>,
    ) -> DataFusionResult<usize>
    where
        I: ExactSizeIterator<Item = (usize, usize)> + Clone,
    {
        let num_rows = rows.len();
        let aggs = &parts[0].aggs;
        let mut deferred_mat_count = 0_usize;
        for (agg_idx, kind) in aggs.iter().enumerate() {
            match (parts[0].agg_slots[agg_idx], kind) {
                (
                    AggLaneSlot::Count(lane_idx),
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol,
                ) => {
                    let mut builder = Int64Builder::with_capacity(num_rows);
                    for (p_idx, g_idx) in rows.clone() {
                        let c = parts[p_idx].count_lanes[lane_idx][g_idx];
                        builder.append_value(i64::try_from(c).unwrap_or(i64::MAX));
                    }
                    columns.push(Arc::new(builder.finish()));
                }
                (
                    AggLaneSlot::Extremum(lane_idx),
                    DictGroupAggKind::MinSameCol { data_type }
                    | DictGroupAggKind::MaxSameCol { data_type },
                ) => {
                    let (col, mat_count) = emit_extremum_column_from_refs(
                        rows.clone().map(|(p_idx, g_idx)| {
                            let part = &parts[p_idx];
                            (&part.extremum_lanes[lane_idx][g_idx], &part.registry)
                        }),
                        data_type,
                    )?;
                    deferred_mat_count = deferred_mat_count.saturating_add(mat_count);
                    columns.push(col);
                }
                (AggLaneSlot::LenSum(lane_idx), DictGroupAggKind::AvgLengthSameCol { .. }) => {
                    Self::append_avg_length_columns(
                        parts,
                        rows.clone(),
                        lane_idx,
                        output_mode,
                        columns,
                    );
                }
                (
                    AggLaneSlot::LenSum(lane_idx),
                    DictGroupAggKind::SumLengthSameCol { output_type, .. },
                ) => {
                    columns.push(emit_sum_length_column(
                        rows.clone()
                            .map(|(p_idx, g_idx)| parts[p_idx].len_sum_lanes[lane_idx][g_idx]),
                        output_type,
                    )?);
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MinLengthSameCol { output_type, .. }
                    | DictGroupAggKind::MaxLengthSameCol { output_type, .. },
                ) => {
                    columns.push(emit_minmax_length_column(
                        rows.clone()
                            .map(|(p_idx, g_idx)| parts[p_idx].len_minmax_lanes[lane_idx][g_idx]),
                        output_type,
                    )?);
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "aggregate lane layout mismatch during emission".to_owned(),
                    ));
                }
            }
        }
        Ok(deferred_mat_count)
    }

    /// Emits `rows` (an ordered sequence of `(part_idx, group_idx)` pairs into
    /// `parts`) as one Arrow [`RecordBatch`] matching `output_schema`,
    /// materializing deferred `MIN`/`MAX` dictionary locators once per emitted
    /// group.
    ///
    /// When `output_res` is `Some((res, base_bytes))`, pre-admits the estimated
    /// batch size BEFORE allocating Arrow columns and reconciles `res` to
    /// `base_bytes + batch.get_array_memory_size()` afterward.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory pre-admission fails, UTF-8
    /// validation fails, state types mismatch, or `RecordBatch::try_new` fails.
    fn emit_rows_from_partitions<I>(
        parts: &[Self],
        rows: I,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
        work_diag: Option<&DictWorkDiagnosticCounts>,
        output_res: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<RecordBatch>
    where
        I: ExactSizeIterator<Item = (usize, usize)> + Clone,
    {
        if rows.len() == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        }
        let mut output_res = output_res;
        if let Some((ref mut res, base_bytes)) = output_res {
            let est_bytes =
                Self::estimate_emit_rows_bytes(parts, rows.clone(), key_output_type, output_mode)?;
            res.sync_exact(base_bytes.saturating_add(est_bytes))?;
        }
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(output_schema.fields().len());
        if parts.iter().any(|p| p.derived_fp_keys.is_some()) {
            columns.push(Self::emit_derived_fp_key_column(
                parts,
                rows.clone(),
                key_output_type,
            )?);
        } else {
            columns.push(GroupKeyTable::emit_arrow_column_from_pairs(
                key_output_type,
                rows.clone().map(|(p_idx, g_idx)| {
                    let part = &parts[p_idx];
                    (&part.keys.keys()[g_idx], part.keys.arena(), &part.registry)
                }),
            )?);
        }

        let deferred_mat_count =
            Self::append_aggregate_columns(parts, rows, output_mode, &mut columns)?;

        if let Some(diag) = work_diag
            && deferred_mat_count > 0
        {
            diag.deferred_materializations.add(deferred_mat_count);
        }

        let batch = RecordBatch::try_new(Arc::clone(output_schema), columns)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        if let Some((ref mut res, base_bytes)) = output_res {
            res.sync_exact(base_bytes.saturating_add(batch.get_array_memory_size()))?;
        }
        Ok(batch)
    }

    /// Emits accumulated groups as one Arrow [`RecordBatch`] matching
    /// `output_schema`. When `output_mode != Partial` and `top_k` is `Some`,
    /// selects the winning `<= top_k.limit` groups in exact
    /// `(count DESC, key_tie_break)` order BEFORE materializing output Arrow
    /// strings.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if UTF-8 validation or `RecordBatch::try_new`
    /// fails.
    #[cfg(test)]
    pub(crate) fn emit_batch(
        &self,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
        top_k: Option<DictTopKSpec>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<RecordBatch> {
        self.emit_batch_with_reservation(
            &EmitBatchOpts {
                output_schema,
                key_output_type,
                output_mode,
                top_k,
                having_count_floor: None,
                work_diag,
            },
            None,
            None,
        )
    }

    /// Variant of [`Self::emit_batch`] that pre-admits any Top-K selection
    /// heap or `HAVING` survivor index buffer against `pool` and pre-admits /
    /// retains the emitted [`RecordBatch`] bytes on `output_res`.
    ///
    /// When `opts.output_mode != AggregateOutputMode::Partial`, applies
    /// `opts.having_count_floor` (and `opts.top_k`, when present) BEFORE
    /// materializing output key strings and deferred `MIN`/`MAX` dictionary
    /// locators so pruned groups pay zero UTF-8 validation or Arrow builder
    /// overhead.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on memory exhaustion, UTF-8 validation
    /// failure, or `RecordBatch::try_new` failure.
    pub(crate) fn emit_batch_with_reservation(
        &self,
        opts: &EmitBatchOpts<'_>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        output_res: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<RecordBatch> {
        let num_groups = self.len();
        if num_groups == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::storage::dictionary::diagnostics::record_aggregate_render(
            !self.registry.is_empty() || self.derived_fp_keys.is_some() || self.keys.len() > 0,
        );

        let single = std::slice::from_ref(self);
        let active_floor = if opts.output_mode == AggregateOutputMode::Partial {
            None
        } else {
            opts.having_count_floor
                .filter(|&floor| self.supports_having_count_floor(floor))
        };

        if opts.output_mode != AggregateOutputMode::Partial
            && let Some(spec) = opts.top_k
            && self.supports_top_k(spec)
        {
            if spec.limit == 0 {
                return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
            }
            if num_groups > spec.limit || active_floor.is_some() {
                let winners = Self::select_top_k_from_partitions(single, spec, active_floor, pool)?;
                return Self::emit_rows_from_partitions(
                    single,
                    winners.iter().copied(),
                    opts.output_schema,
                    opts.key_output_type,
                    opts.output_mode,
                    opts.work_diag,
                    output_res,
                );
            }
        }

        if let Some(floor) = active_floor
            && let Some(AggLaneSlot::Count(lane_idx)) = self.agg_slots.get(floor.count_agg_idx)
        {
            let count_lane = &self.count_lanes[*lane_idx];
            let surviving = count_lane.iter().filter(|&&c| c >= floor.min_count).count();
            if surviving == 0 {
                return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
            }
            if surviving < num_groups {
                let mut survivors_res = pool.map(|p| {
                    crate::oracle::fused::memory::FusedReservation::new(
                        "FusedDictGroupExec::having_survivors",
                        p,
                    )
                });
                if let Some(ref mut res) = survivors_res {
                    res.sync_exact(surviving.saturating_mul(size_of::<(usize, usize)>()))?;
                }
                let mut survivors: Vec<(usize, usize)> = Vec::new();
                survivors.try_reserve_exact(surviving).map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "HAVING survivor index allocation failed: {e}"
                    ))
                })?;
                for (group_idx, &count) in count_lane.iter().enumerate() {
                    if count >= floor.min_count {
                        survivors.push((0, group_idx));
                    }
                }
                let batch = Self::emit_rows_from_partitions(
                    single,
                    survivors.iter().copied(),
                    opts.output_schema,
                    opts.key_output_type,
                    opts.output_mode,
                    opts.work_diag,
                    output_res,
                )?;
                drop(survivors);
                drop(survivors_res);
                return Ok(batch);
            }
        }

        Self::emit_rows_from_partitions(
            single,
            (0..num_groups).map(|g| (0, g)),
            opts.output_schema,
            opts.key_output_type,
            opts.output_mode,
            opts.work_diag,
            output_res,
        )
    }

    /// Selects the global Top-`opts.top_k.limit` groups across key-disjoint
    /// radix-merged `parts` in exact `(count DESC, key_tie_break)` order
    /// (filtering out groups below `opts.having_count_floor` when supplied) and
    /// materializes ONLY the winning `<= spec.limit` output strings into one
    /// [`RecordBatch`], pre-admitting and retaining the emitted batch bytes on
    /// `output_res` when provided.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `opts.top_k` is `None`,
    /// `spec.count_agg_idx` does not reference a `COUNT` aggregate, memory
    /// pre-admission fails, or UTF-8 validation / `RecordBatch::try_new` fails.
    pub(crate) fn emit_top_k_from_partitions(
        parts: &[Self],
        opts: &EmitBatchOpts<'_>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        output_res: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<RecordBatch> {
        let Some(spec) = opts.top_k else {
            return Err(DataFusionError::Internal(
                "emit_top_k_from_partitions requires opts.top_k".to_owned(),
            ));
        };
        if spec.limit == 0 || parts.is_empty() {
            return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
        }
        let Some(first_non_empty) = parts.iter().find(|p| !p.is_empty()) else {
            return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
        };
        if !first_non_empty.supports_top_k(spec) {
            return Err(DataFusionError::Internal(format!(
                "emit_top_k_from_partitions count_agg_idx={} is not a COUNT aggregate",
                spec.count_agg_idx
            )));
        }
        let winners =
            Self::select_top_k_from_partitions(parts, spec, opts.having_count_floor, pool)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::storage::dictionary::diagnostics::record_aggregate_render(
            parts
                .iter()
                .any(|p| !p.registry.is_empty() || p.derived_fp_keys.is_some() || p.keys.len() > 0),
        );
        Self::emit_rows_from_partitions(
            parts,
            winners.iter().copied(),
            opts.output_schema,
            opts.key_output_type,
            AggregateOutputMode::Final,
            opts.work_diag,
            output_res,
        )
    }

    /// Estimates heap bytes currently allocated by this accumulator in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let count_bytes: usize = self
            .count_lanes
            .iter()
            .map(|lane| lane.capacity().saturating_mul(size_of::<u64>()))
            .sum();
        let ext_bytes: usize = self
            .extremum_lanes
            .iter()
            .map(|lane| {
                lane.capacity()
                    .saturating_mul(size_of::<DeferredStringExtremum>())
            })
            .sum();
        let len_sum_bytes: usize = self
            .len_sum_lanes
            .iter()
            .map(|lane| lane.capacity().saturating_mul(size_of::<LengthSumCount>()))
            .sum();
        let len_minmax_bytes: usize = self
            .len_minmax_lanes
            .iter()
            .map(|lane| lane.capacity().saturating_mul(size_of::<u64>()))
            .sum();
        self.keys
            .allocated_bytes()
            .saturating_add(count_bytes)
            .saturating_add(ext_bytes)
            .saturating_add(len_sum_bytes)
            .saturating_add(len_minmax_bytes)
            .saturating_add(self.owned_extremum_bytes)
            .saturating_add(self.registry.allocated_bytes())
            .saturating_add(
                self.derived_fp_keys
                    .as_ref()
                    .map_or(0, DerivedFpGroupKeys::allocated_bytes),
            )
    }

    /// Resolves one derived `Fp128` group key into owned bytes (or `None` for
    /// SQL `NULL`), reusing `fp_scratch` across front-coded dictionary lookups.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `part` lacks `derived_fp_keys`
    /// or propagates dictionary resolution errors.
    fn resolve_derived_key_bytes(
        part: &Self,
        g_idx: usize,
        fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<Vec<u8>>> {
        let Some(ref dfp) = part.derived_fp_keys else {
            return Err(DataFusionError::Internal(
                "mixed derived_fp_keys and generic keys in emit_derived_fp_key_column".to_owned(),
            ));
        };
        let (dict_slot, rep_code) = match dfp.reps[g_idx] {
            DerivedFpRep::Null => return Ok(None),
            DerivedFpRep::Owned { offset, len } => {
                return Ok(Some(dfp.owned_slice(offset, len).to_vec()));
            }
            DerivedFpRep::DictCode { slot, code } => (slot, code),
        };
        let slice = part.registry.get(dict_slot);
        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = slice {
            let scratch = fp_scratch.get_or_insert_with(|| {
                crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(fp_entry)
            });
            scratch.with_entry(fp_entry, rep_code, |opt| {
                opt.map(|bytes| {
                    let (derived, _) = extract_prefix_delim_bytes(bytes, dfp.pattern, true);
                    derived.to_vec()
                })
            })
        } else {
            let Some(orig) = slice.get_opt_bytes(rep_code)? else {
                return Ok(None);
            };
            let (derived, _) = extract_prefix_delim_bytes(orig, dfp.pattern, true);
            Ok(Some(derived.to_vec()))
        }
    }

    /// Appends resolved UTF-8 derived keys for `rows` via `append_opt`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on invalid UTF-8 or propagates
    /// dictionary resolution errors.
    fn for_each_derived_utf8<I>(
        parts: &[Self],
        rows: I,
        mut append_opt: impl FnMut(Option<&str>),
    ) -> DataFusionResult<()>
    where
        I: Iterator<Item = (usize, usize)>,
    {
        let mut fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> = None;
        for (p_idx, g_idx) in rows {
            match Self::resolve_derived_key_bytes(&parts[p_idx], g_idx, &mut fp_scratch)? {
                Some(bytes) => {
                    let s = std::str::from_utf8(&bytes).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 derived key: {e}"))
                    })?;
                    append_opt(Some(s));
                }
                None => append_opt(None),
            }
        }
        Ok(())
    }

    /// Appends resolved binary derived keys for `rows` via `append_opt`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary resolution errors.
    fn for_each_derived_bytes<I>(
        parts: &[Self],
        rows: I,
        mut append_opt: impl FnMut(Option<&[u8]>),
    ) -> DataFusionResult<()>
    where
        I: Iterator<Item = (usize, usize)>,
    {
        let mut fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> = None;
        for (p_idx, g_idx) in rows {
            match Self::resolve_derived_key_bytes(&parts[p_idx], g_idx, &mut fp_scratch)? {
                Some(bytes) => append_opt(Some(&bytes)),
                None => append_opt(None),
            }
        }
        Ok(())
    }

    /// Lazily renders derived group keys for surviving `(part_idx, group_idx)`
    /// rows from each group's `(dict_slot, rep_code)` provenance without having
    /// copied derived keys into a string arena during interning.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if representative resolution or UTF-8
    /// validation fails.
    fn emit_derived_fp_key_column<I>(
        parts: &[Self],
        rows: I,
        key_output_type: &DataType,
    ) -> DataFusionResult<ArrayRef>
    where
        I: ExactSizeIterator<Item = (usize, usize)>,
    {
        use arrow::array::{
            BinaryBuilder, BinaryViewBuilder, LargeBinaryBuilder, LargeStringBuilder,
            StringBuilder, StringViewBuilder,
        };

        let num_rows = rows.len();
        match key_output_type {
            DataType::Utf8 => {
                let mut b = StringBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                Self::for_each_derived_utf8(parts, rows, |opt| b.append_option(opt))?;
                Ok(Arc::new(b.finish()))
            }
            DataType::LargeUtf8 => {
                let mut b =
                    LargeStringBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                Self::for_each_derived_utf8(parts, rows, |opt| b.append_option(opt))?;
                Ok(Arc::new(b.finish()))
            }
            DataType::Utf8View => {
                let mut b = StringViewBuilder::with_capacity(num_rows);
                Self::for_each_derived_utf8(parts, rows, |opt| b.append_option(opt))?;
                Ok(Arc::new(b.finish()))
            }
            DataType::Binary => {
                let mut b = BinaryBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                Self::for_each_derived_bytes(parts, rows, |opt| b.append_option(opt))?;
                Ok(Arc::new(b.finish()))
            }
            DataType::LargeBinary => {
                let mut b =
                    LargeBinaryBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                Self::for_each_derived_bytes(parts, rows, |opt| b.append_option(opt))?;
                Ok(Arc::new(b.finish()))
            }
            DataType::BinaryView => {
                let mut b = BinaryViewBuilder::with_capacity(num_rows);
                Self::for_each_derived_bytes(parts, rows, |opt| b.append_option(opt))?;
                Ok(Arc::new(b.finish()))
            }
            other => Err(DataFusionError::Internal(format!(
                "unsupported derived key output type {other:?}"
            ))),
        }
    }
}

/// Emits one `SUM(length(col))` Arrow column in `output_type` (`Int64`,
/// `UInt64`, or `Float64`), emitting `NULL` for groups with `count == 0`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on integer overflow or
/// [`DataFusionError::Internal`] for an unsupported output type.
fn emit_sum_length_column(
    states: impl ExactSizeIterator<Item = LengthSumCount>,
    output_type: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = states.len();
    match output_type {
        DataType::Int64 => {
            let mut builder = Int64Builder::with_capacity(n);
            for st in states {
                if st.count == 0 {
                    builder.append_null();
                } else {
                    let v = i64::try_from(st.sum).map_err(|_| {
                        DataFusionError::Execution("SUM(length) overflowed Int64".to_owned())
                    })?;
                    builder.append_value(v);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt64 => {
            let mut builder = UInt64Builder::with_capacity(n);
            for st in states {
                if st.count == 0 {
                    builder.append_null();
                } else {
                    let v = u64::try_from(st.sum).map_err(|_| {
                        DataFusionError::Execution("SUM(length) overflowed UInt64".to_owned())
                    })?;
                    builder.append_value(v);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Float64 => {
            let mut builder = Float64Builder::with_capacity(n);
            for st in states {
                builder.append_option((st.count > 0).then(|| st.sum.to_f64()).flatten());
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Internal(format!(
            "unsupported SumLengthSameCol output type: {other:?}"
        ))),
    }
}

/// Emits one `MIN(length(col))` or `MAX(length(col))` Arrow column in
/// `output_type` (`Int32`, `Int64`, `UInt32`, `UInt64`, or `Float64`),
/// emitting `NULL` for groups with `LEN_MINMAX_EMPTY`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on integer overflow or
/// [`DataFusionError::Internal`] for an unsupported output type.
fn emit_minmax_length_column(
    values: impl ExactSizeIterator<Item = u64>,
    output_type: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = values.len();
    match output_type {
        DataType::Int32 => {
            let mut builder = Int32Builder::with_capacity(n);
            for v in values {
                if v == LEN_MINMAX_EMPTY {
                    builder.append_null();
                } else {
                    let iv = i32::try_from(v).map_err(|_| {
                        DataFusionError::Execution("MIN/MAX(length) overflowed Int32".to_owned())
                    })?;
                    builder.append_value(iv);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Int64 => {
            let mut builder = Int64Builder::with_capacity(n);
            for v in values {
                if v == LEN_MINMAX_EMPTY {
                    builder.append_null();
                } else {
                    let iv = i64::try_from(v).map_err(|_| {
                        DataFusionError::Execution("MIN/MAX(length) overflowed Int64".to_owned())
                    })?;
                    builder.append_value(iv);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt32 => {
            let mut builder = UInt32Builder::with_capacity(n);
            for v in values {
                if v == LEN_MINMAX_EMPTY {
                    builder.append_null();
                } else {
                    let uv = u32::try_from(v).map_err(|_| {
                        DataFusionError::Execution("MIN/MAX(length) overflowed UInt32".to_owned())
                    })?;
                    builder.append_value(uv);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt64 => {
            let mut builder = UInt64Builder::with_capacity(n);
            for v in values {
                builder.append_option((v != LEN_MINMAX_EMPTY).then_some(v));
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Float64 => {
            let mut builder = Float64Builder::with_capacity(n);
            for v in values {
                builder.append_option((v != LEN_MINMAX_EMPTY).then(|| v.to_f64()).flatten());
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Internal(format!(
            "unsupported MinLength/MaxLength output type: {other:?}"
        ))),
    }
}

/// Borrowed group key reference for Top-K tie-break comparison across either
/// standard [`GroupKeyTable`] or lazy [`DerivedFpGroupKeys`].
enum TopKKeyRef<'a> {
    /// Standard [`GroupKey`] backed by `arena` and `registry`.
    Standard {
        /// Group key handle.
        key: GroupKey,
        /// Arena backing out-of-line [`GroupKey::Str`].
        arena: &'a StringArena,
        /// Dictionary registry backing [`GroupKey::DictStr`].
        registry: &'a DictRegistry,
    },
    /// Lazy derived `Fp128` representative resolved only on count tie-breaks.
    DerivedFp {
        /// Representative provenance for this derived group.
        rep: DerivedFpRep,
        /// Prefix-delim extraction pattern for lazy derived byte comparison.
        pattern: PrefixDelimPattern,
        /// Arena backing [`DerivedFpRep::Owned`] fallback keys.
        owned_arena: &'a [u8],
        /// Dictionary registry owning `dict_slot`.
        registry: &'a DictRegistry,
    },
}

impl TopKKeyRef<'_> {
    /// Invokes `f` with the resolved derived key bytes (or `None` for SQL
    /// `NULL`) when `self` is [`Self::DerivedFp`], without copying the derived
    /// slice into an un-admitted `Vec<u8>`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding a front-coded restart block or
    /// reading dictionary entry bytes fails.
    fn with_derived_bytes<R>(
        &self,
        fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        f: impl FnOnce(Option<&[u8]>) -> DataFusionResult<R>,
    ) -> DataFusionResult<R> {
        let Self::DerivedFp {
            rep,
            pattern,
            owned_arena,
            registry,
        } = self
        else {
            return f(None);
        };
        let (dict_slot, rep_code) = match *rep {
            DerivedFpRep::Null => return f(None),
            DerivedFpRep::Owned { offset, len } => {
                let start = offset as usize;
                return f(Some(&owned_arena[start..start + len as usize]));
            }
            DerivedFpRep::DictCode { slot, code } => (slot, code),
        };
        let slice = registry.get(dict_slot);
        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = slice {
            let scratch = fp_scratch.get_or_insert_with(|| {
                crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(fp_entry)
            });
            scratch.with_entry(fp_entry, rep_code, |opt| {
                let derived = opt.map(|bytes| extract_prefix_delim_bytes(bytes, *pattern, true).0);
                f(derived)
            })?
        } else {
            let opt = slice.get_opt_bytes(rep_code)?;
            let derived = opt.map(|orig| extract_prefix_delim_bytes(orig, *pattern, true).0);
            f(derived)
        }
    }

    /// Compares two Top-K keys according to `(key_descending, key_nulls_first)`,
    /// propagating any lazy representative-resolution failure instead of
    /// coercing errors into SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving either derived representative
    /// fails.
    fn try_cmp_with_order(
        &self,
        other: &Self,
        key_descending: bool,
        key_nulls_first: bool,
        left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Ordering> {
        if let (
            Self::Standard {
                key: ka,
                arena: aa,
                registry: ra,
            },
            Self::Standard {
                key: kb,
                arena: ab,
                registry: rb,
            },
        ) = (self, other)
        {
            Ok(ka.cmp_cross_arena_with_order(
                (*aa, *ra),
                *kb,
                (*ab, *rb),
                key_descending,
                key_nulls_first,
            ))
        } else {
            self.with_derived_bytes(left_scratch, |a| {
                other.with_derived_bytes(right_scratch, |b| {
                    Ok(match (a, b) {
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
                        (Some(sa), Some(sb)) => {
                            let ord = sa.cmp(sb);
                            if key_descending { ord.reverse() } else { ord }
                        }
                    })
                })
            })
        }
    }
}

/// Heap entry for bounded Top-K group selection in
/// [`DictGroupAccumulator::select_top_k_from_partitions`].
///
/// Ordered so the **worst** of the currently retained Top-K candidates sits at
/// the root of the fallible max-heap (smallest `count`, and on equal `count`,
/// worst tie-break key so better keys replace it).
struct TopKHeapEntry<'a> {
    /// Accumulated `COUNT` value for this group.
    count: u64,
    /// Radix partition index (`0` for single-accumulator selection).
    part_idx: usize,
    /// Dense group index within `parts[part_idx]`.
    group_idx: usize,
    /// Borrowed key reference (for deterministic tie-breaking on equal `count`).
    key_ref: TopKKeyRef<'a>,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
    /// Secondary key null placement (`true` = `NULLS FIRST`, `false` = `NULLS LAST`).
    key_nulls_first: bool,
}

impl TopKHeapEntry<'_> {
    /// Compares two candidates in desired output order: `count DESC`, then
    /// `key` according to `(key_descending, key_nulls_first)`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving a derived tie-break key
    /// fails.
    #[inline]
    fn try_cmp_best_first(
        &self,
        other: &Self,
        left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Ordering> {
        let count_ord = other.count.cmp(&self.count);
        if count_ord != Ordering::Equal {
            return Ok(count_ord);
        }
        self.key_ref.try_cmp_with_order(
            &other.key_ref,
            self.key_descending,
            self.key_nulls_first,
            left_scratch,
            right_scratch,
        )
    }

    /// Returns `true` if `self` ranks strictly better than `other` in
    /// `(count DESC, key)` order.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving a derived tie-break key
    /// fails.
    #[inline]
    fn try_is_better_than(
        &self,
        other: &Self,
        left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<bool> {
        Ok(self.try_cmp_best_first(other, left_scratch, right_scratch)? == Ordering::Less)
    }
}

/// Pushes `entry` onto a fallible max-heap ordered by
/// [`TopKHeapEntry::try_cmp_best_first`] (worst retained candidate at index
/// `0`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any tie-break key resolution fails.
fn try_top_k_heap_push<'a>(
    heap: &mut Vec<TopKHeapEntry<'a>>,
    entry: TopKHeapEntry<'a>,
    left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<()> {
    let mut idx = heap.len();
    heap.push(entry);
    while idx > 0 {
        let parent = (idx - 1) / 2;
        if heap[idx].try_cmp_best_first(&heap[parent], left_scratch, right_scratch)?
            == Ordering::Greater
        {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
    Ok(())
}

/// Restores the max-heap invariant on `heap` starting at `start` using
/// [`TopKHeapEntry::try_cmp_best_first`] (worst retained candidate at index
/// `0`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any tie-break key resolution fails.
fn try_top_k_heap_sift_down(
    heap: &mut [TopKHeapEntry<'_>],
    mut idx: usize,
    left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<()> {
    let len = heap.len();
    loop {
        let left = 2 * idx + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let mut worst = left;
        if right < len
            && heap[right].try_cmp_best_first(&heap[left], left_scratch, right_scratch)?
                == Ordering::Greater
        {
            worst = right;
        }
        if heap[worst].try_cmp_best_first(&heap[idx], left_scratch, right_scratch)?
            == Ordering::Greater
        {
            heap.swap(idx, worst);
            idx = worst;
        } else {
            break;
        }
    }
    Ok(())
}

/// Stateful bounded max-heap selector for Top-K `(part_idx, group_idx)` rows
/// ordered by `(count DESC, key_tie_break)` with an `O(1)` count threshold.
struct TopKHeapSelector<'a> {
    /// Max-heap buffer with the worst retained candidate at index `0`.
    heap: Vec<TopKHeapEntry<'a>>,
    /// Maximum number of winners retained.
    limit: usize,
    /// Minimum count currently required to enter a full heap.
    threshold_count: u64,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
    /// Secondary key null placement (`true` = `NULLS FIRST`, `false` = `NULLS LAST`).
    key_nulls_first: bool,
    /// Reusable front-coded resolve scratch for left-hand comparisons.
    left_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Reusable front-coded resolve scratch for right-hand comparisons.
    right_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
}

impl<'a> TopKHeapSelector<'a> {
    /// Wraps a pre-reserved heap buffer with Top-K selection configuration.
    const fn new(
        heap: Vec<TopKHeapEntry<'a>>,
        limit: usize,
        key_descending: bool,
        key_nulls_first: bool,
    ) -> Self {
        Self {
            heap,
            limit,
            threshold_count: 0,
            key_descending,
            key_nulls_first,
            left_scratch: None,
            right_scratch: None,
        }
    }

    /// Evaluates one candidate group against the current Top-K heap.
    ///
    /// # Errors
    ///
    /// Propagates any lazy derived-key resolution failure during tie-breaking.
    fn consider(
        &mut self,
        part_idx: usize,
        part: &'a DictGroupAccumulator,
        group_idx: usize,
        count: u64,
    ) -> DataFusionResult<()> {
        if self.heap.len() == self.limit && count < self.threshold_count {
            return Ok(());
        }
        let key_ref = if let Some(ref dfp) = part.derived_fp_keys {
            TopKKeyRef::DerivedFp {
                rep: dfp.reps[group_idx],
                pattern: dfp.pattern,
                owned_arena: &dfp.owned_arena,
                registry: &part.registry,
            }
        } else {
            TopKKeyRef::Standard {
                key: part.keys.keys()[group_idx],
                arena: part.keys.arena(),
                registry: &part.registry,
            }
        };
        let cand = TopKHeapEntry {
            count,
            part_idx,
            group_idx,
            key_ref,
            key_descending: self.key_descending,
            key_nulls_first: self.key_nulls_first,
        };
        if self.heap.len() < self.limit {
            try_top_k_heap_push(
                &mut self.heap,
                cand,
                &mut self.left_scratch,
                &mut self.right_scratch,
            )?;
            if self.heap.len() == self.limit
                && let Some(worst) = self.heap.first()
            {
                self.threshold_count = worst.count;
            }
        } else if let Some(worst) = self.heap.first()
            && cand.try_is_better_than(worst, &mut self.left_scratch, &mut self.right_scratch)?
        {
            try_top_k_heap_replace_root(
                &mut self.heap,
                cand,
                &mut self.left_scratch,
                &mut self.right_scratch,
            )?;
            if let Some(new_worst) = self.heap.first() {
                self.threshold_count = new_worst.count;
            }
        }
        Ok(())
    }

    /// Consumes the selector and returns winners sorted in exact best-first
    /// order via in-place heapsort.
    ///
    /// # Errors
    ///
    /// Propagates any lazy derived-key resolution failure during final sort.
    fn into_sorted_winners(mut self) -> DataFusionResult<Vec<(usize, usize)>> {
        for end in (1..self.heap.len()).rev() {
            self.heap.swap(0, end);
            try_top_k_heap_sift_down(
                &mut self.heap[..end],
                0,
                &mut self.left_scratch,
                &mut self.right_scratch,
            )?;
        }
        Ok(self
            .heap
            .into_iter()
            .map(|e| (e.part_idx, e.group_idx))
            .collect())
    }
}

/// Replaces the worst retained candidate at `heap[0]` with `entry` and
/// restores the max-heap invariant.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any tie-break key resolution fails.
fn try_top_k_heap_replace_root<'a>(
    heap: &mut [TopKHeapEntry<'a>],
    entry: TopKHeapEntry<'a>,
    left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<()> {
    heap[0] = entry;
    try_top_k_heap_sift_down(heap, 0, left_scratch, right_scratch)
}

/// Resolves each deferred extremum in `items`, counting deferred resolutions
/// and invoking `append_opt` for each optional byte slice.
///
/// # Errors
///
/// Propagates dictionary resolution errors or errors returned by `append_opt`.
fn for_each_resolved_extremum<'a, I>(
    items: I,
    mut append_opt: impl FnMut(Option<&[u8]>) -> DataFusionResult<()>,
) -> DataFusionResult<usize>
where
    I: Iterator<Item = (&'a DeferredStringExtremum, &'a DictRegistry)>,
{
    let mut deferred_count = 0_usize;
    for (ext, registry) in items {
        let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
        if was_deferred {
            deferred_count = deferred_count.saturating_add(1);
        }
        append_opt(opt_bytes)?;
    }
    Ok(deferred_count)
}

/// Builds a `Utf8` or `LargeUtf8` Arrow string array from resolved deferred
/// extremums using `OffsetSizeTrait`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on offset overflow or invalid UTF-8.
fn emit_extremum_utf8_array<'a, O, I>(items: I) -> DataFusionResult<(ArrayRef, usize)>
where
    O: arrow::array::OffsetSizeTrait,
    I: ExactSizeIterator<Item = (&'a DeferredStringExtremum, &'a DictRegistry)>,
{
    let len = items.len();
    let mut offsets: Vec<O> = Vec::with_capacity(len.saturating_add(1));
    offsets.push(O::zero());
    let mut values: Vec<u8> = Vec::with_capacity(len.saturating_mul(16));
    let mut nulls = NullBufferBuilder::new(len);
    let label = if O::IS_LARGE { "LargeUtf8" } else { "Utf8" };
    let deferred_count = for_each_resolved_extremum(items, |opt_bytes| {
        match opt_bytes {
            None => nulls.append_null(),
            Some(bytes) => {
                nulls.append_non_null();
                values.extend_from_slice(bytes);
            }
        }
        let off = O::from_usize(values.len()).ok_or_else(|| {
            DataFusionError::Internal(format!("{label} extremum offset overflow"))
        })?;
        offsets.push(off);
        Ok(())
    })?;
    let offset_buf = OffsetBuffer::new(offsets.into());
    let arr = arrow::array::GenericStringArray::<O>::try_new(
        offset_buf,
        Buffer::from_vec(values),
        nulls.finish(),
    )
    .map_err(|e| DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}")))?;
    Ok((Arc::new(arr), deferred_count))
}

/// Emits one deferred `MIN`/`MAX` output column from an iterator of
/// `(extremum, registry)` pairs, returning `(array, deferred_count)`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on invalid UTF-8 extremum bytes, or
/// [`DataFusionError::NotImplemented`] for an unsupported extremum output
/// [`DataType`].
fn emit_extremum_column_from_refs<'a, I>(
    items: I,
    data_type: &DataType,
) -> DataFusionResult<(ArrayRef, usize)>
where
    I: ExactSizeIterator<Item = (&'a DeferredStringExtremum, &'a DictRegistry)>,
{
    let len = items.len();
    match data_type {
        DataType::Utf8 => emit_extremum_utf8_array::<i32, _>(items),
        DataType::LargeUtf8 => emit_extremum_utf8_array::<i64, _>(items),
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(len);
            let deferred_count = for_each_resolved_extremum(items, |opt_bytes| {
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                }
                Ok(())
            })?;
            Ok((Arc::new(builder.finish()), deferred_count))
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(len, len.saturating_mul(8));
            let deferred_count = for_each_resolved_extremum(items, |opt_bytes| {
                builder.append_option(opt_bytes);
                Ok(())
            })?;
            Ok((Arc::new(builder.finish()), deferred_count))
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(len);
            let deferred_count = for_each_resolved_extremum(items, |opt_bytes| {
                builder.append_option(opt_bytes);
                Ok(())
            })?;
            Ok((Arc::new(builder.finish()), deferred_count))
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
            let deferred_count = for_each_resolved_extremum(items, |opt_bytes| {
                builder.append_option(opt_bytes);
                Ok(())
            })?;
            Ok((Arc::new(builder.finish()), deferred_count))
        }
        other => Err(DataFusionError::NotImplemented(format!(
            "unsupported deferred extremum output type: {other:?}"
        ))),
    }
}
