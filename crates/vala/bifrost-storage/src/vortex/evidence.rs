//! What a sealed Bifrost Vortex footer proves about its rows.
//!
//! A Vortex object has no row groups. Its footer records, per column, the
//! exact aggregates the writer accumulated over every row; this module reads
//! them back as the object's time interval and its Iceberg `DataFile`
//! metrics. Counts, the time interval, and all exported bounds are exact;
//! truncated variable-width bounds are omitted, matching Iceberg's Parquet
//! `MinMaxColAggregator`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use datafusion::common::Statistics as DfStatistics;
use datafusion::common::stats::{ColumnStatistics, Precision as DfPrecision};
use datafusion::scalar::ScalarValue;
use iceberg::spec::{
    DataContentType, DataFile, DataFileBuilder, DataFileFormat, Datum, NestedFieldRef,
    PrimitiveType, Struct, Type,
};
use num_traits::ToPrimitive;
use vortex::array::scalar::Scalar;
use vortex::dtype::{FieldName, FieldPath};
use vortex::expr::stats::{Precision, Stat};
use vortex::file::{Footer, VortexFile};
use vortex::layout::layouts::chunked::Chunked;
use vortex::layout::layouts::zoned::Zoned;
use vortex::layout::{LayoutChildType, LayoutRef};

use super::VortexFormatError;
use super::bloom::{WyrdAutoBloom, WyrdBloom};
use super::col_stats::{ColumnSketchSummary, MergedColumnSketch, merge_column_sketches};
use super::hll::{
    ColumnStatsDirEntry, FieldHllDecodeOutcome, KEY_COL_STATS_DIR, decode_stats_dir_v2,
    merge_decoded_field_hlls, try_decode_field_hll_segment,
};
pub use super::hll::{OptionalSegmentUnavailable, is_optional_segment_unavailable};
use super::variant::{VariantBytes, WyrdVariant};

/// Value of `stat` the footer records at `path`, if any, and whether it is
/// exact.
fn stat(footer: &Footer, path: &FieldPath, stat: Stat) -> Option<(Scalar, bool)> {
    let (aggregates, _) = footer.statistics()?.get_by_path(path)?;
    match aggregates.get(&stat.aggregate_fn()?) {
        Precision::Exact(value) => Some((value, true)),
        Precision::Inexact(value) => Some((value, false)),
        Precision::Absent => None,
    }
}

/// Exact value of `stat` the footer records at `path`, if any.
fn exact_stat(footer: &Footer, path: &FieldPath, kind: Stat) -> Option<Scalar> {
    stat(footer, path, kind).and_then(|(value, exact)| exact.then_some(value))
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
    let path = FieldPath::from_name(time_column);
    let min = scalar_i64(&exact_stat(footer, &path, Stat::Min)?)?;
    let max = scalar_i64(&exact_stat(footer, &path, Stat::Max)?)?;
    Some((min, max))
}

/// `scalar` as an Iceberg bound of `primitive`, for the types Bifrost bounds.
///
/// Variable-width (`String`, `Binary`) and `Fixed` bounds are projected only
/// when `exact`, matching Iceberg's `MinMaxColAggregator` which drops bounds
/// unless Parquet reports `min_is_exact`/`max_is_exact`; a fixed bound must
/// also have the type's length.
fn bound(primitive: &PrimitiveType, scalar: &Scalar, exact: bool) -> Option<Datum> {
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
        PrimitiveType::String if exact => Datum::string(storage.as_utf8_opt()?.value()?.as_str()),
        PrimitiveType::Binary if exact => Datum::binary(storage.as_binary_opt()?.value()?.to_vec()),
        PrimitiveType::Fixed(len) if exact => {
            let bytes = storage.as_binary_opt()?.value()?;
            if u64::try_from(bytes.len()).ok()? != *len {
                return None;
            }
            Datum::fixed(bytes.to_vec())
        }
        _ => return None,
    })
}

/// Per-leaf Iceberg manifest metrics collected while walking `schema`.
struct ManifestMetrics {
    column_sizes: HashMap<i32, u64>,
    value_counts: HashMap<i32, u64>,
    null_value_counts: HashMap<i32, u64>,
    lower_bounds: HashMap<i32, Datum>,
    upper_bounds: HashMap<i32, Datum>,
}

/// Locates the `wyrd.variant.v1` layout at struct `path` in `footer` and
/// returns its recorded logical null count, if present.
fn variant_null_count(footer: &Footer, path: &FieldPath) -> Option<u64> {
    fn find_field(layout: &LayoutRef, target: &str) -> Option<LayoutRef> {
        let children = layout.children().ok()?;
        for (child, child_type) in children.into_iter().zip(layout.child_types()) {
            match child_type {
                LayoutChildType::Field(name) if name.as_ref() == target => return Some(child),
                LayoutChildType::Field(_) => {}
                _ => {
                    if let Some(found) = find_field(&child, target) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    fn find_variant(layout: &LayoutRef) -> Option<u64> {
        if let Some(variant) = layout.as_opt::<WyrdVariant>() {
            return variant.data().null_count();
        }
        for child in layout.children().ok()? {
            if let Some(nulls) = find_variant(&child) {
                return Some(nulls);
            }
        }
        None
    }

    let mut current = LayoutRef::clone(footer.layout());
    for part in path.parts() {
        let name = part.as_name()?;
        current = find_field(&current, name)?;
    }
    find_variant(&current)
}

/// Collects Iceberg manifest metrics for `fields` at struct `prefix` from
/// `footer` and `sizes`, recursing through nested structs.
fn collect_struct_metrics(
    fields: &[NestedFieldRef],
    prefix: &FieldPath,
    footer: &Footer,
    sizes: &vortex::file::CompressedFieldSizes,
    rows: u64,
    out: &mut ManifestMetrics,
) {
    for field in fields {
        let path = prefix.clone().push(FieldName::from(field.name.as_str()));
        match field.field_type.as_ref() {
            Type::Struct(nested) => {
                collect_struct_metrics(nested.fields(), &path, footer, sizes, rows, out);
            }
            Type::Primitive(primitive) => {
                if let Some(size) = sizes.get(&path) {
                    out.column_sizes.insert(field.id, size);
                }
                out.value_counts.insert(field.id, rows);
                if let Some(nulls) = exact_stat(footer, &path, Stat::NullCount)
                    .and_then(|count| count.as_primitive_opt()?.typed_value::<u64>())
                {
                    out.null_value_counts.insert(field.id, nulls);
                }
                if let Some(min) = stat(footer, &path, Stat::Min)
                    .and_then(|(scalar, exact)| bound(primitive, &scalar, exact))
                {
                    out.lower_bounds.insert(field.id, min);
                }
                if let Some(max) = stat(footer, &path, Stat::Max)
                    .and_then(|(scalar, exact)| bound(primitive, &scalar, exact))
                {
                    out.upper_bounds.insert(field.id, max);
                }
            }
            Type::Variant(_) => {
                if let Some(size) = sizes.get(&path) {
                    out.column_sizes.insert(field.id, size);
                }
                out.value_counts.insert(field.id, rows);
                if let Some(nulls) = variant_null_count(footer, &path) {
                    out.null_value_counts.insert(field.id, nulls);
                }
            }
            Type::List(_) | Type::Map(_) => {}
        }
    }
}

/// The Iceberg `DataFile` of one sealed object at `object_identity`.
///
/// Every primitive leaf of `schema` (top-level or nested inside structs)
/// reports its compressed size, its value count (the object's rows, nulls
/// included), its exact null count (ancestor-present rows only under nullable
/// structs), and the bounds the footer records for it. Variant columns report
/// their compressed size, value count, and logical null count, and never
/// report bounds. List and Map columns are opaque in Vortex file statistics
/// and report no leaf metrics, and no column reports NaN counts. A Vortex
/// object has no row groups, so the file carries no split offsets. The
/// partition is empty: publication binds the object's partition.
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
    let mut metrics = ManifestMetrics {
        column_sizes: HashMap::new(),
        value_counts: HashMap::new(),
        null_value_counts: HashMap::new(),
        lower_bounds: HashMap::new(),
        upper_bounds: HashMap::new(),
    };
    collect_struct_metrics(
        iceberg.as_struct().fields(),
        &FieldPath::root(),
        footer,
        &sizes,
        rows,
        &mut metrics,
    );
    let mut builder = DataFileBuilder::default();
    builder
        .content(DataContentType::Data)
        .file_path(object_identity.to_owned())
        .file_format(DataFileFormat::Vortex)
        .partition(Struct::empty())
        .record_count(rows)
        .file_size_in_bytes(file_size)
        .column_sizes(metrics.column_sizes)
        .value_counts(metrics.value_counts)
        .null_value_counts(metrics.null_value_counts)
        .lower_bounds(metrics.lower_bounds)
        .upper_bounds(metrics.upper_bounds)
        .split_offsets(None);
    builder
        .build()
        .map_err(|error| VortexFormatError::Seal(format!("no Iceberg data file: {error}")))
}

/// The field names of `path` from the top-level column down.
pub fn field_names(path: &FieldPath) -> Vec<&str> {
    path.parts()
        .iter()
        .map(|field| field.as_name().unwrap_or_default())
        .collect()
}

/// Exact uncompressed bytes of every leaf the footer records statistics for,
/// keyed by the leaf's field names from the top-level column down, plus one
/// entry per Variant layout keyed by its top-level column alone.
///
/// A leaf is an entry no other entry lies beneath; a nested struct's own
/// trailing entry is therefore never counted beside its children. A leaf
/// without an exact uncompressed size is left out. File statistics hold
/// nothing for a Variant, at any depth, so its column total comes from the
/// [`VariantBytes`] its `wyrd.variant.v1` layout records instead.
pub(crate) fn leaf_sizes(footer: &Footer) -> Vec<(Vec<&str>, u64)> {
    let mut sizes: Vec<(Vec<&str>, u64)> = variant_bytes(footer)
        .into_iter()
        .map(|(column, bytes)| (vec![column], bytes.total))
        .collect();
    let Some(statistics) = footer.statistics() else {
        return sizes;
    };
    let paths = statistics.paths();
    let requested = Stat::UncompressedSizeInBytes.aggregate_fn();
    sizes.extend(
        paths
            .iter()
            .enumerate()
            .filter(|(_, path)| {
                !paths.iter().any(|other| {
                    other.parts().len() > path.parts().len()
                        && other.parts().starts_with(path.parts())
                })
            })
            .filter_map(|(index, path)| {
                let (aggregates, _) = statistics.get(index);
                let size = match aggregates.get(requested.as_ref()?) {
                    Precision::Exact(size) => size.as_primitive_opt()?.typed_value::<u64>()?,
                    Precision::Inexact(_) | Precision::Absent => return None,
                };
                Some((field_names(path), size))
            }),
    );
    sizes
}

/// The [`VariantBytes`] of every `wyrd.variant.v1` layout in the footer, at
/// any Struct or List depth, with the top-level column it lies beneath.
fn variant_bytes(footer: &Footer) -> Vec<(&str, VariantBytes)> {
    fn collect(layout: &LayoutRef, bytes: &mut VariantBytes) {
        if let Some(variant) = layout.as_opt::<WyrdVariant>() {
            bytes.add(variant.data().bytes());
            return;
        }
        // A child that cannot be read here fails the scan that needs it; this
        // metric only counts what it can see.
        for child in layout.children().into_iter().flatten() {
            collect(&child, bytes);
        }
    }
    let root = footer.layout();
    let Ok(children) = root.children() else {
        return Vec::new();
    };
    let names = footer
        .dtype()
        .as_struct_fields_opt()
        .map(|fields| fields.names().iter().collect::<Vec<_>>())
        .unwrap_or_default();
    names
        .into_iter()
        .zip(children)
        .filter_map(|(name, child)| {
            let mut bytes = VariantBytes::default();
            collect(&child, &mut bytes);
            (bytes != VariantBytes::default()).then_some((name.as_ref(), bytes))
        })
        .collect()
}

/// Exact uncompressed bytes of the top-level Variant column `column`: the
/// [`VariantBytes::total`] its `wyrd.variant.v1` layouts record, which file
/// statistics never hold for a Variant.
///
/// Fails closed (`None`) when `column` is not a top-level Variant, when any
/// layout child cannot be traversed cleanly, or when no Variant bytes are
/// recorded.
#[must_use]
pub fn variant_column_bytes(footer: &Footer, column: &str) -> Option<u64> {
    fn collect_strict(layout: &LayoutRef, bytes: &mut VariantBytes) -> Option<()> {
        if let Some(variant) = layout.as_opt::<WyrdVariant>() {
            bytes.add(variant.data().bytes());
            return Some(());
        }
        for child in layout.children().ok()? {
            collect_strict(&child, bytes)?;
        }
        Some(())
    }
    let fields = footer.dtype().as_struct_fields_opt()?;
    if !matches!(fields.field(column)?, vortex::dtype::DType::Variant(_)) {
        return None;
    }
    let col_idx = fields.find(column)?;
    let root_children = footer.layout().children().ok()?;
    let col_layout = root_children.get(col_idx)?;
    let mut bytes = VariantBytes::default();
    collect_strict(col_layout, &mut bytes)?;
    (bytes != VariantBytes::default()).then_some(bytes.total)
}

/// The top-level columns whose layout carries a `wyrd.bloom.v2` layout, the
/// physical trace of the Bloom policy the object was written under.
#[must_use]
pub fn bloom_columns(footer: &Footer) -> std::collections::BTreeSet<String> {
    fn carries_bloom(layout: &LayoutRef) -> bool {
        layout.as_opt::<WyrdBloom>().is_some()
            || layout
                .children()
                .into_iter()
                .flatten()
                .any(|child| carries_bloom(&child))
    }
    let Ok(children) = footer.layout().children() else {
        return std::collections::BTreeSet::new();
    };
    footer
        .dtype()
        .as_struct_fields_opt()
        .map(|fields| fields.names().iter().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .zip(children)
        .filter(|(_, child)| carries_bloom(child))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// The top-level columns whose layout carries an automatic
/// `wyrd.auto_bloom.v1` layout (kept strictly distinct from declared
/// [`bloom_columns`] policy coverage).
#[must_use]
pub fn auto_bloom_columns(footer: &Footer) -> std::collections::BTreeSet<String> {
    fn carries_auto_bloom(layout: &LayoutRef) -> bool {
        layout.as_opt::<WyrdAutoBloom>().is_some()
            || layout
                .children()
                .into_iter()
                .flatten()
                .any(|child| carries_auto_bloom(&child))
    }
    let Ok(children) = footer.layout().children() else {
        return std::collections::BTreeSet::new();
    };
    footer
        .dtype()
        .as_struct_fields_opt()
        .map(|fields| fields.names().iter().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .zip(children)
        .filter(|(_, child)| carries_auto_bloom(child))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Total Bloom filter bytes the footer's `wyrd.bloom.v2` layouts record.
#[must_use]
pub fn bloom_bytes(footer: &Footer) -> u64 {
    fn sum(layout: &LayoutRef) -> u64 {
        let own: u64 = layout
            .as_opt::<WyrdBloom>()
            .and_then(|bloom| Option::as_ref(bloom))
            .map_or(0, |data| {
                u64::try_from(data.packed_segment_length()).unwrap_or(u64::MAX)
            });
        let children: u64 = layout
            .children()
            .into_iter()
            .flatten()
            .map(|child| sum(&child))
            .sum();
        own + children
    }
    sum(footer.layout())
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

/// Compressed segment bytes the footer records for the top-level columns
/// `covers` selects, summing every segment beneath each selected column.
///
/// Falls back to the total segment bytes in `footer.segment_map()` if the root
/// layout is not a top-level struct matching `footer.dtype()`. Used by Oracle's
/// `RangeCache` admission gate so compressed working-set size is compared
/// directly against `RangeCache`'s byte ceiling.
#[must_use]
pub fn compressed_column_bytes(footer: &Footer, covers: impl Fn(&str) -> bool) -> u64 {
    let segments = footer.segment_map();
    let total_segments = || {
        segments.iter().fold(0_u64, |sum, spec| {
            sum.saturating_add(u64::from(spec.length))
        })
    };
    let Some(fields) = footer.dtype().as_struct_fields_opt() else {
        return total_segments();
    };
    let Ok(children) = footer.layout().children() else {
        return total_segments();
    };
    if children.len() != fields.names().len() {
        return total_segments();
    }
    let mut total = 0_u64;
    for (name, child) in fields.names().iter().zip(children) {
        if !covers(name.as_ref()) {
            continue;
        }
        for node in child.depth_first_traversal() {
            let Ok(node) = node else {
                return total_segments();
            };
            for id in node.segment_ids() {
                if let Some(spec) = segments.get(*id as usize) {
                    total = total.saturating_add(u64::from(spec.length));
                }
            }
        }
    }
    total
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
/// The Parquet definition: over every Variant field at any Struct or List
/// depth, the root residual `value` bytes divided by the bytes of every leaf
/// of the field except `metadata`, which are the `value` and the whole
/// `typed_value` subtree. All sizes are uncompressed, as each
/// `wyrd.variant.v1` layout records them. `None` when the object holds no
/// such bytes.
#[must_use]
pub fn variant_residual_share(footer: &Footer) -> Option<f64> {
    let mut residual = 0_u64;
    let mut total = 0_u64;
    for (_, bytes) in variant_bytes(footer) {
        residual = residual.saturating_add(bytes.value);
        total = total
            .saturating_add(bytes.value)
            .saturating_add(bytes.typed_value);
    }
    if total == 0 {
        return None;
    }
    Some(residual.to_f64()? / total.to_f64()?)
}

/// Precomputed per-file sizing and pruning metadata derived once from a
/// validated Vortex [`Footer`] and cached on `CachedOpenedVortexFile`.
///
/// Replaces per-query `O(P^2)` footer stat walks and layout depth-first
/// traversals during `ScanSizer`, and identifies single-zone files whose
/// non-Bloom, non-Variant predicates are already decided by file-level
/// `VortexFile::can_prune` without building a `LayoutReader`.
#[derive(Debug, Clone)]
pub struct VortexFileSizingSummary {
    /// Total rows in the file (`footer.row_count()`).
    row_count: u64,
    /// Per-top-level-column `(name, uncompressed_bytes, compressed_bytes)`.
    columns: Box<[(Arc<str>, u64, u64)]>,
    /// Total uncompressed bytes across all recorded columns.
    total_uncompressed_bytes: u64,
    /// Total compressed bytes across all segments in `footer.segment_map()`,
    /// used as the fallback when the root layout is not a matching struct.
    total_segment_bytes: u64,
    /// Whether `columns` carries per-column compressed sizes from the root
    /// struct layout (`false` falls back to `total_segment_bytes`).
    has_per_column_compressed: bool,
    /// Top-level column names carrying a `wyrd.bloom.v2` layout.
    bloom_columns: Box<[Arc<str>]>,
    /// Top-level column names carrying a `wyrd.variant.v1` layout.
    variant_columns: Box<[Arc<str>]>,
    /// Whether `footer.statistics()` is present, the root layout is not
    /// chunked, no `Chunked` layout beneath any column has more than one
    /// child, and every `Zoned` layout has at most one zone, so no column has
    /// multiple independently prunable child ranges and `VortexFile::can_prune`
    /// has identical pruning power to `split_pruning_evaluation` on non-Bloom,
    /// non-Variant columns.
    single_zone: bool,
}

impl VortexFileSizingSummary {
    /// Computes the summary once from `footer`.
    #[must_use]
    pub fn from_footer(footer: &Footer) -> Self {
        let row_count = footer.row_count();
        let segments = footer.segment_map();
        let total_segment_bytes = segments.iter().fold(0_u64, |sum, spec| {
            sum.saturating_add(u64::from(spec.length))
        });

        let mut uncompressed_by_col: HashMap<String, u64> = HashMap::new();
        let mut total_uncompressed_bytes = 0_u64;
        for (names, size) in leaf_sizes(footer) {
            total_uncompressed_bytes = total_uncompressed_bytes.saturating_add(size);
            if let Some(top) = names.first() {
                let entry = uncompressed_by_col.entry((*top).to_owned()).or_insert(0);
                *entry = entry.saturating_add(size);
            }
        }

        let mut single_zone = footer.statistics().is_some();
        let mut bloom_columns = Vec::new();
        let mut variant_columns = Vec::new();
        let mut columns = Vec::new();
        let mut has_per_column_compressed = false;

        if footer.layout().as_opt::<Chunked>().is_none()
            && let Some(fields) = footer.dtype().as_struct_fields_opt()
            && let Ok(children) = footer.layout().children()
            && children.len() == fields.names().len()
        {
            has_per_column_compressed = true;
            columns.reserve(fields.names().len());
            for (name, child) in fields.names().iter().zip(children) {
                let mut compressed = 0_u64;
                let mut has_bloom = false;
                let mut has_variant = false;
                let mut traversal_ok = true;
                for node in child.depth_first_traversal() {
                    let Ok(node) = node else {
                        traversal_ok = false;
                        break;
                    };
                    if node.as_opt::<WyrdBloom>().is_some()
                        || node.as_opt::<WyrdAutoBloom>().is_some()
                    {
                        has_bloom = true;
                    }
                    if node.as_opt::<WyrdVariant>().is_some() {
                        has_variant = true;
                    }
                    if node.as_opt::<Chunked>().is_some() && node.nchildren() > 1 {
                        single_zone = false;
                    }
                    if let Some(zoned) = node.as_opt::<Zoned>() {
                        let zone_len = u64::try_from(zoned.zone_len()).unwrap_or(u64::MAX).max(1);
                        if zoned.row_count().div_ceil(zone_len) > 1 {
                            single_zone = false;
                        }
                    }
                    for id in node.segment_ids() {
                        if let Some(spec) = segments.get(*id as usize) {
                            compressed = compressed.saturating_add(u64::from(spec.length));
                        }
                    }
                }
                if !traversal_ok {
                    has_per_column_compressed = false;
                    single_zone = false;
                }
                let col_name: Arc<str> = Arc::from(name.as_ref());
                if has_bloom {
                    bloom_columns.push(Arc::clone(&col_name));
                }
                if has_variant {
                    variant_columns.push(Arc::clone(&col_name));
                }
                let uncompressed = uncompressed_by_col.remove(name.as_ref()).unwrap_or(0);
                columns.push((col_name, uncompressed, compressed));
            }
            for (name, uncompressed) in uncompressed_by_col {
                columns.push((Arc::from(name.as_str()), uncompressed, 0));
            }
        } else {
            single_zone = false;
            columns.reserve(uncompressed_by_col.len());
            for (name, uncompressed) in uncompressed_by_col {
                columns.push((Arc::from(name.as_str()), uncompressed, 0));
            }
        }

        Self {
            row_count,
            columns: columns.into_boxed_slice(),
            total_uncompressed_bytes,
            total_segment_bytes,
            has_per_column_compressed,
            bloom_columns: bloom_columns.into_boxed_slice(),
            variant_columns: variant_columns.into_boxed_slice(),
            single_zone,
        }
    }

    /// Returns the file's total row count.
    #[must_use]
    pub const fn row_count(&self) -> u64 {
        self.row_count
    }

    /// Returns uncompressed bytes for top-level columns matched by `covers`,
    /// or the precomputed file total when `all_columns` is `true`.
    #[must_use]
    pub fn uncompressed_bytes(&self, all_columns: bool, covers: impl Fn(&str) -> bool) -> u64 {
        if all_columns {
            return self.total_uncompressed_bytes;
        }
        self.columns
            .iter()
            .filter(|(name, _, _)| covers(name.as_ref()))
            .fold(0_u64, |sum, (_, uncompressed, _)| {
                sum.saturating_add(*uncompressed)
            })
    }

    /// Returns compressed segment bytes for top-level columns matched by
    /// `covers`, or `on_disk` when `all_columns` is `true`.
    #[must_use]
    pub fn compressed_bytes(
        &self,
        all_columns: bool,
        on_disk: u64,
        covers: impl Fn(&str) -> bool,
    ) -> u64 {
        if all_columns {
            return on_disk;
        }
        if !self.has_per_column_compressed {
            return self.total_segment_bytes;
        }
        self.columns
            .iter()
            .filter(|(name, _, _)| covers(name.as_ref()))
            .fold(0_u64, |sum, (_, _, compressed)| {
                sum.saturating_add(*compressed)
            })
    }

    /// Returns whether `split_pruning_evaluation` can prune beyond file-level
    /// `VortexFile::can_prune` for a filter referencing `filter_columns`.
    ///
    /// A file with no multi-child `Chunked` layout and at most one zone per
    /// `Zoned` layout whose filter touches no Bloom column and no Variant
    /// column has no independently prunable child ranges, so it is already
    /// completely decided by `VortexFile::can_prune`.
    #[must_use]
    pub fn needs_split_pruning(&self, filter_columns: &[String]) -> bool {
        if !self.single_zone {
            return true;
        }
        filter_columns.iter().any(|col| {
            self.bloom_columns.iter().any(|b| b.as_ref() == col)
                || self.variant_columns.iter().any(|v| v.as_ref() == col)
        })
    }

    /// Estimates retained heap bytes for Oracle metadata ledger accounting.
    ///
    /// Counts each boxed slice once and each distinct `Arc<str>` backing
    /// allocation once (including its two-word refcount header and alignment),
    /// without double-counting shared Bloom/Variant name references or
    /// `size_of::<Self>()` (which the enclosing `CachedOpenedVortexFile`
    /// already accounts for inline).
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        let columns_slice =
            self.columns
                .len()
                .saturating_mul(std::mem::size_of::<(Arc<str>, u64, u64)>());
        let bloom_slice = self
            .bloom_columns
            .len()
            .saturating_mul(std::mem::size_of::<Arc<str>>());
        let variant_slice = self
            .variant_columns
            .len()
            .saturating_mul(std::mem::size_of::<Arc<str>>());

        let mut seen_arcs: HashSet<*const u8> = HashSet::with_capacity(self.columns.len());
        let mut arc_bytes = 0_usize;
        for name in self
            .columns
            .iter()
            .map(|(name, _, _)| name)
            .chain(self.bloom_columns.iter())
            .chain(self.variant_columns.iter())
        {
            if seen_arcs.insert(Arc::as_ptr(name).cast::<u8>()) {
                arc_bytes = arc_bytes.saturating_add(arc_str_allocation_bytes(name));
            }
        }

        columns_slice
            .saturating_add(bloom_slice)
            .saturating_add(variant_slice)
            .saturating_add(arc_bytes)
    }
}

/// Estimates the heap allocation size of one `Arc<str>` backing block
/// (`strong` + `weak` `AtomicUsize` header plus string bytes, rounded up to
/// `usize` alignment) using saturating arithmetic.
fn arc_str_allocation_bytes(value: &str) -> usize {
    let header = 2_usize.saturating_mul(std::mem::size_of::<usize>());
    let align = std::mem::align_of::<usize>();
    let unaligned = header.saturating_add(value.len());
    let rem = unaligned % align;
    if rem == 0 {
        unaligned
    } else {
        unaligned.saturating_add(align - rem)
    }
}

/// Checks whether a Vortex file's sealed storage field matches the query's
/// required `field` by `PARQUET:field_id` (when present) and compatible
/// Arrow `DataType`, so footer statistics can be interpreted without risking
/// schema-evolution drift.
fn storage_field_matches_exact(storage_field: &Field, required_field: &Field) -> bool {
    if storage_field.metadata().get("PARQUET:field_id")
        != required_field.metadata().get("PARQUET:field_id")
    {
        return false;
    }
    match (storage_field.data_type(), required_field.data_type()) {
        (left, right) if left == right => true,
        (DataType::Utf8, DataType::Utf8View) | (DataType::Utf8View, DataType::Utf8) => true,
        _ => false,
    }
}

/// Exact null count `footer` records for `field`, `None` unless the sealed
/// `storage` schema holds a column matching `field` exactly and the footer an
/// exact count. Reads only `Stat::NullCount`, never a min/max bound.
pub fn exact_null_count(footer: &Footer, storage: &Schema, field: &Field) -> Option<u64> {
    let stored = storage.field_with_name(field.name()).ok()?;
    if !storage_field_matches_exact(stored, field) {
        return None;
    }
    let path = FieldPath::from_name(field.name().as_str());
    let count = exact_stat(footer, &path, Stat::NullCount)?;
    count.as_primitive_opt()?.typed_value::<u64>()
}

/// Converts an exact Vortex [`Scalar`] into a `DataFusion` [`ScalarValue`]
/// matching `target`, returning `None` for any unsupported type, NaN float, or
/// mismatched representation so callers never emit false exact statistics.
fn vortex_scalar_to_df_scalar(scalar: &Scalar, target: &DataType) -> Option<ScalarValue> {
    #[cfg(any(test, feature = "test-support"))]
    super::tests::BOUND_CONVERSIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if scalar.is_null() {
        return None;
    }
    let storage = scalar
        .as_extension_opt()
        .map_or_else(|| scalar.clone(), |extension| extension.to_storage_scalar());
    let prim = || storage.as_primitive_opt();
    match target {
        DataType::Boolean => Some(ScalarValue::Boolean(Some(storage.as_bool_opt()?.value()?))),
        DataType::Int8 => Some(ScalarValue::Int8(Some(prim()?.typed_value::<i8>()?))),
        DataType::Int16 => Some(ScalarValue::Int16(Some(prim()?.typed_value::<i16>()?))),
        DataType::Int32 => Some(ScalarValue::Int32(Some(prim()?.typed_value::<i32>()?))),
        DataType::Int64 => Some(ScalarValue::Int64(Some(prim()?.typed_value::<i64>()?))),
        DataType::UInt8 => Some(ScalarValue::UInt8(Some(prim()?.typed_value::<u8>()?))),
        DataType::UInt16 => Some(ScalarValue::UInt16(Some(prim()?.typed_value::<u16>()?))),
        DataType::UInt32 => Some(ScalarValue::UInt32(Some(prim()?.typed_value::<u32>()?))),
        DataType::UInt64 => Some(ScalarValue::UInt64(Some(prim()?.typed_value::<u64>()?))),
        DataType::Float32 => {
            let v = prim()?.typed_value::<f32>()?;
            (!v.is_nan()).then_some(ScalarValue::Float32(Some(v)))
        }
        DataType::Float64 => {
            let v = prim()?.typed_value::<f64>()?;
            (!v.is_nan()).then_some(ScalarValue::Float64(Some(v)))
        }
        DataType::Date32 => Some(ScalarValue::Date32(Some(prim()?.typed_value::<i32>()?))),
        DataType::Date64 => Some(ScalarValue::Date64(Some(prim()?.typed_value::<i64>()?))),
        DataType::Timestamp(unit, tz) => {
            let v = prim()?.typed_value::<i64>()?;
            match unit {
                TimeUnit::Second => Some(ScalarValue::TimestampSecond(Some(v), tz.clone())),
                TimeUnit::Millisecond => {
                    Some(ScalarValue::TimestampMillisecond(Some(v), tz.clone()))
                }
                TimeUnit::Microsecond => {
                    Some(ScalarValue::TimestampMicrosecond(Some(v), tz.clone()))
                }
                TimeUnit::Nanosecond => Some(ScalarValue::TimestampNanosecond(Some(v), tz.clone())),
            }
        }
        DataType::Utf8 => Some(ScalarValue::Utf8(Some(
            storage.as_utf8_opt()?.value()?.as_str().to_owned(),
        ))),
        DataType::Utf8View => Some(ScalarValue::Utf8View(Some(
            storage.as_utf8_opt()?.value()?.as_str().to_owned(),
        ))),
        DataType::LargeUtf8 => Some(ScalarValue::LargeUtf8(Some(
            storage.as_utf8_opt()?.value()?.as_str().to_owned(),
        ))),
        DataType::Binary => Some(ScalarValue::Binary(Some(
            storage.as_binary_opt()?.value()?.to_vec(),
        ))),
        DataType::BinaryView => Some(ScalarValue::BinaryView(Some(
            storage.as_binary_opt()?.value()?.to_vec(),
        ))),
        DataType::LargeBinary => Some(ScalarValue::LargeBinary(Some(
            storage.as_binary_opt()?.value()?.to_vec(),
        ))),
        DataType::FixedSizeBinary(len) => {
            let bytes = storage.as_binary_opt()?.value()?.to_vec();
            (i32::try_from(bytes.len()).ok() == Some(*len))
                .then_some(ScalarValue::FixedSizeBinary(*len, Some(bytes)))
        }
        _ => None,
    }
}

/// Aggregates exact `DataFusion` [`DfStatistics`] across a set of already
/// tenant-validated immutable Vortex `(Footer, storage_schema)` pairs for
/// `schema`.
///
/// `num_rows` is always `Precision::Exact(total_rows)` (returning `None` only
/// on `usize` overflow). Each column's `null_count`, `min_value`, and
/// `max_value` are marked `Precision::Exact` ONLY when every non-empty file
/// carries a matching sealed field and exact Vortex footer statistics (with
/// zero NaNs for floating-point columns); any missing, inexact, or mismatched
/// per-file statistic leaves that column metric `Precision::Absent`.
#[must_use]
pub fn exact_vortex_statistics(
    schema: &Schema,
    files: &[(&Footer, &Schema)],
) -> Option<DfStatistics> {
    let mut total_rows = 0_usize;
    for (footer, _) in files {
        let rows = usize::try_from(footer.row_count()).ok()?;
        total_rows = total_rows.checked_add(rows)?;
    }

    let column_statistics = schema
        .fields()
        .iter()
        .map(|field| exact_column_statistics(field, files))
        .collect();

    Some(DfStatistics {
        num_rows: DfPrecision::Exact(total_rows),
        total_byte_size: DfPrecision::Absent,
        column_statistics,
    })
}

/// Folds one column's exact null count and min/max bounds across `files` for
/// [`exact_vortex_statistics`], marking each metric `Precision::Exact` only when
/// every non-empty file proves it.
fn exact_column_statistics(field: &Field, files: &[(&Footer, &Schema)]) -> ColumnStatistics {
    let path = FieldPath::from_name(field.name().as_str());
    let is_float = matches!(field.data_type(), DataType::Float32 | DataType::Float64);

    let mut total_nulls: Option<usize> = Some(0);
    let mut min_acc: Option<ScalarValue> = None;
    let mut max_acc: Option<ScalarValue> = None;
    let mut min_valid = true;
    let mut max_valid = true;

    for (footer, storage_schema) in files {
        let file_rows = footer.row_count();
        if file_rows == 0 {
            continue;
        }
        let file_nulls = exact_null_count(footer, storage_schema, field);
        match (
            total_nulls,
            file_nulls.and_then(|n| usize::try_from(n).ok()),
        ) {
            (Some(acc), Some(n)) => total_nulls = acc.checked_add(n),
            _ => total_nulls = None,
        }

        // Without an exact null count, we cannot distinguish an all-null
        // file from one missing min/max stats, so fail closed on bounds.
        let Some(file_nulls) = file_nulls else {
            min_valid = false;
            max_valid = false;
            continue;
        };
        if file_nulls == file_rows {
            continue;
        }

        if is_float {
            let nan_zero = exact_stat(footer, &path, Stat::NaNCount)
                .and_then(|s| s.as_primitive_opt()?.typed_value::<u64>())
                == Some(0);
            if !nan_zero {
                min_valid = false;
                max_valid = false;
                continue;
            }
        }

        if min_valid {
            let file_min = exact_stat(footer, &path, Stat::Min)
                .and_then(|s| vortex_scalar_to_df_scalar(&s, field.data_type()));
            match (min_acc.take(), file_min) {
                (None, Some(v)) => min_acc = Some(v),
                (Some(cur), Some(v)) => match v.partial_cmp(&cur) {
                    Some(std::cmp::Ordering::Less) => min_acc = Some(v),
                    Some(_) => min_acc = Some(cur),
                    None => min_valid = false,
                },
                (_, None) => min_valid = false,
            }
        }

        if max_valid {
            let file_max = exact_stat(footer, &path, Stat::Max)
                .and_then(|s| vortex_scalar_to_df_scalar(&s, field.data_type()));
            match (max_acc.take(), file_max) {
                (None, Some(v)) => max_acc = Some(v),
                (Some(cur), Some(v)) => match v.partial_cmp(&cur) {
                    Some(std::cmp::Ordering::Greater) => max_acc = Some(v),
                    Some(_) => max_acc = Some(cur),
                    None => max_valid = false,
                },
                (_, None) => max_valid = false,
            }
        }
    }

    let mut col_stats = ColumnStatistics::new_unknown();
    if let Some(nulls) = total_nulls {
        col_stats.null_count = DfPrecision::Exact(nulls);
    }
    if min_valid && let Some(min_val) = min_acc {
        col_stats.min_value = DfPrecision::Exact(min_val);
    }
    if max_valid && let Some(max_val) = max_acc {
        col_stats.max_value = DfPrecision::Exact(max_val);
    }
    col_stats
}

/// Reads and validates the eagerly-loaded [`KEY_COL_STATS_DIR`] (`WCD2`)
/// directory entries from `file`, distinguishing an absent/unloaded metadata
/// segment (`Ok(None)`) from corrupt `WCD2` bytes or footer row-count
/// mismatches (`Err`).
///
/// # Errors
///
/// Returns [`super::VortexFormatError::Vortex`] when `KEY_COL_STATS_DIR` is
/// present on `file` but fails `WCD2` decoding or carries an entry whose
/// `total_rows` disagrees with `file.footer().row_count()`.
pub fn try_read_column_stats_dir(
    file: &VortexFile,
) -> Result<Option<Vec<ColumnStatsDirEntry>>, super::VortexFormatError> {
    let Some(segment) = file.metadata_segment(KEY_COL_STATS_DIR) else {
        return Ok(None);
    };
    let expected_rows = file.footer().row_count();
    let entries = decode_stats_dir_v2(segment.as_slice()).ok_or_else(|| {
        super::VortexFormatError::Vortex(vortex::error::vortex_err!(
            "malformed wyrd.col_stats_dir.v2 metadata segment"
        ))
    })?;
    if !entries
        .iter()
        .all(|entry| entry.summary.total_rows == expected_rows)
    {
        return Err(super::VortexFormatError::Vortex(
            vortex::error::vortex_err!(
                "wyrd.col_stats_dir.v2 total_rows mismatch against footer row_count ({expected_rows})"
            ),
        ));
    }
    Ok(Some(entries))
}

/// Reads the eagerly-loaded [`KEY_COL_STATS_DIR`] (`WCD2`) directory entries
/// from `file`, validating that every entry's `total_rows` matches the footer.
#[must_use]
pub fn read_column_stats_dir(file: &VortexFile) -> Option<Vec<ColumnStatsDirEntry>> {
    try_read_column_stats_dir(file).ok().flatten()
}

#[must_use]
pub fn read_column_distribution_stats(file: &VortexFile) -> Option<Vec<ColumnSketchSummary>> {
    read_column_stats_dir(file).map(|entries| entries.into_iter().map(|e| e.summary).collect())
}

/// Demanded per-column NDV merge across `files` that fetches ONLY `column_name`'s
/// independent `wyrd.ndv.v1` HLL-10 register segment from each non-empty file
/// (issuing zero reads for unrelated columns) and unions compatible dense HLL-10
/// registers by register-wise maximum.
///
/// Propagates underlying storage read errors instead of silently suppressing
/// them. Falls back to [`merge_column_sketches`] only when an optional `WHL2`
/// register segment is absent, corrupt, or has an incompatible identity across
/// files. Returns `Ok(None)` if `column_name` is missing from any non-empty
/// file or fails schema compatibility.
///
/// # Errors
///
/// Returns [`VortexFormatError::Vortex`] if a storage read for `column_name`'s
/// `wyrd.ndv.v1` segment fails.
/// Decodes the sealed Arrow schema metadata segment from `file`, returning
/// `Ok(None)` if unloaded and `Err` if present but malformed.
fn try_read_sealed_schema(file: &VortexFile) -> Result<Option<Schema>, super::VortexFormatError> {
    let Some(schema_seg) = file.metadata_segment(super::seal::KEY_SCHEMA) else {
        return Ok(None);
    };
    arrow::ipc::convert::try_schema_from_flatbuffer_bytes(schema_seg.as_slice())
        .map(Some)
        .map_err(|err| {
            super::VortexFormatError::Vortex(vortex::error::vortex_err!(
                "malformed wyrd.schema.v1 metadata segment: {err}"
            ))
        })
}

pub async fn merged_column_ndv_from_hll(
    files: &[&VortexFile],
    column_name: &str,
) -> Result<Option<MergedColumnSketch>, super::VortexFormatError> {
    if files.is_empty() {
        return Ok(None);
    }
    let mut summaries = Vec::new();
    let mut decoded_hlls = Vec::new();
    let mut complete_hll = true;
    let mut reference: HashMap<String, (Field, Option<vortex::dtype::DType>)> = HashMap::new();

    for file in files {
        if file.footer().row_count() == 0 {
            continue;
        }
        let Some(sealed_schema) = try_read_sealed_schema(file)? else {
            return Ok(None);
        };
        let footer_dtype = file.footer().dtype();

        let Some(dir_entries) = try_read_column_stats_dir(file)? else {
            return Ok(None);
        };
        let Some(entry) = dir_entries
            .into_iter()
            .find(|e| e.summary.name == column_name)
        else {
            return Ok(None);
        };
        if !column_matches_reference(&entry.summary, &sealed_schema, footer_dtype, &mut reference) {
            return Ok(None);
        }
        if entry.summary.non_null_rows > 0 {
            match super::ndv::try_find_column_ndv_data(file.footer(), column_name)
                .map_err(super::VortexFormatError::Vortex)?
            {
                None | Some(super::ndv::WyrdNdvLayoutState::Incompatible) => {
                    complete_hll = false;
                }
                Some(super::ndv::WyrdNdvLayoutState::Malformed(reason)) => {
                    return Err(super::VortexFormatError::Vortex(
                        vortex::error::vortex_err!(
                            "malformed wyrd.ndv.v1 layout metadata for column {column_name}: {reason}"
                        ),
                    ));
                }
                Some(super::ndv::WyrdNdvLayoutState::Valid(ndv_data)) => {
                    if ndv_data.identity() != &entry.identity
                        || ndv_data.non_null_rows() != entry.summary.non_null_rows
                        || ndv_data.total_rows() != entry.summary.total_rows
                    {
                        return Err(super::VortexFormatError::Vortex(
                            vortex::error::vortex_err!(
                                "wyrd.ndv.v1 directory metadata mismatch for column {column_name}"
                            ),
                        ));
                    }
                    match file.segment_source().request(ndv_data.segment()).await {
                        Ok(raw) => match try_decode_field_hll_segment(
                            raw.to_host_sync().as_slice(),
                            ndv_data.zstd_uncompressed_len(),
                        )? {
                            FieldHllDecodeOutcome::Decoded(decoded)
                                if decoded.identity == entry.identity
                                    && decoded.non_null_rows == entry.summary.non_null_rows
                                    && decoded.total_rows == entry.summary.total_rows =>
                            {
                                decoded_hlls.push(*decoded);
                            }
                            FieldHllDecodeOutcome::Decoded(_) => {
                                return Err(super::VortexFormatError::Vortex(
                                    vortex::error::vortex_err!(
                                        "WHL2 HLL payload metadata mismatch for column {column_name}"
                                    ),
                                ));
                            }
                            FieldHllDecodeOutcome::Incompatible => complete_hll = false,
                        },
                        Err(err) if is_optional_segment_unavailable(&err) => complete_hll = false,
                        Err(err) => return Err(super::VortexFormatError::Vortex(err)),
                    }
                }
            }
        }
        summaries.push(entry.summary);
    }

    let Some(mut merged) = merge_column_sketches(&summaries) else {
        return Ok(None);
    };
    if complete_hll
        && !decoded_hlls.is_empty()
        && let Some(union_hll) = merge_decoded_field_hlls(&decoded_hlls)
    {
        // Use the exact compatible HLL-10 register union estimate directly,
        // bounded solely by the mathematical non-null population domain.
        merged.summary.ndv = union_hll.estimate().clamp(1, merged.summary.non_null_rows);
    }
    Ok(Some(merged))
}

/// Checks whether `summary` matches the reference schema field and Vortex dtype
/// established by earlier non-empty files in [`merged_column_distribution_stats`].
fn column_matches_reference(
    summary: &ColumnSketchSummary,
    sealed_schema: &Schema,
    footer_dtype: &vortex::dtype::DType,
    reference: &mut HashMap<String, (Field, Option<vortex::dtype::DType>)>,
) -> bool {
    let Ok(cur_field) = sealed_schema.field_with_name(&summary.name) else {
        return false;
    };
    let cur_dtype = footer_dtype
        .as_struct_fields_opt()
        .and_then(|fields| fields.field(&summary.name));

    match reference.get(&summary.name) {
        None => {
            reference.insert(summary.name.clone(), (cur_field.clone(), cur_dtype));
            true
        }
        Some((ref_field, ref_dtype)) => {
            ref_dtype.is_some()
                && *ref_dtype == cur_dtype
                && storage_field_matches_exact(ref_field, cur_field)
        }
    }
}

/// Reads and merges `wyrd.col_stats_dir.v2` distribution summaries across `files`
/// for every schema-compatible column present across all non-empty files.
///
/// Empty files (`row_count() == 0`) are skipped. Returns `None` if `files` is
/// empty or any non-empty file's `KEY_COL_STATS_DIR` or `KEY_SCHEMA` is unloaded
/// or malformed. Columns whose `PARQUET:field_id` or type diverge
/// across files are excluded from the merged map.
#[must_use]
pub fn merged_column_distribution_stats(
    files: &[&VortexFile],
) -> Option<HashMap<String, MergedColumnSketch>> {
    if files.is_empty() {
        return None;
    }
    let mut non_empty_files = 0_usize;
    let mut per_column: HashMap<String, Vec<ColumnSketchSummary>> = HashMap::new();
    let mut reference: HashMap<String, (Field, Option<vortex::dtype::DType>)> = HashMap::new();
    let mut incompatible: HashSet<String> = HashSet::new();

    for file in files {
        if file.footer().row_count() == 0 {
            continue;
        }
        non_empty_files += 1;
        let summaries = read_column_distribution_stats(file)?;
        let sealed_schema = arrow::ipc::convert::try_schema_from_flatbuffer_bytes(
            file.metadata_segment(super::seal::KEY_SCHEMA)?.as_slice(),
        )
        .ok()?;
        let footer_dtype = file.footer().dtype();
        for summary in summaries {
            if incompatible.contains(&summary.name) {
                continue;
            }
            if !column_matches_reference(&summary, &sealed_schema, footer_dtype, &mut reference) {
                incompatible.insert(summary.name.clone());
                per_column.remove(&summary.name);
                continue;
            }
            per_column
                .entry(summary.name.clone())
                .or_default()
                .push(summary);
        }
    }
    let mut merged = HashMap::new();
    for (name, summaries) in per_column {
        if summaries.len() == non_empty_files
            && let Some(combined) = merge_column_sketches(&summaries)
        {
            merged.insert(name, combined);
        }
    }
    Some(merged)
}

/// Populates `col_stats.distinct_count = DfPrecision::Inexact(ndv)` on `stats`
/// and collects `(column_name, top_q16)` heavy-hitter shares in a single pass
/// over `KEY_COL_STATS_DIR` (`wyrd.col_stats_dir.v2`) for every column in `schema`
/// whose non-empty files carry a schema-compatible field and valid sketch.
fn populate_distinct_counts_and_top_q16(
    stats: &mut DfStatistics,
    schema: &Schema,
    files: &[(&VortexFile, &Schema)],
) -> Vec<(String, u16)> {
    if files.is_empty() || stats.column_statistics.len() != schema.fields().len() {
        return Vec::new();
    }
    let decoded: Vec<(u64, &Schema, Option<Vec<ColumnSketchSummary>>)> = files
        .iter()
        .map(|(file, storage)| {
            (
                file.footer().row_count(),
                *storage,
                read_column_distribution_stats(file),
            )
        })
        .collect();
    let mut top_q16 = Vec::new();
    for (field, col_stats) in schema.fields().iter().zip(&mut stats.column_statistics) {
        if let Some((ndv, maybe_top_q16)) = merged_field_ndv_and_top_q16(field, &decoded) {
            col_stats.distinct_count = DfPrecision::Inexact(ndv);
            if let Some(share) = maybe_top_q16 {
                top_q16.push((field.name().clone(), share));
            }
        }
    }
    top_q16
}

/// Computes `(merged_ndv, merged_top_q16)` for `field` across `decoded` files
/// in one pass, skipping empty files and returning `None` if any non-empty file
/// fails schema matching or lacks usable `KEY_COL_STATS_DIR`.
fn merged_field_ndv_and_top_q16(
    field: &Field,
    decoded: &[(u64, &Schema, Option<Vec<ColumnSketchSummary>>)],
) -> Option<(usize, Option<u16>)> {
    let mut col_sketches = Vec::new();
    let mut all_empty = true;
    for (rows, storage_schema, maybe_sketches) in decoded {
        if *rows == 0 {
            continue;
        }
        all_empty = false;
        let sketches = maybe_sketches.as_ref()?;
        let found = sketches.iter().find(|s| s.name == *field.name())?;
        let storage_field = storage_schema.field_with_name(field.name()).ok()?;
        if !storage_field_matches_exact(storage_field, field) {
            return None;
        }
        col_sketches.push(found.clone());
    }
    if all_empty {
        let every_empty_has_field = !decoded.is_empty()
            && decoded.iter().all(|(_, storage_schema, maybe_sketches)| {
                storage_schema
                    .field_with_name(field.name())
                    .is_ok_and(|sf| storage_field_matches_exact(sf, field))
                    && maybe_sketches
                        .as_ref()
                        .is_some_and(|s| s.iter().any(|c| c.name == *field.name()))
            });
        return every_empty_has_field.then_some((0, None));
    }
    let merged = merge_column_sketches(&col_sketches)?;
    Some((
        usize::try_from(merged.summary.ndv).unwrap_or(usize::MAX),
        Some(merged.summary.top_q16),
    ))
}

/// Aggregates verified `DataFusion` [`DfStatistics`] and per-column heavy-hitter
/// `top_q16` shares across already tenant-validated immutable Vortex
/// `(VortexFile, storage_schema)` pairs for `schema` in a single
/// `KEY_COL_STATS_DIR` (`WCD2`) decode pass.
#[must_use]
pub fn exact_vortex_statistics_and_top_q16_from_files(
    schema: &Schema,
    files: &[(&VortexFile, &Schema)],
) -> Option<(DfStatistics, Vec<(String, u16)>)> {
    let footers: Vec<(&Footer, &Schema)> = files
        .iter()
        .map(|(file, storage)| (file.footer(), *storage))
        .collect();
    let mut stats = exact_vortex_statistics(schema, &footers)?;
    let top_q16 = populate_distinct_counts_and_top_q16(&mut stats, schema, files);
    Some((stats, top_q16))
}

/// Controls which projected columns request multi-file `wyrd.ndv.v1` HLL-10
/// register unions during [`exact_vortex_statistics_and_top_q16_from_files_with_demand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HllUnionDemand<'a> {
    /// Extrema-only / footer-only planning: issue zero HLL segment lookups and
    /// rely solely on in-footer exact min/max/null counts and WCD2 summaries.
    None,
    /// Request HLL register unions for all projected fields on multi-file scans.
    AllProjected,
    /// Request HLL register unions only for the explicitly named columns.
    Columns(&'a [&'a str]),
}

/// Demand-scoped counterpart of [`exact_vortex_statistics_and_top_q16_from_files`]
/// that unions compatible per-field dense HLL-10 (`wyrd.ndv.v1`) register
/// segments only for columns matched by `demand` on multi-file scans
/// (`files.len() > 1`), issuing zero HLL reads when `demand` is
/// [`HllUnionDemand::None`] or for single-file scans.
///
/// # Errors
///
/// Returns [`VortexFormatError::Vortex`] if a demanded column carries malformed
/// `wyrd.ndv.v1` metadata, a WCD2/NDV metadata mismatch, corrupt `WHL2` bytes,
/// or a non-optional segment read failure.
pub async fn exact_vortex_statistics_and_top_q16_from_files_with_demand(
    schema: &Schema,
    files: &[(&VortexFile, &Schema)],
    demand: HllUnionDemand<'_>,
) -> Result<Option<(DfStatistics, Vec<(String, u16)>)>, super::VortexFormatError> {
    // Distinguish absent metadata (`Ok(None)`) from corrupt/mismatched loaded
    // `WCD2` metadata (`Err`) before folding footer statistics.
    for (file, _) in files {
        let _ = try_read_column_stats_dir(file)?;
    }
    let Some((mut stats, top_q16)) = exact_vortex_statistics_and_top_q16_from_files(schema, files)
    else {
        return Ok(None);
    };
    if files.len() > 1 && !schema.fields().is_empty() && !matches!(demand, HllUnionDemand::None) {
        let vfiles: Vec<&VortexFile> = files.iter().map(|(f, _)| *f).collect();
        for (field, col_stats) in schema.fields().iter().zip(&mut stats.column_statistics) {
            let wants_hll = match demand {
                HllUnionDemand::None => false,
                HllUnionDemand::AllProjected => true,
                HllUnionDemand::Columns(names) => names.contains(&field.name().as_str()),
            };
            if !wants_hll {
                continue;
            }
            if let Some(merged) = merged_column_ndv_from_hll(&vfiles, field.name()).await? {
                col_stats.distinct_count =
                    DfPrecision::Inexact(usize::try_from(merged.summary.ndv).unwrap_or(usize::MAX));
            }
        }
    }
    Ok(Some((stats, top_q16)))
}

/// Async counterpart of [`exact_vortex_statistics_and_top_q16_from_files`] that
/// additionally unions compatible per-field dense HLL-10 (`wyrd.ndv.v1`)
/// register segments for projected fields across multi-file scans (`files.len() > 1`),
/// issuing zero HLL reads for unprojected columns or single-file scans.
///
/// # Errors
///
/// Returns [`VortexFormatError::Vortex`] if a demanded HLL segment read fails.
pub async fn exact_vortex_statistics_and_top_q16_from_files_async(
    schema: &Schema,
    files: &[(&VortexFile, &Schema)],
) -> Result<Option<(DfStatistics, Vec<(String, u16)>)>, super::VortexFormatError> {
    exact_vortex_statistics_and_top_q16_from_files_with_demand(
        schema,
        files,
        HllUnionDemand::AllProjected,
    )
    .await
}

/// Aggregates verified `DataFusion` [`DfStatistics`] across already
/// tenant-validated immutable Vortex `(VortexFile, storage_schema)` pairs for
/// `schema`, including `DfPrecision::Inexact(ndv)` in `distinct_count` when
/// `KEY_COL_STATS_DIR` (`wyrd.col_stats_dir.v2`) is loaded and valid on every file.
#[must_use]
pub fn exact_vortex_statistics_from_files(
    schema: &Schema,
    files: &[(&VortexFile, &Schema)],
) -> Option<DfStatistics> {
    exact_vortex_statistics_and_top_q16_from_files(schema, files).map(|(stats, _)| stats)
}

/// One contiguous `Zoned` leaf span discovered during canonical layout
/// traversal by [`visit_zoned_spans`] or [`visit_zoned_spans_async`].
pub struct ZonedSpan<'a> {
    /// Cumulative file-relative row offset where this span begins.
    pub row_offset: u64,
    /// Exact row count covered by this `Zoned` layout span.
    pub row_count: u64,
    /// Number of zones in this `Zoned` layout (`> 0`).
    pub nzones: usize,
    /// Configured zone length in rows (`> 0`).
    pub zone_len: usize,
    /// Borrowed handle to the `Zoned` layout node itself.
    pub layout: &'a LayoutRef,
}

/// Structural classification of one layout node during canonical `Zoned`
/// geometry traversal.
enum ZonedNode {
    /// Empty `Zoned` or empty `Chunked` node (`row_count == 0`); valid with
    /// zero spans.
    Empty,
    /// Validated `Zoned` leaf with `zone_len > 0` and `nzones > 0`.
    Leaf {
        /// Exact row count of the leaf span.
        row_count: u64,
        /// Number of zones (`> 0`).
        nzones: usize,
        /// Configured zone length (`> 0`).
        zone_len: usize,
    },
    /// Non-empty `Chunked` composite whose child slots must contiguously cover
    /// `layout.row_count()`.
    Chunked {
        /// Number of child slots to traverse via `layout.slot(slot)`.
        nslots: usize,
    },
    /// Single-data-child wrapper (for example `Bloom(Zoned, filter)` or
    /// `Bloom(Chunked(..), filter)`) whose slot 0 covers the exact same row
    /// count as `layout`.
    Wrapper(LayoutRef),
}

/// Classifies `layout` for canonical `Zoned` traversal, returning `None` if
/// `layout` is malformed, non-`Zoned`, or has a row-count mismatch.
fn classify_zoned_node(layout: &LayoutRef) -> Option<ZonedNode> {
    if let Some(zoned) = layout.as_opt::<Zoned>() {
        let zone_len = zoned.zone_len();
        let nzones = zoned.nzones();
        let row_count = layout.row_count();
        if zone_len == 0 || nzones == 0 {
            return (row_count == 0).then_some(ZonedNode::Empty);
        }
        return Some(ZonedNode::Leaf {
            row_count,
            nzones,
            zone_len,
        });
    }

    if layout.is::<Chunked>() {
        let nslots = layout.nslots();
        if nslots == 0 {
            return (layout.row_count() == 0).then_some(ZonedNode::Empty);
        }
        return Some(ZonedNode::Chunked { nslots });
    }

    // Single-data-child wrappers (e.g. `Bloom(Zoned, filter)` or
    // `Bloom(Chunked(Zoned..), filter)`): descend ONLY into slot 0 when slot 0
    // covers the exact same row count as `layout`.
    let data_child = layout.slot(0).ok().flatten()?;
    if data_child.row_count() != layout.row_count() {
        return None;
    }
    Some(ZonedNode::Wrapper(data_child))
}

/// Recursive implementation of [`visit_zoned_spans`] starting at `row_offset`.
fn visit_zoned_spans_at(
    layout: &LayoutRef,
    row_offset: u64,
    visit: &mut impl FnMut(ZonedSpan<'_>) -> bool,
) -> bool {
    match classify_zoned_node(layout) {
        None => false,
        Some(ZonedNode::Empty) => true,
        Some(ZonedNode::Leaf {
            row_count,
            nzones,
            zone_len,
        }) => visit(ZonedSpan {
            row_offset,
            row_count,
            nzones,
            zone_len,
            layout,
        }),
        Some(ZonedNode::Chunked { nslots }) => {
            let mut cursor = row_offset;
            for slot in 0..nslots {
                let Ok(maybe_child) = layout.slot(slot) else {
                    return false;
                };
                let Some(child) = maybe_child else {
                    continue;
                };
                let child_rows = child.row_count();
                if child_rows == 0 {
                    continue;
                }
                if !visit_zoned_spans_at(&child, cursor, visit) {
                    return false;
                }
                let Some(next_cursor) = cursor.checked_add(child_rows) else {
                    return false;
                };
                cursor = next_cursor;
            }
            let Some(expected_end) = row_offset.checked_add(layout.row_count()) else {
                return false;
            };
            cursor == expected_end
        }
        Some(ZonedNode::Wrapper(data_child)) => {
            visit_zoned_spans_at(&data_child, row_offset, visit)
        }
    }
}

/// Walks every `Zoned` leaf span beneath `layout` in exact row order with
/// cumulative file-relative row offsets and zero intermediate `Vec` allocation.
///
/// Validates contiguous coverage of `0..layout.row_count()`, traverses
/// non-empty `Chunked` children via `nslots()`/`slot()`, and descends
/// single-data-child wrappers (such as `Bloom`) only when slot 0's row count
/// matches `layout.row_count()`. Returns `false` if any branch lacks `Zoned`
/// coverage, has a row-count gap, or `visit` returns `false` to stop early.
pub fn visit_zoned_spans(layout: &LayoutRef, mut visit: impl FnMut(ZonedSpan<'_>) -> bool) -> bool {
    visit_zoned_spans_at(layout, 0, &mut visit)
}

/// Zero-allocation pre-pass that counts `(span_count, total_nzones)` beneath
/// `layout` and validates complete contiguous `Zoned` coverage of
/// `0..layout.row_count()`.
#[must_use]
pub fn count_zoned_spans(layout: &LayoutRef) -> Option<(usize, usize)> {
    let mut spans = 0_usize;
    let mut nzones = 0_usize;
    let ok = visit_zoned_spans(layout, |span| {
        spans = spans.saturating_add(1);
        nzones = nzones.saturating_add(span.nzones);
        true
    });
    ok.then_some((spans, nzones))
}

/// Recursive async implementation of [`visit_zoned_spans_async`] starting at
/// `row_offset`.
fn visit_zoned_spans_async_at<'a, C, E, F>(
    layout: &'a LayoutRef,
    row_offset: u64,
    ctx: &'a mut C,
    visit: &'a F,
) -> futures_util::future::BoxFuture<'a, Result<bool, E>>
where
    C: Send + 'a,
    E: Send + 'a,
    F: for<'b> Fn(&'b mut C, ZonedSpan<'b>) -> futures_util::future::BoxFuture<'b, Result<bool, E>>
        + Sync
        + 'a,
{
    Box::pin(async move {
        match classify_zoned_node(layout) {
            None => Ok(false),
            Some(ZonedNode::Empty) => Ok(true),
            Some(ZonedNode::Leaf {
                row_count,
                nzones,
                zone_len,
            }) => {
                visit(
                    ctx,
                    ZonedSpan {
                        row_offset,
                        row_count,
                        nzones,
                        zone_len,
                        layout,
                    },
                )
                .await
            }
            Some(ZonedNode::Chunked { nslots }) => {
                let mut cursor = row_offset;
                for slot in 0..nslots {
                    let Ok(maybe_child) = layout.slot(slot) else {
                        return Ok(false);
                    };
                    let Some(child) = maybe_child else {
                        continue;
                    };
                    let child_rows = child.row_count();
                    if child_rows == 0 {
                        continue;
                    }
                    if !visit_zoned_spans_async_at(&child, cursor, ctx, visit).await? {
                        return Ok(false);
                    }
                    let Some(next_cursor) = cursor.checked_add(child_rows) else {
                        return Ok(false);
                    };
                    cursor = next_cursor;
                }
                let Some(expected_end) = row_offset.checked_add(layout.row_count()) else {
                    return Ok(false);
                };
                Ok(cursor == expected_end)
            }
            Some(ZonedNode::Wrapper(data_child)) => {
                visit_zoned_spans_async_at(&data_child, row_offset, ctx, visit).await
            }
        }
    })
}

/// Async counterpart to [`visit_zoned_spans`] for callers that read per-span
/// `Zoned` stats asynchronously without pre-allocating a `Vec` of spans.
///
/// Shares the exact same node classification, contiguous `0..row_count`
/// validation, `Chunked` slot traversal, and single-data-child wrapper descent
/// as [`visit_zoned_spans`].
///
/// # Errors
///
/// Propagates any error `E` returned by `visit` (for example query
/// cancellation).
pub fn visit_zoned_spans_async<'a, C, E, F>(
    layout: &'a LayoutRef,
    ctx: &'a mut C,
    visit: &'a F,
) -> futures_util::future::BoxFuture<'a, Result<bool, E>>
where
    C: Send + 'a,
    E: Send + 'a,
    F: for<'b> Fn(&'b mut C, ZonedSpan<'b>) -> futures_util::future::BoxFuture<'b, Result<bool, E>>
        + Sync
        + 'a,
{
    visit_zoned_spans_async_at(layout, 0, ctx, visit)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use iceberg::writer::file_writer::variant_shredding::{VariantLayout, VariantSampler};
    use wyrd_spec::DataTenantId;

    use super::variant_residual_share;
    use crate::vortex::tests::{open, write_sealed};

    /// The share of `batch` written through the Bifrost Vortex writer,
    /// shredded with `layout`'s Variant layout.
    fn share(batch: &RecordBatch, layout: &VariantLayout) -> Option<f64> {
        let shredded = layout.shred(batch).expect("shred");
        let file = open(write_sealed(&shredded, &[], DataTenantId::new_v7()));
        variant_residual_share(file.footer())
    }

    /// An unshredded column is all residual and a fully shredded one mostly
    /// not, whether the Variant is a column or inside a List of Structs.
    #[test]
    fn residual_share_measures_unshredded_bytes() {
        let json: ArrayRef = Arc::new(StringArray::from_iter_values(
            (0..1_000).map(|row| format!(r#"{{"a":{row},"b":"text {row}"}}"#)),
        ));
        let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
            .expect("valid JSON")
            .into();
        let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage");
        let schema = Arc::new(Schema::new(vec![wyrd_types::variant::variant_field(
            "v", true,
        )]));
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![variant]).expect("batch");

        assert_eq!(share(&batch, &VariantLayout::default()), Some(1.0));

        let policy = crate::parquet::BIFROST_VARIANT_SHREDDING;
        let mut sampler = VariantSampler::new(&schema, policy, 0, &[batch.num_rows()]);
        sampler
            .offer(&batch, &vec![0; batch.num_rows()], 0)
            .expect("sample");
        let shredded = share(&batch, &sampler.layout()).expect("Variant bytes");
        assert!(
            shredded < 0.5,
            "shredded keys leave the residual: {shredded}"
        );

        let attributes = wyrd_types::variant::variant_field("attributes", true);
        let element = Field::new(
            "element",
            DataType::Struct(vec![attributes.clone()].into()),
            true,
        );
        let events = arrow::array::ListArray::new(
            Arc::new(element.clone()),
            arrow::buffer::OffsetBuffer::from_lengths(vec![1; batch.num_rows()]),
            Arc::new(arrow::array::StructArray::new(
                vec![attributes].into(),
                vec![Arc::clone(batch.column(0))],
                None,
            )),
            None,
        );
        let nested = Arc::new(Schema::new(vec![Field::new(
            "events",
            DataType::List(Arc::new(element)),
            true,
        )]));
        let nested_batch =
            RecordBatch::try_new(Arc::clone(&nested), vec![Arc::new(events)]).expect("batch");
        assert_eq!(share(&nested_batch, &VariantLayout::default()), Some(1.0));
        let mut sampler = VariantSampler::new(&nested, policy, 0, &[nested_batch.num_rows()]);
        sampler
            .offer(&nested_batch, &vec![0; nested_batch.num_rows()], 0)
            .expect("sample");
        let nested_share = share(&nested_batch, &sampler.layout()).expect("Variant bytes");
        assert!(
            nested_share < 0.5,
            "nested keys leave the residual: {nested_share}"
        );

        let plain = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("v", DataType::Utf8, true)])),
            vec![Arc::new(StringArray::from(vec![Some("a"), None]))],
        )
        .expect("batch");
        assert_eq!(share(&plain, &VariantLayout::default()), None);
    }

    fn field_with_id(name: &str, data_type: DataType, nullable: bool, id: i32) -> Field {
        Field::new(name, data_type, nullable).with_metadata(std::collections::HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    }

    fn variant_field_with_id(name: &str, nullable: bool, id: i32) -> Field {
        let field = wyrd_types::variant::variant_field(name, nullable);
        let mut metadata = field.metadata().clone();
        metadata.insert(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        );
        field.with_metadata(metadata)
    }

    /// Builds a four-row batch with nullable nested structs, an all-null
    /// struct, and a nullable Variant. Row 1's `resource` is NULL over extreme
    /// hidden child values, so unmasked ancestor nulls would leak into bounds.
    ///
    /// # Panics
    /// Panics when the fixture JSON, Variant cast, or batch cannot be built.
    fn nested_struct_and_variant_batch() -> (Arc<Schema>, RecordBatch) {
        use arrow::array::{BinaryArray, Int64Array, StructArray};
        use arrow::buffer::NullBuffer;
        use arrow::datatypes::Fields;

        let nested_fields = Fields::from(vec![
            field_with_id("tag", DataType::Binary, true, 6),
            field_with_id("wide", DataType::Binary, true, 7),
        ]);
        let resource_fields = Fields::from(vec![
            field_with_id("service", DataType::Utf8, true, 3),
            field_with_id("rank", DataType::Int64, false, 4),
            field_with_id("nested", DataType::Struct(nested_fields.clone()), true, 5),
        ]);
        let all_null_fields = Fields::from(vec![field_with_id("x", DataType::Int64, false, 9)]);
        let schema = Arc::new(Schema::new(vec![
            field_with_id("id", DataType::Int64, false, 1),
            field_with_id(
                "resource",
                DataType::Struct(resource_fields.clone()),
                true,
                2,
            ),
            field_with_id(
                "all_null",
                DataType::Struct(all_null_fields.clone()),
                true,
                8,
            ),
            variant_field_with_id("doc", true, 10),
        ]));

        // Row 1 has `resource = NULL`; its hidden child values are deliberately
        // extreme so any failure to mask ancestor-null rows would leak into
        // bounds or under-report null counts.
        let ids: ArrayRef = Arc::new(Int64Array::from(vec![10, 20, 30, 40]));
        let service: ArrayRef = Arc::new(StringArray::from(vec![
            Some("beta"),
            Some("aaa-hidden"),
            None,
            Some("delta"),
        ]));
        let rank: ArrayRef = Arc::new(Int64Array::from(vec![100, i64::MIN, 200, 300]));
        let long_a = vec![b'a'; 80];
        let long_z = vec![b'z'; 80];
        let tag: ArrayRef = Arc::new(BinaryArray::from(vec![
            Some(b"k1".as_slice()),
            Some(b"k0".as_slice()),
            Some(b"k9".as_slice()),
            Some(b"k2".as_slice()),
        ]));
        let wide: ArrayRef = Arc::new(BinaryArray::from(vec![
            Some(long_a.as_slice()),
            Some(long_z.as_slice()),
            None,
            Some(long_z.as_slice()),
        ]));
        let nested: ArrayRef = Arc::new(StructArray::new(
            nested_fields,
            vec![tag, wide],
            Some(NullBuffer::from(vec![true, true, false, true])),
        ));
        let resource: ArrayRef = Arc::new(StructArray::new(
            resource_fields,
            vec![service, rank, nested],
            Some(NullBuffer::from(vec![true, false, true, true])),
        ));
        let all_null: ArrayRef = Arc::new(StructArray::new(
            all_null_fields,
            vec![Arc::new(Int64Array::from(vec![1, 2, 3, 4])) as ArrayRef],
            Some(NullBuffer::new_null(4)),
        ));
        let json: ArrayRef = Arc::new(StringArray::from(vec![
            Some(r#"{"a":1}"#),
            None,
            Some(r#"{"a":2}"#),
            None,
        ]));
        let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
            .expect("valid JSON")
            .into();
        let doc = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage");

        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, resource, all_null, doc])
            .expect("batch");
        (schema, batch)
    }

    /// A Vortex file with nullable structs (including nested structs and an
    /// all-null struct) and a nullable Variant exports Iceberg manifest counts,
    /// null counts, bounds, and column-size keys matching Parquet's
    /// `parquet_to_data_file_builder`, while preserving exact per-leaf
    /// uncompressed sizes.
    #[test]
    fn nested_struct_and_variant_data_file_matches_parquet() {
        use std::collections::BTreeSet;

        use super::{column_bytes, iceberg_data_file, row_bytes};

        let (schema, batch) = nested_struct_and_variant_batch();

        // Arm C: Parquet reference via iceberg-rust's ParquetWriter::parquet_to_data_file_builder.
        let parquet_df = parquet_reference_data_file(&schema, &batch);

        // Arm B: Bifrost Vortex writer + evidence::iceberg_data_file.
        let vortex_bytes = write_sealed(&batch, &[], DataTenantId::new_v7());
        let vortex_len = u64::try_from(vortex_bytes.len()).expect("len");
        let file = open(vortex_bytes);
        let vortex_df =
            iceberg_data_file(&schema, file.footer(), "memory://ref.vortex", vortex_len)
                .expect("vortex data file");

        assert_eq!(vortex_df.record_count(), parquet_df.record_count());
        assert_eq!(vortex_df.value_counts(), parquet_df.value_counts());
        assert_eq!(
            vortex_df.null_value_counts(),
            parquet_df.null_value_counts()
        );
        assert_eq!(vortex_df.lower_bounds(), parquet_df.lower_bounds());
        assert_eq!(vortex_df.upper_bounds(), parquet_df.upper_bounds());

        let vortex_size_keys: BTreeSet<_> = vortex_df.column_sizes().keys().copied().collect();
        let parquet_size_keys: BTreeSet<_> = parquet_df.column_sizes().keys().copied().collect();
        assert_eq!(vortex_size_keys, parquet_size_keys);
        for (&id, &size) in vortex_df.column_sizes() {
            assert!(size > 0, "field {id} reported zero compressed size");
        }

        // Variant must never export bounds, and must export counts/nulls.
        assert!(!vortex_df.lower_bounds().contains_key(&10));
        assert!(!vortex_df.upper_bounds().contains_key(&10));
        assert_eq!(vortex_df.value_counts().get(&10), Some(&4));
        assert_eq!(vortex_df.null_value_counts().get(&10), Some(&2));

        // Exact per-leaf uncompressed sizes remain populated for scan_sizing.
        for col in ["id", "resource", "all_null", "doc"] {
            assert!(
                column_bytes(file.footer(), |name| name == col) > 0,
                "column {col} lost uncompressed bytes"
            );
        }
        assert!(row_bytes(file.footer(), &schema, None) > 0);
    }

    /// Builds the Parquet reference Iceberg data file for `batch` through
    /// iceberg-rust's `ParquetWriter::parquet_to_data_file_builder`.
    ///
    /// # Panics
    /// Panics when the batch cannot be written to Parquet or its Iceberg schema
    /// or data file cannot be built.
    fn parquet_reference_data_file(
        schema: &Arc<Schema>,
        batch: &RecordBatch,
    ) -> iceberg::spec::DataFile {
        use iceberg::writer::file_writer::ParquetWriter;
        use parquet::arrow::ArrowWriter;
        use parquet::file::properties::{EnabledStatistics, WriterProperties};

        let mut parquet_bytes = Vec::new();
        let props = WriterProperties::builder()
            .set_statistics_enabled(EnabledStatistics::Chunk)
            .build();
        let mut pw = ArrowWriter::try_new(&mut parquet_bytes, Arc::clone(schema), Some(props))
            .expect("parquet writer");
        pw.write(batch).expect("parquet write");
        let parquet_meta = pw.close().expect("parquet close");
        let iceberg_schema =
            Arc::new(crate::tables::iceberg_schema_for(schema).expect("iceberg schema"));
        ParquetWriter::parquet_to_data_file_builder(
            iceberg_schema,
            Arc::new(parquet_meta),
            parquet_bytes.len(),
            "memory://ref.parquet".to_owned(),
            std::collections::HashMap::new(),
        )
        .expect("parquet data file builder")
        .build()
        .expect("parquet data file")
    }

    fn compare_vortex_and_parquet_data_file(
        schema: &Arc<Schema>,
        batch: &RecordBatch,
    ) -> (iceberg::spec::DataFile, iceberg::spec::DataFile) {
        use std::collections::BTreeSet;

        use super::iceberg_data_file;

        let parquet_df = parquet_reference_data_file(schema, batch);

        let vortex_bytes = write_sealed(batch, &[], DataTenantId::new_v7());
        let vortex_len = u64::try_from(vortex_bytes.len()).expect("len");
        let file = open(vortex_bytes);
        let vortex_df = iceberg_data_file(schema, file.footer(), "memory://ref.vortex", vortex_len)
            .expect("vortex data file");

        assert_eq!(vortex_df.record_count(), parquet_df.record_count());
        let vortex_size_keys: BTreeSet<_> = vortex_df.column_sizes().keys().copied().collect();
        let parquet_size_keys: BTreeSet<_> = parquet_df.column_sizes().keys().copied().collect();
        assert_eq!(
            vortex_size_keys, parquet_size_keys,
            "column_sizes keys differ"
        );
        for (&id, &size) in vortex_df.column_sizes() {
            assert!(size > 0, "field {id} reported zero compressed size");
        }
        assert_eq!(
            vortex_df.value_counts(),
            parquet_df.value_counts(),
            "value_counts differ"
        );
        assert_eq!(
            vortex_df.null_value_counts(),
            parquet_df.null_value_counts(),
            "null_value_counts differ"
        );
        assert_eq!(
            vortex_df.lower_bounds(),
            parquet_df.lower_bounds(),
            "lower_bounds differ"
        );
        assert_eq!(
            vortex_df.upper_bounds(),
            parquet_df.upper_bounds(),
            "upper_bounds differ"
        );
        (vortex_df, parquet_df)
    }

    #[test]
    fn variant_inside_nullable_struct_matches_parquet() {
        use arrow::array::{Int64Array, StructArray};
        use arrow::buffer::NullBuffer;
        use arrow::datatypes::Fields;

        let make_variant = |values: Vec<Option<&str>>| -> ArrayRef {
            let json: ArrayRef = Arc::new(StringArray::from(values));
            let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
                .expect("valid JSON")
                .into();
            arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
                .expect("Variant storage")
        };

        let wrapper_fields = Fields::from(vec![
            variant_field_with_id("nullable_v", true, 3),
            variant_field_with_id("required_v", false, 4),
        ]);
        let schema = Arc::new(Schema::new(vec![
            field_with_id("id", DataType::Int64, false, 1),
            field_with_id("wrapper", DataType::Struct(wrapper_fields.clone()), true, 2),
        ]));

        // Row 0: struct valid, nullable_v valid, required_v valid
        // Row 1: struct NULL, nullable_v valid (hidden), required_v valid (hidden)
        // Row 2: struct valid, nullable_v NULL, required_v valid
        // Row 3: struct NULL, nullable_v NULL, required_v valid (hidden)
        let ids: ArrayRef = Arc::new(Int64Array::from(vec![1, 2, 3, 4]));
        let nullable_v = make_variant(vec![Some(r#"{"a":1}"#), Some(r#"{"a":2}"#), None, None]);
        let required_v = make_variant(vec![
            Some(r#"{"b":1}"#),
            Some(r#"{"b":2}"#),
            Some(r#"{"b":3}"#),
            Some(r#"{"b":4}"#),
        ]);
        let wrapper: ArrayRef = Arc::new(StructArray::new(
            wrapper_fields,
            vec![nullable_v, required_v],
            Some(NullBuffer::from(vec![true, false, true, false])),
        ));
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, wrapper]).expect("batch");

        let (vortex_df, _) = compare_vortex_and_parquet_data_file(&schema, &batch);
        assert_eq!(vortex_df.null_value_counts().get(&3), Some(&3));
        assert_eq!(vortex_df.null_value_counts().get(&4), Some(&2));
        assert!(!vortex_df.lower_bounds().contains_key(&3));
        assert!(!vortex_df.upper_bounds().contains_key(&3));
        assert!(!vortex_df.lower_bounds().contains_key(&4));
        assert!(!vortex_df.upper_bounds().contains_key(&4));
    }

    #[test]
    fn utf8_exact_and_truncated_bounds_match_parquet() {
        let schema = Arc::new(Schema::new(vec![
            field_with_id("short_s", DataType::Utf8, true, 1),
            field_with_id("exact64_s", DataType::Utf8, true, 2),
            field_with_id("long_ascii_s", DataType::Utf8, true, 3),
            field_with_id("long_multibyte_s", DataType::Utf8, true, 4),
            field_with_id("mixed_s", DataType::Utf8, true, 5),
        ]));

        let exact64_a = "a".repeat(64);
        let exact64_z = "z".repeat(64);
        let long_a = "a".repeat(80);
        let long_z = "z".repeat(80);
        // 62 ASCII bytes + 3-byte UTF-8 char '€' = 65 bytes; truncating at 64 bytes
        // cuts on a char boundary to 62 bytes (< 64), so length alone cannot prove exactness.
        let mb_a = format!("{}€", "a".repeat(62));
        let mb_z = format!("{}€", "z".repeat(62));

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![Some("alpha"), None, Some("omega")])) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    Some(exact64_a.as_str()),
                    Some(exact64_z.as_str()),
                    None,
                ])) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    Some(long_a.as_str()),
                    Some(long_z.as_str()),
                    None,
                ])) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    Some(mb_a.as_str()),
                    Some(mb_z.as_str()),
                    None,
                ])) as ArrayRef,
                // Min is short (exact), max is >64 bytes (truncated).
                Arc::new(StringArray::from(vec![
                    Some("aaa"),
                    Some(long_z.as_str()),
                    None,
                ])) as ArrayRef,
            ],
        )
        .expect("batch");

        let (vortex_df, _) = compare_vortex_and_parquet_data_file(&schema, &batch);
        assert!(vortex_df.lower_bounds().contains_key(&1));
        assert!(vortex_df.upper_bounds().contains_key(&1));
        assert!(vortex_df.lower_bounds().contains_key(&2));
        assert!(vortex_df.upper_bounds().contains_key(&2));
        assert!(!vortex_df.lower_bounds().contains_key(&3));
        assert!(!vortex_df.upper_bounds().contains_key(&3));
        assert!(!vortex_df.lower_bounds().contains_key(&4));
        assert!(!vortex_df.upper_bounds().contains_key(&4));
        assert!(vortex_df.lower_bounds().contains_key(&5));
        assert!(!vortex_df.upper_bounds().contains_key(&5));
    }

    /// `compressed_column_bytes` sums only the selected columns' segment bytes
    /// and is strictly smaller than uncompressed `column_bytes` on compressible
    /// long-text columns.
    ///
    /// # Panics
    ///
    /// Panics if the fixture batch cannot be constructed or any byte-size
    /// assertion fails.
    #[test]
    fn compressed_column_bytes_projects_selected_columns_only() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("url", DataType::Utf8, false),
        ]));
        let ids: ArrayRef = Arc::new(arrow::array::Int64Array::from_iter_values(0..2_048));
        let urls: ArrayRef = Arc::new(StringArray::from_iter_values((0..2_048).map(|idx| {
            format!(
                "https://example.com/analytics/page/{}/{idx}/repeated-path-segment-for-compression",
                idx % 16
            )
        })));
        let batch = RecordBatch::try_new(schema, vec![ids, urls]).expect("batch");
        let file = open(write_sealed(&batch, &[], DataTenantId::new_v7()));

        let id_compressed = super::compressed_column_bytes(file.footer(), |name| name == "id");
        let url_compressed = super::compressed_column_bytes(file.footer(), |name| name == "url");
        let all_compressed = super::compressed_column_bytes(file.footer(), |_| true);
        let url_uncompressed = super::column_bytes(file.footer(), |name| name == "url");

        assert!(id_compressed > 0);
        assert!(url_compressed > 0);
        assert_eq!(id_compressed + url_compressed, all_compressed);
        assert!(
            url_compressed < url_uncompressed,
            "compressed url bytes ({url_compressed}) must be smaller than uncompressed ({url_uncompressed})"
        );
    }

    /// `VortexFileSizingSummary::estimated_heap_bytes` accurately counts
    /// boxed slices once and each distinct `Arc<str>` allocation (two-word
    /// refcount header + string bytes rounded up to `usize` alignment) once,
    /// without double-counting shared Bloom/Variant name references or
    /// `size_of::<VortexFileSizingSummary>()`.
    ///
    /// # Panics
    ///
    /// Panics if constructing the wide schema batch fails or if the reported
    /// heap bytes disagree with the independently calculated layout.
    #[test]
    fn sizing_summary_estimated_heap_bytes_counts_wide_schema_and_shared_arcs_once() {
        use arrow::array::Int64Array;

        let make_variant = |values: Vec<Option<&str>>| -> ArrayRef {
            let json: ArrayRef = Arc::new(StringArray::from(values));
            let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
                .expect("valid JSON")
                .into();
            arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
                .expect("Variant storage")
        };

        // 64 columns with varying name lengths (exercising every alignment
        // remainder mod size_of::<usize>()), plus one Bloom column and one
        // Variant column whose Arc<str> names are shared with `columns`.
        let mut fields = Vec::with_capacity(64);
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(64);
        fields.push(field_with_id("bloom_trace_id", DataType::Utf8, false, 1));
        arrays.push(Arc::new(StringArray::from(vec!["t1", "t2"])) as ArrayRef);
        fields.push(variant_field_with_id("variant_attrs", true, 2));
        arrays.push(make_variant(vec![Some(r#"{"k":1}"#), Some(r#"{"k":2}"#)]));
        for idx in 2..64_usize {
            let suffix = "x".repeat(idx % 9);
            let name = format!("c{idx}_{suffix}");
            fields.push(field_with_id(
                &name,
                DataType::Int64,
                false,
                i32::try_from(idx + 1).expect("id"),
            ));
            arrays.push(Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef);
        }
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(Arc::clone(&schema), arrays).expect("wide batch");
        let file = open(write_sealed(
            &batch,
            &["bloom_trace_id"],
            DataTenantId::new_v7(),
        ));
        let summary = super::VortexFileSizingSummary::from_footer(file.footer());

        // Independently calculate heap allocation layout.
        let word = std::mem::size_of::<usize>();
        let align = std::mem::align_of::<usize>();
        let align_up = |n: usize| -> usize { n.div_ceil(align) * align };

        let expected_columns_slice = 64 * std::mem::size_of::<(Arc<str>, u64, u64)>();
        let expected_bloom_slice = std::mem::size_of::<Arc<str>>();
        let expected_variant_slice = std::mem::size_of::<Arc<str>>();
        let expected_arc_allocs: usize = schema
            .fields()
            .iter()
            .map(|f| align_up(2 * word + f.name().len()))
            .sum();
        let expected_total = expected_columns_slice
            + expected_bloom_slice
            + expected_variant_slice
            + expected_arc_allocs;

        assert_eq!(
            summary.estimated_heap_bytes(),
            expected_total,
            "estimated_heap_bytes must count boxed slices once and each distinct Arc<str> (with 2-word header + alignment) once without size_of::<Self>()"
        );
    }

    /// Schema of the `id` / `tag` zoned-span fixtures.
    fn id_tag_schema() -> Arc<Schema> {
        Arc::new(Schema::new(vec![
            field_with_id("id", DataType::Int64, false, 1),
            field_with_id("tag", DataType::Utf8, false, 2),
        ]))
    }

    /// `len` rows of `id = start..start + len` with `tag = "v{id}"`.
    ///
    /// # Panics
    /// Panics when the batch does not match `schema`.
    fn id_tag_batch(schema: &Arc<Schema>, start: i64, len: i64) -> RecordBatch {
        use arrow::array::Int64Array;

        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from_iter_values(start..(start + len))) as ArrayRef,
                Arc::new(StringArray::from_iter_values(
                    (start..(start + len)).map(|i| format!("v{i}")),
                )) as ArrayRef,
            ],
        )
        .expect("batch")
    }

    /// Writes a `Chunked(Zoned, Zoned)` file of two unequal chunks (12 rows
    /// from `id = 0`, 7 rows from `id = 100`), each a single 1,024-row zone.
    ///
    /// # Panics
    /// Panics when the chunks cannot be imported or the file cannot be written.
    async fn write_multi_chunk_zoned_file(
        session: &vortex::session::VortexSession,
        schema: &Arc<Schema>,
    ) -> Vec<u8> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::ChunkedArray;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::table::TableStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

        let make_batch = |start: i64, len: i64| id_tag_batch(schema, start, len);
        let chunk0 = session
            .arrow()
            .from_arrow_record_batch(make_batch(0, 12), schema)
            .expect("chunk0");
        let chunk1 = session
            .arrow()
            .from_arrow_record_batch(make_batch(100, 7), schema)
            .expect("chunk1");
        let dtype = chunk0.dtype().clone();
        let chunked = ChunkedArray::try_new(vec![chunk0, chunk1], dtype)
            .expect("chunked")
            .into_array();

        let zoned = ZonedStrategy::new(
            FlatLayoutStrategy::default(),
            FlatLayoutStrategy::default(),
            ZonedLayoutOptions {
                block_size: std::num::NonZeroUsize::new(1024).expect("nonzero"),
                ..ZonedLayoutOptions::default()
            },
        );
        let col_strategy: Arc<dyn LayoutStrategy> = Arc::new(ChunkedLayoutStrategy::new(zoned));
        let strategy = TableStrategy::new(Arc::clone(&col_strategy), col_strategy);
        let mut bytes = Vec::new();
        session
            .write_options()
            .with_strategy(Arc::new(strategy))
            .write(&mut bytes, chunked.to_array_stream())
            .await
            .expect("write multi-chunk zoned file");
        bytes
    }

    #[tokio::test]
    async fn visit_and_count_zoned_spans_multi_chunk_bloom_and_rejection() {
        use vortex::VortexSessionDefault as _;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::layouts::chunked::ChunkedLayout;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::table::TableStrategy;
        use vortex::layout::{LayoutStrategy, layout_children};
        use vortex::session::VortexSession;

        let schema = id_tag_schema();
        let make_batch = |start: i64, len: i64| id_tag_batch(&schema, start, len);

        // 1. Multi-chunk `Chunked(Zoned, Zoned)` with unequal chunk sizes.
        let session = VortexSession::default();
        let bytes = write_multi_chunk_zoned_file(&session, &schema).await;
        let multi_file = open(bytes);
        let id_col = multi_file
            .footer()
            .layout()
            .slot(1)
            .expect("slot 1")
            .expect("id column layout");

        assert_eq!(super::count_zoned_spans(&id_col), Some((2, 2)));
        let mut collected = Vec::new();
        assert!(super::visit_zoned_spans(&id_col, |span| {
            collected.push((span.row_offset, span.row_count, span.nzones, span.zone_len));
            true
        }));
        assert_eq!(collected, vec![(0, 12, 1, 1024), (12, 7, 1, 1024)]);

        // Async walker must visit the exact same spans in order.
        let mut async_collected: Vec<(u64, u64, usize, usize)> = Vec::new();
        let async_ok: Result<bool, ()> =
            super::visit_zoned_spans_async(&id_col, &mut async_collected, &|out, span| {
                out.push((span.row_offset, span.row_count, span.nzones, span.zone_len));
                Box::pin(async { Ok(true) })
            })
            .await;
        assert_eq!(async_ok, Ok(true));
        assert_eq!(async_collected, collected);

        // 2. Bloom wrapper around Zoned column must descend slot 0 cleanly.
        let bloom_batch = make_batch(0, 16);
        let bloom_file = open(write_sealed(&bloom_batch, &["tag"], DataTenantId::new_v7()));
        let tag_col = bloom_file
            .footer()
            .layout()
            .slot(2)
            .expect("slot 2")
            .expect("tag column layout");
        let (bloom_spans, bloom_zones) =
            super::count_zoned_spans(&tag_col).expect("Bloom(Zoned) must be accepted");
        assert!(bloom_spans >= 1 && bloom_zones >= 1);
        let mut bloom_rows = 0_u64;
        assert!(super::visit_zoned_spans(&tag_col, |span| {
            assert_eq!(span.row_offset, bloom_rows);
            bloom_rows += span.row_count;
            true
        }));
        assert_eq!(bloom_rows, 16);

        // 3. Non-zoned (`Flat`) layout must be rejected.
        let flat_col_strategy: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let flat_strategy = TableStrategy::new(Arc::clone(&flat_col_strategy), flat_col_strategy);
        let flat_arr = session
            .arrow()
            .from_arrow_record_batch(make_batch(0, 8), &schema)
            .expect("flat_arr");
        let mut flat_bytes = Vec::new();
        session
            .write_options()
            .with_strategy(Arc::new(flat_strategy))
            .write(&mut flat_bytes, flat_arr.to_array_stream())
            .await
            .expect("write flat file");
        let flat_file = open(flat_bytes);
        let flat_id_col = flat_file
            .footer()
            .layout()
            .slot(1)
            .expect("slot 1")
            .expect("flat id layout");
        assert_eq!(super::count_zoned_spans(&flat_id_col), None);
        assert!(!super::visit_zoned_spans(&flat_id_col, |_| true));

        // 4. Mixed `Chunked(Zoned, Flat)` where one branch lacks `Zoned`
        //    coverage must be rejected instead of dropping chunks.
        let zoned_child = id_col.slot(0).expect("chunk 0").expect("zoned chunk 0");
        let mixed_chunked = ChunkedLayout::new(
            zoned_child.row_count() + flat_id_col.row_count(),
            zoned_child.dtype().clone(),
            layout_children(vec![zoned_child, flat_id_col]),
        )
        .into_layout();
        assert_eq!(super::count_zoned_spans(&mixed_chunked), None);
        assert!(!super::visit_zoned_spans(&mixed_chunked, |_| true));
    }
}
