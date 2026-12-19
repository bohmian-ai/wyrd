// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! DataFusion's `variant_get` and `variant_get_text` as a Vortex function.
//!
//! The function carries the literal path, and both its evaluation and the storage paths it reads
//! come from DataFusion's [`VariantGetPath`], so the `wyrd.variant.v1` reader can fetch only those
//! paths and a scan returns exactly what DataFusion would.

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use arrow_schema::DataType;
use arrow_schema::Field;
use datafusion::common::Result as DataFusionResult;
use datafusion::functions_variant::get::VariantGetPath;
use datafusion::functions_variant::get::VariantPathStep;
use datafusion::functions_variant::variant_field;
use datafusion::physical_expr::ScalarFunctionExpr;
use datafusion::physical_expr::expressions::Literal;
use vortex::array::ArrayRef;
use vortex::array::ArrayView;
use vortex::array::ExecutionCtx;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::struct_::StructArrayExt;
use vortex::array::builtins::ArrayBuiltins;
use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::scalar_fn::Arity;
use vortex::array::scalar_fn::ChildName;
use vortex::array::scalar_fn::ExecutionArgs;
use vortex::array::scalar_fn::ScalarFnId;
use vortex::array::scalar_fn::ScalarFnVTable;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowExportOptions;
use vortex::arrow::ArrowSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::encodings::parquet_variant::ParquetVariantArrayExt;
use vortex::encodings::parquet_variant::ParquetVariantArraySlotsExt;
use vortex::encodings::parquet_variant::to_parquet_variant_storage;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_err;
use vortex::expr::Expression;
use vortex::expr::ScalarFnExprExt;
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;
use vortex::utils::aliases::StringEscape;
use vortex_datafusion::convert::DefaultExpressionConverter;
use vortex_datafusion::convert::ExpressionConverter;
use vortex_datafusion::convert::ScalarUdfConverter;

/// DataFusion's `variant_get` (`text` false) or `variant_get_text` (`text` true) over a literal
/// path, evaluated by the same [`VariantGetPath`] the DataFusion functions call, so a pushed-down
/// call returns exactly what DataFusion would.
///
/// It runs on the scan's Arrow form of the Variant, keeping any shredding. It is not
/// serializable: it only lives in the expressions a scan evaluates in memory.
#[derive(Clone, Debug)]
pub struct WyrdVariantGet;

/// The path and output mode of a [`WyrdVariantGet`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WyrdVariantGetOptions {
    path: VariantGetPath,
    text: bool,
}

impl Display for WyrdVariantGetOptions {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (idx, step) in self.path.steps().iter().enumerate() {
            if idx > 0 {
                write!(f, ", ")?;
            }
            match step {
                VariantPathStep::Key(key) => write!(f, "\"{}\"", StringEscape(key))?,
                VariantPathStep::Index(index) => write!(f, "{index}")?,
            }
        }
        write!(f, "; text={}", self.text)
    }
}

impl WyrdVariantGetOptions {
    /// `variant_get` of `path` when `text` is false, `variant_get_text` otherwise.
    pub fn new(path: VariantGetPath, text: bool) -> Self {
        Self { path, text }
    }

    /// The literal path.
    pub fn path(&self) -> &VariantGetPath {
        &self.path
    }

    /// Whether the result is text (`variant_get_text`).
    pub fn text(&self) -> bool {
        self.text
    }

    /// The Arrow field of the result, as DataFusion declares it.
    fn output_field(&self) -> Field {
        if self.text {
            Field::new("", DataType::Utf8, true)
        } else {
            variant_field("", true)
        }
    }
}

impl ScalarFnVTable for WyrdVariantGet {
    type Options = WyrdVariantGetOptions;

    fn id(&self) -> ScalarFnId {
        static ID: CachedId = CachedId::new("wyrd.variant_get");
        *ID
    }

    fn arity(&self, _options: &Self::Options) -> Arity {
        Arity::Exact(1)
    }

    fn child_name(&self, _options: &Self::Options, _child_idx: usize) -> ChildName {
        ChildName::from("input")
    }

    fn return_dtype(&self, options: &Self::Options, args: &[DType]) -> VortexResult<DType> {
        // Binding already checked the arity; only the input's type is left to check.
        match args {
            [input] if input.is_variant() => Ok(if options.text {
                DType::Utf8(Nullability::Nullable)
            } else {
                DType::Variant(Nullability::Nullable)
            }),
            _ => vortex_bail!("variant_get input must be one Variant, found {args:?}"),
        }
    }

    fn execute(
        &self,
        options: &Self::Options,
        args: &dyn ExecutionArgs,
        ctx: &mut ExecutionCtx,
    ) -> VortexResult<ArrayRef> {
        let storage = to_parquet_variant_storage(args.get(0)?, ctx)?;
        if options.text
            && let Some(direct) =
                try_direct_shredded_text(storage.as_::<ParquetVariant>(), &options.path, ctx)?
        {
            return Ok(direct);
        }
        let root = storage
            .as_::<ParquetVariant>()
            .to_arrow(&ArrowExportOptions::default(), ctx)?;
        let output = options
            .path
            .evaluate(&root, options.text)
            .map_err(|error| vortex_err!("variant_get failed: {error}"))?;
        ctx.session()
            .arrow()
            .from_arrow_array(output, &options.output_field())
    }

    fn is_strict(&self, _options: &Self::Options) -> bool {
        true
    }
}

/// Extracts every key step from `path` when the path consists solely of object keys (no list
/// index steps).
pub(super) fn path_keys(path: &VariantGetPath) -> Option<Vec<&str>> {
    path.steps()
        .iter()
        .map(|step| match step {
            VariantPathStep::Key(key) => Some(key.as_str()),
            VariantPathStep::Index(_) => None,
        })
        .collect()
}

/// Evaluates `variant_get_text` natively in Vortex without an Arrow round-trip when `path`
/// resolves to a shredded `Utf8` leaf whose path-local residual `value` is all-null on every
/// valid row (so neither JSON `null` nor mismatched-type values exist at that leaf).
///
/// Combines outer Variant validity and every intermediate struct's validity before returning
/// the nullable `Utf8` array.
///
/// # Errors
///
/// Returns any Vortex execution error while unpacking struct arrays or validity masks.
fn try_direct_shredded_text(
    storage: ArrayView<'_, ParquetVariant>,
    path: &VariantGetPath,
    ctx: &mut ExecutionCtx,
) -> VortexResult<Option<ArrayRef>> {
    let Some(keys) = path_keys(path) else {
        return Ok(None);
    };
    let Some((last, parents)) = keys.split_last() else {
        return Ok(None);
    };
    let Some(mut current) = storage.typed_value().cloned() else {
        return Ok(None);
    };
    let len = storage.len();
    let mut valid = if storage.dtype().is_nullable() {
        storage.parquet_variant_validity().execute_mask(len, ctx)?
    } else {
        Mask::new_true(len)
    };

    let intersect_struct_validity =
        |st: &StructArray, valid: &mut Mask, ctx: &mut ExecutionCtx| -> VortexResult<()> {
            if st.dtype().is_nullable() {
                let st_valid = st.validity()?.execute_mask(len, ctx)?;
                *valid = &*valid & &st_valid;
            }
            Ok(())
        };

    for parent in parents {
        if !current.dtype().is_struct() {
            return Ok(None);
        }
        let st = current.execute::<StructArray>(ctx)?;
        intersect_struct_validity(&st, &mut valid, ctx)?;
        if st.struct_fields().find(parent).is_none() {
            return Ok(None);
        }
        let field = st.unmasked_field_by_name(parent)?.clone();
        if !field.dtype().is_struct() {
            return Ok(None);
        }
        let field_st = field.execute::<StructArray>(ctx)?;
        intersect_struct_validity(&field_st, &mut valid, ctx)?;
        if field_st.struct_fields().find("typed_value").is_none() {
            return Ok(None);
        }
        current = field_st.unmasked_field_by_name("typed_value")?.clone();
    }

    if !current.dtype().is_struct() {
        return Ok(None);
    }
    let st = current.execute::<StructArray>(ctx)?;
    intersect_struct_validity(&st, &mut valid, ctx)?;
    if st.struct_fields().find(last).is_none() {
        return Ok(None);
    }
    let leaf = st.unmasked_field_by_name(last)?.clone();
    if !leaf.dtype().is_struct() {
        return Ok(None);
    }
    let leaf_st = leaf.execute::<StructArray>(ctx)?;
    intersect_struct_validity(&leaf_st, &mut valid, ctx)?;

    if leaf_st.struct_fields().find("value").is_some() {
        let residual = leaf_st.unmasked_field_by_name("value")?.clone();
        let residual_valid = residual.validity()?.execute_mask(len, ctx)?;
        if !(&valid & &residual_valid).all_false() {
            return Ok(None);
        }
    }
    if leaf_st.struct_fields().find("typed_value").is_none() {
        return Ok(None);
    }
    let typed = leaf_st.unmasked_field_by_name("typed_value")?.clone();
    if !matches!(typed.dtype(), DType::Utf8(_)) {
        return Ok(None);
    }
    let masked = if valid.all_true() {
        typed
    } else {
        typed.mask(Validity::from(valid.to_bit_buffer()).to_array(len))?
    };
    let target = DType::Utf8(Nullability::Nullable);
    if masked.dtype() == &target {
        Ok(Some(masked))
    } else {
        Ok(Some(masked.cast(target)?))
    }
}

/// Converts DataFusion's `variant_get` and `variant_get_text` over a fully literal path to
/// [`WyrdVariantGet`], wherever a call is nested in a scan's filter or projection.
///
/// A path with a non-literal or null step stays in DataFusion, which resolves it row by row. A
/// source that does not convert to a Variant also stays there: the converter's dtype check refuses
/// the [`WyrdVariantGet::return_dtype`] error.
#[derive(Debug)]
pub struct VariantGetConverter;

impl ScalarUdfConverter for VariantGetConverter {
    fn convert(
        &self,
        call: &ScalarFunctionExpr,
        args: Vec<Expression>,
        _input_dtype: &DType,
    ) -> DataFusionResult<Option<Expression>> {
        let (Some(source), Some((_, steps))) = (args.into_iter().next(), call.args().split_first())
        else {
            return Ok(None);
        };
        let Some(path) = VariantGetPath::from_literals(
            steps
                .iter()
                .map(|step| step.downcast_ref::<Literal>().map(Literal::value)),
        ) else {
            return Ok(None);
        };
        let options = WyrdVariantGetOptions::new(path, call.fun().name() == "variant_get_text");
        Ok(Some(WyrdVariantGet.new_expr(options, [source])))
    }
}

/// The expression converter of a Bifrost Vortex scan over `session`: the default conversions plus
/// `variant_get` and `variant_get_text` through [`VariantGetConverter`].
#[must_use]
pub fn expression_converter(session: &VortexSession) -> Arc<dyn ExpressionConverter> {
    let variant_get: Arc<dyn ScalarUdfConverter> = Arc::new(VariantGetConverter);
    Arc::new(
        DefaultExpressionConverter::new(session.clone())
            .with_scalar_udf("variant_get", Arc::clone(&variant_get))
            .with_scalar_udf("variant_get_text", variant_get),
    )
}

#[cfg(test)]
mod tests;
