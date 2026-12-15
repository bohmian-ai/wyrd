//! Rebuilding the exact input batch from its regions and retained canonical rows.
//!
//! Decode is required work: it charges its exact output buffers, and the column lists it hands to
//! Arrow, to the caller grant before writing them and fails with [`HistoryError::Resource`] when
//! they do not fit. Every one of them stays charged until the batch is assembled, because all of
//! them are live together; the charge is released when decode returns the batch to its caller. Coded rows are rebuilt from their residual bytes by writing each history's
//! messages back into its cut, last message first, checking every stored link and range on the
//! way. Cancellation is checked before every row and every message written.

use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, RecordBatch, StructArray};
use arrow::buffer::{Buffer, OffsetBuffer, ScalarBuffer};

use super::work::{Charge, HistoryWork, TrackedVec};
use super::{HistoryError, HistoryRegion};

/// Exact output buffers of one rebuilt Binary column.
struct Output {
    /// Row offsets, starting at zero.
    offsets: TrackedVec<i32>,
    /// Row bytes.
    bytes: TrackedVec<u8>,
}

impl Output {
    /// Buffers for `rows` rows of `total` bytes, admitted exactly before allocation.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when the grant cannot cover the buffers.
    fn new(charge: &mut Charge, rows: usize, total: usize) -> Result<Self, HistoryError> {
        let mut output = Self {
            offsets: TrackedVec::new(),
            bytes: TrackedVec::new(),
        };
        output.offsets.reserve_total(charge, rows + 1)?;
        output.bytes.reserve_total(charge, total)?;
        output.offsets.push(charge, 0)?;
        Ok(output)
    }

    /// Close the current row.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the column outgrows Binary offsets, and
    /// [`HistoryError::Resource`] when the offset cannot be admitted.
    fn end_row(&mut self, charge: &mut Charge) -> Result<(), HistoryError> {
        let offset = i32::try_from(self.bytes.len()).map_err(|_| HistoryError::Corrupt {
            region: 0,
            detail: "rebuilt column exceeds Binary offsets",
        })?;
        Ok(self.offsets.push(charge, offset)?)
    }

    /// The finished column, handing the buffers to Arrow while they stay charged.
    ///
    /// Offsets start at zero and only grow, so they are valid by construction.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when Arrow rejects the column.
    fn finish(self) -> Result<ArrayRef, HistoryError> {
        let offsets = OffsetBuffer::new(ScalarBuffer::from(self.offsets.into_output()));
        let bytes = Buffer::from_vec(self.bytes.into_output());
        BinaryArray::try_new(offsets, bytes, None)
            .map(|array| Arc::new(array) as ArrayRef)
            .map_err(|_| HistoryError::Corrupt {
                region: 0,
                detail: "rebuilt Binary column",
            })
    }
}

impl HistoryRegion {
    /// Rebuild the exact batch this region was encoded from.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when the grant cannot cover the output,
    /// [`HistoryError::Corrupt`] when stored links, ranges or lengths are inconsistent, and
    /// [`HistoryError::Cancelled`] when the caller cancels. Every charge is released on return.
    pub fn decode(&self, work: &mut HistoryWork) -> Result<RecordBatch, HistoryError> {
        work.release_escapes();
        let work = &*work;
        let mut parts = 0;
        let mut tick = |count: usize| {
            parts += count;
            work.check_cancelled(parts)
        };
        tick(0)?;
        let mut charge = work.charge("history decode");
        let (mut meta_total, mut value_total) = (0, 0);
        for row in 0..self.rows {
            let (meta, value) = if let Some((sealed, record)) = self.coded(row) {
                (
                    sealed.store.metadata(sealed.number, record)?.len(),
                    sealed.store.value_len(sealed.number, record)?,
                )
            } else {
                let (meta, value) = self.canonical(row)?;
                (meta.len(), value.len())
            };
            meta_total += meta;
            value_total += value;
        }
        let mut metadata = Output::new(&mut charge, self.rows, meta_total)?;
        let mut value = Output::new(&mut charge, self.rows, value_total)?;
        for row in 0..self.rows {
            tick(0)?;
            if let Some((sealed, record)) = self.coded(row) {
                let meta = sealed.store.metadata(sealed.number, record)?;
                metadata.bytes.extend_from_slice(&mut charge, meta)?;
                sealed.store.write_value(
                    sealed.number,
                    record,
                    &mut value.bytes,
                    &mut charge,
                    &mut tick,
                )?;
            } else {
                let (meta, bytes) = self.canonical(row)?;
                metadata.bytes.extend_from_slice(&mut charge, meta)?;
                value.bytes.extend_from_slice(&mut charge, bytes)?;
            }
            metadata.end_row(&mut charge)?;
            value.end_row(&mut charge)?;
        }
        let mut children = TrackedVec::new();
        children.reserve_total(&mut charge, 2)?;
        children.push(&mut charge, metadata.finish()?)?;
        children.push(&mut charge, value.finish()?)?;
        let attributes = StructArray::try_new(
            self.fields.clone(),
            children.into_output(),
            self.nulls.clone(),
        )
        .map_err(|_| HistoryError::Corrupt {
            region: 0,
            detail: "rebuilt attributes column",
        })?;
        let others = self.rest.columns();
        let (before, after) =
            others
                .split_at_checked(self.attributes)
                .ok_or(HistoryError::Corrupt {
                    region: 0,
                    detail: "attributes column position",
                })?;
        let attributes: ArrayRef = Arc::new(attributes);
        let mut columns = TrackedVec::new();
        columns.extend_bounded(
            &mut charge,
            others.len() + 1,
            before
                .iter()
                .cloned()
                .chain(std::iter::once(attributes))
                .chain(after.iter().cloned()),
        )?;
        RecordBatch::try_new(Arc::clone(&self.schema), columns.into_output()).map_err(|_| {
            HistoryError::Corrupt {
                region: 0,
                detail: "rebuilt batch",
            }
        })
    }
}
