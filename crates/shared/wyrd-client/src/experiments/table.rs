//! Portable table rows a Run appends to a native table output.
//!
//! [`TableData`] is the input a scientist without an Arrow or dataframe
//! object hands to [`ExperimentRun::log_table`](super::ExperimentRun::log_table):
//! ordered, unique column names and equal-width rows of JSON scalar or null
//! cells. Its Arrow schema is inferred from the cells or given explicitly, and
//! the rows decode through Arrow's own JSON decoder into one record batch.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Int8Array, Scalar, make_array};
use arrow::compute::kernels::cmp::neq;
use arrow::compute::kernels::numeric::sub;
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;
use arrow::json::ReaderBuilder;
use arrow::record_batch::RecordBatch;
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use wyrd_spec::error::WyrdError;

/// Rows of JSON scalar or null cells under ordered, unique column names.
#[derive(Debug, Clone, PartialEq)]
pub struct TableData {
    /// Column names, in order.
    columns: Vec<String>,
    /// Rows, each one cell per column.
    rows: Vec<Vec<Value>>,
}

impl TableData {
    /// Portable rows under `columns`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for no columns, an empty
    /// or repeated column name, a row whose width differs from the columns,
    /// or a cell that is not a string, number, boolean or null.
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Result<Self, WyrdError> {
        if columns.is_empty() {
            return Err(invalid("a table names at least one column"));
        }
        for (index, column) in columns.iter().enumerate() {
            if column.is_empty() {
                return Err(invalid("a column name is not empty"));
            }
            if columns[..index].contains(column) {
                return Err(invalid(format!("column {column} is named twice")));
            }
        }
        for (index, row) in rows.iter().enumerate() {
            if row.len() != columns.len() {
                return Err(invalid(format!(
                    "row {index} has {} cells for {} columns",
                    row.len(),
                    columns.len()
                )));
            }
            if let Some(position) = row
                .iter()
                .position(|cell| matches!(cell, Value::Array(_) | Value::Object(_)))
            {
                return Err(invalid(format!(
                    "row {index}, column {} is not a string, number, boolean or null",
                    columns[position]
                )));
            }
        }
        Ok(Self { columns, rows })
    }

    /// Column names, in order.
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Rows, each one cell per column.
    #[must_use]
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// The rows as one record batch under `schema`, or under the schema
    /// inferred from the cells when `None`: a column of booleans is
    /// `Boolean`, of signed 64-bit integers `Int64`, of other numbers
    /// `Float64`, and of strings `Utf8`, every column nullable.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when inference meets a
    /// column with no non-null cell, as an empty or all-null one has, cells of
    /// different kinds, or an integer beyond signed 64 bits, each of which
    /// needs an explicit schema; when `schema` does not name the columns in
    /// order; or when a cell does not convert to its column's type.
    pub fn to_batch(&self, schema: Option<SchemaRef>) -> Result<RecordBatch, WyrdError> {
        let schema = match schema {
            Some(schema) => {
                let named: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
                if named != self.columns {
                    return Err(invalid(format!(
                        "the schema names columns {named:?}, the rows {:?}",
                        self.columns
                    )));
                }
                schema
            }
            None => Arc::new(Schema::new(
                (0..self.columns.len())
                    .map(|index| self.inferred(index))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
        };
        let mut decoder = ReaderBuilder::new(Arc::clone(&schema))
            .with_batch_size(self.rows.len().max(1))
            .with_strict_mode(true)
            .build_decoder()
            .map_err(|error| invalid(error.to_string()))?;
        let rows: Vec<Row<'_>> = self
            .rows
            .iter()
            .map(|cells| Row {
                columns: &self.columns,
                cells,
            })
            .collect();
        decoder
            .serialize(&rows)
            .map_err(|error| invalid(error.to_string()))?;
        Ok(decoder
            .flush()
            .map_err(|error| invalid(error.to_string()))?
            .unwrap_or_else(|| RecordBatch::new_empty(schema)))
    }

    /// The inferred field of column `index`.
    ///
    /// # Errors
    /// As [`Self::to_batch`], for inference.
    fn inferred(&self, index: usize) -> Result<Field, WyrdError> {
        let column = &self.columns[index];
        let mut kind = None;
        for cell in self.rows.iter().map(|row| &row[index]) {
            let cell_kind = match cell {
                Value::Null => continue,
                Value::Bool(_) => DataType::Boolean,
                Value::String(_) => DataType::Utf8,
                Value::Number(number) if number.is_i64() => DataType::Int64,
                Value::Number(number) if number.is_u64() => {
                    return Err(invalid(format!(
                        "column {column} holds an integer beyond signed 64 bits; give an explicit schema"
                    )));
                }
                _ => DataType::Float64,
            };
            kind = Some(match (kind, cell_kind) {
                (None, cell_kind) => cell_kind,
                (Some(seen), cell_kind) if seen == cell_kind => seen,
                (
                    Some(DataType::Int64 | DataType::Float64),
                    DataType::Int64 | DataType::Float64,
                ) => DataType::Float64,
                _ => {
                    return Err(invalid(format!(
                        "column {column} mixes kinds of values; give an explicit schema"
                    )));
                }
            });
        }
        let kind = kind.ok_or_else(|| {
            invalid(format!(
                "column {column} has no value to infer its type from; give an explicit schema"
            ))
        })?;
        Ok(Field::new(column, kind, true))
    }
}

/// One row as the JSON object Arrow's decoder reads, borrowing its cells.
struct Row<'t> {
    /// Column names, in order.
    columns: &'t [String],
    /// The row's cells, one per column.
    cells: &'t [Value],
}

impl Serialize for Row<'_> {
    /// Serialize the row as an object of column name to cell.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.columns.len()))?;
        for (column, cell) in self.columns.iter().zip(self.cells) {
            map.serialize_entry(column, cell)?;
        }
        map.end()
    }
}

/// Whether `target` types the columns of `source` by name, in order.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when it names other columns.
pub(super) fn cast_schema(source: &Schema, target: &Schema) -> Result<(), WyrdError> {
    let named = |schema: &Schema| -> Vec<String> {
        schema.fields().iter().map(|f| f.name().clone()).collect()
    };
    if named(source) == named(target) {
        Ok(())
    } else {
        Err(invalid(format!(
            "the schema names columns {:?}, the table {:?}",
            named(target),
            named(source)
        )))
    }
}

/// `batch` under `schema`, each column cast with Arrow's own cast kernel; a
/// batch already of `schema` is returned unchanged, sharing its buffers.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when `schema` names other
/// columns, a value does not convert, a fractional value would be truncated
/// to an integer, or a non-nullable column holds a null.
pub(super) fn cast_batch(
    batch: &RecordBatch,
    schema: &SchemaRef,
) -> Result<RecordBatch, WyrdError> {
    if batch.schema_ref() == schema {
        return Ok(batch.clone());
    }
    cast_schema(batch.schema_ref(), schema)?;
    let options = CastOptions {
        safe: false,
        ..CastOptions::default()
    };
    let columns = batch
        .columns()
        .iter()
        .zip(schema.fields())
        .map(|(column, field)| cast_column(column, field, &options))
        .collect::<Result<Vec<_>, _>>()?;
    RecordBatch::try_new(Arc::clone(schema), columns).map_err(|error| invalid(error.to_string()))
}

/// `column` cast to `field`'s type, refusing a fractional value an integer
/// type would truncate.
///
/// Arrow's numeric cast truncates `1.5` to `1` even when it errors on
/// overflow, so a floating or decimal column cast to an integer type is cast
/// back and must equal the input wherever it holds a value.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when a value does not convert
/// or would change.
fn cast_column(
    column: &ArrayRef,
    field: &Field,
    options: &CastOptions<'_>,
) -> Result<ArrayRef, WyrdError> {
    let cast = cast_with_options(column, field.data_type(), options)
        .map_err(|error| invalid(error.to_string()))?;
    if truncates(column.as_ref(), cast.as_ref(), options)
        .map_err(|error| invalid(error.to_string()))?
    {
        return Err(invalid(format!(
            "column {} holds a fractional value {} would truncate",
            field.name(),
            field.data_type()
        )));
    }
    Ok(cast)
}

/// Whether casting `source` to `cast` truncated a fractional value at any
/// numeric leaf, including leaves inside lists, maps and structs.
///
/// A floating or decimal leaf cast to an integer type is cast back; it
/// truncated where the difference from the input is non-zero, so `-0.0`
/// converting to `0` is exact. Struct children pair as Arrow's cast pairs
/// them: by name when every target name is in the source, otherwise in order.
///
/// # Errors
/// Returns the Arrow error when the leaf cannot be cast back or compared.
fn truncates(
    source: &dyn Array,
    cast: &dyn Array,
    options: &CastOptions<'_>,
) -> Result<bool, ArrowError> {
    let from = source.data_type();
    let fractional = from.is_floating()
        || matches!(
            from,
            DataType::Decimal32(..)
                | DataType::Decimal64(..)
                | DataType::Decimal128(..)
                | DataType::Decimal256(..)
        );
    if fractional && cast.data_type().is_integer() {
        let back = cast_with_options(cast, from, options)?;
        let change = sub(&back, &source)?;
        let zero = cast_with_options(&Int8Array::from(vec![0]), change.data_type(), options)?;
        return Ok(neq(&change, &Scalar::new(zero))?.true_count() > 0);
    }
    if let (Some(from), Some(to)) = (source.as_struct_opt(), cast.as_struct_opt()) {
        let by_name = to
            .column_names()
            .iter()
            .all(|name| from.column_by_name(name).is_some());
        for (index, (name, child)) in to.column_names().into_iter().zip(to.columns()).enumerate() {
            let paired = if by_name {
                from.column_by_name(name)
            } else {
                from.columns().get(index)
            };
            if let Some(paired) = paired
                && truncates(paired.as_ref(), child.as_ref(), options)?
            {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    match (source.to_data().child_data(), cast.to_data().child_data()) {
        ([from], [to]) => truncates(
            make_array(from.clone()).as_ref(),
            make_array(to.clone()).as_ref(),
            options,
        ),
        _ => Ok(false),
    }
}

/// The refusal of invalid table rows.
pub(super) fn invalid(reason: impl Into<String>) -> WyrdError {
    WyrdError::experiment_invalid_input("data", reason)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{
        Array, ArrayRef, AsArray, BooleanArray, Float64Array, Int64Array, ListArray, StringArray,
        StructArray,
    };
    use arrow::buffer::{NullBuffer, OffsetBuffer};
    use arrow::datatypes::{DataType, Field, Int64Type, Schema};
    use serde_json::{Value, json};

    use super::{RecordBatch, TableData, cast_batch};

    /// Rows of `cells` under `columns`.
    fn table(
        columns: &[&str],
        rows: Vec<Vec<Value>>,
    ) -> Result<TableData, wyrd_spec::error::WyrdError> {
        TableData::new(columns.iter().map(|&c| c.to_owned()).collect(), rows)
    }

    /// Ordered columns infer their types from their non-null cells and keep
    /// every value and null in place.
    #[test]
    fn rows_infer_ordered_typed_columns_and_keep_nulls() {
        let data = table(
            &["label", "actual", "probability", "kept"],
            vec![
                vec![json!("a"), json!(1), json!(0.5), json!(true)],
                vec![Value::Null, json!(-2), json!(1), Value::Null],
            ],
        )
        .expect("the rows are valid");

        let batch = data.to_batch(None).expect("the types infer");

        let schema = batch.schema();
        let fields: Vec<(&str, &DataType, bool)> = schema
            .fields()
            .iter()
            .map(|field| {
                (
                    field.name().as_str(),
                    field.data_type(),
                    field.is_nullable(),
                )
            })
            .collect();
        assert_eq!(
            fields,
            [
                ("label", &DataType::Utf8, true),
                ("actual", &DataType::Int64, true),
                ("probability", &DataType::Float64, true),
                ("kept", &DataType::Boolean, true),
            ]
        );
        let label = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        assert_eq!((label.value(0), label.is_null(1)), ("a", true));
        let actual = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("int64");
        assert_eq!(actual.values(), &[1, -2]);
        let probability = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64");
        assert_eq!(probability.values(), &[0.5, 1.0]);
        let kept = batch
            .column(3)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .expect("bool");
        assert!(kept.value(0) && kept.is_null(1));
    }

    /// Duplicate or empty names, unequal widths and non-scalar cells are
    /// refused when the rows are built.
    #[test]
    fn malformed_rows_are_refused() {
        for refused in [
            table(&["a", "a"], vec![]),
            table(&[], vec![]),
            table(&[""], vec![]),
            table(&["a", "b"], vec![vec![json!(1)]]),
            table(&["a"], vec![vec![json!([1])]]),
            table(&["a"], vec![vec![json!({"x": 1})]]),
        ] {
            let error = refused.expect_err("malformed rows are refused");
            assert_eq!(error.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        }
    }

    /// An empty or all-null column, mixed kinds, or an integer beyond signed
    /// 64 bits cannot be inferred; an explicit schema types it.
    #[test]
    fn ambiguous_columns_need_an_explicit_schema() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "score",
            DataType::Float64,
            true,
        )]));
        for (rows, explicit) in [
            (vec![], true),
            (vec![vec![Value::Null], vec![Value::Null]], true),
            (vec![vec![json!("x")], vec![json!(1)]], false),
            (vec![vec![json!(u64::MAX)]], true),
        ] {
            let data = table(&["score"], rows).expect("the rows are well formed");
            let error = data.to_batch(None).expect_err("the column is ambiguous");
            assert_eq!(error.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
            assert_eq!(
                data.to_batch(Some(Arc::clone(&schema))).is_ok(),
                explicit,
                "{data:?}"
            );
        }
        let typed = table(&["score"], vec![vec![Value::Null]])
            .and_then(|data| data.to_batch(Some(Arc::clone(&schema))))
            .expect("an explicit schema types an all-null column");
        assert_eq!((typed.num_rows(), typed.column(0).null_count()), (1, 1));
        let empty = table(&["score"], vec![])
            .and_then(|data| data.to_batch(Some(Arc::clone(&schema))))
            .expect("an explicit schema types empty rows");
        assert_eq!((empty.num_rows(), empty.schema()), (0, schema));
    }

    /// An explicit schema must name the columns in order, and every cell must
    /// convert to its column's type.
    #[test]
    fn an_explicit_schema_matches_the_columns_and_their_cells() {
        let data = table(&["a", "b"], vec![vec![json!(1), json!("x")]]).expect("valid rows");
        let swapped = Arc::new(Schema::new(vec![
            Field::new("b", DataType::Utf8, true),
            Field::new("a", DataType::Int64, true),
        ]));
        let mistyped = Arc::new(Schema::new(vec![
            Field::new("a", DataType::Int64, true),
            Field::new("b", DataType::Int64, true),
        ]));
        for schema in [swapped, mistyped] {
            let error = data
                .to_batch(Some(schema))
                .expect_err("the schema does not fit");
            assert_eq!(error.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        }
    }

    /// An explicit integer schema converts exact fractional values and keeps
    /// nulls, but refuses a value it would truncate; other casts are untouched.
    #[test]
    fn a_cast_refuses_fractional_truncation() {
        let integer = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            true,
        )]));
        let batch = |values: Vec<Option<f64>>| {
            RecordBatch::try_from_iter([(
                "value",
                Arc::new(Float64Array::from(values)) as arrow::array::ArrayRef,
            )])
            .expect("floats build")
        };
        let exact = cast_batch(&batch(vec![Some(2.0), None, Some(-3.0)]), &integer)
            .expect("exact values convert");
        let exact = exact
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cast to int64");
        assert_eq!(
            exact.iter().collect::<Vec<_>>(),
            vec![Some(2), None, Some(-3)]
        );
        let lossy = cast_batch(&batch(vec![Some(2.0), Some(1.5)]), &integer)
            .expect_err("a fractional value is refused");
        assert_eq!(lossy.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        let zero = cast_batch(&batch(vec![Some(-0.0)]), &integer).expect("-0.0 converts");
        assert_eq!(
            zero.column(0).as_primitive::<Int64Type>().values().to_vec(),
            vec![0]
        );

        // Numeric leaves inside lists and structs follow the same rule.
        let floats = |values: Vec<Option<f64>>| Arc::new(Float64Array::from(values)) as ArrayRef;
        let item = |data_type| Arc::new(Field::new_list_field(data_type, true));
        let list = |values: Vec<Option<f64>>, nulls: Option<NullBuffer>| {
            let offsets = OffsetBuffer::from_lengths(vec![1; values.len()]);
            Arc::new(ListArray::new(
                item(DataType::Float64),
                offsets,
                floats(values),
                nulls,
            )) as ArrayRef
        };
        let record = |name: &str, field: Field, column: ArrayRef| {
            let schema = Arc::new(Schema::new(vec![Field::new(
                name,
                column.data_type().clone(),
                true,
            )]));
            (
                RecordBatch::try_new(schema, vec![column]).expect("nested builds"),
                Arc::new(Schema::new(vec![field.with_name(name)])),
            )
        };
        let listed = Field::new("v", DataType::List(item(DataType::Int64)), true);
        let (lossy, target) = record("v", listed.clone(), list(vec![Some(1.5)], None));
        let lossy = cast_batch(&lossy, &target).expect_err("a listed fraction is refused");
        assert_eq!(lossy.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        let (exact, target) = record(
            "v",
            listed,
            list(
                vec![Some(2.0), Some(0.0), Some(-0.0)],
                Some(NullBuffer::from(vec![true, false, true])),
            ),
        );
        let exact = cast_batch(&exact, &target).expect("exact listed values convert");
        let exact = exact.column(0).as_list::<i32>();
        assert_eq!(
            exact
                .iter()
                .map(|row| row.map(|v| v.as_primitive::<Int64Type>().values().to_vec()))
                .collect::<Vec<_>>(),
            vec![Some(vec![2]), None, Some(vec![0])]
        );
        let structured = |values: Vec<Option<f64>>| {
            Arc::new(StructArray::from(vec![
                (
                    Arc::new(Field::new("x", DataType::Float64, true)),
                    floats(values.clone()),
                ),
                (
                    Arc::new(Field::new("label", DataType::Utf8, true)),
                    Arc::new(StringArray::from(vec!["a"; values.len()])) as ArrayRef,
                ),
            ])) as ArrayRef
        };
        let to_struct = Field::new(
            "s",
            DataType::Struct(
                vec![
                    Field::new("x", DataType::Int64, true),
                    Field::new("label", DataType::Utf8, true),
                ]
                .into(),
            ),
            true,
        );
        let (lossy, target) = record("s", to_struct.clone(), structured(vec![Some(1.5)]));
        let lossy = cast_batch(&lossy, &target).expect_err("a struct fraction is refused");
        assert_eq!(lossy.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        let (exact, target) = record("s", to_struct, structured(vec![Some(4.0), None]));
        let exact = cast_batch(&exact, &target).expect("exact struct values convert");
        let exact = exact.column(0).as_struct();
        assert_eq!(exact.column_names(), ["x", "label"]);
        assert_eq!(
            exact
                .column(0)
                .as_primitive::<Int64Type>()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(4), None]
        );
        let widened = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Float64,
            true,
        )]));
        let ints = RecordBatch::try_from_iter([(
            "value",
            Arc::new(Int64Array::from(vec![1, 2])) as arrow::array::ArrayRef,
        )])
        .expect("ints build");
        assert_eq!(
            cast_batch(&ints, &widened)
                .expect("integers widen")
                .column(0)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("cast to float64")
                .values()
                .to_vec(),
            vec![1.0, 2.0]
        );
    }
}
