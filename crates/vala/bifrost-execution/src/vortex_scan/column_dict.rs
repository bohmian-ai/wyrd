//! Whole-column code tables for string columns a file stores without a
//! dictionary.
//!
//! Grouping and `MIN`/`MAX` over such a column would hash, or copy and lock,
//! every row's bytes. [`ColumnDictLanes`] instead replaces the column in each
//! scan batch with codes into one [`ColumnDict`] per immutable file object and
//! column, held by the node's [`ImmutableFileCache`], so consumers read the
//! dictionary shape they already read for encoded columns. Whatever a table
//! cannot serve passes through unchanged.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::binary_heap::PeekMut;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{
    FileGroup, FileScanConfig, FileScanConfigBuilder, FileSource as _,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::varbinview::ResolvedViews;
use vortex::array::arrays::{
    ChunkedArray, Dict, DictArray, PrimitiveArray, Struct, StructArray, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray};
use vortex::buffer::{BitBufferMut, Buffer};
use vortex::dtype::DType;
use vortex::layout::scan::v2::partition_row_range;
use vortex::mask::Mask;
use vortex::session::SessionExt as _;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch, VortexSource};

use super::morsel::Morsel;
use super::vector::{peel_chunked_and_slice, visit_chunked_and_slice};
use super::worker_cursor::{WorkerScanCursor, check_cancel};
use super::{
    VortexFrontCodedCacheSession, VortexScanLifecycleSession, charge_entry_decode,
    lookup_cached_opened_vortex_file, vortex_external,
};
use crate::fused::memory::FusedReservation;
use crate::fused::planner::leaf::resolve_file_schema_col_idx;
use crate::storage::dictionary::cache::segment_cache_key_for_meta;
use crate::storage::file_cache::{
    CacheAdmissionError, CacheAdmissionOutcome, ChargedEntry, ColumnDict, ColumnDictKey, FlatDict,
    ImmutableFileCache, RetainedFlatDict, varbin_array_from_retained_flat_dict,
};
use crate::tables::fields::PARQUET_FIELD_ID;

/// Query memory consumer charged for building one table.
pub(crate) const COLUMN_DICT_BUILD: &str = "VortexAggregateExec[column_dict]";

/// Rows sorted at once, bounding the work between two cancellation polls.
const RUN_ROWS: usize = 16_384;

/// Values merged, copied, or recoded between two cancellation polls.
const POLL_VALUES: usize = 4_096;

/// Tables one query has tried to build, shared by its workers.
///
/// A build decodes its whole column, so a refused one is not repeated by the
/// workers that waited for it: the query reads that column as plain values.
pub(crate) struct ColumnDictAttempts(Mutex<(Vec<ColumnDictKey>, FusedReservation)>);

impl ColumnDictAttempts {
    /// Creates the empty record of one query charged to `pool`.
    #[must_use]
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        let charge = FusedReservation::new("VortexAggregateExec[column_dict_attempts]", pool);
        Self(Mutex::new((Vec::new(), charge)))
    }

    /// Records the query's one attempt at `key`.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Declined`] when the query already tried `key` or
    /// its pool refuses the record.
    fn claim(&self, key: ColumnDictKey) -> Result<(), BuildStop> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (tried, charge) = &mut *state;
        // ponytail: linear scan, one per column build; a set if files per query reach 100k.
        if tried.contains(&key) {
            return Err(BuildStop::Declined);
        }
        charge.reserve_list(tried, 1)?;
        tried.push(key);
        Ok(())
    }
}

/// Why a table was not built.
#[derive(Debug)]
enum BuildStop {
    /// The table does not fit or cannot be formed; the scan reads the column
    /// as plain values.
    Declined,
    /// Reading the column failed or the query was cancelled.
    Failed(DataFusionError),
}

impl From<DataFusionError> for BuildStop {
    /// Reads memory refusal as a declined build and any other error as failure.
    fn from(err: DataFusionError) -> Self {
        if matches!(err.find_root(), DataFusionError::ResourcesExhausted(_)) {
            Self::Declined
        } else {
            Self::Failed(err)
        }
    }
}

/// A worker's view of one string column that codes may replace.
struct TargetColumn {
    /// Position of the column in the scan's output.
    scan_idx: usize,
    /// Whether the current file's table has been looked for.
    resolved: bool,
    /// The current file's table, when it has one.
    table: Option<Arc<ChargedEntry<ColumnDict>>>,
}

/// The file a worker is reading.
struct CurrentFile {
    /// The file as first claimed, naming its object and partition values.
    file: PartitionedFile,
    /// Rows in the whole file.
    rows: u64,
}

/// Replaces plain string columns in one worker's scan batches with codes into
/// cached whole-column tables.
pub(crate) struct ColumnDictLanes<'scan> {
    /// Scan source every worker shares.
    source: &'scan VortexSource,
    /// Scan configuration every worker shares.
    config: &'scan FileScanConfig,
    /// Store the scan reads.
    store: Arc<dyn ObjectStore>,
    /// Query pool charged while a table is built.
    pool: Arc<dyn MemoryPool>,
    /// Query cancellation.
    cancel: CancellationToken,
    /// Builds the query has tried.
    attempts: Arc<ColumnDictAttempts>,
    /// Node cache owning the tables.
    cache: Arc<ImmutableFileCache>,
    /// Columns codes may replace.
    columns: Vec<TargetColumn>,
    /// File of the current window, when its rows are known.
    file: Option<CurrentFile>,
    /// File rows the current window has yet to deliver, in order.
    window: Option<Range<u64>>,
}

impl<'scan> ColumnDictLanes<'scan> {
    /// Creates the lanes of one worker for `columns`, given as scan output
    /// positions, or `None` when this scan cannot use tables: it has no such
    /// column, no tenant-bound file cache, or a predicate or limit that leaves
    /// batches holding rows at unknown file positions.
    #[must_use]
    pub(crate) fn try_new(
        (source, config): (&'scan VortexSource, &'scan FileScanConfig),
        columns: impl Iterator<Item = usize>,
        (store, pool): (&Arc<dyn ObjectStore>, &Arc<dyn MemoryPool>),
        cancel: &CancellationToken,
        attempts: &Arc<ColumnDictAttempts>,
    ) -> Option<Self> {
        let session = source.vortex_session();
        session.get_opt::<VortexScanLifecycleSession>()?;
        let cache = session.get_opt::<VortexFrontCodedCacheSession>()?;
        let cache = Arc::clone(&cache.0.immutable_file_cache);
        let unresolved = |scan_idx| TargetColumn {
            scan_idx,
            resolved: false,
            table: None,
        };
        let columns: Vec<_> = columns.map(unresolved).collect();
        if columns.is_empty() || source.predicate().is_some() || config.limit.is_some() {
            return None;
        }
        Some(Self {
            source,
            config,
            store: Arc::clone(store),
            pool: Arc::clone(pool),
            cancel: cancel.clone(),
            attempts: Arc::clone(attempts),
            cache,
            columns,
            file: None,
            window: None,
        })
    }

    /// Notes the window whose batches follow. Tables of the previous file are
    /// released when `file` is another object. A window read out of row order,
    /// or one whose rows cannot be placed, passes its batches through.
    pub(crate) fn start_window(&mut self, file: PartitionedFile, in_row_order: bool) {
        let same = |current: &CurrentFile| current.file.object_meta == file.object_meta;
        if !self.file.as_ref().is_some_and(same) {
            for column in &mut self.columns {
                column.resolved = false;
                column.table = None;
            }
            let session = self.source.vortex_session();
            self.file =
                lookup_cached_opened_vortex_file(session, &self.store, &file).map(|opened| {
                    CurrentFile {
                        file: file.clone(),
                        rows: opened.file().row_count(),
                    }
                });
        }
        let rows = self.file.as_ref().map(|current| current.rows);
        self.window = rows
            .filter(|_| in_row_order)
            .and_then(|rows| window_rows(&file, rows));
    }

    /// Returns `batch` with every target column it carries as plain values
    /// replaced by codes into that column's table, building the table when the
    /// scan covers the whole file and none is cached.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, and any error
    /// reading the column; a refused table is not an error.
    pub(crate) async fn encode(
        &mut self,
        batch: VortexScanBatch,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<VortexScanBatch> {
        let VortexScanBatch::Vortex(array) = batch else {
            return Ok(batch);
        };
        let Some(rows) = self.take_rows(array.len()) else {
            return Ok(VortexScanBatch::Vortex(array));
        };
        let mut leaves = Vec::new();
        peel_chunked_and_slice(&array, 0, array.len(), 0, &mut leaves);
        let mut coded = false;
        for index in 0..self.columns.len() {
            let column = &self.columns[index];
            if !leaves.iter().any(|leaf| is_plain(leaf, column.scan_idx)) {
                continue;
            }
            if !column.resolved {
                let table = self.table(column.scan_idx, ctx).await?;
                self.columns[index].table = table;
                self.columns[index].resolved = true;
            }
            coded |= self.columns[index].table.is_some();
        }
        if !coded {
            return Ok(VortexScanBatch::Vortex(array));
        }
        let mut chunks = Vec::with_capacity(leaves.len());
        for leaf in leaves.iter().filter(|(_, _, len, _)| *len > 0) {
            chunks.push(self.recode(leaf, rows.start)?);
        }
        let array = match chunks.len() {
            1 => chunks.swap_remove(0),
            _ => ChunkedArray::try_new(chunks, array.dtype().clone())
                .map_err(vortex_external)?
                .into_array(),
        };
        Ok(VortexScanBatch::Vortex(array))
    }

    /// Takes the next `len` file rows of the current window, or `None` when
    /// the window's rows are unknown.
    fn take_rows(&mut self, len: usize) -> Option<Range<usize>> {
        let window = self.window.take()?;
        let end = window.start.checked_add(u64::try_from(len).ok()?)?;
        if end > window.end {
            return None;
        }
        self.window = Some(end..window.end);
        Some(usize::try_from(window.start).ok()?..usize::try_from(end).ok()?)
    }

    /// Rebuilds one struct leaf of a batch whose first row is file row
    /// `batch_start`, with codes for the plain columns that have a table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when the leaf is not a struct and
    /// [`DataFusionError::External`] when it cannot be sliced or reassembled.
    fn recode(
        &self,
        leaf: &(ArrayRef, usize, usize, usize),
        batch_start: usize,
    ) -> DataFusionResult<ArrayRef> {
        let (array, offset, len, local_start) = leaf;
        let span = *offset..offset + len;
        let rows = batch_start + local_start..batch_start + local_start + len;
        let fields = array.as_opt::<Struct>().ok_or_else(|| {
            DataFusionError::Internal("scan batch leaf is not a struct".to_owned())
        })?;
        let validity = fields.validity().map_err(vortex_external)?;
        let validity = validity.slice(span.clone()).map_err(vortex_external)?;
        let mut columns = Vec::with_capacity(fields.names().len());
        for index in 0..fields.names().len() {
            let field = fields.unmasked_field(index);
            let target = self.columns.iter().find(|column| column.scan_idx == index);
            columns.push(match target.and_then(|column| column.table.as_ref()) {
                Some(table) if is_plain(leaf, index) => {
                    coded_column(table, rows.clone(), field.dtype())?
                }
                _ => field.slice(span.clone()).map_err(vortex_external)?,
            });
        }
        StructArray::try_new(fields.names().clone(), columns, *len, validity)
            .map(IntoArray::into_array)
            .map_err(vortex_external)
    }

    /// Returns the current file's table for the column at scan position
    /// `scan_idx`, with its fingerprints ready: the cached one, or one built
    /// here when the scan reads every row of the file.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, and any error
    /// reading the column.
    async fn table(
        &self,
        scan_idx: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<ChargedEntry<ColumnDict>>>> {
        let Some(current) = &self.file else {
            return Ok(None);
        };
        let Some(key) = self.key(&current.file, scan_idx) else {
            return Ok(None);
        };
        let entry = if self.scans_whole_file(current) {
            let built = self
                .cache
                .try_get_or_build_column_dict_async(key, Some(&self.cancel), || {
                    self.prepare(key, current, scan_idx, ctx)
                })
                .await;
            match built {
                Ok(CacheAdmissionOutcome::Cached(entry)) => Some(entry),
                Ok(CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused)
                | Err(CacheAdmissionError::Build(BuildStop::Declined)) => None,
                Err(CacheAdmissionError::Build(BuildStop::Failed(err))) => return Err(err),
                Err(CacheAdmissionError::Cancelled) => {
                    check_cancel(&self.cancel)?;
                    None
                }
            }
        } else {
            self.cache.get_column_dict(&key)
        };
        let Some(entry) = entry.filter(|entry| holds_rows(entry.value(), current.rows)) else {
            return Ok(None);
        };
        match entry
            .entry_fp128(Some(&self.cancel))
            .map_err(BuildStop::from)
        {
            Ok(_) => Ok(Some(entry)),
            Err(BuildStop::Declined) => Ok(None),
            Err(BuildStop::Failed(err)) => Err(err),
        }
    }

    /// Names the table of the column at scan position `scan_idx` in `file` by
    /// tenant, object generation, and the column's position in the object's own
    /// sealed schema, or `None` when any of them is unknown.
    fn key(&self, file: &PartitionedFile, scan_idx: usize) -> Option<ColumnDictKey> {
        let session = self.source.vortex_session();
        let tenant_id = session.get_opt::<VortexScanLifecycleSession>()?.tenant;
        let projected = self.config.projected_schema().ok()?;
        let index = resolve_file_schema_col_idx(self.config, &projected, scan_idx)?;
        let field = self.config.file_schema().field(index);
        let opened = lookup_cached_opened_vortex_file(session, &self.store, file)?;
        let id = field.metadata().get(PARQUET_FIELD_ID);
        let column = opened
            .storage_schema()
            .fields()
            .iter()
            .position(|stored| match id {
                Some(_) => stored.metadata().get(PARQUET_FIELD_ID) == id,
                None => stored.name() == field.name(),
            })?;
        Some(ColumnDictKey {
            tenant_id,
            object: segment_cache_key_for_meta(&file.object_meta).0,
            column: u32::try_from(column).ok()?,
        })
    }

    /// Returns whether the scan's windows over `current`, across every
    /// partition, together cover all its rows.
    fn scans_whole_file(&self, current: &CurrentFile) -> bool {
        let meta = &current.file.object_meta;
        let files = self.config.file_groups.iter().flat_map(FileGroup::files);
        let mut windows: Vec<_> = files
            .filter(|file| file.object_meta.size == meta.size && file.object_meta == *meta)
            .filter_map(|file| window_rows(file, current.rows))
            .collect();
        windows.sort_unstable_by_key(|rows| rows.start);
        let covered = windows.iter().fold(0, |end, rows| {
            if rows.start <= end {
                rows.end.max(end)
            } else {
                end
            }
        });
        covered >= current.rows
    }

    /// Decodes and orders the whole column at scan position `scan_idx` of
    /// `current` through the scan's own source, yielding the table's exact
    /// bytes and the closure that fills it.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Declined`] when the query already tried `key`, the
    /// column does not arrive as Vortex values in row order, or memory is
    /// refused, and [`BuildStop::Failed`] on cancellation or a read error.
    async fn prepare(
        &self,
        key: ColumnDictKey,
        current: &CurrentFile,
        scan_idx: usize,
        ctx: &mut ExecutionCtx,
    ) -> Result<(usize, impl FnOnce() -> Result<ColumnDict, BuildStop>), BuildStop> {
        self.attempts.claim(key)?;
        let name = "column";
        let only = ProjectionExpr::new(Arc::new(Column::new(name, scan_idx)), name);
        let source = self
            .source
            .try_pushdown_projection(&ProjectionExprs::from(vec![only]))?
            .ok_or(BuildStop::Declined)?;
        let config =
            FileScanConfigBuilder::new(self.config.object_store_url.clone(), Arc::clone(&source))
                .with_expr_adapter(self.config.expr_adapter_factory.clone())
                .build();
        let source = source
            .downcast_ref::<VortexSource>()
            .ok_or(BuildStop::Declined)?;
        let mut file = PartitionedFile::from(current.file.object_meta.clone());
        file.partition_values
            .clone_from(&current.file.partition_values);
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&self.store), &config);
        cursor
            .advance(Morsel::new(0, file, 1), &self.cancel)
            .await?;
        if !cursor.reads_in_row_order() {
            return Err(BuildStop::Declined);
        }
        let rows = usize::try_from(current.rows).map_err(|_| BuildStop::Declined)?;
        let mut draft = ColumnDraft::try_new(rows, &self.pool, &self.cancel)?;
        while let Some(batch) = cursor.next_batch(&self.cancel).await? {
            let VortexScanBatch::Vortex(array) = batch else {
                return Err(BuildStop::Declined);
            };
            draft.push_batch(&array, ctx)?;
        }
        let merged = draft.merge()?;
        Ok((merged.bytes(), move || merged.fill()))
    }
}

/// Returns the file rows `file` asks a row-ordered reader for: its byte range
/// mapped as the reader maps it, within its one planned row range. A row
/// selection or several ranges leave rows at positions batches do not carry,
/// so they give `None`.
fn window_rows(file: &PartitionedFile, rows: u64) -> Option<Range<u64>> {
    let window = match &file.range {
        Some(bytes) => {
            let bytes = u64::try_from(bytes.start).ok()?..u64::try_from(bytes.end).ok()?;
            partition_row_range(bytes, file.object_meta.size, rows)
        }
        None => 0..rows,
    };
    let Some(plan) = file.extensions.get::<VortexAccessPlan>() else {
        return Some(window);
    };
    if plan.selection().is_some() {
        return None;
    }
    match plan.row_ranges() {
        None => Some(window),
        Some([planned]) => {
            let start = window.start.max(planned.start);
            Some(start..window.end.min(planned.end).max(start))
        }
        Some(_) => None,
    }
}

/// Returns whether any chunk of string field `scan_idx` in struct `leaf`
/// arrives without a dictionary.
fn is_plain(leaf: &(ArrayRef, usize, usize, usize), scan_idx: usize) -> bool {
    let (array, offset, len, _) = leaf;
    let Some(fields) = array.as_opt::<Struct>() else {
        return false;
    };
    let field = fields.unmasked_field(scan_idx);
    matches!(field.dtype(), DType::Utf8(_) | DType::Binary(_))
        && visit_chunked_and_slice(field, *offset, *len, 0, &mut |chunk, _, _, _| {
            if chunk.is::<Dict>() { Ok(()) } else { Err(()) }
        })
        .is_err()
}

/// Returns whether `dict` codes exactly the `rows` rows of its file.
fn holds_rows(dict: &ColumnDict, rows: u64) -> bool {
    u64::try_from(dict.codes.len()).is_ok_and(|codes| codes == rows)
}

/// Returns file rows `rows` of `table` as a dictionary array of type `dtype`,
/// sharing the table's codes and values.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] when the array cannot be assembled.
fn coded_column(
    table: &Arc<ChargedEntry<ColumnDict>>,
    rows: Range<usize>,
    dtype: &DType,
) -> DataFusionResult<ArrayRef> {
    let dict = table.value();
    let validity = match &dict.validity {
        Some(bits) => Validity::from(bits.slice(rows.clone())),
        None => Validity::from(dtype.nullability()),
    };
    let codes = PrimitiveArray::new(dict.codes.slice(rows), validity).into_array();
    let values = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Column(Arc::clone(table)),
        dtype.as_nonnullable(),
    );
    DictArray::try_new(codes, values)
        .map(IntoArray::into_array)
        .map_err(vortex_external)
}

/// A column being decoded: sorted runs of distinct values and, for each row,
/// the value it holds. Everything it allocates is charged to the query first
/// and released when it drops.
struct ColumnDraft<'a> {
    /// Per row, the position in `ends` of its value; zero at NULL rows.
    codes: Vec<u32>,
    /// One bit per row, unset at NULL rows.
    validity: BitBufferMut,
    /// Whether any row is NULL.
    has_nulls: bool,
    /// Whether the values are binary rather than UTF-8.
    is_binary: bool,
    /// Bytes of every run's distinct values, in order.
    bytes: Vec<u8>,
    /// End of each value in `bytes`.
    ends: Vec<u32>,
    /// End of each run in `ends`; values ascend strictly within a run.
    runs: Vec<u32>,
    /// Rows the file holds.
    rows: usize,
    /// Query cancellation.
    cancel: &'a CancellationToken,
    /// Charge of the chunk being decoded.
    decode: MemoryReservation,
    /// Charge of every other allocation.
    memory: FusedReservation,
}

impl<'a> ColumnDraft<'a> {
    /// Creates the empty draft of a column of `rows` rows, charging its codes,
    /// validity, and sort scratch to `pool`.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Declined`] when `pool` refuses them.
    fn try_new(
        rows: usize,
        pool: &Arc<dyn MemoryPool>,
        cancel: &'a CancellationToken,
    ) -> Result<Self, BuildStop> {
        let mut memory = FusedReservation::new(COLUMN_DICT_BUILD, pool);
        let mut codes = Vec::new();
        memory.reserve_list(&mut codes, rows)?;
        memory.try_grow(rows.div_ceil(8) + RUN_ROWS * size_of::<(&[u8], usize)>())?;
        Ok(Self {
            codes,
            validity: BitBufferMut::with_capacity(rows),
            has_nulls: false,
            is_binary: false,
            bytes: Vec::new(),
            ends: Vec::new(),
            runs: Vec::new(),
            rows,
            cancel,
            decode: MemoryConsumer::new(COLUMN_DICT_BUILD).register(pool),
            memory,
        })
    }

    /// Adds the next rows from `batch`, a one-column scan batch.
    ///
    /// # Errors
    ///
    /// As [`Self::push_chunk`]; also declines a batch that is not a struct.
    fn push_batch(&mut self, batch: &ArrayRef, ctx: &mut ExecutionCtx) -> Result<(), BuildStop> {
        let mut leaves = Vec::new();
        peel_chunked_and_slice(batch, 0, batch.len(), 0, &mut leaves);
        for (leaf, offset, len, _) in leaves {
            let fields = leaf.as_opt::<Struct>().ok_or(BuildStop::Declined)?;
            visit_chunked_and_slice(
                fields.unmasked_field(0),
                offset,
                len,
                0,
                &mut |chunk, offset, len, _| self.push_chunk(chunk, offset..offset + len, ctx),
            )?;
        }
        Ok(())
    }

    /// Adds `rows` of `chunk`, decoding them once.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Declined`] when memory is refused, the file holds
    /// more rows than expected, or its values exceed 4 GiB, and
    /// [`BuildStop::Failed`] on cancellation or a decode error.
    fn push_chunk(
        &mut self,
        chunk: &ArrayRef,
        rows: Range<usize>,
        ctx: &mut ExecutionCtx,
    ) -> Result<(), BuildStop> {
        check_cancel(self.cancel)?;
        if self.codes.len() + rows.len() > self.rows {
            return Err(BuildStop::Declined);
        }
        self.is_binary = matches!(chunk.dtype(), DType::Binary(_));
        charge_entry_decode(chunk, rows.clone(), &self.decode, ctx)?;
        let views = if rows.len() == chunk.len() {
            Ok(chunk.clone())
        } else {
            chunk.slice(rows)
        }
        .and_then(|chunk| chunk.execute::<VarBinViewArray>(ctx))
        .map_err(vortex_external)?;
        let decoded = usize::try_from(views.nbytes()).map_err(|_| BuildStop::Declined)?;
        self.decode.try_resize(decoded.max(self.decode.size()))?;
        let len = views.len();
        let valid = views
            .validity()
            .and_then(|validity| validity.execute_mask(len, ctx))
            .map_err(vortex_external)?;
        match &valid {
            Mask::AllTrue(_) => self.validity.append_n(true, len),
            Mask::AllFalse(_) => self.validity.append_n(false, len),
            Mask::Values(bits) => self.validity.append_buffer(bits.bit_buffer()),
        }
        self.has_nulls |= valid.true_count() < len;
        let resolved = views.resolved_views();
        let mut run = Vec::with_capacity(len.min(RUN_ROWS));
        for start in (0..len).step_by(RUN_ROWS) {
            check_cancel(self.cancel)?;
            self.push_run(
                &resolved,
                &valid,
                start..len.min(start + RUN_ROWS),
                &mut run,
            )?;
        }
        self.decode.free();
        Ok(())
    }

    /// Sorts `rows` of a decoded chunk into the empty scratch `run` and appends
    /// their distinct values as one run, leaving `run` empty.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Declined`] when memory is refused or the values
    /// exceed 4 GiB.
    fn push_run<'v>(
        &mut self,
        values: &ResolvedViews<'v>,
        valid: &Mask,
        rows: Range<usize>,
        run: &mut Vec<(&'v [u8], usize)>,
    ) -> Result<(), BuildStop> {
        let base = self.codes.len();
        let first = rows.start;
        self.codes.resize(base + rows.len(), 0);
        let live = rows.filter(|&row| valid.value(row));
        run.extend(live.map(|row| (values.bytes(row), base + row - first)));
        run.sort_unstable();
        let payload = run.iter().map(|(value, _)| value.len()).sum();
        self.memory.reserve_list(&mut self.bytes, payload)?;
        self.memory.reserve_list(&mut self.ends, run.len())?;
        for same in run.chunk_by(|left, right| left.0 == right.0) {
            let entry = u32::try_from(self.ends.len()).map_err(|_| BuildStop::Declined)?;
            self.bytes.extend_from_slice(same[0].0);
            let end = u32::try_from(self.bytes.len()).map_err(|_| BuildStop::Declined)?;
            self.ends.push(end);
            for &(_, row) in same {
                self.codes[row] = entry;
            }
        }
        run.clear();
        self.memory.reserve_list(&mut self.runs, 1)?;
        self.runs
            .push(u32::try_from(self.ends.len()).map_err(|_| BuildStop::Declined)?);
        Ok(())
    }

    /// Returns the bytes of run value `entry`.
    fn value(&self, entry: u32) -> &[u8] {
        let entry = entry as usize;
        let start = entry
            .checked_sub(1)
            .map_or(0, |before| self.ends[before] as usize);
        &self.bytes[start..self.ends[entry] as usize]
    }

    /// Merges the runs into one strictly ascending order of distinct values.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Declined`] when rows are missing or memory is
    /// refused, and [`BuildStop::Failed`] on cancellation.
    fn merge(mut self) -> Result<MergedColumn<'a>, BuildStop> {
        if self.codes.len() != self.rows {
            return Err(BuildStop::Declined);
        }
        let (mut heads, mut ranks, mut order) = (Vec::new(), Vec::new(), Vec::new());
        self.memory.reserve_list(&mut heads, self.runs.len())?;
        self.memory.reserve_list(&mut ranks, self.ends.len())?;
        self.memory.reserve_list(&mut order, self.ends.len())?;
        ranks.resize(self.ends.len(), 0_u32);
        let mut start = 0;
        for &end in &self.runs {
            if start < end {
                heads.push(Reverse((self.value(start), start, end)));
            }
            start = end;
        }
        let mut heads = BinaryHeap::from(heads);
        let (mut last, mut payload, mut merged) = (None, 0, 0_usize);
        while let Some(mut head) = heads.peek_mut() {
            if merged.is_multiple_of(POLL_VALUES) {
                check_cancel(self.cancel)?;
            }
            merged += 1;
            let Reverse((value, entry, end)) = *head;
            if last != Some(value) {
                payload += value.len();
                order.push(entry);
                last = Some(value);
            }
            ranks[entry as usize] =
                u32::try_from(order.len() - 1).map_err(|_| BuildStop::Declined)?;
            if entry + 1 < end {
                *head = Reverse((self.value(entry + 1), entry + 1, end));
            } else {
                PeekMut::pop(head);
            }
        }
        drop(heads);
        Ok(MergedColumn {
            ranks,
            order,
            payload,
            draft: self,
        })
    }
}

/// A decoded column with its distinct values ordered, ready to fill a table.
struct MergedColumn<'a> {
    /// Per run value, its position among the distinct values.
    ranks: Vec<u32>,
    /// One run value per distinct value, ascending.
    order: Vec<u32>,
    /// Total bytes of the distinct values.
    payload: usize,
    /// The decoded column; dropped last, releasing the charge of the rest.
    draft: ColumnDraft<'a>,
}

impl MergedColumn<'_> {
    /// Returns the exact bytes the filled table retains.
    fn bytes(&self) -> usize {
        let draft = &self.draft;
        ColumnDict::bytes_for(draft.rows, self.order.len(), self.payload, draft.has_nulls)
    }

    /// Copies each distinct value once into the table and recodes every row.
    /// The caller has reserved [`Self::bytes`] for it.
    ///
    /// # Errors
    ///
    /// Returns [`BuildStop::Failed`] on cancellation.
    fn fill(mut self) -> Result<ColumnDict, BuildStop> {
        let mut bytes = Vec::with_capacity(self.payload);
        let mut offsets = Vec::with_capacity(self.order.len() + 1);
        offsets.push(0);
        for entries in self.order.chunks(POLL_VALUES) {
            check_cancel(self.draft.cancel)?;
            for &entry in entries {
                bytes.extend_from_slice(self.draft.value(entry));
                offsets.push(u32::try_from(bytes.len()).map_err(|_| BuildStop::Declined)?);
            }
        }
        let mut codes = std::mem::take(&mut self.draft.codes);
        for codes in codes.chunks_mut(POLL_VALUES) {
            check_cancel(self.draft.cancel)?;
            for code in codes {
                // Only a column of NULLs has no value at entry zero.
                *code = self.ranks.get(*code as usize).copied().unwrap_or(0);
            }
        }
        let validity = std::mem::replace(&mut self.draft.validity, BitBufferMut::with_capacity(0));
        Ok(ColumnDict {
            flat: FlatDict {
                empty_code: (offsets.get(1) == Some(&0)).then_some(0),
                offsets: Buffer::from(offsets),
                bytes,
                is_sorted: true,
                is_binary: self.draft.is_binary,
            },
            codes: Buffer::from(codes),
            validity: self.draft.has_nulls.then(|| validity.freeze()),
        })
    }
}

#[cfg(test)]
mod tests {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    use super::*;

    /// Rows of the test column: several sort runs in one chunk.
    const ROWS: usize = RUN_ROWS * 2 + 100;

    /// A plain nullable column whose values repeat across sort runs.
    fn chunk() -> ArrayRef {
        let value =
            |row: usize| (!row.is_multiple_of(11)).then(|| format!("value-{}", row * 7 % 20_011));
        VarBinViewArray::from_iter_nullable_str((0..ROWS).map(value)).into_array()
    }

    /// A query tries one table once, whichever worker asks again, and still
    /// tries the tables of other columns.
    ///
    /// # Panics
    ///
    /// Panics when a repeated attempt is allowed or another column is refused.
    #[test]
    fn query_tries_each_table_once() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let attempts = ColumnDictAttempts::new(&pool);
        let key = |column| ColumnDictKey {
            tenant_id: *crate::test_fixtures::FIXTURE_TENANT,
            object: crate::storage::file_cache::ObjectIdentity::from_path("t.vortex", None),
            column,
        };
        assert!(attempts.claim(key(0)).is_ok());
        assert!(matches!(attempts.claim(key(0)), Err(BuildStop::Declined)));
        assert!(attempts.claim(key(1)).is_ok());
        drop(attempts);
        assert_eq!(pool.reserved(), 0);
    }

    /// Cancelling a build before its decode, before its merge, or before its
    /// fill stops that step and returns every charged byte.
    ///
    /// # Panics
    ///
    /// Panics when a step ignores the cancellation or a charge remains.
    #[test]
    fn cancelled_build_stops_at_every_step_and_releases_its_charge() {
        let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        for step in 0..3 {
            let cancel = CancellationToken::new();
            let at = |now: usize| {
                if now == step {
                    cancel.cancel();
                }
            };
            let mut draft = ColumnDraft::try_new(ROWS, &pool, &cancel).expect("draft");
            at(0);
            let stopped = draft
                .push_chunk(&chunk(), 0..ROWS, &mut ctx)
                .and_then(|()| {
                    at(1);
                    draft.merge()
                })
                .and_then(|merged| {
                    at(2);
                    merged.fill()
                });
            assert!(matches!(stopped, Err(BuildStop::Failed(_))), "step {step}");
            drop(stopped);
            assert_eq!(pool.reserved(), 0, "step {step}");
        }
    }

    /// A build returns the bytes it reserved in every pool that holds it and
    /// declines without a leftover charge in every smaller one.
    ///
    /// # Panics
    ///
    /// Panics when a build outgrows its reservation, fails instead of
    /// declining, or leaves a charge.
    #[test]
    fn build_declines_in_any_pool_too_small_for_it() {
        let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let (mut built, mut declined) = (0, 0);
        for kilobytes in (64..4_096).step_by(128) {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(kilobytes << 10));
            let cancel = CancellationToken::new();
            let table = ColumnDraft::try_new(ROWS, &pool, &cancel).and_then(|mut draft| {
                draft.push_chunk(&chunk(), 0..ROWS, &mut ctx)?;
                let merged = draft.merge()?;
                Ok((merged.bytes(), merged.fill()?))
            });
            match table {
                Ok((bytes, table)) => {
                    let distinct = table.flat.len();
                    let payload = table.flat.bytes.capacity();
                    assert_eq!(bytes, ColumnDict::bytes_for(ROWS, distinct, payload, true));
                    built += 1;
                }
                Err(BuildStop::Declined) => declined += 1,
                Err(BuildStop::Failed(err)) => panic!("{kilobytes} KiB: {err}"),
            }
            assert_eq!(pool.reserved(), 0, "{kilobytes} KiB");
        }
        assert!(
            built > 0 && declined > 0,
            "{built} built, {declined} declined"
        );
    }
}
