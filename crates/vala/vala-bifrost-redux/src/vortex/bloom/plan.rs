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

use crate::vortex::bloom::BloomData;
use crate::vortex::bloom::BloomType;
use crate::vortex::bloom::PACKED_HEADER_BYTES;
use crate::vortex::bloom::WyrdBloomLayout;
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
            // No packed segment means zero non-null values in the column, so any non-null equality
            // predicate excludes every row.
            return Ok(Step::Final(ConstantArray::new(true, out_len).into_array()));
        };

        validate_packed_segment(
            bytes.as_slice(),
            self.directory.packed_segment_length(),
            self.directory.summary_bitset_length(),
            self.directory.blocks().len(),
        )?;

        let slice = bytes.as_slice();
        let summary_slice = &slice
            [PACKED_HEADER_BYTES..PACKED_HEADER_BYTES + self.directory.summary_bitset_length()];
        let summary = Sbbf::new(summary_slice);
        if !self.probe.may_match(Some(&summary)) {
            return Ok(Step::Final(ConstantArray::new(true, out_len).into_array()));
        }

        let blocks = self.directory.blocks();
        if blocks.is_empty() {
            return Ok(Step::Final(ConstantArray::new(false, out_len).into_array()));
        }

        // Probe only the coarse sub-blocks overlapping `self.rows`.
        let mut excluded = BitBufferMut::new_unset(out_len);
        let mut any_excluded = false;
        let mut all_excluded = true;
        let mut out_idx = 0_usize;

        for (rel_idx, row_selected) in self.mask.to_bit_buffer().iter().enumerate() {
            if !row_selected {
                continue;
            }
            let row = self.rows.start + u64::try_from(rel_idx).unwrap_or(u64::MAX);
            let block_excluded = match blocks.binary_search_by(|block| {
                if row < block.start {
                    std::cmp::Ordering::Greater
                } else if row >= block.start.saturating_add(block.count) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            }) {
                Ok(idx) => {
                    let block = &blocks[idx];
                    if block.bitset_length == 0 {
                        true
                    } else {
                        let start = block.bitset_offset;
                        let end = start + block.bitset_length;
                        vortex_ensure!(end <= slice.len(), "Bloom block slice out of bounds");
                        let filter = Sbbf::new(&slice[start..end]);
                        !self.probe.may_match(Some(&filter))
                    }
                }
                Err(_) => false,
            };
            if block_excluded {
                excluded.set(out_idx);
                any_excluded = true;
            } else {
                all_excluded = false;
            }
            out_idx += 1;
        }

        let array = if all_excluded {
            ConstantArray::new(true, out_len).into_array()
        } else if !any_excluded {
            ConstantArray::new(false, out_len).into_array()
        } else {
            BoolArray::new(excluded.freeze(), Validity::NonNullable).into_array()
        };
        Ok(Step::Final(array))
    }
}
