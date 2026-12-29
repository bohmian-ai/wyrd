//! Ordinary region storage: the canonical Variant buffers packed into fixed frames.
//!
//! This is both the fallback and the cost control. For each column the stream holds the row
//! validity bitmap, the metadata offsets and bytes, then the value offsets and bytes, with no
//! padding between them. Every frame but the last holds exactly [`FRAME_BYTES`] of it.

use std::ops::Range;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray};
use arrow::buffer::NullBuffer;
use arrow::datatypes::DataType;

use super::HistoryError;
use super::budget::{Budget, Meter, Stop};
use super::frames::{
    DecodedFrames, FRAME_BYTES, Frame, FrameDecoder, FrameEncoder, compressed_bytes, frame_overhead,
};
use super::native::Cell;
use super::replay::ColumnOut;

/// Bytes of one stored offset.
const OFFSET_BYTES: usize = size_of::<u32>();

/// One input column viewed as its canonical unshredded children.
pub(super) struct Column<'a> {
    /// Field identity.
    pub(super) field_id: i32,
    /// Row validity.
    nulls: Option<&'a NullBuffer>,
    /// Dictionary of each row.
    metadata: &'a BinaryArray,
    /// Value of each row.
    value: &'a BinaryArray,
}

impl<'a> Column<'a> {
    /// View `values` as canonical Variant storage.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidInput`] when it is not a struct of non-null `metadata`
    /// and `value` binary children.
    pub(super) fn new(field_id: i32, values: &'a ArrayRef) -> Result<Self, HistoryError> {
        let storage = values
            .as_struct_opt()
            .filter(|storage| storage.num_columns() == 2);
        let child = |name| {
            storage
                .and_then(|storage| storage.column_by_name(name))
                .filter(|child| *child.data_type() == DataType::Binary)
                .map(AsArray::as_binary::<i32>)
                .ok_or(HistoryError::InvalidInput(
                    "column is not unshredded Variant",
                ))
        };
        Ok(Self {
            field_id,
            nulls: values.nulls(),
            metadata: child("metadata")?,
            value: child("value")?,
        })
    }

    /// The value of `row`, or `None` for a null row.
    pub(super) fn cell(&self, row: usize) -> Option<Cell<'a>> {
        if self.nulls.is_some_and(|nulls| nulls.is_null(row)) {
            return None;
        }
        // A null child under a present row reads as empty bytes, which no decoder accepts.
        let bytes = |child: &'a BinaryArray| -> &'a [u8] {
            if child.is_null(row) {
                &[]
            } else {
                child.value(row)
            }
        };
        Some(Cell {
            metadata: bytes(self.metadata),
            value: bytes(self.value),
            field_id: self.field_id,
            row,
        })
    }
}

/// The dictionary and value bytes of `row`, both empty for a null row.
fn buffers<'a>(column: &Column<'a>, row: usize) -> [&'a [u8]; 2] {
    column
        .cell(row)
        .map_or([&[], &[]], |cell| [cell.metadata, cell.value])
}

/// Bytes of one column's metadata and value buffers.
type Lengths = [usize; 2];

/// Uncompressed stream length of `rows` rows of one column.
fn column_bytes(rows: usize, lengths: Lengths) -> usize {
    rows.div_ceil(8) + 2 * (rows + 1) * OFFSET_BYTES + lengths[0] + lengths[1]
}

/// Rows kept without sharing.
#[derive(Debug)]
pub(super) struct OrdinaryRegion {
    /// The stream.
    pub(super) frames: Box<[Frame]>,
    /// One entry per column.
    columns: Box<[Lengths]>,
}

impl OrdinaryRegion {
    /// Most bytes `row` can take, however the rows around it are grouped into regions.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn row_bound(
        columns: &[Column<'_>],
        row: usize,
        meter: &mut Meter<'_>,
    ) -> Result<usize, HistoryError> {
        let mut raw = 0;
        for column in columns {
            meter.entries(1)?;
            raw += column_bytes(1, buffers(column, row).map(<[u8]>::len));
        }
        let overhead = frame_overhead(raw.div_ceil(FRAME_BYTES));
        Ok(raw + overhead + size_of::<Lengths>() * columns.len())
    }

    /// Encode `rows` of `columns`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the output budget is too small and [`Stop::Fail`] on
    /// cancellation or a Zstd failure.
    pub(super) fn encode(
        columns: &[Column<'_>],
        rows: Range<usize>,
        encoder: &mut FrameEncoder,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Stop> {
        let mut lengths: Vec<Lengths> = budget.exact(columns.len())?;
        let mut total = 0;
        for column in columns {
            let mut length = [0, 0];
            for row in rows.clone() {
                meter.entries(1)?;
                let [metadata, value] = buffers(column, row);
                length = [length[0] + metadata.len(), length[1] + value.len()];
            }
            total += column_bytes(rows.len(), length);
            lengths.push(length);
        }
        let mut frames = encoder.frames(budget);
        frames.expect(total.div_ceil(FRAME_BYTES))?;
        for column in columns {
            for start in rows.clone().step_by(8) {
                meter.entries(8)?;
                let present = (start..rows.end.min(start + 8))
                    .filter(|row| column.cell(*row).is_some())
                    .fold(0_u8, |bits, row| bits | 1 << (row - start));
                frames.put(&[present], meter)?;
            }
            for buffer in 0..2 {
                let mut end = 0;
                frames.put(&0_u32.to_le_bytes(), meter)?;
                for row in rows.clone() {
                    meter.entries(1)?;
                    end += buffers(column, row)[buffer].len();
                    // Arrow offsets are i32, so one column's bytes always fit.
                    let offset = u32::try_from(end).map_err(|_| Stop::Full)?;
                    frames.put(&offset.to_le_bytes(), meter)?;
                }
                for row in rows.clone() {
                    meter.entries(1)?;
                    frames.put(buffers(column, row)[buffer], meter)?;
                }
            }
        }
        Ok(Self {
            frames: frames.finish(meter)?,
            columns: lengths.into_boxed_slice(),
        })
    }

    /// Compressed bytes of the canonical buffers, the cost a shared region must beat.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn compressed_bytes(&self, meter: &mut Meter<'_>) -> Result<usize, HistoryError> {
        compressed_bytes(&self.frames, meter)
    }

    /// Append `selected`, each relative to the region's `rows`, to `out`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the grant is too small and [`Stop::Fail`] on corruption or
    /// cancellation.
    pub(super) fn replay(
        &self,
        rows: usize,
        selected: impl Iterator<Item = usize> + Clone,
        out: &mut [ColumnOut],
        decoder: &mut FrameDecoder,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let mut decoded = DecodedFrames::new(&self.frames, budget, meter)?;
        // The offsets say which data frames are needed, so they are read first.
        let mut start = 0;
        for lengths in &self.columns {
            let buffers = Buffers::new(start, rows, *lengths);
            for row in selected.clone() {
                meter.entries(1)?;
                decoded.want_range(buffers.validity(row), meter)?;
                for offsets in buffers.offsets {
                    decoded.want_range(offset_pair(offsets, row), meter)?;
                }
            }
            start += column_bytes(rows, *lengths);
        }
        decoded.load(decoder, budget, meter)?;
        start = 0;
        for lengths in &self.columns {
            let buffers = Buffers::new(start, rows, *lengths);
            for row in selected.clone() {
                meter.entries(1)?;
                for offsets in buffers.offsets {
                    decoded.want_range(stored_range(&decoded, offsets, rows, row)?, meter)?;
                }
            }
            start += column_bytes(rows, *lengths);
        }
        decoded.load(decoder, budget, meter)?;
        start = 0;
        for (lengths, out) in self.columns.iter().zip(out) {
            let buffers = Buffers::new(start, rows, *lengths);
            for row in selected.clone() {
                meter.entries(1)?;
                for (offsets, bytes) in buffers
                    .offsets
                    .into_iter()
                    .zip([&mut out.metadata, &mut out.value])
                {
                    let range = stored_range(&decoded, offsets, rows, row)?;
                    budget.reserve(bytes, range.len(), meter)?;
                    decoded.copy_range(range, bytes, meter)?;
                }
                let [bits] = decoded.read(buffers.validity(row).start)?;
                out.end_row(bits >> (row % 8) & 1 == 1)?;
            }
            start += column_bytes(rows, *lengths);
        }
        decoded.release(budget);
        Ok(())
    }
}

/// Stream positions of one column's buffers.
struct Buffers {
    /// First validity byte.
    start: usize,
    /// First metadata offset and first value offset.
    offsets: [usize; 2],
}

impl Buffers {
    /// Locate the buffers of a column of `rows` rows whose first byte is at `start`.
    fn new(start: usize, rows: usize, lengths: Lengths) -> Self {
        let metadata = start + rows.div_ceil(8);
        let value = metadata + (rows + 1) * OFFSET_BYTES + lengths[0];
        Self {
            start,
            offsets: [metadata, value],
        }
    }

    /// The byte holding the validity bit of `row`.
    fn validity(&self, row: usize) -> Range<usize> {
        self.start + row / 8..self.start + row / 8 + 1
    }
}

/// Stream range of the start and end offsets of `row` in the offsets starting at `offsets`.
fn offset_pair(offsets: usize, row: usize) -> Range<usize> {
    offsets + row * OFFSET_BYTES..offsets + (row + 2) * OFFSET_BYTES
}

/// Stream range of the bytes of `row` in the buffer whose offsets start at `offsets`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when the stored offsets are not loaded or decrease.
fn stored_range(
    decoded: &DecodedFrames<'_>,
    offsets: usize,
    rows: usize,
    row: usize,
) -> Result<Range<usize>, HistoryError> {
    let pair = offset_pair(offsets, row);
    let start = u32::from_le_bytes(decoded.read(pair.start)?);
    let end = u32::from_le_bytes(decoded.read(pair.start + OFFSET_BYTES)?);
    if start > end {
        return Err(HistoryError::Corrupt);
    }
    let base = offsets + (rows + 1) * OFFSET_BYTES;
    Ok(base + start as usize..base + end as usize)
}
