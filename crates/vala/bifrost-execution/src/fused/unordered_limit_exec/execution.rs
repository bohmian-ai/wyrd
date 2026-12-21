//! Discovery, parallel completion and retained output for unordered grouped LIMIT.

use super::super::memory::{CancelOnDropGuard, FusedReservation, abort_and_drain_join_set};
use super::super::top_k_scan::{elapsed_ns, view_builder_ool_block_bytes};
use super::super::unordered_limit::record_unordered_limit_locked_groups;
use super::super::work_diagnostics_enabled;
use crate::diagnostics::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, GENERIC_DECODE_SPANS_METRIC, SCANS_BUILT_METRIC,
    SEGMENTS_SCANNED_METRIC,
};
use crate::vortex_engine::unordered_limit::scan::{AdaptivePilot, VortexBatchStream};
use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Int64Array, LargeBinaryBuilder,
    LargeStringBuilder, PrimitiveBuilder, RecordBatch, StringBuilder, StringViewBuilder,
};
use arrow::datatypes::{
    ArrowPrimitiveType, DataType, Date32Type, Date64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, SchemaRef, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::object_store::ObjectStore;
use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;

mod zone_walk;

#[cfg(test)]
use super::{AtomicOrdering, AtomicUsize, PhaseBStats};
use super::{
    CANCEL_POLL_ROW_MASK, CompositeKeyVal, EscapeWorkerResult, EscapeWorkerShared,
    FusedUnorderedLimitSpec, LINEAR_PRIMARY_FILTER_MAX, LockedGroupMatcher, Morsel,
    MorselScheduler, PhaseBShared, RunningClaim, SharedProbeDictCache, TwoPassOutputCol,
    UnorderedLimitSubstrateMetrics, admit_and_decode_scan_batch, arrow_varlen_byte_len,
    build_phase_b_primary_pushdown, check_cancelled, composite_key_owned_bytes,
    extract_composite_key_val, find_matching_group_in_rb, hash_map_backing_bytes,
    reserve_count_entry, run_parallel_escape_worker, run_phase_b_worker,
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

/// Appends signed integer or temporal `CompositeKeyVal::Int64` keys into a
/// pre-sized Arrow primitive builder.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a key variant is neither `Int64`
/// nor `Null`.
fn emit_signed_prim<T: ArrowPrimitiveType>(
    mut b: PrimitiveBuilder<T>,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
    conv: impl Fn(i64) -> T::Native,
) -> DataFusionResult<ArrayRef> {
    for (k, _) in rows {
        match &k[pos] {
            CompositeKeyVal::Int64(v) => b.append_value(conv(*v)),
            CompositeKeyVal::Null => b.append_null(),
            other => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched signed integer key value: {other:?}"
                )));
            }
        }
    }
    Ok(Arc::new(b.finish()))
}

/// Appends unsigned integer `CompositeKeyVal::UInt64` keys into a pre-sized
/// Arrow primitive builder.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a key variant is neither `UInt64`
/// nor `Null`.
fn emit_unsigned_prim<T: ArrowPrimitiveType>(
    mut b: PrimitiveBuilder<T>,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
    conv: impl Fn(u64) -> T::Native,
) -> DataFusionResult<ArrayRef> {
    for (k, _) in rows {
        match &k[pos] {
            CompositeKeyVal::UInt64(v) => b.append_value(conv(*v)),
            CompositeKeyVal::Null => b.append_null(),
            other => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched unsigned integer key value: {other:?}"
                )));
            }
        }
    }
    Ok(Arc::new(b.finish()))
}

/// Emits one UTF-8 (`Utf8`, `LargeUtf8`, `Utf8View`) key column with exact
/// pre-admitted capacities.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched key variant.
fn emit_unordered_utf8_column(
    dt: &DataType,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    let n = rows.len();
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
        other => unreachable!("unexpected non-utf8 type {other:?}"),
    }
}

/// Emits one binary (`Binary`, `LargeBinary`, `BinaryView`) key column with
/// exact pre-admitted capacities.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched key variant.
fn emit_unordered_binary_column(
    dt: &DataType,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    let n = rows.len();
    match dt {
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
        other => unreachable!("unexpected non-binary type {other:?}"),
    }
}

/// Emits one signed integer or temporal key column with exact pre-admitted
/// builder capacity.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched key variant.
fn emit_unordered_signed_column(
    dt: &DataType,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    let n = rows.len();
    match dt {
        DataType::Int8 => emit_signed_prim(
            PrimitiveBuilder::<Int8Type>::with_capacity(n),
            rows,
            pos,
            |v| i8::try_from(v).unwrap_or(0),
        ),
        DataType::Int16 => emit_signed_prim(
            PrimitiveBuilder::<Int16Type>::with_capacity(n),
            rows,
            pos,
            |v| i16::try_from(v).unwrap_or(0),
        ),
        DataType::Int32 => emit_signed_prim(
            PrimitiveBuilder::<Int32Type>::with_capacity(n),
            rows,
            pos,
            |v| i32::try_from(v).unwrap_or(0),
        ),
        DataType::Int64 => emit_signed_prim(
            PrimitiveBuilder::<Int64Type>::with_capacity(n),
            rows,
            pos,
            |v| v,
        ),
        DataType::Date32 => emit_signed_prim(
            PrimitiveBuilder::<Date32Type>::with_capacity(n),
            rows,
            pos,
            |v| i32::try_from(v).unwrap_or(0),
        ),
        DataType::Date64 => emit_signed_prim(
            PrimitiveBuilder::<Date64Type>::with_capacity(n),
            rows,
            pos,
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Second, tz) => emit_signed_prim(
            PrimitiveBuilder::<TimestampSecondType>::with_capacity(n).with_timezone_opt(tz.clone()),
            rows,
            pos,
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Millisecond, tz) => emit_signed_prim(
            PrimitiveBuilder::<TimestampMillisecondType>::with_capacity(n)
                .with_timezone_opt(tz.clone()),
            rows,
            pos,
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Microsecond, tz) => emit_signed_prim(
            PrimitiveBuilder::<TimestampMicrosecondType>::with_capacity(n)
                .with_timezone_opt(tz.clone()),
            rows,
            pos,
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => emit_signed_prim(
            PrimitiveBuilder::<TimestampNanosecondType>::with_capacity(n)
                .with_timezone_opt(tz.clone()),
            rows,
            pos,
            |v| v,
        ),
        other => unreachable!("unexpected non-signed type {other:?}"),
    }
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
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            emit_unordered_utf8_column(dt, rows, pos)
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            emit_unordered_binary_column(dt, rows, pos)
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
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => emit_unordered_signed_column(dt, rows, pos),
        DataType::UInt8 => emit_unsigned_prim(
            PrimitiveBuilder::<UInt8Type>::with_capacity(n),
            rows,
            pos,
            |v| u8::try_from(v).unwrap_or(0),
        ),
        DataType::UInt16 => emit_unsigned_prim(
            PrimitiveBuilder::<UInt16Type>::with_capacity(n),
            rows,
            pos,
            |v| u16::try_from(v).unwrap_or(0),
        ),
        DataType::UInt32 => emit_unsigned_prim(
            PrimitiveBuilder::<UInt32Type>::with_capacity(n),
            rows,
            pos,
            |v| u32::try_from(v).unwrap_or(0),
        ),
        DataType::UInt64 => emit_unsigned_prim(
            PrimitiveBuilder::<UInt64Type>::with_capacity(n),
            rows,
            pos,
            |v| v,
        ),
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

/// Seeded initial work for one parallel-escape worker.
type WorkerSeed = (usize, Option<VortexBatchStream>, Option<Morsel>);

/// Seeded initial work for one Phase B worker: the pilot remainder stream
/// and/or a running claim it advances in bounded contiguous spans.
type PhaseBSeed = (usize, Option<VortexBatchStream>, Option<RunningClaim>);

/// Shared execution environment constructed once by
/// [`execute_unordered_limit_inner`] and passed to pilot, escape, and Phase B
/// execution helpers.
struct UnorderedLimitRunEnv<'a> {
    /// Operator specification.
    spec: Arc<FusedUnorderedLimitSpec>,
    /// DataFusion task context.
    context: Arc<TaskContext>,
    /// Execution plan metric set.
    metrics: &'a ExecutionPlanMetricsSet,
    /// Output partition index.
    partition: usize,
    /// Substrate diagnostic metric counters.
    substrate: UnorderedLimitSubstrateMetrics,
    /// Whether work diagnostics are enabled for this execution.
    diag_enabled: bool,
    /// Query memory pool.
    pool: Arc<dyn MemoryPool>,
    /// Shared worker cancellation token (cancelled on drop).
    worker_cancel: CancellationToken,
    /// Stealable morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Reservation retaining scheduler memory until parallel fan-out finishes.
    sched_res: FusedReservation,
    /// Object store backing the selected Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Configured worker parallelism.
    target_partitions: usize,
}

/// Completion route selected at the caller decision in
/// [`execute_unordered_limit_inner`].
enum LimitRoute {
    ZoneWalk,
    PilotEscape,
    LockedPhaseB,
}

impl LimitRoute {
    /// Returns the diagnostic label for this route.
    const fn as_str(&self) -> &'static str {
        match self {
            Self::ZoneWalk => "zone_walk",
            Self::PilotEscape => "pilot_escape",
            Self::LockedPhaseB => "locked_phase_b",
        }
    }
}

/// Phase B worker return payload with optional diagnostic counters.
pub(super) type PhaseBWorkerOut =
    DataFusionResult<(Vec<i64>, FusedReservation, Option<(LimitWork, u64, u64)>)>;

/// Zone-walk output paired with optional aggregated worker counters.
pub(super) type ZoneWalkOut = (
    (RecordBatch, Option<FusedReservation>, PhaseBStatsOut),
    Option<LimitWork>,
);

/// Execution-local saturating counters shared across unordered-limit workers
/// when `work_diagnostics_enabled()` is `true`.
#[derive(Default)]
pub(super) struct LimitWork {
    /// Storage ranges opened.
    pub(super) scans: u64,
    /// Opened ranges returning zero batches.
    pub(super) empty_scans: u64,
    /// Rows delivered in decoded batches.
    pub(super) decoded_rows: u64,
    /// Nanoseconds spent awaiting range opens.
    pub(super) open_ns: u64,
    /// Nanoseconds spent admitting and decoding batches.
    pub(super) decode_ns: u64,
    /// Nanoseconds spent matching and maintaining groups.
    pub(super) consume_ns: u64,
}

impl LimitWork {
    /// Adds `other`'s counters into `self` with saturation.
    fn merge(&mut self, other: Self) {
        self.scans = self.scans.saturating_add(other.scans);
        self.empty_scans = self.empty_scans.saturating_add(other.empty_scans);
        self.decoded_rows = self.decoded_rows.saturating_add(other.decoded_rows);
        self.open_ns = self.open_ns.saturating_add(other.open_ns);
        self.decode_ns = self.decode_ns.saturating_add(other.decode_ns);
        self.consume_ns = self.consume_ns.saturating_add(other.consume_ns);
    }
}

/// Emits one structured diagnostic summary for a completed unordered LIMIT.
fn emit_limit_summary(
    route: LimitRoute,
    w: &LimitWork,
    dispatch: (u64, u64),
    pilot: (u64, u64, u64),
) {
    tracing::info!(
        target: "bifrost_execution::unordered_limit",
        route = route.as_str(),
        scans = w.scans, empty_scans = w.empty_scans, decoded_rows = w.decoded_rows,
        open_ns = w.open_ns, decode_ns = w.decode_ns, consume_ns = w.consume_ns,
        fixed_first_batches = dispatch.0, general_batches = dispatch.1,
        pilot_rows = pilot.0, pilot_decode_ns = pilot.1, pilot_consume_ns = pilot.2,
        "unordered_limit_work"
    );
}

/// Folds one decoded Arrow pilot batch into `groups`, charging the batch and
/// any newly copied keys against `reservation`.
///
/// # Errors
///
/// Propagates cancellation, key extraction, and reservation errors.
fn consume_pilot_record_batch(
    rb: &RecordBatch,
    batch_bytes: usize,
    spec: &FusedUnorderedLimitSpec,
    groups: &mut PilotGroups,
    reservation: &mut FusedReservation,
    worker_cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let row_fixed_key_bytes = spec
        .group_scan_cols
        .len()
        .saturating_mul(size_of::<CompositeKeyVal>());
    for row in 0..rb.num_rows() {
        if (row & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(Some(worker_cancel))?;
        }
        if groups.keys.len() <= LINEAR_PRIMARY_FILTER_MAX {
            if let Some(slot) =
                find_matching_group_in_rb(rb, row, &spec.group_scan_cols, &groups.keys)?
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
        groups.add(key, 1, spec.limit, batch_bytes, reservation)?;
    }
    Ok(())
}

/// Phase A (Pilot): scans pilot batches until `spec.limit` groups lock or
/// discovery stalls, returning the discovered [`PilotGroups`], the unread
/// remainder of the pilot stream, and the pilot morsel count. Unclaimed
/// morsels stay on the scheduler so the chosen completion phase seeds them.
///
/// # Errors
///
/// Propagates cancellation, scan/decode, and memory-pool exhaustion errors.
async fn run_pilot_discovery(
    env: &UnorderedLimitRunEnv<'_>,
    reservation: &mut FusedReservation,
) -> DataFusionResult<(
    PilotGroups,
    Option<VortexBatchStream>,
    usize,
    Option<(u64, u64, u64)>,
)> {
    let vx_session = env.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();
    let mut groups = PilotGroups::default();
    let mut pilot_work = env.diag_enabled.then_some((0_u64, 0_u64, 0_u64));
    let mut pilot = AdaptivePilot::new(
        env.spec.limit,
        &env.scheduler,
        &env.spec.vortex_source,
        &env.spec.file_scan_config,
        &env.object_store,
        Some(&env.worker_cancel),
    );
    while let Some(scan_batch) = pilot.next_batch(groups.keys.len()).await? {
        env.substrate.segments_scanned.add(1);
        let live_pilot_bytes = groups.retained_bytes();
        let d0 = pilot_work.as_ref().map(|_| std::time::Instant::now());
        let Some((rb, batch_bytes)) = admit_and_decode_scan_batch(
            scan_batch,
            &env.spec.raw_schema,
            &mut ctx,
            reservation,
            live_pilot_bytes,
        )?
        else {
            continue;
        };
        let c0 = d0.map(|t| {
            if let Some(p) = pilot_work.as_mut() {
                p.1 = p.1.saturating_add(elapsed_ns(t));
            }
            std::time::Instant::now()
        });
        let rows = if c0.is_some() { rb.num_rows() } else { 0 };
        consume_pilot_record_batch(
            &rb,
            batch_bytes,
            &env.spec,
            &mut groups,
            reservation,
            &env.worker_cancel,
        )?;
        if let (Some(t), Some(p)) = (c0, pilot_work.as_mut()) {
            p.0 = p.0.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
            p.2 = p.2.saturating_add(elapsed_ns(t));
        }
        drop(rb);
        reservation.sync(groups.retained_bytes())?;
    }
    let pilot_morsels_scanned = pilot.files_opened;
    env.substrate.files_opened.add(pilot_morsels_scanned);
    env.substrate.scans_built.add(pilot_morsels_scanned);
    env.substrate.bytes_read.add(pilot.bytes_read);
    Ok((
        groups,
        pilot.into_remainder(),
        pilot_morsels_scanned,
        pilot_work,
    ))
}

/// Seeds parallel-escape workers: worker 0 drains the pilot remainder and
/// every other worker starts on its next scheduler morsel. Idle workers are
/// not seeded.
fn escape_seeds(
    env: &UnorderedLimitRunEnv<'_>,
    mut pilot_leftover: Option<VortexBatchStream>,
) -> Vec<WorkerSeed> {
    let mut seeds = Vec::with_capacity(env.target_partitions);
    for worker_idx in 0..env.target_partitions {
        let initial_stream = if worker_idx == 0 {
            pilot_leftover.take()
        } else {
            None
        };
        let initial_morsel = if initial_stream.is_some() {
            None
        } else {
            env.scheduler.next_for_worker(worker_idx)
        };
        if initial_stream.is_some() || initial_morsel.is_some() {
            seeds.push((worker_idx, initial_stream, initial_morsel));
        }
    }
    seeds
}

/// Seeds Phase B workers after the locked predicate is established: worker 0
/// also drains the pilot remainder, and every worker holds a running claim
/// from [`MorselScheduler::claim_for_worker`] whose unstarted suffix peers may
/// still split. Idle workers are not seeded.
fn phase_b_seeds(
    env: &UnorderedLimitRunEnv<'_>,
    mut pilot_leftover: Option<VortexBatchStream>,
) -> Vec<PhaseBSeed> {
    let mut seeds = Vec::with_capacity(env.target_partitions);
    for worker_idx in 0..env.target_partitions {
        let initial_stream = if worker_idx == 0 {
            pilot_leftover.take()
        } else {
            None
        };
        let claim = MorselScheduler::claim_for_worker(&env.scheduler, worker_idx);
        if initial_stream.is_some() || claim.is_some() {
            seeds.push((worker_idx, initial_stream, claim));
        }
    }
    seeds
}

/// Joins all parallel-escape workers and merges their local count maps into
/// `groups`, keeping each worker's charge live until ownership moves or drops.
///
/// # Errors
///
/// Cancels and drains sibling workers before propagating the first error.
async fn join_and_merge_escape_workers(
    join_set: &mut JoinSet<EscapeWorkerResult>,
    groups: &mut PilotGroups,
    limit: usize,
    reservation: &mut FusedReservation,
    worker_cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let merge_res: DataFusionResult<()> = async {
        while let Some(joined) = join_set.join_next().await {
            let (worker_map, mut worker_key_bytes, mut worker_res) = joined.map_err(|e| {
                DataFusionError::Execution(format!(
                    "FusedUnorderedLimitExec escape worker task failed: {e}"
                ))
            })??;
            let worker_backing =
                hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(worker_map.capacity());
            for (key, cnt) in worker_map {
                let key_bytes = composite_key_owned_bytes(&key, key.capacity());
                groups.add(key, cnt, limit, 0, reservation)?;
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
        abort_and_drain_join_set(join_set).await;
        return Err(err);
    }
    Ok(())
}

/// Pilot escape fan-out: executes remaining work across parallel grouping
/// workers when Phase A stalls below `spec.limit` groups and merges counts
/// with exact single-count semantics before truncating to `spec.limit`.
///
/// # Errors
///
/// Propagates cancellation, worker panic/error, and memory-pool exhaustion.
async fn run_pilot_escape_fanout(
    env: UnorderedLimitRunEnv<'_>,
    mut groups: PilotGroups,
    seeds: Vec<WorkerSeed>,
    pilot_morsels_scanned: usize,
    mut reservation: FusedReservation,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>, PhaseBStatsOut)> {
    #[cfg(test)]
    let escape_stats = {
        let stats = Arc::new(PhaseBStats::default());
        if let Some(overlap) = env
            .context
            .session_config()
            .get_extension::<super::tests::BatchOverlap>()
        {
            stats.overlap.get_or_init(|| overlap);
        }
        stats
            .pilot_morsels_scanned
            .store(pilot_morsels_scanned, AtomicOrdering::Relaxed);
        stats.pilot_escaped.store(1, AtomicOrdering::Relaxed);
        stats
    };
    #[cfg(not(test))]
    let _ = pilot_morsels_scanned;

    let shared = Arc::new(EscapeWorkerShared {
        scheduler: Arc::clone(&env.scheduler),
        spec: Arc::clone(&env.spec),
        object_store: Arc::clone(&env.object_store),
        pool: Arc::clone(&env.pool),
        substrate: env.substrate.clone(),
        attempt_cancel: Some(env.worker_cancel.clone()),
        #[cfg(test)]
        stats: Arc::clone(&escape_stats),
    });
    let mut join_set: JoinSet<EscapeWorkerResult> = JoinSet::new();
    for (worker_idx, initial_stream, initial_morsel) in seeds {
        join_set.spawn(run_parallel_escape_worker(
            worker_idx,
            initial_stream,
            initial_morsel,
            Arc::clone(&shared),
        ));
    }
    drop(shared);

    join_and_merge_escape_workers(
        &mut join_set,
        &mut groups,
        env.spec.limit,
        &mut reservation,
        &env.worker_cancel,
    )
    .await?;

    drop(env.scheduler);
    drop(env.sched_res);
    let PilotGroups {
        keys: locked_keys,
        counts: pilot_counts,
        index,
        key_bytes,
    } = groups;
    drop(index);

    #[cfg(test)]
    let out_stats = Some(escape_stats);
    #[cfg(not(test))]
    let out_stats = ();

    let emitted_groups = locked_keys.len();
    if emitted_groups > 0 {
        record_unordered_limit_locked_groups(env.metrics, env.partition, emitted_groups);
    }
    if emitted_groups == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&env.spec.output_schema)),
            None,
            out_stats,
        ));
    }

    let batch = finish_counts(
        &env.spec,
        locked_keys,
        pilot_counts,
        key_bytes,
        &mut reservation,
    )?;
    Ok((batch, Some(reservation), out_stats))
}

/// Snapshots the test-only [`PhaseBStats`] atomic counters out of `matcher`
/// before `Arc::try_unwrap(matcher)` consumes it.
#[cfg(test)]
fn snapshot_phase_b_stats(matcher: &LockedGroupMatcher) -> Arc<PhaseBStats> {
    Arc::new(PhaseBStats {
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
        phase_b_granules_pruned: AtomicUsize::new(
            matcher
                .stats
                .phase_b_granules_pruned
                .load(AtomicOrdering::Relaxed),
        ),
        phase_b_granules_matched: AtomicUsize::new(
            matcher
                .stats
                .phase_b_granules_matched
                .load(AtomicOrdering::Relaxed),
        ),
        zone_granules_scanned: AtomicUsize::new(0),
    })
}

/// Folds the Phase B source's pre-filter granule pruning metrics into the
/// test-only [`PhaseBStats`] once every worker has joined, so tests observe
/// what the source skipped rather than inferring it from surviving rows.
#[cfg(test)]
fn record_phase_b_granules(stats: &PhaseBStats, source: &vortex_datafusion::VortexSource) {
    use datafusion::datasource::physical_plan::FileSource as _;
    use datafusion::physical_plan::metrics::MetricValue;
    for metric in source.metrics().clone_inner().iter() {
        if let MetricValue::PruningMetrics {
            name,
            pruning_metrics,
        } = metric.value()
        {
            match name.as_ref() {
                "row_groups_pruned_statistics" => {
                    stats
                        .phase_b_granules_pruned
                        .fetch_add(pruning_metrics.pruned(), AtomicOrdering::Relaxed);
                    stats
                        .phase_b_granules_matched
                        .fetch_add(pruning_metrics.matched(), AtomicOrdering::Relaxed);
                }
                "files_ranges_pruned_statistics" | "row_groups_pruned_bloom_filter" => {
                    stats
                        .phase_b_granules_pruned
                        .fetch_add(pruning_metrics.pruned(), AtomicOrdering::Relaxed);
                }
                _ => {}
            }
        }
    }
}

/// Builds the shared immutable [`PhaseBShared`] context for parallel workers.
///
/// The locked primary set is offered to `VortexSource` as `IN (...)` /
/// `IS NULL` so granule pruning skips disjoint ranges inside overlapping
/// files, unless the pool refuses the predicate's charge or the source
/// declines it; the predicate's charge is
/// held in the returned context through Phase B. Either way workers test
/// every surviving row in their prepared integer tiles (a branchless compare
/// for at most [`LINEAR_PRIMARY_FILTER_MAX`] values, else the hashed lookup).
fn build_phase_b_shared(
    env: &UnorderedLimitRunEnv<'_>,
    matcher: &Arc<LockedGroupMatcher>,
    pilot_morsels_scanned: usize,
) -> Arc<PhaseBShared> {
    let (phase_b_source, phase_b_config, pushdown_res) = matcher
        .primary_fixed
        .as_ref()
        .and_then(|filter| {
            build_phase_b_primary_pushdown(&env.spec, filter, &env.worker_cancel, &env.pool)
        })
        .map_or_else(
            || {
                (
                    Arc::clone(&env.spec.vortex_source),
                    Arc::new(env.spec.file_scan_config.clone()),
                    None,
                )
            },
            |(vs, fsc, res)| (vs, Arc::new(fsc), Some(res)),
        );
    let pushed_primary_pred = pushdown_res.is_some();
    #[cfg(test)]
    {
        if let Some(overlap) = env
            .context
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
    let _ = (pilot_morsels_scanned, pushed_primary_pred);

    let decoded_onpair_cache = env
        .context
        .session_config()
        .get_extension::<crate::storage::DecodedOnPairCache>();
    let shared_dicts = Arc::new(SharedProbeDictCache::new(
        &env.pool,
        decoded_onpair_cache,
        Some(env.worker_cancel.clone()),
    ));
    Arc::new(PhaseBShared {
        scheduler: Arc::clone(&env.scheduler),
        spec: Arc::clone(&env.spec),
        phase_b_source,
        phase_b_config,
        _pushdown_res: pushdown_res,
        matcher: Arc::clone(matcher),
        object_store: Arc::clone(&env.object_store),
        shared_dicts,
        pool: Arc::clone(&env.pool),
        substrate: env.substrate.clone(),
        diag_enabled: env.diag_enabled,
        attempt_cancel: Some(env.worker_cancel.clone()),
    })
}

/// Joins all spawned Phase B workers and accumulates their local counts into
/// `pilot_counts`, cancelling and draining sibling workers on any error.
///
/// # Errors
///
/// Propagates the first worker error or task join failure.
async fn join_phase_b_workers(
    join_set: &mut JoinSet<PhaseBWorkerOut>,
    pilot_counts: &mut [i64],
    worker_cancel: &CancellationToken,
) -> DataFusionResult<Option<(LimitWork, u64, u64)>> {
    let mut total: Option<(LimitWork, u64, u64)> = None;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((worker_counts, _worker_res, work))) => {
                for (dst, &src) in pilot_counts.iter_mut().zip(&worker_counts) {
                    *dst = dst.saturating_add(src);
                }
                if let Some((w, fixed, general)) = work {
                    let (tw, tf, tg) = total.get_or_insert_with(Default::default);
                    tw.merge(w);
                    *tf = tf.saturating_add(fixed);
                    *tg = tg.saturating_add(general);
                }
            }
            Ok(Err(err)) => {
                worker_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                worker_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedUnorderedLimitExec worker task failed: {join_err}"
                )));
            }
        }
    }
    Ok(total)
}

/// Phase B (Parallel completion): fans out remaining work over locked groups
/// using fixed-key-first prepared tiles and merges worker counts into the
/// retained output [`RecordBatch`].
///
/// # Errors
///
/// Propagates cancellation, worker panic/error, and memory-pool exhaustion.
async fn run_phase_b_fanout(
    env: UnorderedLimitRunEnv<'_>,
    groups: PilotGroups,
    seeds: Vec<PhaseBSeed>,
    pilot_morsels_scanned: usize,
    mut reservation: FusedReservation,
    pilot_work: Option<(u64, u64, u64)>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>, PhaseBStatsOut)> {
    let PilotGroups {
        keys: locked_keys,
        counts: mut pilot_counts,
        index,
        key_bytes: locked_key_heap_bytes,
    } = groups;
    drop(index);

    let locked_groups = locked_keys.len();
    if locked_groups > 0 {
        record_unordered_limit_locked_groups(env.metrics, env.partition, locked_groups);
    }
    if locked_groups == 0 {
        if let Some(pilot) = pilot_work {
            emit_limit_summary(
                LimitRoute::LockedPhaseB,
                &LimitWork::default(),
                (0, 0),
                pilot,
            );
        }
        return Ok((
            RecordBatch::new_empty(Arc::clone(&env.spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    let table_bytes = locked_keys
        .capacity()
        .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
        .saturating_add(pilot_counts.capacity().saturating_mul(size_of::<i64>()))
        .saturating_add(locked_key_heap_bytes);
    let est_matcher_bytes = LockedGroupMatcher::backing_bytes(
        &env.spec.group_scan_cols,
        locked_groups,
        &env.spec.file_scan_config,
    );
    reservation.sync_exact(table_bytes.saturating_add(est_matcher_bytes))?;

    let matcher = Arc::new(LockedGroupMatcher::new(
        env.spec.group_scan_cols.clone(),
        locked_keys,
        &env.spec.file_scan_config,
    ));
    let shared = build_phase_b_shared(&env, &matcher, pilot_morsels_scanned);
    let mut join_set = JoinSet::new();
    for (worker_idx, initial_stream, initial_claim) in seeds {
        join_set.spawn(run_phase_b_worker(
            worker_idx,
            initial_stream,
            initial_claim,
            Arc::clone(&shared),
        ));
    }
    #[cfg(test)]
    let phase_b_source = Arc::clone(&shared.phase_b_source);
    drop(shared);

    let phase_b_work =
        join_phase_b_workers(&mut join_set, &mut pilot_counts, &env.worker_cancel).await?;
    drop(env.scheduler);
    drop(env.sched_res);

    #[cfg(test)]
    record_phase_b_granules(&matcher.stats, &phase_b_source);
    #[cfg(test)]
    let out_stats = Some(snapshot_phase_b_stats(&matcher));
    #[cfg(not(test))]
    let out_stats = ();

    let owned_locked_keys = Arc::try_unwrap(matcher)
        .map_err(|_| {
            DataFusionError::Internal("completed LIMIT worker retained a matcher".to_owned())
        })?
        .locked_keys;
    let batch = finish_counts(
        &env.spec,
        owned_locked_keys,
        pilot_counts,
        locked_key_heap_bytes,
        &mut reservation,
    )?;
    if let Some(pilot) = pilot_work {
        let (w, fixed, general) = phase_b_work.unwrap_or_default();
        emit_limit_summary(LimitRoute::LockedPhaseB, &w, (fixed, general), pilot);
    }
    Ok((batch, Some(reservation), out_stats))
}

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
    let diag_enabled = work_diagnostics_enabled();
    if diag_enabled {
        let _ = MetricBuilder::new(metrics).counter(GENERIC_DECODE_SPANS_METRIC, partition);
    }

    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::attempt::ExecutionAttempt::cancellation_for_task(&context);
    let worker_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let _worker_cancel_guard = CancelOnDropGuard(worker_cancel.clone());

    crate::vortex_scan::bind_source_attempt_context(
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
    let seed_bytes = target_partitions.saturating_mul(size_of::<WorkerSeed>());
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
    let env = UnorderedLimitRunEnv {
        spec,
        context,
        metrics,
        partition,
        substrate,
        diag_enabled,
        pool: Arc::clone(&pool),
        worker_cancel,
        scheduler,
        sched_res,
        object_store,
        target_partitions,
    };

    if let Some((done, zone_work)) = zone_walk::run_zone_walk(&env).await? {
        if let Some(w) = zone_work {
            emit_limit_summary(LimitRoute::ZoneWalk, &w, (0, 0), (0, 0, 0));
        }
        return Ok(done);
    }
    let mut reservation = FusedReservation::new("FusedUnorderedLimitExec", &pool);
    let (groups, leftover, morsels, pwork) = run_pilot_discovery(&env, &mut reservation).await?;
    if groups.keys.len() < env.spec.limit {
        let seeds = escape_seeds(&env, leftover);
        if seeds.is_empty() {
            return run_phase_b_fanout(env, groups, vec![], morsels, reservation, pwork).await;
        }
        let out = run_pilot_escape_fanout(env, groups, seeds, morsels, reservation).await?;
        if let Some(p) = pwork {
            emit_limit_summary(LimitRoute::PilotEscape, &LimitWork::default(), (0, 0), p);
        }
        return Ok(out);
    }
    let seeds = phase_b_seeds(&env, leftover);
    run_phase_b_fanout(env, groups, seeds, morsels, reservation, pwork).await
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
