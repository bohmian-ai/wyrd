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
pub mod col_stats;
pub mod edition;
pub mod evidence;
pub mod promoted_object;
pub mod seal;
#[cfg(test)]
mod test_session;
pub mod variant;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Write;
use std::num::NonZeroUsize;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, RwLock};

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
use vortex::array::arrays::{VarBinView, VarBinViewArray};
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray};
use vortex::arrow::ArrowSessionExt;
use vortex::compressor::{
    BtrBlocksCompressor, BtrBlocksCompressorBuilder, CompressionSessionExt, Scheme, SchemeId,
};
use vortex::dtype::{DType, FieldPath};
use vortex::editions::{CORE_2026_08_3, EditionId, EditionSessionExt, EnabledEditions};
use vortex::encodings::zstd::Zstd;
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
use vortex::layout::layouts::buffered::BufferedStrategy;
use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
use vortex::layout::layouts::compressed::{CompressingStrategy, CompressorPlugin};
use vortex::layout::layouts::constant::ConstantStrategy;
use vortex::layout::layouts::dict::writer::{
    DictLayoutConstraints, DictLayoutOptions, DictStrategy,
};
use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
use vortex::layout::scan::split_by::SplitBy;
use vortex::mask::Mask;
use vortex::scan::plan::partition::PartitionSession;
use vortex::session::VortexSession;
use wyrd_spec::DataTenantId;
use wyrd_types::variant::{is_variant, variant_storage_type};

use crate::parquet::writer_properties::BLOOM_FPP;
use crate::tables::fields::PARQUET_FIELD_ID;

use edition::{BloomColumn, WYRD_2026_11_0, WYRD_2026_12_0, wyrd_table_strategy};

pub use col_stats::{ColumnSketchSummary, KEY_COL_STATS, MergedColumnSketch};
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
const DEFAULT_ROW_BLOCK_SIZE: usize = 8_192;

/// Row block size for large-file bulk loads and Forge compaction (`65_536`
/// rows), reducing per-chunk BtrBlocks trial sampling overhead on multi-GiB
/// outputs while keeping fine-grained zone pruning.
pub const BULK_ROW_BLOCK_SIZE: usize = 65_536;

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

/// Training byte budget per UTF-8 column for [`SharedOnPairParsers`]
/// (`256 KiB`).
pub const SHARED_ONPAIR_TRAINING_BYTES: usize = 256 * 1024;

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
    /// statistics, preserving `OnPair`/`FSST` compressed-domain evaluation),
    /// plus selective Zstd level 1 on non-dictionary long non-key UTF-8 chunks
    /// (`>= 64 KiB` total and `>= 512 B` mean or `>= 80%` long values) with
    /// `1024`-value frames.
    #[default]
    Balanced,
    /// Pure lightweight BtrBlocks (FastLanes/FOR/Dict/FSST/ALP) with zero Zstd.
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
    /// filtered string keys stay on FSST/Dict.
    pub sort_keys: &'a [String],
    /// Columns carrying Bloom filters; wrapped in the Bloom layout and exempted
    /// from selective Zstd.
    pub bloom_columns: &'a [String],
    /// Optional row block size override; `None` uses `DEFAULT_ROW_BLOCK_SIZE`
    /// (`8_192` rows).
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
    /// Optional per-job shared [`OnPair`](vortex_onpair::OnPair) parser cache
    /// keyed by UTF-8 column path so every `Dict(OnPair)` chunk, `DictStrategy`
    /// probe, and compressible fallback chunk across output files in a bulk
    /// load or compaction job embeds byte-identical OnPair dictionary tables
    /// and token codes (while still honoring selective `Zstd` on long text and
    /// avoiding bloat on incompressible payloads). `None` falls back to normal
    /// per-chunk training.
    pub shared_onpair_parsers: Option<Arc<SharedOnPairParsers>>,
    /// When `true` (bulk loads and Forge compaction), writes `WYRD_2026_12_0`
    /// two-layer disk-compressed storage: aligned `8,192`-row granules inside
    /// `65,536`-row segments, sorted `u32` string dictionaries per `1M`-row
    /// slice (`<= 0.65` NDV/row ratio), and compact `Zstd-3` / `Pco` leaf
    /// compression. Scribe streaming leaves this `false`.
    pub two_layer_compact: bool,
}

/// Per-job cache of shared pre-trained [`vortex_onpair::Parser`] instances
/// keyed by canonical UTF-8 column path (top-level column name, or dotted path
/// for nested struct fields).
///
/// Bulk ingest and Forge compaction create one `Arc<SharedOnPairParsers>` per
/// job and pass it to every [`BifrostVortexWriter`] opened during that job.
/// The first non-empty UTF-8 chunk compressed for each column (or an explicit
/// [`Self::train_from_batches`] / [`Self::train_from_batch`] /
/// [`Self::pretrain_column`] call) trains one
/// parser on up to [`SHARED_ONPAIR_TRAINING_BYTES`] (`256 KiB`) of non-empty
/// string bytes; every subsequent `Dict(OnPair)` chunk, `DictStrategy` probe,
/// compressible fallback chunk, partition writer, and rolled output file reuses
/// that exact parser so `OnPair` dictionary bytes and token codes share one
/// fingerprint across files.
#[derive(Default)]
pub struct SharedOnPairParsers {
    /// Column-name map to the trained shared [`vortex_onpair::Parser`].
    parsers: RwLock<HashMap<String, Arc<vortex_onpair::Parser>>>,
}

impl fmt::Debug for SharedOnPairParsers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.parsers.read().unwrap_or_else(PoisonError::into_inner);
        let mut columns: Vec<&str> = guard.keys().map(String::as_str).collect();
        columns.sort_unstable();
        f.debug_struct("SharedOnPairParsers")
            .field("trained_columns", &columns)
            .finish()
    }
}

impl SharedOnPairParsers {
    /// Creates an empty shared parser cache for a bulk-ingest or compaction job.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the shared [`vortex_onpair::Parser`] already trained for
    /// `column`, if any.
    #[must_use]
    pub fn get(&self, column: &str) -> Option<Arc<vortex_onpair::Parser>> {
        self.parsers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(column)
            .cloned()
    }

    /// Returns the number of UTF-8 columns with a trained shared parser.
    #[must_use]
    pub fn len(&self) -> usize {
        self.parsers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Returns `true` when no column parsers have been trained yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pre-trains the shared [`vortex_onpair::Parser`] for `column` from a
    /// stratified `samples` slice before any writer worker starts.
    ///
    /// Training runs outside the internal lock; if `column` already has a
    /// parser or `samples` contains no non-empty strings, the existing entry
    /// (or `None`) is preserved. Returns the winning shared parser for
    /// `column`, if any.
    pub fn pretrain_column(
        &self,
        column: &str,
        samples: &[String],
    ) -> Option<Arc<vortex_onpair::Parser>> {
        if let Some(existing) = self.get(column) {
            return Some(existing);
        }
        let parser = vortex_onpair::train_onpair_parser(
            samples.iter().map(String::as_bytes),
            vortex_onpair::Config::default(),
        )?;
        let mut guard = self.parsers.write().unwrap_or_else(PoisonError::into_inner);
        let winning = guard.entry(column.to_owned()).or_insert(parser);
        Some(Arc::clone(winning))
    }

    /// Pre-trains any untrained top-level `Utf8`, `LargeUtf8`, or `Utf8View`
    /// columns in `batch` using up to [`SHARED_ONPAIR_TRAINING_BYTES`] of
    /// non-empty string bytes per column.
    ///
    /// Columns that are already trained or that contain only nulls/empty
    /// strings in `batch` are left unchanged.
    pub fn train_from_batch(&self, batch: &RecordBatch) {
        self.train_from_batches(std::slice::from_ref(batch));
    }

    /// Pre-trains any untrained top-level `Utf8`, `LargeUtf8`, or `Utf8View`
    /// columns across `batches` using stratified per-batch byte quotas up to
    /// [`SHARED_ONPAIR_TRAINING_BYTES`] of non-empty string bytes per column.
    ///
    /// Each batch is sampled with a stride across its row range so within-batch
    /// skew is represented, and each sampled string is clamped on a UTF-8
    /// character boundary to the remaining per-batch quota
    /// `(SHARED_ONPAIR_TRAINING_BYTES / batches.len().max(1)).max(1024)` and
    /// total [`SHARED_ONPAIR_TRAINING_BYTES`] budget so neither a skewed
    /// leading batch nor a single oversized string can starve later batches.
    /// Columns that are already trained or that contain only nulls/empty
    /// strings across `batches` are left unchanged.
    pub fn train_from_batches(&self, batches: &[RecordBatch]) {
        use arrow::array::{Array as _, GenericStringArray, StringViewArray};

        /// Target number of evenly spaced row positions visited per strided
        /// pass within a single batch.
        const STRIDE_TARGET_SAMPLES: usize = 128;

        /// Returns the longest UTF-8 prefix of `value` whose byte length is at
        /// most `max_bytes`.
        fn clamp_utf8_prefix(value: &str, max_bytes: usize) -> &str {
            if value.len() <= max_bytes {
                return value;
            }
            let mut end = max_bytes;
            while end > 0 && !value.is_char_boundary(end) {
                end -= 1;
            }
            &value[..end]
        }

        /// Appends non-empty UTF-8 slices from a batch column of length `len`
        /// into `samples` using strided passes across `[0..len)` until `budget`
        /// bytes have been collected, clamping each sample on a UTF-8 character
        /// boundary to the remaining budget. Returns the total bytes added.
        fn collect_strided_utf8_samples_into<'a>(
            len: usize,
            get_value: impl Fn(usize) -> Option<&'a str>,
            budget: usize,
            samples: &mut Vec<&'a [u8]>,
        ) -> usize {
            if len == 0 || budget == 0 {
                return 0;
            }
            let step = (len / STRIDE_TARGET_SAMPLES).max(1);
            let mut collected: usize = 0;
            for offset in 0..step {
                let mut idx = offset;
                while idx < len {
                    let remaining = budget.saturating_sub(collected);
                    if remaining == 0 {
                        return collected;
                    }
                    if let Some(value) = get_value(idx)
                        && !value.is_empty()
                    {
                        let clamped = clamp_utf8_prefix(value, remaining);
                        if clamped.is_empty() {
                            // Remaining budget is smaller than this char's
                            // UTF-8 byte length; stop rather than scanning.
                            return collected;
                        }
                        samples.push(clamped.as_bytes());
                        collected = collected.saturating_add(clamped.len());
                    }
                    idx += step;
                }
            }
            collected
        }

        let Some(first) = batches.first() else {
            return;
        };
        let per_batch_quota = (SHARED_ONPAIR_TRAINING_BYTES / batches.len().max(1)).max(1024);
        let schema = first.schema();

        for (col_idx, field) in schema.fields().iter().enumerate() {
            if !matches!(
                field.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            ) {
                continue;
            }
            if self.get(field.name()).is_some() {
                continue;
            }

            let mut samples: Vec<&[u8]> = Vec::new();
            let mut total_bytes: usize = 0;
            for batch in batches {
                if total_bytes >= SHARED_ONPAIR_TRAINING_BYTES {
                    break;
                }
                let column = if batch.num_columns() > col_idx
                    && batch.schema().field(col_idx).name() == field.name()
                {
                    Some(batch.column(col_idx))
                } else {
                    batch.column_by_name(field.name())
                };
                let Some(column) = column else {
                    continue;
                };
                let batch_budget =
                    per_batch_quota.min(SHARED_ONPAIR_TRAINING_BYTES.saturating_sub(total_bytes));
                let added =
                    match column.data_type() {
                        DataType::Utf8 => column
                            .as_any()
                            .downcast_ref::<GenericStringArray<i32>>()
                            .map_or(0, |arr| {
                                collect_strided_utf8_samples_into(
                                    arr.len(),
                                    |i| arr.is_valid(i).then(|| arr.value(i)),
                                    batch_budget,
                                    &mut samples,
                                )
                            }),
                        DataType::LargeUtf8 => column
                            .as_any()
                            .downcast_ref::<GenericStringArray<i64>>()
                            .map_or(0, |arr| {
                                collect_strided_utf8_samples_into(
                                    arr.len(),
                                    |i| arr.is_valid(i).then(|| arr.value(i)),
                                    batch_budget,
                                    &mut samples,
                                )
                            }),
                        DataType::Utf8View => column
                            .as_any()
                            .downcast_ref::<StringViewArray>()
                            .map_or(0, |arr| {
                                collect_strided_utf8_samples_into(
                                    arr.len(),
                                    |i| arr.is_valid(i).then(|| arr.value(i)),
                                    batch_budget,
                                    &mut samples,
                                )
                            }),
                        _ => 0,
                    };
                total_bytes = total_bytes.saturating_add(added);
            }

            if !samples.is_empty()
                && let Some(parser) =
                    vortex_onpair::train_onpair_parser(samples, vortex_onpair::Config::default())
            {
                let mut guard = self.parsers.write().unwrap_or_else(PoisonError::into_inner);
                guard.entry(field.name().clone()).or_insert(parser);
            }
        }
    }

    /// Returns the shared parser for `column`, training it once on up to
    /// [`SHARED_ONPAIR_TRAINING_BYTES`] of non-empty string bytes from `vbv`
    /// when not yet present.
    ///
    /// Returns `Ok(None)` when `vbv` contains no non-empty valid strings and
    /// no parser has been trained yet, leaving the column eligible to train on
    /// a later non-empty chunk.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `vbv`'s validity mask cannot be evaluated.
    fn get_or_train_from_varbinview(
        &self,
        column: &str,
        vbv: &VarBinViewArray,
        ctx: &mut ExecutionCtx,
    ) -> VortexResult<Option<Arc<vortex_onpair::Parser>>> {
        if let Some(existing) = self.get(column) {
            return Ok(Some(existing));
        }

        let mask = vbv.validity()?.execute_mask(vbv.len(), ctx)?;
        if matches!(mask, Mask::AllFalse(_)) {
            return Ok(None);
        }

        let views = vbv.views();
        let buffers: Vec<_> = vbv
            .data_buffers()
            .iter()
            .map(vortex::array::buffer::BufferHandle::as_host)
            .collect();
        let mut samples: Vec<&[u8]> = Vec::new();
        let mut sampled_bytes: usize = 0;

        let mut push_row = |idx: usize| -> bool {
            let view = &views[idx];
            if view.is_empty() {
                return false;
            }
            let slice: &[u8] = if view.is_inlined() {
                view.as_inlined().value()
            } else {
                let view_ref = view.as_view();
                &buffers[view_ref.buffer_index as usize][view_ref.as_range()]
            };
            samples.push(slice);
            sampled_bytes = sampled_bytes.saturating_add(slice.len());
            sampled_bytes >= SHARED_ONPAIR_TRAINING_BYTES
        };

        match &mask {
            Mask::AllFalse(_) => return Ok(None),
            Mask::AllTrue(_) => {
                for idx in 0..views.len() {
                    if push_row(idx) {
                        break;
                    }
                }
            }
            Mask::Values(values) => {
                for &idx in values.indices() {
                    if push_row(idx) {
                        break;
                    }
                }
            }
        }

        let Some(parser) =
            vortex_onpair::train_onpair_parser(samples, vortex_onpair::Config::default())
        else {
            return Ok(None);
        };
        let mut guard = self.parsers.write().unwrap_or_else(PoisonError::into_inner);
        let winning = guard.entry(column.to_owned()).or_insert(parser);
        Ok(Some(Arc::clone(winning)))
    }
}

/// Per-UTF-8-column [`CompressorPlugin`] that binds a shared
/// [`vortex_onpair::Parser`] from [`SharedOnPairParsers`] into a
/// [`BtrBlocksCompressor`] while preserving cost-based scheme selection and
/// optional [`LongTextCompressor`] selective Zstd fallback.
///
/// Wiring `force_onpair = true` on `DictStrategy`'s `values` and `probe`
/// compressors alongside `force_onpair = false` on `fallback` ensures both
/// sides of `DictStrategy`'s probe pay the same shared `OnPair` dictionary
/// table overhead, preventing false dictionary aborts on high-cardinality URL
/// and referer columns while keeping every `Dict(OnPair)` chunk across files
/// on one shared fingerprint.
struct SharedOnPairCompressor {
    /// Target column name used to look up or train the shared parser.
    column: String,
    /// Shared per-run parser registry reused across chunks and rolled files.
    shared: Arc<SharedOnPairParsers>,
    /// Base BtrBlocks builder cloned once the shared parser is resolved.
    base_builder: BtrBlocksCompressorBuilder,
    /// Whether long non-dictionary UTF-8 chunks may fall back to selective Zstd.
    selective_zstd: bool,
    /// When `true` (used for `Dict` values and `DictStrategy` probing),
    /// non-`Constant` chunks that BtrBlocks leaves as `FSST` or uncompressed
    /// `VarBinView` are encoded with the shared `OnPair` parser so every
    /// `Dict(Shared(OnPair))` across files shares the exact same dictionary
    /// fingerprint and `DictStrategy` compares apples-to-apples during probing.
    /// When `false` (non-dict fallback chunks), `FSST` chunks are replaced with
    /// shared `OnPair` unless `OnPair` would bloat incompressible data by
    /// `>25%`, while raw incompressible `VarBinView` chunks stay untouched.
    force_onpair: bool,
    /// Lazily initialized `(parser, compressor)` pair for `column`.
    cached: OnceLock<(Arc<vortex_onpair::Parser>, BtrBlocksCompressor)>,
}

impl SharedOnPairCompressor {
    /// Creates a compressor for `column` backed by `shared` and `base_builder`.
    const fn new(
        column: String,
        shared: Arc<SharedOnPairParsers>,
        base_builder: BtrBlocksCompressorBuilder,
        selective_zstd: bool,
        force_onpair: bool,
    ) -> Self {
        Self {
            column,
            shared,
            base_builder,
            selective_zstd,
            force_onpair,
            cached: OnceLock::new(),
        }
    }
}

impl CompressorPlugin for SharedOnPairCompressor {
    fn compress_chunk(&self, chunk: &ArrayRef, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
        if matches!(chunk.dtype(), DType::Utf8(_)) {
            let vbv = if let Some(existing) = chunk.as_opt::<VarBinView>() {
                existing.into_owned()
            } else {
                chunk.clone().execute::<VarBinViewArray>(ctx)?
            };
            if self.selective_zstd && LongTextCompressor::is_long_utf8(&vbv, ctx)? {
                return Ok(Zstd::from_var_bin_view(
                    &vbv,
                    LONG_TEXT_ZSTD_LEVEL,
                    LONG_TEXT_VALUES_PER_PAGE,
                    ctx,
                )?
                .into_array());
            }
            let cached_pair = if let Some(pair) = self.cached.get() {
                Some(pair)
            } else if let Some(parser) =
                self.shared
                    .get_or_train_from_varbinview(&self.column, &vbv, ctx)?
            {
                let pair = self.cached.get_or_init(|| {
                    let comp = self
                        .base_builder
                        .clone()
                        .with_onpair_parser(Arc::clone(&parser))
                        .build();
                    (parser, comp)
                });
                Some(pair)
            } else {
                None
            };
            if let Some((parser, compressor)) = cached_pair {
                let compressed = compressor.compress(chunk, ctx)?;
                // When `force_onpair` is set (Dict values & DictStrategy probe),
                // ensure `Dict.values` and standalone chunks always use the
                // shared `OnPair` parser (never `FSST` or mixed uncompressed
                // `VarBinView`) so every `Dict(Shared(OnPair))` chunk across
                // all output files shares the exact same dictionary fingerprint.
                if self.force_onpair {
                    if let Some(dict) = compressed.as_opt::<vortex::array::arrays::Dict>() {
                        use vortex::array::arrays::dict::DictArraySlotsExt as _;
                        let vals = dict.values();
                        if !vals.is_empty()
                            && vals.as_opt::<vortex_onpair::OnPair>().is_none()
                            && vals.as_opt::<vortex::array::arrays::Constant>().is_none()
                        {
                            let dict_vbv = if let Some(existing) = vals.as_opt::<VarBinView>() {
                                existing.into_owned()
                            } else {
                                vals.clone().execute::<VarBinViewArray>(ctx)?
                            };
                            let onpair_vals =
                                vortex_onpair::onpair_compress_with_parser(&dict_vbv, parser, ctx)?
                                    .into_array();
                            let rebuilt = vortex::array::arrays::DictArray::try_new(
                                dict.codes().clone(),
                                onpair_vals,
                            )?;
                            return Ok(rebuilt.into_array());
                        }
                        return Ok(compressed);
                    }
                    if !vbv.is_empty()
                        && compressed.as_opt::<vortex_onpair::OnPair>().is_none()
                        && compressed
                            .as_opt::<vortex::array::arrays::Constant>()
                            .is_none()
                    {
                        return Ok(
                            vortex_onpair::onpair_compress_with_parser(&vbv, parser, ctx)?
                                .into_array(),
                        );
                    }
                } else if !vbv.is_empty() && compressed.encoding_id().as_ref() == "vortex.fsst" {
                    // Replace FSST fallback chunks with the shared OnPair
                    // parser so analytical queries never mix FSST with
                    // CompressedOnPairDict, while avoiding bloat on
                    // incompressible random hex/hash payloads where OnPair
                    // expands past FSST by >25%.
                    let onpair =
                        vortex_onpair::onpair_compress_with_parser(&vbv, parser, ctx)?.into_array();
                    if onpair.nbytes() <= compressed.nbytes().saturating_mul(5) / 4 {
                        return Ok(onpair);
                    }
                }
                return Ok(compressed);
            }
        }
        if let Some((_, compressor)) = self.cached.get() {
            return compressor.compress(chunk, ctx);
        }
        self.base_builder.clone().build().compress(chunk, ctx)
    }
}

/// Selective long-text compressor for the [`VortexCompressionPreset::Balanced`]
/// preset.
///
/// Wraps a lightweight [`BtrBlocksCompressor`] and applies Zstd (level 1,
/// `1024` values per frame) only to `DType::Utf8` chunks whose valid string
/// payload is at least `64 KiB` and either averages at least `512` bytes per
/// valid value or has at least `80%` valid values of `512` bytes or longer.
/// Every other chunk (binary, short/medium analytical strings, integers,
/// floats, booleans) uses the underlying lightweight BtrBlocks compressor.
struct LongTextCompressor {
    base: BtrBlocksCompressor,
}

impl LongTextCompressor {
    /// Wraps `base` with selective Zstd compression for long UTF-8 chunks.
    const fn new(base: BtrBlocksCompressor) -> Self {
        Self { base }
    }

    /// Whether `vbv` meets the long-text threshold for selective Zstd.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the array's validity mask cannot be evaluated.
    fn is_long_utf8(vbv: &VarBinViewArray, ctx: &mut ExecutionCtx) -> VortexResult<bool> {
        let views = vbv.views();
        if views.is_empty() {
            return Ok(false);
        }
        let mask = vbv.validity()?.execute_mask(vbv.len(), ctx)?;
        let (valid_count, total_bytes, long_count) = match &mask {
            Mask::AllFalse(_) => return Ok(false),
            Mask::AllTrue(_) => {
                let mut total_bytes: usize = 0;
                let mut long_count: usize = 0;
                for view in views {
                    let len = view.len() as usize;
                    total_bytes = total_bytes.saturating_add(len);
                    if len >= LONG_TEXT_MIN_VALUE_BYTES {
                        long_count += 1;
                    }
                }
                (views.len(), total_bytes, long_count)
            }
            Mask::Values(values) => {
                let mut valid_count: usize = 0;
                let mut total_bytes: usize = 0;
                let mut long_count: usize = 0;
                for &idx in values.indices() {
                    let len = views[idx].len() as usize;
                    valid_count += 1;
                    total_bytes = total_bytes.saturating_add(len);
                    if len >= LONG_TEXT_MIN_VALUE_BYTES {
                        long_count += 1;
                    }
                }
                (valid_count, total_bytes, long_count)
            }
        };

        if valid_count == 0 || total_bytes < LONG_TEXT_MIN_TOTAL_BYTES {
            return Ok(false);
        }
        let avg_qualifies = u128::from(total_bytes as u64)
            >= u128::from(valid_count as u64) * (LONG_TEXT_MIN_VALUE_BYTES as u128);
        let ratio_qualifies = u128::from(long_count as u64) * 100
            >= u128::from(valid_count as u64) * (LONG_TEXT_MIN_LONG_RATIO_PERCENT as u128);
        Ok(avg_qualifies || ratio_qualifies)
    }
}

impl CompressorPlugin for LongTextCompressor {
    fn compress_chunk(&self, chunk: &ArrayRef, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
        if matches!(chunk.dtype(), DType::Utf8(_)) {
            let owned_vbv;
            let vbv = if let Some(existing) = chunk.as_opt::<VarBinView>() {
                existing.into_owned()
            } else {
                owned_vbv = chunk.clone().execute::<VarBinViewArray>(ctx)?;
                owned_vbv
            };
            if Self::is_long_utf8(&vbv, ctx)? {
                return Ok(Zstd::from_var_bin_view(
                    &vbv,
                    LONG_TEXT_ZSTD_LEVEL,
                    LONG_TEXT_VALUES_PER_PAGE,
                    ctx,
                )?
                .into_array());
            }
        }
        self.base.compress(chunk, ctx)
    }
}

/// Resolves Vortex's built-in `vortex.int.dict` [`SchemeId`] from `session`'s
/// registered compression schemes without depending on `vortex-compressor`
/// directly.
fn int_dict_scheme_id(session: &VortexSession) -> Option<SchemeId> {
    session
        .compression()
        .schemes()
        .into_iter()
        .flat_map(Scheme::descendant_exclusions)
        .map(|rule| rule.excluded)
        .find(|id| id.to_string() == "vortex.int.dict")
}

/// Coalesces chunks to `segment_rows` (and optionally `data_block_target_bytes`)
/// and compresses them with `compressor` into `buffered`.
fn coalesce_then_compress(
    buffered: BufferedStrategy,
    compressor: Arc<dyn CompressorPlugin>,
    segment_rows: usize,
    data_block_target_bytes: Option<u64>,
) -> RepartitionStrategy {
    RepartitionStrategy::new(
        CompressingStrategy::new(buffered, compressor),
        RepartitionWriterOptions {
            block_size_minimum: data_block_target_bytes.unwrap_or(0),
            block_len_multiple: segment_rows,
            block_size_target: data_block_target_bytes,
            canonicalize: true,
        },
    )
}

/// Builds a leaf strategy identical to `WriteStrategyBuilder`'s pipeline but
/// omitting `DictStrategy`, used for `time_column` so near-monotonic
/// timestamps skip dictionary probing and stay on lightweight integer
/// encodings.
fn build_no_dict_leaf(
    compressor: Arc<dyn CompressorPlugin>,
    row_block_size: usize,
    segment_rows: usize,
    data_block_target_bytes: Option<u64>,
    zstd_wrap: bool,
) -> Arc<dyn LayoutStrategy> {
    let row_block_size = row_block_size.max(1);
    let segment_rows = segment_rows.max(row_block_size);
    let row_block_size_nz = NonZeroUsize::new(row_block_size).expect("row_block_size >= 1");
    let flat: Arc<dyn LayoutStrategy> =
        Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(zstd_wrap));
    let chunked = ChunkedLayoutStrategy::new(Arc::clone(&flat));
    let buffered = BufferedStrategy::new(chunked, BUFFERED_BYTES);
    let coalesced = coalesce_then_compress(
        buffered,
        Arc::clone(&compressor),
        segment_rows,
        data_block_target_bytes,
    );
    let compress_then_flat = CompressingStrategy::new(Arc::clone(&flat), compressor);
    let zoned = ZonedStrategy::new(
        coalesced,
        compress_then_flat.clone(),
        ZonedLayoutOptions {
            block_size: row_block_size_nz,
            ..Default::default()
        },
    );
    let repartition = RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: row_block_size,
            block_size_target: None,
            canonicalize: false,
        },
    );
    let constant = ConstantStrategy::new(repartition, flat).with_zoned_constant(
        compress_then_flat,
        ZonedLayoutOptions {
            block_size: row_block_size_nz,
            ..Default::default()
        },
    );
    Arc::new(constant)
}

/// Builds the default [`VortexCompressionPreset::Balanced`] leaf strategy.
///
/// Uses lightweight BtrBlocks for dictionary probing, dictionary codes
/// (excluding `vortex.int.dict`), dictionary values, and zoned statistics so
/// dictionary-encoded string columns preserve `OnPair`/`FSST` compressed-domain
/// evaluation (`LIKE`, `GROUP BY`, and point-read `take`) with dictionaries
/// capped at [`VORTEX_DICT_MAX_BYTES`]. Only non-dictionary fallback chunks
/// pass through [`LongTextCompressor`] for selective Zstd compression.
fn build_balanced_leaf(session: &VortexSession, row_block_size: usize) -> Arc<dyn LayoutStrategy> {
    build_column_leaf(session, row_block_size, true, None)
}

/// Builds a column leaf strategy with dictionary probing/encoding, zoned
/// statistics, optional selective Zstd fallback (`selective_zstd`), and an
/// optional shared [`OnPair`](vortex_onpair::OnPair) parser cache for a
/// specific UTF-8 column.
///
/// Zone statistics always use a plain lightweight BtrBlocks compressor so small
/// min/max zone bounds never train a column's shared OnPair dictionary.
fn build_column_leaf(
    session: &VortexSession,
    row_block_size: usize,
    selective_zstd: bool,
    shared_onpair: Option<(String, Arc<SharedOnPairParsers>)>,
) -> Arc<dyn LayoutStrategy> {
    let row_block_size = row_block_size.max(1);
    let row_block_size_nz = NonZeroUsize::new(row_block_size).expect("row_block_size >= 1");
    let full_builder = BtrBlocksCompressorBuilder::from_session(session);
    let mut codes_builder = full_builder.clone();
    if let Some(int_dict_id) = int_dict_scheme_id(session) {
        codes_builder = codes_builder.exclude_schemes([int_dict_id]);
    }
    let codes_compressor: Arc<dyn CompressorPlugin> = Arc::new(codes_builder.build());
    let stats_compressor: Arc<dyn CompressorPlugin> = Arc::new(full_builder.clone().build());
    let (values_and_probe_compressor, fallback_compressor): (
        Arc<dyn CompressorPlugin>,
        Arc<dyn CompressorPlugin>,
    ) = if let Some((column, shared)) = shared_onpair {
        (
            Arc::new(SharedOnPairCompressor::new(
                column.clone(),
                Arc::clone(&shared),
                full_builder.clone(),
                false,
                true,
            )),
            Arc::new(SharedOnPairCompressor::new(
                column,
                shared,
                full_builder,
                selective_zstd,
                false,
            )),
        )
    } else {
        let fallback: Arc<dyn CompressorPlugin> = if selective_zstd {
            Arc::new(LongTextCompressor::new(full_builder.build()))
        } else {
            Arc::clone(&stats_compressor)
        };
        (Arc::clone(&stats_compressor), fallback)
    };

    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked = ChunkedLayoutStrategy::new(Arc::clone(&flat));
    let buffered = BufferedStrategy::new(chunked, BUFFERED_BYTES);
    let codes = coalesce_then_compress(
        buffered.clone(),
        codes_compressor,
        row_block_size,
        Some(DATA_BLOCK_TARGET_BYTES),
    );
    let fallback = coalesce_then_compress(
        buffered,
        fallback_compressor,
        row_block_size,
        Some(DATA_BLOCK_TARGET_BYTES),
    );
    let values_compress_then_flat =
        CompressingStrategy::new(Arc::clone(&flat), Arc::clone(&values_and_probe_compressor));
    let stats_compress_then_flat = CompressingStrategy::new(Arc::clone(&flat), stats_compressor);
    let dict = DictStrategy::new(
        codes,
        values_compress_then_flat,
        fallback,
        DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: VORTEX_DICT_MAX_BYTES,
                ..Default::default()
            },
            probe_len: row_block_size,
            ..Default::default()
        },
        values_and_probe_compressor,
    );
    let zoned = ZonedStrategy::new(
        dict,
        stats_compress_then_flat.clone(),
        ZonedLayoutOptions {
            block_size: row_block_size_nz,
            ..Default::default()
        },
    );
    let repartition = RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: row_block_size,
            block_size_target: None,
            canonicalize: false,
        },
    );
    let constant = ConstantStrategy::new(repartition, flat).with_zoned_constant(
        stats_compress_then_flat,
        ZonedLayoutOptions {
            block_size: row_block_size_nz,
            ..Default::default()
        },
    );
    Arc::new(constant)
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
/// `wyrd2026.11.0` for writing, with [`PartitionSession`] pre-warmed once so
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
        .and_then(|()| session.enable_edition(WYRD_2026_11_0))
        .and_then(|()| session.enable_edition(WYRD_2026_12_0))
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
pub(crate) fn bifrost_process_session() -> VortexSession {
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

/// Collects the [`FieldPath`] and canonical dotted column key of every `Utf8`
/// leaf in `dtype`, recursing through nested structs.
fn utf8_field_paths(dtype: &DType) -> Vec<(FieldPath, String)> {
    fn walk(dtype: &DType, path: FieldPath, prefix: &str, out: &mut Vec<(FieldPath, String)>) {
        match dtype {
            DType::Struct(fields, _) => {
                for (name, field_dtype) in fields.names().iter().zip(fields.fields()) {
                    let next_key = if prefix.is_empty() {
                        name.as_ref().to_owned()
                    } else {
                        format!("{prefix}.{}", name.as_ref())
                    };
                    walk(
                        &field_dtype,
                        path.clone().push(name.clone()),
                        &next_key,
                        out,
                    );
                }
            }
            DType::Utf8(_) => out.push((path, prefix.to_owned())),
            _ => {}
        }
    }
    let mut paths = Vec::new();
    walk(dtype, FieldPath::root(), "", &mut paths);
    paths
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
    /// Streaming per-column NDV and heavy-hitter sketches accumulated across batches.
    col_sketches: col_stats::TableColumnSketches,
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
        let columns = options
            .bloom_columns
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
        let effective_row_block_size = if options.two_layer_compact {
            options.row_block_size.map_or(8_192, |rbs| rbs.min(8_192))
        } else {
            options.row_block_size.unwrap_or(DEFAULT_ROW_BLOCK_SIZE)
        };
        let compression_preset = options
            .compression_preset
            .unwrap_or_else(VortexCompressionPreset::from_env);

        let runtime = if options.parallel_encode {
            shared_encode_runtime(resolve_encode_worker_count(encode_workers))
        } else {
            CurrentThreadRuntime::new()
        };
        let session = bifrost_session(runtime.handle());
        let segment_rows = if options.two_layer_compact {
            options
                .row_block_size
                .unwrap_or(BULK_ROW_BLOCK_SIZE)
                .max(effective_row_block_size)
        } else {
            effective_row_block_size
        };
        let data_block_target_bytes = if options.two_layer_compact {
            None
        } else {
            Some(DATA_BLOCK_TARGET_BYTES)
        };
        let mut no_dict_builder = BtrBlocksCompressorBuilder::from_session(&session);
        if options.two_layer_compact {
            no_dict_builder = no_dict_builder
                .with_compact()
                .exclude_zstd()
                .with_numeric_min_shrink_pct(Some(10));
        }
        if let Some(int_dict_id) = int_dict_scheme_id(&session) {
            no_dict_builder = no_dict_builder.exclude_schemes([int_dict_id]);
        }
        let no_dict_compressor: Arc<dyn CompressorPlugin> = Arc::new(no_dict_builder.build());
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
        let shared_onpair_parsers = options.shared_onpair_parsers;
        let utf8_paths = if shared_onpair_parsers.is_some()
            && !options.two_layer_compact
            && compression_preset != VortexCompressionPreset::Compact
        {
            utf8_field_paths(&dtype)
        } else {
            Vec::new()
        };
        let session_for_customizer = session.fork();

        let mut strategy = WriteStrategyBuilder::from_session(&session)
            .with_dict_max_bytes(VORTEX_DICT_MAX_BYTES)
            .with_row_block_size(effective_row_block_size);
        if options.two_layer_compact {
            strategy = strategy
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
                })
                .with_btrblocks_builder({
                    let mut builder = BtrBlocksCompressorBuilder::from_session(&session)
                        .with_compact()
                        .exclude_zstd()
                        .with_numeric_min_shrink_pct(Some(10));
                    if let Some(int_dict_id) = int_dict_scheme_id(&session) {
                        builder = builder.exclude_schemes([int_dict_id]);
                    }
                    builder
                });
        } else {
            strategy = match compression_preset {
                VortexCompressionPreset::Balanced | VortexCompressionPreset::Native => strategy
                    .with_btrblocks_builder(BtrBlocksCompressorBuilder::from_session(&session)),
                VortexCompressionPreset::Compact => strategy.with_btrblocks_builder(
                    BtrBlocksCompressorBuilder::from_session(&session).with_compact(),
                ),
            };
        }
        strategy = strategy.with_table_customizer(move |table| {
            let exempt_leaf = Arc::clone(table.leaf());
            let (time_blooms, other_blooms): (Vec<BloomColumn>, Vec<BloomColumn>) =
                columns.into_iter().partition(|col| {
                    time_column
                        .as_deref()
                        .is_some_and(|time| col.path == FieldPath::from_name(time))
                });
            let utf8_path_set: HashSet<&FieldPath> = if shared_onpair_parsers.is_some() {
                utf8_paths.iter().map(|(path, _)| path).collect()
            } else {
                HashSet::new()
            };
            let (shared_utf8_blooms, non_shared_other_blooms): (
                Vec<BloomColumn>,
                Vec<BloomColumn>,
            ) = other_blooms
                .into_iter()
                .partition(|col| utf8_path_set.contains(&col.path));

            let mut table = wyrd_table_strategy(table, &non_shared_other_blooms);
            let mut registered_roots: HashSet<String> = HashSet::new();
            for col in &non_shared_other_blooms {
                if let Some(vortex::dtype::Field::Name(root)) = col.path.parts().first() {
                    registered_roots.insert(root.as_ref().to_owned());
                }
            }
            if let Some(ref balanced) = balanced_leaf {
                table = table.with_default_strategy(Arc::clone(balanced));
            }

            if !time_blooms.is_empty() {
                let current_default = Arc::clone(table.leaf());
                let with_no_dict = table.with_default_strategy(Arc::clone(&no_dict_leaf));
                let with_time_blooms = wyrd_table_strategy(with_no_dict, &time_blooms);
                table = with_time_blooms.with_default_strategy(current_default);
                for col in &time_blooms {
                    if let Some(vortex::dtype::Field::Name(root)) = col.path.parts().first() {
                        registered_roots.insert(root.as_ref().to_owned());
                    }
                }
            }

            if balanced_leaf.is_some() {
                let mut seen_sort_keys = HashSet::new();
                for sort_key in &sort_keys {
                    let sort_path = FieldPath::from_name(sort_key.as_str());
                    if !bloom_names.contains(sort_key)
                        && time_column.as_deref() != Some(sort_key.as_str())
                        && !utf8_path_set.contains(&sort_path)
                        && seen_sort_keys.insert(sort_key.as_str())
                    {
                        table = table.with_field_writer(sort_path, Arc::clone(&exempt_leaf));
                        registered_roots.insert(sort_key.clone());
                    }
                }
            }

            if let Some(ref time_col) = time_column
                && !bloom_names.contains(time_col)
            {
                table = table.with_field_writer(
                    FieldPath::from_name(time_col.as_str()),
                    Arc::clone(&no_dict_leaf),
                );
                registered_roots.insert(time_col.clone());
            }

            if let Some(ref shared) = shared_onpair_parsers {
                let bloom_by_path: HashMap<&FieldPath, &BloomColumn> = shared_utf8_blooms
                    .iter()
                    .map(|col| (&col.path, col))
                    .collect();
                let sort_key_set: HashSet<&str> = sort_keys.iter().map(String::as_str).collect();
                for (path, key) in &utf8_paths {
                    let root_name = key.split('.').next().unwrap_or(key.as_str());
                    if time_column.as_deref() == Some(key.as_str())
                        || registered_roots.contains(root_name)
                    {
                        continue;
                    }
                    let bloom = bloom_by_path.get(path).copied();
                    let is_sort_key = sort_key_set.contains(key.as_str());
                    let selective_zstd = compression_preset == VortexCompressionPreset::Balanced
                        && bloom.is_none()
                        && !is_sort_key;
                    let leaf = build_column_leaf(
                        &session_for_customizer,
                        effective_row_block_size,
                        selective_zstd,
                        Some((key.clone(), Arc::clone(shared))),
                    );
                    if let Some(bloom_col) = bloom {
                        let writer = bloom::writer::WyrdBloomStrategy::from_column(bloom_col, leaf);
                        table = table.with_field_writer(path.clone(), Arc::new(writer));
                    } else {
                        table = table.with_field_writer(path.clone(), leaf);
                    }
                }
            }
            table
        });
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
        let col_sketches = col_stats::TableColumnSketches::new(&schema);
        Ok(Self {
            runtime,
            writer,
            sink,
            session,
            schema,
            storage: None,
            object_identity: object_identity.to_owned(),
            compression_preset,
            col_sketches,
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
        self.col_sketches.observe_batch(batch);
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
        let col_stats = self.col_sketches.encode_segment()?;
        let seal = VortexSeal::new(&self.schema, self.object_identity, tenant, staged_member)
            .with_compression_preset(self.compression_preset)
            .with_col_stats(col_stats);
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
        let [tenant_segment, schema_segment, identity_segment]: [_; 3] = segments
            .try_into()
            .expect("seal without col_stats has 3 segments");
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

    /// Summary of the physical encodings and layouts stored under one top-level
    /// column of a written Vortex file.
    #[derive(Debug, Default)]
    struct ColumnEncodingSummary {
        has_zstd: bool,
        max_zstd_frame_values: u64,
        dict_layout_count: usize,
        has_onpair: bool,
        has_fsst: bool,
    }

    impl ColumnEncodingSummary {
        /// Returns `true` when at least one `vortex.dict` layout was observed
        /// under this column.
        const fn has_dict_layout(&self) -> bool {
            self.dict_layout_count > 0
        }
    }

    /// Inspects every layout node and decoded flat segment under top-level
    /// `column` in `file`.
    fn inspect_column_encodings(file: &VortexFile, column: &str) -> ColumnEncodingSummary {
        use vortex::array::serde::SerializedArray;
        use vortex::encodings::zstd::Zstd;
        use vortex::layout::layouts::dict::Dict;
        use vortex::layout::layouts::flat::Flat;

        fn walk_array(array: &vortex::array::ArrayRef, summary: &mut ColumnEncodingSummary) {
            #[derive(prost::Message)]
            struct FrameProbe {
                #[prost(uint64, tag = "1")]
                _uncompressed_size: u64,
                #[prost(uint64, tag = "2")]
                n_values: u64,
            }

            match array.encoding_id().as_str() {
                "vortex.onpair" => summary.has_onpair = true,
                "vortex.fsst" => summary.has_fsst = true,
                _ => {}
            }
            if let Some(zstd) = array.as_opt::<Zstd>() {
                summary.has_zstd = true;
                let validity = zstd.validity().expect("zstd validity");
                let parts = zstd.data().clone().into_parts(validity);
                for frame in parts.metadata.frames() {
                    let encoded = prost::Message::encode_to_vec(frame);
                    let probe =
                        <FrameProbe as prost::Message>::decode(encoded.as_slice()).expect("probe");
                    summary.max_zstd_frame_values =
                        summary.max_zstd_frame_values.max(probe.n_values);
                }
            }
            for child in array.children() {
                walk_array(&child, summary);
            }
        }

        let runtime = CurrentThreadRuntime::new();
        let footer = file.footer();
        let index = footer
            .dtype()
            .as_struct_fields_opt()
            .and_then(|fields| fields.find(column))
            .expect("column present in footer");
        let column_layout = footer
            .layout()
            .children()
            .expect("root children")
            .get(index)
            .cloned()
            .expect("column layout");

        let mut summary = ColumnEncodingSummary::default();
        for node in column_layout.depth_first_traversal() {
            let node = node.expect("layout node");
            if node.as_opt::<Dict>().is_some() {
                summary.dict_layout_count += 1;
            }
            if let Some(flat) = node.as_opt::<Flat>() {
                let segment = runtime
                    .block_on(file.segment_source().request(flat.segment_id()))
                    .expect("flat segment");
                let parts = if let Some(array_tree) = flat.array_tree().cloned() {
                    SerializedArray::from_flatbuffer_and_segment(array_tree, segment)
                        .expect("flat parts from tree")
                } else {
                    SerializedArray::try_from(segment).expect("flat parts from segment")
                };
                let array = parts
                    .decode(
                        flat.dtype(),
                        usize::try_from(flat.row_count()).expect("row count"),
                        flat.array_ctx(),
                        file.session(),
                    )
                    .expect("decode flat array");
                walk_array(&array, &mut summary);
            }
        }
        summary
    }

    /// Builds a mixed telemetry batch with repeating timestamps, long sort-key
    /// and Bloom-key strings, short strings, medium analytical strings
    /// (`~180 B`, below the `512 B` Zstd threshold), `FixedSizeBinary`,
    /// integers, and a long UTF-8 payload (`>= 64 KiB`, `>= 512 B` average,
    /// `> 1024` rows).
    fn mixed_telemetry_batch(rows: usize) -> RecordBatch {
        use arrow::array::{FixedSizeBinaryArray, TimestampNanosecondArray};
        use arrow::datatypes::TimeUnit;

        let id = |field: Field, id: &str| {
            field.with_metadata(std::collections::HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            id(
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Nanosecond, None),
                    false,
                ),
                "1",
            ),
            id(Field::new("url", DataType::Utf8, false), "2"),
            id(Field::new("trace_label", DataType::Utf8, false), "3"),
            id(Field::new("short_str", DataType::Utf8, false), "4"),
            id(
                Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                "5",
            ),
            id(Field::new("status_code", DataType::Int64, false), "6"),
            id(Field::new("payload", DataType::Utf8, true), "7"),
            id(Field::new("referer", DataType::Utf8, true), "8"),
        ]));

        // Repeating timestamps (only 4 distinct values) so a dict probe would
        // dictionary-encode `event_time` unless dictionary probing is disabled.
        let event_time = TimestampNanosecondArray::from(
            (0..rows)
                .map(|i| 1_700_000_000_000_000_000_i64 + i64::try_from((i % 4) * 1_000).unwrap())
                .collect::<Vec<_>>(),
        );
        let url = StringArray::from(
            (0..rows)
                .map(|i| {
                    format!(
                        "https://service.wyrd.internal/api/v1/traces/partition-{:04}/request-{:08}/detail?region=us-east-1&env=prod-cluster-alpha",
                        i % 97,
                        i
                    )
                })
                .collect::<Vec<_>>(),
        );
        let trace_label = StringArray::from(
            (0..rows)
                .map(|i| {
                    format!(
                        "span-correlation-envelope-tenant-alpha-worker-{:04}-sequence-{:08}-verification-trace-payload-key-padding",
                        i % 89,
                        i
                    )
                })
                .collect::<Vec<_>>(),
        );
        let short_str =
            StringArray::from((0..rows).map(|i| format!("svc-{i:04}")).collect::<Vec<_>>());
        let trace_id = FixedSizeBinaryArray::try_from_iter((0..rows).map(|i| {
            let mut bytes = [0u8; 16];
            bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
            bytes[8..]
                .copy_from_slice(&((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
            bytes
        }))
        .expect("trace_id");
        let status_code = Int64Array::from(
            (0..rows)
                .map(|i| 200 + i64::try_from(i % 5).unwrap())
                .collect::<Vec<_>>(),
        );
        // >= 256 B unique JSON blobs so selective Zstd engages under Balanced.
        let payload = StringArray::from(
            (0..rows)
                .map(|i| {
                    Some(format!(
                        "{{\"event_id\":{i},\"service\":\"wyrd-verifier\",\"stage\":\"evaluate\",\"shard\":{shard:04},\"message\":\"observed model output deviated from declared contract expectation on checkpoint shard {shard:04} with detailed structured diagnostic trace context\",\"diagnostics\":\"verifier=contract-v4 policy=strict-assurance tenant_scope=prod-us-east-1-cluster-alpha prompt_hash=sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 artifact_lineage=model-v3.2.1/eval-suite-2026-12/case-{i:08} remediation=inspect-evidence-thread-and-replay-with-pinned-seed\"}}",
                        shard = i % 64,
                    ))
                })
                .collect::<Vec<_>>(),
        );
        // ~140 B analytical strings (between 64 B and 256 B) that must stay on
        // OnPair rather than Zstd even when non-key and non-dictionary.
        let referer = StringArray::from(
            (0..rows)
                .map(|i| {
                    Some(format!(
                        "https://analytics.wyrd.internal/dashboards/tenant-{:03}/runs/run-{:08}/comparison?filter=drift&window=24h&sort=severity&page={}",
                        i % 127,
                        i,
                        i % 19
                    ))
                })
                .collect::<Vec<_>>(),
        );

        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(event_time),
                Arc::new(url),
                Arc::new(trace_label),
                Arc::new(short_str),
                Arc::new(trace_id),
                Arc::new(status_code),
                Arc::new(payload),
                Arc::new(referer),
            ],
        )
        .expect("mixed telemetry batch")
    }

    /// Writes `batch` using `options` into a temporary file, reads it back
    /// through [`SealedRun`], and asserts exact column-by-column equality.
    fn write_and_round_trip(
        batch: &RecordBatch,
        options: VortexWriterOptions<'_>,
        tenant: DataTenantId,
    ) -> (VortexFile, VortexSeal) {
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            FIXTURE_OBJECT,
            options,
        )
        .expect("writer opens");
        writer.write(batch).expect("batch writes");
        let (_, seal, bytes) = writer.finish(tenant, None).expect("writer seals");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("roundtrip.vortex");
        std::fs::write(&path, &bytes).expect("write temp file");
        let run = SealedRun::open(&path, tenant).expect("open sealed run");
        assert_eq!(run.seal().identity(), seal.identity());
        let decoded: Vec<RecordBatch> = run
            .into_batches(None, 4_096)
            .expect("plan scan")
            .collect::<Result<Vec<_>, _>>()
            .expect("decode batches");
        let combined = arrow::compute::concat_batches(batch.schema_ref(), &decoded)
            .expect("concat decoded batches");
        assert_eq!(combined.num_rows(), batch.num_rows());
        assert_eq!(combined.num_columns(), batch.num_columns());
        for col in 0..batch.num_columns() {
            assert_eq!(
                combined.column(col).as_ref(),
                batch.column(col).as_ref(),
                "column {} round-trip mismatch",
                batch.schema().field(col).name()
            );
        }

        let file = open(bytes);
        let read_seal = VortexSeal::read(&file, tenant).expect("read seal");
        (file, read_seal)
    }

    #[test]
    fn default_writer_does_not_zstd_short_strings_or_binary() {
        let tenant = DataTenantId::new_v7();
        let batch = mixed_telemetry_batch(3_000);
        let bytes = write_sealed(&batch, &["trace_label"], tenant);
        let file = open(bytes);

        let short_str = inspect_column_encodings(&file, "short_str");
        let trace_id = inspect_column_encodings(&file, "trace_id");
        assert!(
            !short_str.has_zstd,
            "short strings must not use Zstd under default balanced preset"
        );
        assert!(
            !trace_id.has_zstd,
            "FixedSizeBinary must not use Zstd under default balanced preset"
        );
    }

    #[test]
    fn balanced_selective_zstd_exempts_keys_blooms_short_strings_binary_and_time() {
        let tenant = DataTenantId::new_v7();
        let batch = mixed_telemetry_batch(3_000);
        let sort_keys = vec!["url".to_owned()];
        let bloom_columns = vec!["trace_label".to_owned()];
        let (file, seal) = write_and_round_trip(
            &batch,
            VortexWriterOptions {
                time_column: Some("event_time"),
                sort_keys: &sort_keys,
                bloom_columns: &bloom_columns,
                row_block_size: None,
                compression_preset: Some(VortexCompressionPreset::Balanced),
                ..Default::default()
            },
            tenant,
        );

        assert_eq!(
            seal.identity().compression_preset,
            Some(VortexCompressionPreset::Balanced)
        );

        let payload = inspect_column_encodings(&file, "payload");
        assert!(
            payload.has_zstd,
            "long non-key UTF-8 payload (>= 256 B) must use vortex.zstd under balanced"
        );
        assert!(
            payload.max_zstd_frame_values > 0 && payload.max_zstd_frame_values <= 2_048,
            "balanced Zstd frames must stay <= 2048 values, got {}",
            payload.max_zstd_frame_values
        );

        for exempt_col in [
            "url",
            "trace_label",
            "short_str",
            "referer",
            "trace_id",
            "status_code",
            "event_time",
        ] {
            let summary = inspect_column_encodings(&file, exempt_col);
            assert!(
                !summary.has_zstd,
                "column {exempt_col} must not use Zstd under balanced preset"
            );
        }
        let referer = inspect_column_encodings(&file, "referer");
        assert!(
            referer.has_onpair,
            "analytical ~140 B referer strings (< 256 B threshold) must stay on OnPair"
        );

        let event_time = inspect_column_encodings(&file, "event_time");
        assert!(
            !event_time.has_dict_layout(),
            "time_column must skip dictionary probing"
        );
    }

    #[test]
    fn native_preset_emits_zero_zstd_and_records_seal_preset() {
        let tenant = DataTenantId::new_v7();
        let batch = mixed_telemetry_batch(3_000);
        let sort_keys = vec!["url".to_owned()];
        let bloom_columns = vec!["trace_label".to_owned()];
        let (file, seal) = write_and_round_trip(
            &batch,
            VortexWriterOptions {
                time_column: Some("event_time"),
                sort_keys: &sort_keys,
                bloom_columns: &bloom_columns,
                row_block_size: None,
                compression_preset: Some(VortexCompressionPreset::Native),
                ..Default::default()
            },
            tenant,
        );

        assert_eq!(
            seal.identity().compression_preset,
            Some(VortexCompressionPreset::Native)
        );
        for field in batch.schema().fields() {
            let summary = inspect_column_encodings(&file, field.name());
            assert!(
                !summary.has_zstd,
                "native preset must emit zero vortex.zstd (column {})",
                field.name()
            );
        }
        let event_time = inspect_column_encodings(&file, "event_time");
        assert!(
            !event_time.has_dict_layout(),
            "time_column must skip dictionary probing under native preset"
        );
    }

    #[test]
    fn compact_preset_round_trips_and_records_seal_preset() {
        let tenant = DataTenantId::new_v7();
        let batch = mixed_telemetry_batch(3_000);
        let bloom_columns = vec!["trace_label".to_owned()];
        let (file, seal) = write_and_round_trip(
            &batch,
            VortexWriterOptions {
                time_column: Some("event_time"),
                sort_keys: &[],
                bloom_columns: &bloom_columns,
                row_block_size: None,
                compression_preset: Some(VortexCompressionPreset::Compact),
                ..Default::default()
            },
            tenant,
        );

        assert_eq!(
            seal.identity().compression_preset,
            Some(VortexCompressionPreset::Compact)
        );
        let payload = inspect_column_encodings(&file, "payload");
        assert!(
            payload.has_zstd,
            "compact preset compresses strings with Zstd"
        );
    }

    #[test]
    fn preset_parsing_and_int_dict_scheme_resolution() {
        assert_eq!(
            VortexCompressionPreset::parse("balanced"),
            Some(VortexCompressionPreset::Balanced)
        );
        assert_eq!(
            VortexCompressionPreset::parse(" NATIVE "),
            Some(VortexCompressionPreset::Native)
        );
        assert_eq!(
            VortexCompressionPreset::parse("Compact"),
            Some(VortexCompressionPreset::Compact)
        );
        assert_eq!(VortexCompressionPreset::parse("invalid"), None);
        assert_eq!(VortexCompressionPreset::Balanced.as_str(), "balanced");
        assert_eq!(VortexCompressionPreset::Native.as_str(), "native");
        assert_eq!(VortexCompressionPreset::Compact.as_str(), "compact");

        let runtime = CurrentThreadRuntime::new();
        let session = bifrost_session(runtime.handle());
        assert!(
            int_dict_scheme_id(&session).is_some(),
            "session must expose vortex.int.dict for balanced data-compressor exclusion"
        );
    }

    #[test]
    fn time_column_overlapping_sort_keys_does_not_conflict() {
        let batch = mixed_telemetry_batch(64);
        let sort_keys = vec![
            "ts".to_owned(),
            "short_str".to_owned(),
            "short_str".to_owned(),
        ];
        let (_file, _seal) = write_and_round_trip(
            &batch,
            VortexWriterOptions {
                time_column: Some("ts"),
                sort_keys: &sort_keys,
                bloom_columns: &[],
                row_block_size: Some(32),
                compression_preset: None,
                ..Default::default()
            },
            DataTenantId::new_v7(),
        );
    }

    #[test]
    fn high_cardinality_url_dict_coalesces_and_preserves_lightweight_values() {
        let tenant = DataTenantId::new_v7();
        let rows = 16_384;
        // 3,500 distinct ~100-byte URLs (~406 KiB uncompressed dictionary bytes)
        // exceed the old 256 KiB dictionary budget and fit inside the 2 MiB
        // budget, so they coalesce into a single DictLayout while keeping
        // OnPair/FSST values (never Zstd) under Balanced.
        let url_distinct = 3_500;
        let schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, false),
            Field::new("region", DataType::Utf8, false),
            Field::new("payload", DataType::Utf8, true),
        ]));
        let url = StringArray::from(
            (0..rows)
                .map(|i| {
                    let id = i % url_distinct;
                    format!(
                        "https://news.example.org/articles/section-{:02}/topic-{:03}/story-{:05}?utm_source=feed&ref=home",
                        id % 25,
                        id % 250,
                        id
                    )
                })
                .collect::<Vec<_>>(),
        );
        let region = StringArray::from(
            (0..rows)
                .map(|i| format!("region-{:02}", i % 64))
                .collect::<Vec<_>>(),
        );
        let payload = StringArray::from(
            (0..rows)
                .map(|i| {
                    Some(format!(
                        "{{\"event_id\":{i},\"service\":\"wyrd-verifier\",\"stage\":\"evaluate\",\"shard\":{shard:04},\"message\":\"unique diagnostic payload for non-dictionary fallback zstd coverage shard {shard:04} with detailed structured diagnostic trace context\",\"diagnostics\":\"verifier=contract-v4 policy=strict-assurance tenant_scope=prod-us-east-1-cluster-alpha prompt_hash=sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 artifact_lineage=model-v3.2.1/eval-suite-2026-12/case-{i:08} remediation=inspect-evidence-thread-and-replay-with-pinned-seed-extra-context-padding\"}}",
                        shard = i % 64,
                    ))
                })
                .collect::<Vec<_>>(),
        );
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(url), Arc::new(region), Arc::new(payload)],
        )
        .expect("url coalescing batch");

        let (file, _seal) = write_and_round_trip(
            &batch,
            VortexWriterOptions {
                time_column: None,
                sort_keys: &[],
                bloom_columns: &[],
                row_block_size: None,
                compression_preset: Some(VortexCompressionPreset::Balanced),
                ..Default::default()
            },
            tenant,
        );

        let url_summary = inspect_column_encodings(&file, "url");
        assert!(
            url_summary.has_dict_layout(),
            "repeating URLs must stay dictionary-encoded"
        );
        assert_eq!(
            url_summary.dict_layout_count, 1,
            "3,500 distinct ~100B URLs (~406 KiB) must coalesce into a single 2 MiB dictionary"
        );
        assert!(
            !url_summary.has_zstd,
            "dictionary-encoded URL values must stay on lightweight OnPair/FSST rather than Zstd"
        );
        assert!(
            url_summary.has_onpair || url_summary.has_fsst,
            "dictionary-encoded URL values must use OnPair or FSST compressed string encoding"
        );

        let region_summary = inspect_column_encodings(&file, "region");
        assert!(
            region_summary.has_dict_layout(),
            "low-cardinality region strings must stay dictionary-encoded"
        );
        assert_eq!(
            region_summary.dict_layout_count, 1,
            "low-cardinality region strings must remain a single file-wide dictionary"
        );
        assert!(
            !region_summary.has_zstd,
            "low-cardinality region strings must not use Zstd"
        );

        let payload_summary = inspect_column_encodings(&file, "payload");
        assert!(
            !payload_summary.has_dict_layout(),
            "unique long JSON payload must fall back out of dictionary encoding"
        );
        assert!(
            payload_summary.has_zstd,
            "unique long JSON payload fallback must still use selective Zstd under balanced"
        );
        assert!(
            payload_summary.max_zstd_frame_values > 0
                && payload_summary.max_zstd_frame_values <= 2_048,
            "balanced Zstd frames must stay <= 2048 values, got {}",
            payload_summary.max_zstd_frame_values
        );
    }

    /// Collects every [`vortex_onpair::OnPairArray`] stored under top-level
    /// `column` in `file` (including inside `Dict` value segments and raw
    /// fallback segments, excluding zone-map statistics segments).
    pub(crate) fn collect_column_onpair_arrays(
        run: &SealedRun,
        column: &str,
    ) -> Vec<vortex_onpair::OnPairArray> {
        use vortex::array::serde::SerializedArray;
        use vortex::layout::layouts::flat::Flat;
        use vortex::layout::layouts::zoned::Zoned;
        use vortex_onpair::OnPair;

        fn walk_array(array: &vortex::array::ArrayRef, out: &mut Vec<vortex_onpair::OnPairArray>) {
            if let Some(onpair) = array.as_opt::<OnPair>() {
                out.push(onpair.into_owned());
            }
            for child in array.children() {
                walk_array(&child, out);
            }
        }

        fn walk_layout(
            layout: &vortex::layout::LayoutRef,
            file: &VortexFile,
            runtime: &CurrentThreadRuntime,
            out: &mut Vec<vortex_onpair::OnPairArray>,
        ) {
            // Skip Zoned's stats child (child 1) so we inspect only data/dict segments.
            if layout.as_opt::<Zoned>().is_some() {
                let data_child = layout.children().expect("zoned children").remove(0);
                walk_layout(&data_child, file, runtime, out);
                return;
            }
            if let Some(flat) = layout.as_opt::<Flat>() {
                let segment = runtime
                    .block_on(file.segment_source().request(flat.segment_id()))
                    .expect("flat segment");
                let parts = if let Some(array_tree) = flat.array_tree().cloned() {
                    SerializedArray::from_flatbuffer_and_segment(array_tree, segment)
                        .expect("flat parts from tree")
                } else {
                    SerializedArray::try_from(segment).expect("flat parts from segment")
                };
                let array = parts
                    .decode(
                        flat.dtype(),
                        usize::try_from(flat.row_count()).expect("row count"),
                        flat.array_ctx(),
                        file.session(),
                    )
                    .expect("decode flat array");
                walk_array(&array, out);
                return;
            }
            for child in layout.children().expect("layout children") {
                walk_layout(&child, file, runtime, out);
            }
        }

        let file = &run.file;
        let footer = file.footer();
        let index = footer
            .dtype()
            .as_struct_fields_opt()
            .and_then(|fields| fields.find(column))
            .expect("column present in footer");
        let column_layout = footer
            .layout()
            .children()
            .expect("root children")
            .get(index)
            .cloned()
            .expect("column layout");

        let mut out = Vec::new();
        walk_layout(&column_layout, file, &run.runtime, &mut out);
        out
    }

    /// Verifies that column-parallel [`BifrostVortexWriter`] output preserves
    /// exact schema, rows, and null bitmaps across wide mixed-type batches and
    /// compresses emitted `OnPair` child arrays through BtrBlocks.
    ///
    /// # Panics
    ///
    /// Panics if writing, sealing, reopening, decoding, or any schema, row,
    /// null, or `OnPair` child-compression assertion fails.
    #[test]
    fn column_parallel_writer_preserves_exact_schema_rows_and_nulls() {
        use arrow::array::{BooleanArray, Float64Array, Int64Array, StringArray};

        let tenant = DataTenantId::new_v7();
        let mut fields = Vec::new();
        for idx in 0..8 {
            fields.push(Field::new(format!("i64_{idx}"), DataType::Int64, true));
        }
        for idx in 0..4 {
            fields.push(Field::new(format!("f64_{idx}"), DataType::Float64, true));
        }
        for idx in 0..4 {
            fields.push(Field::new(format!("flag_{idx}"), DataType::Boolean, true));
        }
        fields.push(Field::new("low_card_str", DataType::Utf8, true));
        fields.push(Field::new("url_col", DataType::Utf8, true));
        let schema = Arc::new(Schema::new(fields));

        let total_rows = 2_048_usize;
        let build_batch = |start: usize, len: usize| -> RecordBatch {
            let mut cols: Vec<ArrowArrayRef> = Vec::with_capacity(schema.fields().len());
            for c in 0..8 {
                let values: Vec<Option<i64>> = (start..start + len)
                    .map(|r| {
                        if (r + c) % 11 == 0 {
                            None
                        } else {
                            let r_i64 = i64::try_from(r).expect("row index fits i64");
                            let c_i64 = i64::try_from(c).expect("col index fits i64");
                            Some((r_i64 * 31) ^ (c_i64 * 17))
                        }
                    })
                    .collect();
                cols.push(Arc::new(Int64Array::from(values)));
            }
            for c in 0..4 {
                let values: Vec<Option<f64>> = (start..start + len)
                    .map(|r| {
                        if (r + c) % 13 == 0 {
                            None
                        } else {
                            Some((r as f64) * 0.25 + (c as f64))
                        }
                    })
                    .collect();
                cols.push(Arc::new(Float64Array::from(values)));
            }
            for c in 0..4 {
                let values: Vec<Option<bool>> = (start..start + len)
                    .map(|r| {
                        if (r + c) % 7 == 0 {
                            None
                        } else {
                            Some((r + c) % 2 == 0)
                        }
                    })
                    .collect();
                cols.push(Arc::new(BooleanArray::from(values)));
            }
            let low_card: Vec<Option<&str>> = (start..start + len)
                .map(|r| match r % 5 {
                    0 => None,
                    1 => Some("us-east-1"),
                    2 => Some("eu-west-1"),
                    3 => Some("ap-south-1"),
                    _ => Some("us-west-2"),
                })
                .collect();
            cols.push(Arc::new(StringArray::from(low_card)));

            let urls: Vec<Option<String>> = (start..start + len)
                .map(|r| {
                    if r % 19 == 0 {
                        None
                    } else {
                        Some(format!(
                            "https://analytics.wyrd.internal/v1/tenants/tenant-{:02}/runs/run-{r:06}/spans?region=us-east-1&mode=verify",
                            r % 16
                        ))
                    }
                })
                .collect();
            cols.push(Arc::new(StringArray::from(urls)));

            RecordBatch::try_new(Arc::clone(&schema), cols).expect("valid batch")
        };

        let batches = vec![
            build_batch(0, 700),
            build_batch(700, 648),
            build_batch(1_348, 700),
        ];
        let expected =
            arrow::compute::concat_batches(&schema, &batches).expect("concat expected batches");
        assert_eq!(expected.num_rows(), total_rows);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("parallel_wide.vortex");
        let file = std::fs::File::create(&path).expect("create file");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            file,
            &schema,
            FIXTURE_OBJECT,
            VortexWriterOptions {
                time_column: Some("i64_0"),
                compression_preset: Some(VortexCompressionPreset::Balanced),
                row_block_size: Some(BULK_ROW_BLOCK_SIZE),
                parallel_encode: true,
                ..Default::default()
            },
        )
        .expect("open parallel writer");
        for batch in &batches {
            writer.write(batch).expect("write batch");
        }
        writer.finish(tenant, None).expect("finish parallel writer");

        let run = SealedRun::open(&path, tenant).expect("open written file");
        assert_eq!(run.seal().schema().fields(), schema.fields());

        // Any OnPair arrays emitted by BtrBlocks must have compressed children
        // (never raw uncompressed bypass children).
        let onpair_arrays = collect_column_onpair_arrays(&run, "url_col");
        for onpair in &onpair_arrays {
            let children = onpair.as_ref().children();
            assert!(
                children
                    .iter()
                    .any(|child| child.encoding_id().as_ref() != "vortex.primitive"),
                "OnPair array emitted via BtrBlocks must compress child arrays, got {:?}",
                children
                    .iter()
                    .map(|c| c.encoding_id().to_string())
                    .collect::<Vec<_>>()
            );
        }

        let decoded: Vec<RecordBatch> = run
            .into_batches(None, 512)
            .expect("plan batches")
            .collect::<Result<Vec<_>, _>>()
            .expect("decode batches");
        let actual = arrow::compute::concat_batches(&schema, &decoded).expect("concat decoded");
        assert_eq!(actual.num_rows(), expected.num_rows());
        assert_eq!(actual.num_columns(), expected.num_columns());
        for col_idx in 0..expected.num_columns() {
            assert_eq!(
                actual.column(col_idx).as_ref(),
                expected.column(col_idx).as_ref(),
                "column {} ({}) must match bit-for-bit",
                col_idx,
                schema.field(col_idx).name()
            );
        }
    }

    /// Counts `vortex.dict` layouts under `column` (ignoring `Zoned` stats children).
    ///
    /// # Panics
    ///
    /// Panics if the root layout is not a struct layout, if `column` is missing,
    /// or if reading layout children fails.
    fn count_column_dict_layouts(file: &VortexFile, column: &str) -> usize {
        use vortex::layout::layouts::zoned::Zoned;

        /// Recursively counts `vortex.dict` nodes beneath `layout`, descending
        /// only into the data child of `Zoned` wrappers.
        ///
        /// # Panics
        ///
        /// Panics if `layout.children()` returns an error.
        fn walk(layout: &vortex::layout::LayoutRef) -> usize {
            if layout.as_opt::<Zoned>().is_some() {
                let data_child = layout.children().expect("zoned children").remove(0);
                return walk(&data_child);
            }
            let self_count = usize::from(layout.encoding_id().as_ref() == "vortex.dict");
            let child_count: usize = layout
                .children()
                .expect("layout children")
                .iter()
                .map(walk)
                .sum();
            self_count + child_count
        }

        let footer = file.footer();
        let index = footer
            .dtype()
            .as_struct_fields_opt()
            .and_then(|fields| fields.find(column))
            .expect("column present in footer");
        let column_layout = footer
            .layout()
            .children()
            .expect("root children")
            .get(index)
            .cloned()
            .expect("column layout");
        walk(&column_layout)
    }

    /// Verifies that [`SharedOnPairParsers`] applies the shared `OnPair` parser
    /// across multiple chunks and multiple output files for `Dict(OnPair)`
    /// columns, prevents `DictStrategy` probe false-aborts on high-cardinality
    /// realistic URL data, and embeds byte-identical `(dict_bytes, dict_offsets)`
    /// token tables while keeping the `8 MiB` dictionary cap and lossless
    /// round-trip decoding.
    ///
    /// # Panics
    ///
    /// Panics if writing, reopening, inspecting `Dict` layouts or `OnPair`
    /// dictionary buffers, or round-trip decoding fails.
    #[test]
    fn shared_onpair_parsers_identical_fingerprint_and_no_dict_probe_abort() {
        use vortex::array::VortexSessionExecute as _;
        use vortex_onpair::OnPairArraySlotsExt as _;

        assert_eq!(VORTEX_DICT_MAX_BYTES, 2 << 20);

        let tenant = DataTenantId::new_v7();
        let shared = Arc::new(SharedOnPairParsers::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("title", DataType::Utf8, true),
            Field::new("repeated_url", DataType::Utf8, true),
            Field::new("unique_url", DataType::Utf8, true),
        ]));

        let shared_title_a = "Verification Report: Production Checkout Model Drift & Latency Analysis (Shard Alpha-01)";
        let shared_title_b =
            "Verification Report: Production Search Reranker Contract Assurance (Shard Beta-07)";
        let shared_short = "svc-ok";

        let rows_per_batch = 2_048;
        let build_batch = |file_tag: &str, seed_offset: usize| -> RecordBatch {
            let mut titles: Vec<Option<String>> = Vec::with_capacity(rows_per_batch);
            let mut repeated_urls: Vec<Option<String>> = Vec::with_capacity(rows_per_batch);
            let mut unique_urls: Vec<Option<String>> = Vec::with_capacity(rows_per_batch);
            for i in 0..rows_per_batch {
                let title = match i % 128 {
                    0 => Some(shared_title_a.to_owned()),
                    1 => Some(shared_title_b.to_owned()),
                    2 => Some(shared_short.to_owned()),
                    3 => Some(String::new()),
                    4 => None,
                    k => Some(format!(
                        "Verification Report: Service Cluster {:02} ({file_tag}) Daily Assurance Digest Entry #{k:04} (region=us-east-1, tier=prod)",
                        k % 12
                    )),
                };
                titles.push(title);

                // High-cardinality realistic URLs (~512 distinct across 4,096 rows per file,
                // ~8x repetition) that previously triggered DictStrategy probe false-aborts
                // when probe_compressor did not share OnPair's token table overhead.
                let url_bucket = i % 512;
                repeated_urls.push(Some(format!(
                    "https://shop.wyrd-bench.example/catalog/category-{:02}/product-{url_bucket:04}/details?utm_source=organic&region=us-east-1&variant={:02}",
                    url_bucket % 24,
                    url_bucket % 8,
                )));

                let id = i + seed_offset;
                unique_urls.push(Some(format!(
                    "https://analytics.wyrd.internal/v1/tenants/tenant-{:02}/runs/run-{:04}/spans/{file_tag}-span-{id:06}?region=us-east-1&env=prod",
                    id % 16,
                    id % 256,
                )));
            }
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(StringArray::from(titles)),
                    Arc::new(StringArray::from(repeated_urls)),
                    Arc::new(StringArray::from(unique_urls)),
                ],
            )
            .expect("shared onpair test batch")
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let write_file = |name: &str, batches: &[RecordBatch]| -> std::path::PathBuf {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).expect("create file");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                file,
                &schema,
                FIXTURE_OBJECT,
                VortexWriterOptions {
                    compression_preset: Some(VortexCompressionPreset::Balanced),
                    row_block_size: Some(2_048),
                    parallel_encode: true,
                    shared_onpair_parsers: Some(Arc::clone(&shared)),
                    ..Default::default()
                },
            )
            .expect("open shared onpair writer");
            for batch in batches {
                writer.write(batch).expect("write batch");
            }
            writer.finish(tenant, None).expect("finish writer");
            path
        };

        let file_a_batches = vec![build_batch("file-a-0", 0), build_batch("file-a-1", 10_000)];
        let file_b_batches = vec![
            build_batch("file-b-0", 100_000),
            build_batch("file-b-1", 200_000),
        ];

        let path_a = write_file("shared_a.vortex", &file_a_batches);
        let path_b = write_file("shared_b.vortex", &file_b_batches);

        assert!(
            shared.get("title").is_some(),
            "Dict(OnPair) column 'title' must register a shared parser"
        );
        assert!(
            shared.get("repeated_url").is_some(),
            "Dict(OnPair) column 'repeated_url' must register a shared parser"
        );

        let run_a = SealedRun::open(&path_a, tenant).expect("open file A");
        let run_b = SealedRun::open(&path_b, tenant).expect("open file B");

        for col in ["title", "repeated_url"] {
            assert!(
                count_column_dict_layouts(&run_a.file, col) > 0
                    && count_column_dict_layouts(&run_b.file, col) > 0,
                "DictStrategy must NOT abort Dict on '{col}' (a={}, b={})",
                count_column_dict_layouts(&run_a.file, col),
                count_column_dict_layouts(&run_b.file, col),
            );
        }

        let extract_dict_table = |arr: &vortex_onpair::OnPairArray| -> (Vec<u8>, Vec<u64>) {
            let mut ctx = PROCESS.create_execution_ctx();
            let dict_bytes = arr.dict_bytes().as_slice().to_vec();
            let offsets_prim = arr
                .dict_offsets()
                .clone()
                .execute::<vortex::array::arrays::PrimitiveArray>(&mut ctx)
                .expect("execute dict offsets");
            let dict_offsets: Vec<u64> = match offsets_prim.ptype() {
                vortex::dtype::PType::U8 => offsets_prim
                    .as_slice::<u8>()
                    .iter()
                    .map(|&v| u64::from(v))
                    .collect(),
                vortex::dtype::PType::U16 => offsets_prim
                    .as_slice::<u16>()
                    .iter()
                    .map(|&v| u64::from(v))
                    .collect(),
                vortex::dtype::PType::U32 => offsets_prim
                    .as_slice::<u32>()
                    .iter()
                    .map(|&v| u64::from(v))
                    .collect(),
                vortex::dtype::PType::U64 => offsets_prim.as_slice::<u64>().to_vec(),
                other => panic!("unexpected dict_offsets ptype: {other:?}"),
            };
            (dict_bytes, dict_offsets)
        };

        for col in ["title", "repeated_url"] {
            let onpair_a = collect_column_onpair_arrays(&run_a, col);
            let onpair_b = collect_column_onpair_arrays(&run_b, col);
            assert!(
                !onpair_a.is_empty() && !onpair_b.is_empty(),
                "both files must emit Dict(OnPair) arrays for '{col}' (a={}, b={})",
                onpair_a.len(),
                onpair_b.len()
            );

            let expected_table = extract_dict_table(&onpair_a[0]);
            for arr in onpair_a.iter().chain(onpair_b.iter()) {
                assert_eq!(
                    extract_dict_table(arr),
                    expected_table,
                    "every Dict(OnPair) chunk for '{col}' across files must share byte-identical (dict_bytes, dict_offsets)"
                );
            }
        }

        for (run, expected_batches) in [(run_a, &file_a_batches), (run_b, &file_b_batches)] {
            let expected =
                arrow::compute::concat_batches(&schema, expected_batches).expect("concat expected");
            let decoded: Vec<RecordBatch> = run
                .into_batches(None, 512)
                .expect("plan batches")
                .collect::<Result<Vec<_>, _>>()
                .expect("decode batches");
            let actual = arrow::compute::concat_batches(&schema, &decoded).expect("concat decoded");
            assert_eq!(actual.num_rows(), expected.num_rows());
            for col_idx in 0..expected.num_columns() {
                assert_eq!(
                    actual.column(col_idx).as_ref(),
                    expected.column(col_idx).as_ref(),
                    "column {col_idx} must round-trip losslessly"
                );
            }
        }
    }

    /// Verifies that [`SharedOnPairParsers::train_from_batches`] stratifies
    /// training bytes across all batches in a skewed multi-domain sequence so
    /// later domains compress significantly smaller than training solely on
    /// `batches[0]`.
    ///
    /// # Panics
    ///
    /// Panics if constructing batches, training parsers, or compressing with
    /// `OnPair` fails.
    #[test]
    fn shared_onpair_parsers_train_from_batches_stratifies_across_batches() {
        use vortex::array::VortexSessionExecute as _;

        let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
        let domain_templates = [
            "https://checkout-alpha.retail-west.example.com/api/v1/carts/session-token/items/sku",
            "https://search-bravo.discovery-eu.example.org/query/autocomplete/ranking/shard-north",
            "https://billing-charlie.finance-us.example.net/ledger/invoices/reconcile/period-q4",
            "https://media-delta.cdn-edge.example.io/assets/thumbnails/webp/resolution-1080p",
            "https://auth-echo.identity-core.example.dev/oauth2/authorize/callback/pkce-verifier",
            "https://metrics-foxtrot.observability.example.co/prometheus/remote-write/series-ingest",
            "https://dispatch-golf.logistics-hub.example.biz/shipments/manifest/warehouse-zone-9",
            "https://telemetry-hotel.collector-ap.example.app/v9/traces/spans/exporter-grpc-batch",
        ];

        // Each batch carries ~350 KiB of strings (> SHARED_ONPAIR_TRAINING_BYTES)
        // so single-batch training on batch 0 exhausts its 256 KiB budget
        // before ever seeing domain 7.
        let rows_per_batch = 3_500;
        let batches: Vec<RecordBatch> = domain_templates
            .iter()
            .enumerate()
            .map(|(domain_idx, prefix)| {
                let urls: Vec<Option<String>> = (0..rows_per_batch)
                    .map(|row| {
                        Some(format!(
                            "{prefix}/bucket-{:02}/record-{row:05}?tenant=dom{domain_idx}&mode=prod",
                            row % 64
                        ))
                    })
                    .collect();
                RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(urls))])
                    .expect("valid skewed URL batch")
            })
            .collect();

        let single_shared = SharedOnPairParsers::new();
        single_shared.train_from_batch(&batches[0]);
        let single_parser = single_shared
            .get("url")
            .expect("single-batch parser must be trained");

        let stratified_shared = SharedOnPairParsers::new();
        stratified_shared.train_from_batches(&batches);
        let stratified_parser = stratified_shared
            .get("url")
            .expect("stratified parser must be trained");

        // Build a VarBinViewArray from batch 7 and compare compressed sizes.
        let batch7_col = batches[7]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url column is Utf8");
        let vbv7 = VarBinViewArray::from_iter_nullable_str(batch7_col.iter());
        let mut ctx = PROCESS.create_execution_ctx();
        let single_compressed =
            vortex_onpair::onpair_compress_with_parser(&vbv7, &single_parser, &mut ctx)
                .expect("compress batch 7 with single-batch parser");
        let stratified_compressed =
            vortex_onpair::onpair_compress_with_parser(&vbv7, &stratified_parser, &mut ctx)
                .expect("compress batch 7 with stratified parser");

        let single_bytes = single_compressed.into_array().nbytes();
        let stratified_bytes = stratified_compressed.into_array().nbytes();
        assert!(
            stratified_bytes * 100 < single_bytes * 85,
            "stratified train_from_batches must compress batch 7 at least 15% smaller than train_from_batch(&batches[0]): stratified={stratified_bytes}B vs single={single_bytes}B"
        );
    }

    /// Verifies that [`SharedOnPairParsers::train_from_batches`] handles both:
    /// 1. An oversized (`300 KiB > SHARED_ONPAIR_TRAINING_BYTES`) leading
    ///    string in batch 0 without starving later batches.
    /// 2. Severe within-batch skew (leading half domain A > 256 KiB, trailing
    ///    half domain B) by striding across rows within each batch.
    ///
    /// # Panics
    ///
    /// Panics if constructing batches, training parsers, or compressing with
    /// `OnPair` fails.
    #[test]
    fn shared_onpair_parsers_train_from_batches_handles_within_batch_skew_and_oversized_leading_string()
     {
        use vortex::array::VortexSessionExecute as _;

        let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
        let mut ctx = PROCESS.create_execution_ctx();

        // 1. Oversized 300 KiB leading string in batch 0 must be clamped to
        // batch 0's quota so batch 7's URL domain is still sampled.
        let giant_urls: Vec<Option<String>> = vec![
            Some("Z".repeat(300 * 1024)),
            Some("https://legacy-blob.example.com/static".to_owned()),
        ];
        let batch0 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(giant_urls))],
        )
        .expect("giant leading batch");

        let domain_templates = [
            "https://search-bravo.discovery-eu.example.org/query/autocomplete/ranking/shard-north",
            "https://billing-charlie.finance-us.example.net/ledger/invoices/reconcile/period-q4",
            "https://media-delta.cdn-edge.example.io/assets/thumbnails/webp/resolution-1080p",
            "https://auth-echo.identity-core.example.dev/oauth2/authorize/callback/pkce-verifier",
            "https://metrics-foxtrot.observability.example.co/prometheus/remote-write/series-ingest",
            "https://dispatch-golf.logistics-hub.example.biz/shipments/manifest/warehouse-zone-9",
            "https://telemetry-hotel.collector-ap.example.app/v9/traces/spans/exporter-grpc-batch",
        ];
        let mut batches = vec![batch0];
        for (idx, prefix) in domain_templates.iter().enumerate() {
            let urls: Vec<Option<String>> = (0..1_024)
                .map(|row| {
                    Some(format!(
                        "{prefix}/bucket-{:02}/record-{row:05}?tenant=dom{idx}&mode=prod",
                        row % 32
                    ))
                })
                .collect();
            batches.push(
                RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(urls))])
                    .expect("domain batch"),
            );
        }

        let single_giant = SharedOnPairParsers::new();
        single_giant.train_from_batch(&batches[0]);
        let single_giant_parser = single_giant.get("url").expect("single giant parser");

        let stratified_giant = SharedOnPairParsers::new();
        stratified_giant.train_from_batches(&batches);
        let stratified_giant_parser = stratified_giant
            .get("url")
            .expect("stratified giant parser");

        let batch7_col = batches[7]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url column is Utf8");
        let vbv7 = VarBinViewArray::from_iter_nullable_str(batch7_col.iter());
        let single_giant_bytes =
            vortex_onpair::onpair_compress_with_parser(&vbv7, &single_giant_parser, &mut ctx)
                .expect("compress batch 7 with giant-only parser")
                .into_array()
                .nbytes();
        let stratified_giant_bytes =
            vortex_onpair::onpair_compress_with_parser(&vbv7, &stratified_giant_parser, &mut ctx)
                .expect("compress batch 7 with stratified parser")
                .into_array()
                .nbytes();
        assert!(
            stratified_giant_bytes * 100 < single_giant_bytes * 75,
            "300 KiB leading string must not starve batch 7: stratified={stratified_giant_bytes}B vs single={single_giant_bytes}B"
        );

        // 2. Within-batch skew: 4,096 rows (~400 KiB) of domain A followed by
        // 4,096 rows (~400 KiB) of domain B in one batch. Strided sampling
        // must see domain B and beat prefix-only training on the tail half.
        let half = 4_096;
        let mut skewed_urls: Vec<Option<String>> = Vec::with_capacity(half * 2);
        for row in 0..half {
            skewed_urls.push(Some(format!(
                "https://checkout-alpha.retail-west.example.com/api/v1/carts/session-token/item-{row:05}?zone=usw2"
            )));
        }
        for row in 0..half {
            skewed_urls.push(Some(format!(
                "https://telemetry-hotel.collector-ap.example.app/v9/traces/spans/exporter-grpc/span-{row:05}?region=apse2"
            )));
        }
        let skewed_batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(skewed_urls))],
        )
        .expect("skewed batch");
        let prefix_only_batch = skewed_batch.slice(0, half);
        let tail_batch = skewed_batch.slice(half, half);

        let prefix_only = SharedOnPairParsers::new();
        prefix_only.train_from_batch(&prefix_only_batch);
        let prefix_parser = prefix_only.get("url").expect("prefix parser");

        let strided_single = SharedOnPairParsers::new();
        strided_single.train_from_batches(std::slice::from_ref(&skewed_batch));
        let strided_parser = strided_single.get("url").expect("strided parser");

        let tail_col = tail_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("tail url column is Utf8");
        let tail_vbv = VarBinViewArray::from_iter_nullable_str(tail_col.iter());
        let prefix_tail_bytes =
            vortex_onpair::onpair_compress_with_parser(&tail_vbv, &prefix_parser, &mut ctx)
                .expect("compress tail with prefix parser")
                .into_array()
                .nbytes();
        let strided_tail_bytes =
            vortex_onpair::onpair_compress_with_parser(&tail_vbv, &strided_parser, &mut ctx)
                .expect("compress tail with strided parser")
                .into_array()
                .nbytes();
        assert!(
            strided_tail_bytes * 100 < prefix_tail_bytes * 85,
            "strided within-batch sampling must compress tail half >=15% smaller than prefix-only: strided={strided_tail_bytes}B vs prefix={prefix_tail_bytes}B"
        );
    }

    #[test]
    fn shared_encode_worker_count_honors_effective_cpu_without_arbitrary_cap() {
        // Explicit effective_cpu takes precedence over env vars and host
        // parallelism without any arbitrary upper cap.
        assert_eq!(
            resolve_encode_worker_count_from(Some(16), Some("8"), Some("4"), 32),
            16
        );
        assert_eq!(
            resolve_encode_worker_count_from(Some(32), Some("16"), Some("16"), 32),
            32
        );
        assert_eq!(
            resolve_encode_worker_count_from(Some(64), None, None, 32),
            64
        );
        assert_eq!(
            resolve_encode_worker_count_from(Some(128), None, None, 32),
            128
        );
        assert_eq!(
            resolve_encode_worker_count_from(Some(0), Some("16"), Some("16"), 32),
            1
        );

        // When explicit is None, falls back to WYRD_BIFROST_EFFECTIVE_CPU,
        // then WYRD_CPU_LIMIT, then available_parallelism.
        assert_eq!(
            resolve_encode_worker_count_from(None, Some("16"), Some("32"), 64),
            16
        );
        assert_eq!(
            resolve_encode_worker_count_from(None, None, Some("16"), 32),
            16
        );
        assert_eq!(
            resolve_encode_worker_count_from(None, Some("0"), Some("24"), 32),
            24
        );
        assert_eq!(
            resolve_encode_worker_count_from(None, Some("invalid"), Some("48"), 32),
            48
        );
        assert_eq!(resolve_encode_worker_count_from(None, None, None, 32), 32);
        assert_eq!(resolve_encode_worker_count_from(None, None, None, 0), 1);

        // Real VortexEncodeRuntime worker pools match requested effective_cpu
        // counts exactly, including counts above typical host core counts.
        for (requested, expected) in [(0, 1), (1, 1), (4, 4), (16, 16), (32, 32), (48, 48)] {
            let rt = VortexEncodeRuntime::new(requested);
            assert_eq!(
                rt.worker_count(),
                expected,
                "VortexEncodeRuntime::new({requested}) must spawn {expected} workers"
            );
        }

        // Opening BifrostVortexWriter with explicit encode_workers writes and
        // seals cleanly on the effective_cpu-sized shared encode pool.
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1_i64, 2, 3, 4])),
                Arc::new(StringArray::from(vec!["alpha", "beta", "gamma", "delta"])),
            ],
        )
        .expect("batch");
        for workers in [4_usize, 16] {
            let mut writer = BifrostVortexWriter::try_new_with_options_and_encode_workers(
                Vec::new(),
                &schema,
                "tenant/table/encode-pool.vortex",
                VortexWriterOptions {
                    parallel_encode: true,
                    ..Default::default()
                },
                workers,
            )
            .expect("open writer with explicit encode workers");
            writer.write(&batch).expect("write batch");
            let (summary, seal, bytes) = writer
                .finish(DataTenantId::new_v7(), None)
                .expect("finish writer");
            assert_eq!(summary.row_count(), 4);
            assert!(!bytes.is_empty());
            seal.verify("tenant/table/encode-pool.vortex", &schema)
                .expect("seal verifies");
        }
    }
}
