//! Bifrost's Vortex data-file format owner.
//!
//! Every Bifrost Vortex object is written through [`BifrostVortexWriter`] on a
//! fork of one process session, and every read opens it on a fork of the same
//! session. The fork enables the frozen core edition plus Wyrd's owned
//! `wyrd2026.11.0` layouts; allocation, compression and decoding are
//! upstream's, and the callers' existing Oracle pool and Scribe reservations
//! charge the work as they charge the Parquet path. [`seal`] owns the keyed
//! metadata that binds each file to its tenant, original Arrow schema and
//! writer recipe.
//!
//! Wyrd decides which Arrow types its tables write. Vortex cannot carry Arrow
//! `FixedSizeBinary`, so [`storage_schema`] stores those columns as `Binary`
//! and the sealed schema keeps the original width; a reader casts back through
//! DataFusion's schema adapter. Vortex's Arrow import owns which other types it
//! admits.

pub mod bloom;
pub mod edition;
pub mod evidence;
pub mod promoted_object;
pub mod seal;
#[cfg(test)]
mod test_session;
pub mod variant;

use std::collections::HashMap;
use std::io::Write;
use std::num::NonZeroUsize;
use std::sync::{Arc, LazyLock, Mutex};

use arrow::array::{ArrayRef as ArrowArrayRef, RecordBatch, RecordBatchOptions};
use arrow::datatypes::{DataType, Field, FieldRef, Fields, Schema, SchemaRef};
use arrow::error::ArrowError;
use variant::WyrdVariant;
use vortex::VortexSessionDefault;
use vortex::array::aggregate_fn::fns::bounded_max::{BoundedMaxOptions, BoundedMaxV2};
use vortex::array::aggregate_fn::fns::bounded_min::{BoundedMinOptions, BoundedMinV2};
use vortex::array::aggregate_fn::fns::null_count::NullCount;
use vortex::array::aggregate_fn::fns::uncompressed_size_in_bytes::UncompressedSizeInBytes;
use vortex::array::aggregate_fn::{AggregateFnRef, AggregateFnVTableExt, EmptyOptions};
use vortex::arrow::ArrowSessionExt;
use vortex::compressor::BtrBlocksCompressorBuilder;
use vortex::dtype::{DType, FieldPath};
use vortex::editions::{CORE_2026_08_3, EditionId, EditionSessionExt, EnabledEditions};
use vortex::error::{VortexError, VortexResult};
use vortex::file::WriteStrategyBuilder;
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteSummary, Writer,
};
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::io::runtime::{BlockingRuntime, Handle};
use vortex::io::session::RuntimeSessionExt;
use vortex::io::{IoBuf, VortexWrite};
use vortex::layout::scan::split_by::SplitBy;
use vortex::session::VortexSession;
use wyrd_spec::DataTenantId;
use wyrd_types::variant::{is_variant, variant_storage_type};

use crate::parquet::writer_properties::BLOOM_FPP;
use crate::tables::fields::PARQUET_FIELD_ID;

use edition::{BloomColumn, WYRD_2026_11_0, wyrd_table_strategy};

pub use seal::{
    KEY_IDENTITY, KEY_SCHEMA, KEY_TENANT, SealRefusal, StagedMemberFacts, VortexFileIdentityV1,
    VortexSeal,
};

/// File extension of every Bifrost Vortex object.
pub const VORTEX_EXTENSION: &str = "vortex";

/// The frozen core edition every Bifrost Vortex writer enables.
const CORE_EDITION: EditionId = CORE_2026_08_3;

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
    /// Vortex refused the operation.
    #[error(transparent)]
    Vortex(#[from] VortexError),
    /// A sealed object's seal refused the read.
    #[error("Bifrost Vortex seal refused: {0}")]
    Refused(#[from] SealRefusal),
}

/// The process-wide Bifrost session, built once: the default registry plus
/// Wyrd's owned layouts, enabling only the frozen core edition and
/// `wyrd2026.11.0` for writing. Every writer, open and scan forks it.
///
/// # Panics
///
/// Panics on first use only if a fresh default session already declares the
/// `wyrd` edition family or cannot enable the frozen core edition, which a
/// fresh session never does.
static PROCESS: LazyLock<VortexSession> = LazyLock::new(|| {
    let session = VortexSession::default();
    edition::initialize(&session)
        .expect("a fresh Vortex session has no wyrd edition family declared");
    session.register(EnabledEditions::default());
    session
        .enable_edition(CORE_EDITION)
        .and_then(|()| session.enable_edition(WYRD_2026_11_0))
        .expect("a fresh Vortex session enables the frozen core and wyrd editions");
    session
});

/// A fork of the process-wide Bifrost session that places async, IO and CPU
/// work through `handle`.
///
/// The fork copies the session's variable map, so setting this call's handle
/// leaves the process session and every other fork unchanged. Allocation,
/// compression, decoding and concurrency are upstream's.
pub fn bifrost_session(handle: Handle) -> VortexSession {
    PROCESS.fork().with_handle(handle)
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

/// Byte limit for bounded file-level min/max statistics, matching Parquet's
/// default 64-byte statistics truncation length.
const BOUNDED_STAT_MAX_BYTES: NonZeroUsize = match NonZeroUsize::new(64) {
    Some(limit) => limit,
    None => unreachable!(),
};

/// File-level aggregates recorded for `Utf8` and `Binary` leaves.
///
/// Uses [`BoundedMinV2`] / [`BoundedMaxV2`] so bounds stay capped at 64 bytes
/// in the footer while recording an explicit `truncated` flag; Iceberg
/// manifest export then keeps exact bounds (including exact 64-byte values)
/// and omits truncated ones, matching Parquet.
fn varlen_file_statistics() -> Vec<AggregateFnRef> {
    vec![
        BoundedMaxV2.bind(BoundedMaxOptions {
            max_bytes: BOUNDED_STAT_MAX_BYTES,
        }),
        BoundedMinV2.bind(BoundedMinOptions {
            max_bytes: BOUNDED_STAT_MAX_BYTES,
        }),
        NullCount.bind(EmptyOptions),
        UncompressedSizeInBytes.bind(EmptyOptions),
    ]
}

/// Collects the [`FieldPath`] of every `Utf8` and `Binary` leaf in `dtype`,
/// recursing through nested structs.
fn varlen_field_paths(dtype: &DType) -> Vec<FieldPath> {
    fn walk(dtype: &DType, path: FieldPath, out: &mut Vec<FieldPath>) {
        match dtype {
            DType::Struct(fields, _) => {
                for (name, field_dtype) in fields.names().iter().zip(fields.fields()) {
                    walk(&field_dtype, path.clone().push(name.clone()), out);
                }
            }
            DType::Utf8(_) | DType::Binary(_) => out.push(path),
            _ => {}
        }
    }
    let mut paths = Vec::new();
    walk(dtype, FieldPath::root(), &mut paths);
    paths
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
    /// The writer's fork of the Bifrost session.
    session: VortexSession,
    /// The logical schema the seal records.
    schema: SchemaRef,
    /// The last batch schema written and its storage schema, so a file's
    /// batches, which share one schema, resolve their storage once.
    storage: Option<(SchemaRef, SchemaRef)>,
    /// The committed object identity the seal binds.
    object_identity: String,
}

impl<W: Write + Send + 'static> BifrostVortexWriter<W> {
    /// Opens a writer of `schema` into `sink` for `object_identity`, with
    /// Bloom filters on `bloom_columns`.
    ///
    /// `schema` may name a Variant column shredded or not; the seal records
    /// every Variant as its canonical unshredded storage, the logical schema
    /// a reader is planned against.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::BloomColumn`] for a Bloom column without a
    /// top-level field ID, and the Vortex error when a type has no
    /// Vortex import or a Bloom column cannot be built.
    pub fn try_new(
        sink: W,
        schema: &Schema,
        object_identity: &str,
        bloom_columns: &[String],
    ) -> Result<Self, VortexFormatError> {
        Self::open(sink, schema, object_identity, bloom_columns, None)
    }

    /// Opens a writer as [`Self::try_new`] does, but repartitioning rows and
    /// zoning their statistics every `row_block_size` rows, for fixtures that
    /// need several independently prunable units in a few rows.
    ///
    /// # Errors
    ///
    /// As [`Self::try_new`].
    #[cfg(feature = "test-support")]
    pub fn try_new_with_row_block_size(
        sink: W,
        schema: &Schema,
        object_identity: &str,
        bloom_columns: &[String],
        row_block_size: usize,
    ) -> Result<Self, VortexFormatError> {
        Self::open(
            sink,
            schema,
            object_identity,
            bloom_columns,
            Some(row_block_size),
        )
    }

    /// Opens a writer of `schema` into `sink` for `object_identity`, at the default
    /// row block size unless `row_block_size` names one.
    ///
    /// # Errors
    ///
    /// As [`Self::try_new`].
    fn open(
        sink: W,
        schema: &Schema,
        object_identity: &str,
        bloom_columns: &[String],
        row_block_size: Option<usize>,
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
        let columns = bloom_columns
            .iter()
            .map(|column| {
                let field_id = schema
                    .field_with_name(column)
                    .ok()
                    .and_then(|field| field.metadata().get(PARQUET_FIELD_ID))
                    .and_then(|id| id.parse::<i32>().ok())
                    .ok_or_else(|| VortexFormatError::BloomColumn(column.clone()))?;
                Ok(BloomColumn::try_new(
                    FieldPath::from_name(column.as_str()),
                    field_id,
                    BLOOM_FPP,
                )?)
            })
            .collect::<Result<Vec<_>, VortexFormatError>>()?;
        let runtime = CurrentThreadRuntime::new();
        let session = bifrost_session(runtime.handle());
        // The compact preset keeps Zstd for strings and binary, the counterpart
        // of the ZSTD codec Bifrost's Parquet writer applies to every column.
        let mut strategy = WriteStrategyBuilder::from_session(&session)
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&session).with_compact(),
            )
            .with_table_customizer(move |table| wyrd_table_strategy(table, &columns));
        if let Some(row_block_size) = row_block_size {
            strategy = strategy.with_row_block_size(row_block_size);
        }
        let strategy = strategy.build();
        let sink = Arc::new(Mutex::new(sink));
        let mut write_options = session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy);
        let varlen_stats = varlen_file_statistics();
        for path in varlen_field_paths(&dtype) {
            write_options = write_options.with_field_file_statistics(path, varlen_stats.clone());
        }
        let writer = write_options.writer(SharedSink(Arc::clone(&sink)), dtype);
        Ok(Self {
            runtime,
            writer,
            sink,
            session,
            schema,
            storage: None,
            object_identity: object_identity.to_owned(),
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
    /// or does not match the writer's dtype.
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

    /// Bytes the writer holds and has not handed to the sink: compressed
    /// chunks, plus bytes not yet compressed at the ratio measured so far.
    #[must_use]
    pub fn memory_size(&self) -> u64 {
        self.writer
            .estimated_size()
            .saturating_sub(self.writer.bytes_written())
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
        let seal = VortexSeal::new(&self.schema, self.object_identity, tenant, staged_member);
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

/// One local sealed Bifrost Vortex object, its seal proved for a tenant.
///
/// Staged-run readers — the claim merge, the claim sample, the stager's
/// decode proof and recovery — and the writer's own re-inspection open runs
/// only through this owner, so no run is decoded before its seal is read.
/// The file's reads and decoding run on the calling thread.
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
    pub fn open(path: &std::path::Path, tenant: DataTenantId) -> Result<Self, VortexFormatError> {
        let runtime = CurrentThreadRuntime::new();
        let session = bifrost_session(runtime.handle());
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
    pub fn open_recovered(path: &std::path::Path) -> Result<Self, VortexFormatError> {
        let runtime = CurrentThreadRuntime::new();
        let session = bifrost_session(runtime.handle());
        let file = runtime.block_on(session.open_options().include_metadata().open_path(path))?;
        let seal = VortexSeal::read_own(&file)?;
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
                let Some((has_value, typed_value)) = is_variant(field)
                    .then(|| storages.get(field.name().as_str()))
                    .flatten()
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

/// The physical units one top-level column of a sealed run is stored in:
/// the Vortex counterparts of a Parquet column's row-group chunks, pages,
/// dictionary and Bloom filter.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColumnUnits {
    /// Chunks of the column's chunked layout, one when it is not chunked.
    pub chunks: usize,
    /// Zones of the column's zone maps: the units its recorded bounds prune.
    pub zones: usize,
    /// Whether any part of the column is dictionary encoded.
    pub dictionary: bool,
    /// Whether the column carries a `wyrd.bloom.v1` layout.
    pub bloom: bool,
}

#[cfg(feature = "test-support")]
impl SealedRun {
    /// The layout top-level `column` is stored in.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the run has no such column,
    /// and the Vortex error when the root layout's children cannot be read.
    fn column_layout(&self, column: &str) -> Result<vortex::layout::LayoutRef, VortexFormatError> {
        let footer = self.file.footer();
        footer
            .dtype()
            .as_struct_fields_opt()
            .and_then(|fields| fields.find(column))
            .and_then(|index| {
                footer
                    .layout()
                    .children()
                    .map(|c| c.get(index).cloned())
                    .transpose()
            })
            .transpose()?
            .ok_or_else(|| VortexFormatError::Seal(format!("the run has no column {column}")))
    }

    /// The physical units top-level `column` is stored in.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the run has no such column,
    /// and the Vortex error when a layout's children cannot be read.
    pub fn column_units(&self, column: &str) -> Result<ColumnUnits, VortexFormatError> {
        use vortex::layout::layouts::chunked::Chunked;
        use vortex::layout::layouts::dict::Dict;
        use vortex::layout::layouts::zoned::Zoned;
        fn walk(layout: &vortex::layout::LayoutRef, units: &mut ColumnUnits) -> VortexResult<()> {
            if layout.as_opt::<bloom::WyrdBloom>().is_some() {
                units.bloom = true;
            }
            if layout.as_opt::<Dict>().is_some() {
                units.dictionary = true;
            }
            if let Some(zoned) = layout.as_opt::<Zoned>() {
                let zone_len = u64::try_from(zoned.zone_len()).unwrap_or(u64::MAX).max(1);
                units.zones +=
                    usize::try_from(zoned.row_count().div_ceil(zone_len)).unwrap_or(usize::MAX);
            }
            if layout.as_opt::<Chunked>().is_some() && units.chunks == 0 {
                units.chunks = layout.nchildren();
            }
            for child in layout.children()? {
                walk(&child, units)?;
            }
            Ok(())
        }
        let mut units = ColumnUnits::default();
        walk(&self.column_layout(column)?, &mut units)?;
        units.chunks = units.chunks.max(1);
        Ok(units)
    }

    /// Where each chunk of top-level `column`'s chunked layout starts in the
    /// file: the offset of the first segment under each chunk, in chunk
    /// order. These are the Vortex counterpart of a Parquet column's
    /// row-group split offsets; an unchunked column has one.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the run has no such column
    /// or a chunk holds no segment, and the Vortex error when a layout's
    /// children cannot be read.
    pub fn chunk_offsets(&self, column: &str) -> Result<Vec<u64>, VortexFormatError> {
        use vortex::layout::layouts::chunked::Chunked;
        let layout = self.column_layout(column)?;
        let chunked = layout
            .depth_first_traversal()
            .find_map(|node| match node {
                Ok(node) if node.as_opt::<Chunked>().is_some() => Some(Ok(node)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .transpose()?;
        let chunks = match chunked {
            Some(chunked) => chunked.children()?,
            None => vec![layout],
        };
        let segments = self.file.footer().segment_map();
        chunks
            .iter()
            .map(|chunk| {
                let mut first = None::<u64>;
                for node in chunk.depth_first_traversal() {
                    for id in node?.segment_ids() {
                        let offset = segments
                            .get(*id as usize)
                            .ok_or_else(|| {
                                VortexFormatError::Seal(format!("segment {id} is not in the file"))
                            })?
                            .offset;
                        first = Some(first.map_or(offset, |first| first.min(offset)));
                    }
                }
                first.ok_or_else(|| {
                    VortexFormatError::Seal(format!("a chunk of {column} holds no segment"))
                })
            })
            .collect()
    }

    /// The rows each chunk of top-level `column`'s chunked layout holds, in
    /// chunk order: the row extents behind [`Self::chunk_offsets`], which a
    /// scan reading the column splits at. An unchunked column has one.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the run has no such column,
    /// and the Vortex error when a layout's children cannot be read.
    pub fn chunk_rows(&self, column: &str) -> Result<Vec<u64>, VortexFormatError> {
        use vortex::layout::layouts::chunked::Chunked;
        let layout = self.column_layout(column)?;
        for node in layout.depth_first_traversal() {
            let node = node?;
            if node.as_opt::<Chunked>().is_some() {
                return Ok(node
                    .children()?
                    .iter()
                    .map(|chunk| chunk.row_count())
                    .collect());
            }
        }
        Ok(vec![layout.row_count()])
    }

    /// Whether any `wyrd.bloom.v1` zone filter of top-level `column` may contain the value
    /// hashed as `value` (the value's bytes, or an integer's little-endian bytes): the probe the
    /// reader prunes an equality literal with, for journeys that choose Bloom-negative values.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the run has no such column or the column carries
    /// no Bloom layout, and the Vortex error when a directory does not validate or a filter
    /// cannot be read.
    pub fn bloom_may_contain(&self, column: &str, value: &[u8]) -> Result<bool, VortexFormatError> {
        fn blooms(
            layout: &vortex::layout::LayoutRef,
            found: &mut Vec<bloom::WyrdBloomLayout>,
        ) -> VortexResult<()> {
            if let Some(bloom) = layout.as_opt::<bloom::WyrdBloom>() {
                found.push(bloom.clone());
                return Ok(());
            }
            for child in layout.children()? {
                blooms(&child, found)?;
            }
            Ok(())
        }
        let mut found = Vec::new();
        blooms(&self.column_layout(column)?, &mut found)?;
        if found.is_empty() {
            return Err(VortexFormatError::Seal(format!(
                "column {column} carries no Bloom layout"
            )));
        }
        for layout in &found {
            let hit = self.runtime.block_on(bloom::may_contain(
                layout,
                self.file.segment_source(),
                self.file.session(),
                value,
            ))?;
            if hit {
                return Ok(true);
            }
        }
        Ok(false)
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
    use vortex::buffer::ByteBuffer;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::io::runtime::BlockingRuntime;
    use vortex::io::runtime::current::CurrentThreadRuntime;
    use wyrd_spec::DataTenantId;

    use super::*;

    /// Whether `plan` evaluates its filter natively in a Vortex scan: a
    /// Vortex source holds a predicate and no `FilterExec` remains above it.
    ///
    /// `VortexSource` accepts a filter only when its expression converter
    /// converts it, so an accepted filter runs in the Vortex scan.
    pub(crate) fn filter_in_vortex_scan(
        plan: &dyn datafusion::physical_plan::ExecutionPlan,
    ) -> bool {
        fn walk(plan: &dyn datafusion::physical_plan::ExecutionPlan) -> (bool, bool) {
            use datafusion::datasource::physical_plan::FileScanConfig;
            use datafusion::datasource::source::DataSourceExec;
            let mut residual = plan
                .downcast_ref::<datafusion::physical_plan::filter::FilterExec>()
                .is_some();
            let mut native = plan
                .downcast_ref::<DataSourceExec>()
                .and_then(|exec| exec.data_source().downcast_ref::<FileScanConfig>())
                .and_then(|config| {
                    config
                        .file_source
                        .downcast_ref::<vortex_datafusion::VortexSource>()
                })
                .is_some_and(|source| source.predicate().is_some());
            for child in plan.children() {
                let (child_residual, child_native) = walk(child.as_ref());
                residual |= child_residual;
                native |= child_native;
            }
            (residual, native)
        }
        walk(plan) == (false, true)
    }

    /// The object identity of every fixture object.
    pub(crate) const FIXTURE_OBJECT: &str = "t.vortex";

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
        let blooms: Vec<String> = blooms.iter().map(|&column| column.to_owned()).collect();
        let mut writer =
            BifrostVortexWriter::try_new(Vec::new(), batch.schema_ref(), FIXTURE_OBJECT, &blooms)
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
        let mut writer =
            BifrostVortexWriter::try_new(Vec::new(), batch.schema_ref(), FIXTURE_OBJECT, &[])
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

    /// Opens `bytes` on a Bifrost session with its metadata segments.
    ///
    /// # Panics
    /// Panics when the file does not open.
    pub(crate) fn open(bytes: Vec<u8>) -> vortex::file::VortexFile {
        bifrost_session(CurrentThreadRuntime::new().handle())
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

    /// A sealed file proves its tenant and yields its schema; a missing or
    /// foreign tenant is a tenant refusal, and a missing or malformed schema
    /// or identity segment is an invalid seal.
    #[test]
    fn seal_refuses_every_unproven_file() {
        let tenant = DataTenantId::new_v7();
        let batch = batch();
        let sealed = VortexSeal::read(&open(write_sealed(&batch, &["id"], tenant)), tenant)
            .expect("a sealed file proves its tenant");
        assert_eq!(sealed.schema().as_ref(), batch.schema().as_ref());
        assert!(matches!(
            VortexSeal::read(
                &open(write_sealed(&batch, &[], tenant)),
                DataTenantId::new_v7()
            ),
            Err(SealRefusal::Tenant(_))
        ));

        let segments = VortexSeal::new(&batch.schema(), FIXTURE_OBJECT.to_owned(), tenant, None)
            .segments()
            .expect("segments");
        let [tenant_segment, schema_segment, identity_segment] = segments;
        for (segments, tenant_refusal) in [
            (vec![schema_segment.clone(), identity_segment.clone()], true),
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

    /// A seal verifies against exactly the object identity and schema it was
    /// written for, and names the fact a reader expects differently.
    #[test]
    fn seal_verify_names_each_other_writing_fact() {
        let tenant = DataTenantId::new_v7();
        let batch = batch();
        let seal = VortexSeal::read(&open(write_sealed(&batch, &["id"], tenant)), tenant)
            .expect("a sealed file proves its tenant");
        seal.verify(FIXTURE_OBJECT, &batch.schema())
            .expect("the seal binds its own facts");
        assert!(matches!(
            seal.verify("u.vortex", &batch.schema()),
            Err(SealRefusal::Invalid(detail)) if detail.ends_with("object identity")
        ));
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
            seal.verify(FIXTURE_OBJECT, &widened),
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
