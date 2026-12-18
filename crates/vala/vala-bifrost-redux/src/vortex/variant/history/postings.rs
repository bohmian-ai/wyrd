//! Self-contained binary layout and O(1) lazy paged reverse-map reader (`WYHX`)
//! for detached history text posting indexes.
//!
//! Each encoded history text index pairs per-region detached text posting
//! archives (`EncodedTextIndex` / [`ReopenedTextIndex`]) with a compact,
//! page-checksummed reverse mapping over each region's deduplicated prefix tree:
//!
//! - `RegionDir`: fixed 64-byte descriptors per sealed region (paged, 128/page).
//! - `NodeIntervals`: `(ep_lo, ep_hi, message, field_mask)` per prefix node (paged).
//! - `OrderedEndpoints`: DFS Euler-order `(row, field_tag)` endpoints (paged).
//! - `SlotOccSpans`: `(occ_off, occ_len)` per unique region/canonical text slot (paged).
//! - `SlotOccurrences`: distinct `(node_id, part_ordinal, text_ordinal, part_id, role_id, kind)`
//!   structural occurrences per slot without repeating rows or retries (paged).
//! - `RoleDir` & `RoleBytes`: distinct role offsets and 4 KiB CRC32C-guarded UTF-8 pages.
//! - `TextBlobs`: concatenated per-region `EncodedTextIndex` archives.
//! - `CanonicalSection`: optional `EncodedTextIndex` + paged canonical occurrences when
//!   fallback canonical rows exist (`0` bytes when all rows live in sealed regions).
//!
//! [`ReopenedHistoryTextIndex::open`] and [`ReopenedHistoryTextIndex::open_archive`] validate
//! only the bounded fixed header, `analyzer_revision`, O(1) arithmetic section lengths, and
//! header CRC32C with zero allocations and zero iteration over regions, rows, terms, slots,
//! nodes, or occurrences. Every section page is validated lazily with domain-separated CRC32C
//! when first consumed.

use std::ops::Range;

use super::binding::{HistoryBinding, LogicalField, SensitiveField};
use super::search::{CandidateError, Field, PartKind};
use super::sensitive::{meter_input_bytes, next_utf8_chunk};
use crate::vortex::text::{
    ANALYZER_PROFILE, ChargeKind, Charged, ChargedString, Observations, ReopenedTextIndex,
    SearchError, TextWork,
};

/// Constructs a [`SearchError::Corrupt`] value for `WYHX` reverse-map validation errors.
pub(super) fn corrupt_search(detail: impl Into<String>) -> SearchError {
    SearchError::Corrupt {
        detail: detail.into(),
    }
}

/// Magic identifying a detached history text posting + reverse-map archive (`WYHX`).
pub(super) const HISTORY_INDEX_MAGIC: &[u8; 4] = b"WYHX";
/// Current `WYHX` edition.
pub(super) const HISTORY_INDEX_EDITION: u32 = 1;
/// Maximum allowed analyzer revision byte length (bounded O(1) header check).
pub(super) const MAX_ANALYZER_REVISION_BYTES: usize = 256;
/// Maximum allowed serialized sensitive coverage descriptor length (bounded O(1) header check).
pub(super) const MAX_COVERAGE_BYTES: usize = 4096;
/// Number of fixed-size records stored per CRC32C-protected page.
pub(super) const PAGE_RECORDS: usize = 128;
/// Payload chunk size in bytes for paged UTF-8 role byte buffers.
pub(super) const BYTE_PAGE_BYTES: usize = 4096;
/// CRC32C trailer size in bytes on every page and header.
pub(super) const PAGE_CRC_BYTES: usize = 4;
/// Fixed header byte prefix preceding variable `analyzer`, `coverage`, and 4-byte header CRC32C.
pub(super) const FIXED_HEADER_BYTES: usize = 164;
/// Number of contiguous sections indexed in the `WYHX` header.
pub(super) const SECTION_COUNT: usize = 10;
/// Domain-separation tag for `Sensitive` slot-span pages (`SlotOccSpan`).
pub(super) const SENSITIVE_SPAN_TAG: u8 = 10;
/// Domain-separation tag for `Sensitive` shared-slot span pages (`SharedSensSpan`).
pub(super) const SENSITIVE_SHARED_SPAN_TAG: u8 = 11;
/// Scope sentinel identifying `Canonical` text slots inside `SharedSensSpan`.
pub(super) const CANONICAL_SCOPE_ID: u32 = u32::MAX;
/// Sentinel indicating no recorded role on a structural occurrence.
pub(super) const NO_ROLE: u32 = u32::MAX;

/// Byte width of one [`RegionDirEntry`] record.
pub(super) const REGION_DIR_BYTES: usize = 64;
/// Byte width of one [`NodeInterval`] record.
pub(super) const NODE_INTERVAL_BYTES: usize = 13;
/// Byte width of one [`OrderedEndpoint`] record.
pub(super) const ORDERED_ENDPOINT_BYTES: usize = 9;
/// Byte width of one [`SlotOccSpan`] record.
pub(super) const SLOT_OCC_SPAN_BYTES: usize = 8;
/// Byte width of one `SharedSensSpan` record (`scope_id(4)+local_slot(4)+occ_off(4)+occ_len(4)`).
pub(super) const SENSITIVE_SHARED_SPAN_BYTES: usize = 16;
/// Byte width of one [`SlotOccurrence`] record.
pub(super) const SLOT_OCC_BYTES: usize = 21;
/// Byte width of one [`RoleDirEntry`] record.
pub(super) const ROLE_DIR_BYTES: usize = 8;
/// Byte width of one [`CanonicalOccurrence`] record.
pub(super) const CANONICAL_OCC_BYTES: usize = 26;
/// Byte width of one [`SensitiveOccRecord`] record
/// (`row(8)+field(1)+kind(1)+esc(1)+role(4)+msg(4)+part(4)+text_ord(4)+off(4)+len(4)`).
pub(super) const SENSITIVE_OCC_BYTES: usize = 35;

/// Separately addressable sections inside an encoded [`EncodedHistoryText`] archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum HistoryTextSection {
    /// Paged `RegionDirEntry` records.
    RegionDir = 0,
    /// Paged `NodeInterval` records in prefix-tree DFS order.
    NodeIntervals = 1,
    /// Paged `OrderedEndpoint` records in DFS Euler order.
    OrderedEndpoints = 2,
    /// Paged `SlotOccSpan` records mapping unique slot ids to occurrence slices.
    SlotOccSpans = 3,
    /// Paged `SlotOccurrence` structural occurrence records.
    SlotOccurrences = 4,
    /// Paged `RoleDirEntry` string directory records.
    RoleDir = 5,
    /// 4 KiB CRC32C-guarded UTF-8 role byte pages.
    RoleBytes = 6,
    /// Concatenated per-region `EncodedTextIndex` posting archives.
    TextBlobs = 7,
    /// Optional canonical `EncodedTextIndex` + paged `CanonicalOccurrence` records.
    Canonical = 8,
    /// Optional opt-in sensitive `EncodedTextIndex` + paged `SlotOccSpan` + `SensitiveOccurrence`.
    Sensitive = 9,
}

impl HistoryTextSection {
    /// Every section in canonical `WYHX` layout order.
    pub(super) const ALL: [Self; SECTION_COUNT] = [
        Self::RegionDir,
        Self::NodeIntervals,
        Self::OrderedEndpoints,
        Self::SlotOccSpans,
        Self::SlotOccurrences,
        Self::RoleDir,
        Self::RoleBytes,
        Self::TextBlobs,
        Self::Canonical,
        Self::Sensitive,
    ];
}

/// Caller-selected opt-in bitmask controlling which nested tool responses and standalone
/// sensitive trace-owner attributes are extracted and indexed into [`EncodedHistoryText`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryTextOptIn {
    /// 5-bit mask matching the `WYHX` header opt-in byte.
    mask: u8,
}

impl HistoryTextOptIn {
    /// Bit enabling nested `tool_call_response` parts inside `gen_ai.input.messages` / `output.messages`.
    const BIT_NESTED_TOOL_RESPONSE: u8 = 1 << 0;
    /// Bit enabling standalone `gen_ai.system_instructions`.
    const BIT_SYSTEM_INSTRUCTIONS: u8 = 1 << 1;
    /// Bit enabling standalone `gen_ai.tool.call.arguments`.
    const BIT_TOOL_CALL_ARGUMENTS: u8 = 1 << 2;
    /// Bit enabling standalone `gen_ai.tool.call.result`.
    const BIT_TOOL_CALL_RESULT: u8 = 1 << 3;
    /// Bit enabling standalone `gen_ai.retrieval.documents`.
    const BIT_RETRIEVAL_DOCUMENTS: u8 = 1 << 4;
    /// All valid opt-in bits.
    const MASK_ALL: u8 = Self::BIT_NESTED_TOOL_RESPONSE
        | Self::BIT_SYSTEM_INSTRUCTIONS
        | Self::BIT_TOOL_CALL_ARGUMENTS
        | Self::BIT_TOOL_CALL_RESULT
        | Self::BIT_RETRIEVAL_DOCUMENTS;

    /// Default configuration: excludes nested `tool_call_response` and all sensitive fields.
    #[must_use]
    pub const fn none() -> Self {
        Self { mask: 0 }
    }

    /// Enables opt-in indexing for nested `tool_call_response` and all four sensitive fields.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            mask: Self::MASK_ALL,
        }
    }

    /// Sets opt-in indexing for nested `tool_call_response` parts inside ordinary messages.
    #[must_use]
    pub const fn with_nested_tool_response(self, on: bool) -> Self {
        self.with_bit(Self::BIT_NESTED_TOOL_RESPONSE, on)
    }

    /// Sets opt-in indexing for standalone `gen_ai.system_instructions`.
    #[must_use]
    pub const fn with_system_instructions(self, on: bool) -> Self {
        self.with_bit(Self::BIT_SYSTEM_INSTRUCTIONS, on)
    }

    /// Sets opt-in indexing for standalone `gen_ai.tool.call.arguments`.
    #[must_use]
    pub const fn with_tool_call_arguments(self, on: bool) -> Self {
        self.with_bit(Self::BIT_TOOL_CALL_ARGUMENTS, on)
    }

    /// Sets opt-in indexing for standalone `gen_ai.tool.call.result`.
    #[must_use]
    pub const fn with_tool_call_result(self, on: bool) -> Self {
        self.with_bit(Self::BIT_TOOL_CALL_RESULT, on)
    }

    /// Sets opt-in indexing for standalone `gen_ai.retrieval.documents`.
    #[must_use]
    pub const fn with_retrieval_documents(self, on: bool) -> Self {
        self.with_bit(Self::BIT_RETRIEVAL_DOCUMENTS, on)
    }

    /// Whether nested `tool_call_response` parts inside ordinary messages are opted in.
    #[must_use]
    pub const fn nested_tool_response(self) -> bool {
        (self.mask & Self::BIT_NESTED_TOOL_RESPONSE) != 0
    }

    /// Whether standalone `gen_ai.system_instructions` is opted in.
    #[must_use]
    pub const fn system_instructions(self) -> bool {
        (self.mask & Self::BIT_SYSTEM_INSTRUCTIONS) != 0
    }

    /// Whether standalone `gen_ai.tool.call.arguments` is opted in.
    #[must_use]
    pub const fn tool_call_arguments(self) -> bool {
        (self.mask & Self::BIT_TOOL_CALL_ARGUMENTS) != 0
    }

    /// Whether standalone `gen_ai.tool.call.result` is opted in.
    #[must_use]
    pub const fn tool_call_result(self) -> bool {
        (self.mask & Self::BIT_TOOL_CALL_RESULT) != 0
    }

    /// Whether standalone `gen_ai.retrieval.documents` is opted in.
    #[must_use]
    pub const fn retrieval_documents(self) -> bool {
        (self.mask & Self::BIT_RETRIEVAL_DOCUMENTS) != 0
    }

    /// Sets or clears one bit in the opt-in mask.
    const fn with_bit(self, bit: u8, on: bool) -> Self {
        if on {
            Self {
                mask: self.mask | bit,
            }
        } else {
            Self {
                mask: self.mask & !bit,
            }
        }
    }

    /// Encodes flags to a compact 5-bit header mask.
    pub(super) const fn to_mask(self) -> u8 {
        self.mask
    }

    /// Decodes the 5-bit header mask, rejecting reserved upper bits.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if any reserved bit above bit 4 is non-zero.
    pub(super) fn from_mask(mask: u8) -> Result<Self, SearchError> {
        if (mask & !Self::MASK_ALL) != 0 {
            return Err(corrupt_search("invalid history text opt-in mask"));
        }
        Ok(Self { mask })
    }

    /// Whether at least one standalone sensitive attribute is opted in.
    pub(super) const fn has_standalone(self) -> bool {
        (self.mask & !Self::BIT_NESTED_TOOL_RESPONSE) != 0
    }

    /// Whether `field` is enabled in this opt-in configuration.
    pub(super) const fn covers_sensitive(self, field: SensitiveField) -> bool {
        match field {
            SensitiveField::SystemInstructions => self.system_instructions(),
            SensitiveField::ToolCallArguments => self.tool_call_arguments(),
            SensitiveField::ToolCallResult => self.tool_call_result(),
            SensitiveField::RetrievalDocuments => self.retrieval_documents(),
        }
    }
}

/// Optional role string returned by [`ReopenedHistoryTextIndex::role_str`]: zero-copy for
/// single-page roles, [`ChargedString`]-backed for cross-page roles.
pub(super) enum ChargedRole<'a> {
    /// No recorded role.
    None,
    /// Borrowed directly from one verified UTF-8 role page.
    Borrowed(&'a str),
    /// Cross-page UTF-8 role assembled and validated once inside a [`ChargedString`].
    Charged(ChargedString),
}

impl ChargedRole<'_> {
    /// Borrows the verified UTF-8 role as `Option<&str>` without revalidation.
    pub(super) fn as_str(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Borrowed(s) => Some(s),
            Self::Charged(text) => Some(text.as_str()),
        }
    }
}

/// Metadata descriptor for one sealed region stored in `RegionDir`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RegionDirEntry {
    /// Sealed region number from `ReopenedRegion::region_number`.
    pub(super) region_number: u64,
    /// Byte offset of this region's `EncodedTextIndex` inside `TextBlobs`.
    pub(super) text_index_off: u64,
    /// Byte length of this region's `EncodedTextIndex` inside `TextBlobs`.
    pub(super) text_index_len: u64,
    /// Start index in `NodeIntervals`.
    pub(super) node_start: u32,
    /// Number of nodes in this region.
    pub(super) node_count: u32,
    /// Start index in `OrderedEndpoints`.
    pub(super) ep_start: u32,
    /// Number of endpoints in this region.
    pub(super) ep_count: u32,
    /// Start index in `SlotOccSpans`.
    pub(super) slot_start: u32,
    /// Number of unique text slots in this region.
    pub(super) slot_count: u32,
    /// Start index in `SlotOccurrences`.
    pub(super) occ_start: u32,
    /// Number of structural occurrences in this region.
    pub(super) occ_count: u32,
    /// Start index in `RoleDir`.
    pub(super) role_start: u32,
    /// Number of distinct roles in this region.
    pub(super) role_count: u32,
}

/// Half-open DFS Euler endpoint interval `[ep_lo, ep_hi)` for one prefix tree node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NodeInterval {
    /// Inclusive lower bound in the region's `OrderedEndpoints` slice.
    pub(super) ep_lo: u32,
    /// Exclusive upper bound in the region's `OrderedEndpoints` slice.
    pub(super) ep_hi: u32,
    /// Zero-based message ordinal (`depth - 1`).
    pub(super) message: u32,
    /// Bitmask of `LogicalField` tags reachable within `[ep_lo, ep_hi)`.
    pub(super) field_mask: u8,
}

/// One row endpoint placed in DFS Euler order of its target node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OrderedEndpoint {
    /// Original batch row index.
    pub(super) row: u64,
    /// Logical history field tag (`0` = input, `1` = output).
    pub(super) field: LogicalField,
}

/// Half-open range of [`SlotOccurrence`] records owned by one unique text slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotOccSpan {
    /// Region-relative offset into `SlotOccurrences`.
    pub(super) occ_off: u32,
    /// Number of distinct structural occurrences of this unique text slot.
    pub(super) occ_len: u32,
}

/// One structural occurrence of a unique text slot in a region's prefix tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotOccurrence {
    /// Prefix node inside the region.
    pub(super) node_id: u32,
    /// Zero-based part ordinal within that message node.
    pub(super) part_ordinal: u32,
    /// Zero-based text ordinal within that part.
    pub(super) text_ordinal: u32,
    /// Region part index (for lazy excerpt lookup on the winning occurrence only).
    pub(super) part_id: u32,
    /// Region-relative role id or [`NO_ROLE`].
    pub(super) role_id: u32,
    /// Part kind (`Text` or `ToolResponse`).
    pub(super) kind: PartKind,
}

/// Offset and byte length of one interned role string in `RoleBytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RoleDirEntry {
    /// Uncompressed byte offset in `RoleBytes`.
    pub(super) off: u32,
    /// Byte length of the UTF-8 role string.
    pub(super) len: u32,
}

/// One structural occurrence from canonical fallback rows when present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CanonicalOccurrence {
    /// Original batch row index.
    pub(super) row: u64,
    /// Logical history field.
    pub(super) field: LogicalField,
    /// Part kind (`Text` or `ToolResponse`).
    pub(super) kind: PartKind,
    /// Archive-global role id in `RoleDir` or [`NO_ROLE`].
    pub(super) role_id: u32,
    /// Zero-based message ordinal.
    pub(super) message: u32,
    /// Zero-based part ordinal.
    pub(super) part_ordinal: u32,
    /// Zero-based text ordinal within the part.
    pub(super) text_ordinal: u32,
}

/// One standalone sensitive structural occurrence from `Section::Sensitive`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SensitiveOccRecord {
    /// Original batch row index.
    pub(super) row: u64,
    /// Sensitive field (`Field::SystemInstructions`, `ToolCallArguments`, `ToolCallResult`, or
    /// `RetrievalDocuments`).
    pub(super) field: Field,
    /// Part kind (`Text` or `ToolResponse`).
    pub(super) kind: PartKind,
    /// Whether the recorded byte slice inside Variant `value` is JSON-escaped (`true`) or raw UTF-8.
    pub(super) escaped: bool,
    /// Archive-global role id in `RoleDir` or [`NO_ROLE`].
    pub(super) role_id: u32,
    /// Zero-based message ordinal.
    pub(super) message: u32,
    /// Zero-based part ordinal.
    pub(super) part_ordinal: u32,
    /// Zero-based sibling text ordinal within the part (for exact A2 tie-breaking).
    pub(super) text_ordinal: u32,
    /// Direct byte offset inside the row's Variant `value` column.
    pub(super) val_off: u32,
    /// Direct byte length inside the row's Variant `value` column.
    pub(super) val_len: u32,
}

/// Self-contained encoded detached history text posting and reverse-map archive retained against
/// `ChargeKind::Output`.
#[derive(Debug)]
pub struct EncodedHistoryText {
    /// Complete serialized `WYHX` byte archive.
    pub(super) bytes: Charged<u8>,
}

impl EncodedHistoryText {
    /// Borrows the complete serialized archive bytes while retaining the output charge.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes this index and returns owned archive bytes, releasing the output reservation.
    #[must_use]
    pub fn into_raw_bytes(self) -> Vec<u8> {
        self.bytes.into_vec()
    }

    /// Returns borrowed immutable section slices for every [`HistoryTextSection`] without reading
    /// section payloads.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when header framing or section lengths are invalid.
    pub fn ranges(&self) -> Result<HistoryTextRanges<'_>, SearchError> {
        HistoryTextRanges::from_archive(&self.bytes)
    }

    /// Returns the byte offset range of `section` inside [`Self::as_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when header framing is invalid.
    pub fn section_range(&self, section: HistoryTextSection) -> Result<Range<usize>, SearchError> {
        let header = HistoryTextHeader::parse(&self.bytes)?;
        let mut cursor = header.header_len();
        for candidate in HistoryTextSection::ALL {
            let len = usize::try_from(header.section_lens[candidate as usize])
                .map_err(|_| corrupt_search("history text section length overflows usize"))?;
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| corrupt_search("history text section end overflows"))?;
            if end > self.bytes.len() {
                return Err(corrupt_search("history text section exceeds archive"));
            }
            if candidate == section {
                return Ok(cursor..end);
            }
            cursor = end;
        }
        Err(corrupt_search("unknown history text section"))
    }
}

/// Validated `WYHX` header parsed in strictly O(1) time with zero heap allocations.
#[derive(Clone, Copy, Debug)]
pub(super) struct HistoryTextHeader<'a> {
    /// Optional `PARQUET:field_id` recorded on the indexed column.
    pub(super) recorded_field_id: Option<i32>,
    /// Binding tag (`1` = Input, `2` = Output, `3` = Both).
    pub(super) binding_tag: u8,
    /// Borrowed analyzer revision string validated to match [`ANALYZER_PROFILE`].
    pub(super) analyzer: &'a str,
    /// Total rows in the encoded history archive.
    pub(super) row_count: u64,
    /// Number of sealed regions indexed.
    pub(super) region_count: u32,
    /// Total prefix nodes across all regions.
    pub(super) node_count: u32,
    /// Total ordered endpoints across all regions.
    pub(super) endpoint_count: u32,
    /// Total unique region text slots across all regions.
    pub(super) slot_count: u32,
    /// Total structural occurrences across all regions.
    pub(super) occ_count: u32,
    /// Total distinct role directory entries.
    pub(super) role_count: u32,
    /// Uncompressed raw byte count of UTF-8 role bytes across role pages.
    pub(super) role_bytes_len: u32,
    /// Unique canonical text slot count (0 when `canonical_occ_count == 0`).
    pub(super) canonical_slot_count: u32,
    /// Canonical structural occurrence count.
    pub(super) canonical_occ_count: u32,
    /// Byte length of canonical `EncodedTextIndex` blob (0 when unused).
    pub(super) canonical_text_index_len: u32,
    /// Unique standalone sensitive slot count (`0` when all standalone texts reuse ordinary slots or none exist).
    pub(super) sensitive_slot_count: u32,
    /// Shared standalone sensitive span count pointing into ordinary region/canonical slots.
    pub(super) sensitive_shared_count: u32,
    /// Standalone sensitive structural occurrence count.
    pub(super) sensitive_occ_count: u32,
    /// Byte length of standalone sensitive `EncodedTextIndex` blob.
    pub(super) sensitive_text_index_len: u32,
    /// Archived opt-in flags controlling sensitive & nested tool-response coverage.
    pub(super) opt_in: HistoryTextOptIn,
    /// Number of opted-in sensitive field paths encoded in `coverage_bytes`.
    pub(super) coverage_path_count: u8,
    /// Serialized path descriptors for opted-in sensitive coverage.
    pub(super) coverage_bytes: &'a [u8],
    /// Byte length of each [`HistoryTextSection`] in layout order.
    pub(super) section_lens: [u64; SECTION_COUNT],
}

impl<'a> HistoryTextHeader<'a> {
    /// Parses and CRC32C-validates the fixed header, analyzer revision, and coverage header in O(1)
    /// time without scanning section payloads.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when magic, edition, analyzer bounds, coverage bounds,
    /// header CRC32C, or expected paged section lengths are invalid.
    pub(super) fn parse(bytes: &'a [u8]) -> Result<Self, SearchError> {
        if bytes.len() < FIXED_HEADER_BYTES + PAGE_CRC_BYTES {
            return Err(corrupt_search("truncated history text header"));
        }
        if &bytes[0..4] != HISTORY_INDEX_MAGIC {
            return Err(corrupt_search("bad history text magic"));
        }
        if read_u32(bytes, 4, "history text edition")? != HISTORY_INDEX_EDITION {
            return Err(corrupt_search("unsupported history text edition"));
        }
        let has_field_id = bytes[8];
        let raw_field_id = read_i32(bytes, 9, "history text field id")?;
        let recorded_field_id = match has_field_id {
            0 => None,
            1 => Some(raw_field_id),
            _ => return Err(corrupt_search("invalid history text field id flag")),
        };
        let binding_tag = bytes[13];
        if !(1..=3).contains(&binding_tag) {
            return Err(corrupt_search("invalid history text binding tag"));
        }
        let analyzer_len = read_u16(bytes, 14, "analyzer len")? as usize;
        if analyzer_len == 0 || analyzer_len > MAX_ANALYZER_REVISION_BYTES {
            return Err(corrupt_search("invalid history text analyzer length"));
        }
        let row_count = read_u64(bytes, 16, "row count")?;
        let region_count = read_u32(bytes, 24, "region count")?;
        let node_count = read_u32(bytes, 28, "node count")?;
        let endpoint_count = read_u32(bytes, 32, "endpoint count")?;
        let slot_count = read_u32(bytes, 36, "slot count")?;
        let occ_count = read_u32(bytes, 40, "occ count")?;
        let role_count = read_u32(bytes, 44, "role count")?;
        let role_bytes_len = read_u32(bytes, 48, "role bytes len")?;
        let canonical_slot_count = read_u32(bytes, 52, "canonical slot count")?;
        let canonical_occ_count = read_u32(bytes, 56, "canonical occ count")?;
        let canonical_text_index_len = read_u32(bytes, 60, "canonical text index len")?;
        let sensitive_slot_count = read_u32(bytes, 64, "sensitive slot count")?;
        let sensitive_shared_count = read_u32(bytes, 68, "sensitive shared count")?;
        let sensitive_occ_count = read_u32(bytes, 72, "sensitive occ count")?;
        let sensitive_text_index_len = read_u32(bytes, 76, "sensitive text index len")?;
        let opt_in = HistoryTextOptIn::from_mask(bytes[80])?;
        let coverage_path_count = bytes[81];
        if coverage_path_count > 4 {
            return Err(corrupt_search("invalid sensitive coverage path count"));
        }
        let coverage_len = read_u16(bytes, 82, "coverage len")? as usize;
        if coverage_len > MAX_COVERAGE_BYTES {
            return Err(corrupt_search("invalid sensitive coverage length"));
        }
        let analyzer_end = FIXED_HEADER_BYTES + analyzer_len;
        let coverage_end = analyzer_end + coverage_len;
        let header_end = coverage_end
            .checked_add(PAGE_CRC_BYTES)
            .ok_or_else(|| corrupt_search("history text header length overflow"))?;
        if header_end > bytes.len() {
            return Err(corrupt_search("truncated history text header trailer"));
        }
        let stored_crc = read_u32(bytes, coverage_end, "history text header crc32c")?;
        if crc32c::crc32c(&bytes[..coverage_end]) != stored_crc {
            return Err(corrupt_search("history text header crc32c mismatch"));
        }
        let analyzer = std::str::from_utf8(&bytes[FIXED_HEADER_BYTES..analyzer_end])
            .map_err(|_| corrupt_search("non-utf8 history text analyzer"))?;
        let coverage_bytes = &bytes[analyzer_end..coverage_end];

        let mut section_lens = [0_u64; SECTION_COUNT];
        for (idx, slot) in section_lens.iter_mut().enumerate() {
            *slot = read_u64(bytes, 84 + idx * 8, "section len")?;
        }
        let header = Self {
            recorded_field_id,
            binding_tag,
            analyzer,
            row_count,
            region_count,
            node_count,
            endpoint_count,
            slot_count,
            occ_count,
            role_count,
            role_bytes_len,
            canonical_slot_count,
            canonical_occ_count,
            canonical_text_index_len,
            sensitive_slot_count,
            sensitive_shared_count,
            sensitive_occ_count,
            sensitive_text_index_len,
            opt_in,
            coverage_path_count,
            coverage_bytes,
            section_lens,
        };
        header.validate_section_lengths()?;
        Ok(header)
    }

    /// Total header byte length including variable analyzer, coverage paths, and header CRC32C.
    pub(super) const fn header_len(&self) -> usize {
        FIXED_HEADER_BYTES + self.analyzer.len() + self.coverage_bytes.len() + PAGE_CRC_BYTES
    }

    /// Validates in O(1) arithmetic that every paged section's declared byte length matches its
    /// header record count and page CRC32C overhead.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if any computed section byte length overflows or disagrees
    /// with the encoded header section table.
    fn validate_section_lengths(&self) -> Result<(), SearchError> {
        let total_slots = self
            .slot_count
            .checked_add(self.canonical_slot_count)
            .ok_or_else(|| corrupt_search("slot count overflow"))?;
        let checks = [
            (
                HistoryTextSection::RegionDir,
                paged_table_len(self.region_count as usize, REGION_DIR_BYTES)?,
            ),
            (
                HistoryTextSection::NodeIntervals,
                paged_table_len(self.node_count as usize, NODE_INTERVAL_BYTES)?,
            ),
            (
                HistoryTextSection::OrderedEndpoints,
                paged_table_len(self.endpoint_count as usize, ORDERED_ENDPOINT_BYTES)?,
            ),
            (
                HistoryTextSection::SlotOccSpans,
                paged_table_len(total_slots as usize, SLOT_OCC_SPAN_BYTES)?,
            ),
            (
                HistoryTextSection::SlotOccurrences,
                paged_table_len(self.occ_count as usize, SLOT_OCC_BYTES)?,
            ),
            (
                HistoryTextSection::RoleDir,
                paged_table_len(self.role_count as usize, ROLE_DIR_BYTES)?,
            ),
            (
                HistoryTextSection::RoleBytes,
                paged_bytes_len(self.role_bytes_len as usize)?,
            ),
        ];
        for (sec, expected) in checks {
            if self.section_lens[sec as usize] != expected as u64 {
                return Err(corrupt_search("history text paged section length mismatch"));
            }
        }
        let canon_len = if self.canonical_occ_count == 0 {
            if self.canonical_slot_count != 0 || self.canonical_text_index_len != 0 {
                return Err(corrupt_search("non-empty canonical metadata with 0 rows"));
            }
            0_usize
        } else {
            let occ_bytes =
                paged_table_len(self.canonical_occ_count as usize, CANONICAL_OCC_BYTES)?;
            (self.canonical_text_index_len as usize)
                .checked_add(occ_bytes)
                .ok_or_else(|| corrupt_search("canonical section length overflow"))?
        };
        if self.section_lens[HistoryTextSection::Canonical as usize] != canon_len as u64 {
            return Err(corrupt_search("canonical section length mismatch"));
        }
        let sens_len = if self.sensitive_occ_count == 0 {
            if self.sensitive_slot_count != 0
                || self.sensitive_shared_count != 0
                || self.sensitive_text_index_len != 0
            {
                return Err(corrupt_search("non-empty sensitive metadata with 0 rows"));
            }
            0_usize
        } else {
            if (self.sensitive_slot_count == 0) != (self.sensitive_text_index_len == 0) {
                return Err(corrupt_search(
                    "sensitive text index presence disagrees with sensitive slot count",
                ));
            }
            let span_bytes =
                paged_table_len(self.sensitive_slot_count as usize, SLOT_OCC_SPAN_BYTES)?;
            let shared_bytes = paged_table_len(
                self.sensitive_shared_count as usize,
                SENSITIVE_SHARED_SPAN_BYTES,
            )?;
            let occ_bytes =
                paged_table_len(self.sensitive_occ_count as usize, SENSITIVE_OCC_BYTES)?;
            (self.sensitive_text_index_len as usize)
                .checked_add(span_bytes)
                .and_then(|n| n.checked_add(shared_bytes))
                .and_then(|n| n.checked_add(occ_bytes))
                .ok_or_else(|| corrupt_search("sensitive section length overflow"))?
        };
        if self.section_lens[HistoryTextSection::Sensitive as usize] != sens_len as u64 {
            return Err(corrupt_search("sensitive section length mismatch"));
        }
        Ok(())
    }
}

/// Borrowed immutable section slices for one encoded history text index.
#[derive(Clone, Copy, Debug)]
pub struct HistoryTextRanges<'a> {
    /// Complete header slice up to the first section.
    header: &'a [u8],
    /// Immutable slice for each [`HistoryTextSection`] in canonical order.
    sections: [&'a [u8]; SECTION_COUNT],
}

impl<'a> HistoryTextRanges<'a> {
    /// Slices an [`EncodedHistoryText`] byte buffer into immutable [`HistoryTextRanges`] in O(1)
    /// time without copying or scanning section payloads.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if header framing, CRC32C, or total length is invalid.
    pub fn from_archive(bytes: &'a [u8]) -> Result<Self, SearchError> {
        let header = HistoryTextHeader::parse(bytes)?;
        let header_len = header.header_len();
        let mut cursor = header_len;
        let mut sections: [&'a [u8]; SECTION_COUNT] = [&[]; SECTION_COUNT];
        for (idx, dst) in sections.iter_mut().enumerate() {
            let len = usize::try_from(header.section_lens[idx])
                .map_err(|_| corrupt_search("history text section overflows usize"))?;
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| corrupt_search("history text section end overflows"))?;
            if end > bytes.len() {
                return Err(corrupt_search("truncated history text section"));
            }
            *dst = &bytes[cursor..end];
            cursor = end;
        }
        if cursor != bytes.len() {
            return Err(corrupt_search("trailing bytes after history text index"));
        }
        Ok(Self {
            header: &bytes[..header_len],
            sections,
        })
    }

    /// Borrows the raw slice for `section`.
    #[must_use]
    pub const fn section(&self, section: HistoryTextSection) -> &'a [u8] {
        self.sections[section as usize]
    }
}

/// Zero-copy, lazy CRC32C-verified view over one paged fixed-record section.
#[derive(Clone, Copy, Debug)]
struct PagedTable<'a> {
    /// Section tag used for CRC32C domain separation.
    tag: u8,
    /// Fixed byte size of each record.
    rec_bytes: usize,
    /// Total record count in the table.
    count: usize,
    /// Contiguous serialized pages `[record_payload || crc32c_le]...`.
    bytes: &'a [u8],
}

impl<'a> PagedTable<'a> {
    /// Binds an already-length-validated paged table slice in O(1) time.
    const fn new(tag: HistoryTextSection, rec_bytes: usize, count: usize, bytes: &'a [u8]) -> Self {
        Self::new_tagged(tag as u8, rec_bytes, count, bytes)
    }

    /// Binds an already-length-validated paged table slice with explicit CRC32C domain tag.
    const fn new_tagged(tag: u8, rec_bytes: usize, count: usize, bytes: &'a [u8]) -> Self {
        Self {
            tag,
            rec_bytes,
            count,
            bytes,
        }
    }

    /// Reads and CRC32C-validates the page containing `index`, recording the page check into
    /// `work` only when diagnostics are enabled, and returns the record slice.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on out-of-bounds index or page CRC32C mismatch.
    fn record(
        &self,
        index: usize,
        work: &mut TextWork,
        metric: fn(&mut Observations) -> &mut usize,
    ) -> Result<&'a [u8], SearchError> {
        if index >= self.count {
            return Err(corrupt_search("paged table index out of bounds"));
        }
        let page_idx = index / PAGE_RECORDS;
        let within = index % PAGE_RECORDS;
        let page_payload = self.page_payload(page_idx, work, metric)?;
        let at = within * self.rec_bytes;
        Ok(&page_payload[at..at + self.rec_bytes])
    }

    /// Visits `range` page by page, verifying each touched page's CRC32C once and recording page
    /// checks via `work.record` only when diagnostics are enabled.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on bounds violation or page CRC32C mismatch, or any error
    /// returned by `f`.
    fn visit_range(
        &self,
        range: Range<usize>,
        work: &mut TextWork,
        metric: fn(&mut Observations) -> &mut usize,
        mut f: impl FnMut(&mut TextWork, usize, &'a [u8]) -> Result<bool, SearchError>,
    ) -> Result<(), SearchError> {
        if range.start > range.end || range.end > self.count {
            return Err(corrupt_search("paged table range out of bounds"));
        }
        if range.start == range.end {
            return Ok(());
        }
        let first_page = range.start / PAGE_RECORDS;
        let last_page = (range.end - 1) / PAGE_RECORDS;
        for page_idx in first_page..=last_page {
            let page_payload = self.page_payload(page_idx, work, metric)?;
            let page_base = page_idx * PAGE_RECORDS;
            let lo = range.start.saturating_sub(page_base);
            let hi = (range.end - page_base).min(PAGE_RECORDS);
            for within in lo..hi {
                let at = within * self.rec_bytes;
                if !f(
                    work,
                    page_base + within,
                    &page_payload[at..at + self.rec_bytes],
                )? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Returns the CRC32C-verified record payload slice of `page_idx` and records the page read
    /// via `work.record` when diagnostics are enabled.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when truncated or when page CRC32C fails.
    fn page_payload(
        &self,
        page_idx: usize,
        work: &mut TextWork,
        metric: fn(&mut Observations) -> &mut usize,
    ) -> Result<&'a [u8], SearchError> {
        let full_page_bytes = PAGE_RECORDS * self.rec_bytes + PAGE_CRC_BYTES;
        let start = page_idx
            .checked_mul(full_page_bytes)
            .ok_or_else(|| corrupt_search("paged offset overflow"))?;
        let records_in_page = (self.count - page_idx * PAGE_RECORDS).min(PAGE_RECORDS);
        let payload_len = records_in_page * self.rec_bytes;
        let crc_at = start + payload_len;
        let end = crc_at + PAGE_CRC_BYTES;
        let payload = self
            .bytes
            .get(start..crc_at)
            .ok_or_else(|| corrupt_search("paged table truncated"))?;
        let stored_crc = read_u32(self.bytes, crc_at, "page crc32c")?;
        if end > self.bytes.len() {
            return Err(corrupt_search("paged table crc out of bounds"));
        }
        work.record(metric, 1);
        let page_u32 =
            u32::try_from(page_idx).map_err(|_| corrupt_search("page index overflows u32"))?;
        if page_crc32c(self.tag, page_u32, payload) != stored_crc {
            return Err(corrupt_search("history reverse-map page crc32c mismatch"));
        }
        Ok(payload)
    }
}

/// Zero-copy, lazy CRC32C-verified view over paged byte chunks (`RoleBytes`).
#[derive(Clone, Copy, Debug)]
struct PagedBytes<'a> {
    /// Section tag used for CRC32C domain separation.
    tag: u8,
    /// Total uncompressed logical byte count.
    total_len: usize,
    /// Contiguous `[chunk_bytes || crc32c_le]...` bytes.
    bytes: &'a [u8],
}

impl<'a> PagedBytes<'a> {
    /// Reads a UTF-8 role slice spanning `[off..off + len)` while CRC32C-checking the touched
    /// chunk(s). Single-chunk roles borrow zero-copy `&'a str` directly from the archive;
    /// cross-page roles assemble into [`ChargedString`] via bounded UTF-8 validation against `work`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on bounds, UTF-8, or chunk CRC32C failure, and
    /// [`SearchError::Resource`] when scratch admission for a cross-page role is refused.
    fn read_str(
        &self,
        off: usize,
        len: usize,
        work: &mut TextWork,
    ) -> Result<ChargedRole<'a>, SearchError> {
        let end = off
            .checked_add(len)
            .ok_or_else(|| corrupt_search("role byte range overflow"))?;
        if end > self.total_len {
            return Err(corrupt_search("role byte range out of bounds"));
        }
        if len == 0 {
            return Ok(ChargedRole::Borrowed(""));
        }
        let first_page = off / BYTE_PAGE_BYTES;
        let last_page = (end - 1) / BYTE_PAGE_BYTES;
        if first_page == last_page {
            let chunk = self.chunk_payload(first_page, work)?;
            let local_off = off % BYTE_PAGE_BYTES;
            let s = std::str::from_utf8(&chunk[local_off..local_off + len])
                .map_err(|_| corrupt_search("role utf8 invalid"))?;
            return Ok(ChargedRole::Borrowed(s));
        }
        let mut out = ChargedString::new(work, ChargeKind::Scratch);
        out.reserve(len, work)?;
        let mut carry = [0_u8; 4];
        let mut carry_len = 0_usize;
        let mut cursor = off;
        for page_idx in first_page..=last_page {
            let chunk = self.chunk_payload(page_idx, work)?;
            let local_off = cursor % BYTE_PAGE_BYTES;
            let take = (end - cursor).min(chunk.len() - local_off);
            let mut slice = &chunk[local_off..local_off + take];
            cursor += take;

            if carry_len > 0 {
                while carry_len < 4 && !slice.is_empty() {
                    carry[carry_len] = slice[0];
                    carry_len += 1;
                    slice = &slice[1..];
                    match std::str::from_utf8(&carry[..carry_len]) {
                        Ok(s) => {
                            out.push_str(s, work)?;
                            meter_input_bytes(work, s.len())?;
                            carry_len = 0;
                            break;
                        }
                        Err(err) if err.error_len().is_some() => {
                            return Err(corrupt_search("role utf8 invalid"));
                        }
                        Err(_) => {}
                    }
                }
                if carry_len == 4 {
                    return Err(corrupt_search("role utf8 invalid"));
                }
                if carry_len > 0 {
                    continue;
                }
            }

            let mut at = 0_usize;
            while at < slice.len() {
                let room = work.input_room(4)?.min(BYTE_PAGE_BYTES);
                let chunk_end = (at + room).min(slice.len());
                let allow_straddle = chunk_end < slice.len();
                if let Some(s) = next_utf8_chunk(slice, at, chunk_end, allow_straddle) {
                    out.push_str(s, work)?;
                    meter_input_bytes(work, s.len())?;
                    at += s.len();
                } else if chunk_end == slice.len() {
                    let tail = &slice[at..];
                    match std::str::from_utf8(tail) {
                        Ok(_) => unreachable!("next_utf8_chunk rejected non-Ok slice"),
                        Err(err) if err.error_len().is_some() => {
                            return Err(corrupt_search("role utf8 invalid"));
                        }
                        Err(err) => {
                            let valid = &tail[..err.valid_up_to()];
                            if !valid.is_empty() {
                                let s = std::str::from_utf8(valid)
                                    .expect("prefix up to valid_up_to is valid UTF-8");
                                out.push_str(s, work)?;
                                meter_input_bytes(work, s.len())?;
                            }
                            let rem = &tail[err.valid_up_to()..];
                            debug_assert!(rem.len() < 4);
                            carry[..rem.len()].copy_from_slice(rem);
                            carry_len = rem.len();
                            break;
                        }
                    }
                } else {
                    return Err(corrupt_search("role utf8 invalid"));
                }
            }
        }
        if carry_len > 0 {
            return Err(corrupt_search("role utf8 invalid"));
        }
        Ok(ChargedRole::Charged(out))
    }

    /// Returns the CRC32C-verified payload chunk for `page_idx` and records the page check via
    /// `work.record` when diagnostics are enabled.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on truncation or chunk CRC32C mismatch.
    fn chunk_payload(&self, page_idx: usize, work: &mut TextWork) -> Result<&'a [u8], SearchError> {
        let full_stride = BYTE_PAGE_BYTES + PAGE_CRC_BYTES;
        let start = page_idx
            .checked_mul(full_stride)
            .ok_or_else(|| corrupt_search("byte page offset overflow"))?;
        let chunk_len = (self.total_len - page_idx * BYTE_PAGE_BYTES).min(BYTE_PAGE_BYTES);
        let crc_at = start + chunk_len;
        let payload = self
            .bytes
            .get(start..crc_at)
            .ok_or_else(|| corrupt_search("byte page truncated"))?;
        let stored_crc = read_u32(self.bytes, crc_at, "byte page crc32c")?;
        work.record(|p| &mut p.history_role_pages, 1);
        let page_u32 =
            u32::try_from(page_idx).map_err(|_| corrupt_search("page index overflows u32"))?;
        if page_crc32c(self.tag, page_u32, payload) != stored_crc {
            return Err(corrupt_search("history role page crc32c mismatch"));
        }
        Ok(payload)
    }
}

/// Reopened, strictly immutable `O(1)` view over an encoded history text posting and reverse-map
/// archive.
#[derive(Clone, Copy, Debug)]
pub struct ReopenedHistoryTextIndex<'a> {
    /// Expected batch row count recorded in the archive header.
    row_count: usize,
    /// Number of sealed regions indexed.
    region_count: usize,
    /// Paged `RegionDir`.
    region_dir: PagedTable<'a>,
    /// Paged `NodeIntervals`.
    nodes: PagedTable<'a>,
    /// Paged `OrderedEndpoints`.
    endpoints: PagedTable<'a>,
    /// Paged `SlotOccSpans`.
    slot_spans: PagedTable<'a>,
    /// Paged `SlotOccurrences`.
    occurrences: PagedTable<'a>,
    /// Paged `RoleDir`.
    roles: PagedTable<'a>,
    /// Paged `RoleBytes`.
    role_bytes: PagedBytes<'a>,
    /// Concatenated per-region `EncodedTextIndex` buffers.
    text_blobs: &'a [u8],
    /// Canonical `EncodedTextIndex` bytes (empty if `canonical_occ_count == 0`).
    canonical_text_blob: &'a [u8],
    /// Canonical region-offset in `slot_spans`.
    canonical_slot_start: u32,
    /// Canonical unique text slot count.
    canonical_slot_count: u32,
    /// Paged `CanonicalOccurrence` records.
    canonical_occs: PagedTable<'a>,
    /// Standalone sensitive `EncodedTextIndex` bytes (empty when unused).
    sensitive_text_blob: &'a [u8],
    /// Standalone sensitive `SlotOccSpan` count.
    sensitive_slot_count: u32,
    /// Shared standalone sensitive `SharedSensSpan` count pointing into ordinary region/canonical slots.
    sensitive_shared_count: u32,
    /// Total standalone sensitive occurrence count.
    sensitive_occ_count: u32,
    /// Paged standalone sensitive `SlotOccSpan` records.
    sensitive_spans: PagedTable<'a>,
    /// Paged sorted `(scope_id, local_slot) -> SlotOccSpan` records referencing ordinary slots.
    sensitive_shared_spans: PagedTable<'a>,
    /// Paged standalone sensitive `SensitiveOccRecord` records.
    sensitive_occs: PagedTable<'a>,
    /// Archived opt-in configuration flags.
    opt_in: HistoryTextOptIn,
    /// Number of archived sensitive paths in `coverage_bytes`.
    coverage_path_count: u8,
    /// Unparsed archived sensitive coverage descriptors checked lazily on sensitive queries.
    coverage_bytes: &'a [u8],
}

impl<'a> ReopenedHistoryTextIndex<'a> {
    /// Opens an archive purely from immutable `bytes`, validating only its fixed header,
    /// binding, optional `field_id`, analyzer compatibility, O(1) section bounds, and header
    /// CRC32C.
    ///
    /// Performs zero allocations and zero iteration over regions, rows, terms, slots, nodes, or
    /// occurrences.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on invalid framing or checksum, [`SearchError::Profile`] on
    /// analyzer mismatch, [`SearchError::Invalid`] if `binding` or `recorded_field_id` disagrees
    /// with the archive header, or interruption observed by `work.check()`.
    pub fn open_archive(
        bytes: &'a [u8],
        binding: &HistoryBinding,
        recorded_field_id: Option<i32>,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        let ranges = HistoryTextRanges::from_archive(bytes)?;
        Self::open(ranges, binding, recorded_field_id, work)
    }

    /// Opens an index from pre-sliced [`HistoryTextRanges`] in strictly O(1) time.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`], [`SearchError::Profile`], [`SearchError::Invalid`], or
    /// interruption observed by `work.check()`.
    pub fn open(
        ranges: HistoryTextRanges<'a>,
        binding: &HistoryBinding,
        recorded_field_id: Option<i32>,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        work.check()?;
        let header = HistoryTextHeader::parse(ranges.header)?;
        if header.analyzer != ANALYZER_PROFILE {
            return Err(SearchError::Profile {
                detail: format!(
                    "history index analyzer {:?} does not match pinned profile {:?}",
                    header.analyzer, ANALYZER_PROFILE
                ),
            });
        }
        if header.binding_tag != binding_tag(binding)
            || header.recorded_field_id != recorded_field_id
        {
            return Err(SearchError::Invalid {
                detail: "history text index binding or field id disagrees with archive".to_owned(),
            });
        }
        for sec in HistoryTextSection::ALL {
            if ranges.section(sec).len() as u64 != header.section_lens[sec as usize] {
                return Err(corrupt_search("history text range length mismatch"));
            }
        }
        let row_count = usize::try_from(header.row_count)
            .map_err(|_| corrupt_search("history text row count overflows usize"))?;
        let canonical_blob_len = header.canonical_text_index_len as usize;
        let canonical_section = ranges.section(HistoryTextSection::Canonical);
        let (canonical_text_blob, canonical_occ_bytes) = if header.canonical_occ_count == 0 {
            (&[][..], &[][..])
        } else {
            if canonical_blob_len > canonical_section.len() {
                return Err(corrupt_search("canonical text blob out of bounds"));
            }
            canonical_section.split_at(canonical_blob_len)
        };
        let sensitive_blob_len = header.sensitive_text_index_len as usize;
        let sensitive_section = ranges.section(HistoryTextSection::Sensitive);
        let (
            sensitive_text_blob,
            sensitive_span_bytes,
            sensitive_shared_bytes,
            sensitive_occ_bytes,
        ) = if header.sensitive_occ_count == 0 {
            (&[][..], &[][..], &[][..], &[][..])
        } else {
            let span_len =
                paged_table_len(header.sensitive_slot_count as usize, SLOT_OCC_SPAN_BYTES)?;
            let shared_len = paged_table_len(
                header.sensitive_shared_count as usize,
                SENSITIVE_SHARED_SPAN_BYTES,
            )?;
            let split_spans = sensitive_blob_len
                .checked_add(span_len)
                .ok_or_else(|| corrupt_search("sensitive span offset overflow"))?;
            let split_shared = split_spans
                .checked_add(shared_len)
                .ok_or_else(|| corrupt_search("sensitive shared offset overflow"))?;
            if split_shared > sensitive_section.len() {
                return Err(corrupt_search("sensitive text/span slice out of bounds"));
            }
            let (blob, rest) = sensitive_section.split_at(sensitive_blob_len);
            let (spans, rest) = rest.split_at(span_len);
            let (shared, occs) = rest.split_at(shared_len);
            (blob, spans, shared, occs)
        };
        Ok(Self {
            row_count,
            region_count: header.region_count as usize,
            region_dir: PagedTable::new(
                HistoryTextSection::RegionDir,
                REGION_DIR_BYTES,
                header.region_count as usize,
                ranges.section(HistoryTextSection::RegionDir),
            ),
            nodes: PagedTable::new(
                HistoryTextSection::NodeIntervals,
                NODE_INTERVAL_BYTES,
                header.node_count as usize,
                ranges.section(HistoryTextSection::NodeIntervals),
            ),
            endpoints: PagedTable::new(
                HistoryTextSection::OrderedEndpoints,
                ORDERED_ENDPOINT_BYTES,
                header.endpoint_count as usize,
                ranges.section(HistoryTextSection::OrderedEndpoints),
            ),
            slot_spans: PagedTable::new(
                HistoryTextSection::SlotOccSpans,
                SLOT_OCC_SPAN_BYTES,
                header.slot_count as usize + header.canonical_slot_count as usize,
                ranges.section(HistoryTextSection::SlotOccSpans),
            ),
            occurrences: PagedTable::new(
                HistoryTextSection::SlotOccurrences,
                SLOT_OCC_BYTES,
                header.occ_count as usize,
                ranges.section(HistoryTextSection::SlotOccurrences),
            ),
            roles: PagedTable::new(
                HistoryTextSection::RoleDir,
                ROLE_DIR_BYTES,
                header.role_count as usize,
                ranges.section(HistoryTextSection::RoleDir),
            ),
            role_bytes: PagedBytes {
                tag: HistoryTextSection::RoleBytes as u8,
                total_len: header.role_bytes_len as usize,
                bytes: ranges.section(HistoryTextSection::RoleBytes),
            },
            text_blobs: ranges.section(HistoryTextSection::TextBlobs),
            canonical_text_blob,
            canonical_slot_start: header.slot_count,
            canonical_slot_count: header.canonical_slot_count,
            canonical_occs: PagedTable::new(
                HistoryTextSection::Canonical,
                CANONICAL_OCC_BYTES,
                header.canonical_occ_count as usize,
                canonical_occ_bytes,
            ),
            sensitive_text_blob,
            sensitive_slot_count: header.sensitive_slot_count,
            sensitive_shared_count: header.sensitive_shared_count,
            sensitive_occ_count: header.sensitive_occ_count,
            sensitive_spans: PagedTable::new_tagged(
                SENSITIVE_SPAN_TAG,
                SLOT_OCC_SPAN_BYTES,
                header.sensitive_slot_count as usize,
                sensitive_span_bytes,
            ),
            sensitive_shared_spans: PagedTable::new_tagged(
                SENSITIVE_SHARED_SPAN_TAG,
                SENSITIVE_SHARED_SPAN_BYTES,
                header.sensitive_shared_count as usize,
                sensitive_shared_bytes,
            ),
            sensitive_occs: PagedTable::new(
                HistoryTextSection::Sensitive,
                SENSITIVE_OCC_BYTES,
                header.sensitive_occ_count as usize,
                sensitive_occ_bytes,
            ),
            opt_in: header.opt_in,
            coverage_path_count: header.coverage_path_count,
            coverage_bytes: header.coverage_bytes,
        })
    }

    /// Archived opt-in configuration recorded in the `WYHX` header.
    #[must_use]
    pub const fn opt_in(&self) -> HistoryTextOptIn {
        self.opt_in
    }

    /// Whether standalone sensitive postings are present in `Section::Sensitive`.
    #[must_use]
    pub const fn has_sensitive(&self) -> bool {
        self.sensitive_occ_count > 0
    }

    /// Whether standalone sensitive postings include a non-empty sensitive-only text index.
    pub(super) const fn has_sensitive_text_blob(&self) -> bool {
        self.sensitive_slot_count > 0 && !self.sensitive_text_blob.is_empty()
    }

    /// Whether standalone sensitive postings reuse ordinary region/canonical text slots.
    pub(super) const fn has_shared_sensitive(&self) -> bool {
        self.sensitive_shared_count > 0
    }

    /// Evaluates lazily (without parsing during `open()`) whether this archive covers `field` and
    /// `kinds` under `binding`'s sensitive field mappings.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if archived sensitive coverage bytes are malformed.
    pub(super) fn covers_request(
        &self,
        field: Field,
        kinds: &[PartKind],
        binding: &HistoryBinding,
    ) -> Result<bool, SearchError> {
        let Some(sf) = super::sensitive::as_sensitive_field(field) else {
            return Ok(
                !kinds.contains(&PartKind::ToolResponse) || self.opt_in.nested_tool_response()
            );
        };
        if !self.opt_in.covers_sensitive(sf) {
            return Ok(false);
        }
        let Some(expected_path) = binding.sensitive_path(sf) else {
            return Ok(false);
        };
        let mut at = 0_usize;
        for _ in 0..self.coverage_path_count {
            let tag = *self
                .coverage_bytes
                .get(at)
                .ok_or_else(|| corrupt_search("truncated sensitive coverage tag"))?;
            at += 1;
            let seg_count = read_u16(self.coverage_bytes, at, "coverage seg count")? as usize;
            at += 2;
            let mut matched = tag == sf.tag() && seg_count == expected_path.len();
            let mut expected_iter = expected_path.iter();
            for _ in 0..seg_count {
                let seg_len = read_u16(self.coverage_bytes, at, "coverage seg len")? as usize;
                at += 2;
                let seg_bytes = self
                    .coverage_bytes
                    .get(at..at + seg_len)
                    .ok_or_else(|| corrupt_search("truncated sensitive coverage segment"))?;
                if std::str::from_utf8(seg_bytes).is_err() {
                    return Err(corrupt_search("non-utf8 sensitive coverage segment"));
                }
                if let Some(exp) = expected_iter.next()
                    && matched
                    && exp.as_bytes() != seg_bytes
                {
                    matched = false;
                }
                at += seg_len;
            }
            if matched {
                return Ok(true);
            }
        }
        if at != self.coverage_bytes.len() {
            return Err(corrupt_search(
                "trailing bytes in sensitive coverage header",
            ));
        }
        Ok(false)
    }

    /// Reopens the optional standalone sensitive `EncodedTextIndex` in O(1) time.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`], [`SearchError::Profile`], or work interruptions from
    /// [`ReopenedTextIndex::open_archive`].
    pub(super) fn open_sensitive_text_index(
        &self,
        work: &mut TextWork,
    ) -> Result<ReopenedTextIndex<'a>, SearchError> {
        work.record(|p| &mut p.history_text_index_opens, 1);
        ReopenedTextIndex::open_archive(self.sensitive_text_blob, work)
    }

    /// Reads one `(scope_id, local_slot, SlotOccSpan)` entry from sorted `sensitive_shared_spans`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `index` is out of bounds or page CRC32C fails.
    fn shared_sensitive_entry(
        &self,
        index: usize,
        work: &mut TextWork,
    ) -> Result<(u32, u32, SlotOccSpan), SearchError> {
        let rec = self
            .sensitive_shared_spans
            .record(index, work, |p| &mut p.history_slot_pages)?;
        Ok((
            read_u32(rec, 0, "shared scope id")?,
            read_u32(rec, 4, "shared local slot")?,
            SlotOccSpan {
                occ_off: read_u32(rec, 8, "shared occ off")?,
                occ_len: read_u32(rec, 12, "shared occ len")?,
            },
        ))
    }

    /// Visits each distinct ordinary `scope_id` present in sorted `sensitive_shared_spans` in
    /// ascending order, skipping from one represented scope to the next via O(log S) binary search
    /// so unrepresented ordinary regions are never probed.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `sensitive_shared_spans` is malformed or not strictly
    /// ascending, and propagates any error from `visit`.
    pub(super) fn visit_shared_sensitive_scopes(
        &self,
        work: &mut TextWork,
        mut visit: impl FnMut(u32, &mut TextWork) -> Result<(), CandidateError>,
    ) -> Result<(), CandidateError> {
        let count = self.sensitive_shared_count as usize;
        if count == 0 {
            return Ok(());
        }
        let mut cursor = 0usize;
        let mut prev_scope: Option<u32> = None;
        while cursor < count {
            let (scope_id, first_slot, _) = self.shared_sensitive_entry(cursor, work)?;
            if prev_scope.is_some_and(|prev| scope_id <= prev) {
                return Err(
                    corrupt_search("shared sensitive spans are not strictly sorted").into(),
                );
            }
            prev_scope = Some(scope_id);
            visit(scope_id, work)?;

            let mut lo = cursor + 1;
            let mut hi = count;
            let mut prev_probe: Option<(usize, (u32, u32))> =
                Some((cursor, (scope_id, first_slot)));
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let (mid_scope, mid_slot, _) = self.shared_sensitive_entry(mid, work)?;
                let key = (mid_scope, mid_slot);
                if let Some((prev_idx, prev)) = prev_probe
                    && ((mid > prev_idx && key <= prev) || (mid < prev_idx && key >= prev))
                {
                    return Err(
                        corrupt_search("shared sensitive spans are not strictly sorted").into(),
                    );
                }
                prev_probe = Some((mid, key));
                if mid_scope <= scope_id {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            cursor = lo;
        }
        Ok(())
    }

    /// Looks up the shared standalone sensitive [`SlotOccSpan`] for `(scope_id, local_slot)` in O(log S).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if `sensitive_shared_spans` violates ordering or CRC32C.
    pub(super) fn find_shared_sensitive_span(
        &self,
        scope_id: u32,
        local_slot: u32,
        work: &mut TextWork,
    ) -> Result<Option<SlotOccSpan>, SearchError> {
        let count = self.sensitive_shared_count as usize;
        let target = (scope_id, local_slot);
        let mut lo = 0_usize;
        let mut hi = count;
        let mut low_edge: Option<(usize, (u32, u32))> = None;
        let mut high_edge: Option<(usize, (u32, u32))> = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (mid_scope, mid_slot, span) = self.shared_sensitive_entry(mid, work)?;
            let key = (mid_scope, mid_slot);
            for (edge_idx, edge_key) in [low_edge, high_edge].into_iter().flatten() {
                let ordered = match mid.cmp(&edge_idx) {
                    std::cmp::Ordering::Less => key < edge_key,
                    std::cmp::Ordering::Equal => key == edge_key,
                    std::cmp::Ordering::Greater => key > edge_key,
                };
                if !ordered {
                    return Err(corrupt_search(
                        "shared sensitive spans are not strictly sorted",
                    ));
                }
            }
            match key.cmp(&target) {
                std::cmp::Ordering::Less => {
                    low_edge = Some((mid, key));
                    lo = mid + 1;
                }
                std::cmp::Ordering::Greater => {
                    high_edge = Some((mid, key));
                    hi = mid;
                }
                std::cmp::Ordering::Equal => return Ok(Some(span)),
            }
        }
        Ok(None)
    }

    /// Reads [`SlotOccSpan`] for standalone sensitive `slot`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `slot` is out of bounds or page CRC32C fails.
    pub(super) fn sensitive_slot_span(
        &self,
        slot: u32,
        work: &mut TextWork,
    ) -> Result<SlotOccSpan, SearchError> {
        if slot >= self.sensitive_slot_count {
            return Err(corrupt_search("sensitive slot index out of range"));
        }
        let rec = self
            .sensitive_spans
            .record(slot as usize, work, |p| &mut p.history_slot_pages)?;
        Ok(SlotOccSpan {
            occ_off: read_u32(rec, 0, "sens occ off")?,
            occ_len: read_u32(rec, 4, "sens occ len")?,
        })
    }

    /// Visits standalone sensitive occurrences in `span`, stopping early when `f` returns `false`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on bounds or page CRC32C failure, or any error from `f`.
    pub(super) fn visit_sensitive_occurrences(
        &self,
        span: SlotOccSpan,
        work: &mut TextWork,
        mut f: impl FnMut(&mut TextWork, SensitiveOccRecord) -> Result<bool, SearchError>,
    ) -> Result<(), SearchError> {
        let lo = span.occ_off as usize;
        let hi = lo
            .checked_add(span.occ_len as usize)
            .ok_or_else(|| corrupt_search("sensitive span overflow"))?;
        self.sensitive_occs.visit_range(
            lo..hi,
            work,
            |p| &mut p.history_occ_pages,
            |work, _, rec| {
                let occ = decode_sensitive_occurrence(rec)?;
                f(work, occ)
            },
        )
    }

    /// Total batch row count recorded in the archive header.
    #[must_use]
    pub const fn row_count(&self) -> usize {
        self.row_count
    }

    /// Number of sealed regions indexed in this archive.
    #[must_use]
    pub const fn region_count(&self) -> usize {
        self.region_count
    }

    /// Whether optional canonical fallback occurrences are present.
    #[must_use]
    pub const fn has_canonical(&self) -> bool {
        self.canonical_slot_count > 0 && !self.canonical_text_blob.is_empty()
    }

    /// Reads and CRC32C-validates the [`RegionDirEntry`] for `region_idx`, recording page reads
    /// only when `work` diagnostics are enabled.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `region_idx` is out of bounds or page CRC32C fails.
    pub(super) fn region_dir_entry(
        &self,
        region_idx: usize,
        work: &mut TextWork,
    ) -> Result<RegionDirEntry, SearchError> {
        let rec = self
            .region_dir
            .record(region_idx, work, |p| &mut p.history_dir_pages)?;
        Ok(RegionDirEntry {
            region_number: read_u64(rec, 0, "region number")?,
            text_index_off: read_u64(rec, 8, "text off")?,
            text_index_len: read_u64(rec, 16, "text len")?,
            node_start: read_u32(rec, 24, "node start")?,
            node_count: read_u32(rec, 28, "node count")?,
            ep_start: read_u32(rec, 32, "ep start")?,
            ep_count: read_u32(rec, 36, "ep count")?,
            slot_start: read_u32(rec, 40, "slot start")?,
            slot_count: read_u32(rec, 44, "slot count")?,
            occ_start: read_u32(rec, 48, "occ start")?,
            occ_count: read_u32(rec, 52, "occ count")?,
            role_start: read_u32(rec, 56, "role start")?,
            role_count: read_u32(rec, 60, "role count")?,
        })
    }

    /// Reopens region `dir`'s detached `EncodedTextIndex` in O(1) time.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`], [`SearchError::Profile`], or work interruptions from
    /// [`ReopenedTextIndex::open_archive`].
    pub(super) fn open_region_text_index(
        &self,
        dir: &RegionDirEntry,
        work: &mut TextWork,
    ) -> Result<ReopenedTextIndex<'a>, SearchError> {
        let off = usize::try_from(dir.text_index_off)
            .map_err(|_| corrupt_search("region text index offset overflows usize"))?;
        let len = usize::try_from(dir.text_index_len)
            .map_err(|_| corrupt_search("region text index len overflows usize"))?;
        let end = off
            .checked_add(len)
            .ok_or_else(|| corrupt_search("region text index range overflows"))?;
        let slice = self
            .text_blobs
            .get(off..end)
            .ok_or_else(|| corrupt_search("region text index out of bounds"))?;
        work.record(|p| &mut p.history_text_index_opens, 1);
        ReopenedTextIndex::open_archive(slice, work)
    }

    /// Reopens the optional canonical fallback `EncodedTextIndex` in O(1) time.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`], [`SearchError::Profile`], or work interruptions from
    /// [`ReopenedTextIndex::open_archive`].
    pub(super) fn open_canonical_text_index(
        &self,
        work: &mut TextWork,
    ) -> Result<ReopenedTextIndex<'a>, SearchError> {
        work.record(|p| &mut p.history_text_index_opens, 1);
        ReopenedTextIndex::open_archive(self.canonical_text_blob, work)
    }

    /// Reads [`SlotOccSpan`] for region-local `slot` (or canonical slot when `slot_start` is
    /// [`Self::canonical_slot_start`]).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `slot` is out of bounds or page CRC32C fails.
    pub(super) fn slot_span(
        &self,
        slot_start: u32,
        slot_count: u32,
        slot: u32,
        work: &mut TextWork,
    ) -> Result<SlotOccSpan, SearchError> {
        if slot >= slot_count {
            return Err(corrupt_search("slot index out of region range"));
        }
        let global = slot_start
            .checked_add(slot)
            .ok_or_else(|| corrupt_search("slot index overflow"))?;
        let rec = self
            .slot_spans
            .record(global as usize, work, |p| &mut p.history_slot_pages)?;
        Ok(SlotOccSpan {
            occ_off: read_u32(rec, 0, "occ off")?,
            occ_len: read_u32(rec, 4, "occ len")?,
        })
    }

    /// Visits every [`SlotOccurrence`] in `span` belonging to `dir`, stopping early when `f`
    /// returns `false`, and records `SlotOccurrences` page checks via `work.record`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on out-of-bounds spans or page CRC32C failure, or any
    /// error returned by `f`.
    pub(super) fn visit_slot_occurrences(
        &self,
        dir: &RegionDirEntry,
        span: SlotOccSpan,
        work: &mut TextWork,
        mut f: impl FnMut(&mut TextWork, SlotOccurrence) -> Result<bool, SearchError>,
    ) -> Result<(), SearchError> {
        let rel_end = span
            .occ_off
            .checked_add(span.occ_len)
            .ok_or_else(|| corrupt_search("slot occ span overflow"))?;
        if rel_end > dir.occ_count {
            return Err(corrupt_search("slot occ span exceeds region occurrences"));
        }
        let lo = dir
            .occ_start
            .checked_add(span.occ_off)
            .ok_or_else(|| corrupt_search("slot occ global start overflow"))?
            as usize;
        let hi = lo + span.occ_len as usize;
        self.occurrences.visit_range(
            lo..hi,
            work,
            |p| &mut p.history_occ_pages,
            |work, _, rec| {
                let occ = decode_slot_occurrence(rec)?;
                f(work, occ)
            },
        )
    }

    /// Reads [`NodeInterval`] for region `dir` and local `node_id`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `node_id` or interval bounds are invalid or page CRC32C fails.
    pub(super) fn node_interval(
        &self,
        dir: &RegionDirEntry,
        node_id: u32,
        work: &mut TextWork,
    ) -> Result<NodeInterval, SearchError> {
        if node_id >= dir.node_count {
            return Err(corrupt_search("node id out of region range"));
        }
        let global = dir
            .node_start
            .checked_add(node_id)
            .ok_or_else(|| corrupt_search("node index overflow"))?;
        let rec = self
            .nodes
            .record(global as usize, work, |p| &mut p.history_node_pages)?;
        let ep_lo = read_u32(rec, 0, "ep lo")?;
        let ep_hi = read_u32(rec, 4, "ep hi")?;
        let message = read_u32(rec, 8, "message")?;
        let field_mask = rec[12];
        if ep_lo > ep_hi || ep_hi > dir.ep_count || (field_mask & !3) != 0 {
            return Err(corrupt_search("invalid node interval bounds"));
        }
        Ok(NodeInterval {
            ep_lo,
            ep_hi,
            message,
            field_mask,
        })
    }

    /// Visits endpoints in `[ep_lo, ep_hi)` of `dir`, stopping early when `f` returns `false`, and
    /// records `OrderedEndpoints` page checks via `work.record`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on bounds or page CRC32C failure, or any error from `f`.
    pub(super) fn visit_node_endpoints(
        &self,
        dir: &RegionDirEntry,
        interval: NodeInterval,
        work: &mut TextWork,
        mut f: impl FnMut(&mut TextWork, OrderedEndpoint) -> Result<bool, SearchError>,
    ) -> Result<(), SearchError> {
        let lo = dir
            .ep_start
            .checked_add(interval.ep_lo)
            .ok_or_else(|| corrupt_search("endpoint global start overflow"))?
            as usize;
        let hi = dir
            .ep_start
            .checked_add(interval.ep_hi)
            .ok_or_else(|| corrupt_search("endpoint global end overflow"))?
            as usize;
        self.endpoints.visit_range(
            lo..hi,
            work,
            |p| &mut p.history_endpoint_pages,
            |work, _, rec| {
                let ep = decode_ordered_endpoint(rec)?;
                f(work, ep)
            },
        )
    }

    /// Visits canonical occurrences in `span`, stopping early when `f` returns `false`, and
    /// records `Canonical` occurrence page checks via `work.record`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on bounds or page CRC32C failure, or any error from `f`.
    pub(super) fn visit_canonical_occurrences(
        &self,
        span: SlotOccSpan,
        work: &mut TextWork,
        mut f: impl FnMut(&mut TextWork, CanonicalOccurrence) -> Result<bool, SearchError>,
    ) -> Result<(), SearchError> {
        let lo = span.occ_off as usize;
        let hi = lo
            .checked_add(span.occ_len as usize)
            .ok_or_else(|| corrupt_search("canonical span overflow"))?;
        self.canonical_occs.visit_range(
            lo..hi,
            work,
            |p| &mut p.history_canonical_pages,
            |work, _, rec| {
                let occ = decode_canonical_occurrence(rec)?;
                f(work, occ)
            },
        )
    }

    /// Canonical `slot_spans` base index and count.
    pub(super) const fn canonical_slot_window(&self) -> (u32, u32) {
        (self.canonical_slot_start, self.canonical_slot_count)
    }

    /// Reads an optional role UTF-8 string using `role_base` (`dir.role_start` or `0` for global)
    /// and `role_count` (`dir.role_count` or total roles).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on out-of-bounds role ids or page CRC32C/UTF-8 failure,
    /// and [`SearchError::Resource`] if a cross-page role buffer cannot be admitted.
    pub(super) fn role_str(
        &self,
        role_base: u32,
        role_count: u32,
        role_id: u32,
        work: &mut TextWork,
    ) -> Result<ChargedRole<'a>, SearchError> {
        if role_id == NO_ROLE {
            return Ok(ChargedRole::None);
        }
        if role_id >= role_count {
            return Err(corrupt_search("role id out of range"));
        }
        let global = role_base
            .checked_add(role_id)
            .ok_or_else(|| corrupt_search("role index overflow"))?;
        let rec = self
            .roles
            .record(global as usize, work, |p| &mut p.history_role_pages)?;
        let entry = RoleDirEntry {
            off: read_u32(rec, 0, "role off")?,
            len: read_u32(rec, 4, "role len")?,
        };
        self.role_bytes
            .read_str(entry.off as usize, entry.len as usize, work)
    }

    /// Total number of role directory entries across the archive.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the role count exceeds `u32::MAX`.
    pub(super) fn total_roles(&self) -> Result<u32, SearchError> {
        u32::try_from(self.roles.count).map_err(|_| corrupt_search("role count overflows u32"))
    }
}

/// Decodes one [`SlotOccurrence`] record.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when the kind tag is invalid.
fn decode_slot_occurrence(rec: &[u8]) -> Result<SlotOccurrence, SearchError> {
    let kind = PartKind::from_tag(rec[20])
        .ok_or_else(|| corrupt_search("invalid slot occurrence kind"))?;
    Ok(SlotOccurrence {
        node_id: read_u32(rec, 0, "occ node")?,
        part_ordinal: read_u32(rec, 4, "occ part ordinal")?,
        text_ordinal: read_u32(rec, 8, "occ text ordinal")?,
        part_id: read_u32(rec, 12, "occ part id")?,
        role_id: read_u32(rec, 16, "occ role id")?,
        kind,
    })
}

/// Decodes one [`OrderedEndpoint`] record.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when the field tag is invalid.
fn decode_ordered_endpoint(rec: &[u8]) -> Result<OrderedEndpoint, SearchError> {
    let field = LogicalField::from_tag(rec[8])
        .ok_or_else(|| corrupt_search("invalid endpoint field tag"))?;
    Ok(OrderedEndpoint {
        row: read_u64(rec, 0, "endpoint row")?,
        field,
    })
}

/// Decodes one [`SensitiveOccRecord`] from `Section::Sensitive`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when field, kind, or escape tags are invalid.
fn decode_sensitive_occurrence(rec: &[u8]) -> Result<SensitiveOccRecord, SearchError> {
    let field = Field::from_tag(rec[8])
        .filter(|f| super::sensitive::as_sensitive_field(*f).is_some())
        .ok_or_else(|| corrupt_search("invalid sensitive field tag"))?;
    let kind =
        PartKind::from_tag(rec[9]).ok_or_else(|| corrupt_search("invalid sensitive kind tag"))?;
    let escaped = match rec[10] {
        0 => false,
        1 => true,
        _ => return Err(corrupt_search("invalid sensitive escape tag")),
    };
    Ok(SensitiveOccRecord {
        row: read_u64(rec, 0, "sensitive row")?,
        field,
        kind,
        escaped,
        role_id: read_u32(rec, 11, "sensitive role")?,
        message: read_u32(rec, 15, "sensitive message")?,
        part_ordinal: read_u32(rec, 19, "sensitive part")?,
        text_ordinal: read_u32(rec, 23, "sensitive text ordinal")?,
        val_off: read_u32(rec, 27, "sensitive val off")?,
        val_len: read_u32(rec, 31, "sensitive val len")?,
    })
}

/// Decodes one [`CanonicalOccurrence`] record.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when field or kind tags are invalid.
fn decode_canonical_occurrence(rec: &[u8]) -> Result<CanonicalOccurrence, SearchError> {
    let field = LogicalField::from_tag(rec[8])
        .ok_or_else(|| corrupt_search("invalid canonical field tag"))?;
    let kind =
        PartKind::from_tag(rec[9]).ok_or_else(|| corrupt_search("invalid canonical kind tag"))?;
    Ok(CanonicalOccurrence {
        row: read_u64(rec, 0, "canonical row")?,
        field,
        kind,
        role_id: read_u32(rec, 10, "canonical role")?,
        message: read_u32(rec, 14, "canonical message")?,
        part_ordinal: read_u32(rec, 18, "canonical part")?,
        text_ordinal: read_u32(rec, 22, "canonical text")?,
    })
}

/// Encodes `binding` to a compact 2-bit header tag (`1` = Input, `2` = Output, `3` = Both).
pub(super) fn binding_tag(binding: &HistoryBinding) -> u8 {
    let mut tag = 0_u8;
    if binding.contains_logical_field(LogicalField::Input) {
        tag |= 1;
    }
    if binding.contains_logical_field(LogicalField::Output) {
        tag |= 2;
    }
    tag
}

/// Computes exact serialized byte length of a `PagedTable` with `count` records of `rec_bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if byte lengths overflow `usize`.
pub(super) fn paged_table_len(count: usize, rec_bytes: usize) -> Result<usize, SearchError> {
    if count == 0 {
        return Ok(0);
    }
    let pages = count.div_ceil(PAGE_RECORDS);
    let data = count
        .checked_mul(rec_bytes)
        .ok_or_else(|| corrupt_search("paged table data size overflow"))?;
    let crcs = pages
        .checked_mul(PAGE_CRC_BYTES)
        .ok_or_else(|| corrupt_search("paged table crc size overflow"))?;
    data.checked_add(crcs)
        .ok_or_else(|| corrupt_search("paged table total size overflow"))
}

/// Computes exact serialized byte length of `PagedBytes` chunks with `total_bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if byte lengths overflow `usize`.
pub(super) fn paged_bytes_len(total_bytes: usize) -> Result<usize, SearchError> {
    if total_bytes == 0 {
        return Ok(0);
    }
    let pages = total_bytes.div_ceil(BYTE_PAGE_BYTES);
    let crcs = pages
        .checked_mul(PAGE_CRC_BYTES)
        .ok_or_else(|| corrupt_search("byte pages crc size overflow"))?;
    total_bytes
        .checked_add(crcs)
        .ok_or_else(|| corrupt_search("byte pages total size overflow"))
}

/// Computes domain-separated CRC32C for one reverse-map page.
pub(super) fn page_crc32c(section_tag: u8, page_idx: u32, payload: &[u8]) -> u32 {
    let mut crc = crc32c::crc32c(&[b'W', b'H', b'X', section_tag]);
    crc = crc32c::crc32c_append(crc, &page_idx.to_le_bytes());
    crc32c::crc32c_append(crc, payload)
}

/// Writes records in `PAGE_RECORDS` chunks into `out`, appending a domain-separated CRC32C trailer
/// after every page.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] if `out` growth is refused.
pub(super) fn write_paged_records(
    section: HistoryTextSection,
    rec_bytes: usize,
    count: usize,
    raw_records: &[u8],
    out: &mut Charged<u8>,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    debug_assert_eq!(raw_records.len(), count * rec_bytes);
    if count == 0 {
        return Ok(());
    }
    let pages = count.div_ceil(PAGE_RECORDS);
    for page_idx in 0..pages {
        let rec_lo = page_idx * PAGE_RECORDS;
        let rec_hi = (rec_lo + PAGE_RECORDS).min(count);
        let slice = &raw_records[rec_lo * rec_bytes..rec_hi * rec_bytes];
        out.extend_from_slice(slice, work)?;
        let page_u32 =
            u32::try_from(page_idx).map_err(|_| corrupt_search("page index overflows u32"))?;
        let crc = page_crc32c(section as u8, page_u32, slice);
        out.extend_from_slice(&crc.to_le_bytes(), work)?;
    }
    Ok(())
}

/// Writes raw bytes in [`BYTE_PAGE_BYTES`] chunks into `out`, appending a domain-separated CRC32C
/// trailer after every chunk.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] if `out` growth is refused.
pub(super) fn write_paged_bytes(
    section: HistoryTextSection,
    raw: &[u8],
    out: &mut Charged<u8>,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    if raw.is_empty() {
        return Ok(());
    }
    let pages = raw.len().div_ceil(BYTE_PAGE_BYTES);
    for page_idx in 0..pages {
        let lo = page_idx * BYTE_PAGE_BYTES;
        let hi = (lo + BYTE_PAGE_BYTES).min(raw.len());
        let chunk = &raw[lo..hi];
        out.extend_from_slice(chunk, work)?;
        let page_u32 =
            u32::try_from(page_idx).map_err(|_| corrupt_search("page index overflows u32"))?;
        let crc = page_crc32c(section as u8, page_u32, chunk);
        out.extend_from_slice(&crc.to_le_bytes(), work)?;
    }
    Ok(())
}

/// Reads a little-endian `u16` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when fewer than 2 bytes remain.
fn read_u16(bytes: &[u8], offset: usize, label: &str) -> Result<u16, SearchError> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| corrupt_search(format!("truncated {label} at {offset}")))?;
    let arr: [u8; 2] = slice
        .try_into()
        .map_err(|_| corrupt_search(format!("invalid {label} width")))?;
    Ok(u16::from_le_bytes(arr))
}

/// Reads a little-endian `u32` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when fewer than 4 bytes remain.
pub(super) fn read_u32(bytes: &[u8], offset: usize, label: &str) -> Result<u32, SearchError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| corrupt_search(format!("truncated {label} at {offset}")))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| corrupt_search(format!("invalid {label} width")))?;
    Ok(u32::from_le_bytes(arr))
}

/// Reads a little-endian `i32` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when fewer than 4 bytes remain.
fn read_i32(bytes: &[u8], offset: usize, label: &str) -> Result<i32, SearchError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| corrupt_search(format!("truncated {label} at {offset}")))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| corrupt_search(format!("invalid {label} width")))?;
    Ok(i32::from_le_bytes(arr))
}

/// Reads a little-endian `u64` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when fewer than 8 bytes remain.
fn read_u64(bytes: &[u8], offset: usize, label: &str) -> Result<u64, SearchError> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| corrupt_search(format!("truncated {label} at {offset}")))?;
    let arr: [u8; 8] = slice
        .try_into()
        .map_err(|_| corrupt_search(format!("invalid {label} width")))?;
    Ok(u64::from_le_bytes(arr))
}
