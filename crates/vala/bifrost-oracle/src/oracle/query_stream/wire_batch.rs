//! Bounding one wire frame by bytes.
//!
//! A plan batch is bounded by rows, so a batch of wide rows can hold most of
//! a result. A consumer decodes a whole frame at once and could then not read
//! such a result in bounded memory, so the leader stream cuts it into slices
//! and bounds each as it is encoded.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayData, ArrayRef, AsArray as _, MutableArrayData, RecordBatch, RecordBatchOptions,
    make_array,
};
use arrow::datatypes::{ArrowNativeType, DataType, UnionMode};
use arrow::error::ArrowError;

/// The most bytes an encoded wire frame of several rows takes, its framing
/// included. A single larger row is still one frame, and the first frame of a
/// dictionary column is also preceded by that dictionary, which Arrow writes
/// whole and once.
pub const ORACLE_WIRE_BATCH_BYTES: usize = 1024 * 1024;

/// The most a record-batch message takes beside its columns.
const MESSAGE_BYTES: usize = 1024;

/// The alignment Arrow pads every encoded buffer to.
const ALIGNMENT: usize = 64;

/// The most the message describes one array or one buffer in.
const DESCRIPTOR_BYTES: usize = 24;

/// The first rows of `batch` whose frame fits [`ORACLE_WIRE_BATCH_BYTES`], at
/// least one, and the rows after them, if any.
///
/// Only values Arrow would otherwise encode with every buffer they share, the
/// views below a top-level string, are copied, and only those of the first
/// rows.
///
/// # Errors
/// Returns [`ArrowError`] when a column of views cannot be compacted.
pub(super) fn split_wire_batch(
    batch: RecordBatch,
) -> Result<(RecordBatch, Option<RecordBatch>), ArrowError> {
    let mut rows = batch.num_rows();
    while rows > 1 && frame_bytes(&batch.slice(0, rows)) > ORACLE_WIRE_BATCH_BYTES {
        rows /= 2;
    }
    let rest = (rows < batch.num_rows()).then(|| batch.slice(rows, batch.num_rows() - rows));
    Ok((compacted(batch.slice(0, rows))?, rest))
}

/// The most bytes `batch` takes as one encoded frame once [`compacted`].
fn frame_bytes(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|column| encoded_bytes(&column.to_data()))
        .fold(MESSAGE_BYTES, usize::saturating_add)
}

/// What an encoded buffer of `bytes` takes with its padding and descriptor.
const fn buffer_bytes(bytes: usize) -> usize {
    bytes.next_multiple_of(ALIGNMENT) + DESCRIPTOR_BYTES
}

/// The most bytes the values of `data`, and no others it shares a buffer
/// with, take encoded.
///
/// The children of a dense union or a view list are left out: Arrow writes
/// them whole for any slice, so cutting one would only repeat them.
fn encoded_bytes(data: &ArrayData) -> usize {
    let rows = data.len();
    let validity = data.nulls().map_or(0, |_| rows.div_ceil(8));
    let values = match data.data_type() {
        DataType::Utf8 | DataType::Binary => {
            let (_, bytes) = range::<i32>(data);
            buffer_bytes((rows + 1) * size_of::<i32>()) + buffer_bytes(bytes)
        }
        DataType::LargeUtf8 | DataType::LargeBinary => {
            let (_, bytes) = range::<i64>(data);
            buffer_bytes((rows + 1) * size_of::<i64>()) + buffer_bytes(bytes)
        }
        // At least as much as the offsets and values of a demoted string.
        DataType::Utf8View | DataType::BinaryView => {
            let views = data.buffers().first().map_or(&[][..], |_| data.buffer(0));
            // A view's low half is its length; twelve bytes are held inline.
            let shared = views[..rows.min(views.len())]
                .iter()
                .map(|view: &u128| (*view & u128::from(u32::MAX)) as usize)
                .filter(|length| *length > 12)
                .fold(0, usize::saturating_add);
            buffer_bytes((rows + 1) * size_of::<u128>()) + buffer_bytes(shared)
        }
        DataType::List(_) | DataType::Map(_, _) => {
            let (start, values) = range::<i32>(data);
            buffer_bytes((rows + 1) * size_of::<i32>())
                + encoded_bytes(&data.child_data()[0].slice(start, values))
        }
        DataType::LargeList(_) => {
            let (start, values) = range::<i64>(data);
            buffer_bytes((rows + 1) * size_of::<i64>())
                + encoded_bytes(&data.child_data()[0].slice(start, values))
        }
        DataType::FixedSizeList(_, size) => {
            let size = usize::try_from(*size).unwrap_or(0);
            encoded_bytes(&data.child_data()[0].slice(data.offset() * size, rows * size))
        }
        DataType::Struct(_) => data.child_data().iter().map(encoded_bytes).sum(),
        DataType::Union(_, UnionMode::Sparse) => {
            let children = data.child_data().iter();
            let children = children.map(|child| encoded_bytes(&child.slice(data.offset(), rows)));
            buffer_bytes(rows) + children.sum::<usize>()
        }
        DataType::RunEndEncoded(ends, _) => {
            let (start, runs) = match ends.data_type() {
                DataType::Int16 => runs::<i16>(data),
                DataType::Int32 => runs::<i32>(data),
                _ => runs::<i64>(data),
            };
            let children = data.child_data().iter();
            children
                .map(|child| encoded_bytes(&child.slice(start, runs)))
                .sum()
        }
        DataType::Boolean => buffer_bytes(rows.div_ceil(8)),
        DataType::FixedSizeBinary(size) => buffer_bytes(rows * usize::try_from(*size).unwrap_or(0)),
        DataType::Dictionary(key, _) => buffer_bytes(rows * key.primitive_width().unwrap_or(8)),
        other => buffer_bytes(rows * other.primitive_width().unwrap_or(8)),
    };
    DESCRIPTOR_BYTES + buffer_bytes(validity) + values
}

/// Where the values of `data`, an array of `O` offsets, start in what they
/// index, and how many they are.
fn range<O: ArrowNativeType>(data: &ArrayData) -> (usize, usize) {
    if data.is_empty() {
        return (0, 0);
    }
    let offsets = data.buffer::<O>(0);
    let start = offsets[0].as_usize();
    (start, offsets[data.len()].as_usize() - start)
}

/// Where the runs of `data`, a run array ending its runs in `E`, start among
/// those it shares, and how many it reaches into.
fn runs<E: ArrowNativeType>(data: &ArrayData) -> (usize, usize) {
    if data.is_empty() {
        return (0, 0);
    }
    let ends = &data.child_data()[0];
    let ends = &ends.buffer::<E>(0)[..ends.len()];
    let start = ends.partition_point(|end| end.as_usize() <= data.offset());
    let last = ends.partition_point(|end| end.as_usize() < data.offset() + data.len());
    (start, last - start + 1)
}

/// `batch` holding only its own values wherever it has views, which Arrow
/// encodes with every buffer they share. A top-level string view is left as
/// it is, since the encoder writes it as plain strings.
///
/// # Errors
/// Returns [`ArrowError`] when a compacted column is refused.
fn compacted(batch: RecordBatch) -> Result<RecordBatch, ArrowError> {
    let shares = |column: &ArrayRef| {
        !matches!(column.data_type(), DataType::Utf8View) && holds_view(column.data_type())
    };
    if !batch.columns().iter().any(shares) {
        return Ok(batch);
    }
    let columns = batch
        .columns()
        .iter()
        .map(|column| {
            if shares(column) {
                Ok(make_array(compact(&column.to_data())?))
            } else {
                Ok(Arc::clone(column))
            }
        })
        .collect::<Result<_, ArrowError>>()?;
    let rows = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
    RecordBatch::try_new_with_options(batch.schema(), columns, &rows)
}

/// Whether an array of `data_type` holds views Arrow encodes by slice.
fn holds_view(data_type: &DataType) -> bool {
    match data_type {
        DataType::Utf8View | DataType::BinaryView => true,
        DataType::List(field)
        | DataType::LargeList(field)
        | DataType::FixedSizeList(field, _)
        | DataType::Map(field, _)
        | DataType::RunEndEncoded(_, field) => holds_view(field.data_type()),
        DataType::Struct(fields) => fields.iter().any(|field| holds_view(field.data_type())),
        DataType::Union(fields, UnionMode::Sparse) => fields
            .iter()
            .any(|(_, field)| holds_view(field.data_type())),
        _ => false,
    }
}

/// A copy of `data` whose views share no buffer with a value it lacks.
///
/// # Errors
/// Returns [`ArrowError`] when the copied children do not form its type.
fn compact(data: &ArrayData) -> Result<ArrayData, ArrowError> {
    if !holds_view(data.data_type()) {
        return Ok(data.clone());
    }
    let array = || make_array(data.clone());
    match data.data_type() {
        DataType::Utf8View => Ok(array().as_string_view().gc().into_data()),
        DataType::BinaryView => Ok(array().as_binary_view().gc().into_data()),
        _ => {
            // Copying the rows first leaves every child exactly their values.
            let mut exact = MutableArrayData::new(vec![data], false, data.len());
            exact.try_extend(0, 0, data.len())?;
            let exact = exact.freeze();
            let children = exact.child_data().iter().map(compact);
            let children = children.collect::<Result<_, _>>()?;
            exact.into_builder().child_data(children).build()
        }
    }
}

#[cfg(test)]
mod tests;
