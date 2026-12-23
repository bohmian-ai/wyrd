/// Optional v2 diagnostic counters allocated only when work diagnostics are enabled.
struct TopKV2Metrics {
    /// Gathered payload rows (`wp_payload_gathered_rows`).
    payload_gathered_rows: Count,
    /// Selected rows (`wp_exec_selected_rows`).
    selected_rows: Count,
    /// Metadata-answered granules (`wp_metadata_answered_granules`).
    answered_granules: Count,
    /// Emitted rows (`wp_exec_emitted_rows`).
    emitted_rows: Count,
    /// Ordered granule or zone-walk claims scheduled (`wp_exec_ordered_claims`).
    ordered_claims: Count,
    /// Surviving granules scheduled for execution (`wp_metadata_surviving_granules`).
    surviving_granules: Count,
}

/// Execution-scoped metric handles allocated at the start of [`VortexTopKScanExec::run_top_k`].
struct TopKRunMetrics {
    /// Optional diagnostic counter for Phase 2 gathered payload rows.
    payload_rows: Option<Count>,
    /// Optional diagnostic counter for `Selection::IncludeByIndex` selected rows.
    phase2_selected_rows: Option<Count>,
    /// Optional diagnostic counter for pruned granules.
    granules_pruned: Option<Count>,
    /// Optional diagnostic counter for claimed granules.
    granules_claimed: Option<Count>,
    /// Optional diagnostic counter for consumed prepared primitive tiles.
    prepared_tiles: Option<Count>,
    /// Standard DataFusion `input_rows` counter.
    input_rows: Count,
    /// Standard DataFusion `output_rows` counter for rows emitted by the scan.
    output_rows: Count,
    /// Substrate counters shared across Phase 1 and Phase 2 workers.
    substrate: TopKSubstrateMetrics,
    /// Optional v2 diagnostic counters (`None` when disabled).
    v2: Option<TopKV2Metrics>,
}

impl TopKRunMetrics {
    /// Registers all Top-K execution metrics against `metrics`.
    fn new(metrics: &ExecutionPlanMetricsSet) -> Self {
        let diag_enabled = work_diagnostics_enabled();
        let substrate = TopKSubstrateMetrics {
            files_opened: MetricBuilder::new(metrics).counter(FILES_OPENED_METRIC, 0),
            scans_built: MetricBuilder::new(metrics).counter(SCANS_BUILT_METRIC, 0),
            segments_scanned: MetricBuilder::new(metrics).counter(SEGMENTS_SCANNED_METRIC, 0),
            bytes_read: MetricBuilder::new(metrics).counter(BYTES_READ_METRIC, 0),
            scan_schedule_ns: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter(SCAN_SCHEDULE_NS_METRIC, 0)),
            decode_ns: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter(DECODE_NS_METRIC, 0)),
        };
        if diag_enabled {
            let _ = MetricBuilder::new(metrics).counter(GENERIC_DECODE_SPANS_METRIC, 0);
        }
        Self {
            payload_rows: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter(TOPK_PAYLOAD_ROWS_GATHERED_METRIC, 0)),
            phase2_selected_rows: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter(TOPK_PHASE2_SELECTED_ROWS_METRIC, 0)),
            granules_pruned: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter(TOPK_GRANULES_PRUNED_METRIC, 0)),
            granules_claimed: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter(TOPK_GRANULES_CLAIMED_METRIC, 0)),
            prepared_tiles: diag_enabled
                .then(|| MetricBuilder::new(metrics).counter("prepared_tiles_consumed", 0)),
            input_rows: MetricBuilder::new(metrics).counter("input_rows", 0),
            output_rows: MetricBuilder::new(metrics).output_rows(0),
            substrate,
            v2: diag_enabled.then(|| TopKV2Metrics {
                payload_gathered_rows: MetricBuilder::new(metrics)
                    .counter(crate::diagnostics::v2_metrics::PAYLOAD_GATHERED_ROWS, 0),
                selected_rows: MetricBuilder::new(metrics)
                    .counter(crate::diagnostics::v2_metrics::EXEC_SELECTED_ROWS, 0),
                answered_granules: MetricBuilder::new(metrics)
                    .counter(crate::diagnostics::v2_metrics::METADATA_ANSWERED_GRANULES, 0),
                emitted_rows: MetricBuilder::new(metrics)
                    .counter(crate::diagnostics::v2_metrics::EXEC_EMITTED_ROWS, 0),
                ordered_claims: MetricBuilder::new(metrics)
                    .counter(crate::diagnostics::v2_metrics::EXEC_ORDERED_CLAIMS, 0),
                surviving_granules: MetricBuilder::new(metrics)
                    .counter(crate::diagnostics::v2_metrics::METADATA_SURVIVING_GRANULES, 0),
            }),
        }
    }

    /// Records emitted output rows and, when enabled, settled v2 diagnostic counters.
    fn record_v2_settled(&self, emitted_rows: usize) {
        self.output_rows.add(emitted_rows);
        let Some(v2) = &self.v2 else {
            return;
        };
        if let Some(counter) = &self.payload_rows {
            v2.payload_gathered_rows.add(counter.value());
        }
        if let Some(counter) = &self.phase2_selected_rows {
            v2.selected_rows.add(counter.value());
        }
        if let Some(counter) = &self.granules_pruned {
            v2.answered_granules.add(counter.value());
        }
        v2.emitted_rows.add(emitted_rows);
    }
}

/// Admitted Phase 1 morsel schedule and deduplicated physical file handles.
struct TopKSchedule {
    /// Deduplicated unsliced physical files indexed by `file_idx`.
    unique_files: Vec<PartitionedFile>,
    /// Optional retained Phase-1 `VortexFile` footers indexed by `file_idx`.
    opened_files: Vec<Option<Arc<vortex::file::VortexFile>>>,
    /// Per-file opened flags deduplicating `files_opened` accounting.
    opened_file_flags: Arc<Vec<AtomicBool>>,
    /// Scheduled Phase 1 morsels ready for startup/parallel claiming.
    scheduled_morsels: Vec<TopKMorsel>,
    /// Owned heap bytes inside `scheduled_morsels`.
    scheduled_owned_bytes: usize,
    /// Retained bytes for `unique_files`, `opened_files`, and `opened_file_flags`.
    retained_file_handles_bytes: usize,
    /// Active reservation covering both retained file handles and morsels.
    sched_res: FusedReservation,
    /// Proven complete, non-overlapping, duplicate-free whole-file coverage
    /// across `spec.file_scan_config.file_groups` after
    /// [`coalesce_full_file_ranges`].
    coalesced_whole_files: bool,
    /// Tenant-validated cached opened files from `OpenedVortexFileCache`
    /// populated only when Option-A prepared-index scheduling skips opening
    /// live footers. Backed by cache-only/metadata-only segment sources and
    /// consumed strictly by `whole_dict_heads` (never by Phase 2 gather).
    cached_opened_files: Vec<Option<Arc<vortex::file::VortexFile>>>,
    /// Bytes reserved inside `retained_file_handles_bytes` for
    /// `cached_opened_files` slots and retained footer estimates.
    cached_opened_bytes: usize,
}

impl TopKSchedule {
    /// Drops any cache-only opened-file handles retained solely for
    /// `whole_dict_heads` and releases their bytes from `sched_res`.
    fn release_cached_opened_files(&mut self) {
        if self.cached_opened_bytes == 0 && self.cached_opened_files.is_empty() {
            return;
        }
        self.cached_opened_files = Vec::new();
        let released = std::mem::take(&mut self.cached_opened_bytes);
        self.retained_file_handles_bytes =
            self.retained_file_handles_bytes.saturating_sub(released);
        let target = self
            .retained_file_handles_bytes
            .saturating_add(
                self.scheduled_morsels
                    .capacity()
                    .saturating_mul(size_of::<TopKMorsel>()),
            )
            .saturating_add(self.scheduled_owned_bytes);
        let _ = self.sched_res.sync_exact(target);
    }
}

/// Returns `true` when `spec` has the key-only single-key string/binary Top-K
/// shape eligible for whole-dictionary entry ranking.
fn is_whole_dict_candidate_shape(spec: &TopKScanSpec) -> bool {
    let Some(direct) = &spec.direct_emit_map else {
        return false;
    };
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    spec.sort_options.len() == 1
        && direct.iter().all(|&pos| pos == 0)
        && spec.file_scan_config.table_partition_cols().is_empty()
        && spec.skip.checked_add(spec.fetch).is_some_and(|n| n > 0)
        && is_str_or_bin_sort_type(primary_dt)
}

/// Deduplicated unique files, per-file scan caches, path index, raw Phase 1
/// morsels, and whether coalescing proved unique whole-file coverage.
type DeduplicatedMorsels = (
    Vec<PartitionedFile>,
    Vec<vortex::layout::scan::v2::ScanCache>,
    HashMap<String, u32>,
    Vec<TopKMorsel>,
    bool,
);

/// Deduplicates coalesced physical files and builds raw Phase 1 morsels with
/// shared query-scoped [`vortex::layout::scan::v2::ScanCache`] handles.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if file count exceeds `u32::MAX`.
fn deduplicate_raw_morsels(
    file_groups: &[datafusion::datasource::physical_plan::FileGroup],
) -> DataFusionResult<DeduplicatedMorsels> {
    let coalesced_files = coalesce_full_file_ranges(file_groups);
    let mut unique_files: Vec<PartitionedFile> = Vec::with_capacity(coalesced_files.len());
    let mut file_caches: Vec<vortex::layout::scan::v2::ScanCache> =
        Vec::with_capacity(coalesced_files.len());
    let mut path_to_idx: HashMap<String, u32> = HashMap::with_capacity(coalesced_files.len());
    let mut raw_morsels: Vec<TopKMorsel> = Vec::with_capacity(coalesced_files.len());
    for (group_idx, mut morsel_file) in coalesced_files {
        let loc = morsel_file.object_meta.location.to_string();
        let file_idx = if let Some(&idx) = path_to_idx.get(&loc) {
            idx
        } else {
            let idx = u32::try_from(unique_files.len())
                .map_err(|_| DataFusionError::Execution("file count exceeds u32".to_owned()))?;
            let mut clean = morsel_file.clone();
            clean.range = None;
            let _ = std::mem::take(&mut clean.extensions);
            unique_files.push(clean);
            file_caches.push(vortex::layout::scan::v2::ScanCache::with_retained_bytes(0));
            path_to_idx.insert(loc, idx);
            idx
        };
        morsel_file
            .extensions
            .insert(file_caches[file_idx as usize].clone());
        raw_morsels.push(TopKMorsel {
            group_idx,
            file: morsel_file,
            file_idx,
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }
    let coalesced_whole_files = raw_morsels.iter().all(|m| {
        m.file.range.is_none()
            && !m.file.object_meta.location.as_ref().is_empty()
            && (m.file.extensions.get::<VortexAccessPlan>().is_none()
                || m.file
                    .extensions
                    .get::<crate::hot_files::PredicateSupersetRowRanges>()
                    .is_some())
    }) && (raw_morsels.len() == unique_files.len()
        || raw_morsels.iter().all(|m| {
            m.file.extensions.get::<VortexAccessPlan>().is_none()
                || m.file
                    .extensions
                    .get::<crate::hot_files::PredicateSupersetRowRanges>()
                    .is_some()
        }));
    Ok((
        unique_files,
        file_caches,
        path_to_idx,
        raw_morsels,
        coalesced_whole_files,
    ))
}

/// Expands Option-A ZoneWalk granule morsels from attached `PartSortEvidence`
/// indices under pre-admitted scheduling memory.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `sched_res` hits the pool limit.
fn expand_option_a_zone_walk_morsels(
    raw_morsels: &[TopKMorsel],
    spec: &TopKScanSpec,
    leading_field_id: u32,
    raw_sched_bytes: usize,
    sched_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let primary_opts = spec.sort_options[0];
    let (est_planned_granules, est_expanded_owned_bytes) =
        raw_morsels
            .iter()
            .fold((0_usize, 0_usize), |(granules, owned), m| {
                let count = if m.file.range.is_none()
                    && m.file.extensions.get::<VortexAccessPlan>().is_none()
                    && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                    && let Some(idx) = &ev.prepared_index
                    && let Some(col) = idx.columns.iter().find(|c| c.col_id == leading_field_id)
                {
                    col.granules.len().max(1)
                } else {
                    1
                };
                let file_owned = partitioned_file_owned_bytes(&m.file);
                (
                    granules.saturating_add(count),
                    owned.saturating_add(count.saturating_mul(file_owned)),
                )
            });
    let zone_walk_transient_bytes =
        raw_morsels
            .len()
            .saturating_mul(size_of::<PartSortEvidence>())
            .saturating_add(est_planned_granules.saturating_mul(
                size_of::<PlannedGranule>().saturating_add(size_of::<TopKMorsel>()),
            ))
            .saturating_add(est_expanded_owned_bytes);
    sched_res.sync_exact(raw_sched_bytes.saturating_add(zone_walk_transient_bytes))?;

    let parts: Vec<PartSortEvidence> = raw_morsels
        .iter()
        .map(|m| {
            if m.file.range.is_none()
                && m.file.extensions.get::<VortexAccessPlan>().is_none()
                && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
            {
                ev.clone()
            } else {
                PartSortEvidence {
                    sort_columns: Vec::new(),
                    prepared_index: None,
                }
            }
        })
        .collect();
    let planned = plan_option_a_granule_order(&parts, leading_field_id, primary_dt, primary_opts);
    let planned_owned_bytes: usize = planned
        .iter()
        .map(|pg| partitioned_file_owned_bytes(&raw_morsels[pg.part_idx].file))
        .fold(0_usize, usize::saturating_add);
    let actual_expanded_bytes = planned
        .len()
        .saturating_mul(size_of::<TopKMorsel>())
        .saturating_add(planned_owned_bytes);
    sched_res.sync_exact(
        raw_sched_bytes
            .saturating_add(
                parts
                    .capacity()
                    .saturating_mul(size_of::<PartSortEvidence>()),
            )
            .saturating_add(
                planned
                    .capacity()
                    .saturating_mul(size_of::<PlannedGranule>()),
            )
            .saturating_add(actual_expanded_bytes),
    )?;

    let mut expanded = Vec::with_capacity(planned.len());
    let mut expanded_owned_bytes = 0_usize;
    for pg in planned {
        let base = &raw_morsels[pg.part_idx];
        let morsel = build_option_a_morsel(base, &parts[pg.part_idx], &pg, leading_field_id);
        if let Some(morsel) = morsel {
            expanded_owned_bytes =
                expanded_owned_bytes.saturating_add(partitioned_file_owned_bytes(&morsel.file));
            expanded.push(morsel);
        }
    }
    Ok((expanded, expanded_owned_bytes))
}

/// Constructs one [`TopKMorsel`] from an Option-A [`PlannedGranule`], returning
/// `None` for empty row ranges.
fn build_option_a_morsel(
    base: &TopKMorsel,
    part: &PartSortEvidence,
    pg: &PlannedGranule,
    leading_field_id: u32,
) -> Option<TopKMorsel> {
    if pg.eligible_sorted
        && let Some((start, end)) = pg.row_range
    {
        if start >= end {
            return None;
        }
        let granule_stats = part
            .prepared_index
            .as_ref()
            .and_then(|idx| {
                idx.columns
                    .iter()
                    .find(|col| col.col_id == leading_field_id)
            })
            .and_then(|col| col.granules.get(pg.granule_idx))
            .cloned();
        let ordered_prunable = pg.best_possible.is_some() && granule_stats.is_some();
        let mut file = base.file.clone();
        file.extensions
            .insert(VortexAccessPlan::default().with_row_range(start..end));
        Some(TopKMorsel {
            group_idx: base.group_idx,
            file,
            file_idx: base.file_idx,
            granule_stats,
            ordered_prunable,
            granule_count: 1,
        })
    } else {
        Some(base.clone())
    }
}

/// Tries to admit `extra_bytes` of optional retained footer or handle memory
/// into `sched_res` while keeping full worker heap + tile scratch headroom free.
///
/// On admission, adds `extra_bytes` to `*retained_file_handles_bytes`, settles
/// `sched_res` to exact live bytes, and returns `Ok(true)`. On refusal, leaves
/// `*retained_file_handles_bytes` unchanged, settles `sched_res`, and returns
/// `Ok(false)`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if settling `sched_res` to
/// the required live bytes fails.
fn try_admit_optional_footer_bytes(
    spec: &TopKScanSpec,
    target_partitions: usize,
    (scheduled_morsels_cap, scheduled_owned_bytes): (usize, usize),
    extra_bytes: usize,
    retained_file_handles_bytes: &mut usize,
    sched_res: &mut FusedReservation,
) -> DataFusionResult<bool> {
    let morsels_sched_bytes = scheduled_morsels_cap
        .saturating_mul(size_of::<TopKMorsel>())
        .saturating_add(scheduled_owned_bytes);
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let worker_headroom_bytes = spec
        .heap_limit()
        .saturating_add(1)
        .saturating_mul(std::mem::size_of::<HeapEntry>())
        .saturating_add(TopKPrimaryScratch::required_bytes_for_data_type(primary_dt))
        .saturating_mul(target_partitions.saturating_add(1));
    let admitted = extra_bytes > 0
        && sched_res
            .sync_exact(
                retained_file_handles_bytes
                    .saturating_add(extra_bytes)
                    .saturating_add(morsels_sched_bytes)
                    .saturating_add(worker_headroom_bytes),
            )
            .is_ok();
    if admitted {
        *retained_file_handles_bytes = retained_file_handles_bytes.saturating_add(extra_bytes);
    }
    sched_res.sync_exact(retained_file_handles_bytes.saturating_add(morsels_sched_bytes))?;
    Ok(admitted)
}

/// Schedule slices passed into [`populate_cached_opened_files`].
type ScheduleFiles<'a> = (
    &'a [PartitionedFile],
    &'a [TopKMorsel],
    &'a [Option<Arc<vortex::file::VortexFile>>],
);

/// Populates tenant-validated cached opened-file handles from
/// `OpenedVortexFileCache` for surviving Option-A prepared-index files when
/// `eligible` is true, charging slot and footer bytes into `sched_res` when
/// worker headroom permits.
///
/// Issues zero object-store opens. Returns `(Vec::new(), 0)` when ineligible,
/// no cached handle exists, or memory headroom refuses retention.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if settling `sched_res` to
/// the required live bytes fails.
fn populate_cached_opened_files(
    eligible: bool,
    (spec, object_store): (&TopKScanSpec, &Arc<dyn object_store::ObjectStore>),
    (unique_files, scheduled_morsels, opened_files): ScheduleFiles<'_>,
    (target_partitions, retained_file_handles_bytes): (usize, &mut usize),
    morsels_budget: (usize, usize),
    sched_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<Option<Arc<vortex::file::VortexFile>>>, usize)> {
    if !eligible {
        return Ok((Vec::new(), 0));
    }
    let mut surviving = vec![false; unique_files.len()];
    for morsel in scheduled_morsels {
        if let Some(flag) = surviving.get_mut(morsel.file_idx as usize) {
            *flag = true;
        }
    }
    let session = spec.phase1_source.vortex_session();
    let mut slots = Vec::with_capacity(unique_files.len());
    let mut any_cached = false;
    for (idx, file) in unique_files.iter().enumerate() {
        let handle = if surviving[idx] && opened_files[idx].is_none() {
            crate::vortex_scan::lookup_cached_opened_vortex_file(session, object_store, file)
                .map(|cached| Arc::clone(&cached.file))
        } else {
            None
        };
        any_cached |= handle.is_some();
        slots.push(handle);
    }
    if !any_cached {
        return Ok((Vec::new(), 0));
    }
    let slot_bytes = slots
        .capacity()
        .saturating_mul(size_of::<Option<Arc<vortex::file::VortexFile>>>());
    let footer_bytes: usize = slots
        .iter()
        .flatten()
        .map(|vxf| retained_vortex_file_bytes(vxf))
        .fold(0_usize, usize::saturating_add);
    let candidate_bytes = slot_bytes.saturating_add(footer_bytes);
    if try_admit_optional_footer_bytes(
        spec,
        target_partitions,
        morsels_budget,
        candidate_bytes,
        retained_file_handles_bytes,
        sched_res,
    )? {
        Ok((slots, candidate_bytes))
    } else {
        Ok((Vec::new(), 0))
    }
}

/// Evaluates [`evaluate_part_zone_walk`] for one raw morsel, returning
/// `Some(eligibility)` when the morsel is unsliced, carries no explicit
/// [`VortexAccessPlan`], and has a [`PartSortEvidence`] with a prepared index.
fn evaluate_morsel_option_a(
    spec: &TopKScanSpec,
    morsel: &TopKMorsel,
) -> Option<ZoneWalkEligibility> {
    let leading_field_id = spec.leading_field_id?;
    if morsel.file.range.is_some()
        || morsel.file.extensions.get::<VortexAccessPlan>().is_some()
    {
        return None;
    }
    let ev = morsel.file.extensions.get::<PartSortEvidence>()?;
    ev.prepared_index.as_ref()?;
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let primary_opts = spec.sort_options[0];
    Some(evaluate_part_zone_walk(
        ev,
        leading_field_id,
        primary_dt,
        primary_opts,
    ))
}

/// Evaluates Option-A physical ZoneWalk eligibility for every morsel in
/// `raw_morsels`, returning `(eligible_morsels, declined_morsels)`.
///
/// Only files whose [`evaluate_part_zone_walk`] decision is
/// [`ZoneWalkEligibility::Eligible`] enter the Option-A physical walk; all
/// declined files (including `SortKeyMismatch`, e.g., a `CounterID`-led file
/// queried with `ORDER BY EventTime`) route through
/// [`expand_split_or_zoned_morsels`] so `ZonedMorselExpander` can order their
/// granules by the query's actual leading sort column.
fn partition_option_a_morsels(
    spec: &TopKScanSpec,
    raw_morsels: &[TopKMorsel],
) -> (Vec<TopKMorsel>, Vec<TopKMorsel>) {
    let mut eligible = Vec::new();
    let mut declined = Vec::new();
    #[cfg(test)]
    let mut observed_decisions: Vec<ZoneWalkEligibility> = Vec::with_capacity(raw_morsels.len());
    #[cfg(test)]
    let mut any_evidence = false;

    for m in raw_morsels {
        if let Some(decision) = evaluate_morsel_option_a(spec, m) {
            #[cfg(test)]
            {
                any_evidence = true;
                observed_decisions.push(decision);
            }
            if matches!(decision, ZoneWalkEligibility::Eligible { .. }) {
                eligible.push(m.clone());
            } else {
                declined.push(m.clone());
            }
        } else {
            #[cfg(test)]
            observed_decisions.push(ZoneWalkEligibility::Declined(
                ZoneWalkDeclineReason::MissingPreparedIndex,
            ));
            declined.push(m.clone());
        }
    }
    // When all parts decline Option-A, record the per-part decisions here so
    // test observers still see why Option-A was declined without entering
    // `expand_option_a_zone_walk_morsels`.
    #[cfg(test)]
    if any_evidence
        && eligible.is_empty()
        && let Some(leading_field_id) = spec.leading_field_id
    {
        record_zone_walk_plan_decision(leading_field_id, spec.sort_options[0], observed_decisions);
    }
    (eligible, declined)
}

/// Returns `true` when `raw_morsels` carry prepared-index [`PartSortEvidence`]
/// eligible for whole-dictionary Top-K heads (either unsliced whole files or
/// conservative [`crate::hot_files::PredicateSupersetRowRanges`] files).
///
/// Decoupled from physical Option-A zone-walk eligibility so queries such as
/// Q25 (`ORDER BY SearchPhrase`) retain whole-dictionary sorted heads even
/// when the table's physical sort lead is a different column.
fn has_whole_dict_evidence(spec: &TopKScanSpec, raw_morsels: &[TopKMorsel]) -> bool {
    spec.leading_field_id.is_some()
        && raw_morsels.iter().any(|m| {
            m.file.range.is_none()
                && (m.file.extensions.get::<VortexAccessPlan>().is_none()
                    || m.file
                        .extensions
                        .get::<crate::hot_files::PredicateSupersetRowRanges>()
                        .is_some())
                && m.file
                    .extensions
                    .get::<PartSortEvidence>()
                    .is_some_and(|ev| ev.prepared_index.is_some())
        })
}

/// Expands `raw_morsels` into scheduled Top-K morsels, routing eligible
/// physical-sort files through Option-A ZoneWalk and declined files through
/// [`expand_split_or_zoned_morsels`], handling mixed per-file eligibility.
///
/// # Errors
///
/// Returns [`DataFusionError`] on reservation exhaustion, IO failure, or cancellation.
async fn expand_scheduled_top_k_morsels(
    spec: &TopKScanSpec,
    raw_morsels: &[TopKMorsel],
    path_to_idx: &HashMap<String, u32>,
    env: (&Arc<dyn object_store::ObjectStore>, usize, usize),
    sched_res: &mut FusedReservation,
    opened_files: &mut [Option<Arc<vortex::file::VortexFile>>],
    obs: (Option<&Count>, &CancellationToken),
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    let (object_store, target_partitions, raw_sched_bytes) = env;
    acquire_leading_granules(spec, raw_morsels, object_store, target_partitions, obs.1).await?;
    let (option_a_morsels, declined_morsels) = partition_option_a_morsels(spec, raw_morsels);
    match (
        option_a_morsels.is_empty(),
        declined_morsels.is_empty(),
        spec.leading_field_id,
    ) {
        (false, true, Some(leading_field_id)) => expand_option_a_zone_walk_morsels(
            &option_a_morsels,
            spec,
            leading_field_id,
            raw_sched_bytes,
            sched_res,
        ),
        (false, false, Some(leading_field_id)) => {
            let (opt_a, opt_a_bytes) = expand_option_a_zone_walk_morsels(
                &option_a_morsels,
                spec,
                leading_field_id,
                raw_sched_bytes,
                sched_res,
            )?;
            let mut declined_cfg = spec.file_scan_config.clone();
            declined_cfg.file_groups = vec![datafusion::datasource::physical_plan::FileGroup::new(
                declined_morsels.iter().map(|m| m.file.clone()).collect(),
            )];
            let (declined_expanded, declined_bytes) = expand_split_or_zoned_morsels_for_config(
                (&declined_cfg, spec),
                &declined_morsels,
                path_to_idx,
                (
                    object_store,
                    target_partitions,
                    raw_sched_bytes.saturating_add(opt_a_bytes),
                ),
                sched_res,
                opened_files,
                obs,
            )
            .await?;
            Ok(merge_mixed_top_k_morsels(
                opt_a,
                declined_expanded,
                opt_a_bytes.saturating_add(declined_bytes),
                &spec.narrow_types[spec.sort_narrow_indices[0]],
                spec.sort_options[0],
            ))
        }
        _ => {
            expand_split_or_zoned_morsels(
                spec,
                raw_morsels,
                path_to_idx,
                env,
                sched_res,
                opened_files,
                obs,
            )
            .await
        }
    }
}

/// Builds the admitted Phase 1 [`TopKSchedule`] (file deduplication, Option-A
/// ZoneWalk or `MorselScheduler` + `ZonedMorselExpander`, and optional retained
/// footer admission).
///
/// # Errors
///
/// Returns [`DataFusionError`] on reservation exhaustion, IO failure, or cancellation.
async fn build_top_k_schedule(
    spec: &TopKScanSpec,
    object_store: &Arc<dyn object_store::ObjectStore>,
    pool: &Arc<dyn MemoryPool>,
    target_partitions: usize,
    run_metrics: &TopKRunMetrics,
    worker_cancel: &CancellationToken,
) -> DataFusionResult<Option<TopKSchedule>> {
    let schedule_start = run_metrics
        .substrate
        .scan_schedule_ns
        .as_ref()
        .map(|_| std::time::Instant::now());
    let (total_raw_files, raw_sched_bytes) = estimate_raw_schedule_bytes(&spec.file_scan_config);
    if total_raw_files == 0 {
        return Ok(None);
    }
    let mut sched_res = FusedReservation::new("VortexTopKScanExec[morsel_schedule]", pool);
    sched_res.sync_exact(raw_sched_bytes)?;

    let (unique_files, file_caches, path_to_idx, raw_morsels, coalesced_whole_files) =
        deduplicate_raw_morsels(&spec.file_scan_config.file_groups)?;
    if raw_morsels.is_empty() {
        return Ok(None);
    }

    let mut opened_files: Vec<Option<Arc<vortex::file::VortexFile>>> =
        vec![None; unique_files.len()];
    let opened_file_flags: Arc<Vec<AtomicBool>> = Arc::new(
        (0..unique_files.len())
            .map(|_| AtomicBool::new(false))
            .collect(),
    );
    let mut retained_file_handles_bytes = measure_file_handles_bytes(
        &unique_files,
        (
            unique_files.capacity(),
            opened_files.capacity(),
            opened_file_flags.capacity(),
        ),
    );

    let (scheduled_morsels, scheduled_owned_bytes) = expand_scheduled_top_k_morsels(
        spec,
        &raw_morsels,
        &path_to_idx,
        (object_store, target_partitions, raw_sched_bytes),
        &mut sched_res,
        &mut opened_files,
        (run_metrics.granules_pruned.as_ref(), worker_cancel),
    )
    .await?;
    let whole_dict_ev = has_whole_dict_evidence(spec, &raw_morsels);
    if let Some(v2) = &run_metrics.v2 {
        let granules: usize = scheduled_morsels
            .iter()
            .map(|m| m.granule_count.max(1))
            .sum();
        v2.surviving_granules.add(granules);
    }
    drop(raw_morsels);
    drop(file_caches);
    drop(path_to_idx);

    let (cached_opened_files, cached_opened_bytes) = populate_cached_opened_files(
        whole_dict_ev && coalesced_whole_files && is_whole_dict_candidate_shape(spec),
        (spec, object_store),
        (&unique_files, &scheduled_morsels, &opened_files),
        (target_partitions, &mut retained_file_handles_bytes),
        (scheduled_morsels.capacity(), scheduled_owned_bytes),
        &mut sched_res,
    )?;

    admit_or_drop_retained_footers(
        spec,
        target_partitions,
        scheduled_morsels.capacity(),
        scheduled_owned_bytes,
        &mut opened_files,
        &mut retained_file_handles_bytes,
        &mut sched_res,
    )?;

    if let (Some(start), Some(counter)) = (
        schedule_start,
        run_metrics.substrate.scan_schedule_ns.as_ref(),
    ) {
        counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
    }
    if scheduled_morsels.is_empty() {
        return Ok(None);
    }
    Ok(Some(TopKSchedule {
        unique_files,
        opened_files,
        opened_file_flags,
        scheduled_morsels,
        scheduled_owned_bytes,
        retained_file_handles_bytes,
        sched_res,
        coalesced_whole_files,
        cached_opened_files,
        cached_opened_bytes,
    }))
}

/// Computes exact base memory bytes for `unique_files`, `opened_files` slot
/// table (excluding retained footers), and `opened_file_flags` using their
/// `(unique_files_cap, opened_files_cap, flags_cap)` capacities.
fn measure_file_handles_bytes(
    unique_files: &[PartitionedFile],
    caps: (usize, usize, usize),
) -> usize {
    let (unique_files_cap, opened_files_cap, flags_cap) = caps;
    let unique_files_owned_bytes: usize = unique_files
        .iter()
        .map(partitioned_file_owned_bytes)
        .fold(0_usize, usize::saturating_add);
    unique_files_cap
        .saturating_mul(size_of::<PartitionedFile>())
        .saturating_add(unique_files_owned_bytes)
        .saturating_add(
            opened_files_cap.saturating_mul(size_of::<Option<Arc<vortex::file::VortexFile>>>()),
        )
        .saturating_add(flags_cap.saturating_mul(size_of::<AtomicBool>()))
}

/// Merges Option-A ordered morsels and declined/zoned morsels into a single
/// schedule: non-prunable morsels precede ordered-prunable morsels (so early
/// stopping never skips an unbounded file), and all ordered-prunable morsels
/// are sorted by their exact leading-key [`granule_best_possible_value`].
fn merge_mixed_top_k_morsels(
    opt_a: Vec<TopKMorsel>,
    declined: Vec<TopKMorsel>,
    owned_bytes: usize,
    primary_dt: &DataType,
    primary_opts: SortOptions,
) -> (Vec<TopKMorsel>, usize) {
    let mut unbounded = Vec::new();
    let mut ordered = Vec::with_capacity(opt_a.len().saturating_add(declined.len()));
    for m in opt_a.into_iter().chain(declined) {
        if m.ordered_prunable
            && let Some(stats) = m.granule_stats.as_ref()
            && let Some(best) = granule_best_possible_value(stats, primary_dt, primary_opts)
        {
            ordered.push((best, m));
        } else {
            unbounded.push(m);
        }
    }
    ordered.sort_by(|(a, _), (b, _)| a.cmp_with(b, primary_opts));
    unbounded.extend(ordered.into_iter().map(|(_, m)| m));
    (unbounded, owned_bytes)
}

/// Builds fallback `MorselScheduler` splits and attempts [`ZonedMorselExpander`]
/// upgrade over unsliced Vortex files.
///
/// # Errors
///
/// Returns [`DataFusionError`] on reservation exhaustion, IO failure, or cancellation.
async fn expand_split_or_zoned_morsels(
    spec: &TopKScanSpec,
    raw_morsels: &[TopKMorsel],
    path_to_idx: &HashMap<String, u32>,
    env: (&Arc<dyn object_store::ObjectStore>, usize, usize),
    sched_res: &mut FusedReservation,
    opened_files: &mut [Option<Arc<vortex::file::VortexFile>>],
    obs: (Option<&Count>, &CancellationToken),
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    expand_split_or_zoned_morsels_for_config(
        (&spec.file_scan_config, spec),
        raw_morsels,
        path_to_idx,
        env,
        sched_res,
        opened_files,
        obs,
    )
    .await
}

/// Builds fallback `MorselScheduler` splits for `file_scan_config` and
/// attempts [`ZonedMorselExpander`] upgrade over `raw_morsels`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on reservation exhaustion, IO failure, or cancellation.
async fn expand_split_or_zoned_morsels_for_config(
    (file_scan_config, spec): (
        &datafusion::datasource::physical_plan::FileScanConfig,
        &TopKScanSpec,
    ),
    raw_morsels: &[TopKMorsel],
    path_to_idx: &HashMap<String, u32>,
    env: (&Arc<dyn object_store::ObjectStore>, usize, usize),
    sched_res: &mut FusedReservation,
    opened_files: &mut [Option<Arc<vortex::file::VortexFile>>],
    obs: (Option<&Count>, &CancellationToken),
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    let (object_store, target_partitions, raw_sched_bytes) = env;
    let all_prepared = spec.leading_field_id.is_some()
        && !raw_morsels.is_empty()
        && raw_morsels.iter().all(|m| {
            m.file.range.is_none()
                && m.file.extensions.get::<VortexAccessPlan>().is_none()
                && m.file
                    .extensions
                    .get::<PartSortEvidence>()
                    .is_some_and(|ev| ev.prepared_index.is_some())
        });
    if all_prepared
        && let Some(expanded) = try_expand_zoned_morsels(
            spec,
            raw_morsels,
            object_store,
            raw_sched_bytes,
            sched_res,
            opened_files,
            obs,
        )
        .await?
    {
        return Ok(expanded);
    }

    let scheduler =
        MorselScheduler::try_new_reserved(file_scan_config, target_partitions, 0, sched_res)?;
    let scheduler_bytes =
        MorselScheduler::estimated_bytes(file_scan_config, target_partitions);
    let live_base_bytes = raw_sched_bytes.saturating_add(scheduler_bytes);
    let max_morsel_owned_bytes = raw_morsels
        .iter()
        .map(|m| partitioned_file_owned_bytes(&m.file))
        .max()
        .unwrap_or(0);
    let (split_morsels, split_owned_bytes) = expand_split_morsels(
        &scheduler,
        path_to_idx,
        live_base_bytes,
        max_morsel_owned_bytes,
        sched_res,
    )?;
    drop(scheduler);
    if all_prepared {
        return Ok((split_morsels, split_owned_bytes));
    }
    let caller_live_bytes = raw_sched_bytes
        .saturating_add(
            split_morsels
                .capacity()
                .saturating_mul(size_of::<TopKMorsel>()),
        )
        .saturating_add(split_owned_bytes);
    if let Some(expanded) = try_expand_zoned_morsels(
        spec,
        raw_morsels,
        object_store,
        caller_live_bytes,
        sched_res,
        opened_files,
        obs,
    )
    .await?
    {
        drop(split_morsels);
        Ok(expanded)
    } else {
        Ok((split_morsels, split_owned_bytes))
    }
}

/// Admits optional retained Phase-1 `VortexFile` footers only when full worker
/// heap + tile scratch headroom remains available, dropping them otherwise.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `sched_res` cannot cover
/// the required file handles and scheduled morsels.
fn admit_or_drop_retained_footers(
    spec: &TopKScanSpec,
    target_partitions: usize,
    scheduled_morsels_cap: usize,
    scheduled_owned_bytes: usize,
    opened_files: &mut [Option<Arc<vortex::file::VortexFile>>],
    retained_file_handles_bytes: &mut usize,
    sched_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let opened_files_retained_bytes: usize = opened_files
        .iter()
        .flatten()
        .map(|vxf| retained_vortex_file_bytes(vxf))
        .fold(0_usize, usize::saturating_add);
    if !try_admit_optional_footer_bytes(
        spec,
        target_partitions,
        (scheduled_morsels_cap, scheduled_owned_bytes),
        opened_files_retained_bytes,
        retained_file_handles_bytes,
        sched_res,
    )? {
        opened_files.fill(None);
    }
    Ok(())
}

/// Runs the 1-granule startup bound-establishment wave when ordered zone stats
/// lead a multi-worker scan, merging its candidates and pruning strictly worse
/// tail morsels before parallel fan-out. Its suspended dictionary-head
/// segments join `pending` undrained, so the parallel workers' winners can
/// displace them before any code is read.
///
/// # Errors
///
/// Returns [`DataFusionError`] on worker failure, cancellation, or pool exhaustion.
async fn run_phase1_startup_bound(
    worker_ctx: &Arc<Phase1WorkerContext>,
    remaining_morsels: Vec<TopKMorsel>,
    remaining_owned_bytes: usize,
    retained_file_handles_bytes: usize,
    sched_res: &mut FusedReservation,
    (global, pending): (
        (
            &mut BinaryHeap<HeapEntry>,
            &mut usize,
            &mut FusedReservation,
        ),
        &mut PendingDictHeads,
    ),
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    let tail_count = remaining_morsels.len().saturating_sub(1);
    sched_res.sync_exact(
        retained_file_handles_bytes
            .saturating_add(
                remaining_morsels
                    .capacity()
                    .saturating_mul(size_of::<TopKMorsel>()),
            )
            .saturating_add(tail_count.saturating_mul(size_of::<TopKMorsel>()))
            .saturating_add(size_of::<std::sync::Mutex<Option<TopKMorsel>>>())
            .saturating_add(remaining_owned_bytes),
    )?;
    let mut iter = remaining_morsels.into_iter();
    let first_morsel = iter.next().expect("remaining_morsels.len() > 1");
    let mut tail_morsels: Vec<TopKMorsel> = iter.collect();
    sched_res.sync_exact(
        retained_file_handles_bytes
            .saturating_add(
                tail_morsels
                    .capacity()
                    .saturating_mul(size_of::<TopKMorsel>()),
            )
            .saturating_add(size_of::<std::sync::Mutex<Option<TopKMorsel>>>())
            .saturating_add(remaining_owned_bytes),
    )?;

    let startup_morsels = Arc::new(vec![std::sync::Mutex::new(Some(first_morsel))]);
    let startup_cursor = Arc::new(AtomicUsize::new(0));
    let startup_stop = Arc::new(AtomicBool::new(false));
    let startup_out = Arc::clone(worker_ctx)
        .run_worker(0, startup_morsels, startup_cursor, startup_stop)
        .await?;
    merge_worker_run_and_pending(
        startup_out,
        &worker_ctx.spec,
        (global.0, global.1, global.2),
        (pending, &worker_ctx.shared_bound),
    )?;

    if let Some(first_pruned_idx) = tail_morsels.iter().position(|m| {
        m.ordered_prunable
            && can_prune_morsel_by_bounds(m, &worker_ctx.spec, global.0, &worker_ctx.shared_bound)
    }) {
        let pruned_tail: usize = tail_morsels[first_pruned_idx..]
            .iter()
            .map(|m| m.granule_count)
            .sum();
        if let Some(counter) = &worker_ctx.granules_pruned_metric {
            counter.add(pruned_tail);
        }
        tail_morsels.truncate(first_pruned_idx);
    }
    let next_owned_bytes = morsels_owned_bytes(&tail_morsels);
    sched_res.sync_exact(
        retained_file_handles_bytes
            .saturating_add(
                tail_morsels
                    .capacity()
                    .saturating_mul(size_of::<TopKMorsel>()),
            )
            .saturating_add(next_owned_bytes),
    )?;
    Ok((tail_morsels, next_owned_bytes))
}

/// Merges finished worker run `worker_run`'s entries into `global`, then
/// hands its suspended dictionary-head segments to `pending`, pruning every
/// worker's held segments against the merged global boundary.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if a reservation cannot
/// resize.
fn merge_worker_run_and_pending(
    worker_run: Phase1WorkerRun,
    spec: &TopKScanSpec,
    global: (
        &mut BinaryHeap<HeapEntry>,
        &mut usize,
        &mut FusedReservation,
    ),
    (pending, shared_bound): (&mut PendingDictHeads, &SharedTopKBound),
) -> DataFusionResult<()> {
    let (entries, heap_bytes, tracked, store) = worker_run;
    let heap_limit = spec.heap_limit();
    merge_worker_entries_into_global_heap(
        (entries, heap_bytes, tracked),
        heap_limit,
        (&mut *global.0, &mut *global.1, &mut *global.2),
        shared_bound,
    )?;
    let worst = (global.0.len() >= heap_limit)
        .then(|| global.0.peek())
        .flatten()
        .map(|w| &w.keys[0]);
    pending.push(store, worst)
}

/// Dispatches bounded Phase 1 work-stealing workers across `remaining_morsels`,
/// merges their per-worker heaps into `global` and their suspended
/// dictionary-head segments into `pending` (left undrained), cancels & drains
/// siblings on error, and returns the number of claimed parallel morsels.
///
/// # Errors
///
/// Returns [`DataFusionError`] if any worker fails, panics, or exceeds memory.
async fn run_phase1_parallel_workers(
    worker_ctx: &Arc<Phase1WorkerContext>,
    remaining_morsels: Vec<TopKMorsel>,
    remaining_owned_bytes: usize,
    retained_file_handles_bytes: usize,
    target_partitions: usize,
    sched_res: &mut FusedReservation,
    (global, pending): (
        (
            &mut BinaryHeap<HeapEntry>,
            &mut usize,
            &mut FusedReservation,
        ),
        &mut PendingDictHeads,
    ),
) -> DataFusionResult<usize> {
    if remaining_morsels.is_empty() {
        return Ok(0);
    }
    let morsel_count = remaining_morsels.len();
    sched_res.sync_exact(
        retained_file_handles_bytes
            .saturating_add(
                remaining_morsels
                    .capacity()
                    .saturating_mul(size_of::<TopKMorsel>()),
            )
            .saturating_add(
                morsel_count.saturating_mul(size_of::<std::sync::Mutex<Option<TopKMorsel>>>()),
            )
            .saturating_add(remaining_owned_bytes),
    )?;
    let morsels: Vec<std::sync::Mutex<Option<TopKMorsel>>> = remaining_morsels
        .into_iter()
        .map(|m| std::sync::Mutex::new(Some(m)))
        .collect();
    sched_res.sync_exact(
        retained_file_handles_bytes
            .saturating_add(
                morsels
                    .capacity()
                    .saturating_mul(size_of::<std::sync::Mutex<Option<TopKMorsel>>>()),
            )
            .saturating_add(remaining_owned_bytes),
    )?;
    let worker_count = target_partitions.min(morsel_count);
    let morsels = Arc::new(morsels);
    let cursor = Arc::new(AtomicUsize::new(0));
    let stop_claiming = Arc::new(AtomicBool::new(false));

    let diag_span = worker_ctx
        .substrate
        .decode_ns
        .is_some()
        .then(tracing::Span::current);
    let mut join_set = tokio::task::JoinSet::new();
    for worker_slot in 1..=worker_count {
        let ctx_w = Arc::clone(worker_ctx);
        let morsels_w = Arc::clone(&morsels);
        let cursor_w = Arc::clone(&cursor);
        let stop_w = Arc::clone(&stop_claiming);
        let fut = async move {
            ctx_w
                .run_worker(worker_slot, morsels_w, cursor_w, stop_w)
                .await
        };
        if let Some(span) = diag_span.clone() {
            join_set.spawn(tracing::Instrument::instrument(fut, span));
        } else {
            join_set.spawn(fut);
        }
    }

    let merge_result: DataFusionResult<()> = async {
        while let Some(joined) = join_set.join_next().await {
            let worker_out = joined.map_err(|e| {
                DataFusionError::Execution(format!("top-k worker join error: {e}"))
            })??;
            merge_worker_run_and_pending(
                worker_out,
                &worker_ctx.spec,
                (&mut *global.0, &mut *global.1, &mut *global.2),
                (&mut *pending, &worker_ctx.shared_bound),
            )?;
        }
        Ok(())
    }
    .await;
    if let Err(err) = merge_result {
        worker_ctx.worker_cancel.cancel();
        abort_and_drain_join_set(&mut join_set).await;
        return Err(err);
    }

    let claimed_parallel = cursor.load(AtomicOrdering::Acquire).min(morsel_count);
    if stop_claiming.load(AtomicOrdering::Acquire) {
        let tail_skipped: usize = morsels[claimed_parallel..]
            .iter()
            .filter_map(|slot| {
                slot.lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|m| m.granule_count))
            })
            .sum();
        if tail_skipped > 0
            && let Some(counter) = &worker_ctx.granules_pruned_metric
        {
            counter.add(tail_skipped);
        }
    }
    Ok(claimed_parallel)
}

/// Derives child Phase 1 and Phase 2 cancellation tokens from `context`'s
/// attempt grant, binds them with `pool` onto both Vortex sources, and returns
/// drop guards keeping both tokens armed for the lifetime of `run_top_k`.
fn bind_top_k_cancellation_tokens(
    spec: &TopKScanSpec,
    context: &TaskContext,
    pool: &Arc<dyn MemoryPool>,
) -> (
    Option<CancellationToken>,
    CancellationToken,
    CancelOnDropGuard,
    CancellationToken,
    CancelOnDropGuard,
) {
    let attempt_cancel = crate::attempt::ExecutionAttempt::cancellation_for_task(context);
    let worker_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let worker_guard = CancelOnDropGuard(worker_cancel.clone());
    let phase2_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let phase2_guard = CancelOnDropGuard(phase2_cancel.clone());
    crate::vortex_scan::bind_source_attempt_context(
        &spec.phase1_source,
        Some(worker_cancel.clone()),
        Some(Arc::clone(pool)),
    );
    crate::vortex_scan::bind_source_attempt_context(
        &spec.phase2_source,
        Some(phase2_cancel.clone()),
        Some(Arc::clone(pool)),
    );
    (
        attempt_cancel,
        worker_cancel,
        worker_guard,
        phase2_cancel,
        phase2_guard,
    )
}

/// Shared runtime environment passed into Phase 1 context construction and execution.
type Phase1RunEnv<'a> = (
    &'a Arc<dyn object_store::ObjectStore>,
    &'a Arc<dyn MemoryPool>,
    usize,
    Option<Arc<DecodedOnPairCache>>,
    CancellationToken,
);

/// Constructs the shared [`Phase1WorkerContext`] with optional cross-worker
/// dynamic leading-bound filter and span-retiring dictionary cache.
fn build_phase1_worker_context(
    spec: &Arc<TopKScanSpec>,
    opened_file_flags: &Arc<Vec<AtomicBool>>,
    env: Phase1RunEnv<'_>,
    run_metrics: &TopKRunMetrics,
) -> Arc<Phase1WorkerContext> {
    let (object_store, pool, target_partitions, decoded_onpair_cache, worker_cancel) = env;
    let enable_cross_worker = target_partitions > 1 && spec.phase1_source.predicate().is_some();
    let (phase1_scan, shared_bound) = build_phase1_scan_and_shared_bound(
        spec,
        if enable_cross_worker {
            target_partitions.saturating_add(1)
        } else {
            0
        },
        &worker_cancel,
        pool,
    );
    let shared_dicts = Arc::new(SharedProbeDictCache::new(
        pool,
        decoded_onpair_cache,
        Some(worker_cancel.clone()),
    ));
    let projected_cols = phase1_scan
        .row_filter
        .as_ref()
        .map_or(spec.narrow_types.len(), |filter| {
            spec.narrow_types.len().max(filter.seg_col + 1)
        });
    let row_index_cols = usize::from(spec.direct_emit_map.is_none());
    let needed_cols: Arc<[usize]> = (0..projected_cols + row_index_cols).collect();
    Arc::new(Phase1WorkerContext {
        spec: Arc::clone(spec),
        phase1_scan,
        object_store: Arc::clone(object_store),
        needed_cols,
        pool: Arc::clone(pool),
        shared_dicts,
        shared_bound,
        granules_pruned_metric: run_metrics.granules_pruned.clone(),
        prepared_tiles_metric: run_metrics.prepared_tiles.clone(),
        opened_file_flags: Arc::clone(opened_file_flags),
        substrate: run_metrics.substrate.clone(),
        worker_cancel,
    })
}

/// Runs Phase 1 workers (optional startup bound wave + parallel work-stealing
/// fan-out), merges all worker entries into a sorted global winner list, and
/// records `granules_claimed` and `input_rows` metrics. Every wave's suspended
/// dictionary-head segments are held until all workers finish, then pruned
/// against the final global boundary and resumed once.
///
/// # Errors
///
/// Returns [`DataFusionError`] on reservation exhaustion, worker failure, or cancellation.
async fn execute_phase1_scan(
    spec: &Arc<TopKScanSpec>,
    schedule: &mut TopKSchedule,
    env: Phase1RunEnv<'_>,
    run_metrics: &TopKRunMetrics,
) -> DataFusionResult<(Vec<HeapEntry>, FusedReservation)> {
    let pool = env.1;
    let target_partitions = env.2;
    let worker_ctx =
        build_phase1_worker_context(spec, &schedule.opened_file_flags, env, run_metrics);

    let heap_limit = spec.heap_limit();
    let mut global_res = FusedReservation::new("VortexTopKScanExec[global_heap]", pool);
    global_res.sync_exact(
        heap_limit
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    )?;
    let mut global_heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
    let mut global_bytes = 0usize;
    let mut pending = PendingDictHeads::new(pool);

    let mut total_granules_claimed = 0usize;
    let mut remaining_morsels = std::mem::take(&mut schedule.scheduled_morsels);
    let mut remaining_owned_bytes = schedule.scheduled_owned_bytes;
    if target_partitions > 1 && remaining_morsels.len() > 1 && remaining_morsels[0].ordered_prunable
    {
        (remaining_morsels, remaining_owned_bytes) = run_phase1_startup_bound(
            &worker_ctx,
            remaining_morsels,
            remaining_owned_bytes,
            schedule.retained_file_handles_bytes,
            &mut schedule.sched_res,
            (
                (&mut global_heap, &mut global_bytes, &mut global_res),
                &mut pending,
            ),
        )
        .await?;
        total_granules_claimed = total_granules_claimed.saturating_add(1);
    }

    let claimed_parallel = run_phase1_parallel_workers(
        &worker_ctx,
        remaining_morsels,
        remaining_owned_bytes,
        schedule.retained_file_handles_bytes,
        target_partitions,
        &mut schedule.sched_res,
        (
            (&mut global_heap, &mut global_bytes, &mut global_res),
            &mut pending,
        ),
    )
    .await?;
    total_granules_claimed = total_granules_claimed.saturating_add(claimed_parallel);
    // Every wave's heap has merged and every held segment is pruned against
    // the final global boundary: resume the survivors once.
    worker_ctx.drain_pending_dict_heads(
        pending,
        (&mut global_heap, &mut global_bytes, &mut global_res),
    )?;
    drop(worker_ctx);

    record_phase1_completion_metrics(
        schedule,
        total_granules_claimed,
        global_heap.len(),
        run_metrics,
    );
    schedule
        .sched_res
        .sync_exact(schedule.retained_file_handles_bytes)?;

    let all_winners = global_heap.into_sorted_vec();
    let winners_total = global_bytes.saturating_add(
        all_winners
            .capacity()
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    );
    global_res.sync_exact(winners_total)?;
    Ok((all_winners, global_res))
}

/// Records `granules_claimed` and `input_rows` metrics after Phase 1 finishes.
fn record_phase1_completion_metrics(
    schedule: &TopKSchedule,
    total_granules_claimed: usize,
    heap_len: usize,
    run_metrics: &TopKRunMetrics,
) {
    if let Some(counter) = &run_metrics.granules_claimed {
        counter.add(total_granules_claimed);
    }
    if let Some(v2) = &run_metrics.v2 {
        v2.ordered_claims.add(total_granules_claimed);
    }
    let opened_rows: usize = schedule
        .opened_files
        .iter()
        .enumerate()
        .filter(|(idx, _)| schedule.opened_file_flags[*idx].load(AtomicOrdering::Acquire))
        .filter_map(|(_, f)| {
            f.as_ref()
                .map(|v| usize::try_from(v.row_count()).unwrap_or(usize::MAX))
        })
        .fold(0_usize, usize::saturating_add);
    run_metrics.input_rows.add(
        opened_rows
            .max(heap_len)
            .max(run_metrics.substrate.segments_scanned.value()),
    );
}

/// Prepared Phase 2 candidate tasks and accounting metadata.
struct CompactedPhase2Plan {
    /// Sorted `(file_idx, row_idx, rank_pos)` requests retained for serial retry when needed.
    requests: Vec<(u32, u64, usize)>,
    /// Per-winning-file sorted row requests.
    file_tasks: Vec<Phase2FileTask>,
    /// Byte size of `file_tasks` vector spine.
    file_tasks_vec_bytes: usize,
    /// Byte size of `file_tasks` plus all `row_ranks` buffers.
    tasks_bytes: usize,
    /// Byte size of `requests` vector.
    requests_bytes: usize,
    /// Number of winning rows to materialize.
    winners_len: usize,
    /// Distinct touched physical winning file count.
    num_files: usize,
}

/// Groups `(file_idx, row_idx, rank_pos)` `requests` into per-winning-file
/// [`Phase2FileTask`]s using sequential `win_idx` indices.
fn build_phase2_tasks_from_requests(
    requests: &[(u32, u64, usize)],
    num_files: usize,
) -> Vec<Phase2FileTask> {
    let mut tasks: Vec<Phase2FileTask> = Vec::with_capacity(num_files);
    let mut pos = 0usize;
    let mut win_idx = 0usize;
    while pos < requests.len() {
        let file_idx = requests[pos].0;
        let start = pos;
        while pos < requests.len() && requests[pos].0 == file_idx {
            pos += 1;
        }
        let mut row_ranks = Vec::with_capacity(pos - start);
        for &(_, row_idx, rank_pos) in &requests[start..pos] {
            row_ranks.push((row_idx, rank_pos));
        }
        tasks.push(Phase2FileTask { win_idx, row_ranks });
        win_idx = win_idx.saturating_add(1);
    }
    tasks
}

/// Counts distinct physical `file_idx` groups in `file_idx`-sorted `requests`.
fn count_distinct_request_files(requests: &[(u32, u64, usize)]) -> usize {
    let mut num_files = 0usize;
    let mut pos = 0usize;
    while pos < requests.len() {
        let file_idx = requests[pos].0;
        num_files += 1;
        while pos < requests.len() && requests[pos].0 == file_idx {
            pos += 1;
        }
    }
    num_files
}

/// Compacts Phase 1 physical file handles strictly to winning files, drops all
/// non-winning handles & footers before Phase 2 IO, and transfers `sched_res`
/// into [`Phase2FileHandles`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pre-admission fails.
fn compact_phase2_winning_handles(
    mut requests: Vec<(u32, u64, usize)>,
    unique_files: Vec<PartitionedFile>,
    mut opened_files: Vec<Option<Arc<vortex::file::VortexFile>>>,
    opened_file_flags: Arc<Vec<AtomicBool>>,
    retained_file_handles_bytes: usize,
    mut sched_res: FusedReservation,
    phase2_res: &mut FusedReservation,
) -> DataFusionResult<(CompactedPhase2Plan, Arc<Phase2FileHandles>)> {
    let winners_len = requests.len();
    let requests_bytes = winners_len.saturating_mul(size_of::<(u32, u64, usize)>());
    requests.sort_unstable_by_key(|&(file_idx, row_idx, _)| (file_idx, row_idx));

    let num_files = count_distinct_request_files(&requests);
    let file_tasks_vec_bytes = num_files.saturating_mul(size_of::<Phase2FileTask>());
    let tasks_bytes =
        file_tasks_vec_bytes.saturating_add(winners_len.saturating_mul(size_of::<(u64, usize)>()));
    phase2_res.sync_exact(requests_bytes.saturating_add(tasks_bytes))?;

    let compaction_vecs_bytes = unique_files
        .len()
        .saturating_mul(size_of::<Option<PartitionedFile>>())
        .saturating_add(
            num_files.saturating_mul(
                size_of::<PartitionedFile>()
                    .saturating_add(size_of::<Option<Arc<vortex::file::VortexFile>>>())
                    .saturating_add(size_of::<AtomicBool>()),
            ),
        );
    sched_res.sync_exact(retained_file_handles_bytes.saturating_add(compaction_vecs_bytes))?;

    let mut file_tasks = Vec::with_capacity(num_files);
    let mut winning_files = Vec::with_capacity(num_files);
    let mut winning_opened = Vec::with_capacity(num_files);
    let mut winning_flags = Vec::with_capacity(num_files);
    let mut unique_files_opt: Vec<Option<PartitionedFile>> =
        unique_files.into_iter().map(Some).collect();
    let mut req_pos = 0usize;
    while req_pos < requests.len() {
        let file_idx = requests[req_pos].0;
        let start = req_pos;
        while req_pos < requests.len() && requests[req_pos].0 == file_idx {
            req_pos += 1;
        }
        let win_idx = winning_files.len();
        let f_idx = file_idx as usize;
        winning_files.push(
            unique_files_opt[f_idx]
                .take()
                .expect("distinct winning file_idx"),
        );
        winning_opened.push(opened_files[f_idx].take());
        winning_flags.push(AtomicBool::new(
            opened_file_flags[f_idx].load(AtomicOrdering::Acquire),
        ));
        let row_ranks = requests[start..req_pos]
            .iter()
            .map(|&(_, row_idx, rank_pos)| (row_idx, rank_pos))
            .collect();
        file_tasks.push(Phase2FileTask { win_idx, row_ranks });
    }
    drop(unique_files_opt);
    drop(opened_files);
    drop(opened_file_flags);

    let winning_handles_bytes = measure_file_handles_bytes(
        &winning_files,
        (
            winning_files.capacity(),
            winning_opened.capacity(),
            winning_flags.capacity(),
        ),
    )
    .saturating_add(
        winning_opened
            .iter()
            .flatten()
            .map(|vxf| retained_vortex_file_bytes(vxf))
            .fold(0_usize, usize::saturating_add),
    );
    sched_res.sync_exact(winning_handles_bytes)?;
    let phase2_handles = Arc::new(Phase2FileHandles {
        winning_files,
        opened_files: winning_opened,
        opened_file_flags: winning_flags,
        _reservation: Arc::new(sched_res),
    });

    Ok((
        CompactedPhase2Plan {
            requests,
            file_tasks,
            file_tasks_vec_bytes,
            tasks_bytes,
            requests_bytes,
            winners_len,
            num_files,
        },
        phase2_handles,
    ))
}

/// Stateful Phase 2 gather accumulator coordinating coordinator/worker
/// reservations, serial vs. concurrent execution, and OOM serial fallback.
struct Phase2GatherAccumulator {
    /// Gathered output batches across touched physical files.
    fetched_batches: Vec<RecordBatch>,
    /// Current reserved capacity bytes of `fetched_batches` spine.
    fetched_vec_cap_bytes: usize,
    /// Output rank-position `(batch_idx, local_row)` mapping for interleaving.
    interleave_idx: Vec<(usize, usize)>,
    /// Total payload rows materialized across all gathered batches.
    total_payload_rows_gathered: usize,
    /// Coordinator retained bytes tracked on `phase2_res`.
    retained_bytes: usize,
    /// Coordinator Phase 2 reservation.
    phase2_res: FusedReservation,
    /// Retained per-worker payload reservations (non-empty for parallel gather).
    worker_reservations: Vec<FusedReservation>,
}

impl Phase2GatherAccumulator {
    /// Pre-admits and allocates the coordinator gather buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `phase2_res` fails.
    fn try_new(
        plan: &CompactedPhase2Plan,
        active_requests_bytes: usize,
        mut phase2_res: FusedReservation,
    ) -> DataFusionResult<Self> {
        let fetched_vec_bytes = plan.num_files.saturating_mul(size_of::<RecordBatch>());
        let interleave_bytes = plan.winners_len.saturating_mul(size_of::<(usize, usize)>());
        let mut retained_bytes = plan
            .tasks_bytes
            .saturating_add(fetched_vec_bytes)
            .saturating_add(interleave_bytes)
            .saturating_add(active_requests_bytes);
        phase2_res.sync_exact(retained_bytes)?;

        let fetched_batches: Vec<RecordBatch> = Vec::with_capacity(plan.num_files);
        let fetched_vec_cap_bytes = fetched_batches
            .capacity()
            .saturating_mul(size_of::<RecordBatch>());
        if fetched_vec_cap_bytes != fetched_vec_bytes {
            retained_bytes = retained_bytes
                .saturating_sub(fetched_vec_bytes)
                .saturating_add(fetched_vec_cap_bytes);
            phase2_res.sync_exact(retained_bytes)?;
        }
        let interleave_idx: Vec<(usize, usize)> = vec![(0, 0); plan.winners_len];

        Ok(Self {
            fetched_batches,
            fetched_vec_cap_bytes,
            interleave_idx,
            total_payload_rows_gathered: 0,
            retained_bytes,
            phase2_res,
            worker_reservations: Vec::new(),
        })
    }

    /// Pre-admits spine growth for `fetched_batches` before appending `incoming`
    /// additional batches, charging `extra_peak_bytes` during growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `self.phase2_res` fails.
    fn reserve_fetched_spine(
        &mut self,
        incoming: usize,
        extra_peak_bytes: usize,
    ) -> DataFusionResult<()> {
        let needed_batches = self.fetched_batches.len().saturating_add(incoming);
        if needed_batches <= self.fetched_batches.capacity() {
            return Ok(());
        }
        let target_cap = needed_batches.max(self.fetched_batches.capacity().saturating_mul(2));
        let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
        let next_retained = self
            .retained_bytes
            .saturating_sub(self.fetched_vec_cap_bytes)
            .saturating_add(new_vec_bytes)
            .saturating_add(extra_peak_bytes);
        self.phase2_res.sync_exact(next_retained)?;
        self.fetched_batches
            .reserve(needed_batches.saturating_sub(self.fetched_batches.len()));
        let actual_vec_bytes = self
            .fetched_batches
            .capacity()
            .saturating_mul(size_of::<RecordBatch>());
        self.retained_bytes = self
            .retained_bytes
            .saturating_sub(self.fetched_vec_cap_bytes)
            .saturating_add(actual_vec_bytes);
        self.fetched_vec_cap_bytes = actual_vec_bytes;
        Ok(())
    }

    /// Records fetched batches from one file into `fetched_batches` and updates
    /// `interleave_idx` and `total_payload_rows_gathered`.
    fn append_file_batches(&mut self, file_batches: Vec<RecordBatch>, row_ranks: &[(u64, usize)]) {
        let mut rank_offset = 0usize;
        for batch in file_batches {
            let n = batch.num_rows();
            let batch_idx = self.fetched_batches.len();
            for local_row in 0..n {
                let rank_pos = row_ranks[rank_offset + local_row].1;
                self.interleave_idx[rank_pos] = (batch_idx, local_row);
            }
            rank_offset = rank_offset.saturating_add(n);
            self.total_payload_rows_gathered = self.total_payload_rows_gathered.saturating_add(n);
            self.fetched_batches.push(batch);
        }
    }

    /// Executes `file_tasks` serially one file at a time against `gather_ctx`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on IO, cancellation, or reservation failure.
    async fn gather_serial(
        &mut self,
        gather_ctx: &Phase2GatherContext,
        file_tasks: Vec<Phase2FileTask>,
        file_tasks_vec_bytes: usize,
    ) -> DataFusionResult<()> {
        for task in file_tasks {
            let rank_bytes = task
                .row_ranks
                .capacity()
                .saturating_mul(size_of::<(u64, usize)>());
            let win_idx = task.win_idx;
            let p2_file = &gather_ctx.handles.winning_files[win_idx];
            if !gather_ctx.handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
                gather_ctx.substrate.files_opened.add(1);
            }
            gather_ctx.substrate.scans_built.add(1);
            gather_ctx
                .substrate
                .bytes_read
                .add(file_scanned_bytes(p2_file));
            let Phase2FetchedFile {
                batches: file_batches,
                row_ranks,
                batch_bytes,
                batches_vec_bytes: file_batches_vec_bytes,
            } = gather_ctx
                .fetch_file(
                    win_idx,
                    task.row_ranks,
                    &mut self.phase2_res,
                    self.retained_bytes,
                )
                .await?;
            self.reserve_fetched_spine(
                file_batches.len(),
                batch_bytes.saturating_add(file_batches_vec_bytes),
            )?;
            self.append_file_batches(file_batches, &row_ranks);
            drop(row_ranks);
            self.retained_bytes = self
                .retained_bytes
                .saturating_sub(rank_bytes)
                .saturating_add(batch_bytes);
            self.phase2_res.sync_exact(self.retained_bytes)?;
        }
        self.retained_bytes = self.retained_bytes.saturating_sub(file_tasks_vec_bytes);
        self.phase2_res.sync_exact(self.retained_bytes)?;
        Ok(())
    }

    /// Executes `file_tasks` concurrently across `gather_concurrency` workers,
    /// falling back cleanly to serial execution if concurrent footer
    /// pre-admission hits `ResourcesExhausted`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if parallel gather fails non-retryably or
    /// serial retry fails.
    async fn gather_parallel_or_retry(
        &mut self,
        gather_ctx: Arc<Phase2GatherContext>,
        mut plan: CompactedPhase2Plan,
        gather_concurrency: usize,
        spec: &TopKScanSpec,
        pool: &Arc<dyn MemoryPool>,
        attempt_cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let shared_slots_bytes = plan
            .num_files
            .saturating_mul(size_of::<std::sync::Mutex<Option<Phase2FileTask>>>());
        let worker_res_vec_bytes = gather_concurrency.saturating_mul(size_of::<FusedReservation>());
        self.phase2_res.sync_exact(
            self.retained_bytes
                .saturating_add(shared_slots_bytes)
                .saturating_add(worker_res_vec_bytes),
        )?;
        self.worker_reservations.reserve_exact(gather_concurrency);
        let slots: Vec<std::sync::Mutex<Option<Phase2FileTask>>> =
            std::mem::take(&mut plan.file_tasks)
                .into_iter()
                .map(|t| std::sync::Mutex::new(Some(t)))
                .collect();
        self.retained_bytes = self
            .retained_bytes
            .saturating_sub(plan.file_tasks_vec_bytes)
            .saturating_add(shared_slots_bytes)
            .saturating_add(worker_res_vec_bytes);
        self.phase2_res.sync_exact(self.retained_bytes)?;

        let shared_tasks = Arc::new(slots);
        let p2_cursor = Arc::new(AtomicUsize::new(0));
        let mut p2_join_set = tokio::task::JoinSet::new();
        for _ in 0..gather_concurrency {
            let ctx_w = Arc::clone(&gather_ctx);
            let tasks_w = Arc::clone(&shared_tasks);
            let cursor_w = Arc::clone(&p2_cursor);
            let pool_w = Arc::clone(pool);
            p2_join_set.spawn(async move { ctx_w.run_worker(tasks_w, cursor_w, pool_w).await });
        }

        let gather_result = self.drain_parallel_workers(&mut p2_join_set).await;
        if let Err(err) = gather_result {
            gather_ctx.cancel.cancel();
            abort_and_drain_join_set(&mut p2_join_set).await;
            let can_retry_serial = matches!(
                err,
                DataFusionError::ResourcesExhausted(ref msg)
                    if !msg.contains("lacks exact UncompressedSizeInBytes")
            ) && attempt_cancel.is_none_or(|t| !t.is_cancelled());
            if !can_retry_serial {
                return Err(err);
            }
            drop(shared_tasks);
            return self
                .retry_serial_after_oom(&gather_ctx, plan, spec, pool, attempt_cancel)
                .await;
        }
        drop(shared_tasks);
        drop(plan.requests);
        self.retained_bytes = self
            .retained_bytes
            .saturating_sub(shared_slots_bytes)
            .saturating_sub(plan.requests_bytes);
        self.phase2_res.sync_exact(self.retained_bytes)?;
        Ok(())
    }

    /// Joins all parallel Phase 2 gather workers and folds their fetched
    /// batches and reservations into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if any worker fails, panics, or spine growth fails.
    async fn drain_parallel_workers(
        &mut self,
        p2_join_set: &mut tokio::task::JoinSet<DataFusionResult<Phase2WorkerOutput>>,
    ) -> DataFusionResult<()> {
        while let Some(joined) = p2_join_set.join_next().await {
            let (worker_batches, mut worker_retained_bytes, mut worker_res) =
                joined.map_err(|e| {
                    DataFusionError::Execution(format!(
                        "top-k phase2 gather worker join error: {e}"
                    ))
                })??;
            for (file_batches, row_ranks) in worker_batches {
                let rank_bytes = row_ranks
                    .capacity()
                    .saturating_mul(size_of::<(u64, usize)>());
                let file_batches_vec_bytes = file_batches
                    .capacity()
                    .saturating_mul(size_of::<RecordBatch>());
                self.reserve_fetched_spine(file_batches.len(), 0)?;
                self.append_file_batches(file_batches, &row_ranks);
                drop(row_ranks);
                worker_retained_bytes = worker_retained_bytes
                    .saturating_sub(rank_bytes)
                    .saturating_sub(file_batches_vec_bytes);
                self.retained_bytes = self.retained_bytes.saturating_sub(rank_bytes);
                self.phase2_res.sync_exact(self.retained_bytes)?;
            }
            worker_res.sync_exact(worker_retained_bytes)?;
            self.worker_reservations.push(worker_res);
        }
        Ok(())
    }

    /// Resets parallel gather state and retries all Phase 2 file tasks serially
    /// under a fresh cancellation token after a parallel pre-admission OOM.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if serial pre-admission, IO, or cancellation fails.
    async fn retry_serial_after_oom(
        &mut self,
        parallel_ctx: &Phase2GatherContext,
        plan: CompactedPhase2Plan,
        spec: &TopKScanSpec,
        pool: &Arc<dyn MemoryPool>,
        attempt_cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        self.fetched_batches.clear();
        self.worker_reservations.clear();
        self.total_payload_rows_gathered = 0;
        self.interleave_idx.fill((0, 0));

        let serial_cancel =
            attempt_cancel.map_or_else(CancellationToken::new, CancellationToken::child_token);
        let _serial_cancel_guard = CancelOnDropGuard(serial_cancel.clone());
        crate::vortex_scan::bind_source_attempt_context(
            &spec.phase2_source,
            Some(serial_cancel.clone()),
            Some(Arc::clone(pool)),
        );

        let interleave_bytes = plan.winners_len.saturating_mul(size_of::<(usize, usize)>());
        self.retained_bytes = plan
            .tasks_bytes
            .saturating_add(self.fetched_vec_cap_bytes)
            .saturating_add(interleave_bytes)
            .saturating_add(plan.requests_bytes);
        self.phase2_res.sync_exact(self.retained_bytes)?;
        let serial_tasks = build_phase2_tasks_from_requests(&plan.requests, plan.num_files);
        drop(plan.requests);
        self.retained_bytes = self.retained_bytes.saturating_sub(plan.requests_bytes);
        self.phase2_res.sync_exact(self.retained_bytes)?;

        let serial_ctx = Phase2GatherContext {
            opener: Arc::clone(&parallel_ctx.opener),
            object_store: Arc::clone(&parallel_ctx.object_store),
            vortex_session: parallel_ctx.vortex_session.clone(),
            pool: Arc::clone(pool),
            handles: Arc::clone(&parallel_ctx.handles),
            output_schema: Arc::clone(&parallel_ctx.output_schema),
            phase2_col_remap: parallel_ctx.phase2_col_remap.clone(),
            phase2_varlen_col_names: Arc::clone(&parallel_ctx.phase2_varlen_col_names),
            phase2_selected_rows_metric: parallel_ctx.phase2_selected_rows_metric.clone(),
            direct_index_gather: parallel_ctx.direct_index_gather,
            substrate: parallel_ctx.substrate.clone(),
            cancel: serial_cancel,
        };
        self.gather_serial(&serial_ctx, serial_tasks, plan.file_tasks_vec_bytes)
            .await
    }

    /// Emits final ordered [`RetainedBatches`], taking the zero-copy single-batch
    /// identity fast path when all winners come from one already-ordered batch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if column remapping, interleaving, or memory
    /// reservation fails.
    fn finish(mut self, spec: &TopKScanSpec) -> DataFusionResult<RetainedBatches> {
        let single_identity = self.fetched_batches.len() == 1
            && self.interleave_idx.len() <= TOP_K_DRAIN_BATCH_ROWS
            && self
                .interleave_idx
                .iter()
                .enumerate()
                .all(|(i, &(b, r))| b == 0 && r == i);
        if single_identity {
            let interleaved = self.fetched_batches.pop().expect("single fetched batch");
            drop(self.fetched_batches);
            drop(self.interleave_idx);
            let result = if let Some(remap) = &spec.phase2_col_remap {
                let cols: Vec<ArrayRef> = remap
                    .iter()
                    .map(|&idx| Arc::clone(interleaved.column(idx)))
                    .collect();
                RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
            } else {
                interleaved
            };
            if let Some(mut out_res) = self.worker_reservations.pop() {
                drop(self.worker_reservations);
                drop(self.phase2_res);
                out_res.sync_exact(result.get_array_memory_size())?;
                return Ok(RetainedBatches::single(result, out_res));
            }
            self.phase2_res.sync_exact(result.get_array_memory_size())?;
            return Ok(RetainedBatches::single(result, self.phase2_res));
        }

        interleave_phase2_in_batches(
            self.fetched_batches,
            self.worker_reservations,
            self.interleave_idx,
            spec.phase2_col_remap.as_deref(),
            &spec.output_schema,
            self.retained_bytes,
            self.phase2_res,
        )
    }
}

/// Retained Phase 1 file handles and scheduling reservation transferred to Phase 2.
type Phase2ScheduleHandles = (
    Vec<PartitionedFile>,
    Vec<Option<Arc<vortex::file::VortexFile>>>,
    Arc<Vec<AtomicBool>>,
    usize,
    FusedReservation,
);

/// Shared runtime environment passed into Phase 2 payload materialization.
type Phase2RunEnv<'a> = (
    &'a Arc<dyn object_store::ObjectStore>,
    &'a Arc<dyn MemoryPool>,
    usize,
    Option<&'a CancellationToken>,
    CancellationToken,
);

/// Drop guard clearing execution-scoped [`Phase2AdaptiveLaneSession`] entries
/// when Phase 2 finishes, errors, or cancels so cached raw columns and decoded
/// granules settle immediately instead of lingering on `VortexSession`.
struct Phase2LaneSessionGuard<'a>(&'a vortex::session::VortexSession);

impl Drop for Phase2LaneSessionGuard<'_> {
    fn drop(&mut self) {
        use vortex::session::SessionExt as _;

        if let Some(session) = self.0.get_opt::<Phase2AdaptiveLaneSession>() {
            session.clear();
        }
    }
}

/// Resolved column plan when an eligible predicated single-sort Q23 query
/// routes Phase-2 late materialization through [`crate::vortex_scan::prepared_lanes::late_mat`].
struct Q23PayloadPlan<'a> {
    /// Source column name of the single deferred payload column.
    payload_col: &'a str,
    /// Output schema ordinal receiving the gathered payload column.
    payload_out_idx: usize,
    /// Optional output schema ordinal receiving the Phase-1 sort key column.
    sort_out_idx: Option<usize>,
}

/// Returns `true` when `dt` can be reconstructed from [`vortex::scalar::Scalar`]s
/// via `scalars_to_arrow_array`.
fn is_q23_supported_payload_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Boolean
    )
}

/// Resolves single-deferred-payload Q23 eligibility for `spec`, returning
/// `None` for unpredicated, multi-sort, multi-payload, partitioned, or
/// remapped queries so they stay on `CrossPartPositionalGatherer`.
fn resolve_q23_payload_plan(spec: &TopKScanSpec) -> Option<Q23PayloadPlan<'_>> {
    if spec.phase1_source.predicate().is_none()
        || spec.sort_options.len() != 1
        || spec.direct_emit_map.is_some()
        || !spec.phase2_config.table_partition_cols().is_empty()
        || spec.phase2_col_remap.is_some()
    {
        return None;
    }
    let fields = spec.output_schema.fields();
    match fields.len() {
        1 => is_q23_supported_payload_type(fields[0].data_type()).then_some(Q23PayloadPlan {
            payload_col: fields[0].name().as_str(),
            payload_out_idx: 0,
            sort_out_idx: None,
        }),
        2 => {
            let sort_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
            let sort_out_idx = fields
                .iter()
                .position(|f| f.name() == &spec.leading_col_name && f.data_type() == sort_dt)?;
            let payload_out_idx = 1 - sort_out_idx;
            is_q23_supported_payload_type(fields[payload_out_idx].data_type()).then_some(
                Q23PayloadPlan {
                    payload_col: fields[payload_out_idx].name().as_str(),
                    payload_out_idx,
                    sort_out_idx: Some(sort_out_idx),
                },
            )
        }
        _ => None,
    }
}

/// Opens all winning physical [`vortex::file::VortexFile`] handles and performs
/// footer-based pre-admission BEFORE Q23 payload reading.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, missing `UncompressedSizeInBytes`
/// footer metadata, file open failure, or memory refusal from
/// `VortexTopKScanExec[phase2_fetch]`.
async fn prepare_q23_vortex_files(
    spec: &TopKScanSpec,
    plan: &CompactedPhase2Plan,
    handles: &Arc<Phase2FileHandles>,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    phase2_res: &mut FusedReservation,
    substrate: &TopKSubstrateMetrics,
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<vortex::file::VortexFile>> {
    let vx_session = spec.phase2_source.vortex_session();
    let mut files = Vec::with_capacity(plan.num_files);
    for win_idx in 0..plan.num_files {
        check_cancelled(Some(cancel))?;
        let vxf = if let Some(opened) = &handles.opened_files[win_idx] {
            opened.as_ref().clone()
        } else {
            let fut = crate::vortex_scan::open_session_vortex_file(
                vx_session,
                object_store,
                &handles.winning_files[win_idx],
            );
            let opened = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = fut => res?,
            };
            if !handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
                substrate.files_opened.add(1);
            }
            opened
        };
        files.push(vxf);
    }

    if !spec.phase2_varlen_col_names.is_empty() {
        let mut admitted_est = 0_usize;
        for task in &plan.file_tasks {
            let base_file = &handles.winning_files[task.win_idx];
            let Some(uncompressed) = footer_varlen_uncompressed_bytes(
                files[task.win_idx].footer(),
                &spec.phase2_varlen_col_names,
            ) else {
                return Err(DataFusionError::ResourcesExhausted(format!(
                    "VortexTopKScanExec[phase2_fetch]: refusing Phase-2 payload materialization for {} because footer lacks exact UncompressedSizeInBytes statistics for all projected variable-length/nested columns ({:?})",
                    base_file.object_meta.location, spec.phase2_varlen_col_names
                )));
            };
            let file_bytes = usize::try_from(base_file.object_meta.size).unwrap_or(usize::MAX);
            admitted_est = admitted_est.max(estimate_phase2_payload_bytes(
                &spec.output_schema,
                None,
                task.row_ranks.len(),
                file_bytes,
                Phase2FooterBound::UncompressedBytes(uncompressed),
            ));
        }
        phase2_res.sync_exact(phase2_res.reserved().max(admitted_est))?;
    }
    Ok(files)
}

/// Emits Q23 output columns in `<= TOP_K_DRAIN_BATCH_ROWS` chunks retained by
/// `phase2_res`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if [`RecordBatch`] assembly or exact output
/// memory reservation fails.
fn finish_q23_batches(
    output_schema: &SchemaRef,
    q23: &Q23PayloadPlan<'_>,
    sort_col: Option<ArrayRef>,
    payload_col: ArrayRef,
    mut phase2_res: FusedReservation,
) -> DataFusionResult<RetainedBatches> {
    let total_rows = payload_col.len();
    let cols: Vec<ArrayRef> = match q23.sort_out_idx {
        Some(sort_idx) => {
            let sort_arr = sort_col.ok_or_else(|| {
                DataFusionError::Internal("missing Q23 sort output column".to_owned())
            })?;
            if sort_idx == 0 {
                vec![sort_arr, payload_col]
            } else {
                vec![payload_col, sort_arr]
            }
        }
        None => vec![payload_col],
    };
    let batch_count = total_rows.div_ceil(TOP_K_DRAIN_BATCH_ROWS);
    let mut out_batches = Vec::with_capacity(batch_count);
    let mut total_bytes = 0_usize;
    let mut off = 0_usize;
    while off < total_rows {
        let len = (total_rows - off).min(TOP_K_DRAIN_BATCH_ROWS);
        let sliced: Vec<ArrayRef> = cols.iter().map(|c| c.slice(off, len)).collect();
        let batch = RecordBatch::try_new(Arc::clone(output_schema), sliced)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        total_bytes = total_bytes.saturating_add(batch.get_array_memory_size());
        out_batches.push(batch);
        off = off.saturating_add(len);
    }
    drop(cols);
    phase2_res.sync_exact(total_bytes)?;
    Ok(RetainedBatches::from_parts(out_batches, vec![phase2_res]))
}

/// Executes Q23 single-deferred-payload Phase-2 gather directly through
/// `vortex_scan::prepared_lanes::late_mat::gather_q23_winner_payload`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, admission failure, file I/O,
/// or Arrow batch construction error.
async fn execute_q23_late_mat_gather(
    spec: &TopKScanSpec,
    q23: Q23PayloadPlan<'_>,
    compacted: (CompactedPhase2Plan, Arc<Phase2FileHandles>),
    sort_col: Option<ArrayRef>,
    mut phase2_res: FusedReservation,
    env: Phase2RunEnv<'_>,
    run_metrics: &TopKRunMetrics,
) -> DataFusionResult<RetainedBatches> {
    use crate::vortex_scan::prepared_lanes::late_mat::{
        RowLocator, gather_q23_winner_payload,
    };
    use vortex::array::VortexSessionExecute as _;

    let (plan, handles) = compacted;
    let (object_store, pool, _, _, phase2_cancel) = env;
    let vortex_files = prepare_q23_vortex_files(
        spec,
        &plan,
        &handles,
        object_store,
        &mut phase2_res,
        &run_metrics.substrate,
        &phase2_cancel,
    )
    .await?;

    let mut locators = vec![
        RowLocator {
            part_id: 0,
            row_idx: 0,
        };
        plan.winners_len
    ];
    let mut bytes_read = 0_usize;
    for task in &plan.file_tasks {
        let part_id = u32::try_from(task.win_idx)
            .map_err(|_| DataFusionError::Execution("Q23 file index exceeds u32".to_owned()))?;
        bytes_read =
            bytes_read.saturating_add(file_scanned_bytes(&handles.winning_files[task.win_idx]));
        for &(row_idx, rank_pos) in &task.row_ranks {
            locators[rank_pos] = RowLocator { part_id, row_idx };
        }
    }

    let mut vx_ctx = spec.phase2_source.vortex_session().create_execution_ctx();
    let admitted = gather_q23_winner_payload(
        &vortex_files,
        q23.payload_col,
        &locators,
        Some(pool),
        &phase2_cancel,
        &mut vx_ctx,
    )
    .await
    .map_err(|e| match e {
        DataFusionError::ResourcesExhausted(msg) => {
            DataFusionError::ResourcesExhausted(format!("VortexTopKScanExec[phase2_fetch]: {msg}"))
        }
        other => other,
    })?;
    tracing::trace!(
        payload_reserved_bytes = admitted.reserved_bytes(),
        "VortexTopKScanExec phase2 winner payload gathered"
    );

    run_metrics.substrate.scans_built.add(plan.file_tasks.len());
    run_metrics.substrate.bytes_read.add(bytes_read);
    if let Some(counter) = &run_metrics.phase2_selected_rows {
        counter.add(plan.winners_len);
    }
    if let Some(counter) = &run_metrics.payload_rows {
        counter.add(plan.winners_len);
    }

    let payload_dt = spec.output_schema.field(q23.payload_out_idx).data_type();
    let payload_arr = scalars_to_arrow_array(payload_dt, admitted.as_slice())?;
    drop(admitted);
    drop(vortex_files);
    drop(handles);
    drop(plan);
    drop(locators);

    finish_q23_batches(&spec.output_schema, &q23, sort_col, payload_arr, phase2_res)
}

/// Runs Phase 2 payload materialization over `winners` (`[skip..skip + fetch]`),
/// dropping `all_winners` and `global_res` before sorting and compacting file
/// handles strictly to winning files.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, IO, memory exhaustion, or
/// interleaving failure.
async fn execute_phase2_payload_gather(
    spec: &TopKScanSpec,
    all_winners: Vec<HeapEntry>,
    global_res: FusedReservation,
    schedule_handles: Phase2ScheduleHandles,
    env: Phase2RunEnv<'_>,
    run_metrics: &TopKRunMetrics,
) -> DataFusionResult<RetainedBatches> {
    let (unique_files, opened_files, opened_file_flags, retained_file_handles_bytes, sched_res) =
        schedule_handles;
    let (object_store, pool, target_partitions, attempt_cancel, phase2_cancel) = env;

    check_cancelled(Some(&phase2_cancel))?;
    let winners = &all_winners[spec.skip..];
    let winners_len = winners.len();
    let q23_plan = resolve_q23_payload_plan(spec);
    let q23_sort_col = match q23_plan.as_ref().and_then(|q| q.sort_out_idx) {
        Some(idx) => Some(build_array_from_sort_vals(
            winners,
            0,
            spec.output_schema.field(idx).data_type(),
        )?),
        None => None,
    };

    let mut phase2_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", pool);
    phase2_res.sync_exact(winners_len.saturating_mul(size_of::<(u32, u64, usize)>()))?;
    let requests: Vec<(u32, u64, usize)> = winners
        .iter()
        .enumerate()
        .map(|(rank_pos, entry)| (entry.file_idx, entry.row_idx, rank_pos))
        .collect();
    drop(all_winners);
    drop(global_res);

    let (mut plan, phase2_handles) = compact_phase2_winning_handles(
        requests,
        unique_files,
        opened_files,
        opened_file_flags,
        retained_file_handles_bytes,
        sched_res,
        &mut phase2_res,
    )?;

    if let Some(q23) = q23_plan {
        let env2 = (object_store, pool, target_partitions, attempt_cancel, phase2_cancel);
        let result = execute_q23_late_mat_gather(
            spec,
            q23,
            (plan, phase2_handles),
            q23_sort_col,
            phase2_res,
            env2,
            run_metrics,
        )
        .await?;
        run_metrics.record_v2_settled(result.total_rows());
        return Ok(result);
    }

    let gather_concurrency = target_partitions.min(plan.file_tasks.len()).max(1);
    let active_requests_bytes = if gather_concurrency > 1 {
        plan.requests_bytes
    } else {
        plan.requests = Vec::new();
        0
    };
    let mut accum = Phase2GatherAccumulator::try_new(&plan, active_requests_bytes, phase2_res)?;

    let opener =
        spec.phase2_source
            .create_file_opener(Arc::clone(object_store), &spec.phase2_config, 0)?;
    let _phase2_lane_guard = Phase2LaneSessionGuard(spec.phase2_source.vortex_session());
    let gather_ctx = Arc::new(Phase2GatherContext {
        opener,
        object_store: Arc::clone(object_store),
        vortex_session: spec.phase2_source.vortex_session().clone(),
        pool: Arc::clone(pool),
        handles: phase2_handles,
        output_schema: Arc::clone(&spec.output_schema),
        phase2_col_remap: spec.phase2_col_remap.clone(),
        phase2_varlen_col_names: Arc::clone(&spec.phase2_varlen_col_names),
        phase2_selected_rows_metric: run_metrics.phase2_selected_rows.clone(),
        direct_index_gather: true,
        substrate: run_metrics.substrate.clone(),
        cancel: phase2_cancel,
    });
    if gather_concurrency == 1 {
        accum
            .gather_serial(&gather_ctx, plan.file_tasks, plan.file_tasks_vec_bytes)
            .await?;
    } else {
        accum
            .gather_parallel_or_retry(
                Arc::clone(&gather_ctx),
                plan,
                gather_concurrency,
                spec,
                pool,
                attempt_cancel,
            )
            .await?;
    }
    drop(gather_ctx);

    if let Some(counter) = &run_metrics.payload_rows {
        counter.add(accum.total_payload_rows_gathered);
    }
    let result = accum.finish(spec)?;
    run_metrics.record_v2_settled(result.total_rows());
    Ok(result)
}
