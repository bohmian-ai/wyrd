//! Bifrost's Vortex data-file format owner.
//!
//! Every Bifrost Vortex object is written through [`BifrostVortexWriter`] on a
//! bounded fork of one process session, and every read opens it on a bounded
//! fork of the same session. The fork charges every buffer to the caller's
//! [`AllocationBudget`], keeps one CPU chunk in flight, writes only the frozen
//! core edition plus Wyrd's owned `wyrd2026.11.0` layouts, and decodes only the
//! bounded encodings. [`seal`] owns the keyed metadata that binds each file to
//! its tenant, original Arrow schema and writer recipe.
//!
//! Wyrd decides which Arrow types its tables write. Vortex cannot carry Arrow
//! `FixedSizeBinary`, so [`storage_schema`] stores those columns as `Binary`
//! and the sealed schema keeps the original width; a reader casts back through
//! DataFusion's schema adapter. Vortex's bounded import owns which other types
//! it admits.

pub mod evidence;
pub mod seal;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, LazyLock, Mutex};

use arrow::array::{ArrayRef as ArrowArrayRef, RecordBatch, RecordBatchOptions};
use arrow::datatypes::{DataType, Field, FieldRef, Fields, Schema, SchemaRef};
use arrow::error::ArrowError;
use serde::{Deserialize, Serialize};
use vortex::VortexSessionDefault;
use vortex::arrow::ArrowSessionExt;
use vortex::bounded::{BOUNDED_CORE_EDITION, bounded_write_strategy_builder, fork_bounded_session};
use vortex::buffer::{AllocationBudget, BufferAllocatorRef};
use vortex::dtype::{DType, FieldPath};
use vortex::error::{VortexError, VortexResult};
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteSummary, Writer,
};
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::io::runtime::{BlockingRuntime, Handle};
use vortex::io::session::RuntimeSessionExt;
use vortex::io::{IoBuf, VortexWrite};
use vortex::layout::scan::split_by::SplitBy;
use vortex::session::VortexSession;
use vortex_wyrd::variant::WyrdVariant;
use vortex_wyrd::{BloomColumn, WYRD_2026_11_0, wyrd_table_strategy};
use wyrd_spec::DataTenantId;
use wyrd_types::variant::{is_variant, variant_storage_type};

use crate::parquet::writer_properties::BLOOM_FPP;
use crate::tables::fields::PARQUET_FIELD_ID;

pub use seal::{
    KEY_IDENTITY, KEY_SCHEMA, KEY_TENANT, SealRefusal, SealedObjectV1, StagedMemberFacts,
    VortexFileIdentityV1, VortexSeal,
};

/// File extension of every Bifrost Vortex object.
pub const VORTEX_EXTENSION: &str = "vortex";

/// The owned structural layouts every Bifrost Vortex writer routes through,
/// exactly the members of [`WYRD_2026_11_0`].
pub(crate) const WRITTEN_LAYOUTS: [&str; 3] = ["wyrd.bloom.v1", "wyrd.list.v1", "wyrd.variant.v1"];

/// The editions every Bifrost Vortex writer enables, in recipe order.
pub(crate) fn written_editions() -> [String; 2] {
    [BOUNDED_CORE_EDITION.to_string(), WYRD_2026_11_0.to_string()]
}

/// One Bloom-filtered column as the recipe records it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredBloom {
    /// Top-level column name.
    pub column: String,
    /// Iceberg field ID of the column.
    pub field_id: i32,
    /// Target false-positive probability the filters were sized for.
    pub fpp: f64,
}

/// Why a Bifrost Vortex write or open failed.
#[derive(Debug, thiserror::Error)]
pub enum VortexFormatError {
    /// A Bloom column is missing from the schema or has no field ID.
    #[error("Bifrost Vortex Bloom column {0} has no top-level field ID")]
    BloomColumn(String),
    /// The seal could not be built or encoded.
    #[error("Bifrost Vortex seal: {0}")]
    Seal(String),
    /// The sink was still shared when the write finished.
    #[error("Bifrost Vortex sink is still shared after the write finished")]
    Sink,
    /// Arrow refused a cast to the storage schema.
    #[error(transparent)]
    Arrow(#[from] ArrowError),
    /// Vortex refused the operation, including a budget refusal.
    #[error(transparent)]
    Vortex(#[from] VortexError),
    /// A sealed object's seal refused the read.
    #[error("Bifrost Vortex seal refused: {0}")]
    Refused(#[from] SealRefusal),
}

/// The process session every bounded session forks: the default registry
/// plus Wyrd's owned layouts and edition.
///
/// # Panics
///
/// Panics on first use only if the default session already declares the
/// `wyrd` edition family, which a fresh session never does.
static PROCESS: LazyLock<VortexSession> = LazyLock::new(|| {
    let session = VortexSession::default();
    vortex_wyrd::initialize(&session)
        .expect("a fresh Vortex session has no wyrd edition family declared");
    session
});

/// A bounded session that charges every buffer to `budget` and places async,
/// IO and CPU work through `handle`.
///
/// The fork enables `wyrd2026.11.0` next to the frozen core edition and
/// registers `wyrd.variant_get`, whose evaluation charges the same allocator.
///
/// # Errors
///
/// Returns the Vortex error when the process session cannot be forked or the
/// Wyrd edition cannot be enabled.
pub fn bounded_session(
    budget: Arc<dyn AllocationBudget>,
    handle: Handle,
) -> VortexResult<VortexSession> {
    let session = fork_bounded_session(
        &PROCESS,
        BufferAllocatorRef::statically_allocated().with_budget(budget),
    )?;
    vortex_wyrd::initialize(&session)?;
    Ok(session.with_handle(handle))
}

/// The schema Bifrost stores in a Vortex file for `schema`.
///
/// `FixedSizeBinary` becomes `Binary` at any depth outside a Variant; every
/// other field, and all field metadata, is unchanged.
#[must_use]
pub fn storage_schema(schema: &Schema) -> SchemaRef {
    let fields = schema
        .fields()
        .iter()
        .map(storage_field)
        .collect::<Fields>();
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

/// The Vortex dtype of a storage schema.
///
/// # Errors
///
/// Returns the Vortex error when a field has no Vortex import.
pub fn storage_dtype(storage: &Schema) -> VortexResult<DType> {
    PROCESS.arrow().from_arrow_schema(storage)
}

/// The storage field of `field`; see [`storage_schema`].
fn storage_field(field: &FieldRef) -> FieldRef {
    let data_type = match field.data_type() {
        _ if is_variant(field) => return Arc::clone(field),
        DataType::FixedSizeBinary(_) => DataType::Binary,
        DataType::List(element) => DataType::List(storage_field(element)),
        DataType::Struct(children) => {
            DataType::Struct(children.iter().map(storage_field).collect::<Fields>())
        }
        _ => return Arc::clone(field),
    };
    if &data_type == field.data_type() {
        return Arc::clone(field);
    }
    Arc::new(
        Field::new(field.name(), data_type, field.is_nullable())
            .with_metadata(field.metadata().clone()),
    )
}

/// `field` with every Variant at any depth in its canonical unshredded
/// storage, keeping names, nullability and field metadata.
fn logical_field(field: &FieldRef) -> FieldRef {
    let data_type = if is_variant(field) {
        variant_storage_type()
    } else {
        match field.data_type() {
            DataType::List(element) => DataType::List(logical_field(element)),
            DataType::Struct(children) => {
                DataType::Struct(children.iter().map(logical_field).collect())
            }
            _ => return Arc::clone(field),
        }
    };
    Arc::new(
        Field::new(field.name(), data_type, field.is_nullable())
            .with_metadata(field.metadata().clone()),
    )
}

/// A synchronous sink shared with the async writer, so the caller gets it
/// back once the write finishes.
struct SharedSink<W>(Arc<Mutex<W>>);

impl<W: Write + Send + 'static> SharedSink<W> {
    /// Runs `op` on the sink.
    ///
    /// # Errors
    ///
    /// Returns the sink's error, or an error when a panicking write poisoned
    /// the sink.
    fn with<R>(&self, op: impl FnOnce(&mut W) -> std::io::Result<R>) -> std::io::Result<R> {
        let mut sink = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("Bifrost Vortex sink poisoned by a panic"))?;
        op(&mut sink)
    }
}

impl<W: Write + Send + 'static> VortexWrite for SharedSink<W> {
    fn write_all<B: IoBuf>(
        &mut self,
        buffer: B,
    ) -> impl Future<Output = std::io::Result<B>> + Send {
        std::future::ready(
            self.with(|sink| sink.write_all(buffer.as_slice()))
                .map(|()| buffer),
        )
    }

    fn flush(&mut self) -> impl Future<Output = std::io::Result<()>> + Send {
        std::future::ready(self.with(Write::flush))
    }

    fn shutdown(&mut self) -> impl Future<Output = std::io::Result<()>> + Send {
        std::future::ready(self.with(Write::flush))
    }
}

/// Writes one Bifrost Vortex object on the calling thread.
///
/// Opened on a table's logical schema and Bloom columns; each
/// [`Self::write`] appends one batch, and [`Self::finish`] stores the seal
/// and returns the sink. Compression, layout and Bloom building run on the
/// calling thread inside a private current-thread executor, so a Scribe lane
/// that calls the writer does all of its CPU work.
pub struct BifrostVortexWriter<W> {
    /// Drives the writer's futures on the calling thread.
    runtime: CurrentThreadRuntime,
    /// The open Vortex writer.
    writer: Writer<'static>,
    /// The sink, shared with `writer` until it finishes.
    sink: Arc<Mutex<W>>,
    /// The bounded session the writer charges.
    session: VortexSession,
    /// The logical schema the seal records.
    schema: SchemaRef,
    /// The last batch schema written and its storage schema, so a file's
    /// batches, which share one schema, resolve their storage once.
    storage: Option<(SchemaRef, SchemaRef)>,
    /// The Bloom columns the recipe records.
    blooms: Vec<StoredBloom>,
    /// The writing facts the seal binds.
    object: SealedObjectV1,
}

impl<W: Write + Send + 'static> BifrostVortexWriter<W> {
    /// Opens a writer of `schema` into `sink` for `object`, with Bloom
    /// filters on the Bloom set of its layout and every buffer charged to
    /// `budget`.
    ///
    /// `schema` may name a Variant column shredded or not; the seal records
    /// every Variant as its canonical unshredded storage, the logical schema
    /// a reader is planned against.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::BloomColumn`] for a Bloom column without a
    /// top-level field ID, and the Vortex error when a type has no bounded
    /// Vortex import or the session or a Bloom column cannot be built.
    pub fn try_new(
        sink: W,
        schema: &Schema,
        object: SealedObjectV1,
        budget: Arc<dyn AllocationBudget>,
    ) -> Result<Self, VortexFormatError> {
        let schema = Arc::new(Schema::new_with_metadata(
            schema
                .fields()
                .iter()
                .map(logical_field)
                .collect::<Fields>(),
            schema.metadata().clone(),
        ));
        let storage = storage_schema(&schema);
        let dtype = storage_dtype(&storage)?;
        let blooms = object
            .layout
            .bloom_columns
            .iter()
            .map(|column| {
                let field_id = schema
                    .field_with_name(column)
                    .ok()
                    .and_then(|field| field.metadata().get(PARQUET_FIELD_ID))
                    .and_then(|id| id.parse::<i32>().ok())
                    .ok_or_else(|| VortexFormatError::BloomColumn(column.clone()))?;
                Ok(StoredBloom {
                    column: column.clone(),
                    field_id,
                    fpp: BLOOM_FPP,
                })
            })
            .collect::<Result<Vec<_>, VortexFormatError>>()?;
        let columns = blooms
            .iter()
            .map(|bloom| {
                BloomColumn::try_new(
                    FieldPath::from_name(bloom.column.as_str()),
                    bloom.field_id,
                    bloom.fpp,
                )
            })
            .collect::<VortexResult<Vec<_>>>()?;
        let runtime = CurrentThreadRuntime::new();
        let session = bounded_session(budget, runtime.handle())?;
        let strategy = bounded_write_strategy_builder(&session)
            .with_table_customizer(move |table| wyrd_table_strategy(table, &columns))
            .build();
        let sink = Arc::new(Mutex::new(sink));
        let writer = session
            .write_options()
            .with_strategy(strategy)
            .writer(SharedSink(Arc::clone(&sink)), dtype);
        Ok(Self {
            runtime,
            writer,
            sink,
            session,
            schema,
            storage: None,
            blooms,
            object,
        })
    }

    /// Appends `batch`, whose columns follow the writer's schema.
    ///
    /// A Variant column may arrive shredded: its storage is chosen by the
    /// Wyrd Variant layout, and its dtype is the same either way.
    ///
    /// # Errors
    ///
    /// Returns the Arrow or Vortex error when the batch cannot be converted,
    /// does not match the writer's dtype, or the budget refuses a buffer.
    pub fn write(&mut self, batch: &RecordBatch) -> Result<(), VortexFormatError> {
        let storage = match &self.storage {
            Some((source, storage)) if Arc::ptr_eq(source, batch.schema_ref()) => {
                Arc::clone(storage)
            }
            _ => {
                let storage = storage_schema(batch.schema_ref());
                self.storage = Some((batch.schema(), Arc::clone(&storage)));
                storage
            }
        };
        let columns = batch
            .columns()
            .iter()
            .zip(storage.fields())
            .map(|(column, field)| {
                if column.data_type() == field.data_type() {
                    Ok(Arc::clone(column))
                } else {
                    arrow::compute::cast(column, field.data_type())
                }
            })
            .collect::<Result<Vec<ArrowArrayRef>, _>>()?;
        let batch = RecordBatch::try_new(Arc::clone(&storage), columns)?;
        let array = self
            .session
            .arrow()
            .from_arrow_record_batch(batch, &storage)?;
        self.runtime.block_on(self.writer.push(array))?;
        Ok(())
    }

    /// The file's size if it sealed now, footer excluded: bytes handed to
    /// the sink, compressed bytes held, and bytes not yet compressed at the
    /// ratio measured so far.
    #[must_use]
    pub fn estimated_size(&self) -> u64 {
        self.writer.estimated_size()
    }

    /// Seals the file for its object and `tenant`, writes the footer and
    /// returns the summary, the seal it wrote and the sink.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the seal cannot be encoded, the
    /// Vortex error when the footer cannot be written, and
    /// [`VortexFormatError::Sink`] when the sink is still shared afterwards.
    pub fn finish(
        self,
        tenant: DataTenantId,
        staged_member: Option<StagedMemberFacts>,
    ) -> Result<(WriteSummary, VortexSeal, W), VortexFormatError> {
        let seal = VortexSeal::new(
            &self.schema,
            self.object,
            tenant,
            self.blooms,
            staged_member,
        );
        let summary = self
            .runtime
            .block_on(self.writer.finish_with_metadata(seal.segments()?))?;
        let sink = Arc::try_unwrap(self.sink)
            .map_err(|_| VortexFormatError::Sink)?
            .into_inner()
            .map_err(|_| VortexFormatError::Sink)?;
        Ok((summary, seal, sink))
    }
}

/// A budget that admits every reservation, for the recovery reads of staged
/// runs, which the Parquet path never charged either.
///
/// ponytail: recovery footers and one-batch preflights are uncharged; charge a
/// Scribe budget if recovery ever decodes more than one small batch per run.
#[must_use]
pub fn uncharged() -> Arc<dyn AllocationBudget> {
    Arc::new(vortex::buffer::FixedBudget::new(usize::MAX))
}

/// One local sealed Bifrost Vortex object, its seal proved for a tenant.
///
/// Staged-run readers — the claim merge, the claim sample, the stager's
/// decode proof and recovery — and the writer's own re-inspection open runs
/// only through this owner, so no run is decoded before its seal is read.
/// Every buffer is charged to the opener's budget, and the file's reads and
/// decoding run on the calling thread.
pub struct SealedRun {
    /// Drives the file's reads on the calling thread.
    runtime: CurrentThreadRuntime,
    /// The opened file, its metadata segments included.
    file: VortexFile,
    /// The seal [`VortexSeal::read`] proved for the opener's tenant.
    seal: VortexSeal,
}

impl SealedRun {
    /// Opens the run at `path` and reads its seal for `tenant`.
    ///
    /// Only the footer and the metadata segments are read.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error when the session cannot be built or the file
    /// does not open, and [`VortexFormatError::Refused`] when its seal does
    /// not prove `tenant` or is inconsistent.
    pub fn open(
        path: &std::path::Path,
        tenant: DataTenantId,
        budget: Arc<dyn AllocationBudget>,
    ) -> Result<Self, VortexFormatError> {
        let runtime = CurrentThreadRuntime::new();
        let session = bounded_session(budget, runtime.handle())?;
        let file = runtime.block_on(session.open_options().include_metadata().open_path(path))?;
        let seal = VortexSeal::read(&file, tenant)?;
        Ok(Self {
            runtime,
            file,
            seal,
        })
    }

    /// Opens a run found on recovery and reads its seal for the tenant the
    /// run itself names.
    ///
    /// Recovery has no tenant before it reads the run: the tenant comes from
    /// the run, as the member facts recovery trusts do.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], and [`VortexFormatError::Refused`] when the run
    /// names no tenant.
    pub fn open_recovered(
        path: &std::path::Path,
        budget: Arc<dyn AllocationBudget>,
    ) -> Result<Self, VortexFormatError> {
        let runtime = CurrentThreadRuntime::new();
        let session = bounded_session(budget, runtime.handle())?;
        let file = runtime.block_on(session.open_options().include_metadata().open_path(path))?;
        let tenant = file
            .metadata_segment(KEY_TENANT)
            .and_then(|segment| std::str::from_utf8(segment.as_slice()).ok()?.parse().ok())
            .ok_or_else(|| SealRefusal::Tenant("the tenant segment is missing".to_owned()))?;
        let seal = VortexSeal::read(&file, tenant)?;
        Ok(Self {
            runtime,
            file,
            seal,
        })
    }

    /// The run's proved seal.
    #[must_use]
    pub const fn seal(&self) -> &VortexSeal {
        &self.seal
    }

    /// Decoded bytes per row of the sealed schema's `columns` (every column
    /// when `None`), from the footer's uncompressed sizes; zero when the
    /// footer records none.
    #[must_use]
    pub fn row_bytes(&self, columns: Option<&[usize]>) -> usize {
        evidence::row_bytes(self.file.footer(), self.seal.schema(), columns)
    }

    /// The run's footer.
    #[must_use]
    pub fn footer(&self) -> &vortex::file::Footer {
        self.file.footer()
    }

    /// Decodes the sealed schema's `columns` (every column when `None`) in
    /// order, at most `batch_rows` rows per batch, each in the sealed
    /// logical types; a batch of no columns keeps its row count, as a
    /// filter-only read counts rows. The iterator owns the run.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] for a column the sealed schema
    /// lacks, and the Vortex error when the scan cannot be planned. Each
    /// batch carries its own decode error.
    pub fn into_batches(
        self,
        columns: Option<&[usize]>,
        batch_rows: usize,
    ) -> Result<SealedBatches, VortexFormatError> {
        let logical = match columns {
            Some(columns) => Arc::new(self.seal.schema().project(columns)?),
            None => Arc::clone(self.seal.schema()),
        };
        self.into_batches_as(logical, batch_rows)
    }

    /// The run's sealed schema with each top-level Variant column in the
    /// storage its `wyrd.variant.v1` layout records: the shredded columns a
    /// decode in this schema returns without reconstructing a value.
    ///
    /// A Variant column whose chunks record different storages, or no
    /// Variant layout, keeps its unshredded logical storage.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error when the footer's layouts cannot be read or a
    /// stored `typed_value` dtype has no Arrow export.
    pub fn stored_schema(&self) -> Result<SchemaRef, VortexFormatError> {
        let storages = self.variant_storages()?;
        let fields = self
            .seal
            .schema()
            .fields()
            .iter()
            .map(|field| {
                let Some((has_value, typed_value)) = storages
                    .get(field.name().as_str())
                    .and_then(|storages| single(storages))
                else {
                    return Ok(Arc::clone(field));
                };
                let mut children = vec![Field::new("metadata", DataType::Binary, false)];
                if *has_value {
                    children.push(Field::new("value", DataType::Binary, true));
                }
                if let Some(typed_value) = typed_value {
                    let typed = PROCESS.arrow().to_arrow_field("typed_value", typed_value)?;
                    children.push(plain_field(&typed));
                }
                Ok(Arc::new(
                    Field::new(
                        field.name(),
                        DataType::Struct(children.into()),
                        field.is_nullable(),
                    )
                    .with_metadata(field.metadata().clone()),
                ))
            })
            .collect::<VortexResult<Fields>>()?;
        Ok(Arc::new(Schema::new_with_metadata(
            fields,
            self.seal.schema().metadata().clone(),
        )))
    }

    /// Whether every top-level Variant column of `physical` is stored in
    /// exactly the storage `physical` names: the same residual `value` child
    /// and the same `typed_value` dtype in every chunk. Such a run decodes in
    /// `physical` with [`Self::into_batches_as`] without reconstruction.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error when the footer's layouts cannot be read or a
    /// `typed_value` field of `physical` has no Vortex import.
    pub fn stores(&self, physical: &Schema) -> Result<bool, VortexFormatError> {
        let storages = self.variant_storages()?;
        for field in physical.fields().iter().filter(|field| is_variant(field)) {
            let DataType::Struct(children) = field.data_type() else {
                return Ok(false);
            };
            let typed_value = children
                .find("typed_value")
                .map(|(_, typed)| PROCESS.arrow().from_arrow_field(typed))
                .transpose()?;
            let expected = (children.find("value").is_some(), typed_value);
            let stored = storages
                .get(field.name().as_str())
                .and_then(|storages| single(storages));
            if stored != Some(&expected) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The storages of the `wyrd.variant.v1` layouts under each top-level
    /// column, deduplicated in footer order.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error when a layout's children cannot be read.
    fn variant_storages(&self) -> VortexResult<HashMap<String, Vec<VariantStorage>>> {
        let mut storages = HashMap::new();
        collect_variant_storages(self.file.footer().layout(), None, &mut storages)?;
        Ok(storages)
    }

    /// Decodes the top-level columns `schema` names in order, at most
    /// `batch_rows` rows per batch, each in `schema`'s types. `schema` is a
    /// projection of the sealed schema whose Variant columns may take their
    /// stored storage ([`Self::stored_schema`], [`Self::stores`]), which
    /// passes the stored children through, or the unshredded logical one,
    /// which reconstructs every value. A batch of no columns keeps its row
    /// count, as a filter-only read counts rows. The iterator owns the run.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error when the scan cannot be planned. Each batch
    /// carries its own decode error, including a column the run cannot
    /// export in `schema`'s type.
    pub fn into_batches_as(
        self,
        schema: SchemaRef,
        batch_rows: usize,
    ) -> Result<SealedBatches, VortexFormatError> {
        let storage = storage_schema(&schema);
        let names = schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect::<Vec<_>>();
        let projection = vortex::expr::select(names, vortex::expr::root())
            .bind(self.file.dtype())
            .and_then(|expression| expression.optimize_recursive())?;
        let reader = self
            .file
            .scan()?
            .with_projection(projection)
            .with_ordered(true)
            .with_split_by(SplitBy::RowCount(batch_rows.max(1)))
            .into_record_batch_reader(Arc::clone(&storage), &self.runtime)?;
        let runtime = self.runtime;
        let batches = reader.map(move |batch| {
            let _drives = &runtime;
            let batch = batch?;
            let columns = batch
                .columns()
                .iter()
                .zip(schema.fields())
                .map(|(column, field)| {
                    if column.data_type() == field.data_type() {
                        Ok(Arc::clone(column))
                    } else {
                        arrow::compute::cast(column, field.data_type())
                    }
                })
                .collect::<Result<Vec<ArrowArrayRef>, _>>()?;
            let rows = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
            Ok(RecordBatch::try_new_with_options(
                Arc::clone(&schema),
                columns,
                &rows,
            )?)
        });
        Ok(SealedBatches(Box::new(batches)))
    }
}

/// One Variant layout's stored storage: whether it has a residual `value`
/// child, and the dtype of its `typed_value` child.
type VariantStorage = (bool, Option<DType>);

/// The one storage every chunk of a column records, if they agree.
fn single(storages: &[VariantStorage]) -> Option<&VariantStorage> {
    match storages {
        [storage] => Some(storage),
        _ => None,
    }
}

/// Records the storage of every `wyrd.variant.v1` layout under `layout`
/// against the top-level column it belongs to, `column` once a struct field
/// child has named it.
///
/// # Errors
///
/// Returns the Vortex error when a layout's children cannot be read.
fn collect_variant_storages(
    layout: &vortex::layout::LayoutRef,
    column: Option<&str>,
    storages: &mut HashMap<String, Vec<VariantStorage>>,
) -> VortexResult<()> {
    if let (Some(column), Some(variant)) = (column, layout.as_opt::<WyrdVariant>()) {
        let storage = (variant.has_value(), variant.typed_value().cloned());
        let column = storages.entry(column.to_owned()).or_default();
        if !column.contains(&storage) {
            column.push(storage);
        }
        return Ok(());
    }
    for (child, kind) in layout.children()?.iter().zip(layout.child_types()) {
        let name = match (&kind, column) {
            (vortex::layout::LayoutChildType::Field(name), None) => Some(name.as_ref()),
            _ => column,
        };
        collect_variant_storages(child, name, storages)?;
    }
    Ok(())
}

/// `field` with Arrow's view types replaced by their offset forms at any
/// depth, the types Wyrd's Variant layouts shred to.
fn plain_field(field: &Field) -> Field {
    let data_type = match field.data_type() {
        DataType::Utf8View => DataType::Utf8,
        DataType::BinaryView => DataType::Binary,
        DataType::List(element) => DataType::List(Arc::new(plain_field(element))),
        DataType::Struct(children) => DataType::Struct(
            children
                .iter()
                .map(|child| plain_field(child))
                .collect::<Fields>(),
        ),
        other => other.clone(),
    };
    field.clone().with_data_type(data_type)
}

/// A sealed run's decoded batches, owning the run and the runtime that
/// drives its reads.
pub struct SealedBatches(Box<dyn Iterator<Item = Result<RecordBatch, VortexFormatError>> + Send>);

impl Iterator for SealedBatches {
    type Item = Result<RecordBatch, VortexFormatError>;

    /// Decodes the next batch.
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::buffer::{ByteBuffer, FixedBudget};
    use vortex::file::OpenOptionsSessionExt;
    use vortex::io::runtime::BlockingRuntime;
    use vortex::io::runtime::current::CurrentThreadRuntime;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::api::{
        NullOrderWire, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
        SortDirectionWire, SortKeyWire,
    };
    use wyrd_spec::vala::ids::TableVersion;

    use super::*;

    /// A budget no fixture reaches.
    pub(crate) fn ample() -> Arc<dyn AllocationBudget> {
        Arc::new(FixedBudget::new(1 << 30))
    }

    /// The writing facts of the fixture object `t.vortex`, partitioned and
    /// sorted on `id`, with Bloom filters on `blooms`.
    pub(crate) fn sealed_object(blooms: &[&str]) -> SealedObjectV1 {
        SealedObjectV1 {
            object_identity: "t.vortex".to_owned(),
            table_version: TableVersion::INITIAL,
            partition: "2026-11-30T00:00:00Z/spec=1/int64:7".to_owned(),
            layout: PhysicalLayoutWire {
                time_column: Some("id".to_owned()),
                partition_by: vec![PartitionFieldWire::new(
                    "id",
                    PartitionTransformWire::Identity,
                )],
                sort_keys: vec![SortKeyWire {
                    column: "id".to_owned(),
                    direction: SortDirectionWire::Desc,
                    null_order: NullOrderWire::Last,
                }],
                bloom_columns: blooms.iter().map(|&column| column.to_owned()).collect(),
            },
        }
    }

    /// Writes `batch` as the sealed fixture object for `tenant`, with Bloom
    /// filters on `blooms`.
    ///
    /// # Panics
    /// Panics when the batch cannot be written.
    pub(crate) fn write_sealed(
        batch: &RecordBatch,
        blooms: &[&str],
        tenant: DataTenantId,
    ) -> Vec<u8> {
        let mut writer = BifrostVortexWriter::try_new(
            Vec::new(),
            batch.schema_ref(),
            sealed_object(blooms),
            ample(),
        )
        .expect("writer opens");
        writer.write(batch).expect("batch writes");
        writer.finish(tenant, None).expect("writer seals").2
    }

    /// Writes `batch` through the Bifrost writer but stores `segments` in
    /// place of its seal, for a file whose seal is missing or forged.
    ///
    /// # Panics
    /// Panics when the batch cannot be written.
    pub(crate) fn write_with_segments(
        batch: &RecordBatch,
        segments: Vec<(&'static str, ByteBuffer)>,
    ) -> Vec<u8> {
        let mut writer = BifrostVortexWriter::try_new(
            Vec::new(),
            batch.schema_ref(),
            sealed_object(&[]),
            ample(),
        )
        .expect("writer opens");
        writer.write(batch).expect("batch writes");
        let BifrostVortexWriter {
            runtime,
            writer,
            sink,
            ..
        } = writer;
        runtime
            .block_on(writer.finish_with_metadata(segments))
            .expect("footer writes");
        Arc::try_unwrap(sink)
            .expect("the sink is released")
            .into_inner()
            .expect("the sink is not poisoned")
    }

    /// Opens `bytes` on a bounded session with its metadata segments.
    ///
    /// # Panics
    /// Panics when the file does not open.
    pub(crate) fn open(bytes: Vec<u8>) -> vortex::file::VortexFile {
        bounded_session(ample(), CurrentThreadRuntime::new().handle())
            .expect("session")
            .open_options()
            .include_metadata()
            .open_buffer(bytes)
            .expect("file opens")
    }

    /// A batch with a field ID on each column.
    fn batch() -> RecordBatch {
        let id = |field: Field, id: &str| {
            field.with_metadata(std::collections::HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(Field::new("id", DataType::Int64, false), "1"),
                id(Field::new("name", DataType::Utf8, true), "2"),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec![Some("a"), None])),
            ],
        )
        .expect("batch")
    }

    /// A sealed file proves its tenant, schema and recipe; each way a seal
    /// can fail to prove them is refused with its reason, a tenant failure
    /// apart from every other.
    #[test]
    fn seal_refuses_every_unproven_file() {
        let tenant = DataTenantId::new_v7();
        let batch = batch();
        let sealed = VortexSeal::read(&open(write_sealed(&batch, &["id"], tenant)), tenant)
            .expect("a sealed file proves its tenant");
        assert_eq!(sealed.schema().as_ref(), batch.schema().as_ref());
        assert_eq!(
            sealed.identity().recipe.blooms,
            [StoredBloom {
                column: "id".to_owned(),
                field_id: 1,
                fpp: BLOOM_FPP,
            }]
        );
        assert!(matches!(
            VortexSeal::read(
                &open(write_sealed(&batch, &[], tenant)),
                DataTenantId::new_v7()
            ),
            Err(SealRefusal::Tenant(_))
        ));

        let segments = VortexSeal::new(
            &batch.schema(),
            sealed_object(&[]),
            tenant,
            Vec::new(),
            None,
        )
        .segments()
        .expect("segments");
        let [tenant_segment, schema_segment, identity_segment] = segments;
        let identity: serde_json::Value =
            serde_json::from_slice(identity_segment.1.as_slice()).expect("identity JSON");
        let edited = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut identity = identity.clone();
            edit(&mut identity);
            (
                KEY_IDENTITY,
                ByteBuffer::from(serde_json::to_vec(&identity).expect("identity encodes")),
            )
        };
        let foreign_identity = edited(&|identity| {
            identity["tenant"] = DataTenantId::new_v7().to_string().into();
        });
        let unknown_field = edited(&|identity| identity["extra"] = 1.into());
        let unknown_edition = edited(&|identity| {
            identity["recipe"]["editions"][1] = "wyrd2027.01.0".into();
        });
        let undeclared_bloom = edited(&|identity| {
            identity["recipe"]["blooms"] = serde_json::json!([
                {"column": "id", "field_id": 1, "fpp": BLOOM_FPP}
            ]);
        });
        let other_schema = edited(&|identity| {
            identity["schema_sha256"] = hex::encode([0_u8; 32]).into();
        });
        for (segments, tenant_refusal) in [
            (vec![schema_segment.clone(), identity_segment.clone()], true),
            (
                vec![
                    tenant_segment.clone(),
                    schema_segment.clone(),
                    foreign_identity,
                ],
                true,
            ),
            (vec![tenant_segment.clone(), schema_segment.clone()], false),
            (
                vec![tenant_segment.clone(), identity_segment.clone()],
                false,
            ),
            (
                vec![
                    tenant_segment.clone(),
                    schema_segment.clone(),
                    (KEY_IDENTITY, ByteBuffer::copy_from(b"{\"tenant\":")),
                ],
                false,
            ),
            (
                vec![
                    tenant_segment.clone(),
                    schema_segment.clone(),
                    unknown_field,
                ],
                false,
            ),
            (
                vec![
                    tenant_segment.clone(),
                    schema_segment.clone(),
                    unknown_edition,
                ],
                false,
            ),
            (
                vec![
                    tenant_segment.clone(),
                    schema_segment.clone(),
                    undeclared_bloom,
                ],
                false,
            ),
            (
                vec![tenant_segment.clone(), schema_segment.clone(), other_schema],
                false,
            ),
        ] {
            let refusal = VortexSeal::read(&open(write_with_segments(&batch, segments)), tenant)
                .expect_err("an unproven file is refused");
            assert_eq!(
                matches!(refusal, SealRefusal::Tenant(_)),
                tenant_refusal,
                "{refusal}"
            );
        }
    }

    /// A seal verifies against exactly the writing facts and schema it was
    /// written for, and names each fact a reader expects differently.
    #[test]
    fn seal_verify_names_each_other_writing_fact() {
        let tenant = DataTenantId::new_v7();
        let batch = batch();
        let seal = VortexSeal::read(&open(write_sealed(&batch, &["id"], tenant)), tenant)
            .expect("a sealed file proves its tenant");
        let expected = sealed_object(&["id"]);
        seal.verify(&expected, &batch.schema())
            .expect("the seal binds its own facts");

        let other = |edit: &dyn Fn(&mut SealedObjectV1)| {
            let mut object = expected.clone();
            edit(&mut object);
            object
        };
        for (fact, object) in [
            (
                "object identity",
                other(&|object| object.object_identity = "u.vortex".to_owned()),
            ),
            (
                "table version",
                other(&|object| {
                    object.table_version = TableVersion::INITIAL.next().expect("next version");
                }),
            ),
            (
                "partition",
                other(&|object| {
                    object.partition = "2026-11-30T00:00:00Z/spec=1/int64:8".to_owned();
                }),
            ),
            (
                "layout",
                other(&|object| {
                    object.layout.partition_by[0].transform = PartitionTransformWire::Hour;
                }),
            ),
            (
                "layout",
                other(&|object| {
                    object.layout.sort_keys[0].direction = SortDirectionWire::Asc;
                }),
            ),
            (
                "layout",
                other(&|object| object.layout.time_column = Some("name".to_owned())),
            ),
        ] {
            let refusal = seal
                .verify(&object, &batch.schema())
                .expect_err("another writing fact is refused");
            assert!(
                matches!(&refusal, SealRefusal::Invalid(detail) if detail.ends_with(fact)),
                "{fact}: {refusal}"
            );
        }
        let widened = Schema::new(vec![
            batch.schema().field(0).as_ref().clone(),
            batch
                .schema()
                .field(1)
                .as_ref()
                .clone()
                .with_nullable(false),
        ]);
        assert!(matches!(
            seal.verify(&expected, &widened),
            Err(SealRefusal::Invalid(detail)) if detail.ends_with("schema")
        ));
    }

    /// `FixedSizeBinary` is stored as `Binary` with its field metadata.
    #[test]
    fn storage_schema_stores_fixed_size_binary_as_binary_with_metadata() {
        let field = Field::new("trace_id", DataType::FixedSizeBinary(16), false).with_metadata(
            std::collections::HashMap::from([(PARQUET_FIELD_ID.to_owned(), "7".to_owned())]),
        );
        let storage = storage_schema(&Schema::new(vec![field.clone()]));
        assert_eq!(storage.field(0), &field.with_data_type(DataType::Binary));
    }
}
