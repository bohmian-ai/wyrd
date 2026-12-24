// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! V2 planner lowering and non-blocking Bloom pruning source for `wyrd.bloom.v2`.
//!
//! [`WyrdBloomPlanVTable`] wraps the data child plan so equality and `IN`-list falsification
//! predicates (`OR(stat(min, root) > lit, lit > stat(max, root))`) lower to a metadata-only
//! [`BloomV2PruningSource`] with [`PlanVTable::is_bloom_pruning`] enabled. All other expressions
//! (range pruning, null checks, and data projections) pass straight through to the data child so
//! `Zoned` min/max pruning and data scans run unmodified.

use std::borrow::Cow;
use std::ops::Range;

use parquet::bloom_filter::Sbbf;
use vortex::array::ArrayRef;
use vortex::array::EmptyMetadata;
use vortex::array::IntoArray;
use vortex::array::aggregate_fn::fns::max::Max;
use vortex::array::aggregate_fn::fns::min::Min;
use vortex::array::arrays::BoolArray;
use vortex::array::arrays::ConstantArray;
use vortex::array::dtype::DType;
use vortex::array::scalar_fn::builtin::boolean::Boolean;
use vortex::array::scalar_fn::builtin::compare::Compare;
use vortex::array::scalar_fn::builtin::literal::Literal;
use vortex::array::scalar_fn::builtin::operators::BooleanOperator;
use vortex::array::scalar_fn::builtin::operators::CompareOperator;
use vortex::array::validity::Validity;
use vortex::buffer::BitBufferMut;
use vortex::error::VortexResult;
use vortex::error::vortex_ensure;
use vortex::error::vortex_err;
use vortex::expr::BoundExpression;
use vortex::expr::stats::stat_fn::StatFn;
use vortex::layout::segments::SegmentId;
use vortex::mask::Mask;
use vortex::scan::execution::operator::Cx;
use vortex::scan::execution::operator::Input;
use vortex::scan::execution::operator::Operator;
use vortex::scan::execution::operator::Source;
use vortex::scan::execution::operator::SourceBlocked;
use vortex::scan::execution::operator::SourceReady;
use vortex::scan::execution::operator::Step;
use vortex::scan::execution::pipeline::Chain;
use vortex::scan::execution::pipeline::Compiler;
use vortex::scan::plan::Eval;
use vortex::scan::plan::EvalPlan;
use vortex::scan::plan::LazyPlanRef;
use vortex::scan::plan::Plan;
use vortex::scan::plan::PlanId;
use vortex::scan::plan::PlanParts;
use vortex::scan::plan::PlanRef;
use vortex::scan::plan::PlanSlots;
use vortex::scan::plan::PlanVTable;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

use crate::vortex::bloom::AutoBloomData;
use crate::vortex::bloom::BloomBlock;
use crate::vortex::bloom::BloomData;
use crate::vortex::bloom::BloomType;
use crate::vortex::bloom::PACKED_HEADER_BYTES;
use crate::vortex::bloom::WyrdAutoBloomLayout;
use crate::vortex::bloom::WyrdBloomLayout;
use crate::vortex::bloom::auto::{evaluate_auto_bloom_mask, unwrap_and_validate_auto_bloom};
use crate::vortex::bloom::reader::Probe;
use crate::vortex::bloom::reader::validate_packed_segment;

/// V2 plan operator vtable for `wyrd.bloom.v2`.
#[derive(Clone, Debug)]
pub struct WyrdBloomPlanVTable;

/// Operator-specific state for [`WyrdBloomPlanVTable`].
#[derive(Clone, Debug)]
pub struct WyrdBloomPlanData {
    /// Validated `wyrd.bloom.v2` directory metadata.
    directory: BloomData,
    /// When `Some`, this node is a metadata-only Bloom pruning plan evaluating `probe`.
    probe: Option<Probe>,
}

/// Lowers `layout` (`wyrd.auto_bloom.v1`) into a lazy V2 [`PlanRef`].
///
/// Columns with no readable automatic Bloom directory lower directly to their
/// data child.
///
/// # Errors
///
/// Returns a Vortex error if the data child cannot be accessed or lowered.
pub(super) fn auto_bloom_plan(layout: &WyrdAutoBloomLayout) -> VortexResult<PlanRef> {
    let data = layout
        .slot(0)?
        .ok_or_else(|| vortex_err!("AutoBloom layout has no data child"))?;
    let Some(directory) = Option::as_ref(layout) else {
        return data.new_plan();
    };
    let mut slots = PlanSlots::with_capacity(1);
    slots.push(Some(LazyPlanRef::lazy(move || data.new_plan())));
    Ok(PlanParts {
        vtable: WyrdAutoBloomPlanVTable,
        dtype: layout.dtype().clone(),
        row_count: layout.row_count(),
        slots,
        data: WyrdAutoBloomPlanData {
            directory: directory.clone(),
            probe: None,
        },
    }
    .into_typed()
    .into_plan())
}

/// V2 plan operator vtable for `wyrd.auto_bloom.v1`.
#[derive(Clone, Debug)]
pub struct WyrdAutoBloomPlanVTable;

/// Operator-specific state for [`WyrdAutoBloomPlanVTable`].
#[derive(Clone, Debug)]
pub struct WyrdAutoBloomPlanData {
    directory: AutoBloomData,
    probe: Option<Probe>,
}

impl PlanVTable for WyrdAutoBloomPlanVTable {
    type PlanData = WyrdAutoBloomPlanData;
    type Metadata = EmptyMetadata;

    fn id(&self) -> PlanId {
        static ID: CachedId = CachedId::new("wyrd.plan.auto_bloom.v1");
        *ID
    }

    fn metadata(_plan: &Plan<Self>) -> Option<Self::Metadata> {
        None
    }

    fn is_bloom_pruning(plan: &Plan<Self>) -> bool {
        plan.data().probe.is_some()
    }

    fn reduce_bloom_pruning(
        plan: &Plan<Self>,
        expr: &BoundExpression,
        _session: &VortexSession,
    ) -> VortexResult<Option<PlanRef>> {
        if plan.data().probe.is_some() {
            return Ok(None);
        }
        let parsed = Probe::parse(expr, plan.dtype(), plan.data().directory.kind());
        if parsed.is_unknown() {
            return Ok(None);
        }
        Ok(Some(
            PlanParts {
                vtable: WyrdAutoBloomPlanVTable,
                dtype: expr.dtype().clone(),
                row_count: plan.row_count(),
                slots: PlanSlots::with_capacity(0),
                data: WyrdAutoBloomPlanData {
                    directory: plan.data().directory.clone(),
                    probe: Some(parsed),
                },
            }
            .into_typed()
            .into_plan(),
        ))
    }

    fn with_slots(
        plan: &Plan<Self>,
        slots: &PlanSlots,
        _data: &mut Self::PlanData,
    ) -> VortexResult<()> {
        if plan.data().probe.is_some() {
            vortex_ensure!(
                slots.len() <= 1,
                "WyrdAutoBloomPlan(pruning) expects at most 1 child slot, got {}",
                slots.len()
            );
            Ok(())
        } else {
            slots.check_len("WyrdAutoBloomPlan", 1)?;
            let _ = slots.required(0)?;
            Ok(())
        }
    }

    fn slot_name(_plan: &Plan<Self>, _slot: usize) -> Cow<'_, str> {
        Cow::Borrowed("data")
    }

    fn reduce_parent(
        plan: &Plan<Self>,
        parent: &PlanRef,
        _slot: usize,
        _session: &VortexSession,
    ) -> VortexResult<Option<PlanRef>> {
        if plan.data().probe.is_some() {
            return Ok(None);
        }
        let Some(eval) = parent.as_opt::<Eval>() else {
            return Ok(None);
        };
        if let Some(probe) = extract_bloom_probe_from_falsifier(
            eval.expression(),
            plan.dtype(),
            plan.data().directory.kind(),
        ) {
            let data = plan.slot_required(0)?;
            let inner_pruning = EvalPlan::try_new(eval.expression().clone(), data)?.into_plan();
            let mut slots = PlanSlots::with_capacity(1);
            slots.push(Some(LazyPlanRef::ready(inner_pruning)));
            return Ok(Some(
                PlanParts {
                    vtable: WyrdAutoBloomPlanVTable,
                    dtype: eval.dtype().clone(),
                    row_count: plan.row_count(),
                    slots,
                    data: WyrdAutoBloomPlanData {
                        directory: plan.data().directory.clone(),
                        probe: Some(probe),
                    },
                }
                .into_typed()
                .into_plan(),
            ));
        }

        let data = plan.slot_required(0)?;
        Ok(Some(
            EvalPlan::try_new(eval.expression().clone(), data)?.into_plan(),
        ))
    }

    fn compile(
        plan: &Plan<Self>,
        rows: Range<u64>,
        mask: &Mask,
        compiler: &mut Compiler<'_>,
    ) -> VortexResult<Option<Chain>> {
        if mask.all_false() {
            return Ok(None);
        }
        let Some(probe) = plan.data().probe.clone() else {
            let data = plan.slot_required(0)?;
            return compiler.compile(&data, rows, mask);
        };
        let source = AutoBloomPruningSource {
            directory: plan.data().directory.clone(),
            probe,
            rows,
            mask: mask.clone(),
            requested: false,
            segment_bytes: None,
            emitted: false,
        };
        Ok(Some(compiler.join(Vec::new(), source)))
    }
}

/// Non-blocking V2 pipeline source that fetches the single `wyrd.auto_bloom.v1`
/// segment on demand and emits a boolean exclusion mask (`true` = excluded).
struct AutoBloomPruningSource {
    directory: AutoBloomData,
    probe: Probe,
    rows: Range<u64>,
    mask: Mask,
    requested: bool,
    segment_bytes: Option<vortex::buffer::ByteBuffer>,
    emitted: bool,
}

impl Source for AutoBloomPruningSource {
    fn ready(&mut self, cx: &mut Cx<'_>) -> VortexResult<SourceReady> {
        if self.emitted || self.segment_bytes.is_some() {
            return Ok(SourceReady::Ready);
        }
        if let Some((_id, buf)) = cx.take_segment() {
            self.segment_bytes = Some(buf.try_into_host_sync()?);
            return Ok(SourceReady::Ready);
        }
        if !self.requested {
            self.requested = true;
            cx.request_read(self.directory.segment());
        }
        Ok(SourceReady::Blocked(SourceBlocked::Io))
    }
}

impl Operator for AutoBloomPruningSource {
    fn compute(&mut self, _input: Input, _cx: &mut Cx<'_>) -> VortexResult<Step> {
        if self.emitted {
            return Ok(Step::End);
        }
        self.emitted = true;
        let out_len = self.mask.true_count();
        let Some(raw) = self.segment_bytes.take() else {
            return Ok(Step::Final(ConstantArray::new(false, out_len).into_array()));
        };
        let Ok(bytes) = unwrap_and_validate_auto_bloom(raw, &self.directory) else {
            tracing::debug!("skipping malformed optional wyrd.auto_bloom.v1 segment in V2 scan");
            return Ok(Step::Final(ConstantArray::new(false, out_len).into_array()));
        };
        let excl = evaluate_auto_bloom_mask(
            bytes.as_slice(),
            &self.directory,
            &self.probe,
            &self.rows,
            &self.mask,
        );
        Ok(Step::Final(excl))
    }
}

/// Lowers `layout` (`wyrd.bloom.v2`) into a lazy V2 [`PlanRef`].
///
/// Columns with no readable Bloom directory lower directly to their data child.
///
/// # Errors
///
/// Returns a Vortex error if the data child cannot be accessed or lowered.
pub(super) fn bloom_v2_plan(layout: &WyrdBloomLayout) -> VortexResult<PlanRef> {
    let data = layout
        .slot(0)?
        .ok_or_else(|| vortex_err!("Bloom v2 layout has no data child"))?;
    let Some(directory) = Option::as_ref(layout) else {
        return data.new_plan();
    };
    let mut slots = PlanSlots::with_capacity(1);
    slots.push(Some(LazyPlanRef::lazy(move || data.new_plan())));
    Ok(PlanParts {
        vtable: WyrdBloomPlanVTable,
        dtype: layout.dtype().clone(),
        row_count: layout.row_count(),
        slots,
        data: WyrdBloomPlanData {
            directory: directory.clone(),
            probe: None,
        },
    }
    .into_typed()
    .into_plan())
}

impl PlanVTable for WyrdBloomPlanVTable {
    type PlanData = WyrdBloomPlanData;
    type Metadata = EmptyMetadata;

    fn id(&self) -> PlanId {
        static ID: CachedId = CachedId::new("wyrd.plan.bloom.v2");
        *ID
    }

    fn metadata(_plan: &Plan<Self>) -> Option<Self::Metadata> {
        None
    }

    fn is_bloom_pruning(plan: &Plan<Self>) -> bool {
        plan.data().probe.is_some()
    }

    fn reduce_bloom_pruning(
        plan: &Plan<Self>,
        expr: &BoundExpression,
        _session: &VortexSession,
    ) -> VortexResult<Option<PlanRef>> {
        if plan.data().probe.is_some() {
            return Ok(None);
        }
        let parsed = Probe::parse(expr, plan.dtype(), plan.data().directory.kind());
        if parsed.is_unknown() {
            return Ok(None);
        }
        Ok(Some(
            PlanParts {
                vtable: WyrdBloomPlanVTable,
                dtype: expr.dtype().clone(),
                row_count: plan.row_count(),
                slots: PlanSlots::with_capacity(0),
                data: WyrdBloomPlanData {
                    directory: plan.data().directory.clone(),
                    probe: Some(parsed),
                },
            }
            .into_typed()
            .into_plan(),
        ))
    }

    fn with_slots(
        plan: &Plan<Self>,
        slots: &PlanSlots,
        _data: &mut Self::PlanData,
    ) -> VortexResult<()> {
        if plan.data().probe.is_some() {
            vortex_ensure!(
                slots.len() <= 1,
                "WyrdBloomPlan(pruning) expects at most 1 child slot, got {}",
                slots.len()
            );
            Ok(())
        } else {
            slots.check_len("WyrdBloomPlan", 1)?;
            let _ = slots.required(0)?;
            Ok(())
        }
    }

    fn slot_name(_plan: &Plan<Self>, _slot: usize) -> Cow<'_, str> {
        Cow::Borrowed("data")
    }

    fn reduce_parent(
        plan: &Plan<Self>,
        parent: &PlanRef,
        _slot: usize,
        _session: &VortexSession,
    ) -> VortexResult<Option<PlanRef>> {
        if plan.data().probe.is_some() {
            return Ok(None);
        }
        let Some(eval) = parent.as_opt::<Eval>() else {
            return Ok(None);
        };
        if let Some(probe) = extract_bloom_probe_from_falsifier(
            eval.expression(),
            plan.dtype(),
            plan.data().directory.kind(),
        ) {
            // Retain the inner `Eval(falsifier, data)` in slot 0 so `optimize` reduces it to
            // `Zoned::with_pruning` and `FilterPlans` runs zone-map statistics before Bloom.
            let data = plan.slot_required(0)?;
            let inner_pruning = EvalPlan::try_new(eval.expression().clone(), data)?.into_plan();
            let mut slots = PlanSlots::with_capacity(1);
            slots.push(Some(LazyPlanRef::ready(inner_pruning)));
            return Ok(Some(
                PlanParts {
                    vtable: WyrdBloomPlanVTable,
                    dtype: eval.dtype().clone(),
                    row_count: plan.row_count(),
                    slots,
                    data: WyrdBloomPlanData {
                        directory: plan.data().directory.clone(),
                        probe: Some(probe),
                    },
                }
                .into_typed()
                .into_plan(),
            ));
        }

        // Forward non-Bloom expressions (projections, range pruning, null checks) to the data
        // child so Zoned/Flat optimizers can reduce them without obstruction.
        let data = plan.slot_required(0)?;
        Ok(Some(
            EvalPlan::try_new(eval.expression().clone(), data)?.into_plan(),
        ))
    }

    fn compile(
        plan: &Plan<Self>,
        rows: Range<u64>,
        mask: &Mask,
        compiler: &mut Compiler<'_>,
    ) -> VortexResult<Option<Chain>> {
        if mask.all_false() {
            return Ok(None);
        }
        let Some(probe) = plan.data().probe.clone() else {
            let data = plan.slot_required(0)?;
            return compiler.compile(&data, rows, mask);
        };
        let source =
            BloomV2PruningSource::new(plan.data().directory.clone(), probe, rows, mask.clone());
        Ok(Some(compiler.join(Vec::new(), source)))
    }
}

/// Extracts a Bloom [`Probe`] from a falsification expression produced by `vortex-expr`'s
/// `falsify()` over equality (`col = lit`) or `IN`-list (`AND` of equality falsifiers) predicates.
fn extract_bloom_probe_from_falsifier(
    expr: &BoundExpression,
    dtype: &DType,
    kind: BloomType,
) -> Option<Probe> {
    if !expr.dtype().is_boolean() {
        return None;
    }
    let operator = expr.as_opt::<Boolean>().copied()?;
    match operator {
        BooleanOperator::Or => {
            // Equality falsifier: `stat(min, root) > lit OR lit > stat(max, root)`, optionally
            // OR'd with `stat(all_null, root)` for nullable columns.
            let mut terms = Vec::new();
            collect_or_terms(expr, &mut terms);
            let mut min_lit = None;
            let mut max_lit = None;
            for term in terms {
                match extract_min_max_gt_literal(term) {
                    Some((StatBound::Min, lit)) => min_lit = Some(lit),
                    Some((StatBound::Max, lit)) => max_lit = Some(lit),
                    None => {}
                }
            }
            match (min_lit, max_lit) {
                (Some(l1), Some(l2)) if l1 == l2 => {
                    let value = kind.literal_value(dtype, l1)?;
                    Some(Probe::AnyOf(vec![value]))
                }
                _ => None,
            }
        }
        BooleanOperator::And => {
            // `NOT(x IN (a, b))` falsifies as `falsify(x = a) AND falsify(x = b)`.
            let lhs = extract_bloom_probe_from_falsifier(expr.child(0), dtype, kind)?;
            let rhs = extract_bloom_probe_from_falsifier(expr.child(1), dtype, kind)?;
            Some(Probe::Or(Box::new(lhs), Box::new(rhs)))
        }
    }
}

/// Flattens nested `BooleanOperator::Or` trees into their leaf disjuncts.
fn collect_or_terms<'a>(expr: &'a BoundExpression, out: &mut Vec<&'a BoundExpression>) {
    if matches!(expr.as_opt::<Boolean>(), Some(BooleanOperator::Or)) {
        collect_or_terms(expr.child(0), out);
        collect_or_terms(expr.child(1), out);
    } else {
        out.push(expr);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatBound {
    Min,
    Max,
}

/// Recognizes `stat(min, root) > lit` / `lit < stat(min, root)` as `(Min, lit)` and
/// `lit > stat(max, root)` / `stat(max, root) < lit` as `(Max, lit)`.
fn extract_min_max_gt_literal(
    expr: &BoundExpression,
) -> Option<(StatBound, &vortex::array::scalar::Scalar)> {
    let op = *expr.as_opt::<Compare>()?;
    let (lhs, rhs) = (expr.child(0), expr.child(1));
    match op {
        CompareOperator::Gt => {
            if is_root_stat::<Min>(lhs)
                && let Some(lit) = rhs.as_opt::<Literal>()
            {
                return Some((StatBound::Min, lit));
            }
            if is_root_stat::<Max>(rhs)
                && let Some(lit) = lhs.as_opt::<Literal>()
            {
                return Some((StatBound::Max, lit));
            }
            None
        }
        CompareOperator::Lt => {
            if is_root_stat::<Min>(rhs)
                && let Some(lit) = lhs.as_opt::<Literal>()
            {
                return Some((StatBound::Min, lit));
            }
            if is_root_stat::<Max>(lhs)
                && let Some(lit) = rhs.as_opt::<Literal>()
            {
                return Some((StatBound::Max, lit));
            }
            None
        }
        _ => None,
    }
}

fn is_root_stat<A: vortex::array::aggregate_fn::AggregateFnVTable>(expr: &BoundExpression) -> bool {
    expr.as_opt::<StatFn>()
        .is_some_and(|opts| opts.aggregate_fn().is::<A>())
        && expr.child(0).is_root()
}

/// Non-blocking V2 pipeline source that fetches the single packed `wyrd.bloom.v2` segment (if any)
/// via [`Cx::request_read`], probes the file-level summary filter and coarse sub-blocks, and
/// emits a boolean exclusion mask (`true` = excluded by Bloom) aligned to `mask`'s selected rows.
struct BloomV2PruningSource {
    directory: BloomData,
    probe: Probe,
    rows: Range<u64>,
    mask: Mask,
    segment: Option<SegmentId>,
    requested: bool,
    segment_bytes: Option<vortex::buffer::ByteBuffer>,
    emitted: bool,
}

impl BloomV2PruningSource {
    fn new(directory: BloomData, probe: Probe, rows: Range<u64>, mask: Mask) -> Self {
        let segment = directory.segment();
        Self {
            directory,
            probe,
            rows,
            mask,
            segment,
            requested: false,
            segment_bytes: None,
            emitted: false,
        }
    }
}

impl Source for BloomV2PruningSource {
    fn ready(&mut self, cx: &mut Cx<'_>) -> VortexResult<SourceReady> {
        if self.emitted {
            return Ok(SourceReady::Ready);
        }
        let Some(segment) = self.segment else {
            return Ok(SourceReady::Ready);
        };
        if self.segment_bytes.is_some() {
            return Ok(SourceReady::Ready);
        }
        if let Some((_id, buf)) = cx.take_segment() {
            self.segment_bytes = Some(buf.try_into_host_sync()?);
            return Ok(SourceReady::Ready);
        }
        if !self.requested {
            self.requested = true;
            cx.request_read(segment);
        }
        Ok(SourceReady::Blocked(SourceBlocked::Io))
    }
}

impl Operator for BloomV2PruningSource {
    fn compute(&mut self, _input: Input, _cx: &mut Cx<'_>) -> VortexResult<Step> {
        if self.emitted {
            return Ok(Step::End);
        }
        self.emitted = true;
        let out_len = self.mask.true_count();
        let Some(bytes) = self.segment_bytes.take() else {
            // No packed segment means zero non-null values in the column, so exclude iff the probe
            // cannot match an empty filter.
            return Ok(Step::Final(
                ConstantArray::new(!self.probe.may_match(None), out_len).into_array(),
            ));
        };

        // Fail open on malformed optional Bloom payloads so ordinary predicate evaluation still
        // returns exact rows; missing-object and transport I/O errors fail earlier in the I/O
        // layer before `compute` runs.
        if let Err(error) = validate_packed_segment(
            bytes.as_slice(),
            self.directory.packed_segment_length(),
            self.directory.summary_bitset_length(),
            self.directory.blocks().len(),
        ) {
            tracing::debug!(%error, "skipping unreadable Bloom v2 packed segment in V2 scan");
            return Ok(Step::Final(ConstantArray::new(false, out_len).into_array()));
        }

        let slice = bytes.as_slice();
        let summary_len = self.directory.summary_bitset_length();
        let summary_slice = &slice[PACKED_HEADER_BYTES..PACKED_HEADER_BYTES + summary_len];
        let summary = Sbbf::new(summary_slice);
        if !self.probe.may_match(Some(&summary)) {
            return Ok(Step::Final(ConstantArray::new(true, out_len).into_array()));
        }

        let blocks = self.directory.blocks();
        if blocks.is_empty() {
            return Ok(Step::Final(ConstantArray::new(false, out_len).into_array()));
        }

        let Some(array) =
            evaluate_overlapping_blocks(blocks, summary_len, &self.rows, &self.mask, |block| {
                let end = block.bitset_offset.checked_add(block.bitset_length)?;
                if end > slice.len() {
                    return None;
                }
                let filter = Sbbf::new(&slice[block.bitset_offset..end]);
                Some(!self.probe.may_match(Some(&filter)))
            })
        else {
            tracing::debug!("skipping Bloom v2 packed segment with out-of-bounds block slice");
            return Ok(Step::Final(ConstantArray::new(false, out_len).into_array()));
        };

        Ok(Step::Final(array))
    }
}

/// Evaluates the coarse Bloom sub-blocks overlapping `rows` against `mask`, probing each
/// overlapping block with live selected rows and a distinct sub-block bitset at most once.
///
/// Returns an exclusion boolean array (`true` = excluded by Bloom, `false` = kept) of length
/// `mask.true_count()`, or `None` if `probe_block` reports a malformed block slice (signaling the
/// caller to fail open and retain all rows).
///
/// Invariants:
/// - Empty blocks (`values == 0`) are excluded without calling `probe_block`.
/// - Nonempty blocks whose sub-block bitset was omitted under memory budget (`bitset_length == 0`)
///   or that alias the already-matched file-level summary filter are retained without calling
///   `probe_block`.
/// - Overlapping blocks containing zero selected rows under `mask` are skipped without calling
///   `probe_block`.
fn evaluate_overlapping_blocks(
    blocks: &[BloomBlock],
    summary_len: usize,
    rows: &Range<u64>,
    mask: &Mask,
    mut probe_block: impl FnMut(&BloomBlock) -> Option<bool>,
) -> Option<ArrayRef> {
    let out_len = mask.true_count();
    let mut excluded = BitBufferMut::with_capacity(out_len);
    let mut any_excluded = false;
    let mut all_excluded = true;
    let mut cursor = 0_usize;

    let first_idx =
        blocks.partition_point(|block| block.start.saturating_add(block.count) <= rows.start);
    for block in &blocks[first_idx..] {
        if block.start >= rows.end {
            break;
        }
        let overlap_start = usize::try_from(block.start.max(rows.start) - rows.start)
            .unwrap_or(mask.len())
            .min(mask.len());
        let overlap_end =
            usize::try_from(block.start.saturating_add(block.count).min(rows.end) - rows.start)
                .unwrap_or(mask.len())
                .min(mask.len());

        if overlap_start > cursor {
            let uncovered = mask.slice(cursor..overlap_start).true_count();
            if uncovered > 0 {
                excluded.append_n(false, uncovered);
                all_excluded = false;
            }
        }

        if overlap_end > overlap_start {
            let selected_in_block = mask.slice(overlap_start..overlap_end).true_count();
            if selected_in_block > 0 {
                let block_excluded = if block.values == 0 {
                    true
                } else if block.bitset_length == 0
                    || (block.bitset_offset == PACKED_HEADER_BYTES
                        && block.bitset_length == summary_len)
                {
                    false
                } else {
                    probe_block(block)?
                };
                excluded.append_n(block_excluded, selected_in_block);
                if block_excluded {
                    any_excluded = true;
                } else {
                    all_excluded = false;
                }
            }
            cursor = overlap_end;
        }
    }

    if cursor < mask.len() {
        let trailing = mask.slice(cursor..mask.len()).true_count();
        if trailing > 0 {
            excluded.append_n(false, trailing);
            all_excluded = false;
        }
    }

    let array = if all_excluded {
        ConstantArray::new(true, out_len).into_array()
    } else if !any_excluded {
        ConstantArray::new(false, out_len).into_array()
    } else {
        BoolArray::new(excluded.freeze(), Validity::NonNullable).into_array()
    };
    Some(array)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vortex::bloom::BLOOM_V2_BLOCK_ROWS;
    use vortex::array::VortexSessionExecute;
    use vortex::array::builtins::ArrayBuiltins;
    use vortex::buffer::BitBufferMut;
    use vortex::session::VortexSession;

    /// Four coarse blocks, one per role: a distinct bitset, an omitted bitset with values, an
    /// empty block, and a second distinct bitset.
    fn mixed_role_blocks(block_rows: u64, summary_len: usize) -> Vec<BloomBlock> {
        vec![
            // Block 0: distinct bitset (nonempty, will be probed once -> excluded)
            BloomBlock {
                start: 0,
                count: block_rows,
                values: block_rows,
                bitset_offset: PACKED_HEADER_BYTES + summary_len,
                bitset_length: 64,
            },
            // Block 1: nonempty block with bitset omitted under budget -> kept with 0 probes
            BloomBlock {
                start: block_rows,
                count: block_rows,
                values: 100,
                bitset_offset: 0,
                bitset_length: 0,
            },
            // Block 2: empty block (values == 0) -> excluded with 0 probes
            BloomBlock {
                start: 2 * block_rows,
                count: block_rows,
                values: 0,
                bitset_offset: 0,
                bitset_length: 0,
            },
            // Block 3: distinct bitset (nonempty, will be probed once -> kept)
            BloomBlock {
                start: 3 * block_rows,
                count: block_rows,
                values: block_rows,
                bitset_offset: PACKED_HEADER_BYTES + summary_len + 64,
                bitset_length: 64,
            },
        ]
    }

    /// Executes an exclusion array from [`evaluate_overlapping_blocks`] into a [`Mask`], with
    /// nulls read as kept.
    ///
    /// # Panics
    ///
    /// Panics when the array cannot be null-filled or executed.
    fn exclusion_mask(arr: &ArrayRef, exec: &mut vortex::array::ExecutionCtx) -> Mask {
        arr.fill_null(false)
            .expect("fill_null")
            .execute::<Mask>(exec)
            .expect("execute mask")
    }

    /// Verifies that [`evaluate_overlapping_blocks`] probes each overlapping block with live rows
    /// and a distinct sub-block bitset strictly once (never once per row), skips blocks with no
    /// selected rows under sparse masks, retains nonempty omitted-bitset and summary-aliasing
    /// blocks with zero probes, and excludes empty (`values == 0`) blocks with zero probes.
    #[test]
    fn test_evaluate_overlapping_blocks_probes_each_live_block_at_most_once() {
        let block_rows = BLOOM_V2_BLOCK_ROWS as u64;
        let summary_len = 64;
        let blocks = mixed_role_blocks(block_rows, summary_len);
        let total_rows = 4 * block_rows;
        let total_usize = usize::try_from(total_rows).expect("fits usize");
        let mut exec = VortexSession::empty().create_execution_ctx();

        // 1. Full mask across all 4 blocks (1,048,576 rows): strictly 2 probes total (blocks 0 & 3).
        let mut probed_starts = Vec::new();
        let arr = evaluate_overlapping_blocks(
            &blocks,
            summary_len,
            &(0..total_rows),
            &Mask::new_true(total_usize),
            |block| {
                probed_starts.push(block.start);
                Some(block.start == 0)
            },
        )
        .expect("valid blocks");
        assert_eq!(
            probed_starts,
            vec![0, 3 * block_rows],
            "must probe each live distinct-bitset block strictly once"
        );
        let excluded = exclusion_mask(&arr, &mut exec);
        assert!(excluded.value(0), "block 0 excluded by probe");
        assert!(
            !excluded.value(BLOOM_V2_BLOCK_ROWS),
            "block 1 nonempty omitted bitset must be kept"
        );
        assert!(
            excluded.value(2 * BLOOM_V2_BLOCK_ROWS),
            "block 2 empty (values == 0) must be excluded"
        );
        assert!(
            !excluded.value(3 * BLOOM_V2_BLOCK_ROWS),
            "block 3 kept by probe"
        );

        // 2. Sparse mask selecting 5 scattered rows strictly in block 3: strictly 1 probe total.
        let mut sparse_bits = BitBufferMut::new_unset(total_usize);
        for offset in [0, 17, 1024, 50_000, BLOOM_V2_BLOCK_ROWS - 1] {
            sparse_bits.set(3 * BLOOM_V2_BLOCK_ROWS + offset);
        }
        let sparse_mask = Mask::from(sparse_bits.freeze());
        let mut sparse_probes = Vec::new();
        let arr = evaluate_overlapping_blocks(
            &blocks,
            summary_len,
            &(0..total_rows),
            &sparse_mask,
            |block| {
                sparse_probes.push(block.start);
                Some(false)
            },
        )
        .expect("valid sparse");
        assert_eq!(
            sparse_probes,
            vec![3 * block_rows],
            "sparse mask must only probe overlapping blocks with selected rows, once each"
        );
        assert_eq!(arr.len(), 5);

        // 3. Single-block summary-aliasing layout: 0 sub-block probes, all rows kept.
        let summary_alias_block = vec![BloomBlock {
            start: 0,
            count: block_rows,
            values: block_rows,
            bitset_offset: PACKED_HEADER_BYTES,
            bitset_length: summary_len,
        }];
        let mut alias_probes = 0_usize;
        let arr = evaluate_overlapping_blocks(
            &summary_alias_block,
            summary_len,
            &(0..block_rows),
            &Mask::new_true(BLOOM_V2_BLOCK_ROWS),
            |_block| {
                alias_probes += 1;
                Some(true)
            },
        )
        .expect("valid alias");
        assert_eq!(
            alias_probes, 0,
            "summary-aliasing block must not be re-probed after summary match"
        );
        let excluded = exclusion_mask(&arr, &mut exec);
        assert!(
            excluded.all_false(),
            "summary-aliasing block must keep all rows"
        );
    }
}
