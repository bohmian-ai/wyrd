// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Reader for the `wyrd.bloom.v1` layout.

use std::any::Any;
use std::ops::BitAnd;
use std::ops::Range;
use std::sync::Arc;

use futures_util::future::join_all;
use parquet::bloom_filter::Sbbf;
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
use vortex::error::VortexResult;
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
use vortex::layout::segments::SegmentSource;
use vortex::mask::Mask;
use vortex::session::VortexSession;

use crate::vortex::bloom::BloomType;
use crate::vortex::bloom::BloomValue;
use crate::vortex::bloom::BloomZone;
use crate::vortex::bloom::WyrdBloomLayout;

/// Reader for [`WyrdBloomLayout`]: prunes equality and `IN` predicates with the zone filters and
/// delegates everything else to the data child.
pub(super) struct BloomReader {
    layout: WyrdBloomLayout,
    name: Arc<str>,
    segment_source: Arc<dyn SegmentSource>,
    data: LayoutReaderRef,
}

impl BloomReader {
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
        })
    }
}

/// A predicate over the column's root, reduced to what Bloom filters can disprove.
#[derive(Debug)]
enum Probe {
    /// The column equals one of these values. Empty when no value can match.
    AnyOf(Vec<BloomValue<'static>>),
    And(Box<Probe>, Box<Probe>),
    Or(Box<Probe>, Box<Probe>),
    /// Anything a filter cannot disprove.
    Unknown,
}

impl Probe {
    /// Reduce `expr` over a column of `dtype` and Bloom family `kind`.
    fn parse(expr: &BoundExpression, dtype: &DType, kind: BloomType) -> Self {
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

    fn is_unknown(&self) -> bool {
        match self {
            Self::Unknown => true,
            Self::AnyOf(_) => false,
            Self::And(lhs, rhs) => lhs.is_unknown() && rhs.is_unknown(),
            Self::Or(lhs, rhs) => lhs.is_unknown() || rhs.is_unknown(),
        }
    }

    /// Whether a row of a zone whose values are in `filter` (`None` when the zone has no
    /// non-null values) may satisfy the predicate.
    fn may_match(&self, filter: Option<&Sbbf>) -> bool {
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

impl BloomReader {
    /// Reads `zone`'s filter: `None` when the zone has no non-null values.
    ///
    /// # Errors
    ///
    /// Returns the segment read error, or an error when the segment length differs from the
    /// directory entry.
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
            // `Sbbf::new` silently drops a trailing partial block, so the length is checked
            // against the directory first.
            vortex_ensure_eq!(
                bytes.len(),
                expected,
                "Bloom filter segment length does not match its directory entry"
            );
            Ok(Some(Sbbf::new(bytes.as_slice())))
        }
    }

    /// Whether any zone's filter may contain the value hashed as `value`: the probe pruning
    /// applies to an equality literal, for journeys that choose Bloom-negative values.
    ///
    /// # Errors
    ///
    /// Returns an error when the column has no readable Bloom directory or a filter cannot be
    /// read.
    #[cfg(feature = "test-support")]
    pub(super) async fn may_contain(&self, value: &[u8]) -> VortexResult<bool> {
        let Some(directory) = Option::as_ref(&self.layout) else {
            vortex::error::vortex_bail!("column {} has no readable Bloom directory", self.name);
        };
        let probe = Probe::AnyOf(vec![BloomValue::Owned(value.to_vec())]);
        for zone in directory.zones() {
            if probe.may_match(
                Self::read_filter(self.segment_source.as_ref(), zone)
                    .await?
                    .as_ref(),
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl LayoutReader for BloomReader {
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

impl BloomReader {
    /// The rows of `mask` that the data layout's mask `data_eval` keeps and the column's Bloom
    /// filters do not rule out.
    ///
    /// As Parquet probes Bloom filters only for the row groups its statistics keep, the data
    /// layout's mask is awaited first and only the filters of zones overlapping rows it kept are
    /// read: a zone the zone maps rule out costs no filter read. When `usage` is given and the
    /// data layout kept rows that Bloom alone then removed, the range is counted there as one
    /// Bloom-pruned split; rows Bloom removes from a range that keeps others are not counted.
    ///
    /// The returned mask fails when the data layout's mask fails or a zone's rows do not fit
    /// `usize`.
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
        // Cloned only for a predicate the filters can probe; a range that keeps rows counts
        // nothing, so the handle costs nothing more.
        let usage = usage.cloned();

        MaskFuture::new(mask.len(), async move {
            let kept = data_eval.await?;
            if kept.all_false() {
                return Ok(kept);
            }
            // Each zone's rows relative to the range, and whether the zone maps kept any.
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
                    // An unreadable filter is skipped and its zone kept, as DataFusion's Parquet
                    // Bloom pruning keeps a row group whose filter it cannot read.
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
