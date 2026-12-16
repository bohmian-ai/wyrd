// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Reader for the `wyrd.variant.v1` layout.

use std::any::Any;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::BitAnd;
use std::ops::BitOr;
use std::ops::Range;
use std::sync::Arc;

use arrow_schema::DataType;
use arrow_schema::Field as ArrowField;
use datafusion::functions_variant::get::VariantGetPath;
use datafusion::functions_variant::get::VariantPathStep;
use futures_util::FutureExt;
use futures_util::try_join;
use vortex::array::IntoArray;
use vortex::array::MaskFuture;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ConstantArray;
use vortex::array::arrays::StructArray;
use vortex::array::builtins::ArrayBuiltins;
use vortex::array::dtype::DType;
use vortex::array::dtype::Field;
use vortex::array::dtype::FieldMask;
use vortex::array::dtype::FieldNames;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::PType;
use vortex::array::scalar::Scalar;
use vortex::array::scalar_fn::builtin::boolean::Boolean;
use vortex::array::scalar_fn::builtin::cast::Cast;
use vortex::array::scalar_fn::builtin::compare::Compare;
use vortex::array::scalar_fn::builtin::is_not_null::IsNotNull;
use vortex::array::scalar_fn::builtin::literal::Literal;
use vortex::array::scalar_fn::builtin::not::Not;
use vortex::array::scalar_fn::builtin::operators::BooleanOperator;
use vortex::array::scalar_fn::builtin::operators::CompareOperator;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_err;
use vortex::expr::ArrayExprExt;
use vortex::expr::BoundExpression;
use vortex::expr::Expression;
use vortex::expr::ScalarFnExprExt;
use vortex::expr::cast;
use vortex::expr::compare;
use vortex::expr::get_item;
use vortex::expr::is_not_null;
use vortex::expr::lit;
use vortex::expr::mask;
use vortex::expr::or;
use vortex::expr::pack;
use vortex::expr::root;
use vortex::functions::between::Between;
use vortex::functions::expr::is_null;
use vortex::functions::is_null::IsNull;
use vortex::functions::list_contains::ListContains;
use vortex::functions::variant_get::VariantGet;
use vortex::functions::variant_get::VariantPathElement;
use vortex::layout::ArrayFuture;
use vortex::layout::LayoutReader;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutReaderRef;
use vortex::layout::RowSplits;
use vortex::layout::SplitRange;
use vortex::layout::segments::SegmentSource;
use vortex::mask::Mask;
use vortex::session::VortexSession;

use crate::vortex::variant::TYPED_VALUE_SLOT;
use crate::vortex::variant::VALIDITY_SLOT;
use crate::vortex::variant::VALUE_SLOT;
use crate::vortex::variant::WyrdVariantLayout;
use crate::vortex::variant::get::WyrdVariantGet;
use crate::vortex::variant::get::path_keys;

/// Reader for [`WyrdVariantLayout`].
///
/// A projection whose every use of the Variant reads a literal path, through Vortex's
/// [`VariantGet`] or [`WyrdVariantGet`], reads the outer validity, the metadata and only the
/// storage paths that DataFusion's [`VariantGetPath::required_storage_paths`] names for that path,
/// requesting only the named `typed_value` fields at every depth. Any other projection reads every
/// child and rebuilds the complete column.
#[derive(Clone)]
pub struct VariantReader {
    layout: WyrdVariantLayout,
    name: Arc<str>,
    session: VortexSession,
    validity: Option<LayoutReaderRef>,
    metadata: LayoutReaderRef,
    value: Option<LayoutReaderRef>,
    typed_value: Option<LayoutReaderRef>,
}

/// The storage a projection reads below one struct node: all of it, or only some named fields.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Paths {
    /// The whole node.
    Whole,
    /// Only these fields, each read as far as its own [`Paths`].
    Fields(BTreeMap<String, Paths>),
}

impl Paths {
    /// Also read `path` below this node; an empty path reads the whole node.
    pub(super) fn insert(&mut self, path: &[String]) {
        let Self::Fields(fields) = self else {
            return;
        };
        match path.split_first() {
            None => *self = Self::Whole,
            Some((name, rest)) => fields
                .entry(name.clone())
                .or_insert_with(|| Self::Fields(BTreeMap::new()))
                .insert(rest),
        }
    }

    /// The paths below field `name`, if it is read.
    pub(super) fn field(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Whole => Some(self),
            Self::Fields(fields) => fields.get(name),
        }
    }
}

/// One shredded leaf below `typed_value`: its enclosing `{value?, typed_value}` struct path, its
/// `typed_value` field path, optional path-local residual `value` field path, and leaf dtype.
pub(super) struct ShreddedLeaf {
    pub(super) struct_path: Vec<String>,
    pub(super) typed_path: Vec<String>,
    pub(super) residual_path: Option<Vec<String>>,
    pub(super) leaf_dtype: DType,
}

/// Rewritten Vortex expression over `typed_value` (with and without an outer validity wrapper)
/// that is exact whenever every path-local residual in `residuals` is proven all-null on the
/// evaluated row range.
pub(super) struct DirectTypedPlan {
    pub(super) expr_no_validity: Expression,
    pub(super) expr_with_validity: Expression,
    pub(super) residuals: Vec<Vec<String>>,
    pub(super) typed_paths: Paths,
}

impl VariantReader {
    pub(super) fn try_new(
        layout: WyrdVariantLayout,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<Self> {
        let child = |slot: usize, child_name: &str| -> VortexResult<Option<LayoutReaderRef>> {
            layout
                .slot(slot)?
                .map(|child| {
                    child.new_reader(
                        format!("{name}.{child_name}").into(),
                        Arc::clone(&segment_source),
                        &session,
                        ctx,
                    )
                })
                .transpose()
        };
        let validity = child(VALIDITY_SLOT, "validity")?;
        let metadata = layout
            .children()
            // Metadata is always present, after the validity child when the Variant is nullable.
            .child(
                usize::from(layout.dtype().is_nullable()),
                &DType::Binary(Nullability::NonNullable),
            )?
            .new_reader(
                format!("{name}.metadata").into(),
                Arc::clone(&segment_source),
                &session,
                ctx,
            )?;
        let value = child(VALUE_SLOT, "value")?;
        let typed_value = child(TYPED_VALUE_SLOT, "typed_value")?;
        Ok(Self {
            layout,
            name,
            session,
            validity,
            metadata,
            value,
            typed_value,
        })
    }

    /// The storage paths `expr` reads, or [`Paths::Whole`] when it uses the Variant other than
    /// through literal-path extractions.
    fn paths_for(&self, expr: &BoundExpression) -> Paths {
        let Ok(storage) = self.storage_type() else {
            return Paths::Whole;
        };
        let mut paths = Paths::Fields(BTreeMap::new());
        collect_paths(expr, &storage, &mut paths);
        paths
    }

    /// The Arrow type of the column's Parquet Variant storage, which is what DataFusion computes
    /// required storage paths against.
    fn storage_type(&self) -> VortexResult<DataType> {
        let mut fields = vec![ArrowField::new("metadata", DataType::BinaryView, false)];
        if self.value.is_some() {
            fields.push(ArrowField::new("value", DataType::BinaryView, true));
        }
        if let Some(typed_value) = self.layout.typed_value() {
            fields.push(
                self.session
                    .arrow()
                    .to_arrow_field("typed_value", typed_value)?,
            );
        }
        Ok(DataType::Struct(fields.into()))
    }

    /// Resolves `path` against `self.layout.typed_value()` when every key step is shredded as an
    /// object down to the final key's `{value?, typed_value}` struct.
    fn shredded_leaf(&self, path: &VariantGetPath) -> Option<ShreddedLeaf> {
        shredded_leaf_in(self.layout.typed_value()?, path)
    }

    /// Attempts to rewrite `expr` so that every Variant access runs directly over shredded
    /// `typed_value` leaves natively in Vortex without reading `metadata` or any residual `value`,
    /// valid whenever every collected path-local residual is all-null on the evaluated range.
    fn direct_typed_plan(&self, expr: &BoundExpression) -> Option<DirectTypedPlan> {
        direct_typed_plan_for(self.layout.typed_value()?, expr)
    }

    /// Returns whether every path-local residual in `residuals` is proven all-null across
    /// `row_range` using zone-map statistics alone (without reading residual data segments).
    async fn residuals_all_null(
        &self,
        typed_value: &LayoutReaderRef,
        row_range: &Range<u64>,
        len: usize,
        residuals: &[Vec<String>],
    ) -> VortexResult<bool> {
        for residual_path in residuals {
            let pred = is_not_null(field_expr(residual_path)).bind(typed_value.dtype())?;
            let mask = typed_value
                .pruning_evaluation(row_range, &pred, Mask::new_true(len))?
                .await?;
            if !mask.all_false() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns whether the Variant column's outer row validity is proven all-true across `row_range`
    /// without reading validity data segments.
    async fn outer_validity_all_true(
        &self,
        row_range: &Range<u64>,
        len: usize,
    ) -> VortexResult<bool> {
        let Some(validity) = &self.validity else {
            return Ok(true);
        };
        if self.layout.null_count() == Some(0) {
            return Ok(true);
        }
        let pred = compare(CompareOperator::Eq, root(), lit(false)).bind(validity.dtype())?;
        let mask = validity
            .pruning_evaluation(row_range, &pred, Mask::new_true(len))?
            .await?;
        Ok(mask.all_false())
    }

    /// Evaluates a verified [`DirectTypedPlan`] natively in Vortex over `typed_value` (and outer
    /// `validity` only when outer nulls cannot be ruled out), skipping `metadata` and all residual
    /// `value` reads and avoiding any Arrow round-trip.
    async fn eval_direct_typed(
        &self,
        typed_value: &LayoutReaderRef,
        row_range: &Range<u64>,
        len: usize,
        mask: MaskFuture,
        plan: DirectTypedPlan,
    ) -> VortexResult<vortex::array::ArrayRef> {
        if self.outer_validity_all_true(row_range, len).await? {
            let bound = plan.expr_no_validity.bind(typed_value.dtype())?;
            return typed_value
                .projection_evaluation(row_range, &bound, mask)?
                .await;
        }
        let Some(validity) = &self.validity else {
            let bound = plan.expr_no_validity.bind(typed_value.dtype())?;
            return typed_value
                .projection_evaluation(row_range, &bound, mask)?
                .await;
        };
        let valid_fut = validity.projection_evaluation(
            row_range,
            &root().bind(validity.dtype())?,
            mask.clone(),
        )?;
        let pruned_typed =
            pruned(root(), typed_value.dtype(), &plan.typed_paths).bind(typed_value.dtype())?;
        let typed_fut = typed_value.projection_evaluation(row_range, &pruned_typed, mask)?;
        let (valid_arr, typed_arr) = try_join!(valid_fut, typed_fut)?;
        let out_len = valid_arr.len();
        let pair = StructArray::try_new(
            FieldNames::from(["valid", "typed"]),
            vec![valid_arr, typed_arr],
            out_len,
            Validity::NonNullable,
        )?
        .into_array();
        let bound = plan.expr_with_validity.bind(pair.dtype())?;
        pair.apply_bound(&bound)
    }

    fn project(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<ArrayFuture> {
        if let (Some(typed_value), Some(plan)) = (&self.typed_value, self.direct_typed_plan(expr)) {
            let row_range = row_range.clone();
            let reader = self.clone();
            let expr = expr.clone();
            let typed_value = Arc::clone(typed_value);
            return Ok(async move {
                let len = usize::try_from(row_range.end - row_range.start)
                    .map_err(|_| vortex_err!("Variant row range length exceeds usize"))?;
                if reader
                    .residuals_all_null(&typed_value, &row_range, len, &plan.residuals)
                    .await?
                {
                    return reader
                        .eval_direct_typed(&typed_value, &row_range, len, mask, plan)
                        .await;
                }
                reader.project_full(&row_range, &expr, mask)?.await
            }
            .boxed());
        }
        self.project_full(row_range, expr, mask)
    }

    /// Standard Variant projection path: reads outer validity, `metadata`, and the storage paths
    /// required by `expr`, then rebuilds a `ParquetVariant` and applies `expr`.
    fn project_full(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<ArrayFuture> {
        let paths = self.paths_for(expr);
        let read_value = self
            .value
            .as_ref()
            .filter(|_| paths.field("value").is_some());
        let typed_paths = self
            .typed_value
            .as_ref()
            .and_then(|reader| Some((reader, paths.field("typed_value")?)));
        let (read_value, typed_value) = if read_value.is_none() && typed_paths.is_none() {
            // Storage needs a residual or a typed_value, so read the complete column.
            (
                self.value.as_ref(),
                self.typed_value
                    .as_ref()
                    .map(|reader| (reader, &Paths::Whole)),
            )
        } else {
            (read_value, typed_paths)
        };

        let read = |reader: &LayoutReaderRef, expr: BoundExpression| {
            reader.projection_evaluation(row_range, &expr, mask.clone())
        };
        let validity = self
            .validity
            .as_ref()
            .map(|reader| read(reader, root().bind(reader.dtype())?))
            .transpose()?;
        let metadata = read(&self.metadata, root().bind(self.metadata.dtype())?)?;
        let value = read_value
            .map(|reader| read(reader, root().bind(reader.dtype())?))
            .transpose()?;
        let typed_value = typed_value
            .map(|(reader, paths)| {
                read(
                    reader,
                    pruned(root(), reader.dtype(), paths).bind(reader.dtype())?,
                )
            })
            .transpose()?;

        let nullability = self.layout.dtype().nullability();
        let has_value = self.value.is_some();
        let expr = expr.clone();
        Ok(async move {
            let validity = match validity {
                Some(validity) => Validity::Array(validity.await?),
                None => Validity::from(nullability),
            };
            let metadata = metadata.await?;
            // An unread residual is all null rather than absent: Arrow's extraction treats storage
            // without a residual as perfectly shredded, which a column with a residual is not.
            let value = match value {
                Some(value) => Some(value.await?),
                None if has_value => Some(
                    ConstantArray::new(
                        Scalar::null(DType::Binary(Nullability::Nullable)),
                        metadata.len(),
                    )
                    .into_array(),
                ),
                None => None,
            };
            let typed_value = match typed_value {
                Some(typed_value) => Some(typed_value.await?),
                None => None,
            };
            ParquetVariant::try_new(validity, metadata, value, typed_value)?
                .into_array()
                .apply_bound(&expr)
        }
        .boxed())
    }

    /// Resolves `operand` (`variant_get_text(root, path)` with an optional `CAST`) to
    /// `(value_expr, residual_expr)` over the `typed_value` child when the path is shredded and
    /// comparing the typed leaf directly preserves the function's result and order.
    ///
    /// Any cast targets `target.as_nullable()` so pruning evaluation over an all-null `typed_value`
    /// zone never fails on a non-nullable cast target.
    fn typed_operand(&self, operand: &BoundExpression) -> Option<(Expression, Option<Expression>)> {
        let (call, target) = match operand.as_opt::<Cast>() {
            Some(target) => (operand.child(0), Some(target)),
            None => (operand, None),
        };
        let (path, true) = extract_variant_get(call)? else {
            return None;
        };
        let leaf = self.shredded_leaf(&path)?;
        let typed = field_expr(&leaf.typed_path);
        let value = match (target, &leaf.leaf_dtype) {
            (None, DType::Utf8(_)) => typed,
            (Some(target), leaf_dtype) if direct_cast_compatible(leaf_dtype, target) => {
                cast(typed, target.as_nullable())
            }
            _ => return None,
        };
        let residual = leaf.residual_path.as_deref().map(field_expr);
        Some((value, residual))
    }

    /// `expr` as a leaf predicate over the `typed_value` child whose statistics prune as
    /// DataFusion's Parquet pruning prunes a row group for it, or `None` when they cannot.
    ///
    /// Supports `Compare`, `Between`, and `ListContains` (`IN`) over a shredded
    /// [`VariantGetPath::text_stored_value`] leaf. Wherever the leaf's residual `value` is null
    /// the function returns the leaf as text, so each leaf predicate is guarded by
    /// `OR residual IS NOT NULL`, which a zone fails only when its residual is all null.
    fn typed_predicate(&self, expr: &BoundExpression) -> Option<Expression> {
        let guard = |leaf_pred: Expression, residual: Option<Expression>| match residual {
            Some(residual) => or(leaf_pred, is_not_null(residual)),
            None => leaf_pred,
        };
        if let Some(&operator) = expr.as_opt::<Compare>() {
            let (operand, operator, literal) = match (
                expr.child(0).as_opt::<Literal>(),
                expr.child(1).as_opt::<Literal>(),
            ) {
                (None, Some(literal)) => (expr.child(0), operator, literal),
                (Some(literal), None) => (expr.child(1), operator.swap(), literal),
                _ => return None,
            };
            let (value, residual) = self.typed_operand(operand)?;
            return Some(guard(
                compare(operator, value, lit(literal.clone())),
                residual,
            ));
        }
        if let Some(options) = expr.as_opt::<Between>() {
            let lower = expr.child(1).as_opt::<Literal>()?;
            let upper = expr.child(2).as_opt::<Literal>()?;
            let (value, residual) = self.typed_operand(expr.child(0))?;
            return Some(guard(
                Between.new_expr(
                    options.clone(),
                    [value, lit(lower.clone()), lit(upper.clone())],
                ),
                residual,
            ));
        }
        if let Some(&options) = expr.as_opt::<ListContains>() {
            let list = expr.child(0);
            if !list.children().is_empty() || list.is_root() {
                return None;
            }
            let list_expr = Expression::try_new(list.as_scalar()?.clone(), []).ok()?;
            let (value, residual) = self.typed_operand(expr.child(1))?;
            return Some(guard(
                ListContains.new_expr(options, [list_expr, value]),
                residual,
            ));
        }
        None
    }

    /// Evaluates zone-map pruning for `IS NOT NULL(target)` (or `NOT(IS NULL(target))`),
    /// supporting the Variant root itself as well as `variant_get` and `variant_get_text` over
    /// any shredded leaf.
    fn prune_is_not_null(
        &self,
        row_range: &Range<u64>,
        target: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        if target.is_root() {
            return match &self.validity {
                Some(validity) => validity.pruning_evaluation(
                    row_range,
                    &compare(CompareOperator::Eq, root(), lit(true)).bind(validity.dtype())?,
                    mask,
                ),
                None => Ok(MaskFuture::ready(mask)),
            };
        }
        let Some((path, text)) = extract_variant_get(target) else {
            return Ok(MaskFuture::ready(mask));
        };
        let (Some(typed_value), Some(leaf)) = (&self.typed_value, self.shredded_leaf(&path)) else {
            return Ok(MaskFuture::ready(mask));
        };
        let inner = if text {
            let typed = field_expr(&leaf.typed_path);
            let pred = match &leaf.residual_path {
                Some(residual) => or(is_not_null(typed), is_not_null(field_expr(residual))),
                None => is_not_null(typed),
            };
            typed_value.pruning_evaluation(
                row_range,
                &pred.bind(typed_value.dtype())?,
                mask.clone(),
            )?
        } else {
            // For `variant_get`, an absent shredded key in a valid object yields `Variant::Null`
            // (non-null Variant), so only null ancestor structs or outer SQL NULLs prune.
            MaskFuture::ready(mask.clone())
        };
        match &self.validity {
            Some(validity) if self.layout.null_count() != Some(0) => {
                let outer = validity.pruning_evaluation(
                    row_range,
                    &compare(CompareOperator::Eq, root(), lit(true)).bind(validity.dtype())?,
                    mask.clone(),
                )?;
                Ok(MaskFuture::new(mask.len(), async move {
                    let (outer, inner) = try_join!(outer, inner)?;
                    Ok(outer.bitand(&inner))
                }))
            }
            _ => Ok(inner),
        }
    }

    /// Evaluates zone-map pruning for `IS NULL(target)` (or `NOT(IS NOT NULL(target))`),
    /// supporting the Variant root itself as well as `variant_get` and `variant_get_text` over
    /// any shredded leaf.
    ///
    /// A zone is pruned only when every outer row is non-null AND the shredded target (`typed_value`
    /// for `variant_get_text`, or the leaf struct for `variant_get`) is non-null for every row in
    /// the zone.
    fn prune_is_null(
        &self,
        row_range: &Range<u64>,
        target: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        if target.is_root() {
            return match &self.validity {
                Some(validity) => validity.pruning_evaluation(
                    row_range,
                    &compare(CompareOperator::Eq, root(), lit(false)).bind(validity.dtype())?,
                    mask,
                ),
                None => Ok(MaskFuture::ready(Mask::new_false(mask.len()))),
            };
        }
        let Some((path, _text)) = extract_variant_get(target) else {
            return Ok(MaskFuture::ready(mask));
        };
        let (Some(typed_value), Some(leaf)) = (&self.typed_value, self.shredded_leaf(&path)) else {
            return Ok(MaskFuture::ready(mask));
        };
        // A zone where every row has a non-null shredded `typed_value` leaf (and non-null outer
        // validity) is guaranteed non-null for both `variant_get` and `variant_get_text`.
        let typed = field_expr(&leaf.typed_path);
        let inner = typed_value.pruning_evaluation(
            row_range,
            &is_null(typed).bind(typed_value.dtype())?,
            mask.clone(),
        )?;
        match &self.validity {
            Some(validity) if self.layout.null_count() != Some(0) => {
                let outer = validity.pruning_evaluation(
                    row_range,
                    &compare(CompareOperator::Eq, root(), lit(false)).bind(validity.dtype())?,
                    mask.clone(),
                )?;
                Ok(MaskFuture::new(mask.len(), async move {
                    let (outer, inner) = try_join!(outer, inner)?;
                    Ok(outer.bitor(&inner))
                }))
            }
            _ => Ok(inner),
        }
    }

    fn children(&self) -> impl Iterator<Item = &LayoutReaderRef> {
        self.validity
            .iter()
            .chain([&self.metadata])
            .chain(self.value.iter())
            .chain(self.typed_value.iter())
    }
}

/// Resolves `path` against a Variant `typed_value` struct dtype when every key step is shredded
/// as an object down to the final key's `{value?, typed_value}` struct.
pub(super) fn shredded_leaf_in(typed_value: &DType, path: &VariantGetPath) -> Option<ShreddedLeaf> {
    let keys = path_keys(path)?;
    let (last, parents) = keys.split_last()?;
    let mut current = typed_value.clone();
    let mut prefix = Vec::with_capacity(keys.len() * 2);
    for parent in parents {
        let child = current.as_struct_fields_opt()?.field(parent)?;
        current = child.as_struct_fields_opt()?.field("typed_value")?;
        prefix.push((*parent).to_owned());
        prefix.push("typed_value".to_owned());
    }
    let leaf_field = current.as_struct_fields_opt()?.field(last)?;
    let leaf_struct = leaf_field.as_struct_fields_opt()?;
    let leaf_dtype = leaf_struct.field("typed_value")?;
    let has_residual = leaf_struct.find("value").is_some();
    prefix.push((*last).to_owned());
    let struct_path = prefix.clone();
    let mut typed_path = prefix.clone();
    typed_path.push("typed_value".to_owned());
    let residual_path = has_residual.then(|| {
        let mut residual = prefix;
        residual.push("value".to_owned());
        residual
    });
    Some(ShreddedLeaf {
        struct_path,
        typed_path,
        residual_path,
        leaf_dtype,
    })
}

/// Attempts to rewrite `expr` so that every Variant access runs directly over shredded
/// `typed_value` leaves natively in Vortex without reading `metadata` or any residual `value`,
/// valid whenever every collected path-local residual is all-null on the evaluated range.
///
/// Shared by V1 ([`VariantReader`]) and V2 ([`super::plan::WyrdVariantPlanVTable`]) so both scan
/// engines preserve identical JSON-null, SQL-null, and absent-key semantics.
pub(super) fn direct_typed_plan_for(
    typed_dtype: &DType,
    expr: &BoundExpression,
) -> Option<DirectTypedPlan> {
    let mut residuals = BTreeSet::new();
    let mut typed_paths = Paths::Fields(BTreeMap::new());
    let no_validity_base = root();
    let with_validity_base = get_item("typed", root());
    let outer_valid = get_item("valid", root());

    let (expr_no_validity, expr_with_validity) = rewrite_to_typed_in(
        typed_dtype,
        expr,
        &no_validity_base,
        &with_validity_base,
        &outer_valid,
        &mut residuals,
        &mut typed_paths,
    )?;
    Some(DirectTypedPlan {
        expr_no_validity,
        expr_with_validity,
        residuals: residuals.into_iter().collect(),
        typed_paths,
    })
}

/// Recursively rewrites `expr` into `(expr_no_validity, expr_with_validity)` over shredded
/// `typed_value` leaves of `typed_dtype`, returning `None` if any sub-expression needs `metadata`
/// or a residual value.
fn rewrite_to_typed_in(
    typed_dtype: &DType,
    expr: &BoundExpression,
    no_valid_base: &Expression,
    with_valid_base: &Expression,
    outer_valid: &Expression,
    residuals: &mut BTreeSet<Vec<String>>,
    typed_paths: &mut Paths,
) -> Option<(Expression, Expression)> {
    if expr.is_root() {
        return None;
    }
    // `variant_get_text(root, path) IS NOT NULL` / `variant_get(root, path) IS NOT NULL`:
    // - For `variant_get_text` (`text = true`), absent keys and JSON `null` both render as SQL
    //   NULL, so when the path-local residual is all-null the predicate is
    //   `is_not_null(masked_typed_leaf)`.
    // - For `variant_get` (`text = false`), arrow-rs / DataFusion unshreds an absent shredded
    //   field inside a valid object to `Variant::Null` (non-null Variant), so only outer SQL
    //   NULL or a null ancestor struct produces SQL NULL: `is_not_null(masked_leaf_struct)`.
    if expr.is::<IsNotNull>()
        && let Some((path, text)) = extract_variant_get(expr.child(0))
    {
        let leaf = shredded_leaf_in(typed_dtype, &path)?;
        let target_path = if text {
            if let Some(residual) = leaf.residual_path {
                residuals.insert(residual);
            }
            &leaf.typed_path
        } else {
            &leaf.struct_path
        };
        typed_paths.insert(&leaf.typed_path);
        let a = is_not_null(field_expr_from(no_valid_base, target_path));
        let b = is_not_null(mask(
            field_expr_from(with_valid_base, target_path),
            outer_valid.clone(),
        ));
        return Some((a, b));
    }
    // `variant_get_text(root, path) IS NULL` / `variant_get(root, path) IS NULL`
    if expr.is::<IsNull>()
        && let Some((path, text)) = extract_variant_get(expr.child(0))
    {
        let leaf = shredded_leaf_in(typed_dtype, &path)?;
        let target_path = if text {
            if let Some(residual) = leaf.residual_path {
                residuals.insert(residual);
            }
            &leaf.typed_path
        } else {
            &leaf.struct_path
        };
        typed_paths.insert(&leaf.typed_path);
        let a = is_null(field_expr_from(no_valid_base, target_path));
        let b = is_null(mask(
            field_expr_from(with_valid_base, target_path),
            outer_valid.clone(),
        ));
        return Some((a, b));
    }
    // `CAST(variant_get_text(root, path) AS T)` for compatible shredded primitive/bool/utf8.
    if let Some(target) = expr.as_opt::<Cast>()
        && let Some((path, true)) = extract_variant_get(expr.child(0))
    {
        let leaf = shredded_leaf_in(typed_dtype, &path)?;
        if !direct_cast_compatible(&leaf.leaf_dtype, target) {
            return None;
        }
        if let Some(residual) = leaf.residual_path {
            residuals.insert(residual);
        }
        typed_paths.insert(&leaf.typed_path);
        let a = cast(
            field_expr_from(no_valid_base, &leaf.typed_path),
            target.clone(),
        );
        let b = cast(
            mask(
                field_expr_from(with_valid_base, &leaf.typed_path),
                outer_valid.clone(),
            ),
            target.clone(),
        );
        return Some((a, b));
    }
    // `variant_get_text(root, path)` over a shredded `Utf8` leaf.
    if let Some((path, text)) = extract_variant_get(expr) {
        if !text {
            return None;
        }
        let leaf = shredded_leaf_in(typed_dtype, &path)?;
        if !matches!(leaf.leaf_dtype, DType::Utf8(_)) {
            return None;
        }
        if let Some(residual) = leaf.residual_path {
            residuals.insert(residual);
        }
        typed_paths.insert(&leaf.typed_path);
        let target = DType::Utf8(Nullability::Nullable);
        let a_leaf = field_expr_from(no_valid_base, &leaf.typed_path);
        let a = if leaf.leaf_dtype == target {
            a_leaf
        } else {
            cast(a_leaf, target.clone())
        };
        let b_leaf = mask(
            field_expr_from(with_valid_base, &leaf.typed_path),
            outer_valid.clone(),
        );
        let b = cast(b_leaf, target);
        return Some((a, b));
    }

    let scalar_fn = expr.as_scalar()?;
    let mut children_no_valid = Vec::with_capacity(expr.children().len());
    let mut children_with_valid = Vec::with_capacity(expr.children().len());
    for child in expr.children() {
        let (a, b) = rewrite_to_typed_in(
            typed_dtype,
            child,
            no_valid_base,
            with_valid_base,
            outer_valid,
            residuals,
            typed_paths,
        )?;
        children_no_valid.push(a);
        children_with_valid.push(b);
    }
    let a = Expression::try_new(scalar_fn.clone(), children_no_valid).ok()?;
    let b = Expression::try_new(scalar_fn.clone(), children_with_valid).ok()?;
    Some((a, b))
}

/// Builds nested `get_item` projections along `path` starting from `root()`.
pub(super) fn field_expr(path: &[String]) -> Expression {
    field_expr_from(&root(), path)
}

/// Builds nested `get_item` projections along `path` starting from `base`.
pub(super) fn field_expr_from(base: &Expression, path: &[String]) -> Expression {
    path.iter()
        .fold(base.clone(), |expr, name| get_item(name.as_str(), expr))
}

/// Whether `CAST(variant_get_text(root, path) AS target)` over a shredded leaf of `leaf_dtype`
/// (with all-null residual) is equivalent to `CAST(leaf AS target)` in Vortex.
pub(super) fn direct_cast_compatible(leaf_dtype: &DType, target: &DType) -> bool {
    match (target, leaf_dtype) {
        (DType::Primitive(to, _), DType::Primitive(from, _)) => holds_every(*from, *to),
        (DType::Bool(_), DType::Bool(_)) | (DType::Utf8(_), DType::Utf8(_)) => true,
        _ => false,
    }
}

/// Extracts `(path, text)` if `expr` is a literal-path [`WyrdVariantGet`] or Vortex
/// [`VariantGet`] directly over `root()`.
pub(super) fn extract_variant_get(expr: &BoundExpression) -> Option<(VariantGetPath, bool)> {
    if !expr
        .children()
        .first()
        .is_some_and(BoundExpression::is_root)
    {
        return None;
    }
    if let Some(options) = expr.as_opt::<WyrdVariantGet>() {
        return Some((options.path().clone(), options.text()));
    }
    let options = expr.as_opt::<VariantGet>()?;
    let steps = options
        .path()
        .elements()
        .iter()
        .map(|element| match element {
            VariantPathElement::Field(key) => Some(VariantPathStep::Key(key.to_string())),
            VariantPathElement::Index(index) => {
                i64::try_from(*index).ok().map(VariantPathStep::Index)
            }
        })
        .collect::<Option<Vec<_>>>()?;
    Some((VariantGetPath::new(steps)?, false))
}

/// Whether integer type `to` holds every value of integer type `from`.
fn holds_every(from: PType, to: PType) -> bool {
    from.is_int()
        && to.is_int()
        && if from.is_signed_int() == to.is_signed_int() {
            to.byte_width() >= from.byte_width()
        } else {
            from.is_unsigned_int() && to.byte_width() > from.byte_width()
        }
}

/// Add to `paths` the storage paths, against Arrow `storage`, of every use of the Variant root in
/// `expr`: a literal-path extraction reads DataFusion's required storage paths for that path, and
/// any other use reads the whole column.
pub(super) fn collect_paths(expr: &BoundExpression, storage: &DataType, paths: &mut Paths) {
    if expr.is_root() {
        paths.insert(&[]);
        return;
    }
    if let Some((path, _text)) = extract_variant_get(expr) {
        for required in path.required_storage_paths(storage) {
            paths.insert(&required);
        }
        return;
    }
    for child in expr.children() {
        collect_paths(child, storage, paths);
    }
}

/// `expr`, a value of `dtype`, with only the struct fields `paths` reads at every depth, keeping
/// each struct's own validity.
pub(super) fn pruned(expr: Expression, dtype: &DType, paths: &Paths) -> Expression {
    let (Paths::Fields(selected), Some(fields)) = (paths, dtype.as_struct_fields_opt()) else {
        return expr;
    };
    let kept = fields
        .names()
        .iter()
        .zip(fields.fields())
        .filter_map(|(name, field)| {
            let paths = selected.get(name.as_ref())?;
            Some((
                name.clone(),
                pruned(get_item(name.clone(), expr.clone()), &field, paths),
            ))
        })
        .collect::<Vec<_>>();
    let packed = pack(kept, dtype.nullability());
    if dtype.is_nullable() {
        mask(packed, is_not_null(expr))
    } else {
        packed
    }
}

impl LayoutReader for VariantReader {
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
        if field_mask.is_empty() {
            return Ok(());
        }
        if field_mask.iter().any(FieldMask::matches_all) {
            for child in self.children() {
                child.register_splits(&[FieldMask::All], split_range, splits)?;
            }
            return Ok(());
        }
        if field_mask.iter().any(FieldMask::matches_root) {
            if let Some(validity) = &self.validity {
                validity.register_splits(&[FieldMask::All], split_range, splits)?;
            } else {
                splits.push(split_range.root_row_range().end);
            }
        }
        for mask in field_mask {
            let Some(field) = mask.starting_field()? else {
                continue;
            };
            let Field::Name(name) = field else {
                vortex_bail!("Expected Variant child field name, got {field:?}");
            };
            let child = match name.as_ref() {
                "validity" => self.validity.as_ref(),
                "metadata" => Some(&self.metadata),
                "value" => self.value.as_ref(),
                "typed_value" => self.typed_value.as_ref(),
                other => vortex_bail!("Unknown Variant child field: {other}"),
            };
            if let Some(child) = child {
                let stepped = mask.clone().step_into()?;
                child.register_splits(&[stepped], split_range, splits)?;
            }
        }
        Ok(())
    }

    fn pruning_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        // Combine `AND`/`OR` masks recursively so compound predicates on one Variant column
        // (ranges, multi-key filters, or partially shredded conjuncts) still prune shredded leaves.
        if let Some(operator @ (BooleanOperator::And | BooleanOperator::Or)) =
            expr.as_opt::<Boolean>().copied()
        {
            let lhs = self.pruning_evaluation(row_range, expr.child(0), mask.clone())?;
            let rhs = self.pruning_evaluation(row_range, expr.child(1), mask.clone())?;
            return Ok(MaskFuture::new(mask.len(), async move {
                let (lhs, rhs) = try_join!(lhs, rhs)?;
                Ok(if operator == BooleanOperator::And {
                    lhs.bitand(&rhs)
                } else {
                    lhs.bitor(&rhs)
                })
            }));
        }

        if expr.is::<IsNotNull>() {
            return self.prune_is_not_null(row_range, expr.child(0), mask);
        }
        if expr.is::<IsNull>() {
            return self.prune_is_null(row_range, expr.child(0), mask);
        }
        if expr.is::<Not>() {
            let inner = expr.child(0);
            if inner.is::<IsNull>() {
                return self.prune_is_not_null(row_range, inner.child(0), mask);
            }
            if inner.is::<IsNotNull>() {
                return self.prune_is_null(row_range, inner.child(0), mask);
            }
        }

        // Only a predicate over a shredded leaf's stored value has statistics; the children's
        // statistics prove nothing about any other use of the Variant.
        match (&self.typed_value, self.typed_predicate(expr)) {
            (Some(typed_value), Some(predicate)) => typed_value.pruning_evaluation(
                row_range,
                &predicate.bind(typed_value.dtype())?,
                mask,
            ),
            _ => Ok(MaskFuture::ready(mask)),
        }
    }

    fn filter_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<MaskFuture> {
        let len = mask.len();
        let reader = self.clone();
        let row_range = row_range.clone();
        let expr = expr.clone();
        Ok(MaskFuture::new(len, async move {
            let mask = mask.await?;
            if mask.all_false() {
                return Ok(mask);
            }
            let predicate = reader
                .project(&row_range, &expr, MaskFuture::ready(mask.clone()))?
                .await?;
            let predicate = predicate
                .fill_null(false)?
                .execute::<Mask>(&mut reader.session.create_execution_ctx())?;
            Ok(mask.intersect_by_rank(&predicate))
        }))
    }

    fn projection_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<ArrayFuture> {
        self.project(row_range, expr, mask)
    }
}
