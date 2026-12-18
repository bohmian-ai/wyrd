//! Self-contained, deterministic little-endian binary format for one sealed region.
//!
//! Each sealed region is independently reopenable, decodable for its committed
//! rows, and readable for occurrences without any neighbor region or Arrow/builder
//! state. All payload and table sections live at explicit `(offset, len)` ranges
//! in the section directory so tests and future range readers can inspect or
//! target exact byte slices. Unescaped UTF-8 text is referenced in place inside
//! `part_payloads` (`source = 0`), while JSON-unescaped text is stored in
//! `text_payloads` (`source = 1`).

use std::ops::Range;

use arrow::array::BinaryArray;

use super::binding::{HistoryBinding, HistoryShape, LogicalField};
use super::decode::Output;
use super::encode::Builder;
use super::plan::Kind;
use super::region::NONE;
use super::work::{Charge, HistoryWork, Refused, TrackedVec};
use super::{HistoryError, NodeId, Occurrence, PartId};

/// Magic header identifying a single sealed history region (`WYHR`).
const REGION_MAGIC: &[u8; 4] = b"WYHR";
/// Current region binary format version.
const REGION_VERSION: u32 = 1;
/// Fixed header size in bytes (magic + version + region number + binding span).
const HEADER_BYTES: usize = 24;
/// Number of explicit sections in the region directory.
const SECTION_COUNT: usize = 13;
/// Directory size in bytes (`SECTION_COUNT * (offset: u32, len: u32)`).
const DIR_BYTES: usize = SECTION_COUNT * 8;
/// Byte offset where variable binding metadata begins.
const FIXED_PREFIX_BYTES: usize = HEADER_BYTES + DIR_BYTES;

/// Fixed record size in `parts_table`.
const PART_RECORD_BYTES: usize = 21;
/// Fixed record size in `texts_table`.
const TEXT_RECORD_BYTES: usize = 9;
/// Fixed record size in `nodes_table`.
pub(super) const NODE_RECORD_BYTES: usize = 45;
/// Fixed record size in `slots_table`.
const SLOT_RECORD_BYTES: usize = 8;
/// Fixed record size in `metas_table`.
const META_RECORD_BYTES: usize = 8;
/// Fixed record size in `rows_table`.
const ROW_RECORD_BYTES: usize = 28;
/// Fixed record size in `endpoints_table`.
pub(super) const ENDPOINT_RECORD_BYTES: usize = 9;

/// Text entry source tag indicating a byte range inside `part_payloads`.
const TEXT_SOURCE_PART_PAYLOAD: u8 = 0;
/// Text entry source tag indicating a byte range inside `text_payloads`.
const TEXT_SOURCE_TEXT_PAYLOAD: u8 = 1;

/// Separately addressable sections inside a sealed region binary buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum RegionSection {
    /// Raw recorded bytes of interned parts.
    PartPayloads = 0,
    /// Fixed-width part directory records.
    PartsTable = 1,
    /// Decoded UTF-8 bytes for JSON-unescaped texts.
    TextPayloads = 2,
    /// Fixed-width text span records referencing `part_payloads` or `text_payloads`.
    TextsTable = 3,
    /// Concatenated literal byte segments of prefix nodes.
    NodeLiterals = 4,
    /// Concatenated UTF-8 role strings of prefix nodes.
    NodeRoles = 5,
    /// Fixed-width prefix node records.
    NodesTable = 6,
    /// Fixed-width `(literal_offset, part_id)` slots grouped per node.
    SlotsTable = 7,
    /// Concatenated Variant metadata dictionary payloads.
    MetaPayloads = 8,
    /// Fixed-width metadata dictionary directory records.
    MetasTable = 9,
    /// Concatenated residual row bytes with committed histories cut out.
    RowResiduals = 10,
    /// Fixed-width committed row records.
    RowsTable = 11,
    /// Fixed-width `(logical_field, node_id, residual_at)` endpoints grouped per row.
    EndpointsTable = 12,
}

impl RegionSection {
    /// All 13 sections in canonical directory order.
    const ALL: [Self; SECTION_COUNT] = [
        Self::PartPayloads,
        Self::PartsTable,
        Self::TextPayloads,
        Self::TextsTable,
        Self::NodeLiterals,
        Self::NodeRoles,
        Self::NodesTable,
        Self::SlotsTable,
        Self::MetaPayloads,
        Self::MetasTable,
        Self::RowResiduals,
        Self::RowsTable,
        Self::EndpointsTable,
    ];

    /// Fixed record byte width for table sections, or `None` for byte-arena sections.
    const fn record_bytes(self) -> Option<usize> {
        match self {
            Self::PartsTable => Some(PART_RECORD_BYTES),
            Self::TextsTable => Some(TEXT_RECORD_BYTES),
            Self::NodesTable => Some(NODE_RECORD_BYTES),
            Self::SlotsTable => Some(SLOT_RECORD_BYTES),
            Self::MetasTable => Some(META_RECORD_BYTES),
            Self::RowsTable => Some(ROW_RECORD_BYTES),
            Self::EndpointsTable => Some(ENDPOINT_RECORD_BYTES),
            Self::PartPayloads
            | Self::TextPayloads
            | Self::NodeLiterals
            | Self::NodeRoles
            | Self::MetaPayloads
            | Self::RowResiduals => None,
        }
    }
}

/// Sealed bytes of one completed region, charged to the caller's output budget.
#[derive(Debug)]
pub(super) struct SealedRegionBytes {
    /// Region ordinal within its encoding.
    number: usize,
    /// Complete serialized region buffer.
    bytes: TrackedVec<u8>,
    /// Output charge covering `bytes`.
    _charge: Charge,
}

impl SealedRegionBytes {
    /// Serialized bytes of this region.
    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Number of committed rows recorded in `rows_table`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the rows table directory entry is invalid.
    pub(super) fn row_count(&self) -> Result<usize, HistoryError> {
        let dir_at = HEADER_BYTES + (RegionSection::RowsTable as usize) * 8;
        let len = usize::try_from(u32_at(&self.bytes, dir_at + 4, self.number, "rows len")?)
            .map_err(|_| corrupt(self.number, "rows len"))?;
        Ok(len / ROW_RECORD_BYTES)
    }

    /// Original batch row index of committed row `row_pos` in `rows_table`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the rows directory entry or record is out of bounds.
    pub(super) fn row_index_at(&self, row_pos: usize) -> Result<usize, HistoryError> {
        let dir_at = HEADER_BYTES + (RegionSection::RowsTable as usize) * 8;
        let off = usize::try_from(u32_at(&self.bytes, dir_at, self.number, "rows off")?)
            .map_err(|_| corrupt(self.number, "rows off"))?;
        let at = off + row_pos * ROW_RECORD_BYTES;
        usize::try_from(u64_at(&self.bytes, at, self.number, "row index")?)
            .map_err(|_| corrupt(self.number, "row index"))
    }
}

/// Decoded Variant storage columns for the committed rows of one standalone region.
#[derive(Debug)]
pub struct DecodedRegion {
    /// Original batch row indices corresponding to each entry in `metadata` and `value`.
    row_indices: Vec<usize>,
    /// Reconstructed Variant `metadata` Binary array for committed rows.
    metadata: BinaryArray,
    /// Reconstructed Variant `value` Binary array for committed rows.
    value: BinaryArray,
}

impl DecodedRegion {
    /// Original batch row indices of the decoded committed rows.
    #[must_use]
    pub fn row_indices(&self) -> &[usize] {
        &self.row_indices
    }

    /// Reconstructed Variant `metadata` Binary array.
    #[must_use]
    pub const fn metadata(&self) -> &BinaryArray {
        &self.metadata
    }

    /// Reconstructed Variant `value` Binary array.
    #[must_use]
    pub const fn value(&self) -> &BinaryArray {
        &self.value
    }
}

/// Exact pre-computed serialized size of `binding`.
///
/// # Errors
///
/// Returns [`Refused`] when any segment or field count exceeds `u32::MAX`.
pub(super) fn binding_encoded_len(binding: &HistoryBinding) -> Result<usize, Refused> {
    let mut len = 1_usize + 4 + 4 + binding.containing_column().len() + 4;
    let _ = to_u32_refused(binding.containing_column().len())?;
    let _ = to_u32_refused(binding.fields().len())?;
    for field in binding.fields() {
        let _ = to_u32_refused(field.path().len())?;
        len = len.checked_add(1 + 1 + 4).ok_or(overflow_refusal())?;
        for seg in field.path() {
            let _ = to_u32_refused(seg.len())?;
            len = len.checked_add(4 + seg.len()).ok_or(overflow_refusal())?;
        }
    }
    let _ = to_u32_refused(len)?;
    Ok(len)
}

/// Serialize `binding` into `out` within pre-admitted capacity, applying `field_id_override`
/// without cloning `binding`.
///
/// # Errors
///
/// Returns [`Refused`] when any length exceeds `u32::MAX` or `out` cannot grow.
pub(super) fn encode_binding_into(
    binding: &HistoryBinding,
    field_id_override: Option<i32>,
    out: &mut TrackedVec<u8>,
    charge: &mut Charge,
) -> Result<(), Refused> {
    if let Some(id) = field_id_override.or_else(|| binding.containing_field_id()) {
        out.push(charge, 1)?;
        out.extend_from_slice(charge, &id.to_le_bytes())?;
    } else {
        out.push(charge, 0)?;
        out.extend_from_slice(charge, &0_i32.to_le_bytes())?;
    }
    let col = binding.containing_column().as_bytes();
    out.extend_from_slice(charge, &to_u32_refused(col.len())?.to_le_bytes())?;
    out.extend_from_slice(charge, col)?;
    out.extend_from_slice(
        charge,
        &to_u32_refused(binding.fields().len())?.to_le_bytes(),
    )?;
    for field in binding.fields() {
        out.push(charge, field.logical_field().tag())?;
        out.push(charge, field.shape().tag())?;
        out.extend_from_slice(charge, &to_u32_refused(field.path().len())?.to_le_bytes())?;
        for seg in field.path() {
            out.extend_from_slice(charge, &to_u32_refused(seg.len())?.to_le_bytes())?;
            out.extend_from_slice(charge, seg.as_bytes())?;
        }
    }
    Ok(())
}

/// Compare two length-prefixed path payloads without allocation to detect prefix overlap.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when either segment slice is malformed.
fn encoded_paths_overlap(
    a_bytes: &[u8],
    a_segs: usize,
    b_bytes: &[u8],
    b_segs: usize,
    region: usize,
) -> Result<bool, HistoryError> {
    let mut a_at = 0_usize;
    let mut b_at = 0_usize;
    for _ in 0..a_segs.min(b_segs) {
        let a_len = usize::try_from(read_u32(a_bytes, &mut a_at, region, "binding segment len")?)
            .map_err(|_| corrupt(region, "binding segment len"))?;
        let b_len = usize::try_from(read_u32(b_bytes, &mut b_at, region, "binding segment len")?)
            .map_err(|_| corrupt(region, "binding segment len"))?;
        let a_seg = read_slice(a_bytes, &mut a_at, a_len, region, "binding segment")?;
        let b_seg = read_slice(b_bytes, &mut b_at, b_len, region, "binding segment")?;
        if a_seg != b_seg {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Validate serialized [`HistoryBinding`] metadata in `bytes` directly against `expected` without
/// any heap allocation, returning the recorded `containing_field_id`.
///
/// Structural malformations always yield [`HistoryError::Corrupt`]; valid bindings that disagree
/// with `expected` yield [`HistoryError::Input`]. Same stamped `containing_field_id` across a
/// renamed column is accepted.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `bytes` is truncated, malformed, or violates binding
/// invariants, and [`HistoryError::Input`] when the structurally valid binding differs from
/// `expected`.
pub(super) fn validate_encoded_binding(
    bytes: &[u8],
    expected: &HistoryBinding,
    region: usize,
) -> Result<Option<i32>, HistoryError> {
    let mut at = 0_usize;
    let has_id = read_u8(bytes, &mut at, region, "binding field id flag")?;
    let raw_id = read_i32(bytes, &mut at, region, "binding field id")?;
    let recorded_id = match has_id {
        0 => {
            if raw_id != 0 {
                return Err(corrupt(region, "non-zero unstamped binding field id"));
            }
            None
        }
        1 => {
            if raw_id <= 0 {
                return Err(corrupt(region, "non-positive binding field id"));
            }
            Some(raw_id)
        }
        _ => return Err(corrupt(region, "binding field id flag")),
    };
    let col_len = usize::try_from(read_u32(bytes, &mut at, region, "binding column len")?)
        .map_err(|_| corrupt(region, "binding column len"))?;
    if col_len == 0 {
        return Err(corrupt(region, "empty binding column name"));
    }
    let col_bytes = read_slice(bytes, &mut at, col_len, region, "binding column name")?;
    let recorded_col =
        std::str::from_utf8(col_bytes).map_err(|_| corrupt(region, "binding column utf8"))?;

    let field_count = usize::try_from(read_u32(bytes, &mut at, region, "binding field count")?)
        .map_err(|_| corrupt(region, "binding field count"))?;
    if field_count == 0 {
        return Err(corrupt(region, "empty binding field list"));
    }

    let mut fields_match = field_count == expected.fields().len();
    let mut seen_logical_mask = 0_u8;
    let mut seen_paths: [Option<(&[u8], usize)>; 2] = [None, None];
    for field_idx in 0..field_count {
        let logical_tag = read_u8(bytes, &mut at, region, "binding logical field")?;
        let logical_field = LogicalField::from_tag(logical_tag)
            .ok_or_else(|| corrupt(region, "binding logical field"))?;
        let bit = 1_u8 << logical_tag;
        if (seen_logical_mask & bit) != 0 {
            return Err(corrupt(region, "duplicate logical field in binding"));
        }
        seen_logical_mask |= bit;

        let shape_tag = read_u8(bytes, &mut at, region, "binding shape")?;
        let shape =
            HistoryShape::from_tag(shape_tag).ok_or_else(|| corrupt(region, "binding shape"))?;
        let path_len = usize::try_from(read_u32(bytes, &mut at, region, "binding path len")?)
            .map_err(|_| corrupt(region, "binding path len"))?;
        if path_len == 0 {
            return Err(corrupt(region, "empty binding path"));
        }

        let expected_field = expected.fields().get(field_idx);
        if let Some(exp_field) = expected_field {
            if exp_field.logical_field() != logical_field
                || exp_field.shape() != shape
                || exp_field.path().len() != path_len
            {
                fields_match = false;
            }
        } else {
            fields_match = false;
        }

        let path_start = at;
        for seg_idx in 0..path_len {
            let seg_len = usize::try_from(read_u32(bytes, &mut at, region, "binding segment len")?)
                .map_err(|_| corrupt(region, "binding segment len"))?;
            if seg_len == 0 {
                return Err(corrupt(region, "empty binding path segment"));
            }
            let seg_bytes = read_slice(bytes, &mut at, seg_len, region, "binding segment")?;
            let seg = std::str::from_utf8(seg_bytes)
                .map_err(|_| corrupt(region, "binding segment utf8"))?;
            if let Some(exp_seg) = expected_field.and_then(|f| f.path().get(seg_idx)) {
                if exp_seg != seg {
                    fields_match = false;
                }
            } else {
                fields_match = false;
            }
        }
        if field_idx < seen_paths.len() {
            seen_paths[field_idx] = Some((&bytes[path_start..at], path_len));
        }
    }
    if let [Some((a_bytes, a_segs)), Some((b_bytes, b_segs))] = seen_paths
        && encoded_paths_overlap(a_bytes, a_segs, b_bytes, b_segs, region)?
    {
        return Err(corrupt(region, "overlapping binding source paths"));
    }
    if at != bytes.len() {
        return Err(corrupt(region, "trailing bytes in binding metadata"));
    }

    if !fields_match {
        return Err(HistoryError::Input {
            detail: "recorded binding fields do not match caller binding",
        });
    }
    match (recorded_id, expected.containing_field_id()) {
        (None | Some(_), None) => {
            if recorded_col != expected.containing_column() {
                return Err(HistoryError::Input {
                    detail: "recorded binding column does not match caller binding",
                });
            }
        }
        (None, Some(_)) => {
            return Err(HistoryError::Input {
                detail: "recorded binding has no field id",
            });
        }
        (Some(rec_id), Some(exp_id)) => {
            if rec_id != exp_id {
                return Err(HistoryError::Input {
                    detail: "recorded binding field id does not match caller binding",
                });
            }
        }
    }
    Ok(recorded_id)
}

/// Pre-computed byte offsets and lengths for sealing a region without intermediate copies.
struct SealLayout {
    /// Binding payload length.
    binding_len: usize,
    /// `(offset, len)` of each of the 13 sections.
    sections: [(u32, u32); SECTION_COUNT],
    /// Total serialized region byte length.
    total_len: usize,
}

/// Outcome of attempting an optional region seal into serialized bytes.
pub(super) enum SealOutcome {
    /// Region sealed successfully within the output budget.
    Sealed(SealedRegionBytes),
    /// Optional output admission was refused; all working and output charges were released.
    Refused,
}

/// Seal `builder` into a self-contained [`SealedRegionBytes`], dropping `Plan`, hash lookups,
/// and `Store` immediately so working memory returns to zero before any retry.
///
/// Cancellation is checked before and after writing the region and propagates distinctly from
/// optional output refusal.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] when cancellation fires before or during sealing.
pub(super) fn seal_region(
    builder: Builder,
    binding: &HistoryBinding,
    effective_field_id: Option<i32>,
    work: &mut HistoryWork,
    parts: usize,
) -> Result<SealOutcome, HistoryError> {
    let (number, arena) = builder.into_parts();
    let (working, store) = arena.into_store();

    let result = (|| -> Result<SealOutcome, HistoryError> {
        work.before_region_seal(parts)?;
        let layout = match compute_seal_layout(&store, binding) {
            Ok(layout) => layout,
            Err(Refused { .. }) => return Ok(SealOutcome::Refused),
        };
        let mut output_charge = work.output_charge(&format!("history sealed region {number}"));
        let mut out = TrackedVec::new();
        if out
            .reserve_total(&mut output_charge, layout.total_len)
            .is_err()
        {
            return Ok(SealOutcome::Refused);
        }
        if write_sealed_region(
            number,
            &store,
            binding,
            effective_field_id,
            &layout,
            &mut out,
            &mut output_charge,
        )
        .is_err()
        {
            return Ok(SealOutcome::Refused);
        }
        work.check_cancelled(parts)?;
        debug_assert_eq!(out.len(), layout.total_len);
        Ok(SealOutcome::Sealed(SealedRegionBytes {
            number,
            bytes: out,
            _charge: output_charge,
        }))
    })();

    // Drop Store and working charge unconditionally so working grant returns to 0 before retry.
    drop(store);
    drop(working);
    result
}

/// Compute exact offsets and lengths for every section of `store` and `binding`.
///
/// # Errors
///
/// Returns [`Refused`] when any section length or offset exceeds `u32::MAX`.
fn compute_seal_layout(
    store: &super::region::Store,
    binding: &HistoryBinding,
) -> Result<SealLayout, Refused> {
    let binding_len = binding_encoded_len(binding)?;
    let store_bytes = store.bytes_slice();
    let parts = store.parts_slice();
    let texts = store.texts_slice();
    let nodes = store.nodes_slice();
    let slots = store.slots_slice();
    let metas = store.metas_slice();
    let rows = store.rows();
    let endpoints = store.endpoints_slice();

    let mut part_payloads_len = 0_usize;
    let mut text_payloads_len = 0_usize;
    for part in parts {
        part_payloads_len = part_payloads_len
            .checked_add(part.bytes.len())
            .ok_or(overflow_refusal())?;
        let part_texts = texts.get(part.texts.range()).ok_or(overflow_refusal())?;
        for span in part_texts {
            if !(span.start >= part.bytes.start && span.end <= part.bytes.end) {
                text_payloads_len = text_payloads_len
                    .checked_add(span.len())
                    .ok_or(overflow_refusal())?;
            }
        }
    }

    let mut node_lits_len = 0_usize;
    let mut node_roles_len = 0_usize;
    for node in nodes {
        node_lits_len = node_lits_len
            .checked_add(node.lits.len())
            .ok_or(overflow_refusal())?;
        if let Some(role) = node.role {
            node_roles_len = node_roles_len
                .checked_add(role.len())
                .ok_or(overflow_refusal())?;
        }
    }

    let mut meta_payloads_len = 0_usize;
    for meta in metas {
        meta_payloads_len = meta_payloads_len
            .checked_add(meta.bytes.len())
            .ok_or(overflow_refusal())?;
    }

    let mut row_residuals_len = 0_usize;
    for row in rows {
        row_residuals_len = row_residuals_len
            .checked_add(row.residual.len())
            .ok_or(overflow_refusal())?;
    }

    let lengths = [
        part_payloads_len,
        parts
            .len()
            .checked_mul(PART_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
        text_payloads_len,
        texts
            .len()
            .checked_mul(TEXT_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
        node_lits_len,
        node_roles_len,
        nodes
            .len()
            .checked_mul(NODE_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
        slots
            .len()
            .checked_mul(SLOT_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
        meta_payloads_len,
        metas
            .len()
            .checked_mul(META_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
        row_residuals_len,
        rows.len()
            .checked_mul(ROW_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
        endpoints
            .len()
            .checked_mul(ENDPOINT_RECORD_BYTES)
            .ok_or(overflow_refusal())?,
    ];

    let _ = store_bytes;
    let mut cursor = FIXED_PREFIX_BYTES
        .checked_add(binding_len)
        .ok_or(overflow_refusal())?;
    let mut sections = [(0_u32, 0_u32); SECTION_COUNT];
    for (idx, len) in lengths.into_iter().enumerate() {
        let off_u32 = to_u32_refused(cursor)?;
        let len_u32 = to_u32_refused(len)?;
        sections[idx] = (off_u32, len_u32);
        cursor = cursor.checked_add(len).ok_or(overflow_refusal())?;
    }
    let _ = to_u32_refused(cursor)?;
    Ok(SealLayout {
        binding_len,
        sections,
        total_len: cursor,
    })
}

/// Write the header, directory, binding metadata, and all 13 sections into `out`.
///
/// # Errors
///
/// Returns [`Refused`] when any length or offset overflows `u32` or `out` refuses admission.
fn write_sealed_region(
    number: usize,
    store: &super::region::Store,
    binding: &HistoryBinding,
    effective_field_id: Option<i32>,
    layout: &SealLayout,
    out: &mut TrackedVec<u8>,
    charge: &mut Charge,
) -> Result<(), Refused> {
    let region_u64 = u64::try_from(number).map_err(|_| overflow_refusal())?;
    let binding_off = to_u32_refused(FIXED_PREFIX_BYTES)?;
    let binding_len = to_u32_refused(layout.binding_len)?;

    out.extend_from_slice(charge, REGION_MAGIC)?;
    out.extend_from_slice(charge, &REGION_VERSION.to_le_bytes())?;
    out.extend_from_slice(charge, &region_u64.to_le_bytes())?;
    out.extend_from_slice(charge, &binding_off.to_le_bytes())?;
    out.extend_from_slice(charge, &binding_len.to_le_bytes())?;

    for (off, len) in layout.sections {
        out.extend_from_slice(charge, &off.to_le_bytes())?;
        out.extend_from_slice(charge, &len.to_le_bytes())?;
    }

    encode_binding_into(binding, effective_field_id, out, charge)?;

    let bytes = store.bytes_slice();
    let parts = store.parts_slice();
    let texts = store.texts_slice();
    let nodes = store.nodes_slice();
    let slots = store.slots_slice();
    let metas = store.metas_slice();
    let rows = store.rows();
    let endpoints = store.endpoints_slice();

    // 0: part_payloads
    for part in parts {
        out.extend_from_slice(charge, &bytes[part.bytes.range()])?;
    }

    // 1: parts_table
    let mut part_payload_off = 0_u32;
    let mut texts_cursor = 0_u32;
    for part in parts {
        let payload_len = to_u32_refused(part.bytes.len())?;
        let text_count = to_u32_refused(part.texts.len())?;
        out.extend_from_slice(charge, &part_payload_off.to_le_bytes())?;
        out.extend_from_slice(charge, &payload_len.to_le_bytes())?;
        out.extend_from_slice(charge, &part.repr.to_le_bytes())?;
        out.push(charge, part.kind.tag())?;
        out.extend_from_slice(charge, &texts_cursor.to_le_bytes())?;
        out.extend_from_slice(charge, &text_count.to_le_bytes())?;
        part_payload_off = part_payload_off
            .checked_add(payload_len)
            .ok_or(overflow_refusal())?;
        texts_cursor = texts_cursor
            .checked_add(text_count)
            .ok_or(overflow_refusal())?;
    }

    // 2: text_payloads (only escaped text)
    for part in parts {
        for span in &texts[part.texts.range()] {
            if !(span.start >= part.bytes.start && span.end <= part.bytes.end) {
                out.extend_from_slice(charge, &bytes[span.range()])?;
            }
        }
    }

    // 3: texts_table (zero duplication for unescaped text: source = 0 points inside part_payloads)
    let mut part_off = 0_u32;
    let mut escaped_off = 0_u32;
    for part in parts {
        for span in &texts[part.texts.range()] {
            let span_len = to_u32_refused(span.len())?;
            if span.start >= part.bytes.start && span.end <= part.bytes.end {
                let rel = to_u32_refused(span.start - part.bytes.start)?;
                let off = part_off.checked_add(rel).ok_or(overflow_refusal())?;
                out.push(charge, TEXT_SOURCE_PART_PAYLOAD)?;
                out.extend_from_slice(charge, &off.to_le_bytes())?;
                out.extend_from_slice(charge, &span_len.to_le_bytes())?;
            } else {
                out.push(charge, TEXT_SOURCE_TEXT_PAYLOAD)?;
                out.extend_from_slice(charge, &escaped_off.to_le_bytes())?;
                out.extend_from_slice(charge, &span_len.to_le_bytes())?;
                escaped_off = escaped_off
                    .checked_add(span_len)
                    .ok_or(overflow_refusal())?;
            }
        }
        part_off = part_off
            .checked_add(to_u32_refused(part.bytes.len())?)
            .ok_or(overflow_refusal())?;
    }

    // 4: node_literals
    for node in nodes {
        out.extend_from_slice(charge, &bytes[node.lits.range()])?;
    }

    // 5: node_roles
    for node in nodes {
        if let Some(role) = node.role {
            out.extend_from_slice(charge, &bytes[role.range()])?;
        }
    }

    // 6: nodes_table
    let mut lits_off = 0_u32;
    let mut roles_off = 0_u32;
    let mut slots_cursor = 0_u32;
    for node in nodes {
        let depth = to_u32_refused(node.depth)?;
        let prefix_len = u64::try_from(node.prefix_len).map_err(|_| overflow_refusal())?;
        let lits_len = to_u32_refused(node.lits.len())?;
        let slots_len = to_u32_refused(node.slots.len())?;
        let (has_role, role_off, role_len) = match node.role {
            Some(role) => (1_u8, roles_off, to_u32_refused(role.len())?),
            None => (0_u8, 0_u32, 0_u32),
        };
        out.extend_from_slice(charge, &node.parent.to_le_bytes())?;
        out.extend_from_slice(charge, &node.repr.to_le_bytes())?;
        out.extend_from_slice(charge, &depth.to_le_bytes())?;
        out.extend_from_slice(charge, &prefix_len.to_le_bytes())?;
        out.extend_from_slice(charge, &lits_off.to_le_bytes())?;
        out.extend_from_slice(charge, &lits_len.to_le_bytes())?;
        out.extend_from_slice(charge, &slots_cursor.to_le_bytes())?;
        out.extend_from_slice(charge, &slots_len.to_le_bytes())?;
        out.push(charge, has_role)?;
        out.extend_from_slice(charge, &role_off.to_le_bytes())?;
        out.extend_from_slice(charge, &role_len.to_le_bytes())?;

        lits_off = lits_off.checked_add(lits_len).ok_or(overflow_refusal())?;
        roles_off = roles_off.checked_add(role_len).ok_or(overflow_refusal())?;
        slots_cursor = slots_cursor
            .checked_add(slots_len)
            .ok_or(overflow_refusal())?;
    }

    // 7: slots_table
    for slot in slots {
        out.extend_from_slice(charge, &to_u32_refused(slot.at)?.to_le_bytes())?;
        out.extend_from_slice(charge, &slot.part.to_le_bytes())?;
    }

    // 8: meta_payloads
    for meta in metas {
        out.extend_from_slice(charge, &bytes[meta.bytes.range()])?;
    }

    // 9: metas_table
    let mut meta_off = 0_u32;
    for meta in metas {
        let meta_len = to_u32_refused(meta.bytes.len())?;
        out.extend_from_slice(charge, &meta_off.to_le_bytes())?;
        out.extend_from_slice(charge, &meta_len.to_le_bytes())?;
        meta_off = meta_off.checked_add(meta_len).ok_or(overflow_refusal())?;
    }

    // 10: row_residuals
    for row in rows {
        out.extend_from_slice(charge, &bytes[row.residual.range()])?;
    }

    // 11: rows_table
    let mut residual_off = 0_u32;
    let mut endpoints_cursor = 0_u32;
    for row in rows {
        let row_index = u64::try_from(row.index).map_err(|_| overflow_refusal())?;
        let residual_len = to_u32_refused(row.residual.len())?;
        let endpoints_len = to_u32_refused(row.endpoints.len())?;
        out.extend_from_slice(charge, &row_index.to_le_bytes())?;
        out.extend_from_slice(charge, &row.meta.to_le_bytes())?;
        out.extend_from_slice(charge, &residual_off.to_le_bytes())?;
        out.extend_from_slice(charge, &residual_len.to_le_bytes())?;
        out.extend_from_slice(charge, &endpoints_cursor.to_le_bytes())?;
        out.extend_from_slice(charge, &endpoints_len.to_le_bytes())?;
        residual_off = residual_off
            .checked_add(residual_len)
            .ok_or(overflow_refusal())?;
        endpoints_cursor = endpoints_cursor
            .checked_add(endpoints_len)
            .ok_or(overflow_refusal())?;
    }

    // 12: endpoints_table
    for endpoint in endpoints {
        let field_tag = u8::try_from(endpoint.field)
            .ok()
            .and_then(LogicalField::from_tag)
            .ok_or(overflow_refusal())?
            .tag();
        out.push(charge, field_tag)?;
        out.extend_from_slice(charge, &endpoint.node.to_le_bytes())?;
        out.extend_from_slice(charge, &to_u32_refused(endpoint.at)?.to_le_bytes())?;
    }

    Ok(())
}

/// Decoded part entry from `parts_table`.
#[derive(Clone, Copy, Debug)]
pub(super) struct PartRecord {
    /// Offset in `part_payloads`.
    payload_off: usize,
    /// Byte length in `part_payloads`.
    payload_len: usize,
    /// Recorded part kind.
    pub(super) kind: Kind,
    /// First entry index in `texts_table`.
    pub(super) texts_start: usize,
    /// Number of entries in `texts_table`.
    pub(super) texts_len: usize,
}

/// Decoded text entry from `texts_table`.
#[derive(Clone, Copy, Debug)]
struct TextRecord {
    /// `TEXT_SOURCE_PART_PAYLOAD` (0) or `TEXT_SOURCE_TEXT_PAYLOAD` (1).
    source: u8,
    /// Byte offset inside the selected payload section.
    offset: usize,
    /// Byte length of the UTF-8 text.
    len: usize,
}

/// Decoded prefix node entry from `nodes_table`.
#[derive(Clone, Copy, Debug)]
pub(super) struct NodeRecord {
    /// Parent node index, or `NONE`.
    parent: u32,
    /// 1-based message depth.
    pub(super) depth: usize,
    /// Total encoded bytes from root through this node.
    prefix_len: usize,
    /// Offset in `node_literals`.
    lits_off: usize,
    /// Byte length in `node_literals`.
    lits_len: usize,
    /// First entry index in `slots_table`.
    pub(super) slots_start: usize,
    /// Number of entries in `slots_table`.
    pub(super) slots_len: usize,
    /// Optional role span `(offset, len)` inside `node_roles`.
    role: Option<(usize, usize)>,
}

/// Decoded slot entry from `slots_table`.
#[derive(Clone, Copy, Debug)]
pub(super) struct SlotRecord {
    /// Literal byte offset in the owning node before this part.
    at: usize,
    /// Interned part id.
    pub(super) part: u32,
}

/// Decoded committed row entry from `rows_table`.
#[derive(Clone, Copy, Debug)]
pub(super) struct RowRecord {
    /// Original batch row index.
    pub(super) index: usize,
    /// Interned metadata dictionary id.
    meta_id: usize,
    /// Offset in `row_residuals`.
    residual_off: usize,
    /// Byte length in `row_residuals`.
    residual_len: usize,
    /// First entry index in `endpoints_table`.
    pub(super) endpoints_start: usize,
    /// Number of entries in `endpoints_table`.
    pub(super) endpoints_len: usize,
}

/// Decoded endpoint entry from `endpoints_table`.
#[derive(Clone, Copy, Debug)]
pub(super) struct EndpointRecord {
    /// Bound logical field.
    pub(super) field: LogicalField,
    /// Last message node of this history.
    pub(super) node: u32,
    /// Cut offset within the row's residual bytes.
    at: usize,
}

/// Borrowed view over one self-contained sealed history region.
///
/// Opening validates the header, magic/version, binding compatibility without heap allocation,
/// contiguous non-overlapping section directory bounds, fixed-record table alignment, and
/// complete packed payload partitions without touching neighbor regions. Every accessed row,
/// endpoint, node, parent link, slot, part payload range, text span, and metadata slice is
/// bounds- and invariant-checked.
#[derive(Clone, Debug)]
pub struct ReopenedRegion<'a> {
    /// Entire serialized region bytes.
    bytes: &'a [u8],
    /// Region ordinal recorded in the header.
    region: usize,
    /// Borrowed caller binding validated against the region header.
    binding: &'a HistoryBinding,
    /// Stamped `PARQUET:field_id` recorded in the region header, if any.
    recorded_field_id: Option<i32>,
    /// Exact byte ranges of each section inside `bytes`.
    section_ranges: [Range<usize>; SECTION_COUNT],
    /// `part_payloads` slice.
    part_payloads: &'a [u8],
    /// `parts_table` slice.
    parts_table: &'a [u8],
    /// `text_payloads` slice.
    text_payloads: &'a [u8],
    /// `texts_table` slice.
    texts_table: &'a [u8],
    /// `node_literals` slice.
    node_literals: &'a [u8],
    /// `node_roles` slice.
    node_roles: &'a [u8],
    /// `nodes_table` slice.
    nodes_table: &'a [u8],
    /// `slots_table` slice.
    slots_table: &'a [u8],
    /// `meta_payloads` slice.
    meta_payloads: &'a [u8],
    /// `metas_table` slice.
    metas_table: &'a [u8],
    /// `row_residuals` slice.
    row_residuals: &'a [u8],
    /// `rows_table` slice.
    rows_table: &'a [u8],
    /// `endpoints_table` slice.
    endpoints_table: &'a [u8],
}

impl<'a> ReopenedRegion<'a> {
    /// Open and validate a single sealed region from `bytes` against `binding`.
    ///
    /// Releases any stale escaped-text allocation on `work` on entry before validating the header,
    /// encoded binding (with zero heap allocations), contiguous section directory, and packed
    /// payload partitions.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] when `work` is cancelled,
    /// [`HistoryError::Input`] when the region's recorded binding differs from `binding`,
    /// and [`HistoryError::Corrupt`] when header, magic, version, binding encoding, section
    /// bounds, table alignments, or packed payload partitions are invalid.
    pub fn open(
        bytes: &'a [u8],
        binding: &'a HistoryBinding,
        work: &mut HistoryWork,
    ) -> Result<Self, HistoryError> {
        work.release_escapes();
        work.check_cancelled(0)?;
        if bytes.len() < FIXED_PREFIX_BYTES {
            return Err(corrupt(0, "truncated region header"));
        }
        if &bytes[0..4] != REGION_MAGIC {
            return Err(corrupt(0, "bad region magic"));
        }
        let version = u32_at(bytes, 4, 0, "region version")?;
        if version != REGION_VERSION {
            return Err(corrupt(0, "unsupported region version"));
        }
        let region_u64 = u64_at(bytes, 8, 0, "region number")?;
        let region = usize::try_from(region_u64).map_err(|_| corrupt(0, "region number"))?;

        let binding_off = usize::try_from(u32_at(bytes, 16, region, "binding offset")?)
            .map_err(|_| corrupt(region, "binding offset"))?;
        let binding_len = usize::try_from(u32_at(bytes, 20, region, "binding len")?)
            .map_err(|_| corrupt(region, "binding len"))?;
        let binding_end = binding_off
            .checked_add(binding_len)
            .ok_or_else(|| corrupt(region, "binding span overflow"))?;
        if binding_off != FIXED_PREFIX_BYTES || binding_end > bytes.len() {
            return Err(corrupt(region, "binding span out of bounds"));
        }
        let recorded_field_id =
            validate_encoded_binding(&bytes[binding_off..binding_end], binding, region)?;

        let mut section_ranges = std::array::from_fn(|_| 0..0);
        let mut cursor = binding_end;
        for (idx, section) in RegionSection::ALL.into_iter().enumerate() {
            let entry_at = HEADER_BYTES + idx * 8;
            let off = usize::try_from(u32_at(bytes, entry_at, region, "section offset")?)
                .map_err(|_| corrupt(region, "section offset"))?;
            let len = usize::try_from(u32_at(bytes, entry_at + 4, region, "section len")?)
                .map_err(|_| corrupt(region, "section len"))?;
            let end = off
                .checked_add(len)
                .ok_or_else(|| corrupt(region, "section end overflow"))?;
            if off != cursor || end > bytes.len() {
                return Err(corrupt(region, "section bounds"));
            }
            if let Some(width) = section.record_bytes()
                && len % width != 0
            {
                return Err(corrupt(region, "misaligned section table"));
            }
            section_ranges[idx] = off..end;
            cursor = end;
        }
        if cursor != bytes.len() {
            return Err(corrupt(region, "trailing bytes after region sections"));
        }

        let slice = |section: RegionSection| &bytes[section_ranges[section as usize].clone()];
        let part_payloads = slice(RegionSection::PartPayloads);
        let parts_table = slice(RegionSection::PartsTable);
        let text_payloads = slice(RegionSection::TextPayloads);
        let texts_table = slice(RegionSection::TextsTable);
        let node_literals = slice(RegionSection::NodeLiterals);
        let node_roles = slice(RegionSection::NodeRoles);
        let nodes_table = slice(RegionSection::NodesTable);
        let slots_table = slice(RegionSection::SlotsTable);
        let meta_payloads = slice(RegionSection::MetaPayloads);
        let metas_table = slice(RegionSection::MetasTable);
        let row_residuals = slice(RegionSection::RowResiduals);
        let rows_table = slice(RegionSection::RowsTable);
        let endpoints_table = slice(RegionSection::EndpointsTable);
        let reopened = Self {
            bytes,
            region,
            binding,
            recorded_field_id,
            section_ranges,
            part_payloads,
            parts_table,
            text_payloads,
            texts_table,
            node_literals,
            node_roles,
            nodes_table,
            slots_table,
            meta_payloads,
            metas_table,
            row_residuals,
            rows_table,
            endpoints_table,
        };
        reopened.validate_packed_sections()?;
        Ok(reopened)
    }

    /// Borrow the caller binding validated for this region.
    #[must_use]
    pub const fn binding(&self) -> &'a HistoryBinding {
        self.binding
    }

    /// Stamped `PARQUET:field_id` recorded in this region's header, if any.
    #[must_use]
    pub const fn containing_field_id(&self) -> Option<i32> {
        self.recorded_field_id
    }

    /// Raw bytes of this reopened region.
    #[must_use]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Validate that every packed table/payload pair forms an exact contiguous, ordered partition
    /// without aliasing, overlaps, gaps, or trailing bytes.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] if any table entry aliases, overlaps, omits bytes, or
    /// violates monotonicity or bounds.
    fn validate_packed_sections(&self) -> Result<(), HistoryError> {
        let part_count = self.parts_table.len() / PART_RECORD_BYTES;
        let total_texts = self.texts_table.len() / TEXT_RECORD_BYTES;
        let mut expected_payload_off = 0_usize;
        let mut expected_texts_start = 0_usize;
        let mut expected_escaped_off = 0_usize;
        for part_idx in 0..part_count {
            let id = u32::try_from(part_idx).map_err(|_| corrupt(self.region, "part count"))?;
            let part = self.part_record(id)?;
            if part.payload_off != expected_payload_off {
                return Err(corrupt(self.region, "non-contiguous part payload range"));
            }
            expected_payload_off = part
                .payload_off
                .checked_add(part.payload_len)
                .ok_or_else(|| corrupt(self.region, "part payload overflow"))?;
            if part.texts_start != expected_texts_start {
                return Err(corrupt(self.region, "non-contiguous part texts range"));
            }
            expected_texts_start = part
                .texts_start
                .checked_add(part.texts_len)
                .ok_or_else(|| corrupt(self.region, "part texts overflow"))?;

            for text_idx in part.texts_start..expected_texts_start {
                let rec = self.text_record(text_idx)?;
                let end = rec
                    .offset
                    .checked_add(rec.len)
                    .ok_or_else(|| corrupt(self.region, "text overflow"))?;
                match rec.source {
                    TEXT_SOURCE_PART_PAYLOAD => {
                        if rec.offset < part.payload_off || end > expected_payload_off {
                            return Err(corrupt(self.region, "text escapes owning part payload"));
                        }
                    }
                    TEXT_SOURCE_TEXT_PAYLOAD => {
                        if rec.offset != expected_escaped_off || end > self.text_payloads.len() {
                            return Err(corrupt(
                                self.region,
                                "non-contiguous escaped text payload range",
                            ));
                        }
                        expected_escaped_off = end;
                    }
                    _ => return Err(corrupt(self.region, "text source")),
                }
            }
        }
        if expected_payload_off != self.part_payloads.len()
            || expected_texts_start != total_texts
            || expected_escaped_off != self.text_payloads.len()
        {
            return Err(corrupt(
                self.region,
                "omitted or trailing part/text payload bytes",
            ));
        }

        let node_count = self.nodes_table.len() / NODE_RECORD_BYTES;
        let total_slots = self.slots_table.len() / SLOT_RECORD_BYTES;
        let mut expected_lits_off = 0_usize;
        let mut expected_roles_off = 0_usize;
        let mut expected_slots_start = 0_usize;
        for node_idx in 0..node_count {
            let id = u32::try_from(node_idx).map_err(|_| corrupt(self.region, "node count"))?;
            let node = self.node_record(id)?;
            if node.lits_off != expected_lits_off {
                return Err(corrupt(self.region, "non-contiguous node literals range"));
            }
            expected_lits_off = node
                .lits_off
                .checked_add(node.lits_len)
                .ok_or_else(|| corrupt(self.region, "node literals overflow"))?;
            if node.slots_start != expected_slots_start {
                return Err(corrupt(self.region, "non-contiguous node slots range"));
            }
            expected_slots_start = node
                .slots_start
                .checked_add(node.slots_len)
                .ok_or_else(|| corrupt(self.region, "node slots overflow"))?;
            if let Some((role_off, role_len)) = node.role {
                if role_off != expected_roles_off {
                    return Err(corrupt(self.region, "non-contiguous node role range"));
                }
                expected_roles_off = role_off
                    .checked_add(role_len)
                    .ok_or_else(|| corrupt(self.region, "node role overflow"))?;
            }
            let mut prev_slot_at = 0_usize;
            for slot_idx in node.slots_start..expected_slots_start {
                let slot = self.slot_record(slot_idx)?;
                if slot.at < prev_slot_at || slot.at > node.lits_len {
                    return Err(corrupt(self.region, "slot literal offset out of order"));
                }
                prev_slot_at = slot.at;
                if (slot.part as usize) >= part_count {
                    return Err(corrupt(self.region, "slot part out of bounds"));
                }
            }
        }
        if expected_lits_off != self.node_literals.len()
            || expected_roles_off != self.node_roles.len()
            || expected_slots_start != total_slots
        {
            return Err(corrupt(
                self.region,
                "omitted or trailing node/slot payload bytes",
            ));
        }

        let meta_count = self.metas_table.len() / META_RECORD_BYTES;
        let mut expected_meta_off = 0_usize;
        for meta_id in 0..meta_count {
            let at = meta_id * META_RECORD_BYTES;
            let off = usize::try_from(u32_at(self.metas_table, at, self.region, "meta off")?)
                .map_err(|_| corrupt(self.region, "meta off"))?;
            let len = usize::try_from(u32_at(self.metas_table, at + 4, self.region, "meta len")?)
                .map_err(|_| corrupt(self.region, "meta len"))?;
            if off != expected_meta_off {
                return Err(corrupt(
                    self.region,
                    "non-contiguous metadata payload range",
                ));
            }
            expected_meta_off = off
                .checked_add(len)
                .ok_or_else(|| corrupt(self.region, "metadata overflow"))?;
            if expected_meta_off > self.meta_payloads.len() {
                return Err(corrupt(self.region, "metadata out of bounds"));
            }
        }
        if expected_meta_off != self.meta_payloads.len() {
            return Err(corrupt(self.region, "omitted or trailing metadata bytes"));
        }

        let row_count = self.row_count();
        let total_endpoints = self.endpoints_table.len() / ENDPOINT_RECORD_BYTES;
        let mut expected_residual_off = 0_usize;
        let mut expected_endpoints_start = 0_usize;
        let mut prev_row_index = None;
        for row_pos in 0..row_count {
            let row = self.row_record(row_pos)?;
            if prev_row_index.is_some_and(|prev| row.index <= prev) {
                return Err(corrupt(self.region, "unsorted or duplicate row index"));
            }
            prev_row_index = Some(row.index);
            if row.meta_id >= meta_count {
                return Err(corrupt(self.region, "row meta id out of bounds"));
            }
            if row.residual_off != expected_residual_off {
                return Err(corrupt(self.region, "non-contiguous row residual range"));
            }
            expected_residual_off = row
                .residual_off
                .checked_add(row.residual_len)
                .ok_or_else(|| corrupt(self.region, "residual overflow"))?;
            if row.endpoints_start != expected_endpoints_start {
                return Err(corrupt(self.region, "non-contiguous row endpoints range"));
            }
            expected_endpoints_start = row
                .endpoints_start
                .checked_add(row.endpoints_len)
                .ok_or_else(|| corrupt(self.region, "endpoints overflow"))?;
            let mut prev_ep_at = 0_usize;
            let mut seen_fields_mask = 0_u8;
            for ep_idx in row.endpoints_start..expected_endpoints_start {
                let ep = self.endpoint_record(ep_idx)?;
                let bit = 1_u8 << ep.field.tag();
                if (seen_fields_mask & bit) != 0 {
                    return Err(corrupt(self.region, "duplicate logical field endpoint"));
                }
                seen_fields_mask |= bit;
                if (ep.node as usize) >= node_count {
                    return Err(corrupt(self.region, "endpoint node out of bounds"));
                }
                if ep.at < prev_ep_at || ep.at > row.residual_len {
                    return Err(corrupt(
                        self.region,
                        "endpoint residual offset out of order",
                    ));
                }
                prev_ep_at = ep.at;
            }
        }
        if expected_residual_off != self.row_residuals.len()
            || expected_endpoints_start != total_endpoints
        {
            return Err(corrupt(
                self.region,
                "omitted or trailing row/endpoint payload bytes",
            ));
        }
        Ok(())
    }

    /// Region number recorded in this region's header.
    #[must_use]
    pub const fn region_number(&self) -> usize {
        self.region
    }

    /// Number of distinct interned parts stored in this region.
    #[must_use]
    pub const fn distinct_parts(&self) -> usize {
        self.parts_table.len() / PART_RECORD_BYTES
    }

    /// Number of committed rows stored in this region.
    #[must_use]
    pub const fn row_count(&self) -> usize {
        self.rows_table.len() / ROW_RECORD_BYTES
    }

    /// Exact byte range of `section` inside the region's byte buffer.
    #[must_use]
    pub fn section_range(&self, section: RegionSection) -> Range<usize> {
        self.section_ranges[section as usize].clone()
    }

    /// Exact byte range of `part_id`'s recorded payload inside the region's byte buffer.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` belongs to another region, is out of
    /// bounds, or names an invalid payload range.
    pub fn part_payload_range(&self, part_id: PartId) -> Result<Range<usize>, HistoryError> {
        let part = self.checked_part(part_id)?;
        let base = self.section_ranges[RegionSection::PartPayloads as usize].start;
        let start = base
            .checked_add(part.payload_off)
            .ok_or_else(|| corrupt(self.region, "part payload range overflow"))?;
        let end = start
            .checked_add(part.payload_len)
            .ok_or_else(|| corrupt(self.region, "part payload range overflow"))?;
        Ok(start..end)
    }

    /// Recorded payload bytes of `part_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` or its payload range is invalid.
    pub fn part_payload(&self, part_id: PartId) -> Result<&'a [u8], HistoryError> {
        let part = self.checked_part(part_id)?;
        let end = part
            .payload_off
            .checked_add(part.payload_len)
            .ok_or_else(|| corrupt(self.region, "part payload overflow"))?;
        self.part_payloads
            .get(part.payload_off..end)
            .ok_or_else(|| corrupt(self.region, "part payload range"))
    }

    /// First eligible UTF-8 text of `part_id`, or `None` when the part holds no eligible text.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id`, its text entry range, payload span, or
    /// UTF-8 encoding is invalid.
    pub fn part_text(&self, part_id: PartId) -> Result<Option<&'a str>, HistoryError> {
        let part = self.checked_part(part_id)?;
        if part.texts_len == 0 {
            return Ok(None);
        }
        let text = self.text_str(part, part.texts_start)?;
        Ok(Some(text))
    }

    /// Last node of the committed history of batch row `row` for `logical_field`, or `None` when
    /// `row` has no committed history for `logical_field` in this region.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the row's endpoints or target node are damaged.
    pub fn endpoint(
        &self,
        row: usize,
        logical_field: LogicalField,
    ) -> Result<Option<NodeId>, HistoryError> {
        let Some(row_pos) = self.find_row_pos(row)? else {
            return Ok(None);
        };
        let record = self.row_record(row_pos)?;
        let mut prev_at = 0_usize;
        let mut matched = None;
        for idx in record.endpoints_start..record.endpoints_start + record.endpoints_len {
            let ep = self.endpoint_record(idx)?;
            if ep.at < prev_at || ep.at > record.residual_len {
                return Err(corrupt(self.region, "endpoint residual offset"));
            }
            prev_at = ep.at;
            if ep.field == logical_field {
                let _ = self.node_record(ep.node)?;
                matched = Some(NodeId {
                    region: self.region,
                    index: ep.node,
                });
            }
        }
        Ok(matched)
    }

    /// Validated parent of `node_id`, or `None` when `node_id` is a history's first message.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `node_id` is invalid, its slots/parts are damaged,
    /// or the parent link violates depth/prefix-length/ordering invariants.
    pub fn parent(&self, node_id: NodeId) -> Result<Option<NodeId>, HistoryError> {
        if node_id.region != self.region {
            return Err(corrupt(self.region, "node region mismatch"));
        }
        let parent = self.validated_parent_index(node_id.index)?;
        Ok(parent.map(|index| NodeId {
            region: self.region,
            index,
        }))
    }

    /// Interned part referenced by `slot` of `node_id`, or `None` when `slot` is past the node's
    /// slots.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `node_id`, its slot range, or the referenced part is
    /// invalid.
    pub fn node_part_target(
        &self,
        node_id: NodeId,
        slot: usize,
    ) -> Result<Option<PartId>, HistoryError> {
        if node_id.region != self.region {
            return Err(corrupt(self.region, "node region mismatch"));
        }
        let node = self.node_record(node_id.index)?;
        if slot >= node.slots_len {
            return Ok(None);
        }
        let slot_rec = self.slot_record(node.slots_start + slot)?;
        let _ = self.part_record(slot_rec.part)?;
        Ok(Some(PartId {
            region: self.region,
            index: slot_rec.part,
        }))
    }

    /// Total prefix bytes of committed histories in this region.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any row, endpoint, or endpoint node is invalid.
    pub fn residual_shared_part_bytes(&self) -> Result<usize, HistoryError> {
        let mut total = 0_usize;
        for row_pos in 0..self.row_count() {
            let record = self.row_record(row_pos)?;
            for idx in record.endpoints_start..record.endpoints_start + record.endpoints_len {
                let ep = self.endpoint_record(idx)?;
                let node = self.node_record(ep.node)?;
                total = total
                    .checked_add(node.prefix_len)
                    .ok_or_else(|| corrupt(self.region, "shared byte total overflow"))?;
            }
        }
        Ok(total)
    }

    /// Exact 4-byte range of `node_id`'s `parent` field inside this region's bytes.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `node_id` is invalid.
    pub fn node_parent_field_range(&self, node_id: NodeId) -> Result<Range<usize>, HistoryError> {
        if node_id.region != self.region {
            return Err(corrupt(self.region, "node region mismatch"));
        }
        let _ = self.node_record(node_id.index)?;
        let base = self.section_ranges[RegionSection::NodesTable as usize].start;
        let start = base + (node_id.index as usize) * NODE_RECORD_BYTES;
        Ok(start..start + 4)
    }

    /// Exact 8-byte `(payload_off, payload_len)` field range of `part_id` inside `parts_table`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` is invalid.
    pub fn part_payload_field_range(&self, part_id: PartId) -> Result<Range<usize>, HistoryError> {
        let _ = self.checked_part(part_id)?;
        let base = self.section_ranges[RegionSection::PartsTable as usize].start;
        let start = base + (part_id.index as usize) * PART_RECORD_BYTES;
        Ok(start..start + 8)
    }

    /// Exact 9-byte record range of `text_index` of `part_id` inside `texts_table`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` or `text_index` is invalid.
    pub fn part_text_entry_range(
        &self,
        part_id: PartId,
        text_index: usize,
    ) -> Result<Range<usize>, HistoryError> {
        let part = self.checked_part(part_id)?;
        if text_index >= part.texts_len {
            return Err(corrupt(self.region, "part text index"));
        }
        let base = self.section_ranges[RegionSection::TextsTable as usize].start;
        let start = base + (part.texts_start + text_index) * TEXT_RECORD_BYTES;
        Ok(start..start + TEXT_RECORD_BYTES)
    }

    /// Exact 9-byte record range of batch row `row`'s `logical_field` endpoint in `endpoints_table`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the row or its endpoints are invalid.
    pub fn row_endpoint_range(
        &self,
        row: usize,
        logical_field: LogicalField,
    ) -> Result<Option<Range<usize>>, HistoryError> {
        let Some(row_pos) = self.find_row_pos(row)? else {
            return Ok(None);
        };
        let record = self.row_record(row_pos)?;
        let base = self.section_ranges[RegionSection::EndpointsTable as usize].start;
        for idx in record.endpoints_start..record.endpoints_start + record.endpoints_len {
            let ep = self.endpoint_record(idx)?;
            if ep.field == logical_field {
                let start = base + idx * ENDPOINT_RECORD_BYTES;
                return Ok(Some(start..start + ENDPOINT_RECORD_BYTES));
            }
        }
        Ok(None)
    }

    /// Reconstruct the Variant `metadata` and `value` Binary columns for all committed rows in
    /// this single region, without any neighbor regions.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when `work.grant` cannot cover the decoded arrays,
    /// [`HistoryError::Corrupt`] when stored links, ranges, or lengths are inconsistent, and
    /// [`HistoryError::Cancelled`] when cancelled.
    pub fn decode_committed(&self, work: &mut HistoryWork) -> Result<DecodedRegion, HistoryError> {
        work.release_escapes();
        let work = &*work;
        let mut parts = 0_usize;
        let mut tick = |count: usize| {
            parts += count;
            work.check_cancelled(parts)
        };
        tick(0)?;

        let row_count = self.row_count();
        let mut charge = work.charge("history region decode");

        let mut row_indices = TrackedVec::new();
        row_indices.reserve_total(&mut charge, row_count)?;

        let mut meta_total = 0_usize;
        let mut value_total = 0_usize;
        let mut prev_index = None;
        for row_pos in 0..row_count {
            tick(0)?;
            let record = self.row_record(row_pos)?;
            if prev_index.is_some_and(|prev| record.index <= prev) {
                return Err(corrupt(self.region, "unsorted or duplicate row index"));
            }
            prev_index = Some(record.index);
            row_indices.push(&mut charge, record.index)?;
            let (meta_len, value_len) = self.row_sizes(row_pos)?;
            meta_total = meta_total
                .checked_add(meta_len)
                .ok_or_else(|| corrupt(self.region, "metadata length overflow"))?;
            value_total = value_total
                .checked_add(value_len)
                .ok_or_else(|| corrupt(self.region, "value length overflow"))?;
        }

        let mut metadata = Output::new(&mut charge, row_count, meta_total)?;
        let mut value = Output::new(&mut charge, row_count, value_total)?;
        for row_pos in 0..row_count {
            tick(0)?;
            let meta = self.row_metadata(row_pos)?;
            metadata.bytes.extend_from_slice(&mut charge, meta)?;
            self.write_row_value(row_pos, &mut value.bytes, &mut charge, &mut tick)?;
            metadata.end_row(&mut charge)?;
            value.end_row(&mut charge)?;
        }

        let metadata_arr = metadata
            .finish()?
            .as_any()
            .downcast_ref::<BinaryArray>()
            .ok_or_else(|| corrupt(self.region, "metadata Binary array"))?
            .clone();
        let value_arr = value
            .finish()?
            .as_any()
            .downcast_ref::<BinaryArray>()
            .ok_or_else(|| corrupt(self.region, "value Binary array"))?
            .clone();

        Ok(DecodedRegion {
            row_indices: row_indices.into_output(),
            metadata: metadata_arr,
            value: value_arr,
        })
    }

    /// Lazily stream every eligible occurrence from this single sealed region.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] when `work` is already cancelled; each yielded item
    /// validates links, ranges, UTF-8, and cancellation.
    pub fn occurrences<'b>(
        &'b self,
        work: &'b mut HistoryWork,
    ) -> Result<RegionOccurrences<'b>, HistoryError> {
        work.release_escapes();
        work.check_cancelled(0)?;
        Ok(RegionOccurrences {
            region: self,
            work,
            walk: RegionWalk::default(),
            parts: 0,
            failed: false,
        })
    }

    /// Validate `row_pos`, its metadata, endpoints, and entire node chains, returning
    /// `(meta_len, reconstructed_value_len)`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the row, metadata, endpoints, or parent chains are invalid.
    pub(super) fn row_sizes(&self, row_pos: usize) -> Result<(usize, usize), HistoryError> {
        let record = self.row_record(row_pos)?;
        let meta = self.meta_bytes(record.meta_id)?;
        let mut value_len = record.residual_len;
        let mut prev_at = 0_usize;
        for idx in record.endpoints_start..record.endpoints_start + record.endpoints_len {
            let ep = self.endpoint_record(idx)?;
            if ep.at < prev_at || ep.at > record.residual_len {
                return Err(corrupt(self.region, "endpoint residual offset"));
            }
            prev_at = ep.at;
            let node = self.node_record(ep.node)?;
            self.validate_chain(ep.node)?;
            value_len = value_len
                .checked_add(node.prefix_len)
                .ok_or_else(|| corrupt(self.region, "row value length overflow"))?;
        }
        Ok((meta.len(), value_len))
    }

    /// Read the validated Variant metadata dictionary slice of `row_pos`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `row_pos` or its metadata reference is invalid.
    pub(super) fn row_metadata(&self, row_pos: usize) -> Result<&'a [u8], HistoryError> {
        let record = self.row_record(row_pos)?;
        self.meta_bytes(record.meta_id)
    }

    /// Reconstruct the Variant `value` bytes of `row_pos` into `out`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when stored links, residuals, or part payloads are invalid,
    /// [`HistoryError::Cancelled`] when `tick` observes cancellation, and [`HistoryError::Resource`]
    /// when `out` cannot grow within `charge`.
    pub(super) fn write_row_value(
        &self,
        row_pos: usize,
        out: &mut TrackedVec<u8>,
        charge: &mut Charge,
        tick: &mut impl FnMut(usize) -> Result<(), HistoryError>,
    ) -> Result<(), HistoryError> {
        let record = self.row_record(row_pos)?;
        let residual = self
            .row_residuals
            .get(record.residual_off..record.residual_off + record.residual_len)
            .ok_or_else(|| corrupt(self.region, "residual"))?;
        let mut from = 0_usize;
        for idx in record.endpoints_start..record.endpoints_start + record.endpoints_len {
            let ep = self.endpoint_record(idx)?;
            let before = residual
                .get(from..ep.at)
                .ok_or_else(|| corrupt(self.region, "endpoint"))?;
            out.extend_from_slice(charge, before)?;
            let node = self.node_record(ep.node)?;
            let start = out.len();
            out.extend_filled(charge, node.prefix_len, 0)?;
            self.fill(ep.node, &mut out[start..], tick)?;
            from = ep.at;
        }
        out.extend_from_slice(charge, &residual[from..])?;
        Ok(())
    }

    /// Reconstruct a history ending at `node_id` into `hole`, walking parents backward.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when parent chains, literals, slots, or part payloads are
    /// inconsistent, and [`HistoryError::Cancelled`] when `tick` observes cancellation.
    fn fill(
        &self,
        node_id: u32,
        hole: &mut [u8],
        tick: &mut impl FnMut(usize) -> Result<(), HistoryError>,
    ) -> Result<(), HistoryError> {
        let mut current = Some(node_id);
        let mut end = hole.len();
        while let Some(id) = current {
            let node = self.node_record(id)?;
            if node.prefix_len != end {
                return Err(corrupt(self.region, "prefix length"));
            }
            let parent = self.validated_parent_index(id)?;
            let chunk_len = self.chunk_len(&node)?;
            tick(node.slots_len)?;
            let start = end
                .checked_sub(chunk_len)
                .ok_or_else(|| corrupt(self.region, "chunk length exceeds prefix"))?;
            let out = &mut hole[start..end];
            let lits = self
                .node_literals
                .get(node.lits_off..node.lits_off + node.lits_len)
                .ok_or_else(|| corrupt(self.region, "literals"))?;
            let (mut written, mut used) = (0_usize, 0_usize);
            for slot_idx in node.slots_start..node.slots_start + node.slots_len {
                let slot = self.slot_record(slot_idx)?;
                let part = self.part_record(slot.part)?;
                let payload = self
                    .part_payloads
                    .get(part.payload_off..part.payload_off + part.payload_len)
                    .ok_or_else(|| corrupt(self.region, "part"))?;
                let literal = lits
                    .get(used..slot.at)
                    .ok_or_else(|| corrupt(self.region, "slot"))?;
                out[written..written + literal.len()].copy_from_slice(literal);
                written += literal.len();
                out[written..written + payload.len()].copy_from_slice(payload);
                written += payload.len();
                used = slot.at;
            }
            let rest = lits
                .get(used..)
                .ok_or_else(|| corrupt(self.region, "slot"))?;
            out[written..].copy_from_slice(rest);
            end = start;
            current = parent;
        }
        if end == 0 {
            Ok(())
        } else {
            Err(corrupt(self.region, "history length"))
        }
    }

    /// Validate the full parent chain and every slot/part range from `node_id` back to root.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any node, slot, part, or parent link is invalid.
    fn validate_chain(&self, node_id: u32) -> Result<(), HistoryError> {
        let mut current = Some(node_id);
        while let Some(id) = current {
            current = self.validated_parent_index(id)?;
        }
        Ok(())
    }

    /// Validate `id`'s node, slots, parts, and parent link, returning the parent index.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the node or parent invariants fail.
    pub(super) fn validated_parent_index(&self, id: u32) -> Result<Option<u32>, HistoryError> {
        let node = self.node_record(id)?;
        let chunk = self.chunk_len(&node)?;
        if node.parent == NONE {
            return if node.depth == 1 && node.prefix_len == chunk {
                Ok(None)
            } else {
                Err(corrupt(self.region, "first message has a prefix"))
            };
        }
        let parent = self.node_record(node.parent)?;
        let consistent = node.parent < id
            && parent.depth.checked_add(1) == Some(node.depth)
            && parent.prefix_len.checked_add(chunk) == Some(node.prefix_len);
        consistent
            .then_some(Some(node.parent))
            .ok_or_else(|| corrupt(self.region, "parent link"))
    }

    /// Byte length of `node`'s single message chunk, validating all slots and parts.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any slot offset, part id, or total length overflows
    /// or violates bounds.
    fn chunk_len(&self, node: &NodeRecord) -> Result<usize, HistoryError> {
        let mut total = node.lits_len;
        let mut prev_at = 0_usize;
        for slot_idx in node.slots_start..node.slots_start + node.slots_len {
            let slot = self.slot_record(slot_idx)?;
            if slot.at < prev_at || slot.at > node.lits_len {
                return Err(corrupt(self.region, "slot"));
            }
            prev_at = slot.at;
            let part = self.part_record(slot.part)?;
            total = total
                .checked_add(part.payload_len)
                .ok_or_else(|| corrupt(self.region, "chunk length overflow"))?;
        }
        Ok(total)
    }

    /// Binary search `rows_table` for batch row `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any inspected row record is invalid.
    fn find_row_pos(&self, row: usize) -> Result<Option<usize>, HistoryError> {
        let count = self.row_count();
        let mut lo = 0_usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_row = self.row_record(mid)?.index;
            match mid_row.cmp(&row) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(mid)),
            }
        }
        Ok(None)
    }

    /// Validate and decode committed row record `row_pos`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `row_pos`, its residual slice, or endpoint slice is
    /// invalid or empty.
    pub(super) fn row_record(&self, row_pos: usize) -> Result<RowRecord, HistoryError> {
        let at = row_pos
            .checked_mul(ROW_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "row table offset"))?;
        if at + ROW_RECORD_BYTES > self.rows_table.len() {
            return Err(corrupt(self.region, "missing row"));
        }
        let index = usize::try_from(u64_at(self.rows_table, at, self.region, "row index")?)
            .map_err(|_| corrupt(self.region, "row index"))?;
        let meta_id = usize::try_from(u32_at(self.rows_table, at + 8, self.region, "row meta")?)
            .map_err(|_| corrupt(self.region, "row meta"))?;
        let residual_off = usize::try_from(u32_at(
            self.rows_table,
            at + 12,
            self.region,
            "residual off",
        )?)
        .map_err(|_| corrupt(self.region, "residual off"))?;
        let residual_len = usize::try_from(u32_at(
            self.rows_table,
            at + 16,
            self.region,
            "residual len",
        )?)
        .map_err(|_| corrupt(self.region, "residual len"))?;
        let endpoints_start = usize::try_from(u32_at(
            self.rows_table,
            at + 20,
            self.region,
            "endpoints start",
        )?)
        .map_err(|_| corrupt(self.region, "endpoints start"))?;
        let endpoints_len = usize::try_from(u32_at(
            self.rows_table,
            at + 24,
            self.region,
            "endpoints len",
        )?)
        .map_err(|_| corrupt(self.region, "endpoints len"))?;

        let residual_end = residual_off
            .checked_add(residual_len)
            .ok_or_else(|| corrupt(self.region, "residual overflow"))?;
        if residual_end > self.row_residuals.len() {
            return Err(corrupt(self.region, "residual"));
        }
        if endpoints_len == 0 {
            return Err(corrupt(self.region, "empty endpoints"));
        }
        let endpoints_end = endpoints_start
            .checked_add(endpoints_len)
            .ok_or_else(|| corrupt(self.region, "endpoints overflow"))?;
        if endpoints_end > self.endpoints_table.len() / ENDPOINT_RECORD_BYTES {
            return Err(corrupt(self.region, "endpoints"));
        }
        Ok(RowRecord {
            index,
            meta_id,
            residual_off,
            residual_len,
            endpoints_start,
            endpoints_len,
        })
    }

    /// Validate and decode endpoint record `index`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `index`, field tag, or offset is invalid or disallowed
    /// by `self.binding`.
    pub(super) fn endpoint_record(&self, index: usize) -> Result<EndpointRecord, HistoryError> {
        let at = index
            .checked_mul(ENDPOINT_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "endpoint offset"))?;
        if at + ENDPOINT_RECORD_BYTES > self.endpoints_table.len() {
            return Err(corrupt(self.region, "endpoints"));
        }
        let field = LogicalField::from_tag(self.endpoints_table[at])
            .filter(|field| self.binding.contains_logical_field(*field))
            .ok_or_else(|| corrupt(self.region, "field"))?;
        let node = u32_at(self.endpoints_table, at + 1, self.region, "endpoint node")?;
        let res_at = usize::try_from(u32_at(
            self.endpoints_table,
            at + 5,
            self.region,
            "endpoint residual offset",
        )?)
        .map_err(|_| corrupt(self.region, "endpoint residual offset"))?;
        Ok(EndpointRecord {
            field,
            node,
            at: res_at,
        })
    }

    /// Validate and decode node record `id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `id`, depth, literals, slots, or role UTF-8 is invalid.
    pub(super) fn node_record(&self, id: u32) -> Result<NodeRecord, HistoryError> {
        let at = (id as usize)
            .checked_mul(NODE_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "missing node"))?;
        if at + NODE_RECORD_BYTES > self.nodes_table.len() {
            return Err(corrupt(self.region, "missing node"));
        }
        let parent = u32_at(self.nodes_table, at, self.region, "node parent")?;
        let _repr = u32_at(self.nodes_table, at + 4, self.region, "node repr")?;
        let depth = usize::try_from(u32_at(self.nodes_table, at + 8, self.region, "node depth")?)
            .map_err(|_| corrupt(self.region, "node depth"))?;
        if depth == 0 {
            return Err(corrupt(self.region, "node depth"));
        }
        let prefix_len = usize::try_from(u64_at(
            self.nodes_table,
            at + 12,
            self.region,
            "prefix len",
        )?)
        .map_err(|_| corrupt(self.region, "prefix len"))?;
        let lits_off = usize::try_from(u32_at(self.nodes_table, at + 20, self.region, "lits off")?)
            .map_err(|_| corrupt(self.region, "lits off"))?;
        let lits_len = usize::try_from(u32_at(self.nodes_table, at + 24, self.region, "lits len")?)
            .map_err(|_| corrupt(self.region, "lits len"))?;
        let slots_start = usize::try_from(u32_at(
            self.nodes_table,
            at + 28,
            self.region,
            "slots start",
        )?)
        .map_err(|_| corrupt(self.region, "slots start"))?;
        let slots_len =
            usize::try_from(u32_at(self.nodes_table, at + 32, self.region, "slots len")?)
                .map_err(|_| corrupt(self.region, "slots len"))?;
        let has_role = self.nodes_table[at + 36];
        let role_off = usize::try_from(u32_at(self.nodes_table, at + 37, self.region, "role off")?)
            .map_err(|_| corrupt(self.region, "role off"))?;
        let role_len = usize::try_from(u32_at(self.nodes_table, at + 41, self.region, "role len")?)
            .map_err(|_| corrupt(self.region, "role len"))?;

        let lits_end = lits_off
            .checked_add(lits_len)
            .ok_or_else(|| corrupt(self.region, "literals"))?;
        if lits_end > self.node_literals.len() {
            return Err(corrupt(self.region, "literals"));
        }
        let slots_end = slots_start
            .checked_add(slots_len)
            .ok_or_else(|| corrupt(self.region, "slots"))?;
        if slots_end > self.slots_table.len() / SLOT_RECORD_BYTES {
            return Err(corrupt(self.region, "slots"));
        }
        let role = match has_role {
            0 => None,
            1 => {
                let role_end = role_off
                    .checked_add(role_len)
                    .ok_or_else(|| corrupt(self.region, "role"))?;
                let bytes = self
                    .node_roles
                    .get(role_off..role_end)
                    .ok_or_else(|| corrupt(self.region, "role"))?;
                std::str::from_utf8(bytes).map_err(|_| corrupt(self.region, "role utf8"))?;
                Some((role_off, role_len))
            }
            _ => return Err(corrupt(self.region, "role flag")),
        };

        Ok(NodeRecord {
            parent,
            depth,
            prefix_len,
            lits_off,
            lits_len,
            slots_start,
            slots_len,
            role,
        })
    }

    /// Validate and decode slot record `index`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `index` is out of bounds or malformed.
    pub(super) fn slot_record(&self, index: usize) -> Result<SlotRecord, HistoryError> {
        let at = index
            .checked_mul(SLOT_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "slots"))?;
        if at + SLOT_RECORD_BYTES > self.slots_table.len() {
            return Err(corrupt(self.region, "slots"));
        }
        let slot_at = usize::try_from(u32_at(self.slots_table, at, self.region, "slot at")?)
            .map_err(|_| corrupt(self.region, "slot at"))?;
        let part = u32_at(self.slots_table, at + 4, self.region, "slot part")?;
        Ok(SlotRecord { at: slot_at, part })
    }

    /// Check `part_id` belongs to this region and return its validated record.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` belongs to another region or is out of bounds.
    fn checked_part(&self, part_id: PartId) -> Result<PartRecord, HistoryError> {
        if part_id.region != self.region {
            return Err(corrupt(self.region, "part region mismatch"));
        }
        self.part_record(part_id.index)
    }

    /// Validate and decode part record `id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `id`, kind tag, payload range, or text span is invalid.
    pub(super) fn part_record(&self, id: u32) -> Result<PartRecord, HistoryError> {
        let at = (id as usize)
            .checked_mul(PART_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "part"))?;
        if at + PART_RECORD_BYTES > self.parts_table.len() {
            return Err(corrupt(self.region, "part"));
        }
        let payload_off = usize::try_from(u32_at(self.parts_table, at, self.region, "part off")?)
            .map_err(|_| corrupt(self.region, "part off"))?;
        let payload_len =
            usize::try_from(u32_at(self.parts_table, at + 4, self.region, "part len")?)
                .map_err(|_| corrupt(self.region, "part len"))?;
        let _repr = u32_at(self.parts_table, at + 8, self.region, "part repr")?;
        let kind = Kind::from_tag(self.parts_table[at + 12])
            .ok_or_else(|| corrupt(self.region, "part kind"))?;
        let texts_start = usize::try_from(u32_at(
            self.parts_table,
            at + 13,
            self.region,
            "part texts start",
        )?)
        .map_err(|_| corrupt(self.region, "part texts start"))?;
        let texts_len = usize::try_from(u32_at(
            self.parts_table,
            at + 17,
            self.region,
            "part texts len",
        )?)
        .map_err(|_| corrupt(self.region, "part texts len"))?;

        let payload_end = payload_off
            .checked_add(payload_len)
            .ok_or_else(|| corrupt(self.region, "part payload overflow"))?;
        if payload_end > self.part_payloads.len() {
            return Err(corrupt(self.region, "part"));
        }
        let texts_end = texts_start
            .checked_add(texts_len)
            .ok_or_else(|| corrupt(self.region, "text range overflow"))?;
        if texts_end > self.texts_table.len() / TEXT_RECORD_BYTES {
            return Err(corrupt(self.region, "text range"));
        }
        Ok(PartRecord {
            payload_off,
            payload_len,
            kind,
            texts_start,
            texts_len,
        })
    }

    /// Validate and decode text record `text_index`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `text_index` is out of bounds or malformed.
    fn text_record(&self, text_index: usize) -> Result<TextRecord, HistoryError> {
        let at = text_index
            .checked_mul(TEXT_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "text"))?;
        if at + TEXT_RECORD_BYTES > self.texts_table.len() {
            return Err(corrupt(self.region, "text"));
        }
        Ok(TextRecord {
            source: self.texts_table[at],
            offset: usize::try_from(u32_at(self.texts_table, at + 1, self.region, "text off")?)
                .map_err(|_| corrupt(self.region, "text off"))?,
            len: usize::try_from(u32_at(self.texts_table, at + 5, self.region, "text len")?)
                .map_err(|_| corrupt(self.region, "text len"))?,
        })
    }

    /// Validate and resolve text record `text_index` belonging to `part` as UTF-8 `&'a str`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `text_index`, source tag, byte range, or UTF-8 is invalid.
    pub(super) fn text_str(
        &self,
        part: PartRecord,
        text_index: usize,
    ) -> Result<&'a str, HistoryError> {
        let rec = self.text_record(text_index)?;
        let end = rec
            .offset
            .checked_add(rec.len)
            .ok_or_else(|| corrupt(self.region, "text overflow"))?;
        let slice = match rec.source {
            TEXT_SOURCE_PART_PAYLOAD => {
                let part_end = part.payload_off + part.payload_len;
                if rec.offset < part.payload_off || end > part_end {
                    return Err(corrupt(self.region, "text"));
                }
                self.part_payloads
                    .get(rec.offset..end)
                    .ok_or_else(|| corrupt(self.region, "text"))?
            }
            TEXT_SOURCE_TEXT_PAYLOAD => self
                .text_payloads
                .get(rec.offset..end)
                .ok_or_else(|| corrupt(self.region, "text"))?,
            _ => return Err(corrupt(self.region, "text source")),
        };
        std::str::from_utf8(slice).map_err(|_| corrupt(self.region, "text"))
    }

    /// Validate and return metadata bytes `meta_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `meta_id` or its payload range is out of bounds.
    fn meta_bytes(&self, meta_id: usize) -> Result<&'a [u8], HistoryError> {
        let at = meta_id
            .checked_mul(META_RECORD_BYTES)
            .ok_or_else(|| corrupt(self.region, "metadata"))?;
        if at + META_RECORD_BYTES > self.metas_table.len() {
            return Err(corrupt(self.region, "metadata"));
        }
        let off = usize::try_from(u32_at(self.metas_table, at, self.region, "meta off")?)
            .map_err(|_| corrupt(self.region, "meta off"))?;
        let len = usize::try_from(u32_at(self.metas_table, at + 4, self.region, "meta len")?)
            .map_err(|_| corrupt(self.region, "meta len"))?;
        let end = off
            .checked_add(len)
            .ok_or_else(|| corrupt(self.region, "metadata overflow"))?;
        self.meta_payloads
            .get(off..end)
            .ok_or_else(|| corrupt(self.region, "metadata"))
    }

    /// Validate and resolve `role` of `node` as UTF-8 `&'a str`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the role byte range or UTF-8 is invalid.
    pub(super) fn role_str(&self, node: &NodeRecord) -> Result<Option<&'a str>, HistoryError> {
        node.role
            .map(|(off, len)| {
                let bytes = self
                    .node_roles
                    .get(off..off + len)
                    .ok_or_else(|| corrupt(self.region, "role"))?;
                std::str::from_utf8(bytes).map_err(|_| corrupt(self.region, "role utf8"))
            })
            .transpose()
    }
}

/// Cursor for lazy occurrence traversal across one [`ReopenedRegion`].
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct RegionWalk {
    /// Current row ordinal inside `rows_table`.
    row: usize,
    /// Current endpoint offset within the row's endpoints.
    endpoint: usize,
    /// Active node index, or `None` before the endpoint's last node is loaded.
    node: Option<u32>,
    /// Current slot offset within the node's slots.
    slot: usize,
    /// Current text offset within the slot's part.
    text: usize,
}

impl RegionWalk {
    /// Yield the next occurrence from `region`, or `None` once all committed rows are exhausted.
    ///
    /// # Errors
    ///
    /// Yields `Some(Err(...))` with [`HistoryError::Cancelled`] once the caller cancels (checked
    /// once per part read) or [`HistoryError::Corrupt`] if a stored row, endpoint, node, slot,
    /// part, role, or UTF-8 text span is invalid.
    pub(super) fn next<'a>(
        &mut self,
        region: &ReopenedRegion<'a>,
        work: &HistoryWork,
        parts: &mut usize,
    ) -> Option<Result<Occurrence<'a>, HistoryError>> {
        loop {
            if self.row >= region.row_count() {
                return None;
            }
            let row = match region.row_record(self.row) {
                Ok(row) => row,
                Err(error) => return Some(Err(error)),
            };
            if self.endpoint >= row.endpoints_len {
                self.row += 1;
                self.endpoint = 0;
                self.node = None;
                self.slot = 0;
                self.text = 0;
                continue;
            }
            let endpoint = match region.endpoint_record(row.endpoints_start + self.endpoint) {
                Ok(endpoint) => endpoint,
                Err(error) => return Some(Err(error)),
            };
            let id = *self.node.get_or_insert(endpoint.node);
            let node = match region.node_record(id) {
                Ok(node) => node,
                Err(error) => return Some(Err(error)),
            };
            if self.slot < node.slots_len {
                let slot = match region.slot_record(node.slots_start + self.slot) {
                    Ok(slot) => slot,
                    Err(error) => return Some(Err(error)),
                };
                let part = match region.part_record(slot.part) {
                    Ok(part) => part,
                    Err(error) => return Some(Err(error)),
                };
                if self.text == 0 {
                    *parts += 1;
                    if let Err(error) = work.check_cancelled(*parts) {
                        return Some(Err(error));
                    }
                }
                if self.text < part.texts_len {
                    let text_idx = part.texts_start + self.text;
                    let slot_ordinal = self.slot;
                    self.text += 1;
                    let text = match region.text_str(part, text_idx) {
                        Ok(text) => text,
                        Err(error) => return Some(Err(error)),
                    };
                    let role = match region.role_str(&node) {
                        Ok(role) => role,
                        Err(error) => return Some(Err(error)),
                    };
                    let Some(message) = node.depth.checked_sub(1) else {
                        return Some(Err(corrupt(region.region, "node depth")));
                    };
                    return Some(Ok(Occurrence {
                        row: row.index,
                        field: endpoint.field.name(),
                        role,
                        kind: part.kind.name(),
                        message,
                        part: slot_ordinal,
                        text,
                    }));
                }
                self.slot += 1;
                self.text = 0;
                continue;
            }
            match region.validated_parent_index(id) {
                Ok(Some(parent)) => self.node = Some(parent),
                Ok(None) => {
                    self.endpoint += 1;
                    self.node = None;
                }
                Err(error) => return Some(Err(error)),
            }
            self.slot = 0;
            self.text = 0;
        }
    }
}

/// Lazy iterator over committed occurrences of a single [`ReopenedRegion`].
#[derive(Debug)]
pub struct RegionOccurrences<'a> {
    /// Reopened region being walked.
    region: &'a ReopenedRegion<'a>,
    /// Caller work carrying the cancellation token.
    work: &'a HistoryWork,
    /// Current walk cursor.
    walk: RegionWalk,
    /// Parts read so far, for cancellation reporting.
    parts: usize,
    /// Whether an error terminated the stream.
    failed: bool,
}

impl<'a> Iterator for RegionOccurrences<'a> {
    type Item = Result<Occurrence<'a>, HistoryError>;

    /// Next eligible occurrence from this single sealed region.
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = match self.work.check_cancelled(self.parts) {
            Ok(()) => self.walk.next(self.region, self.work, &mut self.parts),
            Err(error) => Some(Err(error)),
        };
        self.failed = matches!(item, Some(Err(_)));
        item
    }
}

/// Construct a `HistoryError::Corrupt` for `region`.
const fn corrupt(region: usize, detail: &'static str) -> HistoryError {
    HistoryError::Corrupt { region, detail }
}

/// Construct an overflow refusal.
const fn overflow_refusal() -> Refused {
    Refused {
        requested: usize::MAX,
    }
}

/// Convert `value` to `u32` or return an overflow refusal.
///
/// # Errors
///
/// Returns [`Refused`] when `value > u32::MAX`.
fn to_u32_refused(value: usize) -> Result<u32, Refused> {
    u32::try_from(value).map_err(|_| overflow_refusal())
}

/// Read a little-endian `u32` at byte offset `at`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `at..at + 4` is out of bounds.
pub(super) fn u32_at(
    bytes: &[u8],
    at: usize,
    region: usize,
    detail: &'static str,
) -> Result<u32, HistoryError> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| corrupt(region, detail))?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| corrupt(region, detail))?;
    Ok(u32::from_le_bytes(arr))
}

/// Read a little-endian `u64` at byte offset `at`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `at..at + 8` is out of bounds.
pub(super) fn u64_at(
    bytes: &[u8],
    at: usize,
    region: usize,
    detail: &'static str,
) -> Result<u64, HistoryError> {
    let slice = bytes
        .get(at..at + 8)
        .ok_or_else(|| corrupt(region, detail))?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| corrupt(region, detail))?;
    Ok(u64::from_le_bytes(arr))
}

/// Advance `at` by 1 byte.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `at` is out of bounds.
fn read_u8(
    bytes: &[u8],
    at: &mut usize,
    region: usize,
    detail: &'static str,
) -> Result<u8, HistoryError> {
    let value = *bytes.get(*at).ok_or_else(|| corrupt(region, detail))?;
    *at += 1;
    Ok(value)
}

/// Advance `at` by 4 bytes for a little-endian `u32`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `*at..*at + 4` is out of bounds.
fn read_u32(
    bytes: &[u8],
    at: &mut usize,
    region: usize,
    detail: &'static str,
) -> Result<u32, HistoryError> {
    let value = u32_at(bytes, *at, region, detail)?;
    *at += 4;
    Ok(value)
}

/// Advance `at` by 4 bytes for a little-endian `i32`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `*at..*at + 4` is out of bounds.
fn read_i32(
    bytes: &[u8],
    at: &mut usize,
    region: usize,
    detail: &'static str,
) -> Result<i32, HistoryError> {
    let slice = bytes
        .get(*at..*at + 4)
        .ok_or_else(|| corrupt(region, detail))?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| corrupt(region, detail))?;
    *at += 4;
    Ok(i32::from_le_bytes(arr))
}

/// Advance `at` by `len` bytes and return the slice.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `*at..*at + len` overflows or is out of bounds.
fn read_slice<'s>(
    bytes: &'s [u8],
    at: &mut usize,
    len: usize,
    region: usize,
    detail: &'static str,
) -> Result<&'s [u8], HistoryError> {
    let end = at.checked_add(len).ok_or_else(|| corrupt(region, detail))?;
    let slice = bytes.get(*at..end).ok_or_else(|| corrupt(region, detail))?;
    *at = end;
    Ok(slice)
}

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
