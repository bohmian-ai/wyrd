//! Opaque projection of protected execution outputs.
//!
//! The function rebuilds the binary children from visible rows. A null struct
//! alone leaves its children accessible to field extraction, and a take on
//! BinaryView can retain the original backing buffers.

use std::sync::{Arc, LazyLock};

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BooleanArray, StructArray,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::{DataFusionError, Result, ScalarValue};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExpressionPlacement, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, lit,
};
use parquet_variant::Variant;
use wyrd_types::variant::{variant_field, variant_storage_fields, variant_storage_type};

const NAME: &str = "wyrd_guard_registered_output";

#[derive(Debug, PartialEq, Eq, Hash)]
struct GuardRegisteredOutput {
    signature: Signature,
}

/// Construct the same function for expression construction and plan decoding.
pub(super) fn udf() -> Arc<ScalarUDF> {
    static UDF: LazyLock<Arc<ScalarUDF>> = LazyLock::new(|| {
        Arc::new(ScalarUDF::new_from_impl(GuardRegisteredOutput {
            signature: Signature::exact(
                vec![variant_storage_type(), DataType::Boolean, DataType::Boolean],
                Volatility::Immutable,
            ),
        }))
    });
    Arc::clone(&UDF)
}

/// Hide registered outputs from raw non-system readers.
pub(super) fn guarded_output(expr: Expr) -> Expr {
    udf().call(vec![expr, lit(true), lit(true)])
}

/// Hide rows outside the reader's scope. The registered marker is unchanged.
pub(super) fn visible_output(expr: Expr, visible: Expr) -> Expr {
    udf().call(vec![expr, visible, lit(false)])
}

impl ScalarUDFImpl for GuardRegisteredOutput {
    fn name(&self) -> &str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(variant_storage_type())
    }

    fn return_field_from_args(&self, _args: ReturnFieldArgs<'_>) -> Result<FieldRef> {
        Ok(Arc::new(variant_field(NAME, true)))
    }

    fn placement(&self, _args: &[ExpressionPlacement]) -> ExpressionPlacement {
        ExpressionPlacement::KeepInPlace
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        if args.args.len() != 3 {
            return Err(invalid_input());
        }
        let scalar = args
            .args
            .iter()
            .all(|arg| matches!(arg, ColumnarValue::Scalar(_)));
        let rows = if scalar { 1 } else { args.number_rows };
        let mut args = args.args.into_iter();
        let values = args.next().ok_or_else(invalid_input)?.into_array(rows)?;
        let visible = args.next().ok_or_else(invalid_input)?.into_array(rows)?;
        let guard = args.next().ok_or_else(invalid_input)?.into_array(rows)?;
        let values = values
            .as_any()
            .downcast_ref::<StructArray>()
            .ok_or_else(invalid_input)?;
        let visible = visible
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or_else(invalid_input)?;
        let guard = guard
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or_else(invalid_input)?;
        if values.len() != visible.len() || values.len() != guard.len() {
            return Err(invalid_input());
        }

        let masked = mask(values, visible, guard)?;
        if scalar {
            Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
                &masked, 0,
            )?))
        } else {
            Ok(ColumnarValue::Array(Arc::new(masked)))
        }
    }
}

fn invalid_input() -> DataFusionError {
    DataFusionError::Execution("invalid protected output input".into())
}

// Read a binary value without retaining any reference to its backing buffers.
fn binary_value(array: &dyn Array, row: usize) -> Result<Option<&[u8]>> {
    if array.is_null(row) {
        return Ok(None);
    }
    if let Some(binary) = array.as_any().downcast_ref::<BinaryArray>() {
        return Ok(Some(binary.value(row)));
    }
    if let Some(binary) = array.as_any().downcast_ref::<BinaryViewArray>() {
        return Ok(Some(binary.value(row)));
    }
    Err(invalid_input())
}

fn mask(values: &StructArray, visible: &BooleanArray, guard: &BooleanArray) -> Result<StructArray> {
    if values.num_columns() != 2 {
        return Err(invalid_input());
    }
    let mut metadata = BinaryBuilder::new();
    let mut value = BinaryBuilder::new();
    let mut validity = Vec::with_capacity(values.len());

    for row in 0..values.len() {
        let mut show = values.is_valid(row)
            && visible.is_valid(row)
            && visible.value(row)
            && guard.is_valid(row);
        let mut parts = None;
        if show {
            let meta = binary_value(values.column(0).as_ref(), row)?;
            let data = binary_value(values.column(1).as_ref(), row)?;
            if let (Some(meta), Some(data)) = (meta, data) {
                if guard.value(row) {
                    // A marker of any type is sufficient to protect the row.
                    // Unreadable Variant data is also hidden.
                    show = Variant::try_new(meta, data).is_ok_and(|variant| {
                        variant
                            .get_object_field("registered_requirements")
                            .is_none()
                    });
                }
                parts = Some((meta, data));
            } else {
                show = false;
            }
        }
        if show {
            let (meta, data) = parts.ok_or_else(invalid_input)?;
            metadata.append_value(meta);
            value.append_value(data);
        } else {
            metadata.append_null();
            value.append_null();
        }
        validity.push(show);
    }

    let nulls = if validity.iter().all(|valid| *valid) {
        None
    } else {
        Some(NullBuffer::from(validity))
    };
    let children: Vec<ArrayRef> = vec![Arc::new(metadata.finish()), Arc::new(value.finish())];
    StructArray::try_new(variant_storage_fields(), children, nulls).map_err(DataFusionError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::StringArray;
    use arrow::datatypes::{Field, Fields};

    fn view_fixture() -> StructArray {
        let documents: ArrayRef = Arc::new(StringArray::from(vec![
            r#"{"ordinary":"open"}"#,
            r#"{"registered_requirements":true,"classified_private_key":"CLASSIFIED_PRIVATE_PAYLOAD"}"#,
            r#"{"scope_private_key":"SCOPE_PRIVATE_PAYLOAD"}"#,
            r#"{"null_private_key":"NULL_PRIVATE_PAYLOAD"}"#,
        ]));
        let encoded: ArrayRef = parquet_variant_compute::json_to_variant(&documents)
            .expect("encode fixture")
            .into();
        let encoded =
            arrow::compute::cast(&encoded, &variant_storage_type()).expect("canonical fixture");
        let encoded = encoded
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("struct");
        let children = encoded
            .columns()
            .iter()
            .map(|child| {
                let child = child
                    .as_any()
                    .downcast_ref::<BinaryArray>()
                    .expect("binary");
                let view =
                    BinaryViewArray::from_iter_values((0..child.len()).map(|i| child.value(i)));
                Arc::new(view) as ArrayRef
            })
            .collect();
        let fields = Fields::from(vec![
            Field::new("metadata", DataType::BinaryView, false),
            Field::new("value", DataType::BinaryView, false),
        ]);
        StructArray::new(fields, children, None)
    }

    #[test]
    fn hidden_rows_are_removed_from_child_buffers() {
        let source = view_fixture();
        let visible = BooleanArray::from(vec![Some(true), Some(true), Some(false), None]);
        let guard = BooleanArray::from(vec![true; 4]);
        let masked = mask(&source, &visible, &guard).expect("mask");
        assert!(masked.is_valid(0));
        for row in 1..4 {
            assert!(masked.is_null(row));
        }
        for child in masked.columns() {
            let child = child
                .as_any()
                .downcast_ref::<BinaryArray>()
                .expect("canonical binary");
            for row in 1..4 {
                assert!(child.is_null(row));
            }
            for secret in [
                b"classified_private_key".as_slice(),
                b"CLASSIFIED_PRIVATE_PAYLOAD".as_slice(),
                b"scope_private_key".as_slice(),
                b"SCOPE_PRIVATE_PAYLOAD".as_slice(),
                b"null_private_key".as_slice(),
                b"NULL_PRIVATE_PAYLOAD".as_slice(),
            ] {
                assert!(
                    !child
                        .value_data()
                        .windows(secret.len())
                        .any(|part| part == secret)
                );
            }
        }
    }

    #[test]
    fn scope_projection_preserves_registered_output_when_visible() {
        let source = view_fixture();
        let visible = BooleanArray::from(vec![true; 4]);
        let guard = BooleanArray::from(vec![false; 4]);
        let masked = mask(&source, &visible, &guard).expect("scope projection");
        assert!(masked.is_valid(1));
        let metadata = masked
            .column(0)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("metadata");
        let value = masked
            .column(1)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("value");
        let variant = Variant::try_new(metadata.value(1), value.value(1)).expect("variant");
        assert_eq!(
            variant
                .get_object_field("registered_requirements")
                .and_then(|v| v.as_boolean()),
            Some(true)
        );
    }

    #[test]
    fn null_guard_hides_the_row() {
        let source = view_fixture();
        let visible = BooleanArray::from(vec![true; 4]);
        let guard = BooleanArray::from(vec![None; 4]);
        let masked = mask(&source, &visible, &guard).expect("mask");
        assert_eq!(masked.null_count(), 4);
        for child in masked.columns() {
            let child = child
                .as_any()
                .downcast_ref::<BinaryArray>()
                .expect("binary");
            assert_eq!(child.null_count(), 4);
            assert!(child.value_data().is_empty());
        }
    }
}
