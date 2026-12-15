//! Rebuilding the exact input batch from its regions and retained canonical rows.
//!
//! Decode is required work: it charges its exact output buffers to the caller grant before
//! writing them and fails with [`HistoryError::Resource`] when they do not fit. Coded rows are
//! rebuilt from their residual bytes by writing each history's messages back into its cut, last
//! message first, checking every stored link on the way.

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
    fn end_row(&mut self, charge: &mut Charge) -> Result<(), HistoryError> {
        let offset = i32::try_from(self.bytes.len()).map_err(|_| HistoryError::Corrupt {
            region: 0,
            detail: "rebuilt column exceeds Binary offsets",
        })?;
        Ok(self.offsets.push(charge, offset)?)
    }

    /// The finished column, handing the buffers to Arrow.
    ///
    /// Offsets start at zero and only grow, so they are valid by construction.
    fn finish(self, charge: &mut Charge) -> Result<ArrayRef, HistoryError> {
        let offsets = OffsetBuffer::new(ScalarBuffer::from(self.offsets.into_output(charge)));
        let bytes = Buffer::from_vec(self.bytes.into_output(charge));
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
    /// Returns [`HistoryError::Resource`] when the grant cannot cover the output, and
    /// [`HistoryError::Corrupt`] when stored links or lengths are inconsistent. Every charge is
    /// released on return.
    pub fn decode(&self, work: &mut HistoryWork) -> Result<RecordBatch, HistoryError> {
        work.release_escapes();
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
            if let Some((sealed, record)) = self.coded(row) {
                let meta = sealed.store.metadata(sealed.number, record)?;
                metadata.bytes.extend_from_slice(&mut charge, meta)?;
                sealed
                    .store
                    .write_value(sealed.number, record, &mut value.bytes, &mut charge)?;
            } else {
                let (meta, bytes) = self.canonical(row)?;
                metadata.bytes.extend_from_slice(&mut charge, meta)?;
                value.bytes.extend_from_slice(&mut charge, bytes)?;
            }
            metadata.end_row(&mut charge)?;
            value.end_row(&mut charge)?;
        }
        let children = vec![metadata.finish(&mut charge)?, value.finish(&mut charge)?];
        let attributes = StructArray::try_new(self.fields.clone(), children, self.nulls.clone())
            .map_err(|_| HistoryError::Corrupt {
                region: 0,
                detail: "rebuilt attributes column",
            })?;
        let mut columns = self.columns.clone();
        columns.insert(self.attributes, Arc::new(attributes));
        RecordBatch::try_new(Arc::clone(&self.schema), columns).map_err(|_| HistoryError::Corrupt {
            region: 0,
            detail: "rebuilt batch",
        })
    }
}
