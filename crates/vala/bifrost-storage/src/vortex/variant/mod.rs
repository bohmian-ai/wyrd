// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! `wyrd.variant.v1`: a Variant column stored as its Parquet Variant children.
//!
//! A flat Variant column keeps metadata, residual bytes and every shredded path in one array, so
//! extracting one key reads them all. This layout writes each Parquet Variant child as its own
//! layout so a reader can fetch only the children an extraction needs. The children occupy fixed
//! slots:
//!
//! | Slot | Child | Type and presence |
//! |---|---|---|
//! | 0 | outer row validity | non-nullable Bool, only when the Variant is nullable |
//! | 1 | `metadata` | non-nullable Binary, always |
//! | 2 | residual `value` | nullable Binary, when the storage has one |
//! | 3 | `typed_value` | the exact shredded storage dtype, when the storage has one |
//!
//! At least one of `value` and `typed_value` is present, every child has the Variant's row count,
//! and the layout metadata records which are present and the `typed_value` dtype. Any change to
//! this shape needs a new layout ID.
//!
//! The metadata also records the column's exact uncompressed bytes ([`VariantBytes`]), which a
//! Vortex file's statistics cannot hold for a Variant. A file without them reads them as zero.

pub mod get;
pub(crate) mod history;
mod plan;
mod reader;
pub mod writer;

use std::sync::Arc;

use reader::VariantReader;
use vortex::array::ArrayRef;
use vortex::array::ArrayView;
use vortex::array::Canonical;
use vortex::array::ExecutionCtx;
use vortex::array::IntoArray;
use vortex::array::ProstMetadata;
use vortex::array::arrays::Constant;
use vortex::array::arrays::scalar_fn::ExactScalarFn;
use vortex::array::arrays::scalar_fn::ScalarFnArrayView;
use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::proto::dtype as pb;
use vortex::array::kernel::ExecuteParentKernel;
use vortex::array::optimizer::kernels::ArrayKernelsExt;
use vortex::array::scalar_fn::ScalarFnVTable;
use vortex::array::scalar_fn::builtin::mask::Mask as MaskScalarFn;
use vortex::array::validity::Validity;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::encodings::parquet_variant::ParquetVariantArrayExt;
use vortex::encodings::parquet_variant::ParquetVariantArraySlotsExt;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_ensure_eq;
use vortex::error::vortex_err;
use vortex::layout::Layout;
use vortex::layout::LayoutChildType;
use vortex::layout::LayoutDeserializeArgs;
use vortex::layout::LayoutId;
use vortex::layout::LayoutParts;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutReaderRef;
use vortex::layout::LayoutRef;
use vortex::layout::VTable;
use vortex::layout::layout_children;
use vortex::layout::segments::SegmentSource;
use vortex::scan::plan::PlanRef;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

/// Slot of the outer row validity child.
pub const VALIDITY_SLOT: usize = 0;
/// Slot of the Variant metadata child.
pub const METADATA_SLOT: usize = 1;
/// Slot of the residual `value` child.
pub const VALUE_SLOT: usize = 2;
/// Slot of the shredded `typed_value` child.
pub const TYPED_VALUE_SLOT: usize = 3;

/// The `wyrd.variant.v1` layout vtable.
#[derive(Clone, Debug)]
pub struct WyrdVariant;

/// Which optional storage children a `wyrd.variant.v1` layout holds.
#[derive(Clone, Debug)]
pub struct VariantData {
    has_value: bool,
    typed_value: Option<DType>,
    /// `typed_value` in its serialized form, converted once when the layout is built.
    typed_value_proto: Option<pb::DType>,
    /// The exact uncompressed bytes the writer measured.
    bytes: VariantBytes,
    /// Exact logical null count of the Variant column, when recorded by the writer.
    null_count: Option<u64>,
}

/// Exact uncompressed bytes of a `wyrd.variant.v1` column, summed over the chunks written.
///
/// These are the sizes Parquet's footer gives per Variant leaf that Bifrost reads: the residual
/// `value`, the shredded `typed_value` subtree, and the whole column for its decoded row size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VariantBytes {
    /// Bytes of the residual `value` child.
    pub value: u64,
    /// Bytes of the whole `typed_value` subtree.
    pub typed_value: u64,
    /// Bytes of every child, validity and metadata included.
    pub total: u64,
}

impl VariantBytes {
    /// Add `other` to these sizes, saturating.
    pub fn add(&mut self, other: Self) {
        self.value = self.value.saturating_add(other.value);
        self.typed_value = self.typed_value.saturating_add(other.typed_value);
        self.total = self.total.saturating_add(other.total);
    }
}

impl VariantData {
    /// Describe storage with a residual `value` child when `has_value`, and a `typed_value` child
    /// of the given dtype.
    ///
    /// # Errors
    ///
    /// Returns an error if neither child is present, or if `typed_value` cannot be serialized or
    /// is not a shredded storage dtype that Parquet Variant accepts; Parquet Variant's own storage
    /// rules decide both.
    pub fn try_new(has_value: bool, typed_value: Option<DType>) -> VortexResult<Self> {
        // An empty array of each child dtype runs Parquet Variant's own storage rules.
        ParquetVariant::try_new(
            Validity::NonNullable,
            Canonical::empty(&DType::Binary(Nullability::NonNullable)).into_array(),
            has_value.then(|| Canonical::empty(&DType::Binary(Nullability::Nullable)).into_array()),
            typed_value
                .as_ref()
                .map(|dtype| Canonical::empty(dtype).into_array()),
        )?;
        let typed_value_proto = typed_value.as_ref().map(pb::DType::try_from).transpose()?;
        Ok(Self {
            has_value,
            typed_value,
            typed_value_proto,
            bytes: VariantBytes::default(),
            null_count: None,
        })
    }

    /// These storage children with the uncompressed `bytes` the writer measured.
    #[must_use]
    pub fn with_bytes(mut self, bytes: VariantBytes) -> Self {
        self.bytes = bytes;
        self
    }

    /// These storage children with the exact logical `null_count` the writer measured.
    #[must_use]
    pub fn with_null_count(mut self, null_count: u64) -> Self {
        self.null_count = Some(null_count);
        self
    }

    /// The exact uncompressed bytes of the column, zero when the file does not record them.
    pub fn bytes(&self) -> VariantBytes {
        self.bytes
    }

    /// Exact logical null count of the column, or `None` for files written before it was recorded.
    pub fn null_count(&self) -> Option<u64> {
        self.null_count
    }

    /// Whether the storage has a residual `value` child.
    pub fn has_value(&self) -> bool {
        self.has_value
    }

    /// The dtype of the shredded `typed_value` child, if the storage has one.
    pub fn typed_value(&self) -> Option<&DType> {
        self.typed_value.as_ref()
    }
}

/// A Variant column stored as separately readable Parquet Variant children.
pub type WyrdVariantLayout = Layout<WyrdVariant>;

/// Which slots are present for a Variant of `nullability` with `data`'s optional children.
fn present_slots(nullability: Nullability, data: &VariantData) -> [bool; 4] {
    [
        nullability.is_nullable(),
        true,
        data.has_value,
        data.typed_value.is_some(),
    ]
}

/// The dense child index of `slot`, or `None` if that slot is absent.
fn child_index(present: [bool; 4], slot: usize) -> Option<usize> {
    present
        .get(slot)
        .copied()
        .unwrap_or(false)
        .then(|| present[..slot].iter().filter(|present| **present).count())
}

/// The dtype of the child in `slot`; every slot past [`VALUE_SLOT`] is `typed_value`.
fn slot_dtype(data: &VariantData, slot: usize) -> VortexResult<DType> {
    match slot {
        VALIDITY_SLOT => Ok(DType::Bool(Nullability::NonNullable)),
        METADATA_SLOT => Ok(DType::Binary(Nullability::NonNullable)),
        VALUE_SLOT => Ok(DType::Binary(Nullability::Nullable)),
        _ => data
            .typed_value
            .clone()
            .ok_or_else(|| vortex_err!("Variant layout has no typed_value child")),
    }
}

impl VTable for WyrdVariant {
    type LayoutData = VariantData;
    type Metadata = ProstMetadata<VariantLayoutMetadata>;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.variant.v1");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        ProstMetadata(VariantLayoutMetadata {
            has_value: layout.has_value,
            typed_value_dtype: layout.typed_value_proto.clone(),
            value_bytes: layout.bytes.value,
            typed_value_bytes: layout.bytes.typed_value,
            total_bytes: layout.bytes.total,
            null_count: layout.null_count,
        })
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        metadata: &VariantLayoutMetadata,
    ) -> VortexResult<Self::LayoutData> {
        let DType::Variant(nullability) = args.dtype else {
            vortex_bail!(
                "Variant layout requires a Variant dtype, got {}",
                args.dtype
            );
        };
        let typed_value = metadata
            .typed_value_dtype
            .as_ref()
            .map(|dtype| DType::from_proto(dtype, args.session))
            .transpose()?;
        let mut data =
            VariantData::try_new(metadata.has_value, typed_value)?.with_bytes(VariantBytes {
                value: metadata.value_bytes,
                typed_value: metadata.typed_value_bytes,
                total: metadata.total_bytes,
            });
        if let Some(null_count) = metadata.null_count {
            data = data.with_null_count(null_count);
        }
        let present = present_slots(*nullability, &data);
        let nchildren = present.iter().filter(|present| **present).count();
        vortex_ensure_eq!(
            args.children.nchildren(),
            nchildren,
            "Variant layout children do not match its metadata"
        );
        for slot in 0..present.len() {
            let Some(idx) = child_index(present, slot) else {
                continue;
            };
            let child = args.children.child(idx, &slot_dtype(&data, slot)?)?;
            vortex_ensure_eq!(
                child.row_count(),
                args.row_count,
                "Variant child in slot {slot} row count does not match parent"
            );
        }
        Ok(data)
    }

    fn nslots(_layout: &Layout<Self>) -> usize {
        TYPED_VALUE_SLOT + 1
    }

    fn slot_to_child(layout: &Layout<Self>, slot: usize) -> Option<usize> {
        child_index(
            present_slots(layout.dtype().nullability(), layout.data()),
            slot,
        )
    }

    fn child_dtype(layout: &Layout<Self>, slot: usize) -> VortexResult<DType> {
        slot_dtype(layout.data(), slot)
    }

    fn child_type(_layout: &Layout<Self>, slot: usize) -> LayoutChildType {
        let name = match slot {
            VALIDITY_SLOT => "validity",
            METADATA_SLOT => "metadata",
            VALUE_SLOT => "value",
            _ => "typed_value",
        };
        LayoutChildType::Auxiliary(name.into())
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        Ok(Arc::new(VariantReader::try_new(
            layout.clone(),
            name,
            segment_source,
            session.clone(),
            ctx,
        )?))
    }

    fn new_plan(layout: &Layout<Self>) -> VortexResult<PlanRef> {
        plan::variant_plan(layout)
    }
}

/// Construct a `wyrd.variant.v1` layout from its children.
///
/// `dtype` is the column's Variant dtype and `children` are the present children in slot order,
/// each of `row_count` rows: validity when `dtype` is nullable, then metadata, then `value` and
/// `typed_value` as `data` declares. The writer is the only caller and builds them that way; the
/// reader's [`VTable::deserialize`] checks the same shape on files it did not write.
pub fn new_variant_layout(
    dtype: DType,
    row_count: u64,
    data: VariantData,
    children: Vec<LayoutRef>,
) -> WyrdVariantLayout {
    LayoutParts::new(
        WyrdVariant,
        dtype,
        row_count,
        Vec::new(),
        layout_children(children),
        data,
    )
    .into_typed()
}

/// Serialized metadata for the `wyrd.variant.v1` layout.
#[derive(prost::Message)]
pub struct VariantLayoutMetadata {
    /// Whether the residual `value` child is present.
    #[prost(bool, tag = "1")]
    has_value: bool,
    /// The dtype of the `typed_value` child, present exactly when that child is.
    #[prost(message, optional, tag = "2")]
    typed_value_dtype: Option<pb::DType>,
    /// [`VariantBytes::value`].
    #[prost(uint64, tag = "3")]
    value_bytes: u64,
    /// [`VariantBytes::typed_value`].
    #[prost(uint64, tag = "4")]
    typed_value_bytes: u64,
    /// [`VariantBytes::total`].
    #[prost(uint64, tag = "5")]
    total_bytes: u64,
    /// Exact logical null count of the Variant column.
    #[prost(uint64, optional, tag = "6")]
    null_count: Option<u64>,
}

/// Registers Wyrd's [`ParquetVariant`] execution kernels on `session`.
pub(super) fn register_kernels(session: &VortexSession) {
    session.kernels().register_execute_parent_kernel(
        MaskScalarFn.id(),
        ParquetVariant,
        MaskParquetVariantKernel,
    );
}

/// Executes `vortex.mask(parquet_variant, mask)` directly by intersecting the
/// [`ParquetVariant`]'s outer validity with `mask`.
///
/// Without this kernel, masking a nullable [`ParquetVariant`] canonicalizes to
/// `VariantArray` and re-wraps its `core_storage` in `vortex.mask`, which
/// recurses infinitely when `to_parquet_variant_storage` executes
/// `core_storage` back to [`ParquetVariant`].
#[derive(Default, Debug)]
struct MaskParquetVariantKernel;

impl ExecuteParentKernel<ParquetVariant> for MaskParquetVariantKernel {
    type Parent = ExactScalarFn<MaskScalarFn>;

    fn execute_parent(
        &self,
        array: ArrayView<'_, ParquetVariant>,
        parent: ScalarFnArrayView<'_, MaskScalarFn>,
        child_idx: usize,
        _ctx: &mut ExecutionCtx,
    ) -> VortexResult<Option<ArrayRef>> {
        if child_idx != 0 {
            return Ok(None);
        }
        let Some(mask_array) = parent.nth_child(1) else {
            return Ok(None);
        };
        let mask_validity = if let Some(constant) = mask_array.as_opt::<Constant>() {
            if constant.scalar().as_bool().value().unwrap_or(false) {
                Validity::AllValid
            } else {
                Validity::AllInvalid
            }
        } else {
            Validity::Array(mask_array.clone())
        };
        let combined = Validity::and(array.parquet_variant_validity(), mask_validity)?;
        Ok(Some(
            ParquetVariant::try_new(
                combined,
                array.metadata().clone(),
                array.value().cloned(),
                array.typed_value().cloned(),
            )?
            .into_array(),
        ))
    }
}

#[cfg(test)]
mod tests;
