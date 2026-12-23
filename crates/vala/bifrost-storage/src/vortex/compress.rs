//! Bifrost Vortex compression strategy: shared OnPair parsers, compressor
//! plugins, and per-column leaf layout builders.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use arrow::array::{
    Array as _, ArrayRef as ArrowArrayRef, GenericStringArray, RecordBatch, StringViewArray,
};
use arrow::datatypes::DataType;
use vortex::array::arrays::{VarBinView, VarBinViewArray};
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray};
use vortex::compressor::{
    BtrBlocksCompressor, BtrBlocksCompressorBuilder, CompressionSessionExt, Scheme, SchemeId,
};
use vortex::dtype::DType;
use vortex::encodings::zstd::Zstd;
use vortex::error::VortexResult;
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
use vortex::mask::Mask;
use vortex::session::VortexSession;

use super::{
    BUFFERED_BYTES, DATA_BLOCK_TARGET_BYTES, LONG_TEXT_MIN_LONG_RATIO_PERCENT,
    LONG_TEXT_MIN_TOTAL_BYTES, LONG_TEXT_MIN_VALUE_BYTES, LONG_TEXT_VALUES_PER_PAGE,
    LONG_TEXT_ZSTD_LEVEL, SHARED_ONPAIR_TRAINING_BYTES, VORTEX_DICT_MAX_BYTES,
};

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
                let added = collect_column_samples(column, batch_budget, &mut samples);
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

/// Appends strided non-empty UTF-8 samples from one `Utf8`, `LargeUtf8`, or
/// `Utf8View` column into `samples`, up to `budget` bytes, and returns the
/// bytes added; any other column type contributes nothing.
fn collect_column_samples<'a>(
    column: &'a ArrowArrayRef,
    budget: usize,
    samples: &mut Vec<&'a [u8]>,
) -> usize {
    match column.data_type() {
        DataType::Utf8 => column
            .as_any()
            .downcast_ref::<GenericStringArray<i32>>()
            .map_or(0, |arr| {
                collect_strided_utf8_samples_into(
                    arr.len(),
                    |i| arr.is_valid(i).then(|| arr.value(i)),
                    budget,
                    samples,
                )
            }),
        DataType::LargeUtf8 => column
            .as_any()
            .downcast_ref::<GenericStringArray<i64>>()
            .map_or(0, |arr| {
                collect_strided_utf8_samples_into(
                    arr.len(),
                    |i| arr.is_valid(i).then(|| arr.value(i)),
                    budget,
                    samples,
                )
            }),
        DataType::Utf8View => column
            .as_any()
            .downcast_ref::<StringViewArray>()
            .map_or(0, |arr| {
                collect_strided_utf8_samples_into(
                    arr.len(),
                    |i| arr.is_valid(i).then(|| arr.value(i)),
                    budget,
                    samples,
                )
            }),
        _ => 0,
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
pub(super) fn int_dict_scheme_id(session: &VortexSession) -> Option<SchemeId> {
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
pub(super) fn build_no_dict_leaf(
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
pub(super) fn build_balanced_leaf(
    session: &VortexSession,
    row_block_size: usize,
) -> Arc<dyn LayoutStrategy> {
    build_column_leaf(session, row_block_size, true, None)
}

/// Builds a column leaf strategy with dictionary probing/encoding, zoned
/// statistics, optional selective Zstd fallback (`selective_zstd`), and an
/// optional shared [`OnPair`](vortex_onpair::OnPair) parser cache for a
/// specific UTF-8 column.
///
/// Zone statistics always use a plain lightweight BtrBlocks compressor so small
/// min/max zone bounds never train a column's shared OnPair dictionary.
pub(super) fn build_column_leaf(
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
