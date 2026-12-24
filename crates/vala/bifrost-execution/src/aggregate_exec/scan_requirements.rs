//! Physical scan requirements (hash-only and emptiness-only column IDs)
//! derived from [`super::VortexAggregateExec`].

use std::sync::Arc;

use super::key_layout::KeyLayout;

/// Returns `true` when `expr` is a non-null empty string or binary literal.
fn is_empty_str_lit(expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>) -> bool {
    let Some(lit) = (expr.as_ref() as &dyn std::any::Any)
        .downcast_ref::<datafusion::physical_expr::expressions::Literal>()
    else {
        return false;
    };
    matches!(
        lit.value(),
        datafusion::common::ScalarValue::Utf8(Some(s))
            | datafusion::common::ScalarValue::LargeUtf8(Some(s))
            | datafusion::common::ScalarValue::Utf8View(Some(s))
            if s.is_empty()
    ) || matches!(
        lit.value(),
        datafusion::common::ScalarValue::Binary(Some(b))
            | datafusion::common::ScalarValue::LargeBinary(Some(b))
            | datafusion::common::ScalarValue::BinaryView(Some(b))
            if b.is_empty()
    )
}

/// Returns `true` when `expr` is a `Column` referencing `target_idx` or
/// `target_name`.
fn is_target_col(
    expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    target_idx: usize,
    target_name: &str,
) -> bool {
    (expr.as_ref() as &dyn std::any::Any)
        .downcast_ref::<datafusion::physical_expr::expressions::Column>()
        .is_some_and(|c| c.index() == target_idx || c.name() == target_name)
}

/// Returns `true` if `expr` or any descendant references `(target_idx, target_name)`.
fn expr_refs_col(
    expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    target_idx: usize,
    target_name: &str,
) -> bool {
    if is_target_col(expr, target_idx, target_name) {
        return true;
    }
    expr.children()
        .iter()
        .any(|child| expr_refs_col(child, target_idx, target_name))
}

/// Returns `true` when every reference to `(target_idx, target_name)` inside
/// `expr` tests strictly emptiness (`= ''` / `<> ''`) or nullability
/// (`IS [NOT] NULL`), combined via boolean `AND`/`OR`/`NOT`.
fn expr_only_emptiness_or_nullability(
    expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    target_idx: usize,
    target_name: &str,
) -> bool {
    use std::any::Any;

    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, IsNotNullExpr, IsNullExpr, NotExpr};

    if !expr_refs_col(expr, target_idx, target_name) {
        return true;
    }
    if let Some(isn) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>() {
        return is_target_col(isn.arg(), target_idx, target_name);
    }
    if let Some(isnn) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>() {
        return is_target_col(isnn.arg(), target_idx, target_name);
    }
    if let Some(not) = (expr.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        return expr_only_emptiness_or_nullability(not.arg(), target_idx, target_name);
    }
    if let Some(bin) = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And | Operator::Or => {
                return expr_only_emptiness_or_nullability(bin.left(), target_idx, target_name)
                    && expr_only_emptiness_or_nullability(bin.right(), target_idx, target_name);
            }
            Operator::Eq | Operator::NotEq => {
                return (is_target_col(bin.left(), target_idx, target_name)
                    && is_empty_str_lit(bin.right()))
                    || (is_target_col(bin.right(), target_idx, target_name)
                        && is_empty_str_lit(bin.left()));
            }
            _ => return false,
        }
    }
    false
}

/// Resolves the file-schema column index for `scan_col_idx` and validates that
/// it matches `expected_type` and is not referenced by any other projection.
fn resolve_hash_only_table_col_idx(
    spec: &super::VortexAggregateSpec,
    scan_col_idx: usize,
    expected_type: &arrow::datatypes::DataType,
) -> Option<usize> {
    use arrow::datatypes::DataType;
    use datafusion::physical_expr::expressions::Column;

    let file_schema = spec.file_scan_config.file_schema();
    let num_file_cols = file_schema.fields().len();
    let proj = spec.file_scan_config.file_source().projection();
    let table_col_idx = match proj {
        None => scan_col_idx,
        Some(proj_exprs) => {
            let pexpr = proj_exprs.as_ref().get(scan_col_idx)?;
            let col = (pexpr.expr.as_ref() as &dyn std::any::Any).downcast_ref::<Column>()?;
            let idx = col.index();
            if idx >= num_file_cols || file_schema.field(idx).name() != col.name() {
                return None;
            }
            idx
        }
    };
    if table_col_idx >= num_file_cols {
        return None;
    }
    let field = file_schema.field(table_col_idx);
    if !matches!(
        field.data_type(),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) || field.data_type() != expected_type
    {
        return None;
    }
    if let Some(proj_exprs) = proj {
        for (pos, pexpr) in proj_exprs.as_ref().iter().enumerate() {
            if pos != scan_col_idx && expr_refs_col(&pexpr.expr, table_col_idx, field.name()) {
                return None;
            }
        }
    }
    Some(table_col_idx)
}

/// Returns `(pure_hash_only_col_ids, emptiness_hash_only_col_ids)` for
/// [`super::VortexAggregateExec`] when its string grouping column is proven
/// eligible for `16 B/code` front-coded fingerprint consumption without
/// expanding full `FlatDict` payloads.
///
/// A `FixedPlusStr` string key column qualifies as `pure_hash_only` when no
/// pushed/residual predicate, other projection, computed column, or aggregate
/// reads its string bytes, and as `emptiness_hash_only` when pushed predicates
/// reference it strictly for emptiness or nullability (`= ''`, `<> ''`,
/// `IS [NOT] NULL`).
#[must_use]
pub(crate) fn hash_only_col_ids_for_vortex_agg(
    agg: &super::VortexAggregateExec,
) -> (Vec<u32>, Vec<u32>) {
    let spec = &agg.spec;
    let KeyLayout::FixedPlusStr(fps_schema) = &spec.layout else {
        return (Vec::new(), Vec::new());
    };
    if !spec.file_scan_config.table_partition_cols().is_empty() {
        return (Vec::new(), Vec::new());
    }
    let str_proj_col = fps_schema.str_col.proj_col;
    let Some(&scan_col_idx) = spec.needed_scan_cols.get(str_proj_col) else {
        return (Vec::new(), Vec::new());
    };

    // Disqualify if any aggregate or computed column consumes the string key column.
    if spec
        .aggs
        .iter()
        .any(|agg_kind| agg_kind.proj_col() == Some(str_proj_col))
        || spec
            .computed_cols
            .iter()
            .any(|cc| cc.input_proj_cols.contains(&str_proj_col))
    {
        return (Vec::new(), Vec::new());
    }

    let Some(table_col_idx) =
        resolve_hash_only_table_col_idx(spec, scan_col_idx, &fps_schema.str_col.data_type)
    else {
        return (Vec::new(), Vec::new());
    };
    let file_schema = spec.file_scan_config.file_schema();
    let field = file_schema.field(table_col_idx);

    let converter = crate::vortex_scan::oracle_expression_converter();
    let mut needs_emptiness_pred = false;
    for pred in spec
        .vortex_source
        .predicate()
        .into_iter()
        .chain(spec.file_scan_config.file_source().filter().as_ref())
    {
        if !matches!(converter.try_convert(pred, file_schema), Ok(Some(_))) {
            return (Vec::new(), Vec::new());
        }
        if expr_refs_col(pred, table_col_idx, field.name()) {
            if !expr_only_emptiness_or_nullability(pred, table_col_idx, field.name()) {
                return (Vec::new(), Vec::new());
            }
            needs_emptiness_pred = true;
        }
    }

    let col_id = field
        .metadata()
        .get(crate::tables::fields::PARQUET_FIELD_ID)
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
    if needs_emptiness_pred {
        (Vec::new(), vec![col_id])
    } else {
        (vec![col_id], Vec::new())
    }
}
