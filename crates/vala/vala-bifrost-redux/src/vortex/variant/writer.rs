// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Writer for the `wyrd.variant.v1` layout.

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future;
use futures_util::stream;
use vortex::array::ArrayRef;
use vortex::array::Canonical;
use vortex::array::ExecutionCtx;
use vortex::array::IntoArray;
use vortex::array::VortexSessionExecute;
use vortex::array::aggregate_fn::fns::uncompressed_size_in_bytes::uncompressed_size_in_bytes;
use vortex::array::arrays::StructArray;
use vortex::array::builtins::ArrayBuiltins;
use vortex::array::dtype::DType;
use vortex::array::dtype::FieldNames;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::StructFields;
use vortex::array::validity::Validity;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::encodings::parquet_variant::ParquetVariantArrayExt;
use vortex::encodings::parquet_variant::ParquetVariantArraySlotsExt;
use vortex::encodings::parquet_variant::to_parquet_variant_storage;
use vortex::error::VortexResult;
use vortex::error::vortex_err;
use vortex::layout::LayoutRef;
use vortex::layout::LayoutStrategy;
use vortex::layout::LayoutWriterContext;
use vortex::layout::layout_children;
use vortex::layout::layouts::chunked::ChunkedLayout;
use vortex::layout::segments::SegmentSinkRef;
use vortex::layout::sequence::SendableSequentialStream;
use vortex::layout::sequence::SequencePointer;
use vortex::layout::sequence::SequentialStreamAdapter;
use vortex::layout::sequence::SequentialStreamExt;
use vortex::mask::Mask;
use vortex::session::VortexSession;

use crate::vortex::variant::VariantBytes;
use crate::vortex::variant::VariantData;
use crate::vortex::variant::new_variant_layout;

/// Writes a Variant column as a `wyrd.variant.v1` layout.
///
/// Each chunk is converted to its Parquet Variant storage, and the storage children are written
/// as the fields of one non-nullable struct through `children`, so every child gets the ordinary
/// per-field writer (normally a descended [`TableStrategy`]) and shredded objects recurse into
/// struct layouts. The first non-empty chunk fixes which children the layout holds and the
/// `typed_value` dtype. Every chunk must share that storage: Bifrost fixes a column's shredding
/// schema before it writes.
///
/// Each chunk's exact uncompressed child sizes are measured once, before the children are
/// written, and their sums are recorded in the layout as [`VariantBytes`].
///
/// [`TableStrategy`]: vortex::layout::layouts::table::TableStrategy
pub struct WyrdVariantStrategy {
    children: Arc<dyn LayoutStrategy>,
}

impl WyrdVariantStrategy {
    /// A Variant writer that writes the storage children through `children`.
    pub fn new(children: Arc<dyn LayoutStrategy>) -> Self {
        Self { children }
    }
}

#[async_trait]
impl LayoutStrategy for WyrdVariantStrategy {
    async fn write_stream(
        &self,
        ctx: LayoutWriterContext,
        segment_sink: SegmentSinkRef,
        stream: SendableSequentialStream,
        eof: SequencePointer,
        session: &VortexSession,
    ) -> VortexResult<LayoutRef> {
        // The table dispatcher selects this writer only for Variant streams.
        let dtype = stream.dtype().clone();
        let nullability = dtype.nullability();

        // Take any enclosing struct's composed validity before descending to storage children,
        // pairing every chunk (including empty ones) with its mask in lockstep so the bounded(1)
        // validity channel never blocks.
        let nullable_ancestor = ctx.has_ancestor_validity();
        let ancestor_validity = ctx.take_ancestor_validity();
        let ctx = ctx.without_ancestor_validity();
        let exact_null_count = !nullable_ancestor || ancestor_validity.is_some();

        let paired = stream::try_unfold(
            (stream, ancestor_validity),
            |(mut stream, mut validity)| async move {
                let Some(item) = stream.next().await else {
                    return VortexResult::Ok(None);
                };
                let (id, array) = item?;
                let mask = match validity.as_mut() {
                    Some(validity) => Some(validity.next_mask(array.len()).await?),
                    None => None,
                };
                Ok(Some(((id, array, mask), (stream, validity))))
            },
        )
        .boxed();

        // Empty chunks carry no storage shape; drop them after consuming their validity masks
        // so the first non-empty chunk decides the storage shape.
        let mut chunks = paired.filter(|chunk| {
            future::ready(
                chunk
                    .as_ref()
                    .map_or(true, |(_, array, _)| !array.is_empty()),
            )
        });
        let Some(first) = chunks.next().await.transpose()? else {
            // As the flat and list writers do, no input rows write no child segments.
            return Ok(ChunkedLayout::new(0, dtype, layout_children(vec![])).into_layout());
        };
        let (first_id, first, first_mask) = first;
        let first = storage_children(first, first_mask.as_ref(), nullability, session)?;
        let data = VariantData::try_new(
            first.value.is_some(),
            first
                .typed_value
                .as_ref()
                .map(|array| array.dtype().clone()),
        )?;
        let struct_dtype =
            DType::Struct(storage_fields(nullability, &data), Nullability::NonNullable);
        // One uncontended lock per chunk; the writer below drains the stream before it is read.
        let metrics = Arc::new(Mutex::new((first.bytes, first.null_count)));

        let session_for_chunks = session.clone();
        let chunk_metrics = Arc::clone(&metrics);
        let rest = chunks.map(move |chunk| {
            let (id, array, mask) = chunk?;
            let children =
                storage_children(array, mask.as_ref(), nullability, &session_for_chunks)?;
            let mut guard = chunk_metrics
                .lock()
                .map_err(|_| vortex_err!("Variant metrics accumulator poisoned"))?;
            guard.0.add(children.bytes);
            guard.1 = guard.1.saturating_add(children.null_count);
            Ok((id, children.into_struct()?))
        });
        let struct_stream = stream::once(async move { Ok((first_id, first.into_struct()?)) })
            .chain(rest)
            .boxed();
        let struct_stream = SequentialStreamAdapter::new(struct_dtype, struct_stream).sendable();

        let written = self
            .children
            .write_stream(ctx, segment_sink, struct_stream, eof, session)
            .await?;
        let (bytes, null_count) = *metrics
            .lock()
            .map_err(|_| vortex_err!("Variant metrics accumulator poisoned"))?;
        let data = data.with_bytes(bytes);
        let data = if exact_null_count {
            data.with_null_count(null_count)
        } else {
            data
        };
        Ok(new_variant_layout(dtype, written.row_count(), data, written.children()?).into_layout())
    }

    /// Consumes the composed ancestor-validity stream in lockstep with input chunks so the
    /// recorded Variant null count reflects both enclosing struct nulls and the Variant's own
    /// validity.
    fn consumes_ancestor_validity(&self, _ctx: &LayoutWriterContext, _dtype: &DType) -> bool {
        true
    }
}

/// The storage children of one chunk, in slot order.
struct StorageChildren {
    validity: Option<ArrayRef>,
    metadata: ArrayRef,
    value: Option<ArrayRef>,
    typed_value: Option<ArrayRef>,
    /// The children's exact uncompressed bytes.
    bytes: VariantBytes,
    /// Exact logical null count of this chunk.
    null_count: u64,
}

impl StorageChildren {
    /// Pack the present children as the fields of one non-nullable struct.
    fn into_struct(self) -> VortexResult<ArrayRef> {
        let len = self.metadata.len();
        let mut names = Vec::with_capacity(4);
        let mut fields = Vec::with_capacity(4);
        for (name, child) in [
            ("validity", self.validity),
            ("metadata", Some(self.metadata)),
            ("value", self.value),
            ("typed_value", self.typed_value),
        ] {
            if let Some(child) = child {
                names.push(name);
                fields.push(child);
            }
        }
        Ok(
            StructArray::try_new(FieldNames::from(names), fields, len, Validity::NonNullable)?
                .into_array(),
        )
    }
}

/// The struct fields one chunk's storage children are packed into.
fn storage_fields(nullability: Nullability, data: &VariantData) -> StructFields {
    let mut names = Vec::with_capacity(4);
    let mut dtypes = Vec::with_capacity(4);
    if nullability.is_nullable() {
        names.push("validity");
        dtypes.push(DType::Bool(Nullability::NonNullable));
    }
    names.push("metadata");
    dtypes.push(DType::Binary(Nullability::NonNullable));
    if data.has_value() {
        names.push("value");
        dtypes.push(DType::Binary(Nullability::Nullable));
    }
    if let Some(typed_value) = data.typed_value() {
        names.push("typed_value");
        dtypes.push(typed_value.clone());
    }
    StructFields::new(FieldNames::from(names), dtypes)
}

/// Convert one Variant chunk to its storage children.
fn storage_children(
    array: ArrayRef,
    ancestor_validity: Option<&Mask>,
    nullability: Nullability,
    session: &VortexSession,
) -> VortexResult<StorageChildren> {
    let len = array.len();
    let mut exec = session.create_execution_ctx();
    let storage = to_parquet_variant_storage(array, &mut exec)?;
    let storage = storage.as_::<ParquetVariant>();
    let value = storage
        .value()
        .map(|value| binary(value.clone(), Nullability::Nullable, &mut exec))
        .transpose()?;
    let typed_value = storage.typed_value().cloned();
    let (validity, null_count) = if nullability.is_nullable() {
        let own = storage.parquet_variant_validity();
        let own_mask = own.execute_mask(len, &mut exec)?;
        let logical_nulls = match ancestor_validity {
            Some(ancestor) => (ancestor & &own_mask).false_count(),
            None => own_mask.false_count(),
        };
        let nulls = u64::try_from(logical_nulls)
            .map_err(|_| vortex_err!("Variant null count exceeds u64"))?;
        (Some(own.to_array(len)), nulls)
    } else {
        let logical_nulls = ancestor_validity.map_or(0, Mask::false_count);
        let nulls = u64::try_from(logical_nulls)
            .map_err(|_| vortex_err!("Variant null count exceeds u64"))?;
        (None, nulls)
    };
    let metadata = binary(
        storage.metadata().clone(),
        Nullability::NonNullable,
        &mut exec,
    )?;
    let mut size = |child: Option<&ArrayRef>| -> VortexResult<u64> {
        child.map_or(Ok(0), |child| {
            Ok(u64::try_from(uncompressed_size_in_bytes(
                child, &mut exec,
            )?)?)
        })
    };
    let value_bytes = size(value.as_ref())?;
    let typed_value_bytes = size(typed_value.as_ref())?;
    let bytes = VariantBytes {
        value: value_bytes,
        typed_value: typed_value_bytes,
        total: size(validity.as_ref())?
            .saturating_add(size(Some(&metadata))?)
            .saturating_add(value_bytes)
            .saturating_add(typed_value_bytes),
    };
    Ok(StorageChildren {
        validity,
        metadata,
        value,
        typed_value,
        bytes,
        null_count,
    })
}

/// `array` as Binary of `nullability`, cast and executed only when its dtype differs, so the
/// child writers receive data rather than a lazy cast.
fn binary(
    array: ArrayRef,
    nullability: Nullability,
    exec: &mut ExecutionCtx,
) -> VortexResult<ArrayRef> {
    let dtype = DType::Binary(nullability);
    if array.dtype() == &dtype {
        return Ok(array);
    }
    Ok(array.cast(dtype)?.execute::<Canonical>(exec)?.into_array())
}
