//! Record-engine execution of [`super::VortexAggregateExec`]: grouped and
//! scalar aggregates over every [`KeyLayout`] (`Empty`, `FixedU32`,
//! `FixedU64`, `FixedU128`, `SingleString`, `FixedPlusStr`, `Composite`),
//! ingested through `T1` into `BlockStore`, folded by `OwnerFold`, and
//! rendered from the surviving records only.

use std::cmp::Ordering;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use arrow::array::ArrayRef;
use arrow::datatypes::DataType;
use arrow::record_batch::RecordBatch;
use datafusion::common::DataFusionError;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_plan::SendableRecordBatchStream;
use datafusion::physical_plan::metrics::{BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder};
#[cfg(test)]
use datafusion::physical_plan::metrics::{Metric, MetricValue};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::diagnostics::work_diagnostics_enabled;
use crate::engine::owner::{fold_one_round_with_recovery, owner_share};
use crate::engine::region::{
    GroupKeyKind, OWNER_HDR_BYTES, OwnedOutput, OwnerPlan, RUN_DIR_OFF, ResultForm,
};
use crate::engine::resident::{EnginePartitionInput, WorkerPartitions};
use crate::engine::topk::{
    CANCEL_POLL_INTERVAL, CancelFlag, CancelPoll, check_cancel, unpack_u32_pair,
};
use crate::engine::{FoldDesc, MINCODE_NONE, RecordDesc, SlotKind, record_valid};
use crate::fused::distinct_exec::plan::{TextPart, resolved_rep_byte_len, with_resolved_rep_bytes};
use crate::fused::grouped_exec::{
    FrontLightPartTable, MultiKeyFrontLightSpec, run_multi_key_front_light_scan,
};
use crate::resources::memory::{RetainedBatches, TrackedReservation};
use crate::storage::dictionary::key::FingerprintKeys;
use crate::vortex_scan::FrontCodedResolveScratch;

use super::having::matches_all_having;
use super::key_layout::{
    CompositeDictKeySchema, CompositeOutputSlot, FixedKeyCol, FixedKeySchema,
    FixedPlusStrOutputSlot, KeyLayout,
};
use super::output::{OUTPUT_BATCH_ROWS, claim_batch_output_charge};
use super::state::{AccSlot, AggKind, AggregateOutputMode, emit_agg_arrays_cancellable};
use super::{AdmittedAggregate, IngestError, ValidatedFrontLight, VortexAggregateSpec};
use crate::diagnostics::MERGE_NS_METRIC;
use crate::fused::top_k::{BorrowedSortVal, TopKSortCol, TopKSpec};

use super::ingest::{EngineIngestOutput, run_engine_ingest};

/// Arrow type the generic span path casts projected column `proj_col` to:
/// the first aggregate input type over it, else its key column type, else `Utf8`.
pub(super) fn arrow_type_for_proj_col(spec: &VortexAggregateSpec, proj_col: usize) -> DataType {
    /// Type of the fixed key column projected at `proj_col`, if any.
    fn fixed(cols: &[FixedKeyCol], proj_col: usize) -> Option<&DataType> {
        let col = cols.iter().find(|c| c.proj_col == proj_col);
        col.map(|c| &c.data_type)
    }
    let agg_type = spec.aggs.iter().find_map(|agg| match agg {
        _ if agg.proj_col() != Some(proj_col) => None,
        AggKind::Sum { input_type: t, .. }
        | AggKind::Avg { input_type: t, .. }
        | AggKind::Count { input_type: t, .. }
        | AggKind::Min { data_type: t, .. }
        | AggKind::Max { data_type: t, .. } => Some(t),
        _ => None,
    });
    let key_type = match &spec.layout {
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
            fixed(&s.cols, proj_col)
        }
        KeyLayout::FixedPlusStr(s) => fixed(&s.fixed_schema.cols, proj_col)
            .or_else(|| (s.str_col.proj_col == proj_col).then_some(&s.str_col.data_type)),
        KeyLayout::SingleString(s) => (s.proj_col == proj_col).then_some(&s.data_type),
        KeyLayout::Composite(s) => fixed(&s.fixed_schema.cols, proj_col)
            .or_else(|| {
                let col = s.str_cols.iter().find(|c| c.proj_col == proj_col);
                col.map(|c| &c.data_type)
            })
            .or_else(|| s.predicate_type(proj_col)),
        KeyLayout::Empty => None,
    };
    agg_type.or(key_type).cloned().unwrap_or(DataType::Utf8)
}

/// Returns `true` when `dt` stores raw two's-complement or unsigned integer bits directly.
pub(super) const fn is_plain_int_key_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Compiled `oracle/engine/` descriptors for one [`VortexAggregateSpec`].
#[derive(Clone)]
pub(crate) struct EngineAggPlan {
    /// Logical key layout from [`VortexAggregateSpec`].
    pub(crate) layout: KeyLayout,
    /// Process-seeded 128-bit fingerprint keys.
    pub(crate) fp_keys: FingerprintKeys,
    /// Number of `u64` words occupied by packed fixed key columns (and nullable side flag).
    pub(crate) fixed_words: usize,
    /// Bit position inside `record[fixed_words - 1]` storing string nullability
    /// when a `FixedPlusStr` `COUNT(*)` key packs its string-null flag into an
    /// unused high fixed-key bit; `None` keeps an explicit string-null word.
    pub(super) packed_str_null_bit: Option<u8>,
    /// Needed-column projection index of the string key column, when present.
    pub(crate) str_proj_col: Option<usize>,
    /// Slot index holding `SlotKind::MinCode` for the string key representative.
    pub(crate) str_rep_slot_idx: Option<usize>,
    /// Slot indices holding one `SlotKind::MinCode` representative per string
    /// key of a `Composite` layout, in `str_cols` order; empty otherwise.
    pub(crate) composite_rep_slots: Vec<usize>,
    /// Record slot indices aligned with `spec.aggs`.
    pub(crate) agg_slot_indices: Vec<usize>,
    /// Engine accumulator record descriptor.
    pub(crate) record: RecordDesc,
}

impl EngineAggPlan {
    /// Compiles `spec` into validated `oracle/engine/` descriptors.
    ///
    /// `KeyLayout::Composite` keys are the packed fixed words, two fingerprint
    /// words per string key, and one final word whose bit `k` marks string key
    /// `k` as `NULL`; each string key keeps its own representative slot.
    ///
    /// For `KeyLayout::FixedPlusStr` with a single `AggKind::CountStar`, one
    /// or two plain-integer fixed columns, no `single_col_null_side`, no
    /// validity word, and `total_bits` in `1..=63` or `65..=127`, bit `63` of
    /// the last fixed key word carries string nullability so the record drops
    /// the separate string-null word (`5` words narrow, `6` words wide). Exact
    /// `64`-bit and `128`-bit keys retain the explicit string-null word.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if any aggregate slot or layout
    /// configuration cannot be represented in [`RecordDesc`].
    pub(crate) fn try_compile(spec: &VortexAggregateSpec) -> DataFusionResult<Self> {
        let fixed_words = match &spec.layout {
            KeyLayout::Empty | KeyLayout::SingleString(_) => 0,
            KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) => {
                1 + usize::from(s.single_col_null_side)
            }
            KeyLayout::FixedU128(s) => 2 + usize::from(s.single_col_null_side),
            KeyLayout::FixedPlusStr(s) => {
                let base = if s.fixed_schema.total_bits <= 64 {
                    1
                } else {
                    2
                };
                base + usize::from(s.fixed_schema.single_col_null_side)
            }
            KeyLayout::Composite(s) => usize::from(s.fixed_class),
        };
        let composite_strs = match &spec.layout {
            KeyLayout::Composite(s) => s.str_cols.len(),
            _ => 0,
        };
        let str_proj_col = match &spec.layout {
            KeyLayout::SingleString(s) => Some(s.proj_col),
            KeyLayout::FixedPlusStr(s) => Some(s.str_col.proj_col),
            _ => None,
        };

        let mut slots = Vec::with_capacity(
            spec.aggs.len() + usize::from(str_proj_col.is_some()) + composite_strs,
        );
        let mut agg_slot_indices = Vec::with_capacity(spec.aggs.len());
        for agg in &spec.aggs {
            agg_slot_indices.push(slots.len());
            slots.push(map_agg_slot_kind(agg)?);
        }
        let str_rep_slot_idx = str_proj_col.map(|_| {
            let idx = slots.len();
            slots.push(SlotKind::MinCode);
            idx
        });
        let composite_rep_slots: Vec<usize> = (slots.len()..slots.len() + composite_strs).collect();
        slots.extend(std::iter::repeat_n(SlotKind::MinCode, composite_strs));

        let sentinel_slot = matches!(spec.aggs.first(), Some(AggKind::CountStar)).then_some(0);
        // `Count` opens at zero and an unflagged `MinCode` opens at
        // `MINCODE_NONE`, so neither needs a validity word; key NULL-ness
        // lives in the key words. Any other aggregate keeps validity.
        let has_validity = slots
            .iter()
            .any(|s| !matches!(s, SlotKind::Count | SlotKind::MinCode));
        let packed_str_null_bit = match (&spec.layout, spec.aggs.as_slice()) {
            (KeyLayout::FixedPlusStr(s), [AggKind::CountStar])
                if !has_validity
                    && !s.fixed_schema.single_col_null_side
                    && (1..=2).contains(&s.fixed_schema.cols.len())
                    && s.fixed_schema
                        .cols
                        .iter()
                        .all(|c| is_plain_int_key_type(&c.data_type))
                    && matches!(s.fixed_schema.total_bits, 1..=63 | 65..=127)
                    && matches!(slots.as_slice(), [SlotKind::Count, SlotKind::MinCode]) =>
            {
                Some(63)
            }
            _ => None,
        };
        let str_key_words = match (str_proj_col.is_some(), packed_str_null_bit.is_some()) {
            (false, _) if composite_strs > 0 => 2 * composite_strs + 1,
            (false, _) => 0,
            (true, true) => 2,
            (true, false) => 3,
        };
        let key_words = fixed_words + str_key_words;
        let record =
            RecordDesc::try_new(key_words, key_words, &slots, sentinel_slot, has_validity)?;

        Ok(Self {
            layout: spec.layout.clone(),
            fp_keys: FingerprintKeys::process(),
            fixed_words,
            packed_str_null_bit,
            str_proj_col,
            str_rep_slot_idx,
            composite_rep_slots,
            agg_slot_indices,
            record,
        })
    }

    /// Returns the number of dedicated `u64` key words occupied by the string
    /// key (`0` without a string key, `2` packed, `3` explicit null word).
    #[inline]
    #[must_use]
    pub(crate) const fn string_key_words(&self) -> usize {
        self.record.key_words - self.fixed_words
    }

    /// Returns whether `record` encodes a SQL `NULL` string key under this
    /// plan's packed or explicit string-null representation.
    ///
    /// # Panics
    ///
    /// Panics if `record` is shorter than the plan's string-null word offset
    /// or if a packed null bit is set with `fixed_words == 0`.
    #[inline]
    #[must_use]
    pub(crate) fn string_is_null(&self, record: &[u64]) -> bool {
        debug_assert!(self.str_proj_col.is_some());
        match self.packed_str_null_bit {
            Some(bit) => ((record[self.fixed_words - 1] >> bit) & 1) != 0,
            None => record[self.fixed_words + 2] != 0,
        }
    }

    /// Returns whether projected column `proj_col` is a string group key.
    pub(crate) fn is_str_key_col(&self, proj_col: usize) -> bool {
        match &self.layout {
            KeyLayout::Composite(s) => s.str_cols.iter().any(|c| c.proj_col == proj_col),
            _ => self.str_proj_col == Some(proj_col),
        }
    }

    /// Returns whether `record` encodes SQL `NULL` for string key `k` of a
    /// `Composite` layout.
    ///
    /// # Panics
    ///
    /// Panics if `record` is shorter than the plan's key words.
    #[inline]
    #[must_use]
    pub(crate) fn composite_is_null(&self, record: &[u64], k: usize) -> bool {
        (record[self.record.key_words - 1] >> k) & 1 != 0
    }

    /// Returns the record word holding string key `k`'s representative in a
    /// `Composite` layout.
    ///
    /// # Panics
    ///
    /// Panics if `k` is not a string key of the layout.
    #[inline]
    #[must_use]
    pub(crate) fn composite_rep_offset(&self, k: usize) -> usize {
        self.record.slots[self.composite_rep_slots[k]].offset
    }

    /// Returns the bit position inside `record[fixed_words - 1]` carrying
    /// string nullability when packed, or `None` when the layout keeps an
    /// explicit string-null word.
    #[inline]
    #[must_use]
    pub(crate) const fn packed_str_null_bit(&self) -> Option<u8> {
        self.packed_str_null_bit
    }

    /// Computes canonical string fingerprint words (`[0, 0]` for `NULL`,
    /// `fp` verbatim otherwise) and applies a packed null tag bit to
    /// `tag_word` when `packed_bit` is `Some(bit)`.
    ///
    /// Clears the target tag bit before setting it for `is_null`, preserving
    /// every other bit of `tag_word`.
    #[inline]
    #[must_use]
    pub(crate) const fn canonical_string_image(
        tag_word: u64,
        packed_bit: Option<u8>,
        fp: [u64; 2],
        is_null: bool,
    ) -> (u64, u64, u64) {
        let (fp_lo, fp_hi) = if is_null { (0, 0) } else { (fp[0], fp[1]) };
        let tagged = match packed_bit {
            Some(bit) => {
                let tag = 1_u64 << bit;
                (tag_word & !tag) | if is_null { tag } else { 0 }
            }
            None => tag_word,
        };
        (tagged, fp_lo, fp_hi)
    }

    /// Writes the 128-bit string fingerprint and nullability image into
    /// `record` using this plan's compiled layout.
    ///
    /// For packed layouts, clears the tag bit in `record[fixed_words - 1]`
    /// before applying `is_null`, preserving all lower fixed-key bits. For
    /// `NULL`, writes zero fingerprint words; for non-null strings, writes
    /// `fp` verbatim including an all-zero fingerprint.
    ///
    /// # Panics
    ///
    /// Panics if `record` is shorter than `fixed_words + string_key_words()`
    /// or if a packed null bit is set with `fixed_words == 0`.
    #[inline]
    pub(crate) fn write_string_image(&self, record: &mut [u64], fp: [u64; 2], is_null: bool) {
        debug_assert!(self.str_proj_col.is_some());
        if let Some(bit) = self.packed_str_null_bit {
            let (tagged, fp_lo, fp_hi) =
                Self::canonical_string_image(record[self.fixed_words - 1], Some(bit), fp, is_null);
            record[self.fixed_words - 1] = tagged;
            record[self.fixed_words] = fp_lo;
            record[self.fixed_words + 1] = fp_hi;
        } else {
            let (_, fp_lo, fp_hi) = Self::canonical_string_image(0, None, fp, is_null);
            record[self.fixed_words] = fp_lo;
            record[self.fixed_words + 1] = fp_hi;
            record[self.fixed_words + 2] = u64::from(is_null);
        }
    }

    /// Returns the `FixedKeySchema` when this layout includes fixed keys.
    pub(crate) fn fixed_schema(&self) -> Option<&FixedKeySchema> {
        match &self.layout {
            KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => Some(s),
            KeyLayout::FixedPlusStr(s) => Some(&s.fixed_schema),
            KeyLayout::Composite(s) => (s.fixed_class > 0).then_some(&s.fixed_schema),
            KeyLayout::Empty | KeyLayout::SingleString(_) => None,
        }
    }
}

/// Maps one [`AggKind`] to its engine [`SlotKind`].
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `agg` uses an unsupported `SUM` output
/// type or `MinBytes`/`MaxBytes`.
fn map_agg_slot_kind(agg: &AggKind) -> DataFusionResult<SlotKind> {
    match agg {
        AggKind::CountStar | AggKind::Count { .. } => Ok(SlotKind::Count),
        AggKind::Sum { output_type, .. } => match output_type {
            DataType::Int64 => Ok(SlotKind::SumI64),
            DataType::UInt64 => Ok(SlotKind::SumU64),
            DataType::Float32 | DataType::Float64 => Ok(SlotKind::SumF64),
            other => Err(DataFusionError::Plan(format!(
                "unsupported SUM output type {other:?} on engine_exec"
            ))),
        },
        AggKind::Avg { .. } => Ok(SlotKind::AvgF64),
        AggKind::Min { data_type, .. } => match data_type {
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(SlotKind::MinU64)
            }
            DataType::Float32 | DataType::Float64 => Ok(SlotKind::MinF64),
            _ => Ok(SlotKind::MinI64),
        },
        AggKind::Max { data_type, .. } => match data_type {
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(SlotKind::MaxU64)
            }
            DataType::Float32 | DataType::Float64 => Ok(SlotKind::MaxF64),
            _ => Ok(SlotKind::MaxI64),
        },
        AggKind::MinBytes { .. } => Ok(SlotKind::MinBytes),
        AggKind::MaxBytes { .. } => Ok(SlotKind::MaxBytes),
    }
}

/// Phase-1 multi-key [`FrontLight`] ingest output retained across partitions.
pub(super) struct MultiKeyEngineIngestOutput {
    desc: RecordDesc,
    agg_slot_indices: Vec<usize>,
    rep_slots: Vec<usize>,
    stores: Vec<WorkerPartitions>,
    parts_table: FrontLightPartTable,
    num_parts: usize,
    groups_est: u64,
}

/// Phase-1 engine ingest payload supporting both standard layouts and multi-key [`FrontLight`].
pub(super) enum EngineIngestKind {
    Standard(Arc<EngineIngestOutput>),
    MultiKey(Arc<MultiKeyEngineIngestOutput>),
}

impl Clone for EngineIngestKind {
    fn clone(&self) -> Self {
        match self {
            Self::Standard(inner) => Self::Standard(Arc::clone(inner)),
            Self::MultiKey(inner) => Self::MultiKey(Arc::clone(inner)),
        }
    }
}

/// Shared Phase-1 engine ingest cell type cleared once all partitions retire.
pub(super) type SharedEngineIngest =
    Arc<OnceCell<std::sync::Mutex<Result<EngineIngestKind, IngestError>>>>;

/// Shared per-operator execution state bundled for [`execute_plan`].
pub(super) struct EngineExecState {
    pub(super) spec: Arc<VortexAggregateSpec>,
    pub(super) admitted: Arc<AdmittedAggregate>,
    pub(super) ingest_cell: SharedEngineIngest,
    pub(super) metrics: ExecutionPlanMetricsSet,
    pub(super) aborted: Arc<AtomicBool>,
    pub(super) abort_error: Arc<OnceLock<IngestError>>,
    pub(super) remaining: Arc<std::sync::atomic::AtomicUsize>,
}

/// Releases unstarted sibling state and cancels on premature stream drop.
struct EngineStreamGuard {
    ingest_cell: SharedEngineIngest,
    abort_error: Arc<OnceLock<IngestError>>,
    remaining: Arc<std::sync::atomic::AtomicUsize>,
    aborted: Arc<AtomicBool>,
    cancel: CancellationToken,
    completed: bool,
}

/// Publishes the first terminal [`IngestError`] for an attempt, cancels
/// remaining work, and removes any shared success payload from `ingest_cell`
/// immediately so unpolled siblings release shared backing before they drop
/// while active consumers retain their own `Arc` clones until unwinding.
///
/// The removed payload is dropped outside the mutex critical section.
pub(crate) fn publish_terminal_failure(
    aborted: &AtomicBool,
    abort_error: &OnceLock<IngestError>,
    ingest_cell: &SharedEngineIngest,
    cancel: &CancellationToken,
    err: IngestError,
) -> IngestError {
    let _ = abort_error.set(err);
    aborted.store(true, std::sync::atomic::Ordering::Release);
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    cancel.cancel();
    let preserved = abort_error
        .get()
        .cloned()
        .unwrap_or_else(|| IngestError::Execution("VortexAggregateExec aborted".to_owned()));
    let evicted = ingest_cell.get().map(|cell| {
        let mut guard = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(&mut *guard, Err(preserved.clone()))
    });
    // Drop the evicted `Ok(EngineIngestKind)` outside the mutex lock.
    drop(evicted);
    preserved
}

impl Drop for EngineStreamGuard {
    fn drop(&mut self) {
        if !self.completed {
            let err = self
                .abort_error
                .get()
                .cloned()
                .unwrap_or_else(|| IngestError::Execution("query cancelled".to_owned()));
            let _ = publish_terminal_failure(
                &self.aborted,
                &self.abort_error,
                &self.ingest_cell,
                &self.cancel,
                err,
            );
        }
        if self
            .remaining
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
            && let Some(cell) = self.ingest_cell.get()
        {
            let err =
                self.abort_error.get().cloned().unwrap_or_else(|| {
                    IngestError::Execution("output already consumed".to_owned())
                });
            let evicted = {
                let mut guard = cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::replace(&mut *guard, Err(err))
            };
            drop(evicted);
        }
    }
}

/// Runs Phase-1 standard or multi-key engine ingest once per operator execution.
///
/// If a sibling failed or aborted concurrently while ingestion was finishing,
/// the produced payload is dropped immediately and the originating error is
/// returned so a failed attempt can never be resurrected.
///
/// # Errors
///
/// Returns [`IngestError`] on cancellation, memory exhaustion, or Phase-1
/// scan/ingest failure.
async fn run_phase_one_ingest(
    state: &EngineExecState,
    context: &Arc<TaskContext>,
    cancel: &CancellationToken,
) -> Result<EngineIngestKind, IngestError> {
    let to_ingest_err = |e: DataFusionError| {
        let err = IngestError::from_df(e);
        publish_terminal_failure(
            &state.aborted,
            &state.abort_error,
            &state.ingest_cell,
            cancel,
            err,
        )
    };
    let result = match state.admitted.as_ref() {
        AdmittedAggregate::FrontLight(fl) => run_multi_key_ingest(&state.spec, fl, context, cancel)
            .await
            .map(EngineIngestKind::MultiKey)
            .map_err(to_ingest_err),
        AdmittedAggregate::Records(plan) => {
            let needs_byte_extrema = state
                .spec
                .aggs
                .iter()
                .any(|a| matches!(a, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }));
            let run_plan = if needs_byte_extrema {
                let reg =
                    crate::engine::byte_extrema::ByteExtremaRegistry::new(context.memory_pool());
                #[cfg(test)]
                state.metrics.register(Arc::new(Metric::new(
                    MetricValue::Count {
                        name: "byte_extrema_dict_reads".into(),
                        count: reg.dict_reads().clone(),
                    },
                    None,
                )));
                let mut cloned = (**plan).clone();
                cloned.record = cloned.record.with_byte_extrema(reg);
                Arc::new(cloned)
            } else {
                Arc::clone(plan)
            };
            run_engine_ingest(
                &state.spec,
                &run_plan,
                context,
                &state.metrics,
                &state.aborted,
                cancel,
            )
            .await
            .map(|out| {
                if let Some(reg) = run_plan.record.byte_extrema.as_deref() {
                    reg.seal();
                }
                EngineIngestKind::Standard(out)
            })
            .map_err(to_ingest_err)
        }
    };
    result.and_then(|payload| publish_ingest(&state.aborted, &state.abort_error, payload))
}

/// Admits a finished ingest `payload` for publication, or drops it and returns
/// the originating error when a sibling already failed the attempt.
///
/// # Errors
///
/// Returns the attempt's originating [`IngestError`] once `aborted` is set.
pub(crate) fn publish_ingest<T>(
    aborted: &AtomicBool,
    abort_error: &OnceLock<IngestError>,
    payload: T,
) -> Result<T, IngestError> {
    if !aborted.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(payload);
    }
    drop(payload);
    Err(abort_error
        .get()
        .cloned()
        .unwrap_or_else(|| IngestError::Execution("VortexAggregateExec aborted".to_owned())))
}

/// Executes one partition of [`super::VortexAggregateExec`] onto `oracle/engine/`.
pub(super) fn execute_plan(
    state: EngineExecState,
    partition: usize,
    context: Arc<TaskContext>,
) -> SendableRecordBatchStream {
    let out_schema = Arc::clone(&state.spec.output_schema);
    let baseline = BaselineMetrics::new(&state.metrics, partition);
    let merge_ns = work_diagnostics_enabled()
        .then(|| MetricBuilder::new(&state.metrics).counter(MERGE_NS_METRIC, partition));
    let grant_cancel = crate::attempt::ExecutionAttempt::cancellation_for_task(&context);
    let attempt_cancel = crate::vortex_scan::source_attempt_cancel(&state.spec.vortex_source);
    let cancel = match (&grant_cancel, &attempt_cancel) {
        (Some(g), _) if g.is_cancelled() => g.child_token(),
        (_, Some(a)) if a.is_cancelled() => a.child_token(),
        (Some(g), _) => g.child_token(),
        (None, Some(a)) => a.child_token(),
        (None, None) => CancellationToken::new(),
    };
    let mut guard = EngineStreamGuard {
        ingest_cell: Arc::clone(&state.ingest_cell),
        abort_error: Arc::clone(&state.abort_error),
        remaining: Arc::clone(&state.remaining),
        aborted: Arc::clone(&state.aborted),
        cancel: cancel.clone(),
        completed: false,
    };

    let stream = async_stream::try_stream! {
        let timer = baseline.elapsed_compute().timer();
        let cell = state
            .ingest_cell
            .get_or_init(|| async {
                std::sync::Mutex::new(run_phase_one_ingest(&state, &context, &cancel).await)
            })
            .await;
        let ingest = {
            let guard_res = cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*guard_res {
                Ok(out) => Ok(out.clone()),
                Err(err) => Err(state.abort_error.get().cloned().unwrap_or_else(|| err.clone()).into_df()),
            }
        }?;
        if state.aborted.load(std::sync::atomic::Ordering::Acquire) {
            let err = state
                .abort_error
                .get()
                .cloned()
                .unwrap_or_else(|| IngestError::Execution("VortexAggregateExec aborted".to_owned()));
            Err(err.into_df())?;
        }
        let merge_start = merge_ns.as_ref().map(|_| std::time::Instant::now());
        let merge_res = match &ingest {
            EngineIngestKind::Standard(std_out) => execute_partition_merge(&state.spec, std_out, partition, context.memory_pool(), &cancel),
            EngineIngestKind::MultiKey(mk_out) => execute_multi_key_partition_merge(&state.spec, mk_out, partition, context.memory_pool(), &cancel),
        };
        let mut batches = match merge_res {
            Ok(b) => b,
            Err(e) => {
                drop(ingest);
                let preserved = publish_terminal_failure(
                    &state.aborted,
                    &state.abort_error,
                    &state.ingest_cell,
                    &cancel,
                    IngestError::from_df(e),
                );
                Err(preserved.into_df())?;
                unreachable!();
            }
        };
        if let (Some(t0), Some(counter)) = (merge_start, &merge_ns) {
            counter.add(usize::try_from(t0.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }
        baseline.output_rows().add(batches.total_rows());
        timer.done();
        drop(ingest);
        while let Some(batch) = batches.pop_next() {
            yield batch;
        }
        guard.completed = true;
        drop(guard);
    };
    Box::pin(RecordBatchStreamAdapter::new(out_schema, stream))
}

/// Runs Phase-1 multi-key [`FrontLight`] + `T1` ingestion for [`VortexAggregateSpec`].
///
/// # Errors
///
/// Returns [`DataFusionError`] if the object store lookup fails, or multi-key
/// scanning fails or is cancelled.
async fn run_multi_key_ingest(
    spec: &VortexAggregateSpec,
    fl: &ValidatedFrontLight,
    context: &Arc<TaskContext>,
    cancel: &CancellationToken,
) -> DataFusionResult<Arc<MultiKeyEngineIngestOutput>> {
    let mk_spec = MultiKeyFrontLightSpec {
        file_scan_config: spec.file_scan_config.clone(),
        vortex_source: Arc::clone(&spec.vortex_source),
        key_scan_cols: fl.key_scan_cols.clone(),
        key_fields: fl.key_fields.clone(),
        agg_key_indices: fl.agg_key_indices.clone(),
    };
    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let target_partitions = context.session_config().target_partitions().max(1);
    let Some(out) = run_multi_key_front_light_scan(
        &mk_spec,
        &object_store,
        target_partitions,
        cancel,
        context.memory_pool(),
    )
    .await?
    else {
        return Ok(Arc::new(MultiKeyEngineIngestOutput {
            desc: RecordDesc::try_new(
                fl.key_scan_cols.len() * 2 + 1,
                fl.key_scan_cols.len() * 2 + 1,
                &[SlotKind::Count],
                Some(0),
                true,
            )?,
            agg_slot_indices: vec![0; spec.aggs.len()],
            rep_slots: Vec::new(),
            stores: Vec::new(),
            parts_table: FrontLightPartTable::empty(),
            num_parts: 64,
            groups_est: 64,
        }));
    };
    Ok(Arc::new(MultiKeyEngineIngestOutput {
        desc: out.desc,
        agg_slot_indices: out.agg_slot_indices,
        rep_slots: out.rep_slots,
        stores: out.stores,
        parts_table: out.parts_table,
        num_parts: 64,
        groups_est: out.groups_est,
    }))
}

/// Folds multi-key [`FrontLight`] partition stores for `partition` using [`OwnerFold`]
/// and emits pre-admitted Arrow [`RetainedBatches`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, pool exhaustion, owner fold
/// failure, or output emission error.
fn execute_multi_key_partition_merge(
    spec: &VortexAggregateSpec,
    ingest: &MultiKeyEngineIngestOutput,
    partition: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<RetainedBatches> {
    check_cancel(cancel)?;
    let out_parts = spec.output_partitions.max(1);
    let parts: Vec<u32> = (0..ingest.num_parts)
        .filter(|p| p % out_parts == partition)
        .map(|p| u32::try_from(p).unwrap_or(0))
        .collect();
    if parts.is_empty() || ingest.stores.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    let cancel_flag = CancelFlag::new(cancel.clone());
    let input = EnginePartitionInput::new(&ingest.stores, &ingest.desc, &cancel_flag);
    let part_records: usize = parts
        .iter()
        .map(|&p| crate::engine::owner::PartitionInput::estimated_records(&input, p))
        .sum();
    if part_records == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    let form = choose_result_form(spec, &ingest.agg_slot_indices, part_records);
    let est_groups = (u64::try_from(part_records).unwrap_or(u64::MAX) / 4)
        .max(owner_share(
            ingest.groups_est,
            u32::try_from(ingest.num_parts).unwrap_or(1).max(1),
        ))
        .max(16);
    let per_owner_groups = usize::try_from(owner_share(est_groups, 1))
        .unwrap_or(16)
        .max(16);
    let owner_plan = OwnerPlan {
        fold: FoldDesc::ordinary(ingest.desc.clone()),
        group_key: GroupKeyKind::Bytes,
        groups: per_owner_groups,
        rows: Some(u64::try_from(part_records).unwrap_or(u64::MAX)),
        pbits: 6,
        result: form,
        dense: None,
        owners: out_parts,
        table_cap_override: None,
        key_cmp: Some(crate::engine::topk::KeyTieCmp::uniform(
            crate::engine::topk::KeyWordOrder::Fingerprint128,
            Some(ingest.desc.key_words - 1),
        )),
    };
    let KeyLayout::Composite(comp) = &spec.layout else {
        return Err(DataFusionError::Internal(
            "missing Composite layout".to_owned(),
        ));
    };
    let decode = KeyDecodeSource::MultiKey {
        comp,
        parts_table: &ingest.parts_table,
        rep_slots: &ingest.rep_slots,
    };
    let ctx = PartitionEmitSpec {
        spec,
        desc: &ingest.desc,
        agg_slot_indices: &ingest.agg_slot_indices,
        form,
        pool,
        cancel,
    };
    fold_and_emit_with_recovery(
        "VortexAggregateExec[multi_owner]",
        &owner_plan,
        &input,
        &parts,
        &ctx,
        &decode,
    )
}

/// Folds Phase-1 partition stores for `partition` using [`OwnerFold`] and emits
/// bounded output [`RetainedBatches`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, pool exhaustion, owner fold
/// failure, or output emission error.
fn execute_partition_merge(
    spec: &VortexAggregateSpec,
    ingest: &EngineIngestOutput,
    partition: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<RetainedBatches> {
    check_cancel(cancel)?;
    let out_parts = spec.output_partitions.max(1);
    let parts: Vec<u32> = (0..ingest.num_parts)
        .filter(|p| p % out_parts == partition)
        .map(|p| u32::try_from(p).unwrap_or(0))
        .collect();
    if parts.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    let cancel_flag = CancelFlag::new(cancel.clone());
    let input = EnginePartitionInput::new(&ingest.stores, &ingest.plan.record, &cancel_flag);
    let part_records: usize = parts
        .iter()
        .map(|&p| crate::engine::owner::PartitionInput::estimated_records(&input, p))
        .sum();
    if part_records == 0 {
        if matches!(spec.layout, KeyLayout::Empty) && partition == 0 {
            return emit_empty_global_row(spec, pool, cancel);
        }
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    let form = choose_result_form(spec, &ingest.plan.agg_slot_indices, part_records);
    let pbits = u8::try_from(ingest.num_parts.trailing_zeros()).unwrap_or(3);
    let est_groups = (u64::try_from(part_records).unwrap_or(u64::MAX) / 4).max(16);
    let per_owner_groups = usize::try_from(owner_share(est_groups, 1))
        .unwrap_or(16)
        .max(16);
    let owner_plan = OwnerPlan {
        fold: FoldDesc::ordinary(ingest.plan.record.clone()),
        group_key: GroupKeyKind::UnsignedInt,
        groups: if matches!(spec.layout, KeyLayout::Empty) {
            1
        } else {
            per_owner_groups
        },
        rows: Some(u64::try_from(part_records).unwrap_or(u64::MAX)),
        pbits,
        result: form,
        dense: None,
        owners: out_parts,
        table_cap_override: None,
        key_cmp: None,
    };

    let decode = KeyDecodeSource::Standard {
        plan: &ingest.plan,
        worker_parts: &ingest.worker_parts,
    };
    let ctx = PartitionEmitSpec {
        spec,
        desc: &ingest.plan.record,
        agg_slot_indices: &ingest.plan.agg_slot_indices,
        form,
        pool,
        cancel,
    };
    fold_and_emit_with_recovery(
        "VortexAggregateExec[owner]",
        &owner_plan,
        &input,
        &parts,
        &ctx,
        &decode,
    )
}

/// Shared emission metadata passed into [`fold_and_emit_with_recovery`].
struct PartitionEmitSpec<'a> {
    spec: &'a VortexAggregateSpec,
    desc: &'a RecordDesc,
    agg_slot_indices: &'a [usize],
    form: ResultForm,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: &'a CancellationToken,
}

/// Folds `parts` through [`fold_one_round_with_recovery`] and emits bounded
/// Arrow output batches, dropping each `OwnedOutput` before folding the next.
fn fold_and_emit_with_recovery(
    label: &'static str,
    owner_plan: &OwnerPlan,
    input: &impl crate::engine::owner::PartitionInput,
    parts: &[u32],
    emit: &PartitionEmitSpec<'_>,
    decode: &KeyDecodeSource<'_>,
) -> DataFusionResult<RetainedBatches> {
    let mut all_batches: Vec<RecordBatch> = Vec::new();
    let mut all_res: Vec<TrackedReservation> = Vec::new();
    let mut fold_batches = 0_usize;

    fold_one_round_with_recovery(
        label,
        owner_plan,
        input,
        parts,
        emit.pool,
        emit.cancel,
        |owned_out| {
            let (batches, meta_res) = emit_owned_output_batches_raw(
                OutputEmitCtx {
                    spec: emit.spec,
                    desc: emit.desc,
                    agg_slot_indices: emit.agg_slot_indices,
                    owned_out: &owned_out,
                    form: emit.form,
                    pool: emit.pool,
                    cancel: emit.cancel,
                },
                decode,
            )?;
            drop(owned_out);
            fold_batches += 1;
            for b in batches {
                if b.num_rows() > 0 {
                    all_batches.push(b);
                }
            }
            if meta_res.reserved() > 0 {
                all_res.push(meta_res);
            }
            Ok(())
        },
    )?;

    if all_batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&emit.spec.output_schema)));
    }
    if fold_batches > 1
        && let Some(tk) = &emit.spec.top_k
    {
        return merge_split_topk_batches(all_batches, all_res, emit.spec, tk, emit.pool);
    }
    Ok(RetainedBatches::from_parts(all_batches, all_res))
}

/// Concatenates, sorts, and truncates split Top-K batches to `<= tk.limit`.
fn merge_split_topk_batches(
    batches: Vec<RecordBatch>,
    res: Vec<TrackedReservation>,
    spec: &VortexAggregateSpec,
    tk: &TopKSpec,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    use arrow::compute::{SortColumn, SortOptions, concat_batches, lexsort_to_indices, take};

    if tk.limit == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    let combined = concat_batches(&spec.output_schema, &batches)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    drop(batches);
    drop(res);
    if combined.num_rows() == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    let sort_cols: Vec<SortColumn> = tk
        .sort_cols
        .iter()
        .map(|c| SortColumn {
            values: Arc::clone(combined.column(c.output_col)),
            options: Some(SortOptions {
                descending: c.descending,
                nulls_first: c.nulls_first,
            }),
        })
        .collect();
    let indices = lexsort_to_indices(&sort_cols, Some(tk.limit))
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    let cols = combined
        .columns()
        .iter()
        .map(|col| take(col.as_ref(), &indices, None))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    let sorted = RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)?;
    claim_batch_output_charge(&sorted, pool)?;
    Ok(RetainedBatches::single_optional(sorted, None))
}

/// Chooses native `CountTopK` when eligible, otherwise `ResultForm::Runs`.
///
/// A limit covering all `records` this partition folds can discard no group, so
/// it keeps complete runs instead of sizing the owner's selector by the limit.
pub(super) fn choose_result_form(
    spec: &VortexAggregateSpec,
    agg_slot_indices: &[usize],
    records: usize,
) -> ResultForm {
    if !spec.having.is_empty() {
        return ResultForm::Runs;
    }
    let Some(tk) = &spec.top_k else {
        return ResultForm::Runs;
    };
    if tk.limit == 0
        || tk.limit >= records
        || !tk.sort_cols[0].descending
        || tk.sort_cols.len() != 1
        || tk.sorts_on_str_key(&spec.layout)
    {
        return ResultForm::Runs;
    }
    let sort_col = tk.sort_cols[0];
    let num_keys = spec.layout.num_key_cols();
    if sort_col.output_col < num_keys {
        return ResultForm::Runs;
    }
    let agg_idx = sort_col.output_col - num_keys;
    if matches!(
        spec.aggs.get(agg_idx),
        Some(AggKind::CountStar | AggKind::Count { .. })
    ) {
        let count_slot = agg_slot_indices[agg_idx];
        return ResultForm::CountTopK {
            k: tk.limit,
            count_slot,
        };
    }
    ResultForm::Runs
}

/// Reconciles pre-admitted `out_res` against actual Arrow [`RecordBatch`] byte
/// sizes, transferring buffer charges via [`claim_batch_output_charge`] and
/// returning `(batches, extra_meta_reservation)`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the live
/// output byte charge.
fn claim_admitted_batches_raw(
    batches: Vec<RecordBatch>,
    mut out_res: TrackedReservation,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<RecordBatch>, TrackedReservation)> {
    let Some(first) = batches.first() else {
        return Ok((Vec::new(), out_res));
    };
    let shared_bytes = first.get_array_memory_size();
    let per_batch_vec = size_of::<RecordBatch>()
        .saturating_add(first.num_columns().saturating_mul(size_of::<ArrayRef>()));
    let slice_wrappers: usize = batches[1..]
        .iter()
        .flat_map(|b| b.columns().iter())
        .map(|col| {
            col.get_array_memory_size()
                .saturating_sub(col.get_buffer_memory_size())
        })
        .sum();
    let extra_meta_bytes = batches
        .len()
        .saturating_mul(per_batch_vec)
        .saturating_add(slice_wrappers);
    let live_bytes = shared_bytes.saturating_add(extra_meta_bytes);
    out_res.sync(live_bytes)?;
    let meta_res = out_res.split(extra_meta_bytes);
    drop(out_res);
    claim_batch_output_charge(first, pool)?;
    Ok((batches, meta_res))
}

/// Reconciles pre-admitted `out_res` against actual Arrow [`RecordBatch`] byte
/// sizes and wraps them in [`RetainedBatches`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the live
/// output byte charge.
fn claim_admitted_batches(
    batches: Vec<RecordBatch>,
    schema: &arrow::datatypes::SchemaRef,
    out_res: TrackedReservation,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    let (batches, meta_res) = claim_admitted_batches_raw(batches, out_res, pool)?;
    if batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(schema)));
    }
    Ok(RetainedBatches::from_parts(batches, vec![meta_res]))
}

/// Tracks Arrow `StringViewBuilder` / `BinaryViewBuilder` out-of-line data block
/// rollovers so variable-length view buffer capacity is admitted upfront.
#[derive(Clone, Copy)]
struct ArrowViewBlocks {
    next: usize,
    remaining: usize,
}

impl ArrowViewBlocks {
    /// Returns a block tracker when `dt` uses Arrow byte views (`Utf8View` / `BinaryView`).
    #[inline]
    const fn for_type(dt: &DataType) -> Option<Self> {
        if matches!(dt, DataType::Utf8View | DataType::BinaryView) {
            Some(Self {
                next: 16 * 1024,
                remaining: 0,
            })
        } else {
            None
        }
    }

    /// Accounts for one appended payload of `len` bytes.
    #[inline]
    fn append(blocks: &mut Option<Self>, len: usize) -> usize {
        let Some(blocks) = blocks else {
            return len;
        };
        if len <= 12 {
            return 0;
        }
        if len <= blocks.remaining {
            blocks.remaining -= len;
            return 0;
        }
        let capacity = blocks.next.max(len);
        blocks.next = (blocks.next * 2).min(2 * 1024 * 1024);
        blocks.remaining = capacity - len;
        capacity
    }
}

/// Computes Arrow column byte footprint for `num_rows` fixed-width slots (`<= 8 B`).
#[inline]
const fn fixed_arrow_col_bytes(num_rows: usize) -> usize {
    num_rows
        .saturating_mul(8)
        .saturating_add(num_rows.div_ceil(8))
        .saturating_add(128)
}

/// Computes Arrow column byte footprint for a variable-length string/binary column.
#[inline]
const fn varlen_arrow_col_bytes(
    dt: &DataType,
    num_rows: usize,
    raw_payload_bytes: usize,
    block_bytes: usize,
) -> usize {
    let bitmap = num_rows.div_ceil(8);
    let data_and_offsets = match dt {
        DataType::LargeUtf8 | DataType::LargeBinary => num_rows
            .saturating_add(1)
            .saturating_mul(size_of::<i64>())
            .saturating_add(raw_payload_bytes),
        DataType::Utf8View | DataType::BinaryView => {
            num_rows.saturating_mul(16).saturating_add(block_bytes)
        }
        _ => num_rows
            .saturating_add(1)
            .saturating_mul(size_of::<i32>())
            .saturating_add(raw_payload_bytes),
    };
    data_and_offsets.saturating_add(bitmap).saturating_add(192)
}

/// Measures `(raw_payload_bytes, varlen_arrow_col_bytes)` of a string/binary
/// column of `num_rows` rows from `len_at`'s value lengths, `None` for `NULL`.
/// Lengths come from dictionary metadata, so nothing is decoded before the
/// caller charges the result.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or if `len_at` fails.
fn measure_bytes_col(
    dt: &DataType,
    num_rows: usize,
    cancel: &CancellationToken,
    len_at: impl Fn(usize) -> DataFusionResult<Option<usize>>,
) -> DataFusionResult<(usize, usize)> {
    let mut raw_payload = 0_usize;
    let mut block_bytes = 0_usize;
    let mut view_blocks = ArrowViewBlocks::for_type(dt);
    for row in 0..num_rows {
        if row.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if let Some(len) = len_at(row)? {
            raw_payload = raw_payload.saturating_add(len);
            block_bytes =
                block_bytes.saturating_add(ArrowViewBlocks::append(&mut view_blocks, len));
        }
    }
    let arrow_bytes = varlen_arrow_col_bytes(dt, num_rows, raw_payload, block_bytes);
    Ok((raw_payload, arrow_bytes))
}

/// Measures one standard string/binary key column whose representatives sit at
/// record word `rep_off`, as [`measure_bytes_col`] does.
///
/// # Errors
///
/// As [`measure_bytes_col`], and if a representative names no value.
fn measure_std_str_col_bytes(
    dt: &DataType,
    records: &[&[u64]],
    rep_off: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
) -> DataFusionResult<(usize, usize)> {
    measure_bytes_col(dt, records.len(), cancel, |row| {
        let rec = records[row];
        if is_null_at(rec) {
            return Ok(None);
        }
        resolved_rep_byte_len(worker_parts, rec[rep_off]).map(Some)
    })
}

/// Measures standard-layout key bytes and per-column string payloads.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, missing representative slot,
/// or a representative that names no value.
fn measure_standard_key_bytes(
    spec: &VortexAggregateSpec,
    plan: &EngineAggPlan,
    worker_parts: &[Vec<TextPart>],
    records: &[&[u64]],
    cancel: &CancellationToken,
) -> DataFusionResult<(usize, Vec<usize>)> {
    let n = records.len();
    let mut str_payloads = Vec::new();
    let key_bytes = match &spec.layout {
        KeyLayout::Empty => 0,
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
            s.cols.len().saturating_mul(fixed_arrow_col_bytes(n))
        }
        KeyLayout::SingleString(s) => {
            let rep_slot = plan.str_rep_slot_idx.ok_or_else(|| {
                DataFusionError::Internal("missing MinCode slot for SingleString".to_owned())
            })?;
            let rep_off = plan.record.slots[rep_slot].offset;
            let (payload, arrow_b) = measure_std_str_col_bytes(
                &s.data_type,
                records,
                rep_off,
                |rec| rec[2] != 0,
                worker_parts,
                cancel,
            )?;
            str_payloads.push(payload);
            arrow_b
        }
        KeyLayout::FixedPlusStr(s) => {
            let fixed_b = s
                .fixed_schema
                .cols
                .len()
                .saturating_mul(fixed_arrow_col_bytes(n));
            let rep_slot = plan.str_rep_slot_idx.ok_or_else(|| {
                DataFusionError::Internal("missing MinCode slot for FixedPlusStr".to_owned())
            })?;
            let rep_off = plan.record.slots[rep_slot].offset;
            let (payload, arrow_b) = measure_std_str_col_bytes(
                &s.str_col.data_type,
                records,
                rep_off,
                |rec| plan.string_is_null(rec),
                worker_parts,
                cancel,
            )?;
            str_payloads.push(payload);
            fixed_b.saturating_add(arrow_b)
        }
        KeyLayout::Composite(s) => {
            let mut total = (s.fixed_schema.cols.len()).saturating_mul(fixed_arrow_col_bytes(n));
            for (k, col) in s.str_cols.iter().enumerate() {
                let (payload, arrow_b) = measure_std_str_col_bytes(
                    &col.data_type,
                    records,
                    plan.composite_rep_offset(k),
                    |rec| plan.composite_is_null(rec, k),
                    worker_parts,
                    cancel,
                )?;
                str_payloads.push(payload);
                total = total.saturating_add(arrow_b);
            }
            total
        }
    };
    Ok((key_bytes, str_payloads))
}

/// Size of one rendered output, measured before any of it is built.
struct OutputSize {
    /// Arrow bytes to charge for every column and batch.
    total: usize,
    /// Value bytes of each string/binary key column.
    key_payloads: Vec<usize>,
    /// Value bytes of each aggregate, zero unless it is a string/binary extremum.
    agg_payloads: Vec<usize>,
}

/// Measures the Arrow footprint of `records` and their `accs` from dictionary
/// lengths, before any output builder allocates or any value is decoded.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or if a representative names no
/// value.
fn measure_output_arrow_bytes(
    spec: &VortexAggregateSpec,
    desc: &RecordDesc,
    (records, accs): (&[&[u64]], &[AccSlot]),
    decode: &KeyDecodeSource<'_>,
    cancel: &CancellationToken,
) -> DataFusionResult<OutputSize> {
    check_cancel(cancel)?;
    let n = records.len();
    let (key_bytes, key_payloads) = match decode {
        KeyDecodeSource::MultiKey {
            comp,
            parts_table,
            rep_slots,
        } => {
            let null_word = comp.str_cols.len() * 2;
            let mut payloads = Vec::with_capacity(comp.str_cols.len());
            let mut kb = 0_usize;
            for (k, col) in comp.str_cols.iter().enumerate() {
                let rep_off = desc.slots[rep_slots[k]].offset;
                let (payload, arrow_b) = measure_bytes_col(&col.data_type, n, cancel, |row| {
                    let rec = records[row];
                    if rec[null_word] & (1_u64 << k) != 0 {
                        return Ok(None);
                    }
                    parts_table.key_byte_len(rec[rep_off], k)
                })?;
                payloads.push(payload);
                kb = kb.saturating_add(arrow_b);
            }
            (kb, payloads)
        }
        KeyDecodeSource::Standard { plan, worker_parts } => {
            measure_standard_key_bytes(spec, plan, worker_parts, records, cancel)?
        }
    };
    let mut agg_bytes = 0_usize;
    let mut agg_payloads = Vec::with_capacity(spec.aggs.len());
    for (agg_idx, agg) in spec.aggs.iter().enumerate() {
        let (payload, bytes) = match agg {
            AggKind::MinBytes { data_type, .. } | AggKind::MaxBytes { data_type, .. } => {
                measure_bytes_col(data_type, n, cancel, |row| {
                    let rep = extremum_rep(accs, (spec.aggs.len(), agg_idx), row);
                    let (Some(rep), Some(reg)) = (rep, &desc.byte_extrema) else {
                        return Ok(None);
                    };
                    reg.byte_len(rep).map(Some)
                })?
            }
            AggKind::Avg { .. } if spec.output_mode == AggregateOutputMode::Partial => {
                (0, fixed_arrow_col_bytes(n).saturating_mul(2))
            }
            _ => (0, fixed_arrow_col_bytes(n)),
        };
        agg_payloads.push(payload);
        agg_bytes = agg_bytes.saturating_add(bytes);
    }
    let chunks = n.div_ceil(OUTPUT_BATCH_ROWS).max(1);
    let num_cols = spec.output_schema.fields().len();
    let per_batch_meta = size_of::<RecordBatch>()
        .saturating_add(num_cols.saturating_mul(size_of::<ArrayRef>().saturating_add(128)));
    let total = key_bytes
        .saturating_add(agg_bytes)
        .saturating_add(chunks.saturating_mul(per_batch_meta))
        .max(64);
    Ok(OutputSize {
        total,
        key_payloads,
        agg_payloads,
    })
}

/// Returns group `row`'s representative of the string/binary extremum
/// `agg_idx` of `num_aggs`, or `None` for `NULL`.
fn extremum_rep(accs: &[AccSlot], (num_aggs, agg_idx): (usize, usize), row: usize) -> Option<u64> {
    let slot = accs[row * num_aggs + agg_idx];
    (slot.hi != 0).then_some(slot.lo)
}

/// Builds output [`RecordBatch`]es chunked at [`OUTPUT_BATCH_ROWS`] using
/// [`emit_agg_arrays_cancellable`] with entry and `<= 1,024`-row cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, aggregate emission failure, or
/// Arrow `RecordBatch` construction error.
fn build_engine_output_batches(
    spec: &VortexAggregateSpec,
    key_arrays: Vec<ArrayRef>,
    (slots, num_groups): (&[AccSlot], usize),
    agg_payloads: &[usize],
    byte_extrema: Option<&crate::engine::byte_extrema::ByteExtremaRegistry>,
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<RecordBatch>> {
    check_cancel(cancel)?;
    if num_groups == 0 {
        return Ok(Vec::new());
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::storage::dictionary::diagnostics::record_aggregate_render(false);
    let schema = &spec.output_schema;
    let num_aggs = spec.aggs.len();
    let mut all_cols = Vec::with_capacity(schema.fields().len());
    all_cols.extend(key_arrays);
    for (agg_idx, kind) in spec.aggs.iter().enumerate() {
        let emitted = match kind {
            AggKind::MinBytes { data_type, .. } | AggKind::MaxBytes { data_type, .. } => {
                if let Some(reg) = byte_extrema {
                    vec![reg.emit_arrow_array(
                        data_type,
                        (num_groups, agg_payloads[agg_idx]),
                        |row| extremum_rep(slots, (num_aggs, agg_idx), row),
                        cancel,
                    )?]
                } else {
                    vec![arrow::array::new_null_array(data_type, num_groups)]
                }
            }
            _ => emit_agg_arrays_cancellable(
                kind,
                spec.output_mode,
                slots,
                (num_groups, num_aggs, agg_idx),
                cancel,
            )?,
        };
        all_cols.extend(emitted);
    }
    let full = RecordBatch::try_new(Arc::clone(schema), all_cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    if num_groups <= OUTPUT_BATCH_ROWS {
        return Ok(vec![full]);
    }
    let mut out = Vec::with_capacity(num_groups.div_ceil(OUTPUT_BATCH_ROWS));
    let mut offset = 0;
    while offset < num_groups {
        check_cancel(cancel)?;
        let len = (num_groups - offset).min(OUTPUT_BATCH_ROWS);
        out.push(full.slice(offset, len));
        offset += len;
    }
    Ok(out)
}

/// Emits the single SQL row `[0, NULL, ...]` when `KeyLayout::Empty` receives
/// zero input rows, applying `HAVING`, `LIMIT 0`, and pre-admission.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, pool exhaustion, or batch construction failure.
fn emit_empty_global_row(
    spec: &VortexAggregateSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<RetainedBatches> {
    check_cancel(cancel)?;
    if spec.top_k.as_ref().is_some_and(|tk| tk.limit == 0) {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    let mut out_res = TrackedReservation::new("VortexAggregateExec::output", pool);
    let est_bytes = spec.output_schema.fields().len().saturating_mul(64).max(64);
    out_res.try_grow(est_bytes)?;
    let accs = vec![AccSlot::default(); spec.aggs.len()];
    if !spec.having.is_empty() && !matches_all_having(&spec.having, &accs, &spec.aggs) {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    let batches = build_engine_output_batches(spec, Vec::new(), (&accs, 1), &[], None, cancel)?;
    claim_admitted_batches(batches, &spec.output_schema, out_res, pool)
}

/// Shared immutable inputs for [`emit_owned_output_batches`].
struct OutputEmitCtx<'a> {
    spec: &'a VortexAggregateSpec,
    desc: &'a RecordDesc,
    agg_slot_indices: &'a [usize],
    owned_out: &'a OwnedOutput,
    form: ResultForm,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: &'a CancellationToken,
}

/// Source handle for decoding key columns from either standard `engine/ingest`
/// [`TextPart`] tables or multi-key [`FrontLightPartTable`].
enum KeyDecodeSource<'a> {
    Standard {
        plan: &'a EngineAggPlan,
        worker_parts: &'a [Vec<TextPart>],
    },
    MultiKey {
        comp: &'a CompositeDictKeySchema,
        parts_table: &'a FrontLightPartTable,
        rep_slots: &'a [usize],
    },
}

/// Visits live records inside `owned_out` with bounded (`<= 1,024` records)
/// cancellation polling while preserving the lifetime of `owned_out`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds `OwnedOutput`
/// slices, or visitor failure.
pub(super) fn visit_owned_recs<'a>(
    owned_out: &'a OwnedOutput,
    form: ResultForm,
    rec_words: usize,
    cancel: &CancellationToken,
    mut visitor: impl FnMut(&'a [u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let words = owned_out.words();
    if words.len() < OWNER_HDR_BYTES / 8 {
        return Ok(());
    }
    let (total_recs, _) = unpack_u32_pair(words[0]);
    if total_recs == 0 {
        return Ok(());
    }
    match form {
        ResultForm::CountTopK { .. } => {
            let start = OWNER_HDR_BYTES / 8;
            let end = start + (total_recs as usize) * rec_words;
            if end > words.len() {
                return Err(DataFusionError::Internal(
                    "OwnedOutput Top-K slice out of bounds".to_owned(),
                ));
            }
            for (idx, rec) in words[start..end].chunks_exact(rec_words).enumerate() {
                if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                visitor(rec)?;
            }
        }
        ResultForm::Runs => {
            let (_, num_runs) = unpack_u32_pair(words[1]);
            let mut visited = 0_usize;
            for r in 0..num_runs as usize {
                let (off_bytes, count) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
                if count == 0 {
                    continue;
                }
                let start = (off_bytes as usize) / 8;
                let end = start + (count as usize) * rec_words;
                if end > words.len() {
                    return Err(DataFusionError::Internal(
                        "OwnedOutput run slice out of bounds".to_owned(),
                    ));
                }
                for rec in words[start..end].chunks_exact(rec_words) {
                    if visited.is_multiple_of(CANCEL_POLL_INTERVAL) {
                        check_cancel(cancel)?;
                    }
                    visited += 1;
                    visitor(rec)?;
                }
            }
        }
    }
    Ok(())
}

/// Converts [`OwnedOutput`] records into post-`HAVING` / post-`TopK` Arrow
/// [`RecordBatch`]es bounded via pre-admitted [`TrackedReservation`]s and
/// bounded (`<= 1,024` records) cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory-pool exhaustion,
/// representative resolution failure, or Arrow batch construction error.
fn emit_owned_output_batches_raw(
    ctx: OutputEmitCtx<'_>,
    decode: &KeyDecodeSource<'_>,
) -> DataFusionResult<(Vec<RecordBatch>, TrackedReservation)> {
    let OutputEmitCtx {
        spec,
        desc,
        agg_slot_indices,
        owned_out,
        form,
        pool,
        cancel,
    } = ctx;
    check_cancel(cancel)?;
    let empty_res = || TrackedReservation::new("VortexAggregateExec::output", pool);
    if spec.top_k.as_ref().is_some_and(|tk| tk.limit == 0) {
        return Ok((Vec::new(), empty_res()));
    }
    let words = owned_out.words();
    if words.is_empty() {
        return Ok((Vec::new(), empty_res()));
    }
    let (total_recs_u32, _) = unpack_u32_pair(words[0]);
    let total_recs = total_recs_u32 as usize;
    if total_recs == 0 {
        return Ok((Vec::new(), empty_res()));
    }

    let row_stage_stride =
        size_of::<&[u64]>().saturating_add(spec.aggs.len().saturating_mul(size_of::<AccSlot>()));
    let mut stage_res = TrackedReservation::new("VortexAggregateExec::output_stage", pool);
    stage_res.try_grow(total_recs.saturating_mul(row_stage_stride))?;

    let rw = desc.words();
    let mut accs = Vec::with_capacity(total_recs.saturating_mul(spec.aggs.len()));
    let mut kept: Vec<&[u64]> = Vec::with_capacity(total_recs);
    let mut row_accs = Vec::with_capacity(spec.aggs.len());
    visit_owned_recs(owned_out, form, rw, cancel, |rec| {
        row_accs.clear();
        for (agg_idx, agg) in spec.aggs.iter().enumerate() {
            row_accs.push(extract_acc_slot(desc, agg_slot_indices[agg_idx], agg, rec));
        }
        if !spec.having.is_empty() && !matches_all_having(&spec.having, &row_accs, &spec.aggs) {
            return Ok(());
        }
        kept.push(rec);
        accs.extend_from_slice(&row_accs);
        Ok(())
    })?;
    if kept.is_empty() {
        return Ok((Vec::new(), empty_res()));
    }
    kept.shrink_to_fit();
    accs.shrink_to_fit();
    let live_stage_bytes = kept
        .capacity()
        .saturating_mul(size_of::<&[u64]>())
        .saturating_add(accs.capacity().saturating_mul(size_of::<AccSlot>()));
    stage_res.sync(live_stage_bytes)?;

    let (final_recs, final_accs) = if matches!(form, ResultForm::Runs)
        && let Some(tk) = &spec.top_k
    {
        apply_runs_top_k(
            spec,
            desc,
            (&kept, &accs),
            tk,
            decode,
            (&mut stage_res, cancel),
        )?
    } else {
        (kept, accs)
    };

    let size = measure_output_arrow_bytes(spec, desc, (&final_recs, &final_accs), decode, cancel)?;
    let mut out_res = TrackedReservation::new("VortexAggregateExec::output", pool);
    out_res.try_grow(size.total)?;
    let key_arrays = build_key_arrays(spec, desc, &final_recs, &size.key_payloads, decode, cancel)?;
    let batches = build_engine_output_batches(
        spec,
        key_arrays,
        (&final_accs, final_recs.len()),
        &size.agg_payloads,
        desc.byte_extrema.as_deref(),
        cancel,
    )?;
    drop(final_recs);
    drop(final_accs);
    drop(stage_res);
    claim_admitted_batches_raw(batches, out_res, pool)
}

/// Extracts an [`AccSlot`] from one engine record at `slot_idx`.
fn extract_acc_slot(desc: &RecordDesc, slot_idx: usize, agg: &AggKind, rec: &[u64]) -> AccSlot {
    let off = desc.slots[slot_idx].offset;
    let valid = desc.validity.is_none() || record_valid(desc, rec, slot_idx);
    match agg {
        AggKind::CountStar | AggKind::Count { .. } => AccSlot {
            lo: rec[off],
            hi: 0,
        },
        AggKind::Sum { .. }
        | AggKind::Min { .. }
        | AggKind::Max { .. }
        | AggKind::MinBytes { .. }
        | AggKind::MaxBytes { .. } => AccSlot {
            lo: rec[off],
            hi: u64::from(valid),
        },
        AggKind::Avg { .. } => AccSlot {
            lo: rec[off],
            hi: if valid { rec[off + 1] } else { 0 },
        },
    }
}

/// Sorts and truncates post-`HAVING` runs for general multi-column or
/// string-key [`TopKSpec`]s with bounded cancellation and pre-admitted staging.
/// The two keys of a comparison are borrowed where decoded; otherwise each is
/// decoded into its own reused scratch, charged before it grows.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses the
/// staging or a decoded key, else [`DataFusionError`] on cancellation or
/// comparison failure.
fn apply_runs_top_k<'a>(
    spec: &VortexAggregateSpec,
    desc: &RecordDesc,
    rows: (&[&'a [u64]], &[AccSlot]),
    tk: &TopKSpec,
    decode: &KeyDecodeSource<'_>,
    stage: (&mut TrackedReservation, &CancellationToken),
) -> DataFusionResult<(Vec<&'a [u64]>, Vec<AccSlot>)> {
    let (records, accs) = rows;
    let (stage_res, cancel) = stage;
    let num_aggs = spec.aggs.len();
    let keep_n = tk.limit.min(records.len());
    let order_bytes = records.len().saturating_mul(size_of::<usize>());
    let out_bytes = keep_n.saturating_mul(
        size_of::<&[u64]>().saturating_add(num_aggs.saturating_mul(size_of::<AccSlot>())),
    );
    stage_res.try_grow(order_bytes.saturating_add(out_bytes))?;
    let mut order: Vec<usize> = (0..records.len()).collect();
    let mut sort_err: Option<DataFusionError> = None;
    let mut cancel_poll = CancelPoll::new(cancel);
    let (mut scratch_a, mut scratch_b) = (None, None);
    let cmp_rows = |&ia: &usize, &ib: &usize| -> Ordering {
        if sort_err.is_some() {
            return Ordering::Equal;
        }
        if let Err(err) = cancel_poll.step() {
            sort_err = Some(err);
            return Ordering::Equal;
        }
        let rec_a = records[ia];
        let rec_b = records[ib];
        let accs_a = &accs[ia * num_aggs..(ia + 1) * num_aggs];
        let accs_b = &accs[ib * num_aggs..(ib + 1) * num_aggs];
        for col in &tk.sort_cols {
            let ord = match cmp_sort_col(
                spec,
                desc,
                *col,
                (rec_a, accs_a),
                (rec_b, accs_b),
                decode,
                (&mut scratch_a, &mut scratch_b),
            ) {
                Ok(o) => o,
                Err(e) => {
                    sort_err = Some(e);
                    return Ordering::Equal;
                }
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    };
    let mut cmp_rows = cmp_rows;
    if keep_n == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    if keep_n * 2 < order.len() {
        order.select_nth_unstable_by(keep_n - 1, &mut cmp_rows);
        order.truncate(keep_n);
    }
    order.sort_by(&mut cmp_rows);
    if let Some(err) = sort_err {
        return Err(err);
    }
    order.truncate(keep_n);
    let mut out_recs = Vec::with_capacity(keep_n);
    let mut out_accs = Vec::with_capacity(keep_n * num_aggs);
    for (row_idx, idx) in order.into_iter().enumerate() {
        if row_idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        out_recs.push(records[idx]);
        out_accs.extend_from_slice(&accs[idx * num_aggs..(idx + 1) * num_aggs]);
    }
    Ok((out_recs, out_accs))
}

/// Compares `lhs` and `rhs` on one [`TopKSortCol`], decoding string representatives on demand.
///
/// # Errors
///
/// Returns [`DataFusionError`] on invalid key slot metadata or representative
/// resolution failure.
fn cmp_sort_col(
    spec: &VortexAggregateSpec,
    desc: &RecordDesc,
    col: TopKSortCol,
    lhs: (&[u64], &[AccSlot]),
    rhs: (&[u64], &[AccSlot]),
    decode: &KeyDecodeSource<'_>,
    scratch: (
        &mut Option<FrontCodedResolveScratch>,
        &mut Option<FrontCodedResolveScratch>,
    ),
) -> DataFusionResult<Ordering> {
    let num_keys = spec.layout.num_key_cols();
    if col.output_col >= num_keys {
        let va = crate::fused::top_k::eval_borrowed_sort_col(
            col,
            num_keys,
            &spec.aggs,
            &|_| unreachable!(),
            lhs.1,
        );
        let vb = crate::fused::top_k::eval_borrowed_sort_col(
            col,
            num_keys,
            &spec.aggs,
            &|_| unreachable!(),
            rhs.1,
        );
        return Ok(va.cmp_numeric(vb, col.descending, col.nulls_first));
    }

    match decode {
        KeyDecodeSource::MultiKey {
            comp,
            parts_table,
            rep_slots,
        } => {
            let Some(CompositeOutputSlot::Str(k)) = comp.output_order.get(col.output_col).copied()
            else {
                return Err(DataFusionError::Internal(
                    "invalid composite TopK key slot".to_owned(),
                ));
            };
            let null_word = comp.str_cols.len() * 2;
            let null_bit = 1_u64 << k;
            let rep_off = desc.slots[rep_slots[k]].offset;
            let a_rep = ((lhs.0[null_word] & null_bit) == 0 && lhs.0[rep_off] != MINCODE_NONE)
                .then_some(lhs.0[rep_off]);
            let b_rep = ((rhs.0[null_word] & null_bit) == 0 && rhs.0[rep_off] != MINCODE_NONE)
                .then_some(rhs.0[rep_off]);
            crate::fused::top_k::try_cmp_opt(
                a_rep,
                b_rep,
                col.descending,
                col.nulls_first,
                |&a, &b| {
                    parts_table.with_key_bytes(a, k, scratch.0, |ba| {
                        parts_table.with_key_bytes(b, k, scratch.1, |bb| Ok(ba.cmp(&bb)))
                    })
                },
            )
        }
        KeyDecodeSource::Standard { plan, worker_parts } => {
            if is_str_output_col(&spec.layout, col.output_col) {
                let rep_slot = plan.str_rep_slot_idx.ok_or_else(|| {
                    DataFusionError::Internal("missing MinCode rep slot for string sort".to_owned())
                })?;
                let rep_off = desc.slots[rep_slot].offset;
                let a_rep = (!plan.string_is_null(lhs.0) && lhs.0[rep_off] != MINCODE_NONE)
                    .then_some(lhs.0[rep_off]);
                let b_rep = (!plan.string_is_null(rhs.0) && rhs.0[rep_off] != MINCODE_NONE)
                    .then_some(rhs.0[rep_off]);
                return crate::fused::top_k::try_cmp_opt(
                    a_rep,
                    b_rep,
                    col.descending,
                    col.nulls_first,
                    |&a, &b| {
                        with_resolved_rep_bytes(worker_parts, a, |ba| {
                            with_resolved_rep_bytes(worker_parts, b, |bb| Ok(ba.cmp(bb)))
                        })
                    },
                );
            }
            let fixed_schema = plan.fixed_schema().ok_or_else(|| {
                DataFusionError::Internal("expected FixedKeySchema for key sort".to_owned())
            })?;
            let fixed_idx = fixed_col_index(&spec.layout, col.output_col);
            let va = extract_fixed_sort_val(fixed_schema, plan.fixed_words, lhs.0, fixed_idx);
            let vb = extract_fixed_sort_val(fixed_schema, plan.fixed_words, rhs.0, fixed_idx);
            Ok(va.cmp_numeric(vb, col.descending, col.nulls_first))
        }
    }
}

fn is_str_output_col(layout: &KeyLayout, output_col: usize) -> bool {
    match layout {
        KeyLayout::SingleString(_) => output_col == 0,
        KeyLayout::FixedPlusStr(s) => matches!(
            s.output_order.get(output_col),
            Some(FixedPlusStrOutputSlot::Str)
        ),
        KeyLayout::Composite(s) => {
            matches!(
                s.output_order.get(output_col),
                Some(CompositeOutputSlot::Str(_))
            )
        }
        _ => false,
    }
}

fn fixed_col_index(layout: &KeyLayout, output_col: usize) -> usize {
    match layout {
        KeyLayout::FixedPlusStr(s) => match s.output_order.get(output_col) {
            Some(FixedPlusStrOutputSlot::Fixed(i)) => *i,
            _ => output_col,
        },
        KeyLayout::Composite(s) => match s.output_order.get(output_col) {
            Some(CompositeOutputSlot::Fixed(i)) => *i,
            _ => output_col,
        },
        _ => output_col,
    }
}

fn extract_fixed_sort_val(
    schema: &FixedKeySchema,
    fixed_words: usize,
    rec: &[u64],
    col_idx: usize,
) -> BorrowedSortVal<'static> {
    if schema.single_col_null_side {
        let null_idx = fixed_words - 1;
        if rec[null_idx] != 0 {
            return empty_sort_val(&schema.cols[col_idx].data_type);
        }
    }
    let word = if fixed_words >= 2 && (!schema.single_col_null_side || fixed_words == 3) {
        u128::from(rec[0]) | (u128::from(rec[1]) << 64)
    } else {
        u128::from(rec[0])
    };
    schema.borrowed_sort_val(word, col_idx)
}

fn empty_sort_val(dt: &DataType) -> BorrowedSortVal<'static> {
    match dt {
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            BorrowedSortVal::U64(None)
        }
        DataType::Float32 | DataType::Float64 => BorrowedSortVal::F64(None),
        _ => BorrowedSortVal::I64(None),
    }
}

/// Decodes a standard dictionary-backed string/binary key column with exact
/// pre-measured `payload_bytes` capacity and bounded cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, representative resolution
/// failure, invalid UTF-8 key bytes, or unsupported bytes output type.
fn build_measured_std_str_col(
    dt: &DataType,
    records: &[&[u64]],
    rep_off: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    payload_bytes: usize,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    use arrow::array::{
        BinaryBuilder, BinaryViewBuilder, LargeBinaryBuilder, LargeStringBuilder, StringBuilder,
        StringViewBuilder,
    };

    check_cancel(cancel)?;
    let n = records.len();
    macro_rules! build_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            for (idx, &rec) in records.iter().enumerate() {
                if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_null_at(rec) {
                    b.append_null();
                } else {
                    with_resolved_rep_bytes(worker_parts, rec[rep_off], |bytes| {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(s);
                        Ok(())
                    })?;
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! build_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            for (idx, &rec) in records.iter().enumerate() {
                if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_null_at(rec) {
                    b.append_null();
                } else {
                    with_resolved_rep_bytes(worker_parts, rec[rep_off], |bytes| {
                        b.append_value(bytes);
                        Ok(())
                    })?;
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Utf8 => build_utf8!(StringBuilder::with_capacity(n, payload_bytes)),
        DataType::LargeUtf8 => build_utf8!(LargeStringBuilder::with_capacity(n, payload_bytes)),
        DataType::Utf8View => build_utf8!(StringViewBuilder::with_capacity(n)),
        DataType::Binary => build_bin!(BinaryBuilder::with_capacity(n, payload_bytes)),
        DataType::LargeBinary => build_bin!(LargeBinaryBuilder::with_capacity(n, payload_bytes)),
        DataType::BinaryView => build_bin!(BinaryViewBuilder::with_capacity(n)),
        other => Err(DataFusionError::Plan(format!(
            "unsupported bytes output type {other:?}"
        ))),
    }
}

/// Decodes group key arrays for `records` in original `SQL GROUP BY` order.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, missing representative slot,
/// or key decoding failure.
fn build_key_arrays(
    spec: &VortexAggregateSpec,
    desc: &RecordDesc,
    records: &[&[u64]],
    str_payloads: &[usize],
    decode: &KeyDecodeSource<'_>,
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<ArrayRef>> {
    match decode {
        KeyDecodeSource::MultiKey {
            comp,
            parts_table,
            rep_slots,
        } => decode_multi_key_arrays(
            comp,
            (desc, rep_slots),
            parts_table,
            (records, str_payloads),
            cancel,
        ),
        KeyDecodeSource::Standard { plan, worker_parts } => match &spec.layout {
            KeyLayout::Empty => Ok(Vec::new()),
            KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
                decode_fixed_arrays(s, plan.fixed_words, records, cancel)
            }
            KeyLayout::SingleString(s) => {
                let rep_slot = plan.str_rep_slot_idx.ok_or_else(|| {
                    DataFusionError::Internal("missing MinCode slot for SingleString".to_owned())
                })?;
                let rep_off = plan.record.slots[rep_slot].offset;
                let arr = build_measured_std_str_col(
                    &s.data_type,
                    records,
                    rep_off,
                    |rec| rec[2] != 0,
                    worker_parts,
                    str_payloads.first().copied().unwrap_or(0),
                    cancel,
                )?;
                Ok(vec![arr])
            }
            KeyLayout::FixedPlusStr(s) => {
                let fixed_arrays =
                    decode_fixed_arrays(&s.fixed_schema, plan.fixed_words, records, cancel)?;
                let rep_slot = plan.str_rep_slot_idx.ok_or_else(|| {
                    DataFusionError::Internal("missing MinCode slot for FixedPlusStr".to_owned())
                })?;
                let rep_off = plan.record.slots[rep_slot].offset;
                let str_array = build_measured_std_str_col(
                    &s.str_col.data_type,
                    records,
                    rep_off,
                    |rec| plan.string_is_null(rec),
                    worker_parts,
                    str_payloads.first().copied().unwrap_or(0),
                    cancel,
                )?;
                let mut out = Vec::with_capacity(s.output_order.len());
                for slot in &s.output_order {
                    match *slot {
                        FixedPlusStrOutputSlot::Fixed(i) => out.push(Arc::clone(&fixed_arrays[i])),
                        FixedPlusStrOutputSlot::Str => out.push(Arc::clone(&str_array)),
                    }
                }
                Ok(out)
            }
            KeyLayout::Composite(s) => {
                let fixed_arrays =
                    decode_fixed_arrays(&s.fixed_schema, plan.fixed_words, records, cancel)?;
                let mut str_arrays = Vec::with_capacity(s.str_cols.len());
                for (k, col) in s.str_cols.iter().enumerate() {
                    str_arrays.push(build_measured_std_str_col(
                        &col.data_type,
                        records,
                        plan.composite_rep_offset(k),
                        |rec| plan.composite_is_null(rec, k),
                        worker_parts,
                        str_payloads.get(k).copied().unwrap_or(0),
                        cancel,
                    )?);
                }
                let ordered = s.output_order.iter().map(|slot| match *slot {
                    CompositeOutputSlot::Fixed(i) => Arc::clone(&fixed_arrays[i]),
                    CompositeOutputSlot::Str(k) => Arc::clone(&str_arrays[k]),
                });
                Ok(ordered.collect())
            }
        },
    }
}

/// Decodes one multi-key string/binary column into an Arrow array via bounded-cancel
/// streaming with pre-measured exact `payload_bytes` capacity.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, key-part resolution failure,
/// invalid UTF-8 bytes, or unsupported multi-key output type.
fn decode_one_multi_key_col(
    dt: &DataType,
    records: &[&[u64]],
    slots: (usize, usize, usize),
    payload_bytes: usize,
    parts_table: &FrontLightPartTable,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    use arrow::array::{
        BinaryBuilder, BinaryViewBuilder, LargeBinaryBuilder, LargeStringBuilder, StringBuilder,
        StringViewBuilder,
    };

    /// Validates `b` as UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `b` is not valid UTF-8.
    fn as_utf8(b: &[u8]) -> DataFusionResult<&str> {
        std::str::from_utf8(b)
            .map_err(|e| DataFusionError::Execution(format!("invalid UTF-8 group key: {e}")))
    }

    let n = records.len();
    macro_rules! stream_str {
        ($builder:expr) => {{
            let mut b = $builder;
            parts_table.visit_key_bytes(records, slots, cancel, |opt| {
                match opt {
                    Some(bytes) => b.append_value(as_utf8(bytes)?),
                    None => b.append_null(),
                }
                Ok(())
            })?;
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! stream_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            parts_table.visit_key_bytes(records, slots, cancel, |opt| {
                b.append_option(opt);
                Ok(())
            })?;
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Utf8 => stream_str!(StringBuilder::with_capacity(n, payload_bytes)),
        DataType::LargeUtf8 => stream_str!(LargeStringBuilder::with_capacity(n, payload_bytes)),
        DataType::Utf8View => stream_str!(StringViewBuilder::with_capacity(n)),
        DataType::Binary => stream_bin!(BinaryBuilder::with_capacity(n, payload_bytes)),
        DataType::LargeBinary => stream_bin!(LargeBinaryBuilder::with_capacity(n, payload_bytes)),
        DataType::BinaryView => stream_bin!(BinaryViewBuilder::with_capacity(n)),
        other => Err(DataFusionError::Plan(format!(
            "unsupported multi-key output type {other:?}"
        ))),
    }
}

/// Decodes all multi-key string/binary output columns in `SQL GROUP BY` order.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, key decoding failure, or
/// unexpected fixed column slot in pure-string multi-key output.
fn decode_multi_key_arrays(
    comp: &CompositeDictKeySchema,
    slots_meta: (&RecordDesc, &[usize]),
    parts_table: &FrontLightPartTable,
    rows: (&[&[u64]], &[usize]),
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<ArrayRef>> {
    let (desc, rep_slots) = slots_meta;
    let (records, str_payloads) = rows;
    let null_word = comp.str_cols.len() * 2;
    let mut str_arrays = Vec::with_capacity(comp.str_cols.len());
    for (k, col) in comp.str_cols.iter().enumerate() {
        let rep_off = desc.slots[rep_slots[k]].offset;
        str_arrays.push(decode_one_multi_key_col(
            &col.data_type,
            records,
            (rep_off, null_word, k),
            str_payloads.get(k).copied().unwrap_or(0),
            parts_table,
            cancel,
        )?);
    }
    let mut ordered = Vec::with_capacity(comp.output_order.len());
    for slot in &comp.output_order {
        match *slot {
            CompositeOutputSlot::Str(k) => ordered.push(Arc::clone(&str_arrays[k])),
            CompositeOutputSlot::Fixed(_) => {
                return Err(DataFusionError::Internal(
                    "fixed column unexpected in pure string multi-key output".to_owned(),
                ));
            }
        }
    }
    Ok(ordered)
}

/// Decodes fixed-width integer/date/timestamp key arrays across `records`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn decode_fixed_arrays(
    schema: &FixedKeySchema,
    fixed_words: usize,
    records: &[&[u64]],
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<ArrayRef>> {
    check_cancel(cancel)?;
    let null_side = schema.single_col_null_side;
    let wide = if null_side {
        fixed_words == 3
    } else {
        fixed_words >= 2
    };
    Ok(schema.decode_keys(records.len(), |idx| {
        let rec = records[idx];
        if null_side && rec[fixed_words - 1] != 0 {
            return None;
        }
        let high = if wide { u128::from(rec[1]) << 64 } else { 0 };
        Some(u128::from(rec[0]) | high)
    }))
}

#[cfg(test)]
#[path = "execution_tests.rs"]
mod tests;
