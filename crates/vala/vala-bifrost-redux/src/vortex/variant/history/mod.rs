//! Lossless sharing of captured GenAI message histories between the rows of one trace batch.
//!
//! An agent resends its whole conversation with every call, so the `gen_ai.input.messages` and
//! `gen_ai.output.messages` attributes of a trace batch repeat long, byte-identical prefixes.
//! [`HistoryRegion::encode`] interns every recorded part once per region and every message once
//! per exact prefix, linking each message to its parent, and keeps each row's remaining bytes as
//! its residual. Sharing is decided only by exact bytes: never by time, ids, or hash alone.
//!
//! The region reproduces the exact input batch through [`HistoryRegion::decode`] and reads every
//! eligible text with its original row, field, role, kind, message and part through
//! [`HistoryRegion::occurrences`]. Histories recorded as native Variant lists and as JSON strings
//! are both supported and yield the same texts; any other value keeps its canonical form.
//!
//! All memory comes from the caller's [`HistoryWork`] grant. Encoding spends it optionally:
//! a region that cannot admit a history is sealed and the history retried once in a fresh region,
//! and a history that still does not fit keeps its canonical form. Decoding and reading spend it
//! as required work and fail with [`HistoryError::Resource`] when it is exhausted.

#[cfg(test)]
mod acceptance;
mod decode;
mod encode;
mod index;
mod json;
mod native;
mod occurrences;
mod plan;
mod region;
mod variant;
mod work;

use arrow::array::{Array, ArrayRef, BinaryArray};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{Fields, SchemaRef};
use datafusion::execution::memory_pool::MemoryReservation;

pub use occurrences::{Occurrence, Occurrences};
use region::{Row, Store};
use work::{Charge, TrackedVec};
pub use work::{HistoryWork, Observations};

/// Why history work failed.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// Required work could not be admitted within the caller grant.
    #[error("history work needs {requested} more bytes than the caller grant has left")]
    Resource {
        /// Bytes the refused admission asked for.
        requested: usize,
    },
    /// Stored region bytes are inconsistent.
    #[error("history region {region} is corrupt: {detail}")]
    Corrupt {
        /// Region whose bytes are inconsistent.
        region: usize,
        /// What was inconsistent.
        detail: &'static str,
    },
    /// The caller cancelled encoding.
    #[error("history encoding was cancelled after {parts} parts")]
    Cancelled {
        /// Parts processed before encoding stopped.
        parts: usize,
    },
    /// The batch is not a trace batch with a Variant `attributes` column.
    #[error("history input is invalid: {detail}")]
    Input {
        /// What was invalid.
        detail: &'static str,
    },
}

/// A message node: one exact message after its exact prefix, local to one region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeId {
    /// Region number.
    region: usize,
    /// Node index within the region.
    index: u32,
}

/// An interned part, local to one region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartId {
    /// Region number.
    region: usize,
    /// Part index within the region.
    index: u32,
}

/// A sealed region: immutable content whose bytes are attributed as encoded output.
#[derive(Debug)]
struct Sealed {
    /// Region number within its encoding.
    number: usize,
    /// The content.
    store: Store,
    /// The content's exact bytes in the work's output pool, released on drop.
    _reservation: MemoryReservation,
}

/// One trace batch with its histories shared within regions.
///
/// Every id it returns is local to the region it names, and is only meaningful while the region
/// lives. Dropping the region releases every byte it holds.
#[derive(Debug)]
pub struct HistoryRegion {
    /// The input schema.
    schema: SchemaRef,
    /// Index of the `attributes` column.
    attributes: usize,
    /// Every other input column, unchanged and shared with the input.
    columns: Vec<ArrayRef>,
    /// The `attributes` storage fields.
    fields: Fields,
    /// The `attributes` row validity.
    nulls: Option<NullBuffer>,
    /// The input `attributes` metadata and value, retained only when some row stayed canonical.
    input: Option<(BinaryArray, BinaryArray)>,
    /// Input rows.
    rows: usize,
    /// Sealed regions in row order.
    regions: TrackedVec<Sealed>,
    /// Output charge covering `regions`.
    _charge: Charge,
}

impl HistoryRegion {
    /// The sealed region numbered `number`.
    fn sealed(&self, number: usize) -> Option<&Sealed> {
        self.regions.iter().find(|sealed| sealed.number == number)
    }

    /// The region and committed record of `row`, or `None` when the row is canonical.
    fn coded(&self, row: usize) -> Option<(&Sealed, &Row)> {
        self.regions
            .iter()
            .find_map(|sealed| sealed.store.row(row).map(|record| (sealed, record)))
    }

    /// The retained canonical metadata and value of `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the canonical input was not retained.
    fn canonical(&self, row: usize) -> Result<(&[u8], &[u8]), HistoryError> {
        self.input
            .as_ref()
            .filter(|(metadata, _)| row < metadata.len())
            .map(|(metadata, value)| (metadata.value(row), value.value(row)))
            .ok_or(HistoryError::Corrupt {
                region: 0,
                detail: "canonical row was not retained",
            })
    }

    /// Distinct parts stored across every region.
    #[must_use]
    pub fn distinct_parts(&self) -> usize {
        self.regions
            .iter()
            .map(|sealed| sealed.store.part_count())
            .sum()
    }

    /// The last node of the committed input history of `row`.
    #[must_use]
    pub fn endpoint(&self, row: usize) -> Option<NodeId> {
        let (sealed, record) = self.coded(row)?;
        let endpoint = sealed
            .store
            .endpoints_of(record)
            .iter()
            .find(|endpoint| endpoint.field == 0)?;
        Some(NodeId {
            region: sealed.number,
            index: endpoint.node,
        })
    }

    /// The node before `node` in its history, or `None` at the first message or a broken link.
    #[must_use]
    pub fn parent(&self, node: NodeId) -> Option<NodeId> {
        let sealed = self.sealed(node.region)?;
        let parent = sealed.store.parent(node.region, node.index).ok()??;
        Some(NodeId {
            region: node.region,
            index: parent,
        })
    }

    /// The region `node` belongs to.
    #[must_use]
    pub const fn region_of(&self, node: NodeId) -> usize {
        node.region
    }

    /// The region `part` belongs to.
    #[must_use]
    pub const fn region_of_part(&self, part: PartId) -> usize {
        part.region
    }

    /// Bytes of committed histories still pinned by the retained canonical input.
    ///
    /// Zero when every row was coded, because the input is then not retained.
    #[must_use]
    pub fn residual_shared_part_bytes(&self) -> usize {
        if self.input.is_none() {
            return 0;
        }
        self.regions
            .iter()
            .flat_map(|sealed| {
                let store = &sealed.store;
                store.rows().iter().flat_map(move |row| {
                    store
                        .endpoints_of(row)
                        .iter()
                        .filter_map(move |endpoint| store.node(sealed.number, endpoint.node).ok())
                        .map(|node| node.prefix_len)
                })
            })
            .sum()
    }

    /// The part in slot `slot` of `node`.
    #[cfg(test)]
    pub fn part_target_for_test(&self, node: NodeId, slot: usize) -> Option<PartId> {
        let store = &self.sealed(node.region)?.store;
        let target = store
            .slots_of(store.node(node.region, node.index).ok()?)
            .get(slot)?;
        Some(PartId {
            region: node.region,
            index: target.part,
        })
    }

    /// The first eligible text of `part`, or empty.
    #[cfg(test)]
    pub fn part_text_for_test(&self, part: PartId) -> &str {
        self.sealed(part.region)
            .and_then(|sealed| {
                let stored = sealed.store.part(part.index)?;
                let span = *sealed.store.texts_of(stored).first()?;
                sealed.store.text(part.region, span).ok()
            })
            .unwrap_or_default()
    }

    /// Endpoints published for `row`.
    #[cfg(test)]
    pub fn published_references_for_test(&self, row: usize) -> usize {
        self.coded(row).map_or(0, |(sealed, record)| {
            sealed.store.endpoints_of(record).len()
        })
    }

    /// Break the parent link of the input endpoint of `row`.
    #[cfg(test)]
    pub fn invalidate_parent_for_test(&mut self, row: usize) {
        let Some(node) = self.endpoint(row) else {
            return;
        };
        if let Some(sealed) = self
            .regions
            .iter_mut()
            .find(|sealed| sealed.number == node.region)
        {
            sealed.store.invalidate_parent(node.index);
        }
    }
}
