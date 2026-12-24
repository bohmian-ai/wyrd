//! Bifrost's Vortex data-file format owner.
//!
//! Every Bifrost Vortex object is written through [`BifrostVortexWriter`] on a
//! fork of one process session, and every read opens it on a fork of the same
//! session. The fork enables the frozen core edition plus Wyrd's owned
//! `wyrd2026.12.0` layouts; allocation, compression and decoding are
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
pub mod census;
pub mod col_stats;
mod compress;
pub mod edition;
pub mod evidence;
pub mod hll;
pub mod ndv;
#[cfg(test)]
mod parity_tests;
pub mod promoted_object;
pub mod promotion;
pub mod seal;
#[cfg(test)]
mod test_session;
pub mod variant;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::num::NonZeroUsize;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use arrow::array::{ArrayRef as ArrowArrayRef, RecordBatch, RecordBatchOptions};
use arrow::datatypes::{DataType, Field, FieldRef, Fields, Schema, SchemaRef};
use arrow::error::ArrowError;
use serde::{Deserialize, Serialize};
use variant::WyrdVariant;
use vortex::VortexSessionDefault;
use vortex::array::aggregate_fn::fns::bounded_max::{BoundedMaxOptions, BoundedMaxV2};
use vortex::array::aggregate_fn::fns::bounded_min::{BoundedMinOptions, BoundedMinV2};
use vortex::array::aggregate_fn::fns::null_count::NullCount;
use vortex::array::aggregate_fn::fns::uncompressed_size_in_bytes::UncompressedSizeInBytes;
use vortex::array::aggregate_fn::{AggregateFnRef, AggregateFnVTableExt, EmptyOptions};
use vortex::arrow::ArrowSessionExt;
use vortex::buffer::ByteBuffer;
use vortex::compressor::BtrBlocksCompressorBuilder;
use vortex::dtype::{DType, FieldPath};
use vortex::editions::{CORE_2026_08_3, EditionId, EditionSessionExt, EnabledEditions};
use vortex::error::{VortexError, VortexResult};
use vortex::file::WriteStrategyBuilder;
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteSummary, Writer,
};
use vortex::io::runtime::current::{CurrentThreadRuntime, CurrentThreadWorkerPool};
use vortex::io::runtime::{BlockingRuntime, Handle};
use vortex::io::session::RuntimeSessionExt;
use vortex::io::{IoBuf, VortexWrite};
use vortex::layout::LayoutStrategy;
use vortex::layout::layouts::compressed::CompressorPlugin;
use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
use vortex::layout::layouts::table::TableStrategy;
use vortex::layout::scan::split_by::SplitBy;
use vortex::scan::plan::partition::PartitionSession;
use vortex::session::VortexSession;
use wyrd_spec::DataTenantId;
use wyrd_types::variant::{is_variant, variant_storage_type};

use crate::parquet::writer_properties::BLOOM_FPP;
use crate::tables::fields::PARQUET_FIELD_ID;

use edition::{BloomColumn, CURRENT_WYRD_EDITION, auto_bloom_leaf, ndv_leaf, wyrd_table_strategy};

use compress::{btrblocks_builder, build_balanced_leaf, build_no_dict_leaf, int_dict_scheme_id};

pub use col_stats::{ColumnSketchSummary, MergedColumnSketch};
pub use hll::{Hll10, KEY_COL_STATS_DIR};
pub use seal::{
    KEY_IDENTITY, KEY_SCHEMA, KEY_TENANT, SealRefusal, StagedMemberFacts, VortexFileIdentityV1,
    VortexSeal,
};

/// File extension of every Bifrost Vortex object.
pub const VORTEX_EXTENSION: &str = "vortex";

/// Environment variable selecting the Vortex writer compression preset
/// (`balanced`, `native`, or `compact`; defaults to `balanced`).
pub const VORTEX_COMPRESSION_ENV: &str = "WYRD_BIFROST_VORTEX_COMPRESSION";

/// The frozen core edition every Bifrost Vortex writer enables.
const CORE_EDITION: EditionId = CORE_2026_08_3;

/// Maximum uncompressed dictionary size in bytes (`2 MiB`), matching
/// `WriteStrategyBuilder`'s default so high-cardinality string columns flush
/// compact local BtrBlocks dictionaries without inflating file size.
pub const VORTEX_DICT_MAX_BYTES: usize = 2 << 20;

/// Default row block size for streaming Scribe Vortex writes (`8_192` rows),
/// keeping per-flush memory bounded when many tenant persistence workers flush
/// concurrently.
pub const DEFAULT_ROW_BLOCK_SIZE: usize = 8_192;

/// Row block size for large-file bulk loads and Forge compaction (`65_536`
/// rows), reducing per-chunk BtrBlocks trial sampling overhead on multi-GiB
/// outputs while keeping fine-grained zone pruning.
pub const BULK_ROW_BLOCK_SIZE: usize = 65_536;

/// Fewest statistics granules a two-layer compact segment spans (`2`).
///
/// A segment is the unit a scan splits on and prunes whole by its bounds; a
/// granule is the zone its zone map prunes inside a segment the scan keeps.
/// A one-granule segment leaves nothing to skip inside a kept segment, so a
/// selective read could never prune rows below segment granularity. Small
/// row-block overrides, such as Forge's small-target rewrite blocks, would
/// otherwise produce exactly that layout.
const MIN_GRANULES_PER_SEGMENT: usize = 2;

/// Target uncompressed byte size for coalesced data blocks (`1 MiB`), matching
/// `WriteStrategyBuilder`'s default.
const DATA_BLOCK_TARGET_BYTES: u64 = 1 << 20;

/// Buffered layout chunk budget (`2 MiB`), matching `WriteStrategyBuilder`'s
/// default.
const BUFFERED_BYTES: u64 = 2 << 20;

/// Minimum total valid UTF-8 bytes in a chunk before [`LongTextCompressor`]
/// applies Zstd (`64 KiB`).
const LONG_TEXT_MIN_TOTAL_BYTES: usize = 64 * 1024;

/// Minimum UTF-8 value length in bytes considered "long" by
/// [`LongTextCompressor`] (`512 B`), keeping analytical strings such as URLs,
/// titles, and referers (`65–511 B`) on `OnPair` while reserving Zstd for
/// longer text blobs.
const LONG_TEXT_MIN_VALUE_BYTES: usize = 512;

/// Minimum percentage of valid UTF-8 values at least
/// [`LONG_TEXT_MIN_VALUE_BYTES`] bytes long that triggers Zstd even if the
/// chunk's mean length is below [`LONG_TEXT_MIN_VALUE_BYTES`].
const LONG_TEXT_MIN_LONG_RATIO_PERCENT: usize = 80;

/// Zstd compression level used by [`LongTextCompressor`].
const LONG_TEXT_ZSTD_LEVEL: i32 = 1;

/// Values per Zstd frame used by [`LongTextCompressor`], keeping random-access
/// and point reads to small frames (`1024..=2048`).
const LONG_TEXT_VALUES_PER_PAGE: usize = 1_024;

/// Compression preset applied by [`BifrostVortexWriter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VortexCompressionPreset {
    /// Lightweight BtrBlocks everywhere (including dictionary values and zone
    /// statistics, preserving `OnPair` compressed-domain evaluation),
    /// plus selective Zstd level 1 on non-dictionary long non-key UTF-8 chunks
    /// (`>= 64 KiB` total and `>= 512 B` mean or `>= 80%` long values) with
    /// `1024`-value frames.
    #[default]
    Balanced,
    /// Pure lightweight BtrBlocks (FastLanes/FOR/Dict/OnPair/ALP) with zero Zstd.
    Native,
    /// Vortex's `with_compact()` preset (Zstd for strings/binary, Pco for
    /// numerics).
    Compact,
}

impl VortexCompressionPreset {
    /// Parses a preset name (`"balanced"`, `"native"`, or `"compact"`, ASCII
    /// case-insensitive).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "balanced" => Some(Self::Balanced),
            "native" => Some(Self::Native),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    /// Resolves the active preset from [`VORTEX_COMPRESSION_ENV`], defaulting
    /// to [`Self::Balanced`] when unset, empty, or unrecognized.
    #[must_use]
    pub fn from_env() -> Self {
        let Ok(raw) = std::env::var(VORTEX_COMPRESSION_ENV) else {
            return Self::Balanced;
        };
        if raw.trim().is_empty() {
            return Self::Balanced;
        }
        Self::parse(&raw).unwrap_or_else(|| {
            tracing::warn!(
                env = VORTEX_COMPRESSION_ENV,
                value = %raw,
                "unrecognized Bifrost Vortex compression preset; falling back to balanced"
            );
            Self::Balanced
        })
    }

    /// Canonical lowercase name of this preset.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Native => "native",
            Self::Compact => "compact",
        }
    }
}

/// Column-role hints and overrides for [`BifrostVortexWriter`].
#[derive(Debug, Clone, Default)]
pub struct VortexWriterOptions<'a> {
    /// Table time column; skips dictionary probing so near-monotonic timestamps
    /// stay on lightweight integer encodings.
    pub time_column: Option<&'a str>,
    /// Table sort-key column names; exempted from selective Zstd so sorted and
    /// filtered string keys stay on OnPair/Dict.
    pub sort_keys: &'a [String],
    /// Columns carrying Bloom filters; wrapped in the Bloom layout and exempted
    /// from selective Zstd.
    pub bloom_columns: &'a [String],
    /// Optional row block size override; `None` uses `DEFAULT_ROW_BLOCK_SIZE`
    /// (`8_192` rows). Under `two_layer_compact` it sizes segments: granules
    /// are the override capped at `8_192` rows, and a segment always spans at
    /// least two of them so zone maps can prune inside every kept segment.
    pub row_block_size: Option<usize>,
    /// Optional compression preset override; `None` reads
    /// [`VORTEX_COMPRESSION_ENV`].
    pub compression_preset: Option<VortexCompressionPreset>,
    /// When `true`, drives per-column encoding on the process-wide multi-core
    /// Vortex encode runtime (ideal for single-writer bulk loads and Forge
    /// compaction). Defaults to `false` (per-writer `CurrentThreadRuntime`) so
    /// concurrent Scribe persistence threads parallelize across files without
    /// contending on a shared pool.
    pub parallel_encode: bool,
    /// When `true` (bulk loads and Forge compaction), writes `WYRD_2026_12_1`
    /// two-layer disk-compressed storage: aligned `8,192`-row granules inside
    /// `65,536`-row segments, sorted dictionaries per `1M`-row slice (numbers up
    /// to `0.65` distinct values per row, strings when that saves at least a
    /// tenth), and compact `Zstd-3` / `Pco` leaf compression. Scribe streaming leaves this `false`.
    pub two_layer_compact: bool,
}

impl VortexWriterOptions<'_> {
    /// Rows per repartitioned block and statistics zone: the override (or
    /// `DEFAULT_ROW_BLOCK_SIZE`), capped at `8,192` for two-layer compact files.
    fn effective_row_block_size(&self) -> usize {
        if self.two_layer_compact {
            self.row_block_size.map_or(8_192, |rbs| rbs.min(8_192))
        } else {
            self.row_block_size.unwrap_or(DEFAULT_ROW_BLOCK_SIZE)
        }
    }

    /// Rows per coalesced segment: for two-layer compact files the override
    /// (or [`BULK_ROW_BLOCK_SIZE`]), never below
    /// [`MIN_GRANULES_PER_SEGMENT`] granules of
    /// [`Self::effective_row_block_size`]; otherwise that block size.
    fn segment_rows(&self) -> usize {
        if self.two_layer_compact {
            self.row_block_size.unwrap_or(BULK_ROW_BLOCK_SIZE).max(
                self.effective_row_block_size()
                    .saturating_mul(MIN_GRANULES_PER_SEGMENT),
            )
        } else {
            self.effective_row_block_size()
        }
    }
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
    /// Vortex refused the operation.
    #[error(transparent)]
    Vortex(#[from] VortexError),
    /// A sealed object's seal refused the read.
    #[error("Bifrost Vortex seal refused: {0}")]
    Refused(#[from] SealRefusal),
}

/// The process-wide Bifrost session, built once: the default registry plus
/// Wyrd's owned layouts, enabling only the frozen core edition and
/// `wyrd2026.12.0` for writing, with [`PartitionSession`] pre-warmed once so
/// forks never lazily rebuild scan partition rules.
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
        .and_then(|()| session.enable_edition(CURRENT_WYRD_EDITION))
        .expect("a fresh Vortex session enables the frozen core and wyrd editions");
    session.register(PartitionSession::default());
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

/// Returns a cheap `Arc`-cloned handle to the process-wide Bifrost
/// [`VortexSession`] for pure in-memory execution contexts (such as array
/// validation or canonicalization) without rebuilding session registries or
/// kernel tables.
#[must_use]
pub fn bifrost_process_session() -> VortexSession {
    PROCESS.clone()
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

/// Environment variable overriding the effective CPU budget for Bifrost
/// components, used to size the shared Vortex encode worker pool when a caller
/// does not pass an explicit worker count.
const BIFROST_EFFECTIVE_CPU_ENV: &str = "WYRD_BIFROST_EFFECTIVE_CPU";

/// Environment variable overriding the process CPU limit, used as a fallback
/// for the shared Vortex encode worker pool when neither an explicit worker
/// count nor [`BIFROST_EFFECTIVE_CPU_ENV`] is set.
const CPU_LIMIT_ENV: &str = "WYRD_CPU_LIMIT";

/// Process-wide multi-threaded Vortex encoding runtime shared by all
/// [`BifrostVortexWriter`] instances targeting the same `effective_cpu` worker
/// count.
///
/// Driving `StructStrategy`'s per-column futures and `CompressingStrategy` /
/// `ZonedStrategy` CPU tasks on a shared work-stealing pool lets wide table
/// writers and concurrent merge sealers saturate the configured `effective_cpu`
/// cores without spawning or tearing down OS threads per output file or
/// oversubscribing container CPU limits.
struct VortexEncodeRuntime {
    /// Shared work-stealing executor driven by `pool` and callers in `block_on`.
    runtime: CurrentThreadRuntime,
    /// Background worker pool sized to `effective_cpu`, kept alive while cached.
    pool: CurrentThreadWorkerPool,
}

impl VortexEncodeRuntime {
    /// Creates a new work-stealing Vortex encoding runtime with `worker_count`
    /// background workers (clamped to at least `1`).
    fn new(worker_count: usize) -> Self {
        let runtime = CurrentThreadRuntime::new();
        let pool = runtime.new_pool();
        pool.set_workers(worker_count.max(1));
        Self { runtime, pool }
    }

    /// Returns the number of background worker threads currently backing this
    /// encoding runtime.
    fn worker_count(&self) -> usize {
        self.pool.worker_count()
    }
}

/// Parses a positive worker count from an optional environment variable value.
fn parse_positive_worker_env(raw: Option<&str>) -> Option<usize> {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&count| count > 0)
}

/// Resolves the Vortex encode worker count from an explicit `effective_cpu`
/// override, environment variables (`WYRD_BIFROST_EFFECTIVE_CPU`, then
/// `WYRD_CPU_LIMIT`), or `available_parallelism`, without any arbitrary upper
/// cap and clamped to at least `1`.
fn resolve_encode_worker_count_from(
    explicit: Option<usize>,
    env_effective_cpu: Option<&str>,
    env_cpu_limit: Option<&str>,
    available_parallelism: usize,
) -> usize {
    explicit
        .or_else(|| parse_positive_worker_env(env_effective_cpu))
        .or_else(|| parse_positive_worker_env(env_cpu_limit))
        .unwrap_or(available_parallelism)
        .max(1)
}

/// Resolves the Vortex encode worker count for [`shared_encode_runtime`] from
/// an explicit `effective_cpu` budget, `WYRD_BIFROST_EFFECTIVE_CPU`,
/// `WYRD_CPU_LIMIT`, or host `available_parallelism()`.
fn resolve_encode_worker_count(explicit: Option<usize>) -> usize {
    let env_effective_cpu = std::env::var(BIFROST_EFFECTIVE_CPU_ENV).ok();
    let env_cpu_limit = std::env::var(CPU_LIMIT_ENV).ok();
    let available = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    resolve_encode_worker_count_from(
        explicit,
        env_effective_cpu.as_deref(),
        env_cpu_limit.as_deref(),
        available,
    )
}

/// Returns the process-wide multi-threaded Vortex encoding runtime sized to
/// `worker_count` (clamped to at least `1`).
///
/// Runtimes are cached by exact `worker_count` so a production server with one
/// `effective_cpu` shares a single work-stealing pool across all writers, while
/// callers or tests specifying different `effective_cpu` budgets each receive a
/// pool with the exact requested worker count.
fn shared_encode_runtime(worker_count: usize) -> CurrentThreadRuntime {
    static ENCODE_RUNTIMES: LazyLock<Mutex<HashMap<usize, VortexEncodeRuntime>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let workers = worker_count.max(1);
    let mut cache = ENCODE_RUNTIMES
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache
        .entry(workers)
        .or_insert_with(|| {
            let entry = VortexEncodeRuntime::new(workers);
            tracing::debug!(
                encode_workers = entry.worker_count(),
                "initialized shared Bifrost Vortex encode worker pool"
            );
            entry
        })
        .runtime
        .clone()
}

/// Writes one Bifrost Vortex object with column-parallel encoding across
/// available CPU cores.
///
/// Opened on a table's logical schema and Bloom columns; each
/// [`Self::write`] appends one batch, and [`Self::finish`] stores the seal
/// and returns the sink. Per-column layout, dictionary encoding, BtrBlocks
/// compression, zone statistics, and Bloom building run in parallel across
/// the process-wide Vortex encoding pool.
pub struct BifrostVortexWriter<W> {
    /// Shared multi-threaded runtime handle used to drive this writer's futures.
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
    /// Compression preset applied to this file and recorded in its seal.
    compression_preset: VortexCompressionPreset,
    /// Encoded `WCD2` column statistics directory populated by
    /// [`DeferredColStatsStrategy`] once the single parallel column encode pass
    /// completes.
    col_stats_out: Arc<Mutex<Option<ByteBuffer>>>,
    /// Enabled by [`Self::finish`] so `DeferredColStatsStrategy` writes
    /// `KEY_COL_STATS_DIR` into Vortex's `DeferredMetadata` (stays `false` when
    /// test helpers bypass `finish` to write custom/tampered metadata segments).
    emit_col_stats: Arc<std::sync::atomic::AtomicBool>,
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
        Self::try_new_with_options(
            sink,
            schema,
            object_identity,
            VortexWriterOptions {
                bloom_columns,
                ..Default::default()
            },
        )
    }

    /// Opens a writer of `schema` into `sink` for `object_identity`, applying
    /// `options` for column-role compression hints (`time_column`, `sort_keys`,
    /// `bloom_columns`), row block sizing, and compression preset selection.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::BloomColumn`] for a Bloom column without a
    /// top-level field ID, and the Vortex error when a type has no Vortex
    /// import or a Bloom column cannot be built.
    pub fn try_new_with_options(
        sink: W,
        schema: &Schema,
        object_identity: &str,
        options: VortexWriterOptions<'_>,
    ) -> Result<Self, VortexFormatError> {
        Self::open(sink, schema, object_identity, options, None)
    }

    /// Opens a writer of `schema` into `sink` for `object_identity`, applying
    /// `options` and sizing the shared parallel Vortex encode pool to
    /// `encode_workers` (clamped to at least `1`) when `options.parallel_encode`
    /// is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::BloomColumn`] for a Bloom column without a
    /// top-level field ID, and the Vortex error when a type has no Vortex
    /// import or a Bloom column cannot be built.
    pub fn try_new_with_options_and_encode_workers(
        sink: W,
        schema: &Schema,
        object_identity: &str,
        options: VortexWriterOptions<'_>,
        encode_workers: usize,
    ) -> Result<Self, VortexFormatError> {
        Self::open(sink, schema, object_identity, options, Some(encode_workers))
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
            VortexWriterOptions {
                bloom_columns,
                row_block_size: Some(row_block_size),
                ..Default::default()
            },
            None,
        )
    }

    /// Opens a writer of `schema` into `sink` for `object_identity` using
    /// `options` and optional explicit `encode_workers` budget for the shared
    /// parallel Vortex encode pool.
    ///
    /// # Errors
    ///
    /// As [`Self::try_new_with_options`].
    fn open(
        sink: W,
        schema: &Schema,
        object_identity: &str,
        options: VortexWriterOptions<'_>,
        encode_workers: Option<usize>,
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
        let columns = bloom_columns(&schema, options.bloom_columns)?;
        let bloom_names: HashSet<String> = options.bloom_columns.iter().cloned().collect();
        let sort_keys: Vec<String> = options
            .sort_keys
            .iter()
            .filter(|name| schema.field_with_name(name).is_ok())
            .cloned()
            .collect();
        let time_column: Option<String> = options
            .time_column
            .filter(|name| schema.field_with_name(name).is_ok())
            .map(str::to_owned);
        let effective_row_block_size = options.effective_row_block_size();
        let compression_preset = options
            .compression_preset
            .unwrap_or_else(VortexCompressionPreset::from_env);

        let runtime = if options.parallel_encode {
            shared_encode_runtime(resolve_encode_worker_count(encode_workers))
        } else {
            CurrentThreadRuntime::new()
        };
        let session = bifrost_session(runtime.handle());
        let segment_rows = options.segment_rows();
        let data_block_target_bytes =
            (!options.two_layer_compact).then_some(DATA_BLOCK_TARGET_BYTES);
        let no_dict_compressor: Arc<dyn CompressorPlugin> =
            Arc::new(no_int_dict_btrblocks(&session, options.two_layer_compact).build());
        let no_dict_leaf = build_no_dict_leaf(
            no_dict_compressor,
            effective_row_block_size,
            segment_rows,
            data_block_target_bytes,
            options.two_layer_compact,
        );
        let balanced_leaf = (!options.two_layer_compact
            && compression_preset == VortexCompressionPreset::Balanced)
            .then(|| build_balanced_leaf(&session, effective_row_block_size));
        let auto_bloom_fields = eligible_auto_bloom_fields(&schema, &dtype, &bloom_names);
        let ndv_identities = col_stats::sketchable_ndv_identities(&schema);
        let col_stats_collector: col_stats::SharedColStatsCollector =
            Arc::new(Mutex::new(HashMap::new()));
        let routing = TableLeafRouting {
            columns,
            bloom_names,
            auto_bloom_fields,
            ndv_identities,
            col_stats_collector: Arc::clone(&col_stats_collector),
            sort_keys,
            time_column,
            no_dict_leaf,
            balanced_leaf,
        };

        let table_strategy = configure_write_strategy(
            &session,
            effective_row_block_size,
            segment_rows,
            options.two_layer_compact,
            compression_preset,
        )
        .with_table_customizer(move |table| routing.apply(table))
        .build();
        let sink = Arc::new(Mutex::new(sink));
        let mut write_options = session.write_options().include_nested_statistics();
        let (strategy, col_stats_handle) = DeferredColStatsStrategy::wrap(
            Arc::clone(&schema),
            col_stats_collector,
            write_options.deferred_metadata(),
            table_strategy,
        );
        write_options = write_options.with_strategy(strategy);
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
            compression_preset,
            col_stats_out: col_stats_handle.col_stats_out,
            emit_col_stats: col_stats_handle.emit_col_stats,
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
        let storage_batch = RecordBatch::try_new(Arc::clone(&storage), columns)?;
        let array = self
            .session
            .arrow()
            .from_arrow_record_batch(storage_batch, &storage)?;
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
        let mut seal = VortexSeal::new(
            &self.schema,
            self.object_identity,
            tenant,
            staged_member,
            self.compression_preset,
            ByteBuffer::empty(),
        );
        self.emit_col_stats
            .store(true, std::sync::atomic::Ordering::Release);
        // Push the 3 static seal segments (`tenant`, `schema`, `identity`);
        // `DeferredColStatsStrategy` encodes and inserts `KEY_COL_STATS_DIR`
        // into Vortex's `DeferredMetadata` immediately after all parallel
        // column streams finish and before footer serialization.
        let summary = self
            .runtime
            .block_on(self.writer.finish_with_metadata(seal.static_segments()?))?;
        let col_stats_dir = self
            .col_stats_out
            .lock()
            .map_err(|_| {
                VortexFormatError::Seal("column statistics collector poisoned".to_owned())
            })?
            .take()
            .ok_or_else(|| {
                VortexFormatError::Seal(
                    "deferred column statistics directory was not emitted".to_owned(),
                )
            })?;
        seal.set_col_stats(col_stats_dir);
        let sink = Arc::try_unwrap(self.sink)
            .map_err(|_| VortexFormatError::Sink)?
            .into_inner()
            .map_err(|_| VortexFormatError::Sink)?;
        Ok((summary, seal, sink))
    }
}

/// Collects non-declared top-level columns eligible for automatic cost-based
/// `wyrd.auto_bloom.v1` emission with their optional Iceberg field IDs.
fn eligible_auto_bloom_fields(
    schema: &Schema,
    dtype: &DType,
    bloom_names: &HashSet<String>,
) -> Vec<(String, i32)> {
    schema
        .fields()
        .iter()
        .filter(|f| !bloom_names.contains(f.name()))
        .filter_map(|f| {
            let col_dtype = dtype.as_struct_fields_opt()?.field(f.name())?;
            bloom::BloomType::for_dtype(&col_dtype)?;
            let field_id = f
                .metadata()
                .get(PARQUET_FIELD_ID)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            Some((f.name().clone(), field_id))
        })
        .collect()
}

/// Resolves each named Bloom column to a [`BloomColumn`] keyed by its
/// top-level Parquet field ID in `schema`, at [`BLOOM_FPP`].
///
/// # Errors
///
/// Returns [`VortexFormatError::BloomColumn`] for a name missing from `schema`
/// or without a parseable field ID, and the Vortex error when the Bloom column
/// cannot be built.
fn bloom_columns(schema: &Schema, names: &[String]) -> Result<Vec<BloomColumn>, VortexFormatError> {
    names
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
        .collect()
}

/// Returns a BtrBlocks builder from `session` that never selects
/// `vortex.int.dict`, applying the two-layer compact recipe (FastLanes /
/// RunEnd numeric encodings without inner Pco or inner Zstd, `10%` minimum
/// numeric shrink, delegating on-disk entropy compression to the outer Zstd
/// segment wrapper) first when `two_layer_compact`.
fn no_int_dict_btrblocks(
    session: &VortexSession,
    two_layer_compact: bool,
) -> BtrBlocksCompressorBuilder {
    let mut builder = btrblocks_builder(session);
    if two_layer_compact {
        builder = builder
            .only_byte_for_ints()
            .exclude_zstd()
            .with_numeric_min_shrink_pct(Some(10));
    }
    if let Some(int_dict_id) = int_dict_scheme_id(session) {
        builder = builder.exclude_schemes([int_dict_id]);
    }
    builder
}

/// Starts the file's [`WriteStrategyBuilder`] with the Bifrost dictionary cap
/// and `row_block_size`, then applies either the two-layer compact layout
/// (`segment_rows` segments, Zstd-wrapped flat leaves, sorted string
/// dictionaries) or the BtrBlocks recipe of `compression_preset`.
fn configure_write_strategy(
    session: &VortexSession,
    row_block_size: usize,
    segment_rows: usize,
    two_layer_compact: bool,
    compression_preset: VortexCompressionPreset,
) -> WriteStrategyBuilder {
    let strategy = WriteStrategyBuilder::from_session(session)
        .with_dict_max_bytes(VORTEX_DICT_MAX_BYTES)
        .with_row_block_size(row_block_size);
    if two_layer_compact {
        return strategy
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(segment_rows)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(vortex::layout::layouts::dict::writer::DictLayoutOptions {
                constraints: vortex::layout::layouts::dict::writer::DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 1_048_576,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(1_048_576),
                sort_values: true,
                use_indexed_dict: true,
                use_verbatim_lengths: true,
            })
            .with_btrblocks_builder(no_int_dict_btrblocks(session, true));
    }
    match compression_preset {
        VortexCompressionPreset::Balanced | VortexCompressionPreset::Native => {
            strategy.with_btrblocks_builder(btrblocks_builder(session))
        }
        VortexCompressionPreset::Compact => {
            strategy.with_btrblocks_builder(btrblocks_builder(session).with_compact().exclude_pco())
        }
    }
}

/// Per-column leaf routing a [`BifrostVortexWriter`] applies to its table
/// strategy once, when the write strategy is built.
///
/// Declared Bloom columns get `wyrd.bloom.v2` writers; eligible non-declared
/// columns get automatic cost-based `wyrd.auto_bloom.v1` writers; the time
/// column gets the no-dict leaf; Balanced sort keys keep the table's default
/// leaf.
struct TableLeafRouting {
    /// Declared Bloom columns resolved against the logical schema.
    columns: Vec<BloomColumn>,
    /// Names of the declared Bloom columns, for exempting them from other routes.
    bloom_names: HashSet<String>,
    /// Non-declared equality-safe columns eligible for automatic cost-based Blooms.
    auto_bloom_fields: Vec<(String, i32)>,
    /// Verified HLL identities for top-level sketchable columns that emit
    /// parallel `wyrd.ndv.v1` HLL-10 segments.
    ndv_identities: HashMap<String, hll::FieldHllIdentity>,
    /// Shared collector receiving per-column fused reservoir summaries from
    /// parallel column streams.
    col_stats_collector: col_stats::SharedColStatsCollector,
    /// Sort keys present in the schema, in declared order.
    sort_keys: Vec<String>,
    /// Time column, when present in the schema.
    time_column: Option<String>,
    /// Leaf that skips dictionary probing, used for the time column.
    no_dict_leaf: Arc<dyn LayoutStrategy>,
    /// Balanced-preset default leaf, when the preset is Balanced.
    balanced_leaf: Option<Arc<dyn LayoutStrategy>>,
}

impl TableLeafRouting {
    /// Routes every column role onto `table` and returns the routed table.
    fn apply(self, table: TableStrategy) -> TableStrategy {
        let exempt_leaf = Arc::clone(table.leaf());
        let mut table = wyrd_table_strategy(table, &[]);
        if let Some(ref balanced) = self.balanced_leaf {
            table = table.with_default_strategy(Arc::clone(balanced));
        }
        let default_leaf = Arc::clone(table.leaf());

        let mut sort_key_set: HashSet<&str> = HashSet::new();
        if self.balanced_leaf.is_some() {
            for sort_key in &self.sort_keys {
                if !self.bloom_names.contains(sort_key)
                    && self.time_column.as_deref() != Some(sort_key.as_str())
                {
                    sort_key_set.insert(sort_key.as_str());
                }
            }
        }

        let declared_by_name: HashMap<String, BloomColumn> = self
            .columns
            .into_iter()
            .filter_map(|col| {
                let name = col.path.parts().first()?.as_name()?.to_owned();
                Some((name, col))
            })
            .collect();
        let auto_by_name: HashMap<&str, i32> = self
            .auto_bloom_fields
            .iter()
            .map(|(name, id)| (name.as_str(), *id))
            .collect();

        // Collect every column needing a custom route (declared Bloom, auto
        // Bloom, NDV segment, Balanced sort key, or time column).
        let mut routed_cols: HashSet<&str> = HashSet::new();
        for name in declared_by_name.keys() {
            routed_cols.insert(name.as_str());
        }
        for (name, _) in &self.auto_bloom_fields {
            routed_cols.insert(name.as_str());
        }
        for name in self.ndv_identities.keys() {
            routed_cols.insert(name.as_str());
        }
        for name in &sort_key_set {
            routed_cols.insert(*name);
        }
        if let Some(ref time_col) = self.time_column {
            routed_cols.insert(time_col.as_str());
        }

        let mut routed_sorted: Vec<&str> = routed_cols.into_iter().collect();
        routed_sorted.sort_unstable();

        for col_name in routed_sorted {
            let base_leaf = if self.time_column.as_deref() == Some(col_name) {
                Arc::clone(&self.no_dict_leaf)
            } else if sort_key_set.contains(col_name) {
                Arc::clone(&exempt_leaf)
            } else {
                Arc::clone(&default_leaf)
            };

            let ndv_identity = self.ndv_identities.get(col_name).cloned();
            let shared_hll = if ndv_identity.is_some()
                && !declared_by_name.contains_key(col_name)
                && auto_by_name.contains_key(col_name)
            {
                Some(Arc::new(Mutex::new(None)))
            } else {
                None
            };

            let with_bloom: Arc<dyn LayoutStrategy> =
                if let Some(declared) = declared_by_name.get(col_name) {
                    Arc::new(bloom::writer::WyrdBloomStrategy::from_column(
                        declared, base_leaf,
                    ))
                } else if let Some(&field_id) = auto_by_name.get(col_name) {
                    auto_bloom_leaf(
                        field_id,
                        Some(col_name.to_owned()),
                        shared_hll.clone(),
                        base_leaf,
                    )
                } else {
                    base_leaf
                };

            let final_leaf = if let Some(identity) = ndv_identity {
                ndv_leaf(
                    col_name.to_owned(),
                    identity,
                    shared_hll,
                    Some(Arc::clone(&self.col_stats_collector)),
                    with_bloom,
                )
            } else {
                with_bloom
            };

            table = table.with_field_writer(FieldPath::from_name(col_name), final_leaf);
        }

        table
    }
}

/// Root layout strategy wrapper that encodes `KEY_COL_STATS_DIR` (`WCD2`) from
/// the per-column summaries gathered during the single parallel encode pass and
/// inserts it into Vortex's [`vortex::file::DeferredMetadata`] before the
/// footer is serialized.
struct DeferredColStatsStrategy {
    schema: SchemaRef,
    collected: col_stats::SharedColStatsCollector,
    deferred_metadata: vortex::file::DeferredMetadata,
    col_stats_out: Arc<Mutex<Option<ByteBuffer>>>,
    emit_col_stats: Arc<std::sync::atomic::AtomicBool>,
    child: Arc<dyn LayoutStrategy>,
}

/// Shared handoff handles returned by [`DeferredColStatsStrategy::wrap`].
struct DeferredColStatsHandle {
    col_stats_out: Arc<Mutex<Option<ByteBuffer>>>,
    emit_col_stats: Arc<std::sync::atomic::AtomicBool>,
}

impl DeferredColStatsStrategy {
    fn wrap(
        schema: SchemaRef,
        collected: col_stats::SharedColStatsCollector,
        deferred_metadata: vortex::file::DeferredMetadata,
        child: Arc<dyn LayoutStrategy>,
    ) -> (Arc<dyn LayoutStrategy>, DeferredColStatsHandle) {
        let col_stats_out = Arc::new(Mutex::new(None));
        let emit_col_stats = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let strategy: Arc<dyn LayoutStrategy> = Arc::new(Self {
            schema,
            collected,
            deferred_metadata,
            col_stats_out: Arc::clone(&col_stats_out),
            emit_col_stats: Arc::clone(&emit_col_stats),
            child,
        });
        (
            strategy,
            DeferredColStatsHandle {
                col_stats_out,
                emit_col_stats,
            },
        )
    }
}

#[async_trait::async_trait]
impl LayoutStrategy for DeferredColStatsStrategy {
    async fn write_stream(
        &self,
        ctx: vortex::layout::LayoutWriterContext,
        segment_sink: vortex::layout::segments::SegmentSinkRef,
        stream: vortex::layout::sequence::SendableSequentialStream,
        eof: vortex::layout::sequence::SequencePointer,
        session: &VortexSession,
    ) -> VortexResult<vortex::layout::LayoutRef> {
        let layout = self
            .child
            .write_stream(ctx, segment_sink, stream, eof, session)
            .await?;
        if !self
            .emit_col_stats
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(layout);
        }
        let collected = self
            .collected
            .lock()
            .map_err(|_| vortex::error::vortex_err!("column statistics collector poisoned"))?;
        let col_stats_dir = col_stats::encode_collected_stats_dir(&self.schema, &collected)
            .map_err(|err| vortex::error::vortex_err!("failed to encode WCD2 directory: {err}"))?;
        drop(collected);
        self.deferred_metadata
            .insert(KEY_COL_STATS_DIR, col_stats_dir.clone());
        if let Ok(mut out) = self.col_stats_out.lock() {
            *out = Some(col_stats_dir);
        }
        Ok(layout)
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

    /// The run's sealed schema with each Variant column (top-level or nested
    /// inside structs and lists) in the storage its `wyrd.variant.v1` layout
    /// records: the shredded columns a decode in this schema returns without
    /// reconstructing a value.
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
        let mut path = Vec::new();
        let fields = self
            .seal
            .schema()
            .fields()
            .iter()
            .map(|field| stored_field(field, &mut path, &storages))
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
                .get(&vec![field.name().clone()])
                .and_then(|storages| single(storages));
            if stored != Some(&expected) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The storages of the `wyrd.variant.v1` layouts at each field path
    /// (struct field names from the root), deduplicated in footer order.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error when a layout's children cannot be read.
    fn variant_storages(&self) -> VortexResult<HashMap<Vec<String>, Vec<VariantStorage>>> {
        let mut storages = HashMap::new();
        let mut path = Vec::new();
        collect_variant_storages(self.file.footer().layout(), &mut path, &mut storages)?;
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
    /// Whether the column carries a `wyrd.bloom.v2` layout.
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
        use vortex::layout::layouts::dict::{Dict, IndexedDict};
        use vortex::layout::layouts::zoned::Zoned;
        fn walk(layout: &vortex::layout::LayoutRef, units: &mut ColumnUnits) -> VortexResult<()> {
            if layout.as_opt::<bloom::WyrdBloom>().is_some() {
                units.bloom = true;
            }
            if layout.as_opt::<Dict>().is_some() || layout.as_opt::<IndexedDict>().is_some() {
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

    /// Whether any `wyrd.bloom.v2` filter of top-level `column` may contain the value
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

/// Rewrites `field` so any Variant at `path` (or nested inside structs and
/// lists beneath it) takes its recorded `wyrd.variant.v1` storage.
///
/// # Errors
///
/// Returns the Vortex error when a stored `typed_value` dtype has no Arrow
/// export.
fn stored_field(
    field: &FieldRef,
    path: &mut Vec<String>,
    storages: &HashMap<Vec<String>, Vec<VariantStorage>>,
) -> VortexResult<FieldRef> {
    path.push(field.name().clone());
    let rewritten = stored_field_at_path(field, path, storages)?;
    path.pop();
    Ok(rewritten)
}

/// Rewrites `field` using the already-pushed `path`.
///
/// # Errors
///
/// Returns the Vortex error when a stored `typed_value` dtype has no Arrow
/// export.
fn stored_field_at_path(
    field: &FieldRef,
    path: &mut Vec<String>,
    storages: &HashMap<Vec<String>, Vec<VariantStorage>>,
) -> VortexResult<FieldRef> {
    if is_variant(field) {
        let Some((has_value, typed_value)) =
            storages.get(path).and_then(|storages| single(storages))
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
        return Ok(Arc::new(
            Field::new(
                field.name(),
                DataType::Struct(children.into()),
                field.is_nullable(),
            )
            .with_metadata(field.metadata().clone()),
        ));
    }
    match field.data_type() {
        DataType::Struct(children) => {
            let rewritten = children
                .iter()
                .map(|child| stored_field(child, path, storages))
                .collect::<VortexResult<Fields>>()?;
            Ok(Arc::new(
                Field::new(
                    field.name(),
                    DataType::Struct(rewritten),
                    field.is_nullable(),
                )
                .with_metadata(field.metadata().clone()),
            ))
        }
        DataType::List(item) => {
            let rewritten = stored_field_at_path(item, path, storages)?;
            Ok(Arc::new(
                Field::new(field.name(), DataType::List(rewritten), field.is_nullable())
                    .with_metadata(field.metadata().clone()),
            ))
        }
        DataType::LargeList(item) => {
            let rewritten = stored_field_at_path(item, path, storages)?;
            Ok(Arc::new(
                Field::new(
                    field.name(),
                    DataType::LargeList(rewritten),
                    field.is_nullable(),
                )
                .with_metadata(field.metadata().clone()),
            ))
        }
        _ => Ok(Arc::clone(field)),
    }
}

/// Records the storage of every `wyrd.variant.v1` layout under `layout`
/// against its struct-field path from the root.
///
/// # Errors
///
/// Returns the Vortex error when a layout's children cannot be read.
fn collect_variant_storages(
    layout: &vortex::layout::LayoutRef,
    path: &mut Vec<String>,
    storages: &mut HashMap<Vec<String>, Vec<VariantStorage>>,
) -> VortexResult<()> {
    if !path.is_empty()
        && let Some(variant) = layout.as_opt::<WyrdVariant>()
    {
        let storage = (variant.has_value(), variant.typed_value().cloned());
        let entry = storages.entry(path.clone()).or_default();
        if !entry.contains(&storage) {
            entry.push(storage);
        }
        return Ok(());
    }
    for (child, kind) in layout.children()?.iter().zip(layout.child_types()) {
        if let vortex::layout::LayoutChildType::Field(name) = &kind {
            path.push(name.as_ref().to_owned());
            collect_variant_storages(child, path, storages)?;
            path.pop();
        } else {
            collect_variant_storages(child, path, storages)?;
        }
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

/// Vortex write, seal, and read fixtures shared by this crate's tests and its
/// consumers' tests.
#[cfg(any(test, feature = "test-support"))]
pub mod tests;
