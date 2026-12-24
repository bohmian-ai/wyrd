//! Bifrost Vortex compression strategy: compressor plugins and per-column leaf
//! layout builders.

use std::num::NonZeroUsize;
use std::sync::Arc;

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
use vortex_btrblocks::SchemeExt as _;
use vortex_btrblocks::schemes::string::FSSTScheme;

use super::{
    BUFFERED_BYTES, DATA_BLOCK_TARGET_BYTES, LONG_TEXT_MIN_LONG_RATIO_PERCENT,
    LONG_TEXT_MIN_TOTAL_BYTES, LONG_TEXT_MIN_VALUE_BYTES, LONG_TEXT_VALUES_PER_PAGE,
    LONG_TEXT_ZSTD_LEVEL, VORTEX_DICT_MAX_BYTES,
};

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

/// The BtrBlocks builder every Bifrost write recipe starts from: `session`'s
/// schemes without FSST and without Pco (permanently excluded across every
/// Bifrost persistence preset).
pub(super) fn btrblocks_builder(session: &VortexSession) -> BtrBlocksCompressorBuilder {
    BtrBlocksCompressorBuilder::from_session(session)
        .exclude_schemes([FSSTScheme.id()])
        .exclude_pco()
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
/// dictionary-encoded string columns preserve `OnPair` compressed-domain
/// evaluation (`LIKE`, `GROUP BY`, and point-read `take`) with dictionaries
/// capped at [`VORTEX_DICT_MAX_BYTES`]. Only non-dictionary fallback chunks
/// pass through [`LongTextCompressor`] for selective Zstd compression.
pub(super) fn build_balanced_leaf(
    session: &VortexSession,
    row_block_size: usize,
) -> Arc<dyn LayoutStrategy> {
    let row_block_size = row_block_size.max(1);
    let row_block_size_nz = NonZeroUsize::new(row_block_size).expect("row_block_size >= 1");
    let full_builder = btrblocks_builder(session);
    let mut codes_builder = full_builder.clone();
    if let Some(int_dict_id) = int_dict_scheme_id(session) {
        codes_builder = codes_builder.exclude_schemes([int_dict_id]);
    }
    let codes_compressor: Arc<dyn CompressorPlugin> = Arc::new(codes_builder.build());
    let light_compressor: Arc<dyn CompressorPlugin> = Arc::new(full_builder.clone().build());
    let fallback_compressor: Arc<dyn CompressorPlugin> =
        Arc::new(LongTextCompressor::new(full_builder.build()));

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
        CompressingStrategy::new(Arc::clone(&flat), Arc::clone(&light_compressor));
    let stats_compress_then_flat =
        CompressingStrategy::new(Arc::clone(&flat), Arc::clone(&light_compressor));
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
        light_compressor,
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
