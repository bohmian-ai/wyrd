//! Combined Variant shredding layout derived from source Vortex footers.
//!
//! Mirrors `iceberg::writer::file_writer::variant_shredding::VariantLayout::combine`
//! for Vortex source files: every source file's `wyrd.variant.v1` layout and
//! per-leaf zone-map `null_count` statistics are combined across all inputs in
//! the rewrite plan before writing outputs. Types in the same family widen
//! together and sum their non-null counts; across families the type covering
//! more rows wins; leaves below `policy.min_frequency` of combined non-null
//! roots are dropped; children per object node are capped at
//! `policy.max_emitted_children`.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, LargeListArray, ListArray, RecordBatch, StructArray};
use arrow::datatypes::{DataType, Field, FieldRef, Fields, Schema, TimeUnit};
use futures_util::TryStreamExt;
use iceberg::writer::file_writer::variant_shredding::VariantShreddingPolicy;
use num_traits::ToPrimitive as _;
use parquet_variant_compute::{VariantArray, shred_variant};
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::struct_::StructArrayExt;
use vortex::arrow::ArrowSessionExt;
use vortex::dtype::DType;
use vortex::expr::{root, select};
use vortex::file::VortexFile;
use vortex::layout::layouts::zoned::{LegacyStats, Zoned};
use vortex::layout::scan::scan_builder::ScanBuilder;
use vortex::layout::segments::SegmentSource;
use vortex::layout::{LayoutChildType, LayoutReaderContext, LayoutRef};
use vortex::session::VortexSession;

use crate::vortex::variant::WyrdVariant;

/// Per-leaf `(scalar_family, non_null_rows)` observations across source files.
type LeafCounts = BTreeMap<Vec<String>, Vec<(ScalarFamily, usize)>>;

/// Combined shredding layout for every Variant column (top-level or nested
/// inside structs and lists) in one Forge Vortex rewrite plan.
#[derive(Clone, Debug, Default)]
pub(crate) struct CombinedVariantLayout {
    /// `(field_path, shredding_type)` pairs to pass to [`shred_variant`].
    fields: Vec<(Vec<String>, DataType)>,
}

impl CombinedVariantLayout {
    /// Whether no Variant field in this plan is shredded.
    #[must_use]
    pub(crate) fn is_unshredded(&self) -> bool {
        self.fields.is_empty()
    }

    /// Combines the Variant layouts of every source `VortexFile` in `sources`
    /// under `policy` for all Variant fields declared in `logical`.
    ///
    /// # Errors
    ///
    /// Returns a string error when a source layout's children or zone-map
    /// statistics cannot be read.
    pub(crate) async fn combine_vortex_sources(
        logical: &Schema,
        sources: &[VortexFile],
        session: &VortexSession,
        policy: &VariantShreddingPolicy,
    ) -> Result<Self, String> {
        let variant_paths = variant_field_paths(logical.fields());
        if variant_paths.is_empty() || sources.is_empty() {
            return Ok(Self::default());
        }

        let mut roots: BTreeMap<Vec<String>, usize> = BTreeMap::new();
        let mut leaves: BTreeMap<Vec<String>, LeafCounts> = BTreeMap::new();

        for vxf in sources {
            let segment_source = vxf.segment_source();
            let mut found = Vec::new();
            let mut path = Vec::new();
            collect_wyrd_variants(vxf.footer().layout(), &mut path, &mut found)
                .map_err(|e| format!("read Vortex Variant layout tree: {e}"))?;

            for (field_path, layout) in found {
                if !variant_paths.contains(&field_path) {
                    continue;
                }
                let Some(variant) = layout.as_opt::<WyrdVariant>() else {
                    continue;
                };
                let non_null_roots = usize::try_from(
                    layout
                        .row_count()
                        .saturating_sub(variant.null_count().unwrap_or(0)),
                )
                .unwrap_or(usize::MAX);
                *roots.entry(field_path.clone()).or_default() += non_null_roots;

                let Some(DType::Struct(..)) = variant.typed_value() else {
                    continue;
                };
                let children = layout
                    .children()
                    .map_err(|e| format!("read WyrdVariant children: {e}"))?;
                let typed_child = children.iter().zip(layout.child_types()).find_map(
                    |(child, kind)| match kind {
                        LayoutChildType::Auxiliary(name) if name.as_ref() == "typed_value" => {
                            Some(child.clone())
                        }
                        LayoutChildType::Field(name) if name.as_ref() == "typed_value" => {
                            Some(child.clone())
                        }
                        _ => None,
                    },
                );
                let Some(typed_child) = typed_child else {
                    continue;
                };

                let mut leaf_path = Vec::new();
                let mut leaf_specs = Vec::new();
                collect_shredded_leaves(&typed_child, &mut leaf_path, &mut leaf_specs)
                    .map_err(|e| format!("walk shredded Variant leaves: {e}"))?;

                let field_leaves = leaves.entry(field_path).or_default();
                for (leaf_path, leaf_layout) in leaf_specs {
                    let arrow_field = session
                        .arrow()
                        .to_arrow_field("typed_value", leaf_layout.dtype())
                        .map_err(|e| format!("convert Variant leaf dtype to Arrow: {e}"))?;
                    let Some(family) = ScalarFamily::from_data_type(arrow_field.data_type()) else {
                        continue;
                    };
                    let non_null =
                        non_null_leaf_count(&leaf_layout, &segment_source, session).await?;
                    field_leaves
                        .entry(leaf_path)
                        .or_default()
                        .push((family, non_null));
                }
            }
        }

        let mut fields = Vec::new();
        for field_path in variant_paths {
            let root_count = roots.get(&field_path).copied().unwrap_or(0);
            if root_count == 0 {
                continue;
            }
            let Some(field_leaves) = leaves.remove(&field_path) else {
                continue;
            };
            let min_count = root_count
                .to_f64()
                .and_then(|rows| (rows * policy.min_frequency).ceil().max(1.0).to_usize())
                .unwrap_or(1);

            let mut tree = ObjectNode::default();
            for (leaf_path, typed) in field_leaves {
                let Some((family, count)) = ScalarFamily::winner(typed) else {
                    continue;
                };
                if count >= min_count {
                    tree.insert(&leaf_path, family, count);
                }
            }
            if let Some(shredding_type) = tree.into_shredding_type(policy) {
                fields.push((field_path, shredding_type));
            }
        }

        Ok(Self { fields })
    }

    /// Shreds every Variant field this layout names and returns the physical
    /// batch, preserving field metadata and nullability at every nesting depth.
    ///
    /// # Errors
    ///
    /// Returns a string error when a named field is missing or Arrow refuses
    /// to shred it.
    pub(crate) fn shred(&self, batch: &RecordBatch) -> Result<RecordBatch, String> {
        if self.is_unshredded() {
            return Ok(batch.clone());
        }
        let schema = batch.schema();
        let mut fields: Vec<FieldRef> = schema.fields().iter().cloned().collect();
        let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
        for (path, shredding_type) in &self.fields {
            let index = schema
                .index_of(&path[0])
                .map_err(|e| format!("missing Variant column {}: {e}", path[0]))?;
            (fields[index], columns[index]) =
                shred_field_at_path(&fields[index], &columns[index], &path[1..], shredding_type)?;
        }
        let physical = Schema::new_with_metadata(fields, schema.metadata().clone());
        RecordBatch::try_new(Arc::new(physical), columns)
            .map_err(|e| format!("assemble shredded Variant batch: {e}"))
    }
}

/// Returns every Variant field path (struct field names from the root) declared
/// in `fields`, descending through `Struct`, `List`, and `LargeList`.
pub(crate) fn variant_field_paths(fields: &Fields) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut path = Vec::new();
    for field in fields {
        collect_variant_field_paths(field, &mut path, &mut out);
    }
    out
}

/// Recursively collects Variant field paths under `field`.
fn collect_variant_field_paths(
    field: &FieldRef,
    path: &mut Vec<String>,
    out: &mut Vec<Vec<String>>,
) {
    path.push(field.name().clone());
    collect_variant_field_paths_at(field, path, out);
    path.pop();
}

/// Recursively collects Variant field paths using the already-pushed `path`.
fn collect_variant_field_paths_at(
    field: &FieldRef,
    path: &mut Vec<String>,
    out: &mut Vec<Vec<String>>,
) {
    if wyrd_types::variant::is_variant(field) {
        out.push(path.clone());
        return;
    }
    match field.data_type() {
        DataType::Struct(children) => {
            for child in children {
                collect_variant_field_paths(child, path, out);
            }
        }
        DataType::List(item) | DataType::LargeList(item) => {
            collect_variant_field_paths_at(item, path, out);
        }
        _ => {}
    }
}

/// Walks a Vortex layout tree and collects every [`WyrdVariant`] layout with
/// its struct-field path from the root.
fn collect_wyrd_variants(
    layout: &LayoutRef,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, LayoutRef)>,
) -> vortex::error::VortexResult<()> {
    if !path.is_empty() && layout.as_opt::<WyrdVariant>().is_some() {
        out.push((path.clone(), layout.clone()));
        return Ok(());
    }
    for (child, kind) in layout.children()?.iter().zip(layout.child_types()) {
        if let LayoutChildType::Field(name) = &kind {
            path.push(name.as_ref().to_owned());
            collect_wyrd_variants(child, path, out)?;
            path.pop();
        } else {
            collect_wyrd_variants(child, path, out)?;
        }
    }
    Ok(())
}

/// Walks a shredded object `typed_value` layout subtree and collects each
/// scalar leaf's `(object_key_path, typed_value_layout)`.
fn collect_shredded_leaves(
    layout: &LayoutRef,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, LayoutRef)>,
) -> vortex::error::VortexResult<()> {
    // Unwrap transparent wrappers (Chunked, Zoned, etc.) to reach the Struct layout.
    let children = layout.children()?;
    let child_types: Vec<LayoutChildType> = layout.child_types().collect();
    let has_field_children = child_types
        .iter()
        .any(|k| matches!(k, LayoutChildType::Field(_)));
    if !has_field_children {
        for (child, kind) in children.iter().zip(child_types) {
            if matches!(kind, LayoutChildType::Transparent(_)) {
                collect_shredded_leaves(child, path, out)?;
            }
        }
        return Ok(());
    }

    // Inside a shredded object struct, each field `k` is a `Struct { value?, typed_value? }`.
    for (field_layout, kind) in children.iter().zip(child_types) {
        let LayoutChildType::Field(field_name) = kind else {
            continue;
        };
        path.push(field_name.as_ref().to_owned());
        collect_shredded_field_slot(field_layout, path, out)?;
        path.pop();
    }
    Ok(())
}

/// Inspects one shredded object field's `{ value?, typed_value? }` struct layout.
fn collect_shredded_field_slot(
    layout: &LayoutRef,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, LayoutRef)>,
) -> vortex::error::VortexResult<()> {
    let children = layout.children()?;
    let child_types: Vec<LayoutChildType> = layout.child_types().collect();
    let has_field_children = child_types
        .iter()
        .any(|k| matches!(k, LayoutChildType::Field(_)));
    if !has_field_children {
        for (child, kind) in children.iter().zip(child_types) {
            if matches!(kind, LayoutChildType::Transparent(_)) {
                collect_shredded_field_slot(child, path, out)?;
            }
        }
        return Ok(());
    }

    for (child, kind) in children.iter().zip(child_types) {
        if let LayoutChildType::Field(name) = kind
            && name.as_ref() == "typed_value"
        {
            if matches!(child.dtype(), DType::Struct(..)) {
                collect_shredded_leaves(child, path, out)?;
            } else {
                out.push((path.clone(), child.clone()));
            }
        }
    }
    Ok(())
}

/// Reads the exact non-null value count of one shredded scalar leaf from its
/// `Zoned` / `LegacyStats` zone map, falling back to `layout.row_count()` when
/// no zone map records `null_count`.
async fn non_null_leaf_count(
    layout: &LayoutRef,
    segment_source: &Arc<dyn SegmentSource>,
    session: &VortexSession,
) -> Result<usize, String> {
    let total = layout.row_count();
    let nulls = match sum_zoned_null_counts(layout, segment_source, session).await? {
        Some(nulls) => nulls,
        None => count_leaf_nulls_direct(layout, segment_source, session).await?,
    };
    Ok(usize::try_from(total.saturating_sub(nulls)).unwrap_or(usize::MAX))
}

/// Counts nulls directly from an unzoned leaf layout when no `Zoned` zone map
/// is present.
async fn count_leaf_nulls_direct(
    layout: &LayoutRef,
    segment_source: &Arc<dyn SegmentSource>,
    session: &VortexSession,
) -> Result<u64, String> {
    let reader = layout
        .new_reader(
            Arc::from("leaf"),
            Arc::clone(segment_source),
            session,
            &LayoutReaderContext::default(),
        )
        .map_err(|e| format!("open unzoned Variant leaf reader: {e}"))?;
    let stream = ScanBuilder::new(session.clone(), reader)
        .into_array_stream()
        .map_err(|e| format!("scan unzoned Variant leaf: {e}"))?;
    let chunks: Vec<vortex::array::ArrayRef> = stream
        .try_collect()
        .await
        .map_err(|e| format!("collect unzoned Variant leaf chunks: {e}"))?;
    let mut exec = session.create_execution_ctx();
    let mut nulls = 0_u64;
    for chunk in chunks {
        let count = vortex::array::aggregate_fn::fns::null_count::null_count(&chunk, &mut exec)
            .map_err(|e| format!("count unzoned Variant leaf nulls: {e}"))?;
        nulls = nulls.saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }
    Ok(nulls)
}

/// Sums `null_count` across every `Zoned` / `LegacyStats` zone map beneath
/// `layout`, returning `None` when no zone map is present.
fn sum_zoned_null_counts<'a>(
    layout: &'a LayoutRef,
    segment_source: &'a Arc<dyn SegmentSource>,
    session: &'a VortexSession,
) -> futures_util::future::BoxFuture<'a, Result<Option<u64>, String>> {
    Box::pin(async move {
        if layout.as_opt::<Zoned>().is_some() || layout.as_opt::<LegacyStats>().is_some() {
            let children = layout
                .children()
                .map_err(|e| format!("read Zoned layout children: {e}"))?;
            let Some(zones) = children.get(1) else {
                return Ok(None);
            };
            let null_count_col = match zones.dtype() {
                DType::Struct(fields, _) => fields
                    .names()
                    .iter()
                    .find(|n| n.as_ref().contains("null_count"))
                    .map(|n| n.as_ref().to_owned()),
                _ => None,
            };
            let Some(null_count_col) = null_count_col else {
                return Ok(None);
            };
            let reader = zones
                .new_reader(
                    Arc::from("zones"),
                    Arc::clone(segment_source),
                    session,
                    &LayoutReaderContext::default(),
                )
                .map_err(|e| format!("open Zoned stats reader: {e}"))?;
            let projection = select([null_count_col.as_str()], root())
                .bind(zones.dtype())
                .map_err(|e| format!("bind null_count projection: {e}"))?;
            let stream = ScanBuilder::new(session.clone(), reader)
                .with_projection(projection)
                .into_array_stream()
                .map_err(|e| format!("scan Zoned null_count: {e}"))?;
            let chunks: Vec<vortex::array::ArrayRef> = stream
                .try_collect()
                .await
                .map_err(|e| format!("collect Zoned null_count chunks: {e}"))?;
            let mut exec = session.create_execution_ctx();
            let mut total_nulls = 0_u64;
            for chunk in chunks {
                let struct_arr = chunk
                    .execute::<vortex::array::arrays::StructArray>(&mut exec)
                    .map_err(|e| format!("execute Zoned stats struct: {e}"))?;
                let nc = struct_arr
                    .unmasked_field_by_name(null_count_col.as_str())
                    .map_err(|e| format!("read Zoned null_count field: {e}"))?;
                let prim = nc
                    .clone()
                    .execute::<vortex::array::arrays::PrimitiveArray>(&mut exec)
                    .map_err(|e| format!("execute Zoned null_count primitive: {e}"))?;
                for idx in 0..prim.len() {
                    if let Some(scalar) = prim
                        .execute_scalar(idx, &mut exec)
                        .ok()
                        .and_then(|s| s.as_primitive_opt()?.typed_value::<u64>())
                    {
                        total_nulls = total_nulls.saturating_add(scalar);
                    }
                }
            }
            return Ok(Some(total_nulls));
        }

        let children = layout
            .children()
            .map_err(|e| format!("read leaf layout children: {e}"))?;
        let mut any = false;
        let mut total = 0_u64;
        for (child, kind) in children.iter().zip(layout.child_types()) {
            if matches!(kind, LayoutChildType::Transparent(_))
                && let Some(sub) = sum_zoned_null_counts(child, segment_source, session).await?
            {
                any = true;
                total = total.saturating_add(sub);
            }
        }
        Ok(any.then_some(total))
    })
}

/// Scalar type family for combining shredded leaves across sources, matching
/// `iceberg::writer::file_writer::variant_shredding::Scalar`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScalarFamily {
    Boolean,
    Int(u8),
    Float,
    Double,
    Date,
    Time,
    Timestamp { nanos: bool, utc: bool },
    Binary,
    String,
    Uuid,
}

impl ScalarFamily {
    /// Classifies an Arrow leaf `DataType` into its Variant shredding family.
    fn from_data_type(data_type: &DataType) -> Option<Self> {
        Some(match data_type {
            DataType::Boolean => Self::Boolean,
            DataType::Int8 => Self::Int(1),
            DataType::Int16 => Self::Int(2),
            DataType::Int32 => Self::Int(4),
            DataType::Int64 => Self::Int(8),
            DataType::Float32 => Self::Float,
            DataType::Float64 => Self::Double,
            DataType::Date32 => Self::Date,
            DataType::Time64(TimeUnit::Microsecond) => Self::Time,
            DataType::Timestamp(unit, zone) => Self::Timestamp {
                nanos: *unit == TimeUnit::Nanosecond,
                utc: zone.is_some(),
            },
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView => Self::Binary,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Self::String,
            DataType::FixedSizeBinary(16) => Self::Uuid,
            _ => return None,
        })
    }

    /// Widens two types within the same family; returns `None` across families.
    fn widen(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(Self::Int(a.max(b))),
            (Self::Float, Self::Double) | (Self::Double, Self::Float) => Some(Self::Double),
            (a, b) if a == b => Some(a),
            _ => None,
        }
    }

    /// Picks the family covering the most rows across sources, widening types
    /// within the same family.
    fn winner(typed: Vec<(Self, usize)>) -> Option<(Self, usize)> {
        let mut families: Vec<(Self, usize)> = Vec::new();
        for (scalar, count) in typed {
            match families
                .iter_mut()
                .find_map(|(seen, rows)| seen.widen(scalar).map(|widened| (seen, rows, widened)))
            {
                Some((seen, rows, widened)) => {
                    *seen = widened;
                    *rows += count;
                }
                None => families.push((scalar, count)),
            }
        }
        families
            .into_iter()
            .reduce(|best, next| if next.1 > best.1 { next } else { best })
    }

    /// Converts back to the Arrow shredding type passed to [`shred_variant`].
    fn to_data_type(self) -> DataType {
        match self {
            Self::Boolean => DataType::Boolean,
            Self::Int(1) => DataType::Int8,
            Self::Int(2) => DataType::Int16,
            Self::Int(4) => DataType::Int32,
            Self::Int(_) => DataType::Int64,
            Self::Float => DataType::Float32,
            Self::Double => DataType::Float64,
            Self::Date => DataType::Date32,
            Self::Time => DataType::Time64(TimeUnit::Microsecond),
            Self::Timestamp { nanos, utc } => DataType::Timestamp(
                if nanos {
                    TimeUnit::Nanosecond
                } else {
                    TimeUnit::Microsecond
                },
                utc.then(|| Arc::from("UTC")),
            ),
            Self::Binary => DataType::Binary,
            Self::String => DataType::Utf8,
            Self::Uuid => DataType::FixedSizeBinary(16),
        }
    }
}

/// Tree of shredded object fields accumulated from combined source leaves.
#[derive(Default)]
struct ObjectNode {
    /// Child nodes keyed by object field name.
    children: BTreeMap<String, ChildNode>,
}

/// One child entry in an [`ObjectNode`].
struct ChildNode {
    /// Combined non-null row count covering this field.
    rows: usize,
    /// Scalar leaf type or nested object.
    kind: ChildKind,
}

/// Whether a shredded field is a scalar leaf or a nested shredded object.
enum ChildKind {
    Scalar(ScalarFamily),
    Object(ObjectNode),
}

impl ObjectNode {
    /// Inserts one kept scalar leaf at `path`.
    fn insert(&mut self, path: &[String], family: ScalarFamily, rows: usize) {
        let Some((head, tail)) = path.split_first() else {
            return;
        };
        if tail.is_empty() {
            self.children.insert(
                head.clone(),
                ChildNode {
                    rows,
                    kind: ChildKind::Scalar(family),
                },
            );
        } else {
            let entry = self
                .children
                .entry(head.clone())
                .or_insert_with(|| ChildNode {
                    rows: 0,
                    kind: ChildKind::Object(ObjectNode::default()),
                });
            entry.rows = entry.rows.max(rows);
            if let ChildKind::Object(nested) = &mut entry.kind {
                nested.insert(tail, family, rows);
            }
        }
    }

    /// Builds the Arrow `DataType::Struct` shredding schema, capping children
    /// per object node at `policy.max_emitted_children` by rows covered.
    fn into_shredding_type(self, policy: &VariantShreddingPolicy) -> Option<DataType> {
        let mut ranked: Vec<(String, ChildNode)> = self.children.into_iter().collect();
        ranked.sort_by(|(a_name, a), (b_name, b)| {
            b.rows.cmp(&a.rows).then_with(|| a_name.cmp(b_name))
        });
        ranked.truncate(policy.max_emitted_children);
        ranked.sort_by(|(a, _), (b, _)| a.cmp(b));

        let mut fields = Vec::with_capacity(ranked.len());
        for (name, child) in ranked {
            let dt = match child.kind {
                ChildKind::Scalar(family) => family.to_data_type(),
                ChildKind::Object(nested) => match nested.into_shredding_type(policy) {
                    Some(dt) => dt,
                    None => continue,
                },
            };
            fields.push(Field::new(name, dt, true));
        }
        (!fields.is_empty()).then(|| DataType::Struct(fields.into()))
    }
}

/// Recursively shreds the Variant column at `remaining_path` beneath `(field, column)`.
fn shred_field_at_path(
    field: &FieldRef,
    column: &ArrayRef,
    remaining_path: &[String],
    shredding_type: &DataType,
) -> Result<(FieldRef, ArrayRef), String> {
    if remaining_path.is_empty() && wyrd_types::variant::is_variant(field) {
        let variant = VariantArray::try_new(column.as_ref())
            .map_err(|e| format!("read Variant column {}: {e}", field.name()))?;
        let shredded: ArrayRef = shred_variant(&variant, shredding_type)
            .map_err(|e| format!("shred Variant column {}: {e}", field.name()))?
            .into();
        let new_field = Arc::new(
            Field::new(
                field.name(),
                shredded.data_type().clone(),
                field.is_nullable(),
            )
            .with_metadata(field.metadata().clone()),
        );
        return Ok((new_field, shredded));
    }

    match field.data_type() {
        DataType::Struct(children) => {
            let Some((next, rest)) = remaining_path.split_first() else {
                return Err(format!(
                    "expected Variant column at {} but found Struct",
                    field.name()
                ));
            };
            let struct_arr = column
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| format!("column {} is not a StructArray", field.name()))?;
            let (idx, child_field) = children
                .find(next)
                .ok_or_else(|| format!("struct {} has no field {next}", field.name()))?;
            let (new_child_field, new_child_col) =
                shred_field_at_path(child_field, struct_arr.column(idx), rest, shredding_type)?;
            let mut new_fields: Vec<FieldRef> = children.iter().cloned().collect();
            let mut new_cols: Vec<ArrayRef> = struct_arr.columns().to_vec();
            new_fields[idx] = new_child_field;
            new_cols[idx] = new_child_col;
            let new_struct_fields: Fields = new_fields.into();
            let new_arr = StructArray::try_new(
                new_struct_fields.clone(),
                new_cols,
                struct_arr.nulls().cloned(),
            )
            .map_err(|e| format!("rebuild StructArray {}: {e}", field.name()))?;
            let new_field = Arc::new(
                Field::new(
                    field.name(),
                    DataType::Struct(new_struct_fields),
                    field.is_nullable(),
                )
                .with_metadata(field.metadata().clone()),
            );
            Ok((new_field, Arc::new(new_arr)))
        }
        DataType::List(item_field) => {
            let list_arr = column
                .as_any()
                .downcast_ref::<ListArray>()
                .ok_or_else(|| format!("column {} is not a ListArray", field.name()))?;
            let (new_item_field, new_values) = shred_field_at_path(
                item_field,
                list_arr.values(),
                remaining_path,
                shredding_type,
            )?;
            let new_list = ListArray::try_new(
                Arc::clone(&new_item_field),
                list_arr.offsets().clone(),
                new_values,
                list_arr.nulls().cloned(),
            )
            .map_err(|e| format!("rebuild ListArray {}: {e}", field.name()))?;
            let new_field = Arc::new(
                Field::new(
                    field.name(),
                    DataType::List(new_item_field),
                    field.is_nullable(),
                )
                .with_metadata(field.metadata().clone()),
            );
            Ok((new_field, Arc::new(new_list)))
        }
        DataType::LargeList(item_field) => {
            let list_arr = column
                .as_any()
                .downcast_ref::<LargeListArray>()
                .ok_or_else(|| format!("column {} is not a LargeListArray", field.name()))?;
            let (new_item_field, new_values) = shred_field_at_path(
                item_field,
                list_arr.values(),
                remaining_path,
                shredding_type,
            )?;
            let new_list = LargeListArray::try_new(
                Arc::clone(&new_item_field),
                list_arr.offsets().clone(),
                new_values,
                list_arr.nulls().cloned(),
            )
            .map_err(|e| format!("rebuild LargeListArray {}: {e}", field.name()))?;
            let new_field = Arc::new(
                Field::new(
                    field.name(),
                    DataType::LargeList(new_item_field),
                    field.is_nullable(),
                )
                .with_metadata(field.metadata().clone()),
            );
            Ok((new_field, Arc::new(new_list)))
        }
        other => Err(format!(
            "cannot descend into non-container field {} ({other}) for Variant shredding",
            field.name()
        )),
    }
}
