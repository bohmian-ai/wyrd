// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Readers for the `wyrd.bloom.v2` (packed single-segment) and `wyrd.bloom.v1` (per-zone) layouts.

use std::any::Any;
use std::ops::BitAnd;
use std::ops::Range;
use std::sync::Arc;

use futures_util::future::join_all;
use parquet::bloom_filter::Sbbf;
use tokio::sync::OnceCell;
use vortex::array::MaskFuture;
use vortex::array::dtype::DType;
use vortex::array::dtype::FieldMask;
use vortex::array::scalar::Scalar;
use vortex::array::scalar_fn::builtin::boolean::Boolean;
use vortex::array::scalar_fn::builtin::compare::Compare;
use vortex::array::scalar_fn::builtin::literal::Literal;
use vortex::array::scalar_fn::builtin::operators::BooleanOperator;
use vortex::array::scalar_fn::builtin::operators::CompareOperator;
use vortex::buffer::BitBufferMut;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::error::vortex_ensure;
use vortex::error::vortex_ensure_eq;
use vortex::expr::BoundExpression;
use vortex::functions::list_contains::ListContains;
use vortex::functions::list_contains::PreparedSet;
use vortex::functions::list_contains::PreparedSetData;
use vortex::layout::ArrayFuture;
use vortex::layout::LayoutReader;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutReaderRef;
use vortex::layout::RowSplits;
use vortex::layout::SplitRange;
use vortex::layout::scan::metrics::ScanUsage;
use vortex::layout::segments::SegmentId;
use vortex::layout::segments::SegmentSource;
use vortex::mask::Mask;
use vortex::session::VortexSession;

use crate::vortex::bloom::ALGORITHM_V1;
use crate::vortex::bloom::BloomBlock;
use crate::vortex::bloom::BloomData;
use crate::vortex::bloom::BloomType;
use crate::vortex::bloom::BloomValue;
use crate::vortex::bloom::BloomZone;
use crate::vortex::bloom::PACKED_HEADER_BYTES;
use crate::vortex::bloom::PACKED_MAGIC;
use crate::vortex::bloom::WyrdBloomLayout;
use crate::vortex::bloom::WyrdBloomV1Layout;

/// A predicate over the column's root, reduced to what Bloom filters can disprove.
#[derive(Clone, Debug)]
pub(super) enum Probe {
    /// The column equals one of these values. Empty when no value can match.
    AnyOf(Vec<BloomValue<'static>>),
    And(Box<Probe>, Box<Probe>),
    Or(Box<Probe>, Box<Probe>),
    /// Anything a filter cannot disprove.
    Unknown,
}

impl Probe {
    /// Reduce `expr` over a column of `dtype` and Bloom family `kind`.
    pub(super) fn parse(expr: &BoundExpression, dtype: &DType, kind: BloomType) -> Self {
        if let Some(operator) = expr.as_opt::<Boolean>() {
            let lhs = Box::new(Self::parse(expr.child(0), dtype, kind));
            let rhs = Box::new(Self::parse(expr.child(1), dtype, kind));
            return match operator {
                BooleanOperator::And => Self::And(lhs, rhs),
                BooleanOperator::Or => Self::Or(lhs, rhs),
            };
        }
        if matches!(expr.as_opt::<Compare>(), Some(CompareOperator::Eq)) {
            let literal = match (expr.child(0).is_root(), expr.child(1).is_root()) {
                (true, false) => expr.child(1).as_opt::<Literal>(),
                (false, true) => expr.child(0).as_opt::<Literal>(),
                _ => None,
            };
            return literal
                .and_then(|literal| kind.literal_value(dtype, literal))
                .map_or(Self::Unknown, |value| Self::AnyOf(vec![value]));
        }
        if expr.is::<ListContains>() && expr.child(1).is_root() {
            // Reduction replaces a literal list with a set prepared from it.
            let list = expr.child(0);
            let elements = list
                .as_opt::<Literal>()
                .or_else(|| list.as_opt::<PreparedSet>().map(PreparedSetData::list))
                .and_then(Scalar::as_list_opt)
                .and_then(|list| list.elements());
            return elements
                .and_then(|elements| {
                    elements
                        .iter()
                        .map(|element| kind.literal_value(dtype, element))
                        .collect::<Option<Vec<_>>>()
                })
                .map_or(Self::Unknown, Self::AnyOf);
        }
        Self::Unknown
    }

    pub(super) fn is_unknown(&self) -> bool {
        match self {
            Self::Unknown => true,
            Self::AnyOf(_) => false,
            Self::And(lhs, rhs) => lhs.is_unknown() && rhs.is_unknown(),
            Self::Or(lhs, rhs) => lhs.is_unknown() || rhs.is_unknown(),
        }
    }

    /// Whether a row of a block/zone whose values are in `filter` (`None` when the block/zone has
    /// no non-null values) may satisfy the predicate.
    pub(super) fn may_match(&self, filter: Option<&Sbbf>) -> bool {
        match self {
            Self::Unknown => true,
            Self::AnyOf(values) => filter.is_some_and(|filter| {
                values
                    .iter()
                    .any(|value| value.with_bytes(|bytes| filter.check(bytes)))
            }),
            Self::And(lhs, rhs) => lhs.may_match(filter) && rhs.may_match(filter),
            Self::Or(lhs, rhs) => lhs.may_match(filter) || rhs.may_match(filter),
        }
    }
}

// ============================================================================
// wyrd.bloom.v2 Reader — Single packed segment lookup per file
// ============================================================================

/// Reader for [`WyrdBloomLayout`] (`wyrd.bloom.v2`): prunes equality and `IN` predicates with at
/// most **1** segment lookup per file (cached on the reader instance for subsequent splits) and
/// delegates everything else to the data child.
pub(super) struct BloomV2Reader {
    layout: WyrdBloomLayout,
    name: Arc<str>,
    segment_source: Arc<dyn SegmentSource>,
    data: LayoutReaderRef,
    /// Validated packed segment bytes cached on first successful fetch, so multiple splits (and
    /// cross-query reused `LayoutReader`s) never re-fetch or re-validate the segment.
    packed_cache: Arc<OnceCell<ByteBuffer>>,
}

impl BloomV2Reader {
    pub(super) fn try_new(
        layout: WyrdBloomLayout,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<Self> {
        let data = layout.children().child(0, layout.dtype())?.new_reader(
            Arc::clone(&name),
            Arc::clone(&segment_source),
            session,
            ctx,
        )?;
        Ok(Self {
            layout,
            name,
            segment_source,
            data,
            packed_cache: Arc::new(OnceCell::new()),
        })
    }

    /// Fetches and validates the single packed segment for `directory`, caching the validated
    /// buffer in `packed_cache` on success.
    ///
    /// # Errors
    ///
    /// Returns the segment read error or a validation error if the packed header or length
    /// disagrees with `directory`.
    async fn read_packed(
        source: &dyn SegmentSource,
        packed_cache: &OnceCell<ByteBuffer>,
        segment: SegmentId,
        expected_len: usize,
        expected_summary_len: usize,
        expected_blocks: usize,
    ) -> VortexResult<ByteBuffer> {
        let bytes = packed_cache
            .get_or_try_init(|| async {
                let raw = source.request(segment).await?.try_into_host()?.await?;
                validate_packed_segment(
                    raw.as_slice(),
                    expected_len,
                    expected_summary_len,
                    expected_blocks,
                )?;
                Ok::<ByteBuffer, vortex::error::VortexError>(raw)
            })
            .await?;
        Ok(bytes.clone())
    }

    /// Whether the column's file-level summary filter may contain `value`.
    ///
    /// # Errors
    ///
    /// Returns an error when the column has no readable Bloom directory or the packed segment
    /// cannot be read.
    #[cfg(feature = "test-support")]
    pub(super) async fn may_contain(&self, value: &[u8]) -> VortexResult<bool> {
        let Some(directory) = Option::as_ref(&self.layout) else {
            vortex::error::vortex_bail!("column {} has no readable Bloom v2 directory", self.name);
        };
        let Some(segment) = directory.segment() else {
            return Ok(false);
        };
        let bytes = Self::read_packed(
            self.segment_source.as_ref(),
            &self.packed_cache,
            segment,
            directory.packed_segment_length(),
            directory.summary_bitset_length(),
            directory.blocks().len(),
        )
        .await?;
        let summary_slice = &bytes.as_slice()
            [PACKED_HEADER_BYTES..PACKED_HEADER_BYTES + directory.summary_bitset_length()];
        let summary = Sbbf::new(summary_slice);
        let probe = Probe::AnyOf(vec![BloomValue::Owned(value.to_vec())]);
        Ok(probe.may_match(Some(&summary)))
    }
}

/// Validates the binary header and total length of a `wyrd.bloom.v2` packed segment.
pub(super) fn validate_packed_segment(
    bytes: &[u8],
    expected_len: usize,
    expected_summary_len: usize,
    expected_blocks: usize,
) -> VortexResult<()> {
    vortex_ensure_eq!(
        bytes.len(),
        expected_len,
        "Bloom v2 packed segment length does not match its directory entry"
    );
    vortex_ensure!(
        bytes.len() >= PACKED_HEADER_BYTES,
        "Bloom v2 packed segment is shorter than its header"
    );
    vortex_ensure!(
        bytes[..4] == PACKED_MAGIC,
        "Bloom v2 packed segment has invalid magic"
    );
    let algorithm = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    vortex_ensure_eq!(
        algorithm,
        ALGORITHM_V1,
        "Bloom v2 packed segment algorithm mismatch"
    );
    let summary_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    vortex_ensure_eq!(
        summary_len,
        expected_summary_len,
        "Bloom v2 packed segment summary length mismatch"
    );
    let block_count = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    vortex_ensure_eq!(
        block_count,
        expected_blocks,
        "Bloom v2 packed segment block count mismatch"
    );
    Ok(())
}

impl LayoutReader for BloomV2Reader {
    fn name(&self) -> &Arc<str> {
        &self.name
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn dtype(&self) -> &DType {
        self.layout.dtype()
    }

    fn row_count(&self) -> u64 {
        self.layout.row_count()
    }

    fn register_splits(
        &self,
        field_mask: &[FieldMask],
        split_range: &SplitRange,
        splits: &mut RowSplits,
    ) -> VortexResult<()> {
        self.data.register_splits(field_mask, split_range, splits)
    }

    /// Prunes a split as [`Self::pruning_evaluation`] does, from the data layout's split
    /// statistics, and counts in `usage` a split those statistics kept and Bloom alone rejected.
    fn split_pruning_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
        usage: Option<&Arc<ScanUsage>>,
    ) -> VortexResult<MaskFuture> {
        let data_eval = self
            .data
            .split_pruning_evaluation(row_range, expr, mask.clone(), usage)?;
        Ok(self.bloom_evaluation(row_range, expr, mask, data_eval, usage))
    }

    fn pruning_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        let data_eval = self
            .data
            .pruning_evaluation(row_range, expr, mask.clone())?;
        Ok(self.bloom_evaluation(row_range, expr, mask, data_eval, None))
    }

    fn filter_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<MaskFuture> {
        self.data.filter_evaluation(row_range, expr, mask)
    }

    fn projection_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<ArrayFuture> {
        self.data.projection_evaluation(row_range, expr, mask)
    }
}

impl BloomV2Reader {
    /// Evaluates the packed single-segment Bloom filter over `row_range`:
    /// 1. Awaits `data_eval` (zone maps); if empty, returns with 0 Bloom reads.
    /// 2. Fetches the single packed segment (1 lookup per file, cached on this reader).
    /// 3. Probes the file-level summary `Sbbf` first — rejecting non-matching files in O(1).
    /// 4. If the summary matches, probes only overlapping coarse sub-block `Sbbf`s.
    fn bloom_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
        data_eval: MaskFuture,
        usage: Option<&Arc<ScanUsage>>,
    ) -> MaskFuture {
        let Some(directory) = Option::as_ref(&self.layout) else {
            return data_eval;
        };
        let probe = Probe::parse(expr, self.layout.dtype(), directory.kind());
        if probe.is_unknown() {
            return data_eval;
        }

        let directory: BloomData = directory.clone();
        let source = Arc::clone(&self.segment_source);
        let packed_cache = Arc::clone(&self.packed_cache);
        let name = Arc::clone(&self.name);
        let row_range = row_range.clone();
        let usage = usage.cloned();

        MaskFuture::new(mask.len(), async move {
            let kept = data_eval.await?;
            if kept.all_false() {
                return Ok(kept);
            }
            let kept_rows = kept.true_count();

            // An all-null column has no packed segment and cannot match any non-null equality/IN.
            let Some(segment) = directory.segment() else {
                if !probe.may_match(None) {
                    if let Some(usage) = usage {
                        usage.prune_bloom_split(u64::try_from(kept_rows)?);
                    }
                    return Ok(Mask::new_false(kept.len()));
                }
                return Ok(kept);
            };

            let packed = match Self::read_packed(
                source.as_ref(),
                &packed_cache,
                segment,
                directory.packed_segment_length(),
                directory.summary_bitset_length(),
                directory.blocks().len(),
            )
            .await
            {
                Ok(packed) => packed,
                Err(error) => {
                    tracing::debug!(
                        column = %name,
                        %error,
                        "skipping unreadable Bloom v2 packed segment"
                    );
                    return Ok(kept);
                }
            };

            let slice = packed.as_slice();
            let summary_len = directory.summary_bitset_length();
            let summary = Sbbf::new(&slice[PACKED_HEADER_BYTES..PACKED_HEADER_BYTES + summary_len]);
            if !probe.may_match(Some(&summary)) {
                if let Some(usage) = usage {
                    usage.prune_bloom_split(u64::try_from(kept_rows)?);
                }
                return Ok(Mask::new_false(kept.len()));
            }

            let overlapping: Vec<&BloomBlock> = directory
                .blocks()
                .iter()
                .filter(|block| {
                    block.start < row_range.end && block.start + block.count > row_range.start
                })
                .collect();

            // Fast path: single overlapping block whose bitset is the summary already checked.
            if overlapping.len() == 1 {
                let block = overlapping[0];
                if block.values == 0 {
                    if let Some(usage) = usage {
                        usage.prune_bloom_split(u64::try_from(kept_rows)?);
                    }
                    return Ok(Mask::new_false(kept.len()));
                }
                if block.bitset_length == 0
                    || (block.bitset_offset == PACKED_HEADER_BYTES
                        && block.bitset_length == summary_len)
                {
                    return Ok(kept);
                }
                let block_filter = Sbbf::new(
                    &slice[block.bitset_offset..block.bitset_offset + block.bitset_length],
                );
                if !probe.may_match(Some(&block_filter)) {
                    if let Some(usage) = usage {
                        usage.prune_bloom_split(u64::try_from(kept_rows)?);
                    }
                    return Ok(Mask::new_false(kept.len()));
                }
                return Ok(kept);
            }

            let mut builder = BitBufferMut::with_capacity(kept.len());
            for block in overlapping {
                let start = block.start.max(row_range.start) - row_range.start;
                let end = (block.start + block.count).min(row_range.end) - row_range.start;
                let span = usize::try_from(start)?..usize::try_from(end)?;
                let live = !kept.slice(span.clone()).all_false();
                let keep = if !live || block.values == 0 {
                    false
                } else if block.bitset_length == 0
                    || (block.bitset_offset == PACKED_HEADER_BYTES
                        && block.bitset_length == summary_len)
                {
                    true
                } else {
                    let block_filter = Sbbf::new(
                        &slice[block.bitset_offset..block.bitset_offset + block.bitset_length],
                    );
                    probe.may_match(Some(&block_filter))
                };
                builder.append_n(keep, span.len());
            }

            let pruned = kept.bitand(&Mask::from(builder.freeze()));
            if let Some(usage) = usage
                && pruned.all_false()
            {
                usage.prune_bloom_split(u64::try_from(kept_rows)?);
            }
            Ok(pruned)
        })
    }
}

// ============================================================================
// wyrd.bloom.v1 Reader — Backwards-compatible per-zone Bloom reader
// ============================================================================

/// Reader for [`WyrdBloomV1Layout`] (`wyrd.bloom.v1`): prunes equality and `IN` predicates with
/// per-zone filters and delegates everything else to the data child.
pub(super) struct BloomV1Reader {
    layout: WyrdBloomV1Layout,
    name: Arc<str>,
    segment_source: Arc<dyn SegmentSource>,
    data: LayoutReaderRef,
}

impl BloomV1Reader {
    pub(super) fn try_new(
        layout: WyrdBloomV1Layout,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<Self> {
        let data = layout.children().child(0, layout.dtype())?.new_reader(
            Arc::clone(&name),
            Arc::clone(&segment_source),
            session,
            ctx,
        )?;
        Ok(Self {
            layout,
            name,
            segment_source,
            data,
        })
    }

    fn read_filter(
        source: &dyn SegmentSource,
        zone: &BloomZone,
    ) -> impl Future<Output = VortexResult<Option<Sbbf>>> + use<> {
        let request = zone.segment.map(|id| source.request(id));
        let expected = zone.bitset_length;
        async move {
            let Some(request) = request else {
                return Ok(None);
            };
            let bytes = request.await?.try_into_host()?.await?;
            vortex_ensure_eq!(
                bytes.len(),
                expected,
                "Bloom filter segment length does not match its directory entry"
            );
            Ok(Some(Sbbf::new(bytes.as_slice())))
        }
    }
}

impl LayoutReader for BloomV1Reader {
    fn name(&self) -> &Arc<str> {
        &self.name
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn dtype(&self) -> &DType {
        self.layout.dtype()
    }

    fn row_count(&self) -> u64 {
        self.layout.row_count()
    }

    fn register_splits(
        &self,
        field_mask: &[FieldMask],
        split_range: &SplitRange,
        splits: &mut RowSplits,
    ) -> VortexResult<()> {
        self.data.register_splits(field_mask, split_range, splits)
    }

    fn split_pruning_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
        usage: Option<&Arc<ScanUsage>>,
    ) -> VortexResult<MaskFuture> {
        let data_eval = self
            .data
            .split_pruning_evaluation(row_range, expr, mask.clone(), usage)?;
        Ok(self.bloom_evaluation(row_range, expr, mask, data_eval, usage))
    }

    fn pruning_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        let data_eval = self
            .data
            .pruning_evaluation(row_range, expr, mask.clone())?;
        Ok(self.bloom_evaluation(row_range, expr, mask, data_eval, None))
    }

    fn filter_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<MaskFuture> {
        self.data.filter_evaluation(row_range, expr, mask)
    }

    fn projection_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<ArrayFuture> {
        self.data.projection_evaluation(row_range, expr, mask)
    }
}

impl BloomV1Reader {
    fn bloom_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
        data_eval: MaskFuture,
        usage: Option<&Arc<ScanUsage>>,
    ) -> MaskFuture {
        let Some(directory) = Option::as_ref(&self.layout) else {
            return data_eval;
        };
        let probe = Probe::parse(expr, self.layout.dtype(), directory.kind());
        if probe.is_unknown() {
            return data_eval;
        }

        let overlapping = |zone: &&BloomZone| {
            zone.start < row_range.end && zone.start + zone.count > row_range.start
        };
        let zones: Vec<BloomZone> = directory
            .zones()
            .iter()
            .filter(overlapping)
            .cloned()
            .collect();
        let source = Arc::clone(&self.segment_source);
        let name = Arc::clone(&self.name);
        let row_range = row_range.clone();
        let usage = usage.cloned();

        MaskFuture::new(mask.len(), async move {
            let kept = data_eval.await?;
            if kept.all_false() {
                return Ok(kept);
            }
            let spans: Vec<(Range<usize>, bool)> = zones
                .iter()
                .map(|zone| {
                    let start = zone.start.max(row_range.start) - row_range.start;
                    let end = (zone.start + zone.count).min(row_range.end) - row_range.start;
                    let span = usize::try_from(start)?..usize::try_from(end)?;
                    let live = !kept.slice(span.clone()).all_false();
                    Ok((span, live))
                })
                .collect::<VortexResult<_>>()?;
            let filters = join_all(zones.iter().zip(&spans).map(|(zone, (_, live))| {
                let read = live.then(|| Self::read_filter(source.as_ref(), zone));
                let name = &name;
                async move {
                    match read?.await {
                        Ok(filter) => Some(filter),
                        Err(error) => {
                            tracing::debug!(column = %name, %error, "skipping unreadable Bloom filter");
                            None
                        }
                    }
                }
            }))
            .await;
            let mut builder = BitBufferMut::with_capacity(kept.len());
            for ((span, live), filter) in spans.iter().zip(&filters) {
                let keep = *live
                    && filter
                        .as_ref()
                        .is_none_or(|filter| probe.may_match(filter.as_ref()));
                builder.append_n(keep, span.len());
            }
            let kept_rows = kept.true_count();
            let pruned = kept.bitand(&Mask::from(builder.freeze()));
            if let Some(usage) = usage
                && pruned.all_false()
            {
                usage.prune_bloom_split(u64::try_from(kept_rows)?);
            }
            Ok(pruned)
        })
    }
}
