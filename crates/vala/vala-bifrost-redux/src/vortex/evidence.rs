//! What a sealed Bifrost Vortex footer proves about its rows.
//!
//! A Vortex object has no row groups. Its footer records, per column, the
//! exact aggregates the writer accumulated over every row; this module reads
//! them back as the object's time interval and its Iceberg `DataFile`
//! metrics. Counts and the time interval are exact; a variable-width column's
//! bounds are the footer's truncated bounds, which still enclose every value,
//! as a Parquet footer's truncated statistics do.

use std::collections::HashMap;

use arrow::datatypes::Schema;
use iceberg::spec::{
    DataContentType, DataFile, DataFileBuilder, DataFileFormat, Datum, PrimitiveType, Struct, Type,
};
use num_traits::ToPrimitive;
use vortex::array::scalar::Scalar;
use vortex::dtype::FieldPath;
use vortex::expr::stats::{Precision, Stat};
use vortex::file::Footer;

use super::VortexFormatError;

/// Value of `stat` the footer records for top-level `column`, if any, and
/// whether it is exact.
fn stat(footer: &Footer, column: &str, stat: Stat) -> Option<(Scalar, bool)> {
    let (aggregates, _) = footer
        .statistics()?
        .get_by_path(&FieldPath::from_name(column))?;
    match aggregates.get(&stat.aggregate_fn()?) {
        Precision::Exact(value) => Some((value, true)),
        Precision::Inexact(value) => Some((value, false)),
        Precision::Absent => None,
    }
}

/// Exact value of `stat` the footer records for top-level `column`, if any.
fn exact_stat(footer: &Footer, column: &str, kind: Stat) -> Option<Scalar> {
    stat(footer, column, kind).and_then(|(value, exact)| exact.then_some(value))
}

/// `scalar` as a signed 64-bit integer, through an extension's storage.
fn scalar_i64(scalar: &Scalar) -> Option<i64> {
    let storage = scalar
        .as_extension_opt()
        .map_or_else(|| scalar.clone(), |extension| extension.to_storage_scalar());
    storage.as_primitive_opt()?.typed_value::<i64>()
}

/// Exact inclusive interval of top-level `time_column`, in its stored unit.
///
/// `None` when the footer records no exact minimum and maximum for it, which
/// happens only when every value is null.
#[must_use]
pub fn time_interval(footer: &Footer, time_column: &str) -> Option<(i64, i64)> {
    let min = scalar_i64(&exact_stat(footer, time_column, Stat::Min)?)?;
    let max = scalar_i64(&exact_stat(footer, time_column, Stat::Max)?)?;
    Some((min, max))
}

/// `scalar` as an Iceberg bound of `primitive`, for the types Bifrost bounds.
fn bound(primitive: &PrimitiveType, scalar: &Scalar) -> Option<Datum> {
    let storage = scalar
        .as_extension_opt()
        .map_or_else(|| scalar.clone(), |extension| extension.to_storage_scalar());
    let value = || storage.as_primitive_opt();
    Some(match primitive {
        PrimitiveType::Boolean => Datum::bool(storage.as_bool_opt()?.value()?),
        PrimitiveType::Int => Datum::int(value()?.typed_value::<i32>()?),
        PrimitiveType::Date => Datum::date(value()?.typed_value::<i32>()?),
        PrimitiveType::Long => Datum::long(value()?.typed_value::<i64>()?),
        PrimitiveType::Float => Datum::float(value()?.typed_value::<f32>()?),
        PrimitiveType::Double => Datum::double(value()?.typed_value::<f64>()?),
        PrimitiveType::Timestamp => Datum::timestamp_micros(value()?.typed_value::<i64>()?),
        PrimitiveType::Timestamptz => Datum::timestamptz_micros(value()?.typed_value::<i64>()?),
        PrimitiveType::TimestampNs => Datum::timestamp_nanos(value()?.typed_value::<i64>()?),
        PrimitiveType::TimestamptzNs => Datum::timestamptz_nanos(value()?.typed_value::<i64>()?),
        PrimitiveType::String => Datum::string(storage.as_utf8_opt()?.value()?.as_str()),
        _ => return None,
    })
}

/// The Iceberg `DataFile` of one sealed object at `object_identity`.
///
/// Every top-level primitive column of `schema` reports its compressed size,
/// its value count (the object's rows, nulls included), its exact null count
/// and the bounds the footer records for it. Nested columns report
/// nothing, and no column reports NaN counts. A Vortex object has no row
/// groups, so the file carries no split offsets. The partition is empty:
/// publication binds the object's partition.
///
/// # Errors
///
/// Returns [`VortexFormatError::Seal`] when `schema` has no Iceberg
/// projection, the footer's field sizes cannot be attributed, or the builder
/// refuses the assembled file.
pub fn iceberg_data_file(
    schema: &Schema,
    footer: &Footer,
    object_identity: &str,
    file_size: u64,
) -> Result<DataFile, VortexFormatError> {
    let iceberg = crate::tables::iceberg_schema_for(schema)
        .map_err(|error| VortexFormatError::Seal(format!("no Iceberg projection: {error}")))?;
    let sizes = footer.compressed_field_sizes()?;
    let rows = footer.row_count();
    let mut column_sizes = HashMap::new();
    let mut value_counts = HashMap::new();
    let mut null_value_counts = HashMap::new();
    let mut lower_bounds = HashMap::new();
    let mut upper_bounds = HashMap::new();
    for field in iceberg.as_struct().fields() {
        let Type::Primitive(primitive) = field.field_type.as_ref() else {
            continue;
        };
        if let Some(size) = sizes.get(&FieldPath::from_name(field.name.as_str())) {
            column_sizes.insert(field.id, size);
        }
        value_counts.insert(field.id, rows);
        if let Some(nulls) = exact_stat(footer, &field.name, Stat::NullCount)
            .and_then(|count| count.as_primitive_opt()?.typed_value::<u64>())
        {
            null_value_counts.insert(field.id, nulls);
        }
        if let Some(min) =
            stat(footer, &field.name, Stat::Min).and_then(|(scalar, _)| bound(primitive, &scalar))
        {
            lower_bounds.insert(field.id, min);
        }
        if let Some(max) =
            stat(footer, &field.name, Stat::Max).and_then(|(scalar, _)| bound(primitive, &scalar))
        {
            upper_bounds.insert(field.id, max);
        }
    }
    let mut builder = DataFileBuilder::default();
    builder
        .content(DataContentType::Data)
        .file_path(object_identity.to_owned())
        .file_format(DataFileFormat::Vortex)
        .partition(Struct::empty())
        .record_count(rows)
        .file_size_in_bytes(file_size)
        .column_sizes(column_sizes)
        .value_counts(value_counts)
        .null_value_counts(null_value_counts)
        .lower_bounds(lower_bounds)
        .upper_bounds(upper_bounds)
        .split_offsets(None);
    builder
        .build()
        .map_err(|error| VortexFormatError::Seal(format!("no Iceberg data file: {error}")))
}

/// The field names of `path` from the top-level column down.
pub(crate) fn field_names(path: &FieldPath) -> Vec<&str> {
    path.parts()
        .iter()
        .map(|field| field.as_name().unwrap_or_default())
        .collect()
}

/// Exact uncompressed bytes of every leaf the footer records statistics for,
/// keyed by the leaf's field names from the top-level column down.
///
/// A leaf is an entry no other entry lies beneath; a nested struct's own
/// trailing entry is therefore never counted beside its children. A leaf
/// without an exact uncompressed size is left out.
fn leaf_sizes(footer: &Footer) -> Vec<(Vec<&str>, u64)> {
    let Some(statistics) = footer.statistics() else {
        return Vec::new();
    };
    let paths = statistics.paths();
    let requested = Stat::UncompressedSizeInBytes.aggregate_fn();
    paths
        .iter()
        .enumerate()
        .filter(|(_, path)| {
            !paths.iter().any(|other| {
                other.parts().len() > path.parts().len() && other.parts().starts_with(path.parts())
            })
        })
        .filter_map(|(index, path)| {
            let (aggregates, _) = statistics.get(index);
            let size = match aggregates.get(requested.as_ref()?) {
                Precision::Exact(size) => size.as_primitive_opt()?.typed_value::<u64>()?,
                Precision::Inexact(_) | Precision::Absent => return None,
            };
            Some((field_names(path), size))
        })
        .collect()
}

/// Uncompressed bytes the footer records for the top-level columns `covers`
/// selects, every leaf beneath each counted.
#[must_use]
pub fn column_bytes(footer: &Footer, covers: impl Fn(&str) -> bool) -> u64 {
    leaf_sizes(footer)
        .into_iter()
        .filter(|(names, _)| names.first().is_some_and(|name| covers(name)))
        .fold(0_u64, |sum, (_, size)| sum.saturating_add(size))
}

/// Decoded bytes per row of the top-level `columns` (every column when
/// `None`) of `schema`, from the footer's uncompressed sizes, rounded up.
///
/// Zero when the footer records no size for them or the object has no rows.
#[must_use]
pub fn row_bytes(footer: &Footer, schema: &Schema, columns: Option<&[usize]>) -> usize {
    let bytes = column_bytes(footer, |name| match columns {
        None => true,
        Some(columns) => columns.iter().any(|index| {
            schema
                .fields()
                .get(*index)
                .is_some_and(|field| field.name() == name)
        }),
    });
    let rows = footer.row_count();
    if rows == 0 {
        return 0;
    }
    usize::try_from(bytes.div_ceil(rows)).unwrap_or(usize::MAX)
}

/// Share of the object's Variant bytes left in residual `value` leaves.
///
/// Exactly the Parquet definition: over every Variant column of `logical`,
/// the top-level residual `value` leaf's uncompressed bytes divided by the
/// uncompressed bytes of every leaf beneath the column except `metadata`.
/// `None` when the object holds no such bytes.
#[must_use]
pub fn variant_residual_share(footer: &Footer, logical: &Schema) -> Option<f64> {
    let variants = logical
        .fields()
        .iter()
        .filter(|field| wyrd_types::variant::is_variant(field))
        .map(|field| field.name().as_str())
        .collect::<Vec<_>>();
    let mut residual = 0_u64;
    let mut total = 0_u64;
    for (names, size) in leaf_sizes(footer) {
        let Some((column, below)) = names.split_first() else {
            continue;
        };
        if !variants.contains(column) || below == ["metadata"] {
            continue;
        }
        total = total.saturating_add(size);
        if below == ["value"] {
            residual = residual.saturating_add(size);
        }
    }
    if total == 0 {
        return None;
    }
    Some(residual.to_f64()? / total.to_f64()?)
}
