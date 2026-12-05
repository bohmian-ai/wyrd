// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! V2 planner lowering and pipeline execution for the `wyrd.variant.v1` layout.
//!
//! [`WyrdVariantPlan`] mirrors [`super::WyrdVariantLayout`]'s four logical slots
//! (`validity`, `metadata`, `value`, `typed_value`) inside `vortex-scan`'s V2 planner.
//! During plan optimization, [`WyrdVariantPlanVTable::reduce_parent`] rewrites:
//! - `IS NULL` / `IS NOT NULL` over the Variant column directly onto the `validity` slot (or a
//!   constant when non-nullable), avoiding reading `metadata`, `value`, or `typed_value`;
//! - path-scoped extractions (`wyrd.variant.get` / `vortex.variant_get`) to drop unread `value`
//!   or `typed_value` children and project `typed_value` down to only the referenced shredded
//!   fields so Vortex's `Pack` optimizer skips sibling columns.
//!
//! During compilation, [`VariantPackSource`] zips the present child streams with bounded
//! pipeline inlets and assembles [`ParquetVariant`] batches without blocking or deadlocking
//! under 1-lane execution or mid-scan cancellation.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ops::Range;

use arrow_schema::DataType;
use arrow_schema::Field as ArrowField;
use vortex::array::ArrayRef;
use vortex::array::EmptyMetadata;
use vortex::array::IntoArray;
use vortex::array::aggregate_fn::AggregateFnVTableExt;
use vortex::array::aggregate_fn::EmptyOptions as AggregateEmptyOptions;
use vortex::array::aggregate_fn::NumericalAggregateOpts;
use vortex::array::aggregate_fn::fns::all_non_null::AllNonNull;
use vortex::array::aggregate_fn::fns::all_null::AllNull;
use vortex::array::aggregate_fn::fns::max::Max;
use vortex::array::aggregate_fn::fns::min::Min;
use vortex::array::aggregate_fn::fns::null_count::NullCount;
use vortex::array::arrays::ChunkedArray;
use vortex::array::builtins::ArrayBuiltins;
use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::StructFields;
use vortex::array::scalar_fn::builtin::cast::Cast;
use vortex::array::scalar_fn::builtin::is_not_null::IsNotNull;
use vortex::array::scalar_fn::builtin::not::Not;
use vortex::array::scalar_fn::builtin::operators::CompareOperator;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_ensure;
use vortex::error::vortex_err;
use vortex::expr::BoundExpression;
use vortex::expr::Expression;
use vortex::expr::ScalarFnExprExt;
use vortex::expr::and;
use vortex::expr::cast;
use vortex::expr::compare;
use vortex::expr::get_item;
use vortex::expr::lit;
use vortex::expr::not;
use vortex::expr::root;
use vortex::expr::stats::stat_fn::StatFn;
use vortex::expr::stats::stat_fn::StatOptions;
use vortex::functions::is_null::IsNull;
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
use vortex::scan::execution::pipeline::Inlet;
use vortex::scan::execution::pipeline::ReadId;
use vortex::scan::execution::pipeline::Scan;
use vortex::scan::execution::pipeline::Split;
use vortex::scan::execution::pipeline::Turn;
use vortex::scan::plan::Concat;
use vortex::scan::plan::Eval;
use vortex::scan::plan::EvalPlan;
use vortex::scan::plan::LazyPlanRef;
use vortex::scan::plan::Pack;
use vortex::scan::plan::PackPlan;
use vortex::scan::plan::Plan;
use vortex::scan::plan::PlanId;
use vortex::scan::plan::PlanParts;
use vortex::scan::plan::PlanRef;
use vortex::scan::plan::PlanSlots;
use vortex::scan::plan::PlanVTable;
use vortex::scan::plan::Zoned;
use vortex::scan::plan::ZonedPlan;
use vortex::scan::plan::optimize;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

use crate::vortex::variant::METADATA_SLOT;
use crate::vortex::variant::TYPED_VALUE_SLOT;
use crate::vortex::variant::VALIDITY_SLOT;
use crate::vortex::variant::VALUE_SLOT;
use crate::vortex::variant::WyrdVariantLayout;
use crate::vortex::variant::reader::Paths;
use crate::vortex::variant::reader::collect_paths;
use crate::vortex::variant::reader::direct_cast_compatible;
use crate::vortex::variant::reader::direct_typed_plan_for;
use crate::vortex::variant::reader::extract_variant_get;
use crate::vortex::variant::reader::field_expr;
use crate::vortex::variant::reader::field_expr_from;
use crate::vortex::variant::reader::pruned;
use crate::vortex::variant::reader::shredded_leaf_in;

/// V2 plan operator vtable for `wyrd.variant.v1`.
#[derive(Clone, Debug)]
pub struct WyrdVariantPlanVTable;

/// Deferred full `ParquetVariant` fallback plan for [`WyrdVariantPlanMode::DirectTyped`].
///
/// Built and optimized lazily on the first split whose path-local residual
/// `AllNull` proof fails, avoiding `build_narrowed_eval` and an extra
/// `vortex::scan::plan::optimize` pass on every file open when all residuals
/// are null.
#[derive(Clone, Debug)]
struct LazyFallbackPlan {
    /// Original un-narrowed Variant plan node.
    plan: Plan<WyrdVariantPlanVTable>,
    /// Enclosing `Eval` expression over the Variant column.
    expr: BoundExpression,
    /// Exact logical null count of the Variant column, when recorded by the writer.
    null_count: Option<u64>,
    /// Memoized optimized fallback plan once built.
    optimized: std::sync::Arc<std::sync::OnceLock<PlanRef>>,
}

impl LazyFallbackPlan {
    /// Returns the optimized fallback plan, building and caching it on first
    /// fallback use.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if narrowing or optimizing the fallback plan
    /// fails.
    fn get_or_build(&self, session: &VortexSession) -> VortexResult<PlanRef> {
        if let Some(plan) = self.optimized.get() {
            return Ok(plan.clone());
        }
        let fallback_raw = if let Some(narrowed) =
            build_narrowed_eval(&self.plan, &self.expr, self.null_count, session)?
        {
            narrowed
        } else {
            let unchanged_slots: PlanSlots = (0..=TYPED_VALUE_SLOT)
                .map(|slot| self.plan.slot(slot))
                .collect::<VortexResult<Vec<_>>>()?
                .into_iter()
                .collect();
            let marked = PlanParts {
                vtable: WyrdVariantPlanVTable,
                dtype: self.plan.dtype().clone(),
                row_count: self.plan.row_count(),
                slots: unchanged_slots,
                data: WyrdVariantPlanData {
                    mode: WyrdVariantPlanMode::Pack {
                        pruned: true,
                        null_count: self.null_count,
                    },
                },
            }
            .into_typed()
            .into_plan();
            EvalPlan::try_new(self.expr.clone(), marked)?.into_plan()
        };
        let built = optimize(fallback_raw, session)?;
        let _ = self.optimized.set(built.clone());
        Ok(built)
    }
}

/// Execution mode for a [`WyrdVariantPlanVTable`] node.
#[derive(Clone, Debug)]
enum WyrdVariantPlanMode {
    /// Standard Parquet Variant assembly from `[validity?, metadata, value?, typed_value?]`.
    Pack {
        /// Whether this plan has already been narrowed for an enclosing `Eval` expression.
        pruned: bool,
        /// Exact logical null count of the Variant column, when recorded by the writer.
        null_count: Option<u64>,
    },
    /// Residual-guarded direct typed-read node: slot 0 holds a metadata-only `AllNull` proof over
    /// every touched path-local residual. When all residuals are proven all-null on a split,
    /// execution runs `direct_plan` without reading `metadata` or residual `value` segments;
    /// otherwise it lazily builds and runs `fallback_plan`.
    DirectTyped {
        /// Optimized direct typed-leaf plan (skipping `metadata` and residual `value`).
        direct_plan: PlanRef,
        /// Lazily built path-pruned full `ParquetVariant` fallback plan.
        fallback_plan: LazyFallbackPlan,
    },
}

/// Operator-specific state for `WyrdVariantPlanVTable`.
#[derive(Clone, Debug)]
pub struct WyrdVariantPlanData {
    mode: WyrdVariantPlanMode,
}

/// Lowers `layout` into a lazy V2 [`PlanRef`].
///
/// Each present child slot is lowered lazily on demand so unread children (such as residual
/// `value` or sibling shredded fields after optimization) are never lowered or read.
///
/// # Errors
///
/// Returns a Vortex error if any present layout slot cannot be accessed.
pub(super) fn variant_plan(layout: &WyrdVariantLayout) -> VortexResult<PlanRef> {
    let mut slots = PlanSlots::with_capacity(TYPED_VALUE_SLOT + 1);
    for slot in 0..=TYPED_VALUE_SLOT {
        let entry = layout
            .slot(slot)?
            .map(|child| LazyPlanRef::lazy(move || child.new_plan()));
        slots.push(entry);
    }
    Ok(PlanParts {
        vtable: WyrdVariantPlanVTable,
        dtype: layout.dtype().clone(),
        row_count: layout.row_count(),
        slots,
        data: WyrdVariantPlanData {
            mode: WyrdVariantPlanMode::Pack {
                pruned: false,
                null_count: layout.null_count(),
            },
        },
    }
    .into_typed()
    .into_plan())
}

impl PlanVTable for WyrdVariantPlanVTable {
    type PlanData = WyrdVariantPlanData;
    type Metadata = EmptyMetadata;

    fn id(&self) -> PlanId {
        static ID: CachedId = CachedId::new("wyrd.plan.variant.v1");
        *ID
    }

    fn metadata(_plan: &Plan<Self>) -> Option<Self::Metadata> {
        None
    }

    fn with_slots(
        plan: &Plan<Self>,
        slots: &PlanSlots,
        _data: &mut Self::PlanData,
    ) -> VortexResult<()> {
        if matches!(plan.data().mode, WyrdVariantPlanMode::DirectTyped { .. }) {
            slots.check_len("WyrdVariantPlan(direct)", 1)?;
            let _proof = slots.required(0)?;
            return Ok(());
        }
        slots.check_len("WyrdVariantPlan", TYPED_VALUE_SLOT + 1)?;
        let _metadata = slots.required(METADATA_SLOT)?;
        if slots.get(VALUE_SLOT)?.is_none() && slots.get(TYPED_VALUE_SLOT)?.is_none() {
            vortex_bail!("WyrdVariantPlan requires at least one of value or typed_value slots");
        }
        if plan.dtype().is_nullable() && slots.get(VALIDITY_SLOT)?.is_none() {
            vortex_bail!("Nullable WyrdVariantPlan requires a validity slot");
        }
        Ok(())
    }

    fn slot_name(plan: &Plan<Self>, slot: usize) -> Cow<'_, str> {
        if matches!(plan.data().mode, WyrdVariantPlanMode::DirectTyped { .. }) {
            return match slot {
                0 => Cow::Borrowed("residual_proof"),
                _ => Cow::Owned(format!("slot[{slot}]")),
            };
        }
        match slot {
            VALIDITY_SLOT => Cow::Borrowed("validity"),
            METADATA_SLOT => Cow::Borrowed("metadata"),
            VALUE_SLOT => Cow::Borrowed("value"),
            TYPED_VALUE_SLOT => Cow::Borrowed("typed_value"),
            _ => Cow::Owned(format!("slot[{slot}]")),
        }
    }

    fn reduce_parent(
        plan: &Plan<Self>,
        parent: &PlanRef,
        _slot: usize,
        session: &VortexSession,
    ) -> VortexResult<Option<PlanRef>> {
        let WyrdVariantPlanMode::Pack { pruned, null_count } = plan.data().mode else {
            return Ok(None);
        };
        let Some(eval) = parent.as_opt::<Eval>() else {
            return Ok(None);
        };
        let expr = eval.expression();

        // Fast-path: `IS NULL(root)` / `IS NOT NULL(root)` needs only outer validity.
        if let Some(reduced) = reduce_null_check(plan, expr)? {
            return Ok(Some(reduced));
        }

        // Pruning fast-path: lower `StatFn`-only falsification predicates over shredded Variant
        // paths directly onto `typed_value` (incorporating `VALIDITY_SLOT` for null-sensitive
        // stats when outer nulls are possible).
        if let Some(reduced) = reduce_pruning_eval(plan, expr, null_count)? {
            return Ok(Some(reduced));
        }

        // Avoid re-reducing a plan that was already narrowed for this Eval.
        if pruned {
            return Ok(None);
        }

        // Direct typed-read fast-path: evaluate shredded leaf extractions natively in Vortex
        // whenever every touched path-local residual is absent or proven all-null via zone maps,
        // skipping `metadata` and residual `value` reads completely.
        if let Some(reduced) = reduce_direct_typed(plan, expr, null_count, session)? {
            return Ok(Some(reduced));
        }

        build_narrowed_eval(plan, expr, null_count, session)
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
        if let WyrdVariantPlanMode::DirectTyped {
            direct_plan,
            fallback_plan,
        } = &plan.data().mode
        {
            let proof_plan = plan.slot_required(0)?;
            let proof_chain = compiler
                .compile(&proof_plan, rows.clone(), mask)?
                .ok_or_else(|| {
                    vortex_err!("WyrdVariantPlan(direct) residual proof produced no rows")
                })?;
            let source = DirectTypedSource::new(
                direct_plan.clone(),
                fallback_plan.clone(),
                rows,
                mask.clone(),
            );
            return Ok(Some(compiler.join_with(
                vec![proof_chain],
                |_| usize::MAX,
                source,
            )));
        }

        let mut present = [false; TYPED_VALUE_SLOT + 1];
        let mut chains = Vec::with_capacity(TYPED_VALUE_SLOT + 1);
        for (slot, flag) in present.iter_mut().enumerate() {
            if let Some(child) = plan.slot(slot)? {
                let chain = compiler
                    .compile(&child, rows.clone(), mask)?
                    .ok_or_else(|| {
                        vortex_err!("WyrdVariantPlan child in slot {slot} produced no rows")
                    })?;
                *flag = true;
                chains.push(chain);
            }
        }
        let source = VariantPackSource::new(present);
        Ok(Some(compiler.join(chains, source)))
    }
}

/// Narrows `plan`'s slots to only the Parquet Variant children referenced by `expr` and wraps the
/// narrowed plan in `Eval(expr, narrowed)`.
///
/// # Errors
///
/// Returns a Vortex error if child slots or struct-field projection expressions cannot be built.
fn build_narrowed_eval(
    plan: &Plan<WyrdVariantPlanVTable>,
    expr: &BoundExpression,
    null_count: Option<u64>,
    session: &VortexSession,
) -> VortexResult<Option<PlanRef>> {
    let storage_type = storage_type_for_plan(plan, session)?;
    let mut paths = Paths::Fields(BTreeMap::new());
    collect_paths(expr, &storage_type, &mut paths);

    if matches!(paths, Paths::Whole) {
        return Ok(None);
    }

    let needs_value = paths.field("value").is_some();
    let typed_subpaths = paths.field("typed_value");
    if !needs_value && typed_subpaths.is_none() {
        // Storage needs at least one of value or typed_value; fall back to full slots.
        return Ok(None);
    }

    let has_value_slot = plan.slot(VALUE_SLOT)?.is_some();
    let has_typed_slot = plan.slot(TYPED_VALUE_SLOT)?.is_some();
    let drop_value = has_value_slot && !needs_value && has_typed_slot && typed_subpaths.is_some();
    let drop_typed = has_typed_slot && typed_subpaths.is_none() && has_value_slot && needs_value;

    let new_typed_slot = if drop_typed {
        None
    } else if let (Some(typed_plan), Some(subpaths)) =
        (plan.slot(TYPED_VALUE_SLOT)?, typed_subpaths)
    {
        if matches!(subpaths, Paths::Fields(_)) && typed_plan.dtype().is_struct() {
            let pruned_expr =
                pruned(root(), typed_plan.dtype(), subpaths).bind(typed_plan.dtype())?;
            Some(EvalPlan::try_new(pruned_expr, typed_plan)?.into_plan())
        } else {
            Some(typed_plan)
        }
    } else {
        plan.slot(TYPED_VALUE_SLOT)?
    };

    let typed_changed = match (&new_typed_slot, plan.slot(TYPED_VALUE_SLOT)?) {
        (Some(new_plan), Some(old_plan)) => !PlanRef::ptr_eq(new_plan, &old_plan),
        (None, Some(_)) | (Some(_), None) => true,
        (None, None) => false,
    };

    if !drop_value && !drop_typed && !typed_changed {
        return Ok(None);
    }

    let new_slots: PlanSlots = [
        plan.slot(VALIDITY_SLOT)?,
        plan.slot(METADATA_SLOT)?,
        if drop_value {
            None
        } else {
            plan.slot(VALUE_SLOT)?
        },
        new_typed_slot,
    ]
    .into_iter()
    .collect();

    let narrowed = PlanParts {
        vtable: WyrdVariantPlanVTable,
        dtype: plan.dtype().clone(),
        row_count: plan.row_count(),
        slots: new_slots,
        data: WyrdVariantPlanData {
            mode: WyrdVariantPlanMode::Pack {
                pruned: true,
                null_count,
            },
        },
    }
    .into_typed()
    .into_plan();

    Ok(Some(EvalPlan::try_new(expr.clone(), narrowed)?.into_plan()))
}

/// Lowers an `Eval(expr, plan)` whose Variant accesses all target shredded `typed_value` leaves
/// into a direct typed-read plan that skips `metadata` and residual `value` reads whenever every
/// touched path-local residual is absent or proven all-null by zone-map statistics.
///
/// # Errors
///
/// Returns a Vortex error if child slots, rewritten expressions, or sub-plan optimizations fail.
fn reduce_direct_typed(
    plan: &Plan<WyrdVariantPlanVTable>,
    expr: &BoundExpression,
    null_count: Option<u64>,
    session: &VortexSession,
) -> VortexResult<Option<PlanRef>> {
    let Some(typed_plan) = plan.slot(TYPED_VALUE_SLOT)? else {
        return Ok(None);
    };
    let Some(direct) = direct_typed_plan_for(typed_plan.dtype(), expr) else {
        return Ok(None);
    };

    let pruned_typed_plan =
        if matches!(direct.typed_paths, Paths::Fields(_)) && typed_plan.dtype().is_struct() {
            let pruned_expr =
                pruned(root(), typed_plan.dtype(), &direct.typed_paths).bind(typed_plan.dtype())?;
            EvalPlan::try_new(pruned_expr, typed_plan.clone())?.into_plan()
        } else {
            typed_plan.clone()
        };

    let outer_valid_guaranteed = plan.slot(VALIDITY_SLOT)?.is_none() || null_count == Some(0);
    let raw_direct = if outer_valid_guaranteed {
        let bound = direct.expr_no_validity.bind(pruned_typed_plan.dtype())?;
        EvalPlan::try_new(bound, pruned_typed_plan)?.into_plan()
    } else if let Some(validity_plan) = plan.slot(VALIDITY_SLOT)? {
        let fields = StructFields::from_iter([
            ("valid", validity_plan.dtype().clone()),
            ("typed", pruned_typed_plan.dtype().clone()),
        ]);
        let pack = PackPlan::try_new(
            fields,
            Nullability::NonNullable,
            plan.row_count(),
            vec![validity_plan, pruned_typed_plan],
            None,
        )?
        .into_plan();
        let bound = direct.expr_with_validity.bind(pack.dtype())?;
        EvalPlan::try_new(bound, pack)?.into_plan()
    } else {
        let bound = direct.expr_no_validity.bind(pruned_typed_plan.dtype())?;
        EvalPlan::try_new(bound, pruned_typed_plan)?.into_plan()
    };

    // No path-local residual exists (or expression does not depend on any residual, e.g.
    // `variant_get(root, path) IS NULL / IS NOT NULL`): lower directly with zero runtime guard.
    if direct.residuals.is_empty() {
        return Ok(Some(raw_direct));
    }

    // Build a metadata-only `AllNull` proof over every touched path-local residual.
    let all_null_opts = StatOptions::new(AllNull.bind(AggregateEmptyOptions));
    let mut proof_expr: Option<Expression> = None;
    for residual in &direct.residuals {
        let term = StatFn.new_expr(all_null_opts.clone(), [field_expr(residual)]);
        proof_expr = Some(match proof_expr {
            Some(acc) => and(acc, term),
            None => term,
        });
    }
    let Some(proof_expr) = proof_expr else {
        return Ok(Some(raw_direct));
    };
    let bound_proof = proof_expr.bind(typed_plan.dtype())?;
    let residual_proof = optimize(
        EvalPlan::try_new(bound_proof, typed_plan)?.into_plan(),
        session,
    )?;
    if !is_metadata_only_plan(&residual_proof)? {
        // Without zone-map stats on every residual, checking residuals would read residual data
        // segments; fall back to ordinary path-pruned Variant assembly.
        return Ok(None);
    }

    let direct_plan = optimize(raw_direct, session)?;
    let fallback_plan = LazyFallbackPlan {
        plan: plan.clone(),
        expr: expr.clone(),
        null_count,
        optimized: std::sync::Arc::new(std::sync::OnceLock::new()),
    };

    let mut slots = PlanSlots::with_capacity(1);
    slots.push(Some(LazyPlanRef::ready(residual_proof)));
    Ok(Some(
        PlanParts {
            vtable: WyrdVariantPlanVTable,
            dtype: expr.dtype().clone(),
            row_count: plan.row_count(),
            slots,
            data: WyrdVariantPlanData {
                mode: WyrdVariantPlanMode::DirectTyped {
                    direct_plan,
                    fallback_plan,
                },
            },
        }
        .into_typed()
        .into_plan(),
    ))
}

/// Returns whether `plan` evaluates purely from zone-map metadata without reading any data child.
///
/// # Errors
///
/// Returns a Vortex error if any lazy child slot fails to initialize.
fn is_metadata_only_plan(plan: &PlanRef) -> VortexResult<bool> {
    if plan.as_opt::<Zoned>().is_some_and(ZonedPlan::is_pruning) {
        return Ok(true);
    }
    if plan.is::<Eval>() || plan.is::<Pack>() || plan.is::<Concat>() {
        let mut saw_child = false;
        for child in plan.children() {
            saw_child = true;
            if !is_metadata_only_plan(child?)? {
                return Ok(false);
            }
        }
        return Ok(saw_child);
    }
    Ok(false)
}

/// Rewrites `IS NULL(root)` / `IS NOT NULL(root)` directly onto the validity slot or a constant.
fn reduce_null_check(
    plan: &Plan<WyrdVariantPlanVTable>,
    expr: &vortex::expr::BoundExpression,
) -> VortexResult<Option<PlanRef>> {
    let is_null_root =
        expr.is::<IsNull>() && expr.children().len() == 1 && expr.children()[0].is_root();
    let is_not_null_root =
        expr.is::<IsNotNull>() && expr.children().len() == 1 && expr.children()[0].is_root();
    let not_is_not_null_root = expr.is::<Not>()
        && expr.children().len() == 1
        && expr.children()[0].is::<IsNotNull>()
        && expr.children()[0].children().len() == 1
        && expr.children()[0].children()[0].is_root();

    if !is_null_root && !is_not_null_root && !not_is_not_null_root {
        return Ok(None);
    }

    let check_null = is_null_root || not_is_not_null_root;
    if let Some(validity) = plan.slot(VALIDITY_SLOT)? {
        let rewritten = if check_null {
            not(root()).bind(validity.dtype())?
        } else {
            root().bind(validity.dtype())?
        };
        return Ok(Some(EvalPlan::try_new(rewritten, validity)?.into_plan()));
    }

    // Non-nullable Variant: `IS NULL` is always false, `IS NOT NULL` is always true.
    let metadata = plan.slot_required(METADATA_SLOT)?;
    let constant = lit(!check_null).bind(metadata.dtype())?;
    Ok(Some(EvalPlan::try_new(constant, metadata)?.into_plan()))
}

/// Rewrites a boolean `StatFn` falsification expression over shredded Variant leaves directly
/// onto `plan`'s `typed_value` child, guarded by `AllNull` on every touched leaf's residual
/// `value` column so a zone is only pruned when no residual values exist in that zone.
///
/// For null-sensitive statistics (`AllNull`, `AllNonNull`, `NullCount`), outer SQL-null Variant
/// rows can mask populated physical `typed_value` leaves; when outer nulls are not ruled out by
/// `VALIDITY_SLOT` absence or `null_count == Some(0)`, the rewrite incorporates `VALIDITY_SLOT`
/// via `StatFn(Min, valid) == true` so zones containing any SQL-null outer Variant are never
/// pruned by physical leaf nullability alone.
///
/// # Errors
///
/// Returns a Vortex error if child slots, `PackPlan`, or bound expressions cannot be constructed.
fn reduce_pruning_eval(
    plan: &Plan<WyrdVariantPlanVTable>,
    expr: &BoundExpression,
    null_count: Option<u64>,
) -> VortexResult<Option<PlanRef>> {
    if !expr.dtype().is_boolean() {
        return Ok(None);
    }
    let Some(typed_plan) = plan.slot(TYPED_VALUE_SLOT)? else {
        return Ok(None);
    };
    let mut contains_stat = false;
    let mut contains_null_stat = false;
    let mut residuals: Vec<Vec<String>> = Vec::new();
    let Some(mut rewritten) = rewrite_pruning_expr(
        expr,
        typed_plan.dtype(),
        &root(),
        &mut contains_stat,
        &mut contains_null_stat,
        &mut residuals,
    ) else {
        return Ok(None);
    };
    if !contains_stat {
        return Ok(None);
    }

    let outer_valid_guaranteed = plan.slot(VALIDITY_SLOT)?.is_none() || null_count == Some(0);
    let all_null_opts = StatOptions::new(AllNull.bind(AggregateEmptyOptions));

    if !contains_null_stat || outer_valid_guaranteed {
        for residual in residuals {
            let guard = StatFn.new_expr(all_null_opts.clone(), [field_expr(&residual)]);
            rewritten = and(guard, rewritten);
        }
        let bound = rewritten.bind(typed_plan.dtype())?;
        return Ok(Some(EvalPlan::try_new(bound, typed_plan)?.into_plan()));
    }

    // Null-sensitive pruning over a nullable Variant column whose outer nulls cannot be ruled out:
    // pack `(valid, typed)` and require `Min(valid) == true` on every pruned zone.
    let Some(validity_plan) = plan.slot(VALIDITY_SLOT)? else {
        return Ok(None);
    };
    let typed_base = get_item("typed", root());
    let mut contains_stat_packed = false;
    let mut contains_null_stat_packed = false;
    let mut packed_residuals: Vec<Vec<String>> = Vec::new();
    let Some(mut packed_rewritten) = rewrite_pruning_expr(
        expr,
        typed_plan.dtype(),
        &typed_base,
        &mut contains_stat_packed,
        &mut contains_null_stat_packed,
        &mut packed_residuals,
    ) else {
        return Ok(None);
    };
    for residual in packed_residuals {
        let guard = StatFn.new_expr(
            all_null_opts.clone(),
            [field_expr_from(&typed_base, &residual)],
        );
        packed_rewritten = and(guard, packed_rewritten);
    }
    let min_opts = StatOptions::new(Min.bind(NumericalAggregateOpts::default()));
    let all_outer_valid = compare(
        CompareOperator::Eq,
        StatFn.new_expr(min_opts, [get_item("valid", root())]),
        lit(true),
    );
    packed_rewritten = and(all_outer_valid, packed_rewritten);

    let fields = StructFields::from_iter([
        ("valid", validity_plan.dtype().clone()),
        ("typed", typed_plan.dtype().clone()),
    ]);
    let pack = PackPlan::try_new(
        fields,
        Nullability::NonNullable,
        plan.row_count(),
        vec![validity_plan, typed_plan],
        None,
    )?
    .into_plan();
    let bound = packed_rewritten.bind(pack.dtype())?;
    Ok(Some(EvalPlan::try_new(bound, pack)?.into_plan()))
}

/// Recursively rewrites `StatFn` leaves over shredded `variant_get_text` (with optional `CAST`)
/// into `StatFn` references over the corresponding `typed_value` leaf paths rooted at `base`.
fn rewrite_pruning_expr(
    expr: &BoundExpression,
    typed_dtype: &DType,
    base: &Expression,
    contains_stat: &mut bool,
    contains_null_stat: &mut bool,
    residuals: &mut Vec<Vec<String>>,
) -> Option<Expression> {
    if expr.is_root() {
        return None;
    }
    if let Some(stat_opts) = expr.as_opt::<StatFn>() {
        *contains_stat = true;
        let agg = stat_opts.aggregate_fn();
        let operand = expr.child(0);
        let (call, target) = match operand.as_opt::<Cast>() {
            Some(target) => (operand.child(0), Some(target)),
            None => (operand, None),
        };
        let (path, true) = extract_variant_get(call)? else {
            return None;
        };
        let leaf = shredded_leaf_in(typed_dtype, &path)?;
        let null_stat = agg.is::<AllNull>() || agg.is::<AllNonNull>() || agg.is::<NullCount>();
        if null_stat {
            *contains_null_stat = true;
        }
        let compatible = match target {
            Some(target) => direct_cast_compatible(&leaf.leaf_dtype, target),
            None => matches!(leaf.leaf_dtype, DType::Utf8(_)) || null_stat,
        };
        if !compatible {
            return None;
        }
        if let Some(residual) = leaf.residual_path
            && !residuals.contains(&residual)
        {
            residuals.push(residual);
        }
        let leaf_stat =
            StatFn.new_expr(stat_opts.clone(), [field_expr_from(base, &leaf.typed_path)]);
        let result = match target {
            Some(target) if agg.is::<Min>() || agg.is::<Max>() => {
                cast(leaf_stat, target.as_nullable())
            }
            _ => leaf_stat,
        };
        return Some(result);
    }

    let scalar = expr.as_scalar()?.clone();
    let children = expr
        .children()
        .iter()
        .map(|child| {
            rewrite_pruning_expr(
                child,
                typed_dtype,
                base,
                contains_stat,
                contains_null_stat,
                residuals,
            )
        })
        .collect::<Option<Vec<_>>>()?;
    Expression::try_new(scalar, children).ok()
}

/// Computes the Arrow storage struct type of `plan`'s Parquet Variant children so
/// `VariantGetPath::required_storage_paths` can narrow the required slots.
fn storage_type_for_plan(
    plan: &Plan<WyrdVariantPlanVTable>,
    session: &VortexSession,
) -> VortexResult<DataType> {
    let mut fields = vec![ArrowField::new("metadata", DataType::BinaryView, false)];
    if plan.slot(VALUE_SLOT)?.is_some() {
        fields.push(ArrowField::new("value", DataType::BinaryView, true));
    }
    if let Some(typed_plan) = plan.slot(TYPED_VALUE_SLOT)? {
        fields.push(
            session
                .arrow()
                .to_arrow_field("typed_value", typed_plan.dtype())?,
        );
    }
    Ok(DataType::Struct(fields.into()))
}

#[derive(Clone, Copy)]
enum InletState {
    Waiting,
    Ready,
    Ended,
}

#[derive(Clone, Copy, Default)]
struct Queued {
    front: usize,
    rows: usize,
    room: bool,
}

/// Zips the present child inlets of a [`WyrdVariantPlan`] into [`ParquetVariant`] batches.
///
/// Mirrors `vortex-scan`'s `PackSource` coalescing state machine: waits only for inlets that
/// still have room and fewer rows than the longest front batch, guaranteeing progress and
/// deadlock freedom even on 1-lane execution.
struct VariantPackSource {
    present: [bool; TYPED_VALUE_SLOT + 1],
    states: Vec<InletState>,
    queued: Vec<Queued>,
    waiting: Vec<usize>,
    ended: usize,
}

impl VariantPackSource {
    fn new(present: [bool; TYPED_VALUE_SLOT + 1]) -> Self {
        let inlets = present.iter().filter(|flag| **flag).count();
        Self {
            present,
            states: vec![InletState::Waiting; inlets],
            queued: vec![Queued::default(); inlets],
            waiting: (0..inlets).collect(),
            ended: 0,
        }
    }

    fn observe(&mut self, index: usize, inlet: &mut Inlet<'_>) {
        self.queued[index] = Queued {
            front: inlet.peek_mut().map_or(0, |front| front.len()),
            rows: inlet.rows(),
            room: !inlet.closed() && !inlet.full(),
        };
        self.ended -= usize::from(matches!(self.states[index], InletState::Ended));
        self.states[index] = if !inlet.is_empty() {
            self.waiting.retain(|&i| i != index);
            InletState::Ready
        } else if inlet.closed() {
            self.waiting.retain(|&i| i != index);
            self.ended += 1;
            InletState::Ended
        } else {
            if !self.waiting.contains(&index) {
                self.waiting.push(index);
            }
            InletState::Waiting
        };
    }

    fn longest_front(&self) -> usize {
        self.queued
            .iter()
            .map(|queued| queued.front)
            .max()
            .unwrap_or(0)
    }
}

impl Source for VariantPackSource {
    fn ready(&mut self, cx: &mut Cx<'_>) -> VortexResult<SourceReady> {
        while let Some(index) = cx.changed_inlet() {
            self.observe(index, &mut cx.inlet(index));
        }
        let available = self.states.len() - self.waiting.len() - self.ended;
        vortex_ensure!(
            self.ended == 0 || available == 0,
            "WyrdVariantPlan children ended at different rows"
        );
        if let Some(&index) = self.waiting.last() {
            return Ok(SourceReady::Blocked(SourceBlocked::Inlet(index)));
        }
        let longest = self.longest_front();
        Ok(
            match self
                .queued
                .iter()
                .position(|queued| queued.room && queued.rows < longest)
            {
                Some(index) => SourceReady::Blocked(SourceBlocked::Inlet(index)),
                None => SourceReady::Ready,
            },
        )
    }
}

impl Operator for VariantPackSource {
    fn compute(&mut self, _input: Input, cx: &mut Cx<'_>) -> VortexResult<Step> {
        if self.ended == self.states.len() {
            return Ok(Step::End);
        }
        vortex_ensure!(
            self.waiting.is_empty() && self.ended == 0,
            "WyrdVariantPlan computed before every inlet was ready"
        );
        let len = self
            .queued
            .iter()
            .map(|queued| queued.rows)
            .fold(self.longest_front(), usize::min);

        let mut arrays = Vec::with_capacity(self.states.len());
        for index in 0..self.states.len() {
            let mut inlet = cx.inlet(index);
            let array = take_rows(&mut inlet, len)?;
            self.observe(index, &mut inlet);
            arrays.push(array);
        }

        let mut iter = arrays.into_iter();
        let validity = if self.present[VALIDITY_SLOT] {
            Validity::Array(
                iter.next()
                    .ok_or_else(|| vortex_err!("missing validity batch"))?,
            )
        } else {
            Validity::NonNullable
        };
        let metadata = iter
            .next()
            .ok_or_else(|| vortex_err!("missing metadata batch"))?;
        let value = if self.present[VALUE_SLOT] {
            Some(
                iter.next()
                    .ok_or_else(|| vortex_err!("missing value batch"))?,
            )
        } else {
            None
        };
        let typed_value = if self.present[TYPED_VALUE_SLOT] {
            Some(
                iter.next()
                    .ok_or_else(|| vortex_err!("missing typed_value batch"))?,
            )
        } else {
            None
        };

        let variant = ParquetVariant::try_new(validity, metadata, value, typed_value)?.into_array();
        Ok(Step::Final(variant))
    }
}

/// Takes exactly `len` rows from `inlet`, slicing the front batch or concatenating across
/// multiple queued batches when child chunk boundaries differ.
fn take_rows(inlet: &mut Inlet<'_>, len: usize) -> VortexResult<ArrayRef> {
    if let Some(front) = inlet.peek_mut() {
        if front.len() == len {
            return inlet
                .take()
                .ok_or_else(|| vortex_err!("inlet unexpectedly empty"));
        }
        if front.len() > len {
            let head = front.slice(0..len)?;
            *front = front.slice(len..front.len())?;
            return Ok(head);
        }
    }

    let mut chunks = Vec::new();
    let mut remaining = len;
    while remaining > 0 {
        let Some(front) = inlet.peek_mut() else {
            vortex_bail!("inlet ran out of rows with {remaining} remaining");
        };
        if front.len() <= remaining {
            remaining -= front.len();
            let batch = inlet
                .take()
                .ok_or_else(|| vortex_err!("inlet unexpectedly empty"))?;
            chunks.push(batch);
        } else {
            let head = front.slice(0..remaining)?;
            *front = front.slice(remaining..front.len())?;
            chunks.push(head);
            remaining = 0;
        }
    }
    let dtype = chunks[0].dtype().clone();
    Ok(ChunkedArray::try_new(chunks, dtype)?.into_array())
}

/// Execution phase of [`DirectTypedSource`].
enum DirectTypedPhase {
    /// Draining inlet 0 (the metadata-only `AllNull` residual proof) to decide whether the
    /// direct typed-read path is valid for this split.
    CheckingResiduals,
    /// Stepping the chosen nested [`Scan`] (`direct_plan` when all residuals are proven all-null,
    /// or `fallback_plan` otherwise) non-blockingly via `cx.request_read` / `cx.take_segment`.
    Running(Box<Scan>),
}

/// Non-blocking V2 pipeline source that evaluates a metadata-only path-local residual `AllNull`
/// proof on inlet 0 and then runs either `direct_plan` (skipping `metadata` and residual `value`
/// reads) or `fallback_plan` via a nested [`Scan`] state machine.
struct DirectTypedSource {
    direct_plan: PlanRef,
    fallback_plan: LazyFallbackPlan,
    rows: Range<u64>,
    mask: Mask,
    residuals_all_null: bool,
    phase: DirectTypedPhase,
    pending_reads: HashMap<SegmentId, VecDeque<ReadId>>,
    ready_outputs: VecDeque<ArrayRef>,
    sub_done: bool,
}

impl DirectTypedSource {
    /// Creates a [`DirectTypedSource`] positioned in the initial
    /// residual-checking phase for `rows` and `mask`, deferring
    /// `fallback_plan` construction until a non-null residual proves the
    /// direct path cannot answer the scan.
    fn new(
        direct_plan: PlanRef,
        fallback_plan: LazyFallbackPlan,
        rows: Range<u64>,
        mask: Mask,
    ) -> Self {
        Self {
            direct_plan,
            fallback_plan,
            rows,
            mask,
            residuals_all_null: true,
            phase: DirectTypedPhase::CheckingResiduals,
            pending_reads: HashMap::new(),
            ready_outputs: VecDeque::new(),
            sub_done: false,
        }
    }

    fn take_pending_read(&mut self, segment_id: SegmentId) -> Option<ReadId> {
        let queue = self.pending_reads.get_mut(&segment_id)?;
        let read_id = queue.pop_front();
        if queue.is_empty() {
            self.pending_reads.remove(&segment_id);
        }
        read_id
    }
}

impl Source for DirectTypedSource {
    fn ready(&mut self, cx: &mut Cx<'_>) -> VortexResult<SourceReady> {
        // Phase 1: Drain the metadata-only residual AllNull proof from inlet 0.
        if matches!(self.phase, DirectTypedPhase::CheckingResiduals) {
            loop {
                let batch = {
                    let mut inlet = cx.inlet(0);
                    if let Some(batch) = inlet.take() {
                        Some(batch)
                    } else if inlet.closed() {
                        None
                    } else {
                        return Ok(SourceReady::Blocked(SourceBlocked::Inlet(0)));
                    }
                };
                if let Some(batch) = batch {
                    if self.residuals_all_null {
                        let all_null = batch.fill_null(false)?.execute::<Mask>(cx.exec())?;
                        if !all_null.all_true() {
                            self.residuals_all_null = false;
                        }
                    }
                } else {
                    let chosen = if self.residuals_all_null {
                        self.direct_plan.clone()
                    } else {
                        self.fallback_plan.get_or_build(cx.session())?
                    };
                    let scan = Scan::try_new(
                        cx.session().clone(),
                        chosen,
                        vec![Split {
                            rows: self.rows.clone(),
                            mask: self.mask.clone(),
                        }],
                    )?;
                    self.phase = DirectTypedPhase::Running(Box::new(scan));
                    break;
                }
            }
        }

        // Phase 2: Deliver any arrived segments to the nested Scan and step it until it emits
        // an output batch, completes, or needs I/O.
        while let Some((seg_id, buf)) = cx.take_segment() {
            if let Some(read_id) = self.take_pending_read(seg_id)
                && let DirectTypedPhase::Running(sub_scan) = &mut self.phase
            {
                sub_scan.deliver(read_id, buf)?;
            }
        }

        if !self.ready_outputs.is_empty() || self.sub_done {
            return Ok(SourceReady::Ready);
        }

        let DirectTypedPhase::Running(sub_scan) = &mut self.phase else {
            return Ok(SourceReady::Ready);
        };

        let mut queued_read = false;
        loop {
            match sub_scan.step()? {
                Turn::Read(req) => {
                    self.pending_reads
                        .entry(req.segment_id)
                        .or_default()
                        .push_back(req.id);
                    cx.request_read(req.segment_id);
                    queued_read = true;
                }
                Turn::Output(_split, batch) => {
                    self.ready_outputs.push_back(batch);
                    return Ok(if queued_read {
                        // Satisfy vortex-scan's contract: any ready() call that queues reads
                        // must return Blocked(Io) so the driver dispatches those reads.
                        SourceReady::Blocked(SourceBlocked::Io)
                    } else {
                        SourceReady::Ready
                    });
                }
                Turn::Waiting => {
                    return Ok(SourceReady::Blocked(SourceBlocked::Io));
                }
                Turn::Done => {
                    self.sub_done = true;
                    return Ok(if queued_read {
                        SourceReady::Blocked(SourceBlocked::Io)
                    } else {
                        SourceReady::Ready
                    });
                }
            }
        }
    }
}

impl Operator for DirectTypedSource {
    fn compute(&mut self, _input: Input, _cx: &mut Cx<'_>) -> VortexResult<Step> {
        if let Some(batch) = self.ready_outputs.pop_front() {
            return Ok(if self.ready_outputs.is_empty() {
                Step::Final(batch)
            } else {
                Step::More(batch)
            });
        }
        if self.sub_done {
            return Ok(Step::End);
        }
        vortex_bail!("DirectTypedSource computed without a ready batch or completion")
    }
}
