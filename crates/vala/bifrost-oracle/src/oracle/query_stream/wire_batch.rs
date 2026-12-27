//! Bounding one wire frame by bytes.
//!
//! A plan batch is bounded by rows, so a batch of wide rows can hold most of
//! a result. A consumer decodes a whole frame at once and could then not read
//! such a result in bounded memory, so the leader stream cuts it into slices.

use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::datatypes::DataType;

/// The variable-width bytes past which a plan batch is cut into several wire
/// frames. A single larger row is still one frame.
pub const ORACLE_WIRE_BATCH_BYTES: usize = 1024 * 1024;

/// The first rows of `batch` that fit [`ORACLE_WIRE_BATCH_BYTES`], at least
/// one, and the rows after them, if any. Neither copies a value.
pub(super) fn split_wire_batch(batch: RecordBatch) -> (RecordBatch, Option<RecordBatch>) {
    let mut rows = batch.num_rows();
    while rows > 1 && variable_bytes(&batch, rows) > ORACLE_WIRE_BATCH_BYTES {
        rows /= 2;
    }
    if rows == batch.num_rows() {
        return (batch, None);
    }
    let rest = batch.slice(rows, batch.num_rows() - rows);
    (batch.slice(0, rows), Some(rest))
}

/// The value bytes the first `rows` of `batch` hold in its top-level string
/// and binary columns, read from their offsets alone.
///
/// Only these columns are encoded by slice. A view column is written with
/// every buffer it shares, so cutting it would repeat them.
fn variable_bytes(batch: &RecordBatch, rows: usize) -> usize {
    batch
        .columns()
        .iter()
        .map(|column| match column.data_type() {
            DataType::Utf8 => width(column.as_string::<i32>().value_offsets(), rows),
            DataType::Binary => width(column.as_binary::<i32>().value_offsets(), rows),
            DataType::LargeUtf8 => width(column.as_string::<i64>().value_offsets(), rows),
            DataType::LargeBinary => width(column.as_binary::<i64>().value_offsets(), rows),
            _ => 0,
        })
        .fold(0, usize::saturating_add)
}

/// The bytes the first `rows` values take between their `offsets`.
fn width<O: Copy + Into<i64>>(offsets: &[O], rows: usize) -> usize {
    let bytes = offsets[rows].into() - offsets[0].into();
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Int64Array, LargeBinaryArray};

    use super::*;

    /// A batch holding one value of each of `lengths` bytes, numbered.
    ///
    /// # Panics
    /// Panics when the columns do not form a batch.
    fn wide(lengths: &[usize]) -> RecordBatch {
        let values: Vec<_> = lengths.iter().map(|&length| vec![7_u8; length]).collect();
        let count = i64::try_from(lengths.len()).expect("a small batch");
        RecordBatch::try_from_iter([
            (
                "row",
                Arc::new((0..count).collect::<Int64Array>()) as ArrayRef,
            ),
            (
                "data",
                Arc::new(LargeBinaryArray::from_iter_values(values)) as ArrayRef,
            ),
        ])
        .expect("a batch")
    }

    /// Wide rows leave in order as frames within the bound, a row larger than
    /// it leaves alone, and a batch within it is not cut.
    ///
    /// # Panics
    /// Panics when a row is lost or repeated or a frame exceeds the bound.
    #[test]
    fn a_batch_of_wide_rows_is_cut_into_bounded_frames() {
        let quarter = ORACLE_WIRE_BATCH_BYTES / 4;
        let mut lengths = vec![quarter; 37];
        lengths[11] = ORACLE_WIRE_BATCH_BYTES + 1;
        let (mut rest, mut rows) = (Some(wide(&lengths)), Vec::new());
        while let Some(batch) = rest {
            let head;
            (head, rest) = split_wire_batch(batch);
            assert!(
                head.num_rows() == 1
                    || variable_bytes(&head, head.num_rows()) <= ORACLE_WIRE_BATCH_BYTES
            );
            let numbers = head.column(0).as_primitive::<arrow::datatypes::Int64Type>();
            rows.extend(numbers.values().iter().copied());
        }
        assert_eq!(rows, (0..37).collect::<Vec<_>>());

        let small = wide(&[1; 1000]);
        assert_eq!(split_wire_batch(small.clone()), (small, None));
    }
}
