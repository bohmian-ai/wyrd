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
//! All memory comes from the caller's [`HistoryWork`] budgets. Encoding spends the working grant
//! optionally: a region that cannot admit a history is sealed and the history retried once in a
//! fresh region, and a history that still does not fit keeps its canonical form. Sealed regions
//! are retained against the separate finite output budget. Decoding and reading spend the
//! working grant as required work and fail with [`HistoryError::Resource`] when it is exhausted.
//! Every call stops with [`HistoryError::Cancelled`] once the caller's token fires, and a read of
//! damaged region bytes fails with [`HistoryError::Corrupt`].

#[cfg(test)]
mod acceptance;
#[cfg(test)]
mod acceptance_fixtures;
pub mod archive;
pub mod binding;
mod decode;
mod encode;
pub mod format;
mod index;
mod json;
mod native;
mod occurrences;
mod plan;
pub mod postings;
#[cfg(test)]
mod postings_acceptance;
mod postings_encode;
mod postings_search;
mod region;
pub mod search;
#[cfg(test)]
mod search_acceptance;
#[cfg(test)]
mod search_controls;
#[cfg(test)]
mod search_tests;
mod sensitive;
#[cfg(test)]
mod sensitive_acceptance;
#[cfg(test)]
mod tests;
mod variant;
mod work;

use std::borrow::Cow;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, BinaryArray, RecordBatch};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{Fields, SchemaRef};

pub use archive::{EncodedHistory, ReopenedHistory, ReopenedOccurrences, UnrelatedColumns};
pub use binding::{
    FieldBinding, HistoryBinding, HistoryShape, LogicalField, SensitiveField, SensitiveFieldBinding,
};
pub use format::{DecodedRegion, RegionOccurrences, RegionSection, ReopenedRegion};
pub use occurrences::{Occurrence, Occurrences};
pub use postings::{
    EncodedHistoryText, HistoryTextOptIn, HistoryTextRanges, HistoryTextSection,
    ReopenedHistoryTextIndex,
};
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
    /// The caller cancelled the encode, decode or occurrence read.
    #[error("history work was cancelled after {parts} parts")]
    Cancelled {
        /// Parts the cancelled call processed before it stopped.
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

/// A sealed region: immutable content whose bytes are retained as encoded output.
#[derive(Debug)]
struct Sealed {
    /// Region number within its encoding.
    number: usize,
    /// The content, every buffer exactly its length.
    store: Store,
    /// The content's exact bytes against the work's output budget, released on drop.
    _charge: Charge,
}

/// Column handles held inline: the 60-column canonical span schema with its correlation fields fits
/// without a heap allocation.
const INLINE_COLUMNS: usize = 64;

/// Every input column except `attributes`, in input order, shared with the input.
///
/// The first [`INLINE_COLUMNS`] handles live inline, so a region over a canonical or projected
/// span batch holds its columns with no heap allocation and no charge, even under a zero output
/// budget. Only a wider custom schema spills the remaining handles into a buffer charged to the
/// output budget.
#[derive(Debug)]
struct Columns {
    /// The leading handles; every `Some` precedes every `None`.
    inline: [Option<ArrayRef>; INLINE_COLUMNS],
    /// Handles past the inline slots and the output charge covering them.
    overflow: Option<(TrackedVec<ArrayRef>, Charge)>,
}

impl Columns {
    /// Hold every column of `batch` except the one at `skip`, sharing each without copying it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when the handles past the inline slots cannot be
    /// admitted against `work`'s output budget; nothing stays charged.
    fn retain(batch: &RecordBatch, skip: usize, work: &HistoryWork) -> Result<Self, HistoryError> {
        let all = batch.columns();
        let (before, after) = all.split_at(skip.min(all.len()));
        let mut others = before.iter().chain(after.iter().skip(1)).map(Arc::clone);
        let inline = std::array::from_fn(|_| others.next());
        let extra = all.len().saturating_sub(INLINE_COLUMNS + 1);
        let overflow = if extra == 0 {
            None
        } else {
            let mut charge = work.output_charge("history columns");
            let mut handles = TrackedVec::new();
            handles.extend_bounded(&mut charge, extra, others)?;
            Some((handles, charge))
        };
        Ok(Self { inline, overflow })
    }

    /// The held handles in input order.
    fn iter(&self) -> impl Iterator<Item = &ArrayRef> {
        self.inline
            .iter()
            .map_while(Option::as_ref)
            .chain(self.overflow.iter().flat_map(|(handles, _)| handles.iter()))
    }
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
    rest: Columns,
    /// The `attributes` storage fields.
    fields: Fields,
    /// The `attributes` row validity.
    nulls: Option<NullBuffer>,
    /// The input `attributes` metadata and value, retained only when some row stayed canonical.
    input: Option<(BinaryArray, BinaryArray)>,
    /// Input rows.
    rows: usize,
    /// Binding governing extracted fields and occurrences.
    binding: Cow<'static, HistoryBinding>,
    /// Effective `PARQUET:field_id` resolved from input schema or binding, without cloning `binding`.
    effective_field_id: Option<i32>,
    /// Sealed regions in row order.
    regions: TrackedVec<Sealed>,
    /// Output charge covering the `regions` directory.
    _directory: Charge,
}

impl HistoryRegion {
    /// Binding used when encoding this region.
    #[must_use]
    pub const fn binding(&self) -> &HistoryBinding {
        match &self.binding {
            Cow::Borrowed(binding) => binding,
            Cow::Owned(binding) => binding,
        }
    }

    /// Effective `PARQUET:field_id` retained for this region, if stamped.
    #[must_use]
    pub const fn containing_field_id(&self) -> Option<i32> {
        self.effective_field_id
    }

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

    /// Streams each non-null row's `(row_idx, metadata, value)` for rows whose metadata dictionary
    /// contains at least one key in `fast_keys` (skipping reconstruction on other committed rows).
    ///
    /// # Errors
    ///
    /// Returns [`search::CandidateError::History`] on region corruption, cancellation, or history
    /// memory refusal, and propagates [`crate::vortex::text::SearchError`] from `visit`.
    pub(super) fn for_each_sensitive_row(
        &self,
        fast_keys: &[&[u8]],
        work: &mut HistoryWork,
        mut visit: impl FnMut(usize, &[u8], &[u8]) -> Result<(), crate::vortex::text::SearchError>,
    ) -> Result<(), search::CandidateError> {
        if fast_keys.is_empty() {
            return Ok(());
        }
        work.check_cancelled(0)?;
        let mut charge = work.charge("history sensitive row read");
        let mut buf: TrackedVec<u8> = TrackedVec::new();
        let mut parts = 0_usize;
        for row in 0..self.rows {
            if self.nulls.as_ref().is_some_and(|n| !n.is_valid(row)) {
                continue;
            }
            if let Some((sealed, record)) = self.coded(row) {
                work.check_cancelled(parts)?;
                let meta = sealed.store.metadata(sealed.number, record)?;
                if !fast_keys
                    .iter()
                    .any(|key| sensitive::meta_contains_key(meta, key))
                {
                    continue;
                }
                let needed = sealed.store.value_len(sealed.number, record)?;
                buf.clear();
                buf.reserve_total(&mut charge, needed)
                    .map_err(HistoryError::from)?;
                let mut tick = |count: usize| {
                    parts += count;
                    work.check_cancelled(parts)
                };
                sealed.store.write_value(
                    sealed.number,
                    record,
                    &mut buf,
                    &mut charge,
                    &mut tick,
                )?;
                visit(row, meta, &buf)?;
            } else {
                work.before_canonical_row(row, parts)?;
                let (meta, value) = self.canonical(row)?;
                if !fast_keys
                    .iter()
                    .any(|key| sensitive::meta_contains_key(meta, key))
                {
                    continue;
                }
                visit(row, meta, value)?;
            }
        }
        Ok(())
    }

    /// Distinct parts stored across every region.
    #[must_use]
    pub fn distinct_parts(&self) -> usize {
        self.regions
            .iter()
            .map(|sealed| sealed.store.part_count())
            .sum()
    }

    /// The last node of the committed input history of `row`, or `None` when it is canonical or
    /// its stored endpoints are damaged.
    #[must_use]
    pub fn endpoint(&self, row: usize) -> Option<NodeId> {
        let (sealed, record) = self.coded(row)?;
        let endpoint = sealed
            .store
            .endpoints_of(sealed.number, record)
            .ok()?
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
    /// Zero when every row was coded, because the input is then not retained; damaged
    /// references count nothing.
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
                        .endpoints_of(sealed.number, row)
                        .unwrap_or_default()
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
            .slots_of(node.region, store.node(node.region, node.index).ok()?)
            .ok()?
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
                let span = *sealed.store.texts_of(part.region, stored).ok()?.first()?;
                sealed.store.text(part.region, span).ok()
            })
            .unwrap_or_default()
    }

    /// Endpoints published for `row`.
    #[cfg(test)]
    pub fn published_references_for_test(&self, row: usize) -> usize {
        self.coded(row).map_or(0, |(sealed, record)| {
            sealed
                .store
                .endpoints_of(sealed.number, record)
                .map_or(0, <[_]>::len)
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

    /// Point the stored endpoint range of `row` past the stored endpoints.
    #[cfg(test)]
    pub fn damage_endpoints_for_test(&mut self, row: usize) {
        for sealed in self.regions.iter_mut() {
            sealed.store.damage_endpoints(row);
        }
    }

    /// Collapse the stored endpoint range of `row` to an in-bounds empty span.
    #[cfg(test)]
    pub fn empty_endpoints_for_test(&mut self, row: usize) {
        for sealed in self.regions.iter_mut() {
            sealed.store.empty_endpoints(row);
        }
    }

    /// Set the stored depth of the input endpoint node of `row` to zero.
    #[cfg(test)]
    pub fn zero_node_depth_for_test(&mut self, row: usize) {
        let Some(node) = self.endpoint(row) else {
            return;
        };
        if let Some(sealed) = self
            .regions
            .iter_mut()
            .find(|sealed| sealed.number == node.region)
        {
            sealed.store.zero_node_depth(node.index);
        }
    }

    /// Point every stored endpoint of `row` at no node.
    #[cfg(test)]
    pub fn clear_endpoint_nodes_for_test(&mut self, row: usize) {
        for sealed in self.regions.iter_mut() {
            sealed.store.clear_endpoint_nodes(row);
        }
    }

    /// Invert the stored text range of the first part of the input history of `row`.
    #[cfg(test)]
    pub fn damage_texts_for_test(&mut self, row: usize) {
        let Some(part) = self
            .endpoint(row)
            .and_then(|node| self.part_target_for_test(node, 0))
        else {
            return;
        };
        if let Some(sealed) = self
            .regions
            .iter_mut()
            .find(|sealed| sealed.number == part.region)
        {
            sealed.store.damage_texts(part.index);
        }
    }
}
