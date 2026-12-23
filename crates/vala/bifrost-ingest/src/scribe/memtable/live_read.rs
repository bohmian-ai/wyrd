#[cfg(test)]
use super::ReadableBatch;
use super::{
    Arc, ColumnStatistics, DataTenantId, DataType, FieldRef, Memtable, PARQUET_FIELD_ID, Precision,
    RecordBatch, ScalarValue, Schema, SchemaRef, ScribeError, SealKey, Statistics,
};

/// One coherent whole-table live capture over a pod's memtables and staged
/// runs.
///
/// Taken while every memtable's maps are read-locked, with the staged half
/// leased in the same registry critical section that decides which memory
/// generations stay readable. A freeze must write-lock the memtable it
/// detaches from, so no row can move from a writable bucket to staged runs
/// between the two halves, and each generation is served by exactly one of
/// its memory copy, its staged runs, or a published object. The capture keeps
/// its batches by reference and its staged runs leased until the last holder
/// drops it; each read filters and projects it without re-reading live state.
#[derive(Debug)]
pub(crate) struct LiveCapture {
    /// Memory sources the capture serves, in memtable order.
    pub(super) memory: Vec<ReadableSource>,
    /// Lease over the staged members the memory half did not serve.
    pub(super) staged: Option<Arc<crate::scribe::hot_source::StagedSourceLease>>,
    /// Revision of this node's last locally completed publication of the
    /// table, read with the staged boundary; 0 without a registry.
    pub(super) publication_revision: i64,
}

impl LiveCapture {
    /// Captures one tenant table across `memtables` and `registry`.
    ///
    /// Returns `None`, holding nothing, while the registry refuses the table
    /// because a publication outcome is unsettled (see
    /// [`crate::scribe::hot_source::ScribeHotSourceRegistry::capture_staged`]).
    /// Without a registry there is no staged boundary and the capture is the
    /// memory half alone.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a memtable lock or the registry
    /// lock is poisoned.
    pub(crate) fn take<'a>(
        memtables: impl IntoIterator<Item = &'a Memtable>,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
        registry: Option<&Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>>,
    ) -> Result<Option<Self>, ScribeError> {
        let memtables: Vec<&Memtable> = memtables.into_iter().collect();
        let guards = memtables
            .iter()
            .map(|memtable| memtable.read_guards())
            .collect::<Result<Vec<_>, _>>()?;
        let mut memory = Vec::new();
        for (memtable, guards) in memtables.iter().zip(&guards) {
            memtable.select_sources(guards, tenant, table, None, &mut memory);
        }
        #[cfg(test)]
        if let Some(hook) = CAPTURE_SELECTED.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        let mut publication_revision = 0;
        let staged = if let Some(registry) = registry {
            static EMPTY_SERVED: std::sync::LazyLock<
                std::collections::HashSet<(SealKey, crate::scribe::hot_source::GenerationOrdinal)>,
            > = std::sync::LazyLock::new(std::collections::HashSet::new);
            let owned_served;
            let served = if memory.is_empty() {
                &*EMPTY_SERVED
            } else {
                owned_served = memory
                    .iter()
                    .filter_map(|source| source.generation.map(|g| (source.seal_key.clone(), g)))
                    .collect();
                &owned_served
            };
            let Some(capture) =
                registry
                    .capture_staged(tenant, table, served)
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("capture the staged members of a live-tail read: {error}"),
                    })?
            else {
                return Ok(None);
            };
            if !memory.is_empty() && !capture.superseded.is_empty() {
                memory.retain(|source| {
                    source.generation.is_none_or(|generation| {
                        !capture
                            .superseded
                            .contains(&(source.seal_key.clone(), generation))
                    })
                });
            }
            publication_revision = capture.publication_revision;
            Some(Arc::new(capture.lease))
        } else {
            None
        };
        drop(guards);
        Ok(Some(Self {
            memory,
            staged,
            publication_revision,
        }))
    }

    /// Returns the revision of this node's last locally completed
    /// publication of the table as of the capture.
    ///
    /// The Oracle compares it against its cut: a higher revision means the
    /// cut predates a publication whose rows the capture no longer serves.
    pub(crate) fn publication_revision(&self) -> i64 {
        self.publication_revision
    }

    /// Reports whether the capture holds no memory source and no staged run.
    pub(crate) fn is_empty(&self) -> bool {
        self.memory.is_empty()
            && self
                .staged
                .as_ref()
                .is_none_or(|lease| lease.sources().is_empty())
    }

    /// Returns each captured partition once, sorted, with the bytes `scope`
    /// reads from its memory batches and staged-run row groups.
    pub(crate) fn partition_bytes(
        &self,
        scope: &crate::scan_sizing::ScanScope,
    ) -> Vec<(crate::catalog::layout::TimePartition, u64)> {
        let mut partitions =
            std::collections::BTreeMap::<crate::catalog::layout::TimePartition, u64>::new();
        let memory = self
            .memory
            .iter()
            .map(|source| (source.seal_key.partition.time(), source.scoped_bytes(scope)));
        let staged = self.staged.iter().flat_map(|lease| {
            lease.sources().iter().map(|source| {
                (
                    source.key.partition.time(),
                    source.footers.scoped_bytes(scope),
                )
            })
        });
        for (partition, bytes) in memory.chain(staged) {
            let total = partitions.entry(partition).or_default();
            *total = total.saturating_add(bytes);
        }
        partitions.into_iter().collect()
    }

    /// Reads one partition range of the capture: its memory batches `pruning`
    /// keeps, retained for evaluation to `required` or, with `requirements`,
    /// to their outputs over `required`, the accounting owners of those
    /// batches, its staged run paths in merge order, and the lease that keeps
    /// those runs on disk. Opening evaluates no row: each batch is filtered,
    /// projected, and reconstructed only when its consumer calls
    /// [`LiveBatch::evaluate`].
    ///
    /// The batch list is sized once from the in-range sources, so a read
    /// never regrows it.
    ///
    /// Pruning never changes which generations the read serves: the staged
    /// half was fixed when the capture was taken, so a generation whose every
    /// batch is pruned is still not read again from its staged runs.
    ///
    /// Evaluation shares the captured Arrow buffers, and each retained batch
    /// holds its source's charge; the caller must still hold the returned
    /// owners for as long as any evaluated batch lives, and the returned
    /// lease for as long as it reads any returned run path.
    ///
    /// Buffers evaluation allocates for the query, such as filtered, computed
    /// or reconstructed columns, are reserved from `memory`, the querying
    /// session's pool, as each batch is evaluated: only allocations the batch
    /// does not share with its captured generation, whose bytes the
    /// generation's charge already holds. One batch's logical fallback rows
    /// are reserved there too while it evaluates. Growth the pool refuses
    /// fails that evaluation; what earlier ones reserved stays reserved until
    /// the read's batches and owners drop.
    ///
    /// # Errors
    ///
    /// Returns the column-selection error unchanged, or an internal error
    /// when `requirements` do not plan over the required fields.
    pub(crate) fn read(
        &self,
        partitions: &std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
        required: &[FieldRef],
        pruning: Option<&crate::scan_sizing::BatchPruning>,
        requirements: Option<&ReadRequirements>,
        memory: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Result<CapturedRead, ScribeError> {
        let in_range: Vec<&ReadableSource> = self
            .memory
            .iter()
            .filter(|source| partitions.contains(&source.seal_key.partition.time()))
            .collect();
        // Sized once: growing one batch at a time reallocates into fresh
        // pages on every query while writes keep many batches live.
        let mut batches =
            Vec::with_capacity(in_range.iter().map(|source| source.batch_count()).sum());
        let mut charges = Vec::with_capacity(in_range.len());
        let query = Arc::new(
            datafusion::execution::memory_pool::MemoryConsumer::new("Scribe live read")
                .register(memory),
        );
        for source in in_range {
            source.prepare(required, pruning, requirements, &query, &mut batches)?;
            charges.push(Arc::clone(&source.charge));
        }
        let runs = self
            .staged
            .iter()
            .flat_map(|lease| lease.sources())
            .filter(|source| partitions.contains(&source.key.partition.time()))
            .flat_map(|source| source.runs.iter().cloned())
            .collect();
        Ok(CapturedRead {
            batches,
            owners: LiveReadOwners {
                _sources: charges,
                _query: Some(query),
            },
            runs,
            lease: self.staged.clone(),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// One-shot hook run by [`LiveCapture::take`] on this thread between its
    /// memory selection and its staged lease, with every guard still held.
    static CAPTURE_SELECTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Arms `hook` to run inside the next capture taken on this thread, at the
/// point a concurrent rollover would split its memory and staged halves.
#[cfg(test)]
pub(crate) fn on_capture_selected_for_test(hook: Box<dyn FnOnce()>) {
    CAPTURE_SELECTED.with(|slot| *slot.borrow_mut() = Some(hook));
}

/// One partition range read from a [`LiveCapture`].
#[derive(Debug)]
pub(crate) struct CapturedRead {
    /// Memory batches the read retained, each evaluated to the read's
    /// columns only when its consumer asks for it.
    pub(crate) batches: Vec<LiveBatch>,
    /// Accounting owners of `batches`, which keep their bytes charged while
    /// the read holds them.
    pub(crate) owners: LiveReadOwners,
    /// Staged run paths, in merge order.
    pub(crate) runs: Vec<std::path::PathBuf>,
    /// Lease keeping `runs` on disk while the read holds it.
    pub(crate) lease: Option<Arc<crate::scribe::hot_source::StagedSourceLease>>,
}

#[cfg(test)]
impl CapturedRead {
    /// Evaluates every retained memory batch, in capture order, dropping
    /// those whose rows the read's filter all removes.
    ///
    /// # Errors
    ///
    /// Returns the first batch's evaluation error.
    pub(crate) fn evaluated(&self) -> Result<Vec<ReadableBatch>, ScribeError> {
        let mut batches = Vec::with_capacity(self.batches.len());
        for batch in &self.batches {
            batches.extend(batch.readable()?);
        }
        Ok(batches)
    }
}

/// Accounting owners of one live read's memory batches, held for as long as
/// any of the batches, or a projection of one, lives.
///
/// The two never cover the same bytes: a batch's buffers shared with its
/// captured generation stay charged to the Scribe root by that generation,
/// however many reads share them, and only what a read allocated for its
/// query is reserved from that query's pool.
#[derive(Debug, Default)]
pub struct LiveReadOwners {
    /// Charges of the captured generations the batches share buffers with.
    pub(crate) _sources: Vec<Arc<crate::scribe::memory::RetainedArrowCharge>>,
    /// The querying session's reservation of the buffers the read allocated
    /// for it, or `None` for batches that allocated nothing.
    pub(crate) _query: Option<Arc<datafusion::execution::memory_pool::MemoryReservation>>,
}

/// Most appends a writable bucket's tail holds before it seals into a shared
/// [`AppendRun`].
///
/// A live capture shares every sealed run and copies only the tail, so this
/// bounds the per-capture copy while keeping a bucket's run count small.
pub(super) const APPEND_RUN_LEN: usize = 64;

/// Consecutive appends shared by reference between the bucket or generation
/// that retains them and every live capture of them.
///
/// Cloning a run clones three handles, never a batch, so a capture taken
/// under the memtable read locks costs a few pointer copies per run.
#[derive(Debug, Clone)]
pub(super) struct AppendRun {
    /// The appended batches, in append order.
    pub(super) batches: Arc<[RecordBatch]>,
    /// Exact bounds of each batch, index-aligned with `batches`; a batch
    /// without an entry reads with unknown bounds.
    pub(super) statistics: Arc<[Arc<Statistics>]>,
    /// Maximum WAL LSN of each append, index-aligned with `batches`, kept
    /// only so tests can name each batch a read returns.
    #[cfg(test)]
    pub(super) wal_lsns: Arc<[crate::scribe::wal::WalLsn]>,
}

impl AppendRun {
    /// Builds a run over index-aligned appends.
    ///
    /// `statistics` may be shorter than `batches`, as in a hand-built test
    /// generation; those batches read with unknown bounds.
    pub(super) fn new(batches: Arc<[RecordBatch]>, statistics: Arc<[Arc<Statistics>]>) -> Self {
        Self {
            batches,
            statistics,
            #[cfg(test)]
            wal_lsns: Arc::from([]),
        }
    }

    /// Returns this run naming each batch by its append's maximum WAL LSN.
    ///
    /// # Panics
    ///
    /// Panics when `wal_lsns` does not carry exactly one WAL position per
    /// batch, which would make a test name the wrong batch.
    #[cfg(test)]
    pub(super) fn with_wal_lsns(self, wal_lsns: Arc<[crate::scribe::wal::WalLsn]>) -> Self {
        assert_eq!(
            self.batches.len(),
            wal_lsns.len(),
            "an append run carries exactly one WAL position per batch"
        );
        Self { wal_lsns, ..self }
    }
}

/// A writable bucket's appends after its last sealed [`AppendRun`].
#[derive(Debug, Default)]
pub(super) struct AppendTail {
    /// The appended batches, in append order.
    pub(super) batches: Vec<RecordBatch>,
    /// Exact bounds of each batch, index-aligned with `batches`.
    pub(super) statistics: Vec<Arc<Statistics>>,
    /// Maximum WAL LSN of each append, index-aligned with `batches`, kept
    /// only so tests can name each batch a read returns.
    #[cfg(test)]
    pub(super) wal_lsns: Vec<crate::scribe::wal::WalLsn>,
}

impl AppendTail {
    /// Copies the tail into a run a capture holds while the bucket keeps
    /// appending.
    pub(super) fn run(&self) -> AppendRun {
        let run = AppendRun::new(
            self.batches.as_slice().into(),
            self.statistics.as_slice().into(),
        );
        #[cfg(test)]
        let run = run.with_wal_lsns(self.wal_lsns.as_slice().into());
        run
    }

    /// Moves the tail into a sealed run, leaving it empty.
    pub(super) fn seal(&mut self) -> AppendRun {
        let run = AppendRun::new(
            std::mem::take(&mut self.batches).into(),
            std::mem::take(&mut self.statistics).into(),
        );
        #[cfg(test)]
        let run = run.with_wal_lsns(std::mem::take(&mut self.wal_lsns).into());
        run
    }
}

/// A capture's recorded batch bounds, read through one projection.
///
/// A pruning predicate planned over the projected fields asks for a projected
/// column; it is answered from the source column the projection reads
/// unchanged (`kept`), and a cast or null-filled column is unknown, exactly as
/// the projected bounds [`ReadableSource::prepare`] builds would answer.
struct RecordedBounds<'a> {
    /// Every captured batch's recorded bounds under the source schema.
    pub(super) recorded: datafusion::common::pruning::PrunableStatistics,
    /// The schema the predicate was planned over.
    pub(super) projected: &'a Schema,
    /// The schema the bounds were recorded under.
    pub(super) source: &'a Schema,
    /// Per projected column, the source column it reads unchanged.
    pub(super) kept: &'a [Option<usize>],
}

impl RecordedBounds<'_> {
    /// Returns the source column answering projected `column`, if any.
    pub(super) fn source(
        &self,
        column: &datafusion::common::Column,
    ) -> Option<datafusion::common::Column> {
        let at = self.projected.index_of(column.name()).ok()?;
        let source = (*self.kept.get(at)?)?;
        Some(datafusion::common::Column::new_unqualified(
            self.source.field(source).name(),
        ))
    }
}

impl datafusion::common::pruning::PruningStatistics for RecordedBounds<'_> {
    fn min_values(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.recorded.min_values(&self.source(column)?)
    }

    fn max_values(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.recorded.max_values(&self.source(column)?)
    }

    fn min_values_for_path(
        &self,
        column: &datafusion::common::Column,
        field_path: &[String],
    ) -> Option<arrow::array::ArrayRef> {
        self.recorded
            .min_values_for_path(&self.source(column)?, field_path)
    }

    fn max_values_for_path(
        &self,
        column: &datafusion::common::Column,
        field_path: &[String],
    ) -> Option<arrow::array::ArrayRef> {
        self.recorded
            .max_values_for_path(&self.source(column)?, field_path)
    }

    fn null_counts_for_path(
        &self,
        column: &datafusion::common::Column,
        field_path: &[String],
    ) -> Option<arrow::array::ArrayRef> {
        self.recorded
            .null_counts_for_path(&self.source(column)?, field_path)
    }

    fn num_containers(&self) -> usize {
        self.recorded.num_containers()
    }

    fn null_counts(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.recorded.null_counts(&self.source(column)?)
    }

    fn row_counts(&self) -> Option<arrow::array::ArrayRef> {
        self.recorded.row_counts()
    }

    fn contained(
        &self,
        column: &datafusion::common::Column,
        values: &std::collections::HashSet<ScalarValue>,
    ) -> Option<arrow::array::BooleanArray> {
        self.recorded.contained(&self.source(column)?, values)
    }
}

#[cfg(test)]
thread_local! {
    // Projected batch bounds `ReadableSource::prepare` built on this thread.
    pub(super) static PROJECTED_BOUNDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One bucket's or generation's batches, captured under the memtable read
/// locks and projected only after they are released.
///
/// Capturing shares each [`AppendRun`] by reference and copies only a
/// writable bucket's tail, never row data, so the locks are held for a few
/// pointer copies per run.
#[derive(Debug, Clone)]
pub(super) struct ReadableSource {
    /// Arrow schema shared by every batch.
    pub(super) schema: SchemaRef,
    /// The captured appends, in append order.
    pub(super) runs: Vec<AppendRun>,
    /// Complete seal key owning every batch; its generation ordinals are
    /// unique only within it.
    pub(super) seal_key: SealKey,
    /// Serving immutable generation, or `None` for a writable bucket.
    pub(super) generation: Option<crate::scribe::hot_source::GenerationOrdinal>,
    /// Accounting owner of `batches`, shared with the bucket or generation
    /// they were captured from so retirement cannot uncharge them.
    pub(super) charge: Arc<crate::scribe::memory::RetainedArrowCharge>,
}

impl ReadableSource {
    /// Captures `runs`, sharing `charge`, the accounting owner of their
    /// batches.
    pub(super) fn capture(
        schema: &SchemaRef,
        runs: Vec<AppendRun>,
        seal_key: SealKey,
        generation: Option<crate::scribe::hot_source::GenerationOrdinal>,
        charge: &Arc<crate::scribe::memory::RetainedArrowCharge>,
    ) -> Self {
        Self {
            schema: Arc::clone(schema),
            runs,
            seal_key,
            generation,
            charge: Arc::clone(charge),
        }
    }

    /// Returns how many batches the source captured.
    pub(super) fn batch_count(&self) -> usize {
        self.runs.iter().map(|run| run.batches.len()).sum()
    }

    /// Returns the bytes `scope` reads from the captured batches, measured by
    /// [`crate::scan_sizing::ScanSizer::batch_bytes`] run by run.
    pub(super) fn scoped_bytes(&self, scope: &crate::scan_sizing::ScanScope) -> u64 {
        let sizer = crate::scan_sizing::ScanSizer::new(scope, &self.schema);
        self.runs
            .iter()
            .map(|run| sizer.batch_bytes(&run.statistics))
            .fold(0_u64, u64::saturating_add)
    }

    /// Returns which batches `pruning` may match by their recorded bounds,
    /// read through the projection to `schema`, in batch order.
    pub(super) fn keep_recorded(
        &self,
        pruning: &crate::scan_sizing::BatchPruning,
        schema: &SchemaRef,
        kept: &[Option<usize>],
    ) -> Vec<bool> {
        let unknown = Arc::new(Statistics::new_unknown(&self.schema));
        let recorded = self
            .runs
            .iter()
            .flat_map(|run| (0..run.batches.len()).map(|index| run.statistics.get(index)))
            .map(|bounds| Arc::clone(bounds.unwrap_or(&unknown)))
            .collect();
        pruning.keep_with(&RecordedBounds {
            recorded: datafusion::common::pruning::PrunableStatistics::new(
                recorded,
                Arc::clone(&self.schema),
            ),
            projected: schema,
            source: &self.schema,
            kept,
        })
    }

    /// Returns every batch's bounds read through one projection, in batch
    /// order.
    ///
    /// A batch `recorded` already rules out gets unknown bounds; a `whole`
    /// projection shares each batch's recorded bounds; otherwise a column
    /// `kept` from its source keeps that source column's bounds and every
    /// other column's are unknown.
    ///
    /// # Panics
    ///
    /// Panics when `recorded` or a batch's statistics are not index-aligned
    /// with this memtable's batches and source columns, an invariant every
    /// append and replay preserves.
    pub(super) fn projected_statistics(
        &self,
        schema: &SchemaRef,
        kept: &[Option<usize>],
        whole: bool,
        recorded: Option<&[bool]>,
        pruned: &Arc<Statistics>,
    ) -> Vec<Arc<Statistics>> {
        self.runs
            .iter()
            .flat_map(|run| (0..run.batches.len()).map(|index| run.statistics.get(index)))
            .enumerate()
            .map(|(index, bounds)| {
                if recorded.is_some_and(|keep| !keep[index]) {
                    return Arc::clone(pruned);
                }
                match bounds {
                    Some(bounds) if whole => Arc::clone(bounds),
                    Some(bounds) => {
                        #[cfg(test)]
                        PROJECTED_BOUNDS.with(|built| built.set(built.get() + 1));
                        Arc::new(Statistics {
                            num_rows: bounds.num_rows,
                            total_byte_size: Precision::Absent,
                            column_statistics: kept
                                .iter()
                                .map(|column| {
                                    column.map_or_else(ColumnStatistics::new_unknown, |column| {
                                        bounds.column_statistics[column].clone()
                                    })
                                })
                                .collect(),
                        })
                    }
                    None => Arc::new(Statistics::new_unknown(schema)),
                }
            })
            .collect()
    }

    /// Retains each captured batch `pruning` keeps for a read of `required`,
    /// appending one [`LiveBatch`] per kept batch to `output` with its bounds
    /// projected like its columns, and evaluating none of its rows: each
    /// batch is filtered, projected, and reconstructed only when its consumer
    /// asks for it (see [`LiveBatch::evaluate`]).
    ///
    /// Each required field resolves by field id (see [`projection_indices`]),
    /// so rows admitted under an earlier schema revision are emitted under the
    /// required field's current name and type. A required field the batch
    /// predates is filled with nulls and has unknown bounds. An empty
    /// `required` keeps every column.
    ///
    /// `pruning` is planned over `required` and runs here on the projected
    /// bounds of every captured batch, so a batch the query's predicate rules
    /// out is never retained. `None` keeps every batch. Bounds are shared
    /// unchanged when the projection reads every written column, in order and
    /// uncast.
    ///
    /// One generation pins one layout, so `requirements`, or `pruning`'s
    /// predicate for a generation retained in a learned Variant layout, adapt
    /// here once, to the first kept batch's physical columns, and serve every
    /// batch of the source. A kept batch's bounds are inexact whenever its
    /// evaluation may drop rows, since which rows it drops is unknown until
    /// it runs.
    ///
    /// # Errors
    ///
    /// Returns the column-selection error unchanged, or an internal error
    /// when `requirements` do not plan over the required fields.
    pub(super) fn prepare(
        &self,
        required: &[FieldRef],
        pruning: Option<&crate::scan_sizing::BatchPruning>,
        requirements: Option<&ReadRequirements>,
        query: &Arc<datafusion::execution::memory_pool::MemoryReservation>,
        output: &mut Vec<LiveBatch>,
    ) -> Result<(), ScribeError> {
        let projection = projection_indices(&self.schema, required)?;
        let schema = Arc::new(Schema::new_with_metadata(
            projection
                .iter()
                .map(|(field, _)| Arc::clone(field))
                .collect::<Vec<_>>(),
            self.schema.metadata().clone(),
        ));
        // A source column keeps its recorded bounds only when it is read
        // unchanged; a cast or null-filled column's bounds are unknown.
        let kept: Vec<Option<usize>> = projection
            .iter()
            .map(|(field, source)| {
                source.filter(|column| self.schema.field(*column).data_type() == field.data_type())
            })
            .collect();
        let whole = kept.len() == self.schema.fields().len()
            && kept
                .iter()
                .enumerate()
                .all(|(at, column)| *column == Some(at));
        let batches = self.batch_count();
        // Prune first on each batch's recorded bounds, read through the
        // projection, so only a batch the predicate may match pays for its
        // projected bounds below.
        let recorded = pruning.map(|pruning| self.keep_recorded(pruning, &schema, &kept));
        let pruned = Arc::new(Statistics::new_unknown(&schema));
        let mut statistics =
            self.projected_statistics(&schema, &kept, whole, recorded.as_deref(), &pruned);
        let keep = pruning.zip(recorded).map(|(pruning, keep)| {
            if self.bound_identities(pruning, &schema, &kept, &keep, &mut statistics) {
                pruning
                    .keep(&statistics, batches)
                    .into_iter()
                    .zip(&keep)
                    .map(|(identity, recorded)| identity && *recorded)
                    .collect()
            } else {
                keep
            }
        });
        let mut selected = self
            .runs
            .iter()
            .enumerate()
            .flat_map(|(run, appends)| (0..appends.batches.len()).map(move |at| (run, at)))
            .zip(statistics)
            .enumerate()
            .filter(|(index, _)| keep.as_ref().is_none_or(|keep| keep[*index]))
            .map(|(_, selected)| selected)
            .peekable();
        let Some(((run, at), _)) = selected.peek() else {
            return Ok(());
        };
        let first = physical_projection(&self.runs[*run].batches[*at], &schema, &projection, None);
        let requirements = requirements
            .map(|requirements| {
                requirements
                    .adapt(&schema, first.schema_ref())
                    .map(|adapted| (requirements.clone(), adapted))
            })
            .transpose()?;
        let mut source = PreparedSource {
            source: self.clone(),
            physical: Arc::clone(first.schema_ref()),
            schema,
            projection,
            requirements,
            predicate: None,
            query: Arc::clone(query),
        };
        if source.requirements.is_none() && source.shredded(&self.runs[*run].batches[*at]) {
            source.predicate = pruning.and_then(|pruning| {
                use datafusion::physical_expr_adapter::PhysicalExprAdapterFactory as _;
                datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory
                    .create(Arc::clone(&source.schema), first.schema())
                    .ok()?
                    .rewrite(Arc::clone(pruning.predicate().orig_expr()))
                    .ok()
            });
        }
        let source = Arc::new(source);
        for ((run, at), bounds) in selected {
            let statistics = source.output_statistics(&self.runs[run].batches[at], &bounds)?;
            output.push(LiveBatch {
                source: Arc::clone(&source),
                run,
                at,
                bounds,
                statistics,
            });
        }
        Ok(())
    }

    /// Adds the bounds of the identity columns `pruning` reads to every
    /// batch's `statistics` that `keep` still keeps, returning whether any
    /// bound was added.
    ///
    /// Recorded bounds cover only primitive columns, so a UTF8 or
    /// fixed-size binary identity is bounded here, per query, and only when
    /// the predicate reads it: appends pay nothing, and a query without an
    /// identity predicate scans no identity values. A column is bounded only
    /// when it is read uncast (`kept`) and stored in the type `schema` reads;
    /// [`identity_bounds`] leaves a column holding an over-long value
    /// unknown. `statistics` index-align with the captured batches and
    /// `schema`'s columns.
    pub(super) fn bound_identities(
        &self,
        pruning: &crate::scan_sizing::BatchPruning,
        schema: &SchemaRef,
        kept: &[Option<usize>],
        keep: &[bool],
        statistics: &mut [Arc<Statistics>],
    ) -> bool {
        let columns: Vec<(usize, usize)> =
            datafusion::physical_expr::utils::collect_columns(pruning.predicate().orig_expr())
                .iter()
                .map(datafusion::physical_expr::expressions::Column::index)
                .filter_map(|at| {
                    let field = schema.fields().get(at)?;
                    matches!(
                        field.data_type(),
                        DataType::Utf8
                            | DataType::LargeUtf8
                            | DataType::Utf8View
                            | DataType::FixedSizeBinary(_)
                    )
                    .then_some((at, (*kept.get(at)?)?))
                })
                .collect();
        if columns.is_empty() || keep.len() != statistics.len() {
            return false;
        }
        let mut bounded = false;
        let batches = self.runs.iter().flat_map(|run| run.batches.iter());
        for ((batch, bounds), _) in batches
            .zip(statistics.iter_mut())
            .zip(keep)
            .filter(|(_, keep)| **keep)
        {
            let mut added: Option<Statistics> = None;
            for &(at, source) in &columns {
                let Some(column) = batch.columns().get(source) else {
                    continue;
                };
                if column.data_type() != schema.field(at).data_type() {
                    continue;
                }
                if let Some((min, max)) = identity_bounds(column.as_ref()) {
                    let column = &mut added
                        .get_or_insert_with(|| Statistics::clone(bounds))
                        .column_statistics[at];
                    column.min_value = Precision::Exact(min);
                    column.max_value = Precision::Exact(max);
                }
            }
            if let Some(added) = added {
                *bounds = Arc::new(added);
                bounded = true;
            }
        }
        bounded
    }

    /// Returns column `column` of `physical`, a [`physical_projection`] of
    /// one captured batch, in its logical type: a shredded Variant
    /// reconstructed from its typed leaves and residual, and a field the
    /// batch stored under an earlier type cast to the required one.
    ///
    /// `projection` is the [`physical_projection`] that built `physical`, so
    /// both index the same required fields, and each source ordinal it holds
    /// indexes this generation's schema.
    ///
    /// # Errors
    ///
    /// Returns an internal error when Variant reconstruction or the cast fails.
    ///
    /// # Panics
    ///
    /// Panics when `column` is not a column of both `projection` and
    /// `physical`, or a source ordinal is outside this generation's schema;
    /// callers pass only the projection that built `physical`.
    pub(super) fn logical_column(
        &self,
        projection: &[(FieldRef, Option<usize>)],
        physical: &RecordBatch,
        column: usize,
    ) -> Result<arrow::array::ArrayRef, ScribeError> {
        let (field, source) = &projection[column];
        let stored = physical.column(column);
        let Some(source) = source else {
            return Ok(Arc::clone(stored));
        };
        #[cfg(any(test, feature = "test-support"))]
        if stored.data_type() != self.schema.field(*source).data_type() {
            VARIANT_RECONSTRUCTIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        let logical = crate::schema::logical_column(
            &physical.schema_ref().fields()[column],
            stored,
            self.schema.field(*source),
        )
        .map_err(|detail| ScribeError::Internal {
            detail: format!("live-tail Variant reconstruction failed: {detail}"),
        })?;
        if logical.data_type() == field.data_type() {
            Ok(logical)
        } else {
            arrow::compute::cast(&logical, field.data_type()).map_err(|error| {
                ScribeError::Internal {
                    detail: format!("live-tail Arrow projection failed: {error}"),
                }
            })
        }
    }

    /// Returns `physical`, a [`physical_projection`] of one captured batch,
    /// in the logical `schema` of the required fields, every column
    /// converted by [`Self::logical_column`].
    ///
    /// # Errors
    ///
    /// Returns an internal error when a column does not convert or Arrow
    /// rejects the batch.
    pub(super) fn logical_batch(
        &self,
        schema: &SchemaRef,
        projection: &[(FieldRef, Option<usize>)],
        physical: &RecordBatch,
    ) -> Result<RecordBatch, ScribeError> {
        let columns = (0..projection.len())
            .map(|column| self.logical_column(projection, physical, column))
            .collect::<Result<Vec<_>, _>>()?;
        RecordBatch::try_new_with_options(
            Arc::clone(schema),
            columns,
            &arrow::array::RecordBatchOptions::new().with_row_count(Some(physical.num_rows())),
        )
        .map_err(|error| ScribeError::Internal {
            detail: format!("live-tail Arrow projection failed: {error}"),
        })
    }
}

/// Shredded Variant columns this process's live reads have reconstructed into
/// their logical storage, across every read.
#[cfg(any(test, feature = "test-support"))]
pub(super) static VARIANT_RECONSTRUCTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Returns how many shredded Variant batch columns live reads have
/// reconstructed in this process.
///
/// A read that serves a covered path from typed leaves adds nothing, so a
/// journey can tell leaf execution from a whole-root reconstruction that
/// happens to return the same answer.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn variant_reconstructions_for_test() -> usize {
    VARIANT_RECONSTRUCTIONS.load(std::sync::atomic::Ordering::Acquire)
}

/// Returns the rows and decoded bytes of the captured batches live reads on
/// this thread examined, as [`crate::scribe::profile::record_live_scan`]
/// counts them.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn live_scan_for_test() -> (u64, u64) {
    crate::scribe::profile::LIVE_SCAN.with(std::cell::Cell::get)
}

/// The ordered outputs and exact filter one live read evaluates in place of
/// returning its required fields whole.
///
/// Both are planned over the read's required fields, in order, so a read
/// returns exactly the rows `filter` keeps and exactly the columns `outputs`
/// names, repeated or reordered as they are listed. An input only `filter`
/// reads never reaches the output, and an empty `outputs` returns each kept
/// batch's row count with no column.
#[derive(Debug, Clone)]
pub struct ReadRequirements {
    /// Predicate every returned row satisfies, or `None` to keep every row.
    pub filter: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    /// Expressions the read returns, in order, under their aliases.
    pub outputs: datafusion::physical_expr::projection::ProjectionExprs,
}

impl ReadRequirements {
    /// Adapts the filter and every computed output to one generation's
    /// `physical` layout of the `logical` required fields, through
    /// `DataFusion`'s [`DefaultPhysicalExprAdapterFactory`], so a Variant
    /// path reads its typed leaves. An expression that does not adapt is kept
    /// for evaluation over the logical rows.
    ///
    /// [`DefaultPhysicalExprAdapterFactory`]: datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory
    ///
    /// # Errors
    ///
    /// Returns an internal error when `outputs` do not plan over `logical`.
    pub(super) fn adapt(
        &self,
        logical: &SchemaRef,
        physical: &SchemaRef,
    ) -> Result<AdaptedRequirements, ScribeError> {
        use datafusion::physical_expr_adapter::PhysicalExprAdapterFactory as _;
        let schema =
            self.outputs
                .project_schema(logical)
                .map_err(|error| ScribeError::Internal {
                    detail: format!(
                        "live-tail outputs do not plan over the required fields: {error}"
                    ),
                })?;
        let adapter = datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory
            .create(Arc::clone(logical), Arc::clone(physical))
            .ok();
        let adapt = |expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>| {
            adapter
                .as_ref()
                .and_then(|adapter| adapter.rewrite(Arc::clone(expr)).ok())
        };
        Ok(AdaptedRequirements {
            filter: self.filter.as_ref().and_then(adapt),
            outputs: self
                .outputs
                .iter()
                .map(|output| {
                    output
                        .expr
                        .downcast_ref::<datafusion::physical_expr::expressions::Column>()
                        .is_none()
                        .then(|| adapt(&output.expr))
                        .flatten()
                })
                .collect(),
            schema: Arc::new(schema),
        })
    }
}

/// One generation's [`ReadRequirements`], adapted once to its physical layout.
#[derive(Debug)]
pub(super) struct AdaptedRequirements {
    /// The filter over the physical layout, or `None` when there is no filter
    /// or it did not adapt.
    pub(super) filter: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    /// Each output over the physical layout, index-aligned with the
    /// requirements' outputs; `None` for a bare column, which is converted
    /// alone, or an output that did not adapt.
    pub(super) outputs: Vec<Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>>,
    /// The output schema, planned over the logical required fields.
    pub(super) schema: SchemaRef,
}

impl AdaptedRequirements {
    /// Filters one `physical` batch exactly and evaluates the outputs over
    /// the rows it keeps, with `statistics` projected alongside and inexact
    /// once a row was dropped; `None` when no row is kept.
    ///
    /// Adapted expressions read the physical layout. A bare column output is
    /// converted on its own by `column`, so only the roots an output names
    /// whole are reconstructed. An expression that did not adapt, did not
    /// evaluate, or returned another type is evaluated over the logical rows
    /// `logical` builds, once per batch, so it keeps exact semantics.
    ///
    /// `self` was adapted from `requirements`, so its outputs and schema are
    /// index-aligned with the requirements' outputs, and `physical` and the
    /// batches `logical` builds carry the required fields in the order the
    /// outputs' bare columns index.
    ///
    /// Whenever it builds logical rows or filters, it passes `hold` every
    /// batch it then keeps, so the caller can charge that workspace while it
    /// is held; the workspace ends when this returns.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the logical fallback fails to build or
    /// evaluate, or the output batch cannot be assembled, and `hold`'s error
    /// when it refuses the workspace.
    ///
    /// # Panics
    ///
    /// Panics when a bare column output indexes past `physical` or the
    /// logical rows `logical` builds, through this indexing or `column`'s;
    /// the follower validates every ordinal against the signed closure first.
    pub(super) fn evaluate(
        &self,
        requirements: &ReadRequirements,
        mut physical: RecordBatch,
        statistics: &Arc<Statistics>,
        logical: impl Fn(&RecordBatch) -> Result<RecordBatch, ScribeError>,
        column: impl Fn(&RecordBatch, usize) -> Result<arrow::array::ArrayRef, ScribeError>,
        hold: impl Fn(&[RecordBatch]) -> Result<(), ScribeError>,
    ) -> Result<Option<(RecordBatch, Arc<Statistics>)>, ScribeError> {
        let mask = |expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                    batch: &RecordBatch| {
            expr.evaluate(batch)
                .and_then(|value| value.into_array(batch.num_rows()))
                .and_then(|mask| datafusion::common::cast::as_boolean_array(&mask).cloned())
        };
        let mut restored: Option<RecordBatch> = None;
        let mut statistics = Statistics::clone(statistics);
        if let Some(filter) = &requirements.filter {
            let kept = if let Some(kept) = self
                .filter
                .as_ref()
                .and_then(|adapted| mask(adapted, &physical).ok())
            {
                kept
            } else {
                let rows = logical(&physical)?;
                hold(&[physical.clone(), rows.clone()])?;
                let kept = mask(filter, &rows).map_err(requirement_failed)?;
                restored = Some(rows);
                kept
            };
            let rows = physical.num_rows();
            physical = arrow::compute::filter_record_batch(&physical, &kept)
                .map_err(requirement_failed)?;
            restored = restored
                .map(|rows| arrow::compute::filter_record_batch(&rows, &kept))
                .transpose()
                .map_err(requirement_failed)?;
            hold(
                &[Some(physical.clone()), restored.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
            )?;
            if physical.num_rows() == 0 {
                return Ok(None);
            }
            if physical.num_rows() != rows {
                statistics = statistics.to_inexact();
            }
        }
        let rows = physical.num_rows();
        let mut columns = Vec::with_capacity(self.outputs.len());
        for ((output, adapted), field) in requirements
            .outputs
            .iter()
            .zip(&self.outputs)
            .zip(self.schema.fields())
        {
            if let Some(source) = output
                .expr
                .downcast_ref::<datafusion::physical_expr::expressions::Column>()
            {
                columns.push(match &restored {
                    Some(rows) => Arc::clone(rows.column(source.index())),
                    None => column(&physical, source.index())?,
                });
                continue;
            }
            if let Some(value) = adapted
                .as_ref()
                .and_then(|adapted| adapted.evaluate(&physical).ok())
                .and_then(|value| value.into_array(rows).ok())
                .filter(|value| value.data_type() == field.data_type())
            {
                columns.push(value);
                continue;
            }
            let rows_batch = if let Some(rows) = &restored {
                rows
            } else {
                let rows = restored.insert(logical(&physical)?);
                hold(&[physical.clone(), rows.clone()])?;
                rows
            };
            columns.push(
                output
                    .expr
                    .evaluate(rows_batch)
                    .and_then(|value| value.into_array(rows))
                    .map_err(requirement_failed)?,
            );
        }
        let statistics = requirements
            .outputs
            .project_statistics(statistics, &self.schema)
            .map_err(requirement_failed)?;
        let batch = RecordBatch::try_new_with_options(
            Arc::clone(&self.schema),
            columns,
            &arrow::array::RecordBatchOptions::new().with_row_count(Some(rows)),
        )
        .map_err(requirement_failed)?;
        Ok(Some((batch, Arc::new(statistics))))
    }
}

/// One captured source's live read, prepared when the read opens: the
/// source's appends, the required fields' projection, and the expressions
/// adapted once to the source's layout, shared by every [`LiveBatch`] the
/// read retained from it.
///
/// It holds the source's accounting charge and the query's reservation, so
/// the captured buffers stay charged, and what evaluation allocates stays
/// reserved, while any of its batches lives.
#[derive(Debug)]
pub(super) struct PreparedSource {
    /// The captured appends and their accounting owner.
    pub(super) source: ReadableSource,
    /// The required fields in their logical types, the schema every
    /// evaluated batch is emitted in before `requirements` apply.
    pub(super) schema: SchemaRef,
    /// Each required field and the source column it reads, if any.
    pub(super) projection: Vec<(FieldRef, Option<usize>)>,
    /// The first kept batch's physical projection schema, reused for every
    /// batch that stores its projected columns in the same fields.
    pub(super) physical: SchemaRef,
    /// The read's requirements and their adaptation to the source's layout.
    pub(super) requirements: Option<(ReadRequirements, AdaptedRequirements)>,
    /// The pruning predicate adapted to a learned Variant layout, filtering
    /// such a batch before reconstruction; `None` for a canonical layout, a
    /// read with requirements, or a predicate that did not adapt.
    pub(super) predicate: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    /// The querying session's reservation of what evaluation allocates.
    pub(super) query: Arc<datafusion::execution::memory_pool::MemoryReservation>,
}

impl PreparedSource {
    /// Whether `batch` stores a projected column in another type than the
    /// source schema's, as a learned Variant layout does.
    pub(super) fn shredded(&self, batch: &RecordBatch) -> bool {
        self.projection.iter().any(|(_, source)| {
            source.is_some_and(|column| {
                batch.column(column).data_type() != self.source.schema.field(column).data_type()
            })
        })
    }

    /// Returns the bounds `batch`'s evaluation is known to keep, from its
    /// projected `bounds`: projected onto the requirements' outputs, and
    /// inexact when a requirement filter or a shredded batch's predicate may
    /// drop rows.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the bounds do not project onto the
    /// outputs.
    pub(super) fn output_statistics(
        &self,
        batch: &RecordBatch,
        bounds: &Arc<Statistics>,
    ) -> Result<Arc<Statistics>, ScribeError> {
        if let Some((requirements, adapted)) = &self.requirements {
            let bounds = if requirements.filter.is_some() {
                Statistics::clone(bounds).to_inexact()
            } else {
                Statistics::clone(bounds)
            };
            return requirements
                .outputs
                .project_statistics(bounds, &adapted.schema)
                .map(Arc::new)
                .map_err(requirement_failed);
        }
        Ok(if self.predicate.is_some() && self.shredded(batch) {
            Arc::new(Statistics::clone(bounds).to_inexact())
        } else {
            Arc::clone(bounds)
        })
    }

    /// Evaluates append `at` of run `run`, whose projected bounds are
    /// `statistics`: projects it to the required fields, filters it exactly
    /// and emits the requirements' outputs when the read has requirements,
    /// and otherwise filters a learned-layout batch by the adapted predicate
    /// before reconstructing its logical columns. Returns the batch with its
    /// bounds, inexact once a row was dropped, or `None` when no row is kept.
    ///
    /// A shredded Variant column is reconstructed from its typed leaves and
    /// residual, so memory unions with staged and published rows value for
    /// value; with requirements, a covered Variant path reads its typed
    /// leaves and only a root an output names whole is reconstructed (see
    /// [`AdaptedRequirements::evaluate`]). A predicate that does not evaluate
    /// filters nothing here; the query's own filter still runs.
    ///
    /// The batches at `ats` of `run` evaluate together: their physical
    /// projections are concatenated into one batch first, so each step below
    /// runs once for all of them. Every one of them stores its columns in
    /// [`Self::physical`]'s layout (see [`LiveBatch::joins`]).
    ///
    /// The output grows the query's reservation by the allocations it does
    /// not share with its captured batches. While the batches are joined,
    /// filtered, or reconstructed, workspace reservations beside them hold
    /// the batches evaluation copies; they are released before the output is
    /// reserved, so an allocation the output keeps from them is charged once.
    ///
    /// # Errors
    ///
    /// Returns an internal error when concatenation, Variant reconstruction,
    /// Arrow cast, requirement evaluation, or batch assembly fails, or the
    /// query's pool refuses a workspace or the output.
    ///
    /// # Panics
    ///
    /// Panics when `ats` is empty or names a batch `run` does not hold.
    pub(super) fn evaluate(
        &self,
        run: usize,
        ats: &[usize],
        mut statistics: Arc<Statistics>,
    ) -> Result<Option<(RecordBatch, Arc<Statistics>)>, ScribeError> {
        let source = &self.source;
        let appends = &source.runs[run];
        for &at in ats {
            count_examined(
                &appends.batches[at],
                appends.statistics.get(at).map(AsRef::as_ref),
                &self.projection,
            );
        }
        let batch = &appends.batches[ats[0]];
        // Every batch the output keeps derives from the source columns the
        // projection reads, so only their allocations can be shared with it;
        // they are collected once for every charge against these batches.
        let captured = crate::scribe::memory::allocations(ats.iter().flat_map(|&at| {
            self.projection.iter().filter_map(move |(_, source)| {
                source.map(|column| appends.batches[at].column(column))
            })
        }));
        let projected = |at: usize| {
            physical_projection(
                &appends.batches[at],
                &self.schema,
                &self.projection,
                Some(&self.physical),
            )
        };
        let joined = self.query.new_empty();
        let (mut physical, held) = if let [at] = ats {
            (projected(*at), captured.clone())
        } else {
            let parts: Vec<RecordBatch> = ats.iter().map(|&at| projected(at)).collect();
            let physical =
                arrow::compute::concat_batches(&self.physical, &parts).map_err(|error| {
                    ScribeError::Internal {
                        detail: format!("live-tail batch concatenation failed: {error}"),
                    }
                })?;
            joined
                .try_resize(crate::scribe::memory::unshared_beyond(
                    std::slice::from_ref(&physical),
                    captured.clone(),
                ))
                .map_err(query_memory_refused)?;
            // `joined` charges the concatenation, so a batch held below
            // shares its allocations as it shares the captured ones.
            let mut held = captured.clone();
            held.extend(crate::scribe::memory::allocations(physical.columns()));
            held.sort_unstable();
            held.dedup();
            (physical, held)
        };
        let workspace = self.query.new_empty();
        let hold = |batches: &[RecordBatch]| {
            workspace
                .try_resize(crate::scribe::memory::unshared_beyond(
                    batches,
                    held.clone(),
                ))
                .map_err(query_memory_refused)
        };
        let batch = if let Some((requirements, adapted)) = &self.requirements {
            let Some((batch, evaluated)) = adapted.evaluate(
                requirements,
                physical,
                &statistics,
                |physical| source.logical_batch(&self.schema, &self.projection, physical),
                |physical, column| source.logical_column(&self.projection, physical, column),
                hold,
            )?
            else {
                return Ok(None);
            };
            statistics = evaluated;
            batch
        } else {
            if let Some(kept) = self
                .predicate
                .as_ref()
                .filter(|_| self.shredded(batch))
                .and_then(|predicate| {
                    datafusion::physical_plan::filter::batch_filter(&physical, predicate).ok()
                })
            {
                if kept.num_rows() == 0 {
                    return Ok(None);
                }
                hold(std::slice::from_ref(&kept))?;
                if kept.num_rows() != physical.num_rows() {
                    statistics = Arc::new(Statistics::clone(&statistics).to_inexact());
                }
                physical = kept;
            }
            source.logical_batch(&self.schema, &self.projection, &physical)?
        };
        // The workspaces are gone once the output exists, so the query takes
        // over whatever allocations the output kept from them.
        drop(workspace);
        drop(joined);
        self.query
            .try_grow(crate::scribe::memory::unshared_beyond(
                std::slice::from_ref(&batch),
                captured,
            ))
            .map_err(query_memory_refused)?;
        Ok(Some((batch, statistics)))
    }
}

/// One captured memory batch a live read retained, evaluated only when its
/// consumer asks for it.
///
/// Cloning shares the prepared source; the batch's rows are never copied
/// until [`Self::evaluate`] runs, and each evaluation works from the exact
/// captured snapshot, never from the memtable's current state.
#[derive(Debug, Clone)]
pub struct LiveBatch {
    /// The prepared read of the source holding the batch.
    pub(super) source: Arc<PreparedSource>,
    /// The append run holding the batch.
    pub(super) run: usize,
    /// The batch's position in `run`.
    pub(super) at: usize,
    /// The batch's bounds projected to the required fields.
    pub(super) bounds: Arc<Statistics>,
    /// The bounds of the rows evaluation emits, inexact when it may drop rows.
    pub(super) statistics: Arc<Statistics>,
}

impl LiveBatch {
    /// Returns the bounds of the rows [`Self::evaluate`] emits, column for
    /// column with its output; inexact when evaluation may drop rows.
    pub fn statistics(&self) -> &Arc<Statistics> {
        &self.statistics
    }

    /// Returns the rows the captured batch holds before evaluation.
    pub fn rows(&self) -> usize {
        self.source.source.runs[self.run].batches[self.at].num_rows()
    }

    /// Whether [`Self::evaluate_joined`] can evaluate `other` together with
    /// this batch: both are batches of one prepared read and append run, and
    /// both store the read's columns in its physical layout, so their
    /// physical projections concatenate.
    pub fn joins(&self, other: &Self) -> bool {
        let stores_like = |batch: &Self| {
            stores_like(
                &self.source.source.runs[batch.run].batches[batch.at],
                &self.source.projection,
                &self.source.physical,
            )
        };
        Arc::ptr_eq(&self.source, &other.source)
            && self.run == other.run
            && stores_like(self)
            && stores_like(other)
    }

    /// Evaluates `batches`, each joining the first (see [`Self::joins`]), as
    /// one: their rows, in order, filtered, projected, and reconstructed in
    /// one pass, or `None` when no row is kept or `batches` is empty. A lone
    /// batch evaluates in whatever layout it stores.
    ///
    /// # Errors
    ///
    /// Returns an internal error when one of several batches does not join
    /// the first, or
    /// [`Self::evaluate`]'s error.
    pub fn evaluate_joined(batches: &[Self]) -> Result<Option<RecordBatch>, ScribeError> {
        let Some(first) = batches.first() else {
            return Ok(None);
        };
        if batches.len() > 1 && !batches.iter().all(|batch| first.joins(batch)) {
            return Err(ScribeError::Internal {
                detail: "live-tail batches evaluated together do not join".to_owned(),
            });
        }
        let ats: Vec<usize> = batches.iter().map(|batch| batch.at).collect();
        Ok(first
            .source
            .evaluate(first.run, &ats, Arc::clone(&first.bounds))?
            .map(|(batch, _)| batch))
    }

    /// Filters, projects, and reconstructs the batch now, returning its rows
    /// in the read's output columns, or `None` when no row is kept.
    ///
    /// # Errors
    ///
    /// Returns an internal error when evaluation fails or the query's pool
    /// refuses what it allocates (see [`PreparedSource::evaluate`]).
    #[cfg(test)]
    pub fn evaluate(&self) -> Result<Option<RecordBatch>, ScribeError> {
        Ok(self
            .source
            .evaluate(self.run, &[self.at], Arc::clone(&self.bounds))?
            .map(|(batch, _)| batch))
    }

    /// Evaluates the batch as a [`ReadableBatch`] carrying its evaluated
    /// bounds, or `None` when no row is kept.
    ///
    /// # Errors
    ///
    /// Returns [`Self::evaluate`]'s error.
    #[cfg(test)]
    pub fn readable(&self) -> Result<Option<ReadableBatch>, ScribeError> {
        let source = &self.source.source;
        Ok(self
            .source
            .evaluate(self.run, &[self.at], Arc::clone(&self.bounds))?
            .map(|(batch, statistics)| ReadableBatch {
                partition_day: source.seal_key.partition.time(),
                wal_lsn_max: source.runs[self.run].wal_lsns[self.at],
                batch,
                statistics,
                generation: source.generation,
            }))
    }
}

/// The internal error of a live read's requirement evaluation failing.
pub(super) fn requirement_failed(error: impl std::fmt::Display) -> ScribeError {
    ScribeError::Internal {
        detail: format!("live-tail requirement evaluation failed: {error}"),
    }
}

/// The internal error of a live read's query memory pool refusing a charge.
pub(super) fn query_memory_refused(error: datafusion::error::DataFusionError) -> ScribeError {
    ScribeError::Internal {
        detail: format!("live-tail query memory refused: {error}"),
    }
}

/// Counts `batch`, one captured batch a live read is about to evaluate, as
/// examined (see [`crate::scribe::profile::record_live_scan`]): all its rows,
/// before any row filter, and the byte size `recorded` holds for each column
/// `projection` reads, measured from the batch only when none was recorded.
/// A required field the batch predates reads no stored column and adds no
/// bytes. Outside a benchmark or test-support build nothing is counted, so
/// an ordinary read does no accounting.
pub(super) fn count_examined(
    batch: &RecordBatch,
    recorded: Option<&Statistics>,
    projection: &[(FieldRef, Option<usize>)],
) {
    if !(wyrd_benchmark::enabled() || cfg!(feature = "test-support")) {
        return;
    }
    let bytes = projection
        .iter()
        .filter_map(|(_, source)| *source)
        .map(|column| {
            recorded
                .and_then(|bounds| bounds.column_statistics.get(column))
                .and_then(|bounds| bounds.byte_size.get_value().copied())
                .or_else(|| batch.column(column).to_data().get_slice_memory_size().ok())
                .unwrap_or(0) as u64
        })
        .fold(0_u64, u64::saturating_add);
    crate::scribe::profile::record_live_scan(batch.num_rows() as u64, bytes);
}

/// Returns `batch`'s columns `projection` reads, unconverted, under the names
/// of `schema`, with a projected field the batch predates filled with nulls:
/// the stored layout a capture filters before reconstructing it in `schema`.
///
/// `cached` is a schema an earlier batch's projection built; it is reused,
/// rather than rebuilt, when `batch` stores every projected column in a field
/// of the same type, nullability, and metadata.
///
/// # Panics
///
/// Never in practice: every column comes from `batch` or is built at its row
/// count, under its own field.
pub(super) fn physical_projection(
    batch: &RecordBatch,
    schema: &SchemaRef,
    projection: &[(FieldRef, Option<usize>)],
    cached: Option<&SchemaRef>,
) -> RecordBatch {
    let stored = batch.schema_ref();
    let columns = projection
        .iter()
        .map(|(field, source)| match source {
            Some(column) => Arc::clone(batch.column(*column)),
            None => arrow::array::new_null_array(field.data_type(), batch.num_rows()),
        })
        .collect();
    let physical = cached
        .filter(|cached| stores_like(batch, projection, cached))
        .map_or_else(
            || {
                Arc::new(Schema::new(
                    projection
                        .iter()
                        .zip(schema.fields())
                        .map(|((_, source), named)| match source {
                            Some(column) => {
                                Arc::new(stored.field(*column).clone().with_name(named.name()))
                            }
                            None => Arc::clone(named),
                        })
                        .collect::<Vec<_>>(),
                ))
            },
            Arc::clone,
        );
    RecordBatch::try_new_with_options(
        physical,
        columns,
        &arrow::array::RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .expect("columns taken from one batch share its row count and their own fields")
}

/// Whether `batch` stores every column `projection` reads in a field of the
/// type, nullability, and metadata of `physical`'s field for it, so its
/// [`physical_projection`] is in `physical`'s layout.
pub(super) fn stores_like(
    batch: &RecordBatch,
    projection: &[(FieldRef, Option<usize>)],
    physical: &Schema,
) -> bool {
    let stored = batch.schema_ref();
    projection
        .iter()
        .zip(physical.fields())
        .all(|((_, source), field)| {
            source.is_none_or(|column| {
                let stored = stored.field(column);
                stored.data_type() == field.data_type()
                    && stored.is_nullable() == field.is_nullable()
                    && stored.metadata() == field.metadata()
            })
        })
}

/// Longest identity value, in bytes, a query-time bound holds.
///
/// Trace, span, and parent ids are at most 32 hex characters; a column holding
/// a longer value is free text, whose bounds would cost a long comparison per
/// row and rarely prune.
pub(super) const IDENTITY_BOUND_BYTES: usize = 64;

/// Returns a UTF8 or fixed-size binary `column`'s minimum and maximum in one
/// pass, or `None` when it holds no non-null value, holds a value longer than
/// [`IDENTITY_BOUND_BYTES`], or has another type.
///
/// Values compare as bytes, which is `DataFusion`'s string and binary order.
pub(super) fn identity_bounds(
    column: &dyn arrow::array::Array,
) -> Option<(ScalarValue, ScalarValue)> {
    use arrow::array::AsArray as _;
    pub(super) fn extrema<'a, T: AsRef<[u8]> + Ord + ?Sized + 'a>(
        values: impl IntoIterator<Item = Option<&'a T>>,
    ) -> Option<(&'a T, &'a T)> {
        let mut bounds: Option<(&T, &T)> = None;
        for value in values.into_iter().flatten() {
            if value.as_ref().len() > IDENTITY_BOUND_BYTES {
                return None;
            }
            bounds = Some(bounds.map_or((value, value), |(min, max)| {
                (min.min(value), max.max(value))
            }));
        }
        bounds
    }
    let text = |(min, max): (&str, &str)| (min.to_owned(), max.to_owned());
    match column.data_type() {
        DataType::Utf8 => extrema(column.as_string::<i32>())
            .map(text)
            .map(|(min, max)| (ScalarValue::Utf8(Some(min)), ScalarValue::Utf8(Some(max)))),
        DataType::LargeUtf8 => extrema(column.as_string::<i64>())
            .map(text)
            .map(|(min, max)| {
                (
                    ScalarValue::LargeUtf8(Some(min)),
                    ScalarValue::LargeUtf8(Some(max)),
                )
            }),
        DataType::Utf8View => extrema(column.as_string_view())
            .map(text)
            .map(|(min, max)| {
                (
                    ScalarValue::Utf8View(Some(min)),
                    ScalarValue::Utf8View(Some(max)),
                )
            }),
        DataType::FixedSizeBinary(width) => {
            extrema(column.as_fixed_size_binary()).map(|(min, max)| {
                (
                    ScalarValue::FixedSizeBinary(*width, Some(min.to_vec())),
                    ScalarValue::FixedSizeBinary(*width, Some(max.to_vec())),
                )
            })
        }
        _ => None,
    }
}

/// Resolves each required field to its column in one captured schema.
///
/// A required field carrying a `PARQUET:field_id` matches the column with the
/// same id when the captured schema carries ids, so a column renamed after the
/// rows were admitted still resolves, and a column added after them resolves
/// to `None`. A field without an id selects the captured column of that name
/// unchanged, and that column must be present. An empty `required` selects
/// every captured column.
///
/// # Errors
///
/// Returns an internal error when a field without an id is absent, or when
/// two required fields resolve to the same column.
pub(super) fn projection_indices(
    schema: &SchemaRef,
    required: &[FieldRef],
) -> Result<Vec<(FieldRef, Option<usize>)>, ScribeError> {
    if required.is_empty() {
        return Ok(schema
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| (Arc::clone(field), Some(index)))
            .collect());
    }
    let field_id = |field: &FieldRef| field.metadata().get(PARQUET_FIELD_ID).cloned();
    let schema_has_ids = schema
        .fields()
        .iter()
        .any(|field| field_id(field).is_some());
    let mut projection: Vec<(FieldRef, Option<usize>)> = Vec::with_capacity(required.len());
    for field in required {
        let (target, index) = if let Some(id) = field_id(field).filter(|_| schema_has_ids) {
            (
                Arc::clone(field),
                schema
                    .fields()
                    .iter()
                    .position(|column| field_id(column).as_ref() == Some(&id)),
            )
        } else {
            let index = schema
                .index_of(field.name())
                .map_err(|_| ScribeError::Internal {
                    detail: format!(
                        "live-tail required column is not in the table schema: {}",
                        field.name()
                    ),
                })?;
            (Arc::clone(&schema.fields()[index]), Some(index))
        };
        if index.is_some() && projection.iter().any(|(_, kept)| *kept == index) {
            return Err(ScribeError::Internal {
                detail: format!("live-tail required column is duplicated: {}", field.name()),
            });
        }
        projection.push((target, index));
    }
    Ok(projection)
}

/// Returns the bytes one batch adds to the memtable's charged ownership.
///
/// This is the same measure preprocessing charged when it admitted the rows,
/// so the freeze that moves a generation from active to immutable ownership
/// transfers exactly what the insert reserved. Summing Arrow's per-column
/// allocation instead would charge a zero-copy native frame once per column and
/// break that transfer.
pub(super) fn estimate_batch_bytes(batch: &RecordBatch) -> usize {
    crate::scribe::memory::retained_arrow_bytes(batch)
}
