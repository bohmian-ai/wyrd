//! Discovery, parallel completion and retained output for unordered grouped LIMIT.

use super::super::memory::{CancelOnDropGuard, FusedReservation, abort_and_drain_join_set};
use super::super::top_k_scan::view_builder_ool_block_bytes;
use super::super::unordered_limit::record_unordered_limit_locked_groups;
use super::super::work_diagnostics_enabled;
use crate::oracle::profile::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, GENERIC_DECODE_SPANS_METRIC, SCANS_BUILT_METRIC,
    SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::unordered_limit::scan::{AdaptivePilot, VortexBatchStream};
use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Date32Builder, Date64Builder,
    Int8Builder, Int16Builder, Int32Builder, Int64Array, Int64Builder, LargeBinaryBuilder,
    LargeStringBuilder, RecordBatch, StringBuilder, StringViewBuilder, TimestampMicrosecondBuilder,
    TimestampMillisecondBuilder, TimestampNanosecondBuilder, TimestampSecondBuilder, UInt8Builder,
    UInt16Builder, UInt32Builder, UInt64Builder,
};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;

#[cfg(test)]
use super::{AtomicOrdering, AtomicUsize, PhaseBStats};
use super::{
    CANCEL_POLL_ROW_MASK, CompositeKeyVal, EscapeWorkerResult, FusedUnorderedLimitSpec,
    LINEAR_PRIMARY_FILTER_MAX, LockedGroupMatcher, Morsel, MorselScheduler, SharedProbeDictCache,
    TwoPassOutputCol, UnorderedLimitSubstrateMetrics, admit_and_decode_scan_batch,
    arrow_varlen_byte_len, build_phase_b_primary_pushdown, check_cancelled,
    composite_key_owned_bytes, extract_composite_key_val, find_matching_group_in_rb,
    hash_map_backing_bytes, reserve_count_entry, run_parallel_escape_worker, run_phase_b_worker,
};

/// Computes exact total UTF-8/binary payload byte length for group column `pos`.
fn exact_group_varlen_bytes(rows: &[(Vec<CompositeKeyVal>, i64)], pos: usize) -> usize {
    rows.iter()
        .map(|(k, _)| match &k[pos] {
            CompositeKeyVal::Str(s) => s.len(),
            CompositeKeyVal::Bytes(b) => b.len(),
            _ => 0,
        })
        .sum()
}

/// Computes exact out-of-line payload bytes (`len > 12`) for `Utf8View` /
/// `BinaryView` group column `pos`.
fn exact_group_view_out_of_line_bytes(rows: &[(Vec<CompositeKeyVal>, i64)], pos: usize) -> usize {
    rows.iter()
        .map(|(k, _)| match &k[pos] {
            CompositeKeyVal::Str(s) if s.len() > 12 => s.len(),
            CompositeKeyVal::Bytes(b) if b.len() > 12 => b.len(),
            _ => 0,
        })
        .sum()
}

/// Estimates exact per-column Arrow output builder bytes for `rows` before
/// constructing output arrays (including repeated projected group columns,
/// offsets, validity bitmaps, and view buffers).
fn estimate_unordered_limit_output_bytes(
    rows: &[(Vec<CompositeKeyVal>, i64)],
    output_col_map: &[TwoPassOutputCol],
    output_schema: &SchemaRef,
) -> usize {
    let n = rows.len();
    let validity_bytes = n.div_ceil(8);
    let mut total = 0usize;
    for (out_idx, mapping) in output_col_map.iter().enumerate() {
        let col_bytes = match mapping {
            TwoPassOutputCol::CountStar => n.saturating_mul(size_of::<i64>()),
            TwoPassOutputCol::Rider(_) => 0,
            TwoPassOutputCol::GroupCol(pos) => {
                let dt = output_schema.field(out_idx).data_type();
                match dt {
                    DataType::Utf8 | DataType::Binary => {
                        let data_bytes = exact_group_varlen_bytes(rows, *pos);
                        let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                        data_bytes
                            .saturating_add(offsets)
                            .saturating_add(validity_bytes)
                    }
                    DataType::LargeUtf8 | DataType::LargeBinary => {
                        let data_bytes = exact_group_varlen_bytes(rows, *pos);
                        let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                        data_bytes
                            .saturating_add(offsets)
                            .saturating_add(validity_bytes)
                    }
                    DataType::Utf8View | DataType::BinaryView => {
                        let ool = exact_group_view_out_of_line_bytes(rows, *pos);
                        let ool_block = view_builder_ool_block_bytes(ool);
                        n.saturating_mul(16)
                            .saturating_add(ool_block)
                            .saturating_add(validity_bytes)
                    }
                    DataType::Boolean => validity_bytes.saturating_mul(2),
                    other => {
                        let width = other.primitive_width().unwrap_or(8);
                        n.saturating_mul(width).saturating_add(validity_bytes)
                    }
                }
            }
        };
        total = total.saturating_add(col_bytes);
    }
    total
}

/// Emits one output group-key column using exact pre-admitted builder
/// capacities matching [`estimate_unordered_limit_output_bytes`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on mismatched key variant or unsupported type.
fn emit_unordered_key_column(
    dt: &DataType,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    let n = rows.len();
    /// Appends signed integer or temporal `CompositeKeyVal::Int64` keys into a
    /// pre-sized Arrow primitive builder.
    macro_rules! emit_signed {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Int64(v) => b.append_value($conv(*v)),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched signed integer key value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    /// Appends unsigned integer `CompositeKeyVal::UInt64` keys into a
    /// pre-sized Arrow primitive builder.
    macro_rules! emit_unsigned {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::UInt64(v) => b.append_value($conv(*v)),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched unsigned integer key value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Utf8 value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched LargeUtf8 value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let ool_block =
                view_builder_ool_block_bytes(exact_group_view_out_of_line_bytes(rows, pos));
            let mut b = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                StringViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                StringViewBuilder::with_capacity(n)
            };
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Utf8View value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Binary value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched LargeBinary value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let ool_block =
                view_builder_ool_block_bytes(exact_group_view_out_of_line_bytes(rows, pos));
            let mut b = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                BinaryViewBuilder::with_capacity(n)
            };
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched BinaryView value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Bool(v) => b.append_value(*v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Boolean value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int8 => emit_signed!(Int8Builder::with_capacity(n), |v| i8::try_from(v)
            .unwrap_or(0)),
        DataType::Int16 => emit_signed!(Int16Builder::with_capacity(n), |v| i16::try_from(v)
            .unwrap_or(0)),
        DataType::Int32 => emit_signed!(Int32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Int64 => emit_signed!(Int64Builder::with_capacity(n), |v| v),
        DataType::Date32 => emit_signed!(Date32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Date64 => emit_signed!(Date64Builder::with_capacity(n), |v| v),
        DataType::Timestamp(TimeUnit::Second, tz) => emit_signed!(
            TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::Timestamp(TimeUnit::Millisecond, tz) => emit_signed!(
            TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::Timestamp(TimeUnit::Microsecond, tz) => emit_signed!(
            TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => emit_signed!(
            TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::UInt8 => emit_unsigned!(UInt8Builder::with_capacity(n), |v| u8::try_from(v)
            .unwrap_or(0)),
        DataType::UInt16 => emit_unsigned!(UInt16Builder::with_capacity(n), |v| u16::try_from(v)
            .unwrap_or(0)),
        DataType::UInt32 => emit_unsigned!(UInt32Builder::with_capacity(n), |v| u32::try_from(v)
            .unwrap_or(0)),
        DataType::UInt64 => emit_unsigned!(UInt64Builder::with_capacity(n), |v| v),
        other => super::super::two_pass_exec::emit_key_column(other, rows, pos),
    }
}

/// Count-only pilot state, also used to combine completed escape workers.
/// The index and the ordered output own separate copies of each key.
#[derive(Default)]
struct PilotGroups {
    /// Discovery order used for the final result and worker slots.
    keys: Vec<Vec<CompositeKeyVal>>,
    /// Counts aligned one-to-one with the keys.
    counts: Vec<i64>,
    /// Resolves an owned composite key to its stable slot.
    index: HashMap<Vec<CompositeKeyVal>, usize>,
    /// Heap bytes of one copy of the key payloads.
    key_bytes: usize,
}

impl PilotGroups {
    /// Includes both copies until the index is dropped.
    fn retained_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<i64>()))
            .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                self.index.capacity(),
            ))
            .saturating_add(self.key_bytes.saturating_mul(2))
    }

    /// Counts a previously decoded key or admits both copies and every
    /// container replacement before adding a new key. Once K keys are fixed,
    /// only their counts can change.
    ///
    /// # Errors
    /// Refuses the insertion before allocating any uncharged backing.
    fn add(
        &mut self,
        key: Vec<CompositeKeyVal>,
        count: i64,
        limit: usize,
        batch_bytes: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<()> {
        if let Some(&slot) = self.index.get(&key) {
            self.counts[slot] = self.counts[slot].saturating_add(count);
        } else if self.keys.len() < limit {
            let extra = composite_key_owned_bytes(&key, key.capacity());
            let live = self
                .retained_bytes()
                .saturating_add(batch_bytes)
                .saturating_add(extra);
            reservation.sync_exact(live)?;
            reservation.reserve_list(&mut self.keys, 1)?;
            reservation.reserve_list(&mut self.counts, 1)?;
            let live = reservation.reserved();
            reserve_count_entry(&mut self.index, reservation, live)?;
            let required = self
                .retained_bytes()
                .saturating_add(batch_bytes)
                .saturating_add(extra.saturating_mul(2));
            reservation.sync_exact(required)?;
            self.index.insert(key.clone(), self.keys.len());
            self.keys.push(key);
            self.counts.push(count);
            self.key_bytes = self.key_bytes.saturating_add(extra);
        }
        Ok(())
    }
}

/// Scans all selected files in two phases: Phase A locks up to `spec.limit`
/// candidate groups while discovering new keys and counting pilot rows
/// exactly once; if `K` groups lock, Phase B fans out all remaining work across
/// bounded parallel `JoinSet` workers with fixed-key-first prepared-tile
/// rejection. If discovery stalls below `K` groups and
/// remaining work exists, execution transitions cleanly to parallel grouping
/// with exact single-count semantics.
///
/// Admits initial table backing, newly locked candidate keys, and output Arrow
/// buffers against [`FusedReservation`] BEFORE allocation and returns the live
/// reservation so the output stream keeps Arrow buffers charged until drop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, memory
/// exhaustion, or Arrow batch construction failure.
pub(super) async fn execute_unordered_limit(
    spec: Arc<FusedUnorderedLimitSpec>,
    context: Arc<TaskContext>,
    metrics: &ExecutionPlanMetricsSet,
    partition: usize,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    execute_unordered_limit_inner(spec, context, metrics, partition)
        .await
        .map(|(batch, res, _matcher)| (batch, res))
}

/// Test-only return payload carrying Phase B instrumentation counters.
#[cfg(test)]
type PhaseBStatsOut = Option<Arc<PhaseBStats>>;
/// Zero-sized unit return payload in non-test builds.
#[cfg(not(test))]
type PhaseBStatsOut = ();

/// Empty Phase B instrumentation payload for early-exit paths in tests.
#[cfg(test)]
const EMPTY_PHASE_B_STATS: PhaseBStatsOut = None;
/// Empty Phase B instrumentation payload for early-exit paths in non-test builds.
#[cfg(not(test))]
const EMPTY_PHASE_B_STATS: PhaseBStatsOut = ();

/// Internal implementation of [`execute_unordered_limit`] returning Phase B
/// instrumentation stats in tests so unit tests can verify prepared-tile
/// consumption, fixed-key rejection, and simultaneous worker overlap.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, memory
/// exhaustion, or Arrow batch construction failure.
pub(super) async fn execute_unordered_limit_inner(
    spec: Arc<FusedUnorderedLimitSpec>,
    context: Arc<TaskContext>,
    metrics: &ExecutionPlanMetricsSet,
    partition: usize,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>, PhaseBStatsOut)> {
    if spec.limit == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    let substrate = UnorderedLimitSubstrateMetrics {
        files_opened: MetricBuilder::new(metrics).counter(FILES_OPENED_METRIC, partition),
        scans_built: MetricBuilder::new(metrics).counter(SCANS_BUILT_METRIC, partition),
        segments_scanned: MetricBuilder::new(metrics).counter(SEGMENTS_SCANNED_METRIC, partition),
        bytes_read: MetricBuilder::new(metrics).counter(BYTES_READ_METRIC, partition),
    };
    if work_diagnostics_enabled() {
        let _ = MetricBuilder::new(metrics).counter(GENERIC_DECODE_SPANS_METRIC, partition);
    }

    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
    let worker_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let _worker_cancel_guard = CancelOnDropGuard(worker_cancel.clone());

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        Some(worker_cancel.clone()),
        Some(Arc::clone(&pool)),
    );

    let total_files: usize = spec
        .file_scan_config
        .file_groups
        .iter()
        .map(|g| g.files().len())
        .sum();
    if total_files == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    let target_partitions = context.session_config().target_partitions().max(1);
    let seed_bytes = target_partitions.saturating_mul(size_of::<(
        usize,
        Option<VortexBatchStream>,
        Option<Morsel>,
    )>());
    let mut sched_res = FusedReservation::new("FusedUnorderedLimitExec[morsel_schedule]", &pool);
    let scheduler = Arc::new(MorselScheduler::try_new_reserved(
        &spec.file_scan_config,
        target_partitions,
        seed_bytes,
        &mut sched_res,
    )?);
    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let decoded_onpair_cache = context
        .session_config()
        .get_extension::<crate::storage::DecodedOnPairCache>();
    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut reservation = FusedReservation::new("FusedUnorderedLimitExec", &pool);
    let mut groups = PilotGroups::default();
    let mut pilot = AdaptivePilot::new(
        spec.limit,
        &scheduler,
        &spec.vortex_source,
        &spec.file_scan_config,
        &object_store,
        Some(&worker_cancel),
    );
    while let Some(scan_batch) = pilot.next_batch(groups.keys.len()).await? {
        substrate.segments_scanned.add(1);
        let live_pilot_bytes = groups.retained_bytes();
        let Some((rb, batch_bytes)) = admit_and_decode_scan_batch(
            scan_batch,
            &spec.raw_schema,
            &mut ctx,
            &mut reservation,
            live_pilot_bytes,
        )?
        else {
            continue;
        };
        let row_fixed_key_bytes = spec
            .group_scan_cols
            .len()
            .saturating_mul(size_of::<CompositeKeyVal>());

        for row in 0..rb.num_rows() {
            if (row & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(Some(&worker_cancel))?;
            }
            if groups.keys.len() <= LINEAR_PRIMARY_FILTER_MAX {
                if let Some(slot) =
                    find_matching_group_in_rb(&rb, row, &spec.group_scan_cols, &groups.keys)?
                {
                    groups.counts[slot] = groups.counts[slot].saturating_add(1);
                    continue;
                }
                if groups.keys.len() >= spec.limit {
                    continue;
                }
            }

            let row_varlen_bytes: usize = spec
                .group_scan_cols
                .iter()
                .map(|&(scan_col, _)| arrow_varlen_byte_len(rb.column(scan_col).as_ref(), row))
                .sum();
            let live_pilot_bytes = groups.retained_bytes();
            // Pre-admit both fixed slots and owned string/binary payload bytes BEFORE copying,
            // keeping `batch_bytes` continuously charged while `rb` is live.
            reservation.sync(
                live_pilot_bytes
                    .saturating_add(batch_bytes)
                    .saturating_add(row_fixed_key_bytes)
                    .saturating_add(row_varlen_bytes),
            )?;
            let mut key = Vec::with_capacity(spec.group_scan_cols.len());
            for &(scan_col, _) in &spec.group_scan_cols {
                key.push(extract_composite_key_val(
                    rb.column(scan_col).as_ref(),
                    row,
                )?);
            }
            groups.add(key, 1, spec.limit, batch_bytes, &mut reservation)?;
        }
        drop(rb);
        reservation.sync(groups.retained_bytes())?;
    }
    let pilot_morsels_scanned = pilot.files_opened;
    substrate.files_opened.add(pilot_morsels_scanned);
    substrate.scans_built.add(pilot_morsels_scanned);
    substrate.bytes_read.add(pilot.bytes_read);
    let mut pilot_leftover_stream = pilot.into_remainder();

    // Seed remaining work (unread batches of the pilot morsel + remaining morsels).
    let mut seeds: Vec<(usize, Option<VortexBatchStream>, Option<Morsel>)> =
        Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        let initial_stream = if worker_idx == 0 {
            pilot_leftover_stream.take()
        } else {
            None
        };
        let initial_morsel = if initial_stream.is_some() {
            None
        } else {
            scheduler.next_for_worker(worker_idx)
        };
        if initial_stream.is_some() || initial_morsel.is_some() {
            seeds.push((worker_idx, initial_stream, initial_morsel));
        }
    }

    // Pilot escape path: fewer than `spec.limit` groups were discovered
    // before progress stalled and remaining work still exists. Fan out
    // all remaining work across parallel grouping workers and merge counts with
    // exact single-count semantics before truncating to `spec.limit`.
    if groups.keys.len() < spec.limit && !seeds.is_empty() {
        #[cfg(test)]
        let escape_stats = Arc::new(PhaseBStats::default());
        #[cfg(test)]
        {
            if let Some(overlap) = context
                .session_config()
                .get_extension::<super::tests::BatchOverlap>()
            {
                escape_stats.overlap.get_or_init(|| overlap);
            }
            escape_stats
                .pilot_morsels_scanned
                .store(pilot_morsels_scanned, AtomicOrdering::Relaxed);
            escape_stats.pilot_escaped.store(1, AtomicOrdering::Relaxed);
        }

        let mut join_set: JoinSet<EscapeWorkerResult> = JoinSet::new();
        for (worker_idx, initial_stream, initial_morsel) in seeds {
            let scheduler = Arc::clone(&scheduler);
            let spec = Arc::clone(&spec);
            let object_store = Arc::clone(&object_store);
            let pool = Arc::clone(&pool);
            let substrate_w = substrate.clone();
            let cancel = Some(worker_cancel.clone());
            #[cfg(test)]
            let stats_w = Arc::clone(&escape_stats);
            join_set.spawn(run_parallel_escape_worker(
                worker_idx,
                initial_stream,
                initial_morsel,
                scheduler,
                spec,
                object_store,
                pool,
                substrate_w,
                cancel,
                #[cfg(test)]
                stats_w,
            ));
        }

        let merge_res: DataFusionResult<()> = async {
            while let Some(joined) = join_set.join_next().await {
                let (worker_map, mut worker_key_bytes, mut worker_res) =
                    joined.map_err(|e| {
                        DataFusionError::Execution(format!(
                            "FusedUnorderedLimitExec escape worker task failed: {e}"
                        ))
                    })??;
                let worker_backing =
                    hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(worker_map.capacity());
                for (key, cnt) in worker_map {
                    let key_bytes = composite_key_owned_bytes(&key, key.capacity());
                    // Keep the worker charge until ownership has moved or the key was dropped.
                    groups.add(key, cnt, spec.limit, 0, &mut reservation)?;
                    worker_key_bytes = worker_key_bytes.saturating_sub(key_bytes);
                    worker_res.sync_exact(worker_backing.saturating_add(worker_key_bytes))?;
                }
                drop(worker_res);
            }
            Ok(())
        }
        .await;
        if let Err(err) = merge_res {
            worker_cancel.cancel();
            abort_and_drain_join_set(&mut join_set).await;
            return Err(err);
        }

        drop(scheduler);
        drop(sched_res);
        let PilotGroups {
            keys: locked_keys,
            counts: pilot_counts,
            index,
            key_bytes,
        } = groups;
        drop(index);

        let emitted_groups = locked_keys.len();
        if emitted_groups > 0 {
            record_unordered_limit_locked_groups(metrics, partition, emitted_groups);
        }
        if emitted_groups == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
                #[cfg(test)]
                Some(escape_stats),
                #[cfg(not(test))]
                (),
            ));
        }

        let batch = finish_counts(
            &spec,
            locked_keys,
            pilot_counts,
            key_bytes,
            &mut reservation,
        )?;
        #[cfg(test)]
        let out_stats = Some(escape_stats);
        #[cfg(not(test))]
        let out_stats = ();
        return Ok((batch, Some(reservation), out_stats));
    }

    let PilotGroups {
        keys: locked_keys,
        counts: mut pilot_counts,
        index,
        key_bytes: locked_key_heap_bytes,
    } = groups;
    drop(index);

    let locked_groups = locked_keys.len();
    if locked_groups > 0 {
        record_unordered_limit_locked_groups(metrics, partition, locked_groups);
    }
    if locked_groups == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    // Reconcile reservation to ONLY `locked_keys` + `pilot_counts` + matcher
    // structures after dropping the index.
    let table_bytes = locked_keys
        .capacity()
        .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
        .saturating_add(pilot_counts.capacity().saturating_mul(size_of::<i64>()))
        .saturating_add(locked_key_heap_bytes);
    let est_matcher_bytes = LockedGroupMatcher::backing_bytes(&spec.group_scan_cols, locked_groups);
    reservation.sync_exact(table_bytes.saturating_add(est_matcher_bytes))?;

    // Phase B (Parallel completion): fan out all remaining work across
    // `W <= target_partitions.min(available_work)` workers.
    let matcher = Arc::new(LockedGroupMatcher::new(
        spec.group_scan_cols.clone(),
        locked_keys,
    ));
    let (phase_b_source, phase_b_config, pushed_primary_pred) = matcher
        .primary_fixed
        .as_ref()
        .and_then(|filter| build_phase_b_primary_pushdown(&spec, filter, &worker_cancel, &pool))
        .map_or_else(
            || {
                (
                    Arc::clone(&spec.vortex_source),
                    Arc::new(spec.file_scan_config.clone()),
                    false,
                )
            },
            |(vs, fsc)| (vs, Arc::new(fsc), true),
        );
    #[cfg(test)]
    {
        if let Some(overlap) = context
            .session_config()
            .get_extension::<super::tests::BatchOverlap>()
        {
            matcher.stats.overlap.get_or_init(|| overlap);
        }
        matcher
            .stats
            .pilot_morsels_scanned
            .store(pilot_morsels_scanned, AtomicOrdering::Relaxed);
        matcher
            .stats
            .phase_b_predicate_pushed
            .store(usize::from(pushed_primary_pred), AtomicOrdering::Relaxed);
    }
    #[cfg(not(test))]
    let _ = pushed_primary_pred;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(
        &pool,
        decoded_onpair_cache,
        Some(worker_cancel.clone()),
    ));

    let mut join_set: JoinSet<DataFusionResult<(Vec<i64>, FusedReservation)>> = JoinSet::new();
    for (worker_idx, initial_stream, initial_morsel) in seeds {
        let scheduler = Arc::clone(&scheduler);
        let spec = Arc::clone(&spec);
        let phase_b_source = Arc::clone(&phase_b_source);
        let phase_b_config = Arc::clone(&phase_b_config);
        let matcher = Arc::clone(&matcher);
        let object_store = Arc::clone(&object_store);
        let shared_dicts = Arc::clone(&shared_dicts);
        let pool = Arc::clone(&pool);
        let substrate_w = substrate.clone();
        let cancel = Some(worker_cancel.clone());
        join_set.spawn(run_phase_b_worker(
            worker_idx,
            initial_stream,
            initial_morsel,
            scheduler,
            spec,
            phase_b_source,
            phase_b_config,
            matcher,
            object_store,
            shared_dicts,
            pool,
            substrate_w,
            cancel,
        ));
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((worker_counts, _worker_res))) => {
                for (dst, &src) in pilot_counts.iter_mut().zip(&worker_counts) {
                    *dst = dst.saturating_add(src);
                }
            }
            Ok(Err(err)) => {
                worker_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                worker_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedUnorderedLimitExec worker task failed: {join_err}"
                )));
            }
        }
    }

    drop(scheduler);
    drop(sched_res);

    #[cfg(test)]
    let stats_snapshot = Arc::new(PhaseBStats {
        overlap: std::sync::OnceLock::new(),
        prepared_tiles: AtomicUsize::new(
            matcher.stats.prepared_tiles.load(AtomicOrdering::Relaxed),
        ),
        rows_rejected_on_fixed_key: AtomicUsize::new(
            matcher
                .stats
                .rows_rejected_on_fixed_key
                .load(AtomicOrdering::Relaxed),
        ),
        secondary_probes: AtomicUsize::new(
            matcher.stats.secondary_probes.load(AtomicOrdering::Relaxed),
        ),
        secondary_spans_peeled: AtomicUsize::new(
            matcher
                .stats
                .secondary_spans_peeled
                .load(AtomicOrdering::Relaxed),
        ),
        in_flight_workers: AtomicUsize::new(
            matcher
                .stats
                .in_flight_workers
                .load(AtomicOrdering::Relaxed),
        ),
        peak_concurrent_workers: AtomicUsize::new(
            matcher
                .stats
                .peak_concurrent_workers
                .load(AtomicOrdering::Relaxed),
        ),
        pilot_morsels_scanned: AtomicUsize::new(
            matcher
                .stats
                .pilot_morsels_scanned
                .load(AtomicOrdering::Relaxed),
        ),
        pilot_escaped: AtomicUsize::new(0),
        phase_b_predicate_pushed: AtomicUsize::new(
            matcher
                .stats
                .phase_b_predicate_pushed
                .load(AtomicOrdering::Relaxed),
        ),
        phase_b_rows_received: AtomicUsize::new(
            matcher
                .stats
                .phase_b_rows_received
                .load(AtomicOrdering::Relaxed),
        ),
    });

    // All Phase B workers have joined, so refcount is 1: move `locked_keys`
    // out without cloning.
    let owned_locked_keys = Arc::try_unwrap(matcher)
        .map_err(|_| {
            DataFusionError::Internal("completed LIMIT worker retained a matcher".to_owned())
        })?
        .locked_keys;
    let batch = finish_counts(
        &spec,
        owned_locked_keys,
        pilot_counts,
        locked_key_heap_bytes,
        &mut reservation,
    )?;
    #[cfg(test)]
    let out_stats = Some(stats_snapshot);
    #[cfg(not(test))]
    let out_stats = ();
    Ok((batch, Some(reservation), out_stats))
}

/// Moves admitted group keys and counts into output rows, charging the
/// temporary overlap of the old and new vectors before collecting them.
///
/// # Errors
/// Propagates output admission, Arrow construction or mapping errors.
fn finish_counts(
    spec: &FusedUnorderedLimitSpec,
    keys: Vec<Vec<CompositeKeyVal>>,
    counts: Vec<i64>,
    key_bytes: usize,
    reservation: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let input = keys
        .capacity()
        .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
        .saturating_add(counts.capacity().saturating_mul(size_of::<i64>()));
    let packed = keys
        .len()
        .saturating_mul(size_of::<(Vec<CompositeKeyVal>, i64)>())
        .saturating_add(key_bytes);
    reservation.sync_exact(input.saturating_add(packed))?;
    let rows: Vec<_> = keys.into_iter().zip(counts).collect();
    let output =
        estimate_unordered_limit_output_bytes(&rows, &spec.output_col_map, &spec.output_schema)
            .saturating_add(
                spec.output_col_map
                    .len()
                    .saturating_mul(size_of::<ArrayRef>()),
            );
    reservation.sync_exact(packed.saturating_add(output))?;
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        let out_dt = spec.output_schema.field(out_idx).data_type();
        let col: ArrayRef = match mapping {
            TwoPassOutputCol::CountStar => {
                let vals: Vec<i64> = rows.iter().map(|(_, cnt)| *cnt).collect();
                Arc::new(Int64Array::from(vals))
            }
            TwoPassOutputCol::GroupCol(pos) => emit_unordered_key_column(out_dt, &rows, *pos)?,
            TwoPassOutputCol::Rider(_) => {
                return Err(DataFusionError::Internal(
                    "FusedUnorderedLimitExec does not support rider columns".to_owned(),
                ));
            }
        };
        columns.push(col);
    }

    let batch = RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    drop(rows);
    reservation.sync_exact(batch.get_array_memory_size())?;
    Ok(batch)
}
