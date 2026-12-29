//! In-memory sharing of repeated ordered values in Variant columns.
//!
//! A gateway request repeats its whole conversation on every model call, and a workflow repeats
//! its earlier steps in every row. [`HistoryBuilder`] stores each distinct element of the arrays
//! a table declares once, lets rows that start alike share that prefix and marks where every row
//! ends, but only where that is smaller than compressing the rows as they are.
//! [`HistorySegment::replay`] returns selected rows exactly, decoding only the frames they need.
//!
//! Rows are grouped into regions as large as the caller's grant allows:
//!
//! | Module | Owns |
//! |---|---|
//! | `build` | row admission, rollover and the choice between the two region forms |
//! | `region` | interning declared arrays within one region |
//! | `ordinary` | the unshared form, which is also the cost a shared region must beat |
//! | `native`, `json` | bounded walks of the two array representations |
//! | `frames` | independent Zstd frames |
//! | `replay` | rebuilding rows |
//! | `index`, `budget` | interning lookup, charges and cancellation intervals |
//!
//! Nothing here is persisted. The bytes are private and only replay reads them.

mod budget;
mod build;
mod frames;
mod index;
mod json;
mod native;
mod ordinary;
mod region;
mod replay;
#[cfg(test)]
mod tests;

use std::ops::Range;
use std::sync::Arc;

use arrow::array::ArrayRef;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_spec::ids::DataTenantId;

use self::budget::{Budget, Meter};
use self::frames::{DECOMPRESSOR_BYTES, FrameDecoder};
use self::ordinary::OrdinaryRegion;
use self::region::SharedRegion;
use self::replay::{ColumnOut, ReplayScratch, Replayer};
use crate::catalog::table_ref::TableRef;
use crate::resources::memory::TrackedReservation;

/// Why a history could not be built or replayed. No partial result accompanies any of these.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HistoryError {
    /// The columns or bindings do not describe a history.
    #[error("invalid history input: {0}")]
    InvalidInput(&'static str),
    /// A present row does not hold a valid Variant value within the format's limits.
    #[error("row {row} of field {field_id} is not a valid Variant value")]
    InvalidVariant {
        /// Field identity of the column.
        field_id: i32,
        /// Input row.
        row: usize,
    },
    /// Supplied parts are out of order, overlap, or do not lie within one element.
    #[error("supplied parts do not match the declared arrays")]
    InvalidParts,
    /// Selected rows are not strictly ascending positions of the segment.
    #[error("selected rows must be strictly ascending and within the segment")]
    InvalidSelection,
    /// The grant cannot hold work that has no smaller fallback.
    #[error("history work does not fit its grant of {granted} bytes")]
    Capacity {
        /// Bytes granted.
        granted: usize,
    },
    /// The caller cancelled.
    #[error("history work was cancelled")]
    Cancelled,
    /// Stored references or frames are inconsistent.
    #[error("stored history is corrupt")]
    Corrupt,
    /// Zstd could not compress a frame or create a context.
    #[error("history compression failed")]
    Codec,
}

/// The isolation boundary of one segment.
///
/// A builder serves exactly one scope, so values never share storage across tenants, tables,
/// outputs or access boundaries. Close the segment and use another builder when any changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryScope {
    /// Tenant owning the rows.
    pub tenant: DataTenantId,
    /// Table holding them.
    pub table: TableRef,
    /// Immutable output being written.
    pub output: Uuid,
    /// Source access boundary, such as a gateway deployment.
    pub access: String,
}

/// Opaque security class of a part.
///
/// The source assigns meanings; this component only keeps classes in separate frames and never
/// shares bytes between them. It grants no access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryClass(pub u32);

impl HistoryClass {
    /// The class of everything the source did not classify.
    pub const RESTRICTED: Self = Self(0);
}

/// How a declared array is encoded in its Variant column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryEncoding {
    /// A Variant array.
    Native,
    /// A Variant string holding JSON array text, restored byte for byte.
    JsonText,
}

/// One array a table declares worth sharing.
///
/// A value under the path with any other shape or encoding stays as it is, so text that merely
/// looks like JSON is never parsed for a native binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryBinding {
    /// Field identity of the Variant column.
    pub field_id: i32,
    /// Literal object keys leading to the array; empty for the root. A dot in a key is part of
    /// the key.
    pub path: Vec<String>,
    /// How the source encodes the array.
    pub encoding: HistoryEncoding,
}

/// One Variant column of the rows being stored.
#[derive(Clone, Copy, Debug)]
pub struct HistoryColumn<'a> {
    /// Field identity.
    pub field_id: i32,
    /// Canonical unshredded Variant storage.
    pub values: &'a ArrayRef,
}

/// One separately shareable range of an array element, with its class.
///
/// The bytes of an element outside its parts stay restricted. An element without parts is one
/// restricted part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPart {
    /// Input row.
    pub row: usize,
    /// Position of the binding in the builder's declaration order.
    pub binding: usize,
    /// Byte range in the row's Variant `value`. In a native array it covers exactly one value.
    pub range: Range<usize>,
    /// Class of these bytes.
    pub class: HistoryClass,
}

impl HistoryPart {
    /// The restricted part standing for an element without supplied parts.
    fn whole(range: Range<usize>) -> Self {
        Self {
            row: 0,
            binding: 0,
            range,
            class: HistoryClass::RESTRICTED,
        }
    }
}

/// Builds segments for one scope and one set of declared arrays.
#[derive(Clone, Debug)]
pub struct HistoryBuilder {
    /// Isolation boundary of every segment built, which each of them keeps alive and pays for.
    scope: Arc<HistoryScope>,
    /// Declared arrays, in priority order.
    bindings: Vec<HistoryBinding>,
    /// Applied to every hash; tests clear it to force collisions.
    hash_mask: u64,
}

/// How one region is stored.
#[derive(Debug)]
enum Stored {
    /// Canonical buffers.
    Ordinary(OrdinaryRegion),
    /// Interned arrays and the end of each row in them.
    Shared(SharedRegion),
}

/// A run of consecutive rows stored one way.
#[derive(Debug)]
struct Region {
    /// First row.
    first: usize,
    /// Row count.
    rows: usize,
    /// The rows.
    stored: Stored,
}

/// Immutable rows of one scope, reopened by position.
///
/// It owns every byte it needs and keeps [`Self::retained_bytes`] of the build grant reserved
/// until it is dropped.
pub struct HistorySegment {
    /// Isolation boundary.
    scope: Arc<HistoryScope>,
    /// Columns per row.
    columns: usize,
    /// Declared arrays per row.
    bindings: usize,
    /// Rows held.
    rows: usize,
    /// Consecutive regions covering every row.
    regions: Box<[Region]>,
    /// Highest scratch charged while building.
    peak_scratch: usize,
    /// Charge for the retained bytes.
    grant: TrackedReservation,
}

impl HistorySegment {
    /// The isolation boundary the rows were built under.
    #[must_use]
    pub fn scope(&self) -> &HistoryScope {
        &self.scope
    }

    /// Rows held.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows
    }

    /// Rows whose region shares repeated values.
    #[must_use]
    pub fn shared_rows(&self) -> usize {
        self.regions
            .iter()
            .filter(|region| matches!(region.stored, Stored::Shared(_)))
            .map(|region| region.rows)
            .sum()
    }

    /// Heap bytes held and reserved.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.grant.reserved_bytes()
    }

    /// Highest number of temporary bytes charged at once while building, compression included.
    #[must_use]
    pub fn peak_scratch_bytes(&self) -> usize {
        self.peak_scratch
    }

    /// Reopen `rows`, given as strictly ascending positions, in that order.
    ///
    /// Only the frames those rows need are decoded, each once. The already reserved bytes of
    /// `grant` bound the whole operation; what the result keeps stays reserved until the last
    /// buffer of its arrays is dropped and the rest is returned.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidSelection`] for rows out of order or range,
    /// [`HistoryError::Capacity`] when the grant is too small, [`HistoryError::Cancelled`] on
    /// cancellation, [`HistoryError::Corrupt`] when stored references or frames are
    /// inconsistent and [`HistoryError::Codec`] when Zstd cannot start.
    pub fn replay(
        &self,
        rows: &[usize],
        mut grant: TrackedReservation,
        cancel: &CancellationToken,
    ) -> Result<HistoryRows, HistoryError> {
        let granted = grant.reserved_bytes();
        let mut meter = Meter::new(cancel);
        meter.check()?;
        let mut next = 0;
        for row in rows {
            meter.entries(1)?;
            if *row < next || *row >= self.rows {
                return Err(HistoryError::InvalidSelection);
            }
            next = row + 1;
        }
        let mut budget = Budget::new(granted);
        budget
            .charge(DECOMPRESSOR_BYTES)
            .map_err(|stop| stop.mandatory(granted))?;
        let mut replayer = Replayer {
            decoder: FrameDecoder::new()?,
            scratch: ReplayScratch::default(),
            budget,
            meter,
        };
        let out = self
            .replay_regions(rows, &mut replayer)
            .map_err(|stop| stop.mandatory(granted))?;
        let Replayer {
            decoder,
            scratch,
            mut budget,
            mut meter,
        } = replayer;
        let decoded_bytes = decoder.decoded_bytes;
        let references = scratch.references;
        #[cfg(test)]
        let decoder_calls = decoder.calls.clone();
        drop((decoder, scratch));

        let mut arrays: Vec<ArrayRef> = budget
            .exact(out.len() * replay::chunks(rows.len()))
            .map_err(|stop| stop.mandatory(granted))?;
        let mut retained = arrays.capacity() * size_of::<ArrayRef>();
        for column in &out {
            meter.entries(1)?;
            retained += column.heap_bytes();
        }
        // The result's share moves to its own owner, so the grant covers everything alive until
        // the arrays exist and nothing temporary is left.
        let charge = Arc::new(grant.split(retained));
        for column in out {
            meter.entries(1)?;
            column.finish(&charge, &mut arrays, &mut meter)?;
        }
        drop(grant);
        meter.check()?;
        Ok(HistoryRows {
            arrays,
            chunks: replay::chunks(rows.len()),
            decoded_bytes,
            references,
            #[cfg(test)]
            decoder_calls,
        })
    }

    /// Rebuild validated `rows` region by region.
    ///
    /// # Errors
    ///
    /// Returns [`budget::Stop::Full`] when the grant is too small and [`budget::Stop::Fail`] on
    /// corruption or cancellation.
    fn replay_regions(
        &self,
        rows: &[usize],
        replayer: &mut Replayer<'_>,
    ) -> Result<Vec<ColumnOut>, budget::Stop> {
        let mut out = replayer.budget.exact(self.columns)?;
        for _ in 0..self.columns {
            replayer.meter.entries(1)?;
            out.push(ColumnOut::new(rows.len(), &mut replayer.budget)?);
        }
        let mut rest = rows;
        for region in &self.regions {
            replayer.meter.entries(1)?;
            let split = rest.partition_point(|row| *row < region.first + region.rows);
            let (own, later) = rest.split_at(split);
            rest = later;
            if own.is_empty() {
                continue;
            }
            let selected = own.iter().map(|row| row - region.first);
            match &region.stored {
                Stored::Ordinary(stored) => stored.replay(
                    region.rows,
                    selected,
                    &mut out,
                    &mut replayer.decoder,
                    &mut replayer.budget,
                    &mut replayer.meter,
                )?,
                Stored::Shared(stored) => {
                    stored.replay(self.bindings, selected, &mut out, replayer)?;
                }
            }
        }
        Ok(out)
    }
}

/// Reopened rows and what reading them cost.
#[derive(Debug)]
pub struct HistoryRows {
    /// The arrays of the first input column in row order, then those of the next.
    arrays: Vec<ArrayRef>,
    /// Arrays per column, at least one.
    chunks: usize,
    /// Uncompressed bytes decoded.
    decoded_bytes: usize,
    /// Shared references followed.
    references: usize,
    /// Frames decoded, by address, in call order.
    #[cfg(test)]
    decoder_calls: Vec<*const u8>,
}

impl HistoryRows {
    /// The rows as canonical Variant storage, one list of arrays per input column in input
    /// order.
    ///
    /// The arrays of a list hold consecutive rows. Every list is split at the same rows and
    /// holds at least one array, so equally placed arrays of all lists form a batch.
    pub fn columns(&self) -> impl ExactSizeIterator<Item = &[ArrayRef]> {
        self.arrays.chunks_exact(self.chunks)
    }

    /// Uncompressed bytes decoded to produce the rows.
    #[must_use]
    pub fn decoded_bytes(&self) -> usize {
        self.decoded_bytes
    }

    /// References to shared prefix nodes, elements, parts and separators followed to produce the
    /// rows, counted both when finding their frames and when rebuilding them.
    #[must_use]
    pub fn references_visited(&self) -> usize {
        self.references
    }
}
