// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Reader for the `wyrd.variant.v1` layout.

use std::any::Any;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use arrow_schema::DataType;
use arrow_schema::Field;
use datafusion::functions_variant::get::VariantGetPath;
use datafusion::functions_variant::get::VariantPathStep;
use futures_util::FutureExt;
use vortex::array::IntoArray;
use vortex::array::MaskFuture;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ConstantArray;
use vortex::array::builtins::ArrayBuiltins;
use vortex::array::dtype::DType;
use vortex::array::dtype::FieldMask;
use vortex::array::dtype::Nullability;
use vortex::array::scalar::Scalar;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::error::VortexResult;
use vortex::expr::ArrayExprExt;
use vortex::expr::BoundExpression;
use vortex::expr::Expression;
use vortex::expr::get_item;
use vortex::expr::is_not_null;
use vortex::expr::mask;
use vortex::expr::pack;
use vortex::expr::root;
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
enum Paths {
    /// The whole node.
    Whole,
    /// Only these fields, each read as far as its own [`Paths`].
    Fields(BTreeMap<String, Paths>),
}

impl Paths {
    /// Also read `path` below this node; an empty path reads the whole node.
    fn insert(&mut self, path: &[String]) {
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
    fn field(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Whole => Some(self),
            Self::Fields(fields) => fields.get(name),
        }
    }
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
        let mut fields = vec![Field::new("metadata", DataType::BinaryView, false)];
        if self.value.is_some() {
            fields.push(Field::new("value", DataType::BinaryView, true));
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

    fn project(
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

    fn children(&self) -> impl Iterator<Item = &LayoutReaderRef> {
        self.validity
            .iter()
            .chain([&self.metadata])
            .chain(self.value.iter())
            .chain(self.typed_value.iter())
    }
}

/// Add to `paths` the storage paths, against Arrow `storage`, of every use of the Variant root in
/// `expr`: a literal-path extraction reads DataFusion's required storage paths for that path, and
/// any other use reads the whole column.
fn collect_paths(expr: &BoundExpression, storage: &DataType, paths: &mut Paths) {
    if expr.is_root() {
        paths.insert(&[]);
        return;
    }
    if expr
        .children()
        .first()
        .is_some_and(BoundExpression::is_root)
    {
        let path = if let Some(options) = expr.as_opt::<WyrdVariantGet>() {
            Some(options.path().clone())
        } else {
            expr.as_opt::<VariantGet>().and_then(|options| {
                VariantGetPath::new(
                    options
                        .path()
                        .elements()
                        .iter()
                        .map(|element| match element {
                            VariantPathElement::Field(key) => {
                                Some(VariantPathStep::Key(key.to_string()))
                            }
                            VariantPathElement::Index(index) => {
                                i64::try_from(*index).ok().map(VariantPathStep::Index)
                            }
                        })
                        .collect::<Option<_>>()?,
                )
            })
        };
        if let Some(path) = path {
            for required in path.required_storage_paths(storage) {
                paths.insert(&required);
            }
            return;
        }
    }
    for child in expr.children() {
        collect_paths(child, storage, paths);
    }
}

/// `expr`, a value of `dtype`, with only the struct fields `paths` reads at every depth, keeping
/// each struct's own validity.
fn pruned(expr: Expression, dtype: &DType, paths: &Paths) -> Expression {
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
        // Every child shares the Variant's row space.
        for child in self.children() {
            child.register_splits(field_mask, split_range, splits)?;
        }
        Ok(())
    }

    fn pruning_evaluation(
        &self,
        _row_range: &Range<u64>,
        _expr: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        // The children's statistics describe storage, not the Variant values, so prove nothing.
        Ok(MaskFuture::ready(mask))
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
