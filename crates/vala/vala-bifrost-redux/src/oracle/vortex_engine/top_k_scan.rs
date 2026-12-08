//! General 2-phase late-materialization Top-K scan operator ([`VortexTopKScanExec`]).
//!
//! Replaces `[ProjectionExec] -> [SortPreservingMergeExec(fetch = Some(K))] -> SortExec(fetch = Some(K))`
//! over optional `CoalescePartitionsExec` over `DataSourceExec(VortexSource)`
//! when `0 < K <= MAX_TOP_K_SCAN_FETCH` and all sort expressions are simple
//! comparable [`Column`] references:
//!
//! 1. **Phase 1 (narrow `[sort_cols..., #row_idx]` scan):**
//!    Work-steals across `W = target_partitions` workers over the original
//!    `FileScanConfig` morsels (preserving `vortex_predicate` and
//!    `VortexAccessPlan`), maintaining a bounded per-worker max-heap (`<= K`)
//!    tracked against DataFusion's `MemoryPool`.
//!    - Compares the primary sort key against the heap threshold first so
//!      tie-break columns are read only when a row beats or ties the worst
//!      Top-K entry.
//!    - When all projected output columns are covered by `sort_cols` (for
//!      example `SELECT SearchPhrase ORDER BY EventTime, SearchPhrase LIMIT 10`),
//!      Phase 2 is skipped completely.
//! 2. **Phase 2 (late materialization of `<= K` winning rows):**
//!    Groups winning `(file_idx, row_idx)` pairs by unique physical file, sorts
//!    `row_idx` strictly ascending, clears `PartitionedFile::range`, attaches
//!    `VortexAccessPlan::default().with_selection(Selection::IncludeByIndex(...))`,
//!    opens a predicate-free `VortexSource` projected strictly to the required
//!    output columns (skipping unused sort keys when a `ProjectionExec` was
//!    folded in), and interleaves the fetched rows into exact Top-K output
//!    order.

use std::any::Any;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::fmt::{Debug, Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Date32Builder, Date64Builder,
    Float32Builder, Float64Builder, Int8Builder, Int16Builder, Int32Builder, Int64Builder,
    LargeBinaryBuilder, LargeStringBuilder, StringBuilder, StringViewBuilder,
    TimestampMicrosecondBuilder, TimestampMillisecondBuilder, TimestampNanosecondBuilder,
    TimestampSecondBuilder, UInt8Builder, UInt16Builder, UInt32Builder, UInt64Builder,
};
use arrow::compute::{SortOptions, concat_batches, interleave_record_batch};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    execution_plan::{Boundedness, EmissionType},
};
use futures_util::StreamExt as _;
use vortex::array::VortexSessionExecute as _;
use vortex::buffer::Buffer;
use vortex::scan::selection::Selection;
use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;
use vortex_datafusion::{VortexAccessPlan, VortexSource};

use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore};
use super::memory::TrackedReservation;
use super::vector::{
    DictValuesCache, VortexColumn, WorkerScratch, col_is_valid_row, peel_scan_batch,
    read_arrow_bytes, read_f64_col_row, read_i64_col_row, read_str_col_row, read_u64_col_row,
};
use crate::storage::DecodedOnPairCache;

/// Maximum `LIMIT K` eligible for 2-phase late-materialization [`VortexTopKScanExec`].
pub(crate) const MAX_TOP_K_SCAN_FETCH: usize = 10_000;

/// Column name used for the synthetic `row_index()` column in Phase 1 scans.
const ROW_INDEX_COL_NAME: &str = "__vortex_top_k_row_idx";

/// Supported owned sort-key value for `<= K` Top-K heap entries.
#[derive(Debug, Clone)]
enum SortVal {
    /// SQL `NULL`.
    Null,
    /// Signed 64-bit integer (covers `Int8`/`16`/`32`/`64`, `Date32`/`64`, `Timestamp`).
    I64(i64),
    /// Unsigned 64-bit integer (covers `UInt8`/`16`/`32`/`64`).
    U64(u64),
    /// IEEE-754 float64 using `total_cmp` (covers `Float32`/`Float64`).
    F64(f64),
    /// Boolean (`false < true`).
    Bool(bool),
    /// Owned UTF-8 / binary bytes.
    Bytes(Vec<u8>),
}

impl SortVal {
    /// Estimates heap bytes owned by this sort value.
    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(v) => v.capacity(),
            _ => 0,
        }
    }

    /// Compares `self` and `other` under SQL `SortOptions` (`descending`, `nulls_first`).
    #[inline]
    fn cmp_with(&self, other: &Self, opts: SortOptions) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => {
                if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Self::Null) => {
                if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (a, b) => {
                let raw = match (a, b) {
                    (Self::I64(x), Self::I64(y)) => x.cmp(y),
                    (Self::U64(x), Self::U64(y)) => x.cmp(y),
                    (Self::F64(x), Self::F64(y)) => x.total_cmp(y),
                    (Self::Bool(x), Self::Bool(y)) => x.cmp(y),
                    (Self::Bytes(x), Self::Bytes(y)) => x.cmp(y),
                    _ => Ordering::Equal,
                };
                if opts.descending { raw.reverse() } else { raw }
            }
        }
    }
}

/// Returns `true` when `dt` is supported by [`SortVal`] comparison and direct emission.
fn is_supported_sort_type(dt: &DataType) -> bool {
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
            | DataType::Float32
            | DataType::Float64
            | DataType::Boolean
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// One candidate row inside a bounded Top-K max-heap (`heap.peek()` is the worst).
#[derive(Clone)]
struct HeapEntry {
    /// Sort-key values aligned with `sort_options`.
    keys: Vec<SortVal>,
    /// Shared sort options for ordering comparisons.
    options: Arc<[SortOptions]>,
    /// Index into `unique_files` identifying the physical Vortex file.
    file_idx: u32,
    /// File-relative physical row index (`vortex_datafusion::row_index()`).
    row_idx: u64,
}

impl HeapEntry {
    /// Estimates heap bytes owned by this entry.
    fn heap_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<SortVal>())
            .saturating_add(self.keys.iter().map(SortVal::heap_bytes).sum::<usize>())
    }

    /// Compares `self` and `other` in exact SQL output order, breaking ties
    /// deterministically by `(file_idx, row_idx)`.
    #[inline]
    fn cmp_order(&self, other: &Self) -> Ordering {
        for ((a, b), &opts) in self
            .keys
            .iter()
            .zip(other.keys.iter())
            .zip(self.options.iter())
        {
            let ord = a.cmp_with(b, opts);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        (self.file_idx, self.row_idx).cmp(&(other.file_idx, other.row_idx))
    }
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Equal
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_order(other)
    }
}

/// One Phase 1 work morsel paired with its deduplicated physical `file_idx`.
#[derive(Clone)]
struct TopKMorsel {
    /// File group index in `FileScanConfig::file_groups`.
    group_idx: usize,
    /// Original `PartitionedFile` (preserving `range` and `VortexAccessPlan`).
    file: PartitionedFile,
    /// Deduplicated index into `unique_files` for Phase 2 late materialization.
    file_idx: u32,
}

/// Immutable specification for [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKScanSpec {
    /// Original full-projection [`FileScanConfig`] (also exposed to `OracleQueryScanStats`).
    file_scan_config: FileScanConfig,
    /// Narrow Phase 1 [`VortexSource`] projecting `[narrow_cols..., #row_idx]`.
    phase1_source: VortexSource,
    /// Narrow Phase 1 [`FileScanConfig`].
    phase1_config: FileScanConfig,
    /// Predicate-free Phase 2 [`VortexSource`] projected strictly to required output columns.
    phase2_source: VortexSource,
    /// Phase 2 [`FileScanConfig`] matching `phase2_source`.
    phase2_config: FileScanConfig,
    /// Optional column index remapping from `phase2_source` columns to `output_schema`
    /// when a `ProjectionExec` was folded in (handles aliases, reordering, or duplicates).
    phase2_col_remap: Option<Vec<usize>>,
    /// Exact projected output schema matching the replaced operator root.
    output_schema: SchemaRef,
    /// Original sort expressions over `scan_schema` (for display/debugging).
    sort_exprs: LexOrdering,
    /// Leading prefix of `sort_exprs` preserved in `output_schema` coordinates.
    output_ordering: Option<LexOrdering>,
    /// Per-sort-key `SortOptions`.
    sort_options: Arc<[SortOptions]>,
    /// For each sort expression `i`, index into Phase 1's `narrow_cols`.
    sort_narrow_indices: Vec<usize>,
    /// Data types of each Phase 1 narrow column (`0..narrow_cols.len()`).
    narrow_types: Vec<DataType>,
    /// When `Some`, maps each `output_schema` column `c` to its index in `sort_exprs`
    /// so Phase 2 can be skipped completely.
    direct_emit_map: Option<Vec<usize>>,
    /// Maximum number of rows to return (`0 < fetch <= MAX_TOP_K_SCAN_FETCH`).
    fetch: usize,
}

/// General 2-phase late-materialization Top-K scan operator over Vortex files.
pub(crate) struct VortexTopKScanExec {
    /// Immutable operator specification.
    spec: Arc<TopKScanSpec>,
    /// DataFusion physical plan properties (1 partition, exact preserved ordering).
    properties: Arc<PlanProperties>,
}

impl VortexTopKScanExec {
    /// Returns the underlying Phase 1 [`VortexSource`] for physical-plan cache
    /// inspection.
    #[inline]
    pub(crate) fn phase1_vortex_source(&self) -> &VortexSource {
        &self.spec.phase1_source
    }

    /// Returns the underlying Phase 2 [`VortexSource`] for attempt-context binding.
    #[inline]
    pub(crate) fn phase2_vortex_source(&self) -> &VortexSource {
        &self.spec.phase2_source
    }

    /// Rebinds all embedded [`VortexSource`] handles (Phase 1, Phase 2, and
    /// stats `FileScanConfig`) for a fresh query execution without protobuf
    /// round-tripping.
    #[must_use]
    pub(crate) fn rebind_vortex_sources(
        &self,
        rebind: impl Fn(&VortexSource) -> Arc<VortexSource>,
    ) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        let bound_p1 = rebind(&spec.phase1_source);
        spec.phase1_source = (*bound_p1).clone();
        spec.phase1_config.file_source = Arc::clone(&bound_p1) as Arc<dyn FileSource>;
        let bound_p2 = rebind(&spec.phase2_source);
        spec.phase2_source = (*bound_p2).clone();
        spec.phase2_config.file_source = bound_p2 as Arc<dyn FileSource>;
        if let Some(orig) = (spec.file_scan_config.file_source().as_ref() as &dyn Any)
            .downcast_ref::<VortexSource>()
        {
            spec.file_scan_config.file_source = rebind(orig) as Arc<dyn FileSource>;
        }
        Arc::new(Self {
            spec: Arc::new(spec),
            properties: Arc::clone(&self.properties),
        })
    }

    /// Attempts to construct a [`VortexTopKScanExec`] replacing `SortExec(fetch)`
    /// (and optional folded `ProjectionExec`) over a Vortex-backed `FileScanConfig`.
    ///
    /// When `output_projection` is `Some((output_schema, output_col_indices))`,
    /// each `output_col_indices[c]` is the column index in `scan_schema` emitted
    /// as column `c` of `output_schema`. Phase 2 then pushes down ONLY those
    /// projected columns (skipping unused sort keys), and if every projected
    /// column is already a sort key, Phase 2 is skipped completely.
    ///
    /// Returns `None` when `fetch == 0`, `fetch > MAX_TOP_K_SCAN_FETCH`,
    /// `table_partition_cols` is non-empty, `output_col_count <= sort_col_count + 1`
    /// (narrow projections stay on DataFusion's vectorized `SortExec(fetch=K)`),
    /// any sort expression is not a simple comparable [`Column`], or Phase 1/2
    /// projection pushdown is rejected.
    #[must_use]
    pub(crate) fn try_new(
        sort_exprs: LexOrdering,
        fetch: usize,
        file_scan_config: FileScanConfig,
        vortex_source: VortexSource,
        scan_schema: SchemaRef,
        output_projection: Option<(SchemaRef, Vec<usize>)>,
    ) -> Option<Self> {
        if fetch == 0 || fetch > MAX_TOP_K_SCAN_FETCH {
            return None;
        }
        if !file_scan_config.table_partition_cols().is_empty() {
            return None;
        }
        if sort_exprs.is_empty() {
            return None;
        }

        let has_folded_projection = output_projection.is_some();
        let (output_schema, output_col_indices) =
            if let Some((out_schema, indices)) = output_projection {
                if out_schema.fields().len() != indices.len() || indices.is_empty() {
                    return None;
                }
                for (out_pos, &scan_idx) in indices.iter().enumerate() {
                    let scan_field = scan_schema.fields().get(scan_idx)?;
                    if out_schema.field(out_pos).data_type() != scan_field.data_type() {
                        return None;
                    }
                }
                (out_schema, indices)
            } else {
                let indices = (0..scan_schema.fields().len()).collect();
                (Arc::clone(&scan_schema), indices)
            };

        if output_schema.fields().len() <= sort_exprs.len() + 1 {
            return None;
        }

        // Map each sort expression to its column index in `scan_schema` and
        // deduplicate narrow Phase 1 columns.
        let mut narrow_scan_cols: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut narrow_types: Vec<DataType> = Vec::with_capacity(sort_exprs.len());
        let mut sort_narrow_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut sort_options: Vec<SortOptions> = Vec::with_capacity(sort_exprs.len());
        let mut sort_scan_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());

        for se in &sort_exprs {
            let col = (se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let scan_idx = col.index();
            let field = scan_schema.fields().get(scan_idx)?;
            let dt = field.data_type();
            if !is_supported_sort_type(dt) {
                return None;
            }
            let narrow_idx = if let Some(pos) = narrow_scan_cols.iter().position(|&c| c == scan_idx)
            {
                pos
            } else {
                let pos = narrow_scan_cols.len();
                narrow_scan_cols.push(scan_idx);
                narrow_types.push(dt.clone());
                pos
            };
            sort_narrow_indices.push(narrow_idx);
            sort_options.push(se.options);
            sort_scan_indices.push(scan_idx);
        }

        // Check if every projected output column is covered by a sort key (skip Phase 2!).
        let mut direct_map = Vec::with_capacity(output_col_indices.len());
        let mut can_skip_phase2 = true;
        for &scan_idx in &output_col_indices {
            if let Some(sort_pos) = sort_scan_indices.iter().position(|&s| s == scan_idx) {
                direct_map.push(sort_pos);
            } else {
                can_skip_phase2 = false;
                break;
            }
        }
        let direct_emit_map = can_skip_phase2.then_some(direct_map);

        // Build Phase 1 narrow projection: `[sort_cols..., row_index()]`.
        let mut proj_exprs: Vec<ProjectionExpr> = Vec::with_capacity(narrow_scan_cols.len() + 1);
        for &scan_idx in &narrow_scan_cols {
            let field = scan_schema.field(scan_idx);
            proj_exprs.push(ProjectionExpr::new(
                Arc::new(Column::new(field.name(), scan_idx)),
                field.name().clone(),
            ));
        }
        proj_exprs.push(ProjectionExpr::new(
            vortex_datafusion::row_index(),
            ROW_INDEX_COL_NAME,
        ));
        let narrow_proj = ProjectionExprs::from(proj_exprs);
        let phase1_file_source = vortex_source.try_pushdown_projection(&narrow_proj).ok()??;
        let phase1_source = phase1_file_source.downcast_ref::<VortexSource>()?.clone();

        let mut phase1_config = file_scan_config.clone();
        phase1_config.file_source = Arc::new(phase1_source.clone());

        // Build predicate-free Phase 2 source projected strictly to the output columns.
        let base_phase2_source = vortex_source.without_predicates();
        let (phase2_source, phase2_config, phase2_col_remap) = if has_folded_projection
            && direct_emit_map.is_none()
        {
            let mut unique_out_scan_cols: Vec<usize> = Vec::with_capacity(output_col_indices.len());
            let mut remap: Vec<usize> = Vec::with_capacity(output_col_indices.len());
            for &scan_idx in &output_col_indices {
                let pos = if let Some(existing) =
                    unique_out_scan_cols.iter().position(|&c| c == scan_idx)
                {
                    existing
                } else {
                    let p = unique_out_scan_cols.len();
                    unique_out_scan_cols.push(scan_idx);
                    p
                };
                remap.push(pos);
            }
            let p2_exprs: Vec<ProjectionExpr> = unique_out_scan_cols
                .iter()
                .map(|&scan_idx| {
                    let field = scan_schema.field(scan_idx);
                    ProjectionExpr::new(
                        Arc::new(Column::new(field.name(), scan_idx)),
                        field.name().clone(),
                    )
                })
                .collect();
            let p2_proj = ProjectionExprs::from(p2_exprs);
            let p2_file_source = base_phase2_source
                .try_pushdown_projection(&p2_proj)
                .ok()??;
            let p2_source = p2_file_source.downcast_ref::<VortexSource>()?.clone();
            let mut p2_config = file_scan_config.clone();
            p2_config.file_source = Arc::new(p2_source.clone());
            (p2_source, p2_config, Some(remap))
        } else {
            let mut p2_config = file_scan_config.clone();
            p2_config.file_source = Arc::new(base_phase2_source.clone());
            (base_phase2_source, p2_config, None)
        };

        // Preserve only the leading prefix of `sort_exprs` still present in `output_schema`.
        let output_ordering = if has_folded_projection {
            let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
            for (se, &scan_idx) in sort_exprs.iter().zip(&sort_scan_indices) {
                if let Some(out_pos) = output_col_indices.iter().position(|&c| c == scan_idx) {
                    let out_name = output_schema.field(out_pos).name();
                    remapped_sort.push(PhysicalSortExpr::new(
                        Arc::new(Column::new(out_name, out_pos)),
                        se.options,
                    ));
                } else {
                    break;
                }
            }
            LexOrdering::new(remapped_sort)
        } else {
            Some(sort_exprs.clone())
        };

        let eq_props = match &output_ordering {
            Some(ord) => {
                EquivalenceProperties::new_with_orderings(Arc::clone(&output_schema), [ord.clone()])
            }
            None => EquivalenceProperties::new(Arc::clone(&output_schema)),
        };
        let properties = Arc::new(PlanProperties::new(
            eq_props,
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));

        let spec = Arc::new(TopKScanSpec {
            file_scan_config,
            phase1_source,
            phase1_config,
            phase2_source,
            phase2_config,
            phase2_col_remap,
            output_schema,
            sort_exprs,
            output_ordering,
            sort_options: Arc::from(sort_options),
            sort_narrow_indices,
            narrow_types,
            direct_emit_map,
            fetch,
        });

        Some(Self { spec, properties })
    }

    /// Returns the underlying [`FileScanConfig`] so `OracleQueryScanStats`
    /// captures scan telemetry identically to `DataSourceExec` and `VortexAggregateExec`.
    #[must_use]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns `true` when all output columns are covered by the sort keys and
    /// Phase 2 late materialization is skipped completely.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn skips_phase2(&self) -> bool {
        self.spec.direct_emit_map.is_some()
    }

    /// Executes Phase 1 (parallel narrow Top-K scan) and Phase 2 (late
    /// materialization of `<= fetch` winning rows, skipped when `direct_emit_map`
    /// covers all projected columns).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if object-store resolution, Vortex scan
    /// execution, memory reservation, or Phase 2 batch interleaving fails.
    async fn run_top_k(
        spec: Arc<TopKScanSpec>,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<RecordBatch> {
        let pool = context.memory_pool();
        let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
            .unwrap_or_default();
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase1_source,
            attempt_cancel.clone(),
            Some(Arc::clone(pool)),
        );
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase2_source,
            attempt_cancel,
            Some(Arc::clone(pool)),
        );
        let decoded_onpair_cache = context
            .session_config()
            .get_extension::<DecodedOnPairCache>();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;

        // Deduplicate physical files across file_groups/ranges for Phase 2 and share one
        // query-scoped `ScanCache` per physical file across its Phase 1 morsels.
        let mut unique_files: Vec<PartitionedFile> = Vec::new();
        let mut file_caches: Vec<vortex::layout::scan::v2::ScanCache> = Vec::new();
        let mut path_to_idx: HashMap<String, u32> = HashMap::new();
        let mut morsels: Vec<std::sync::Mutex<Option<TopKMorsel>>> = Vec::new();
        for (group_idx, group) in spec.file_scan_config.file_groups.iter().enumerate() {
            for file in group.iter() {
                let loc = file.object_meta.location.to_string();
                let file_idx = if let Some(&idx) = path_to_idx.get(&loc) {
                    idx
                } else {
                    let idx = u32::try_from(unique_files.len()).map_err(|_| {
                        DataFusionError::Execution("file count exceeds u32".to_owned())
                    })?;
                    let mut clean = file.clone();
                    clean.range = None;
                    let _ = std::mem::take(&mut clean.extensions);
                    unique_files.push(clean);
                    file_caches.push(vortex::layout::scan::v2::ScanCache::default());
                    path_to_idx.insert(loc, idx);
                    idx
                };
                let mut morsel_file = file.clone();
                morsel_file
                    .extensions
                    .insert(file_caches[file_idx as usize].clone());
                morsels.push(std::sync::Mutex::new(Some(TopKMorsel {
                    group_idx,
                    file: morsel_file,
                    file_idx,
                })));
            }
        }

        if morsels.is_empty() {
            return Ok(RecordBatch::new_empty(Arc::clone(&spec.output_schema)));
        }

        let worker_count = context
            .session_config()
            .target_partitions()
            .max(1)
            .min(morsels.len());
        let morsels = Arc::new(morsels);
        let cursor = Arc::new(AtomicUsize::new(0));
        let needed_cols: Arc<[usize]> =
            Arc::from((0..=spec.narrow_types.len()).collect::<Vec<_>>());

        // Structured cancellation: dropping `join_set` on early error or query
        // cancellation immediately aborts all sibling Phase 1 workers.
        let mut join_set = tokio::task::JoinSet::new();
        for _ in 0..worker_count {
            let spec_w = Arc::clone(&spec);
            let morsels_w = Arc::clone(&morsels);
            let cursor_w = Arc::clone(&cursor);
            let store_w = Arc::clone(&object_store);
            let needed_w = Arc::clone(&needed_cols);
            let pool_w = Arc::clone(pool);
            let cache_w = decoded_onpair_cache.clone();
            join_set.spawn(async move {
                run_phase1_worker(
                    spec_w, morsels_w, cursor_w, store_w, needed_w, pool_w, cache_w,
                )
                .await
            });
        }

        // Merge per-worker bounded heaps into one global Top-K heap, charging the
        // heap backing buffer before allocation so large LIMITs respect the pool.
        let mut global_res = TrackedReservation::new("VortexTopKScanExec[global_heap]", pool);
        let initial_global_backing = spec
            .fetch
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>());
        global_res.sync_exact(initial_global_backing)?;
        let mut global_heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(spec.fetch + 1);
        let mut global_bytes = 0usize;

        while let Some(joined) = join_set.join_next().await {
            let (worker_entries, worker_res) = joined.map_err(|e| {
                DataFusionError::Execution(format!("top-k worker join error: {e}"))
            })??;
            for entry in worker_entries {
                if global_heap.len() < spec.fetch {
                    global_bytes = global_bytes.saturating_add(entry.heap_bytes());
                    global_heap.push(entry);
                } else if let Some(worst) = global_heap.peek()
                    && entry.cmp_order(worst) == Ordering::Less
                {
                    let evicted = global_heap.pop().expect("non-empty heap");
                    global_bytes = global_bytes
                        .saturating_sub(evicted.heap_bytes())
                        .saturating_add(entry.heap_bytes());
                    global_heap.push(entry);
                }
            }
            drop(worker_res);
            let global_total = global_bytes.saturating_add(
                global_heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            );
            global_res.sync(global_total)?;
        }

        let winners = global_heap.into_sorted_vec();
        let winners_total = global_bytes.saturating_add(
            winners
                .capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        );
        global_res.sync_exact(winners_total)?;
        if winners.is_empty() {
            return Ok(RecordBatch::new_empty(Arc::clone(&spec.output_schema)));
        }

        // Skip Phase 2 when projected_cols ⊆ sort_cols!
        if let Some(direct_map) = &spec.direct_emit_map {
            let batch = emit_direct_from_winners(&winners, direct_map, &spec.output_schema)?;
            let mut emit_res = TrackedReservation::new("VortexTopKScanExec[direct_emit]", pool);
            emit_res.sync_exact(batch.get_array_memory_size())?;
            drop(winners);
            drop(global_res);
            drop(emit_res);
            return Ok(batch);
        }

        // Phase 2: fetch ONLY the `<= K` winning rows (and ONLY projected output
        // columns) from each touched physical file, charging retained batches
        // and interleaved output to `MemoryPool`.
        let winners_len = winners.len();
        let mut by_file: HashMap<u32, Vec<(u64, usize)>> = HashMap::new();
        for (rank_pos, entry) in winners.iter().enumerate() {
            by_file
                .entry(entry.file_idx)
                .or_default()
                .push((entry.row_idx, rank_pos));
        }
        drop(winners);
        drop(global_res);

        let opener = spec.phase2_source.create_file_opener(
            Arc::clone(&object_store),
            &spec.phase2_config,
            0,
        )?;

        let mut phase2_res = TrackedReservation::new("VortexTopKScanExec[phase2_fetch]", pool);
        let mut fetched_batches: Vec<RecordBatch> = Vec::with_capacity(by_file.len());
        let mut interleave_idx: Vec<(usize, usize)> = vec![(0, 0); winners_len];
        let mut retained_bytes = interleave_idx
            .capacity()
            .saturating_mul(size_of::<(usize, usize)>());
        phase2_res.sync_exact(retained_bytes)?;

        for (file_idx, mut row_ranks) in by_file {
            row_ranks.sort_unstable_by_key(|&(row_idx, _)| row_idx);
            let sorted_indices: Vec<u64> = row_ranks.iter().map(|&(r, _)| r).collect();
            let strict = StrictSortedBuffer::try_new(Buffer::from(sorted_indices))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let selection = Selection::IncludeByIndex(strict);
            let mut file = unique_files[file_idx as usize].clone();
            file.range = None;
            let _ = std::mem::take(&mut file.extensions);
            let file = file.with_extension(VortexAccessPlan::default().with_selection(selection));

            let mut stream = opener.open(file)?.await?;
            let mut file_batches: Vec<RecordBatch> = Vec::new();
            let mut file_batches_bytes = 0usize;
            while let Some(batch) = stream.next().await {
                let b = batch?;
                if b.num_rows() > 0 {
                    file_batches_bytes =
                        file_batches_bytes.saturating_add(b.get_array_memory_size());
                    phase2_res.sync_exact(retained_bytes.saturating_add(file_batches_bytes))?;
                    file_batches.push(b);
                }
            }
            let combined = if file_batches.len() == 1 {
                file_batches.pop().expect("single batch")
            } else if let Some(first) = file_batches.first() {
                // Pre-charge estimated concatenated batch size alongside `file_batches`
                // while both are live, then sync to exact retained size after drop.
                phase2_res.sync_exact(
                    retained_bytes.saturating_add(file_batches_bytes.saturating_mul(2)),
                )?;
                let batch_schema = first.schema();
                concat_batches(&batch_schema, &file_batches)?
            } else {
                return Err(DataFusionError::Execution(format!(
                    "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got 0",
                    row_ranks.len()
                )));
            };
            drop(file_batches);
            retained_bytes = retained_bytes.saturating_add(combined.get_array_memory_size());
            phase2_res.sync_exact(retained_bytes)?;

            if combined.num_rows() != row_ranks.len() {
                return Err(DataFusionError::Execution(format!(
                    "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got {}",
                    row_ranks.len(),
                    combined.num_rows()
                )));
            }
            let batch_idx = fetched_batches.len();
            for (local_row, &(_, rank_pos)) in row_ranks.iter().enumerate() {
                interleave_idx[rank_pos] = (batch_idx, local_row);
            }
            fetched_batches.push(combined);
        }

        // Pre-charge peak memory for interleaved output alongside `fetched_batches`.
        phase2_res.sync_exact(retained_bytes.saturating_mul(2))?;
        let batch_refs: Vec<&RecordBatch> = fetched_batches.iter().collect();
        let interleaved = interleave_record_batch(&batch_refs, &interleave_idx)?;
        drop(fetched_batches);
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
        phase2_res.sync_exact(result.get_array_memory_size())?;
        drop(phase2_res);
        Ok(result)
    }
}

/// Executes one Phase 1 work-stealing worker, returning its bounded Top-K
/// candidate entries and retained [`TrackedReservation`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if opening or decoding a Vortex scan batch
/// fails or if reserving worker heap memory exceeds the pool limit.
async fn run_phase1_worker(
    spec: Arc<TopKScanSpec>,
    morsels: Arc<Vec<std::sync::Mutex<Option<TopKMorsel>>>>,
    cursor: Arc<AtomicUsize>,
    object_store: Arc<dyn object_store::ObjectStore>,
    needed_cols: Arc<[usize]>,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
) -> DataFusionResult<(Vec<HeapEntry>, TrackedReservation)> {
    let mut ctx = spec.phase1_source.vortex_session().create_execution_ctx();
    let shared_dicts =
        SharedBorrowedDictRegistry::with_onpair_cache(&pool, false, decoded_onpair_cache);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut tracked = TrackedReservation::new("VortexTopKScanExec[phase1_worker]", &pool);
    let initial_worker_backing = spec
        .fetch
        .saturating_add(1)
        .saturating_mul(std::mem::size_of::<HeapEntry>());
    tracked.sync_exact(initial_worker_backing)?;
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(spec.fetch + 1);
    let mut heap_bytes = 0usize;

    loop {
        let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(slot) = morsels.get(idx) else {
            break;
        };
        let Some(morsel) = slot
            .lock()
            .map_err(|_| DataFusionError::Execution("top-k morsel slot lock poisoned".to_owned()))?
            .take()
        else {
            continue;
        };
        let open_fut = spec.phase1_source.open_scan_batches(
            Arc::clone(&object_store),
            &spec.phase1_config,
            morsel.group_idx,
            morsel.file.clone(),
        )?;
        let mut stream = open_fut.await?;
        while let Some(item) = stream.next().await {
            let batch = item?;
            let segs = peel_scan_batch(batch, &needed_cols, &mut ctx)?;
            for seg in &segs {
                if seg.len == 0 {
                    continue;
                }
                let row_idx_col = seg.columns.last().expect("row_index column present");
                let row_indices = extract_row_indices(row_idx_col, seg.len, &mut ctx)?;
                let mut scratch = WorkerScratch {
                    dict_cache: &mut dict_cache,
                    shared_dicts: &shared_dicts,
                    shared_eval: None,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    ctx: &mut ctx,
                };

                ingest_general_segment(
                    seg,
                    &row_indices,
                    morsel.file_idx,
                    &spec,
                    &mut heap,
                    &mut heap_bytes,
                    &mut scratch,
                )?;
                let total_bytes = heap_bytes
                    .saturating_add(
                        heap.capacity()
                            .saturating_mul(std::mem::size_of::<HeapEntry>()),
                    )
                    .saturating_add(arena.allocated_bytes())
                    .saturating_add(dict_cache.allocated_bytes());
                tracked.sync(total_bytes)?;
            }
        }
    }

    dict_cache.clear();
    drop(arena);
    let entries = heap.into_vec();
    let retained_bytes = heap_bytes.saturating_add(
        entries
            .capacity()
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    );
    tracked.sync_exact(retained_bytes)?;
    Ok((entries, tracked))
}

/// General multi-column / primitive / string segment ingestion.
///
/// Compares the primary sort key against `heap.peek()` using a zero-allocation
/// borrowed comparison FIRST so [`read_sort_val`] (including `Vec<u8>`
/// allocations for string/binary keys) and tie-break columns are read ONLY when
/// a row actually beats or ties the current Top-K threshold.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading or decoding a sort-key value fails.
fn ingest_general_segment(
    seg: &super::vector::DecodedSegment,
    row_indices: &[u64],
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<()> {
    let fetch = spec.fetch;
    let primary_narrow = spec.sort_narrow_indices[0];
    let primary_dt = &spec.narrow_types[primary_narrow];
    let primary_opts = spec.sort_options[0];
    let num_sort_cols = spec.sort_options.len();

    for (r, &row_idx) in row_indices.iter().enumerate() {
        if heap.len() >= fetch
            && let Some(worst) = heap.peek()
        {
            let ord = cmp_col_row_against_sort_val(
                &seg.columns[primary_narrow],
                primary_dt,
                r,
                &worst.keys[0],
                primary_opts,
                scratch,
            )?;
            if ord == Ordering::Greater {
                continue;
            }
            if ord == Ordering::Equal
                && num_sort_cols == 1
                && (file_idx, row_idx) >= (worst.file_idx, worst.row_idx)
            {
                continue;
            }
        }
        let mut keys = Vec::with_capacity(num_sort_cols);
        for s_idx in 0..num_sort_cols {
            let ni = spec.sort_narrow_indices[s_idx];
            let dt = &spec.narrow_types[ni];
            keys.push(read_sort_val(&seg.columns[ni], dt, r, scratch)?);
        }
        let candidate = HeapEntry {
            keys,
            options: Arc::clone(&spec.sort_options),
            file_idx,
            row_idx,
        };
        push_bounded_heap(heap, heap_bytes, candidate, fetch);
    }
    Ok(())
}

/// Compares an optional borrowed row value against a stored [`SortVal`] under
/// SQL `SortOptions` (`descending`, `nulls_first`).
#[inline]
fn cmp_opt_against_sort_val<T>(
    row_val: Option<T>,
    other: &SortVal,
    opts: SortOptions,
    cmp_non_null: impl FnOnce(T, &SortVal) -> Ordering,
) -> Ordering {
    match (row_val, other) {
        (None, SortVal::Null) => Ordering::Equal,
        (None, _) => {
            if opts.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), SortVal::Null) => {
            if opts.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(v), other) => {
            let raw = cmp_non_null(v, other);
            if opts.descending { raw.reverse() } else { raw }
        }
    }
}

/// Compares a single row value in `col` against `other` under `opts` without
/// allocating owned [`SortVal::Bytes`] buffers.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails or `dt` is unsupported.
#[inline]
fn cmp_col_row_against_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    other: &SortVal,
    opts: SortOptions,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<Ordering> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            let val = read_i64_col_row(col, row, scratch.dict_cache, scratch.ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::I64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let val = read_u64_col_row(col, row, scratch.dict_cache, scratch.ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::U64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Float32 | DataType::Float64 => {
            let val = read_f64_col_row(col, row, scratch.dict_cache, scratch.ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::F64(y) => x.total_cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Boolean => {
            let val = if col_is_valid_row(col, row, scratch)? {
                match col {
                    VortexColumn::ArrowFallback { array, offset, .. } => {
                        let b = array
                            .as_any()
                            .downcast_ref::<arrow::array::BooleanArray>()
                            .ok_or_else(|| {
                                DataFusionError::Execution("expected BooleanArray".to_owned())
                            })?;
                        Some(b.value(*offset + row))
                    }
                    VortexColumn::Constant { scalar, .. } => {
                        scalar.as_bool_opt().and_then(|b| b.value())
                    }
                    _ => {
                        return Err(DataFusionError::Execution(
                            "unsupported Boolean column representation in VortexTopKScanExec"
                                .to_owned(),
                        ));
                    }
                }
            } else {
                None
            };
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::Bool(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                let opt = read_arrow_bytes(array.as_ref(), *offset + row);
                Ok(cmp_opt_against_sort_val(opt, other, opts, |x, o| match o {
                    SortVal::Bytes(y) => x.cmp(y.as_slice()),
                    _ => Ordering::Equal,
                }))
            }
            VortexColumn::Constant { scalar, .. } => {
                let ord = if scalar.is_null() {
                    cmp_opt_against_sort_val::<&[u8]>(None, other, opts, |_, _| Ordering::Equal)
                } else if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
                    cmp_opt_against_sort_val(Some(s.as_bytes()), other, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    })
                } else if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
                    cmp_opt_against_sort_val(Some(b.as_slice()), other, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    })
                } else {
                    cmp_opt_against_sort_val::<&[u8]>(None, other, opts, |_, _| Ordering::Equal)
                };
                Ok(ord)
            }
            _ => {
                let (gs, _) = read_str_col_row(col, row, scratch)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                Ok(store.with_bytes(gs, |opt| {
                    cmp_opt_against_sort_val(opt, other, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    })
                }))
            }
        },
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Pushes `candidate` into bounded max-heap `heap` (`len <= fetch`), updating `heap_bytes`.
#[inline]
fn push_bounded_heap(
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    candidate: HeapEntry,
    fetch: usize,
) {
    if heap.len() < fetch {
        *heap_bytes = heap_bytes.saturating_add(candidate.heap_bytes());
        heap.push(candidate);
    } else if let Some(worst) = heap.peek()
        && candidate.cmp_order(worst) == Ordering::Less
    {
        let evicted = heap.pop().expect("non-empty heap");
        *heap_bytes = heap_bytes
            .saturating_sub(evicted.heap_bytes())
            .saturating_add(candidate.heap_bytes());
        heap.push(candidate);
    }
}

/// Extracts the non-null `u64` physical row indices from the synthetic `#row_idx` column.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a row index fails or produces `NULL`.
fn extract_row_indices(
    col: &VortexColumn,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Vec<u64>> {
    match col {
        VortexColumn::Primitive { array, offset, .. }
            if array.ptype() == vortex::dtype::PType::U64 =>
        {
            Ok(array.as_slice::<u64>()[*offset..*offset + len].to_vec())
        }
        VortexColumn::PackedPrimitive { .. } => {
            let mut out = Vec::with_capacity(len);
            let mut valid = Vec::new();
            let mut dummy_cache = DictValuesCache::default();
            let has_nulls = super::vector::resolve_u64_segment(
                col,
                len,
                &mut dummy_cache,
                ctx,
                &mut out,
                &mut valid,
            )?;
            if has_nulls {
                return Err(DataFusionError::Execution(
                    "row_index() produced NULL".to_owned(),
                ));
            }
            Ok(out)
        }
        _ => {
            let mut out = Vec::with_capacity(len);
            let mut dummy_cache = DictValuesCache::default();
            for r in 0..len {
                let v = read_u64_col_row(col, r, &mut dummy_cache, ctx)?.ok_or_else(|| {
                    DataFusionError::Execution("row_index() produced NULL".to_owned())
                })?;
                out.push(v);
            }
            Ok(out)
        }
    }
}

/// Reads a single row value from `col` as a [`SortVal`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails or `dt` is unsupported.
fn read_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<SortVal> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            Ok(read_i64_col_row(col, row, scratch.dict_cache, scratch.ctx)?
                .map_or(SortVal::Null, SortVal::I64))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            Ok(read_u64_col_row(col, row, scratch.dict_cache, scratch.ctx)?
                .map_or(SortVal::Null, SortVal::U64))
        }
        DataType::Float32 | DataType::Float64 => {
            Ok(read_f64_col_row(col, row, scratch.dict_cache, scratch.ctx)?
                .map_or(SortVal::Null, SortVal::F64))
        }
        DataType::Boolean => {
            if !col_is_valid_row(col, row, scratch)? {
                return Ok(SortVal::Null);
            }
            match col {
                VortexColumn::ArrowFallback { array, offset, .. } => {
                    let b = array
                        .as_any()
                        .downcast_ref::<arrow::array::BooleanArray>()
                        .ok_or_else(|| {
                            DataFusionError::Execution("expected BooleanArray".to_owned())
                        })?;
                    Ok(SortVal::Bool(b.value(*offset + row)))
                }
                VortexColumn::Constant { scalar, .. } => Ok(scalar
                    .as_bool_opt()
                    .and_then(|b| b.value())
                    .map_or(SortVal::Null, SortVal::Bool)),
                _ => Err(DataFusionError::Execution(
                    "unsupported Boolean column representation in VortexTopKScanExec".to_owned(),
                )),
            }
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => {
            let (gs, _) = read_str_col_row(col, row, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            Ok(store.with_bytes(gs, |opt| {
                opt.map_or(SortVal::Null, |b| SortVal::Bytes(b.to_vec()))
            }))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Emits the final sorted [`RecordBatch`] directly from Phase 1 winners when
/// `projected_cols ⊆ sort_cols` (skipping Phase 2 completely).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 validation or `RecordBatch` construction fails.
fn emit_direct_from_winners(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(output_schema.fields().len());
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        columns.push(build_array_from_sort_vals(winners, sort_pos, dt)?);
    }
    RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Builds one Arrow column array from `winners[..].keys[sort_pos]`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if a UTF-8 sort value is invalid or `dt` is unsupported.
fn build_array_from_sort_vals(
    winners: &[HeapEntry],
    sort_pos: usize,
    dt: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = winners.len();
    macro_rules! emit_i64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::I64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_u64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::U64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 sort value: {e}"))
                        })?;
                        b.append_value(s);
                    }
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => b.append_value(bytes),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Int8 => emit_i64!(Int8Builder::with_capacity(n), |v| i8::try_from(v)
            .unwrap_or(0)),
        DataType::Int16 => emit_i64!(Int16Builder::with_capacity(n), |v| i16::try_from(v)
            .unwrap_or(0)),
        DataType::Int32 => emit_i64!(Int32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Int64 => emit_i64!(Int64Builder::with_capacity(n), |v| v),
        DataType::Date32 => emit_i64!(Date32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Date64 => emit_i64!(Date64Builder::with_capacity(n), |v| v),
        DataType::UInt8 => emit_u64!(UInt8Builder::with_capacity(n), |v| u8::try_from(v)
            .unwrap_or(0)),
        DataType::UInt16 => emit_u64!(UInt16Builder::with_capacity(n), |v| u16::try_from(v)
            .unwrap_or(0)),
        DataType::UInt32 => emit_u64!(UInt32Builder::with_capacity(n), |v| u32::try_from(v)
            .unwrap_or(0)),
        DataType::UInt64 => emit_u64!(UInt64Builder::with_capacity(n), |v| v),
        DataType::Float32 => {
            let mut b = Float32Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_option(num_traits::ToPrimitive::to_f32(v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bool(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_i64!(
                TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_i64!(
                TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_i64!(
                TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_i64!(
                TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Utf8 => emit_utf8!(StringBuilder::with_capacity(n, n * 16)),
        DataType::LargeUtf8 => emit_utf8!(LargeStringBuilder::with_capacity(n, n * 16)),
        DataType::Utf8View => emit_utf8!(StringViewBuilder::with_capacity(n)),
        DataType::Binary => emit_bin!(BinaryBuilder::with_capacity(n, n * 16)),
        DataType::LargeBinary => emit_bin!(LargeBinaryBuilder::with_capacity(n, n * 16)),
        DataType::BinaryView => emit_bin!(BinaryViewBuilder::with_capacity(n)),
        other => Err(DataFusionError::Execution(format!(
            "unsupported direct-emit sort data type: {other:?}"
        ))),
    }
}

impl Debug for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VortexTopKScanExec")
            .field("fetch", &self.spec.fetch)
            .field("sort_exprs", &self.spec.sort_exprs)
            .field("skip_phase2", &self.spec.direct_emit_map.is_some())
            .finish_non_exhaustive()
    }
}

impl DisplayAs for VortexTopKScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "VortexTopKScanExec: fetch={}, sort=[{}], skip_phase2={}",
            self.spec.fetch,
            self.spec.sort_exprs,
            self.spec.direct_emit_map.is_some()
        )
    }
}

impl Display for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_as(DisplayFormatType::Default, f)
    }
}

impl ExecutionPlan for VortexTopKScanExec {
    fn name(&self) -> &'static str {
        "VortexTopKScanExec"
    }

    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.spec.output_schema)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        if let Some(ord) = &self.spec.output_ordering {
            for se in ord {
                if f(&se.expr)? == TreeNodeRecursion::Stop {
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if !children.is_empty() {
            return Err(DataFusionError::Plan(
                "VortexTopKScanExec expects 0 children".to_owned(),
            ));
        }
        Ok(self)
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        if partition != 0 {
            return Err(DataFusionError::Execution(format!(
                "VortexTopKScanExec only has partition 0, got {partition}"
            )));
        }
        let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
            .unwrap_or_default();
        crate::oracle::vortex_scan::bind_plan_attempt_context(
            self,
            attempt_cancel,
            Some(Arc::clone(context.memory_pool())),
        );
        let spec = Arc::clone(&self.spec);
        let schema = Arc::clone(&self.spec.output_schema);
        let fut = async move { Self::run_top_k(spec, context).await };
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            futures_util::stream::once(fut),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::physical_plan::{collect, displayable};

    use super::super::planner::fuse_vortex_plans;
    use super::super::tests::setup_vortex_table;

    fn make_top_k_batches() -> Vec<RecordBatch> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, true),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("extra_payload", DataType::Utf8, true),
            Field::new("region", DataType::Utf8, true),
        ]));

        let batch1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(30),
                    Some(10),
                    None,
                    Some(10),
                    Some(20),
                    Some(5),
                    Some(10),
                    Some(40),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("delta"),
                    Some("bravo"),
                    Some("null-time-1"),
                    Some("alpha"),
                    None,
                    Some("echo"),
                    None,
                    Some("foxtrot"),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("p-30-d"),
                    Some("p-10-b"),
                    Some("p-null-1"),
                    Some("p-10-a"),
                    Some("p-20-null"),
                    Some("p-5-e"),
                    Some("p-10-null"),
                    Some("p-40-f"),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("us-east"),
                    Some("eu-west"),
                    Some("ap-south"),
                    Some("us-west"),
                    Some("us-east"),
                    Some("eu-west"),
                    Some("ap-south"),
                    Some("us-west"),
                ])),
            ],
        )
        .expect("batch1");

        let batch2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(10),
                    Some(1),
                    None,
                    Some(5),
                    Some(20),
                    Some(10),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("charlie"),
                    Some("aardvark"),
                    Some("null-time-2"),
                    Some("alpha"),
                    Some("golf"),
                    Some("abacus"),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("p-10-c"),
                    Some("p-1-a"),
                    Some("p-null-2"),
                    Some("p-5-a"),
                    Some("p-20-g"),
                    Some("p-10-ab"),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("eu-west"),
                    Some("us-east"),
                    Some("us-west"),
                    Some("ap-south"),
                    Some("eu-west"),
                    Some("us-east"),
                ])),
            ],
        )
        .expect("batch2");

        vec![batch1, batch2]
    }

    async fn run_and_compare(
        ctx: &datafusion::prelude::SessionContext,
        sql: &str,
    ) -> (Arc<dyn ExecutionPlan>, RecordBatch, RecordBatch) {
        let ref_plan = ctx
            .sql(sql)
            .await
            .expect("plan ref sql")
            .create_physical_plan()
            .await
            .expect("ref physical plan");
        let ref_batches = collect(Arc::clone(&ref_plan), ctx.task_ctx())
            .await
            .expect("collect reference");
        let ref_combined =
            concat_batches(&ref_plan.schema(), &ref_batches).expect("concat reference");

        // Create a fresh physical plan for the fused pass: when a narrow
        // projection stays on DataFusion's `SortExec(fetch=K)`, its
        // `TopKDynamicFilters` state is single-use per plan instance.
        let fresh_plan = ctx
            .sql(sql)
            .await
            .expect("plan fused sql")
            .create_physical_plan()
            .await
            .expect("fused physical plan");
        let fused_plan = fuse_vortex_plans(fresh_plan);
        let fused_batches = collect(Arc::clone(&fused_plan), ctx.task_ctx())
            .await
            .expect("collect fused");
        let fused_combined =
            concat_batches(&fused_plan.schema(), &fused_batches).expect("concat fused");

        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "MemoryPool must return to 0 reserved bytes after {sql}"
        );
        (fused_plan, ref_combined, fused_combined)
    }

    /// Returns `true` if `plan` or any descendant is a [`VortexTopKScanExec`].
    fn plan_contains_top_k_scan(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
            return true;
        }
        plan.children().into_iter().any(plan_contains_top_k_scan)
    }

    /// Verifies wide-projection (`output_col_count > sort_col_count + 1`)
    /// `ProjectionExec` peel above `SortExec(fetch=K)` /
    /// `SortPreservingMergeExec(fetch=K)` (including aliased/duplicated
    /// projections), and verifies narrow projections (`<= sort_col_count + 1`)
    /// stay on DataFusion's vectorized `SortExec(fetch=K)` without fusing.
    #[tokio::test]
    async fn top_k_scan_wide_projection_peel_and_narrow_gate() {
        let batches = make_top_k_batches();
        let ctx = setup_vortex_table(&batches, 4, None).await;

        // Wide projection with ProjectionExec peel: 3 output cols > 1 sort col + 1.
        let (wide_plan, wide_ref, wide_fused) = run_and_compare(
            &ctx,
            "SELECT search_phrase, extra_payload, region \
             FROM t ORDER BY event_time DESC NULLS LAST LIMIT 3",
        )
        .await;
        let wide_top_k = wide_plan
            .downcast_ref::<VortexTopKScanExec>()
            .unwrap_or_else(|| {
                panic!(
                    "expected root VortexTopKScanExec after wide ProjectionExec peel, got:\n{}",
                    displayable(wide_plan.as_ref()).indent(true)
                )
            });
        assert!(
            !wide_top_k.skips_phase2(),
            "wide projection materializes non-sort columns in Phase 2"
        );
        assert_eq!(wide_fused.schema(), wide_ref.schema());
        assert_eq!(wide_fused.num_columns(), 3);
        assert_eq!(wide_fused.num_rows(), 3);
        let fused_arr = wide_fused
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        assert_eq!(fused_arr.value(0), "foxtrot");
        assert_eq!(fused_arr.value(1), "delta");
        assert!(fused_arr.is_null(2) || fused_arr.value(2) == "golf");

        // Wide aliased + duplicated output columns projecting out one sort key:
        // 4 output cols > 2 sort cols + 1.
        let (alias_plan, alias_ref, alias_fused) = run_and_compare(
            &ctx,
            "SELECT search_phrase AS p1, extra_payload AS p2, region AS p3, search_phrase AS p4 \
             FROM t ORDER BY event_time DESC NULLS LAST, search_phrase ASC NULLS FIRST LIMIT 4",
        )
        .await;
        assert!(
            alias_plan.downcast_ref::<VortexTopKScanExec>().is_some(),
            "expected wide aliased/duplicated projection to fold into VortexTopKScanExec, got:\n{}",
            displayable(alias_plan.as_ref()).indent(true)
        );
        assert_eq!(alias_fused.schema(), alias_ref.schema());
        assert_eq!(alias_fused.num_rows(), 4);
        for c in 0..alias_ref.num_columns() {
            assert_eq!(alias_fused.column(c).as_ref(), alias_ref.column(c).as_ref());
        }

        // Narrow projections (`output_col_count <= sort_col_count + 1`) must NOT
        // fuse into 2-phase VortexTopKScanExec — they stay on DataFusion's SortExec.
        for narrow_sql in [
            "SELECT search_phrase FROM t ORDER BY event_time DESC NULLS LAST LIMIT 5",
            "SELECT search_phrase FROM t ORDER BY search_phrase ASC NULLS LAST LIMIT 5",
            "SELECT search_phrase FROM t ORDER BY event_time ASC NULLS LAST, search_phrase ASC NULLS LAST LIMIT 6",
            "SELECT event_time, search_phrase FROM t ORDER BY event_time ASC NULLS LAST LIMIT 5",
        ] {
            let (narrow_plan, narrow_ref, narrow_fused) = run_and_compare(&ctx, narrow_sql).await;
            assert!(
                !plan_contains_top_k_scan(&narrow_plan),
                "narrow projection must stay on DataFusion SortExec for {narrow_sql}, got:\n{}",
                displayable(narrow_plan.as_ref()).indent(true)
            );
            assert_eq!(narrow_fused.schema(), narrow_ref.schema());
            assert_eq!(narrow_fused.num_rows(), narrow_ref.num_rows());
        }
    }

    /// Verifies multi-column tie-breaking, `NULLS FIRST` / `NULLS LAST`,
    /// `ASC` / `DESC`, full-row Phase 2 materialization, and `pool.reserved() == 0`
    /// on wide (`output_col_count > sort_col_count + 1`) projections.
    #[tokio::test]
    async fn top_k_scan_tie_breaking_null_ordering_and_pool_release() {
        let batches = make_top_k_batches();
        let ctx = setup_vortex_table(&batches, 4, None).await;

        for sql in [
            "SELECT event_time, search_phrase, extra_payload, region \
             FROM t ORDER BY event_time ASC NULLS FIRST, search_phrase DESC NULLS LAST LIMIT 7",
            "SELECT event_time, search_phrase, extra_payload, region \
             FROM t ORDER BY event_time DESC NULLS LAST, search_phrase ASC NULLS FIRST LIMIT 7",
            "SELECT event_time, search_phrase, extra_payload, region \
             FROM t ORDER BY search_phrase ASC NULLS FIRST, event_time DESC NULLS LAST LIMIT 5",
        ] {
            let (plan, ref_batch, fused_batch) = run_and_compare(&ctx, sql).await;
            assert!(
                plan.downcast_ref::<VortexTopKScanExec>().is_some(),
                "expected VortexTopKScanExec for {sql}, got:\n{}",
                displayable(plan.as_ref()).indent(true)
            );
            assert_eq!(fused_batch.schema(), ref_batch.schema());
            assert_eq!(fused_batch.num_rows(), ref_batch.num_rows());
            for c in 0..ref_batch.num_columns() {
                assert_eq!(
                    fused_batch.column(c).as_ref(),
                    ref_batch.column(c).as_ref(),
                    "column {c} mismatch for {sql}"
                );
            }
        }
    }

    /// Verifies that large-LIMIT Top-K `BinaryHeap` backing storage is charged
    /// to the query `MemoryPool` before allocation, failing cleanly with
    /// `ResourcesExhausted` and leaving `pool.reserved() == 0`.
    #[tokio::test]
    async fn top_k_scan_heap_backing_oom_releases_pool() {
        let batches = make_top_k_batches();
        let ctx = setup_vortex_table(&batches, 4, Some(4_096)).await;

        let df = ctx
            .sql(
                "SELECT event_time, search_phrase, extra_payload, region \
                 FROM t ORDER BY event_time ASC LIMIT 10000",
            )
            .await
            .expect("sql");
        let physical = df.create_physical_plan().await.expect("physical plan");
        let fused = fuse_vortex_plans(physical);
        assert!(
            fused.downcast_ref::<VortexTopKScanExec>().is_some(),
            "expected VortexTopKScanExec"
        );
        let err = collect(fused, ctx.task_ctx())
            .await
            .expect_err("large LIMIT must exhaust tight memory pool");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "all reservations must be released after OOM"
        );
    }
}
