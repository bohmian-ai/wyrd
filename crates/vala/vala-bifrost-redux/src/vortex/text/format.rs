//! Self-contained binary layout and immutable range views for detached file-local
//! text posting indexes.
//!
//! Each encoded field index has a validated header ([`TextIndexHeader`]) and
//! six independently addressable sections ([`TextSection`]):
//! - [`TextSection::Nulls`]: packed row validity bitmap (when nulls exist)
//! - [`TextSection::Lengths`]: packed per-row exact token lengths
//! - [`TextSection::Dictionary`]: sorted normalized keys and term/entry/id offsets
//! - [`TextSection::Ids`]: delta-varint compressed ascending matching row IDs
//! - [`TextSection::Frequencies`]: packed per-posting term frequencies
//! - [`TextSection::Positions`]: per-entry varint `(position, start, len)` streams
//!
//! Callers may bind [`TextIndexRanges`] directly to independent immutable byte
//! slices or slice them from a single archive buffer via
//! [`TextIndexRanges::from_archive`]. Reading a subset of ranges never reads or
//! decodes unused sections or original body values.

use std::ops::Range;

use super::answer::Hit;
use super::error::SearchError;
use super::index::BLOCK;
use super::work::{ChargeKind, Charged, ChargedString, TextWork, WorkUnit};

/// Per-thread observer tracking raw [`DictionaryView::term_key`] slice reads
/// between consecutive real [`TextWork::check`] polls.
#[cfg(test)]
struct DictKeyReadObserver {
    /// Raw key reads accumulated since the previous poll.
    current: usize,
    /// Completed per-poll raw key read counts in chronological order.
    intervals: Vec<usize>,
}

#[cfg(test)]
thread_local! {
    /// Thread-local active dictionary read observer installed during tests.
    static DICT_KEY_READS_FOR_TEST: std::cell::RefCell<Option<DictKeyReadObserver>> =
        const { std::cell::RefCell::new(None) };
}

/// Flushes the current interval of raw [`DictionaryView::term_key`] reads at a
/// real [`TextWork::check`] poll.
#[cfg(test)]
pub(super) fn flush_dictionary_key_read_interval_for_test() {
    DICT_KEY_READS_FOR_TEST.with(|slot| {
        if let Some(obs) = &mut *slot.borrow_mut() {
            let completed = std::mem::take(&mut obs.current);
            obs.intervals.push(completed);
        }
    });
}

/// Records raw [`DictionaryView::term_key`] slice reads between consecutive real
/// [`TextWork::check`] polls (plus the final open interval at exit), without
/// changing production behavior or metrics.
#[cfg(test)]
pub(super) fn observe_dictionary_key_reads_for_test<R>(f: impl FnOnce() -> R) -> (R, Vec<usize>) {
    /// Restores the previously installed thread-local observer when leaving the
    /// observed scope, including on unwind.
    struct Reset(Option<DictKeyReadObserver>);
    impl Drop for Reset {
        fn drop(&mut self) {
            DICT_KEY_READS_FOR_TEST.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let previous = DICT_KEY_READS_FOR_TEST.with(|slot| {
        slot.borrow_mut().replace(DictKeyReadObserver {
            current: 0,
            intervals: Vec::new(),
        })
    });
    let _reset = Reset(previous);
    let result = f();
    let intervals = DICT_KEY_READS_FOR_TEST.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(mut obs) = guard.take() else {
            return Vec::new();
        };
        obs.intervals.push(obs.current);
        obs.intervals
    });
    (result, intervals)
}

/// Validated UTF-8 dictionary key together with its archive-borrowed byte slice.
///
/// Short keys (`<= CRC_CHUNK_BYTES`, i.e., `<= 4 KiB`) validate in one bounded
/// step and borrow directly from the archive with zero allocation; longer keys
/// validate and assemble chunk-by-chunk into a [`ChargedString`] so no unbounded
/// whole-key `std::str::from_utf8` ever runs.
#[derive(Debug)]
pub(super) enum ValidatedKey<'a> {
    /// Short key borrowed zero-copy after single-chunk UTF-8 validation.
    Borrowed(&'a str),
    /// Long key validated and assembled in `<= 4 KiB` chunks inside [`ChargedString`]
    /// while retaining the archive-lifetime slice for downstream posting refs.
    Chunked {
        /// Archive-lifetime slice already proved UTF-8 chunk-by-chunk.
        raw: &'a [u8],
        /// Chunk-assembled validated UTF-8 text admitted in charged scratch.
        text: ChargedString,
    },
}

impl<'a> ValidatedKey<'a> {
    /// Borrows the validated UTF-8 text.
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Chunked { text, .. } => text.as_str(),
        }
    }

    /// Borrows the key's archive-lifetime byte slice (`'a`).
    pub(super) fn raw_bytes(&self) -> &'a [u8] {
        match self {
            Self::Borrowed(s) => s.as_bytes(),
            Self::Chunked { raw, .. } => raw,
        }
    }
}

/// Observed `(ordinal, key)` neighborhood returned by one binary-search probe.
pub(super) struct ProbeNeighborhood<'a> {
    /// Immediate left neighbor `(id - 1, key)`, when `id > 0`.
    pub(super) left: Option<(u32, ValidatedKey<'a>)>,
    /// Probed midpoint `(id, key)`.
    pub(super) mid: (u32, ValidatedKey<'a>),
    /// Immediate right neighbor `(id + 1, key)`, when `id + 1 < term_count`.
    pub(super) right: Option<(u32, ValidatedKey<'a>)>,
}

/// Validates every `(ordinal, key)` pair in `probe` against the nearest
/// consumed `low_edge` and `high_edge`, requiring strict key ordering for
/// distinct ordinals and identical keys for repeated inspections of an ordinal.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if any observed pair contradicts either edge.
pub(super) fn check_probe_edges(
    probe: &ProbeNeighborhood<'_>,
    low_edge: Option<(u32, &str)>,
    high_edge: Option<(u32, &str)>,
) -> Result<(), SearchError> {
    for (ord, key) in [probe.left.as_ref(), Some(&probe.mid), probe.right.as_ref()]
        .into_iter()
        .flatten()
    {
        for edge in [low_edge, high_edge].into_iter().flatten() {
            let valid = match ord.cmp(&edge.0) {
                std::cmp::Ordering::Less => key.raw_bytes() < edge.1.as_bytes(),
                std::cmp::Ordering::Equal => key.raw_bytes() == edge.1.as_bytes(),
                std::cmp::Ordering::Greater => key.raw_bytes() > edge.1.as_bytes(),
            };
            if !valid {
                return Err(SearchError::corrupt(
                    "dictionary keys are not strictly ascending",
                ));
            }
        }
    }
    Ok(())
}

/// Magic bytes identifying a detached file-local text posting index (`WYTI`).
pub(super) const INDEX_MAGIC: &[u8; 4] = b"WYTI";

/// Current binary format version for detached text posting indexes.
pub(super) const INDEX_VERSION: u32 = 1;

/// Coverage marker encoding complete field coverage (`1`).
pub(super) const COVERAGE_COMPLETE: u8 = 1;

/// Fixed byte length of the header prefix before variable analyzer bytes.
pub(super) const FIXED_HEADER_BYTES: usize = 40;

/// Number of independently addressable sections in an encoded archive.
pub(super) const SECTION_COUNT: usize = 6;

/// Size in bytes of the section directory (`SECTION_COUNT * (offset: u32, len: u32)`).
pub(super) const SECTION_DIR_BYTES: usize = SECTION_COUNT * 8;

/// Maximum bytes in a 32-bit unsigned LEB128 varint.
const MAX_VARINT_BYTES: usize = 5;

/// Byte width of each trailing per-block/page CRC32C tag (`u32` LE).
pub(super) const BLOCK_CRC_BYTES: usize = 4;

/// Number of validity bitmap bytes grouped into each CRC32C-verified [`TextSection::Nulls`] page.
pub(super) const NULLS_PAGE_BYTES: usize = 64;

/// Maximum input bytes hashed in one CRC32C step before consulting [`TextWork::input_room`].
const CRC_CHUNK_BYTES: usize = 4_096;

/// Maximum byte length allowed for a serialized analyzer revision string.
pub(super) const MAX_ANALYZER_REVISION_BYTES: usize = 128;

/// Computes the domain-separated CRC32C checksum covering the fixed header and
/// analyzer revision bytes (immediately before the trailing header CRC32C).
#[must_use]
pub(super) fn header_crc32c(header_prefix: &[u8]) -> u32 {
    let crc = crc32c::crc32c(b"WTH\0");
    crc32c::crc32c_append(crc, header_prefix)
}

/// Appends `payload` into `crc` in bounded slices (`<= 4 KiB`), metering and
/// checking [`WorkUnit::InputBytes`] before each slice.
///
/// # Errors
///
/// Propagates interruptions observed via [`TextWork::input_room`] /
/// [`TextWork::advance`].
fn crc32c_chunked(mut crc: u32, payload: &[u8], work: &mut TextWork) -> Result<u32, SearchError> {
    let mut offset = 0usize;
    while offset < payload.len() {
        let room = work.input_room(1)?;
        let chunk_len = room.min(CRC_CHUNK_BYTES).min(payload.len() - offset);
        crc = crc32c::crc32c_append(crc, &payload[offset..offset + chunk_len]);
        offset += chunk_len;
        work.advance(WorkUnit::InputBytes, chunk_len)?;
    }
    Ok(crc)
}

/// Validates `bytes` as UTF-8 in `<= work.input_room(4)?.min(CRC_CHUNK_BYTES)`-byte
/// chunks, metering [`WorkUnit::InputBytes`] cumulatively across repeated keys
/// and long keys.
///
/// Keys within one bounded chunk (`<= 4 KiB`) validate in a single step and
/// borrow zero-copy; longer keys assemble chunk-by-chunk inside [`ChargedString`]
/// without any whole-buffer `std::str::from_utf8` call.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] on invalid UTF-8, [`SearchError::Resource`]
/// if scratch growth is refused on long keys, and propagates interruptions
/// observed via [`TextWork::input_room`] / [`TextWork::advance`].
pub(super) fn validate_utf8_chunked<'a>(
    bytes: &'a [u8],
    work: &mut TextWork,
) -> Result<ValidatedKey<'a>, SearchError> {
    if bytes.len() <= CRC_CHUNK_BYTES {
        let _ = work.input_room(bytes.len())?;
        let valid = std::str::from_utf8(bytes)
            .map_err(|_| SearchError::corrupt("dictionary key is not valid UTF-8"))?;
        work.advance(WorkUnit::InputBytes, bytes.len())?;
        return Ok(ValidatedKey::Borrowed(valid));
    }
    let mut text = ChargedString::new(work, ChargeKind::Scratch);
    let mut at = 0usize;
    while at < bytes.len() {
        let room = work.input_room(4)?.min(CRC_CHUNK_BYTES);
        let end = (at + room).min(bytes.len());
        let valid_chunk = match std::str::from_utf8(&bytes[at..end]) {
            Ok(valid) => valid,
            Err(err) if err.valid_up_to() > 0 => {
                std::str::from_utf8(&bytes[at..at + err.valid_up_to()])
                    .expect("prefix up to valid_up_to is valid UTF-8")
            }
            Err(err) if err.error_len().is_none() && end < bytes.len() => {
                let scalar_end = (at + 4).min(bytes.len());
                match std::str::from_utf8(&bytes[at..scalar_end]) {
                    Ok(valid) => valid,
                    Err(e2) if e2.valid_up_to() > 0 => {
                        std::str::from_utf8(&bytes[at..at + e2.valid_up_to()])
                            .expect("prefix up to valid_up_to is valid UTF-8")
                    }
                    Err(_) => {
                        return Err(SearchError::corrupt("dictionary key is not valid UTF-8"));
                    }
                }
            }
            Err(_) => return Err(SearchError::corrupt("dictionary key is not valid UTF-8")),
        };
        text.push_str(valid_chunk, work)?;
        work.advance(WorkUnit::InputBytes, valid_chunk.len())?;
        at += valid_chunk.len();
    }
    Ok(ValidatedKey::Chunked { raw: bytes, text })
}

/// Computes a domain-separated CRC32C checksum bound to `section`, primary
/// index `primary_id` (term ID, page index, or entry index), and secondary
/// `block_idx` (`0` for single-level paged or entry sections).
#[must_use]
pub(super) fn section_block_crc32c(
    section: TextSection,
    primary_id: u32,
    block_idx: u32,
    payload: &[u8],
) -> u32 {
    let mut crc = crc32c::crc32c(&[b'W', b'T', b'B', section as u8]);
    crc = crc32c::crc32c_append(crc, &primary_id.to_le_bytes());
    crc = crc32c::crc32c_append(crc, &block_idx.to_le_bytes());
    crc32c::crc32c_append(crc, payload)
}

/// Computes a domain-separated CRC32C checksum bound to `section`, `primary_id`,
/// and `block_idx`, metering variable-length `payload` in `<= 4 KiB` chunks
/// against [`WorkUnit::InputBytes`].
///
/// # Errors
///
/// Propagates interruptions observed via [`TextWork::input_room`] /
/// [`TextWork::advance`].
pub(super) fn section_block_crc32c_metered(
    section: TextSection,
    primary_id: u32,
    block_idx: u32,
    payload: &[u8],
    work: &mut TextWork,
) -> Result<u32, SearchError> {
    let mut crc = crc32c::crc32c(&[b'W', b'T', b'B', section as u8]);
    crc = crc32c::crc32c_append(crc, &primary_id.to_le_bytes());
    crc = crc32c::crc32c_append(crc, &block_idx.to_le_bytes());
    crc32c_chunked(crc, payload, work)
}

/// Decodes and CRC32C-validates one length-prefixed `Ids` posting block from
/// `slice` at `*byte_pos`, metering block CRC hashing against [`WorkUnit::InputBytes`]
/// and returning its borrowed delta-varint payload slice.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if the length varint is zero or exceeds
/// `BLOCK * MAX_VARINT_BYTES`, or if the payload or CRC32C trailer is
/// truncated, overflows, or fails checksum verification, plus interruptions from
/// CRC input metering.
pub(super) fn decode_ids_block<'a>(
    slice: &'a [u8],
    byte_pos: &mut usize,
    term_id: u32,
    block_idx: u32,
    work: &mut TextWork,
) -> Result<&'a [u8], SearchError> {
    let payload_len = decode_u32_varint(slice, byte_pos)? as usize;
    if payload_len == 0 || payload_len > BLOCK * MAX_VARINT_BYTES {
        return Err(SearchError::corrupt(format!(
            "ids block ({term_id}, {block_idx}) payload length {payload_len} is out of bounds"
        )));
    }
    let payload_end = byte_pos
        .checked_add(payload_len)
        .ok_or_else(|| SearchError::corrupt("ids block payload length overflows"))?;
    let payload = slice
        .get(*byte_pos..payload_end)
        .ok_or_else(|| SearchError::corrupt("ids block payload is truncated"))?;
    *byte_pos = payload_end;
    let expected_crc = read_u32(slice, *byte_pos, "ids block crc32c")?;
    *byte_pos += BLOCK_CRC_BYTES;
    let computed_crc =
        section_block_crc32c_metered(TextSection::Ids, term_id, block_idx, payload, work)?;
    if expected_crc != computed_crc {
        return Err(SearchError::corrupt(format!(
            "ids block ({term_id}, {block_idx}) failed crc32c"
        )));
    }
    Ok(payload)
}

/// Computes the exact byte length of a `BLOCK`-paged integer section holding
/// `count` entries of `width` bytes each, with one 4-byte CRC32C per page.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if the byte size overflows `usize`.
pub(super) fn paged_section_len(count: u32, width: u8) -> Result<usize, SearchError> {
    let count = count as usize;
    if count == 0 {
        return Ok(0);
    }
    let w = width as usize;
    let full_pages = count / BLOCK;
    let tail = count % BLOCK;
    let full_page_bytes = BLOCK
        .checked_mul(w)
        .and_then(|v| v.checked_add(BLOCK_CRC_BYTES))
        .ok_or_else(|| SearchError::corrupt("paged section width overflows"))?;
    let mut total = full_pages
        .checked_mul(full_page_bytes)
        .ok_or_else(|| SearchError::corrupt("paged section byte size overflows"))?;
    if tail > 0 {
        let tail_bytes = tail
            .checked_mul(w)
            .and_then(|v| v.checked_add(BLOCK_CRC_BYTES))
            .ok_or_else(|| SearchError::corrupt("paged section tail overflows"))?;
        total = total
            .checked_add(tail_bytes)
            .ok_or_else(|| SearchError::corrupt("paged section total overflows"))?;
    }
    Ok(total)
}

/// Computes the exact byte length of the `NULLS_PAGE_BYTES`-paged validity
/// bitmap for `row_count` rows, including trailing per-page CRC32C tags.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if byte arithmetic overflows `usize`.
pub(super) fn paged_nulls_len(row_count: u32) -> Result<usize, SearchError> {
    let bitmap_bytes = (row_count as usize).div_ceil(8);
    if bitmap_bytes == 0 {
        return Ok(0);
    }
    let full_pages = bitmap_bytes / NULLS_PAGE_BYTES;
    let rem = bitmap_bytes % NULLS_PAGE_BYTES;
    let mut total = full_pages
        .checked_mul(NULLS_PAGE_BYTES + BLOCK_CRC_BYTES)
        .ok_or_else(|| SearchError::corrupt("nulls paged size overflows"))?;
    if rem > 0 {
        total = total
            .checked_add(rem + BLOCK_CRC_BYTES)
            .ok_or_else(|| SearchError::corrupt("nulls paged tail overflows"))?;
    }
    Ok(total)
}

/// Reads and CRC32C-validates the page containing `index` in a `BLOCK`-paged
/// integer section, returning the packed integer at `index`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if `index` or its enclosing page is out of
/// bounds or fails CRC32C verification.
fn read_paged_uint(
    bytes: &[u8],
    section: TextSection,
    index: u32,
    count: u32,
    width: u8,
) -> Result<u32, SearchError> {
    let idx = index as usize;
    let count = count as usize;
    let w = width as usize;
    let page_idx = idx / BLOCK;
    let in_page = idx % BLOCK;
    let page_items = BLOCK.min(count - page_idx * BLOCK);
    let page_stride = BLOCK * w + BLOCK_CRC_BYTES;
    let page_start = page_idx * page_stride;
    let payload_len = page_items * w;
    let payload = bytes
        .get(page_start..page_start + payload_len)
        .ok_or_else(|| SearchError::corrupt("paged section payload out of bounds"))?;
    let expected_crc = read_u32(bytes, page_start + payload_len, "page crc32c")?;
    let page_id = u32::try_from(page_idx)
        .map_err(|_| SearchError::corrupt("paged section page index overflows u32"))?;
    if expected_crc != section_block_crc32c(section, page_id, 0, payload) {
        return Err(SearchError::corrupt(format!(
            "section {section:?} page {page_id} failed crc32c"
        )));
    }
    read_packed_uint(payload, in_page, width)
}

/// Separately addressable byte ranges of one detached text posting index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum TextSection {
    /// Packed row validity bitmap (`row_count.div_ceil(8)` bytes when nulls exist).
    Nulls = 0,
    /// Packed exact token counts per row (`row_count * length_width` bytes).
    Lengths = 1,
    /// Sorted normalized term keys and term/entry/id offset tables.
    Dictionary = 2,
    /// Delta-varint compressed ascending matching row IDs per term.
    Ids = 3,
    /// Packed term frequencies per posting entry (`posting_count * freq_width` bytes).
    Frequencies = 4,
    /// Per-entry offsets and varint `(position, source_start, source_len)` streams.
    Positions = 5,
}

/// Validated metadata header of a detached text posting index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextIndexHeader<'a> {
    /// Positive Iceberg/Parquet field ID the index covers.
    field_id: i32,
    /// Pinned analyzer revision string that produced the terms and positions.
    analyzer: &'a str,
    /// Total number of rows in the indexed batch in final order.
    row_count: u32,
    /// Number of distinct normalized terms in the dictionary.
    term_count: u32,
    /// Total `(term, row)` posting entries across all terms.
    posting_count: u32,
    /// Total indexed token occurrences across all rows and terms.
    position_count: u32,
    /// Maximum token count of any non-null row (`0` when all rows are null or empty).
    max_doc_length: u32,
    /// Whether the indexed column contains any null rows.
    has_nulls: bool,
    /// Byte width (`1`, `2`, or `4`) of each entry in [`TextSection::Lengths`].
    length_width: u8,
    /// Byte width (`1`, `2`, or `4`) of each entry in [`TextSection::Frequencies`].
    freq_width: u8,
    /// Byte length of the serialized header in `header` / archive bytes.
    header_len: usize,
}

impl<'a> TextIndexHeader<'a> {
    /// Parses and validates the header prefix from `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `bytes` is truncated, carries an
    /// unrecognized magic or version, indicates partial or unknown coverage,
    /// has a non-positive field ID, invalid integer widths, invalid analyzer
    /// UTF-8, or inconsistent counts.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, SearchError> {
        if bytes.len() < FIXED_HEADER_BYTES {
            return Err(SearchError::corrupt("text index header is truncated"));
        }
        if &bytes[0..4] != INDEX_MAGIC {
            return Err(SearchError::corrupt("invalid text index magic"));
        }
        let version = read_u32(bytes, 4, "index version")?;
        if version != INDEX_VERSION {
            return Err(SearchError::corrupt(format!(
                "unsupported text index format version {version}"
            )));
        }
        let field_id = read_i32(bytes, 8, "field id")?;
        if field_id <= 0 {
            return Err(SearchError::corrupt(format!(
                "text index field id {field_id} must be positive"
            )));
        }
        let coverage = bytes[12];
        if coverage != COVERAGE_COMPLETE {
            return Err(SearchError::corrupt(format!(
                "text index coverage tag {coverage} is not complete"
            )));
        }
        let has_nulls = match bytes[13] {
            0 => false,
            1 => true,
            other => {
                return Err(SearchError::corrupt(format!(
                    "invalid text index null flag {other}"
                )));
            }
        };
        let length_width = bytes[14];
        let freq_width = bytes[15];
        if !matches!(length_width, 1 | 2 | 4) || !matches!(freq_width, 1 | 2 | 4) {
            return Err(SearchError::corrupt(format!(
                "invalid text index packed widths ({length_width}, {freq_width})"
            )));
        }
        let row_count = read_u32(bytes, 16, "row count")?;
        let term_count = read_u32(bytes, 20, "term count")?;
        let posting_count = read_u32(bytes, 24, "posting count")?;
        let position_count = read_u32(bytes, 28, "position count")?;
        let max_doc_length = read_u32(bytes, 32, "max doc length")?;
        let analyzer_len = read_u32(bytes, 36, "analyzer length")? as usize;
        if analyzer_len == 0 || analyzer_len > MAX_ANALYZER_REVISION_BYTES {
            return Err(SearchError::corrupt(
                "text index analyzer string length is invalid",
            ));
        }
        let analyzer_end = FIXED_HEADER_BYTES
            .checked_add(analyzer_len)
            .ok_or_else(|| SearchError::corrupt("analyzer length overflows header"))?;
        let header_len = analyzer_end
            .checked_add(BLOCK_CRC_BYTES)
            .ok_or_else(|| SearchError::corrupt("header crc overflows header"))?;
        if bytes.len() < header_len {
            return Err(SearchError::corrupt(
                "text index header or analyzer string is truncated",
            ));
        }
        let expected_crc = read_u32(bytes, analyzer_end, "text index header crc32c")?;
        if expected_crc != header_crc32c(&bytes[..analyzer_end]) {
            return Err(SearchError::corrupt("text index header failed crc32c"));
        }
        let analyzer = std::str::from_utf8(&bytes[FIXED_HEADER_BYTES..analyzer_end])
            .map_err(|_| SearchError::corrupt("text index analyzer revision is not UTF-8"))?;

        if width_for_max(max_doc_length) != length_width {
            return Err(SearchError::corrupt(
                "text index length width disagrees with max_doc_length",
            ));
        }
        if freq_width > length_width {
            return Err(SearchError::corrupt(
                "text index frequency width exceeds length width",
            ));
        }
        if (row_count == 0 && (term_count > 0 || max_doc_length > 0))
            || (term_count == 0 && (posting_count > 0 || position_count > 0 || max_doc_length > 0))
            || (posting_count < term_count)
            || (position_count < posting_count)
        {
            return Err(SearchError::corrupt(
                "text index header counts are inconsistent",
            ));
        }
        Ok(Self {
            field_id,
            analyzer,
            row_count,
            term_count,
            posting_count,
            position_count,
            max_doc_length,
            has_nulls,
            length_width,
            freq_width,
            header_len,
        })
    }

    /// Positive field ID the index covers.
    #[must_use]
    pub const fn field_id(&self) -> i32 {
        self.field_id
    }

    /// Pinned analyzer revision string recorded in the header.
    #[must_use]
    pub const fn analyzer(&self) -> &'a str {
        self.analyzer
    }

    /// Number of indexed rows in final order.
    #[must_use]
    pub const fn row_count(&self) -> u32 {
        self.row_count
    }

    /// Number of distinct dictionary terms.
    #[must_use]
    pub const fn term_count(&self) -> u32 {
        self.term_count
    }

    /// Total `(term, row)` posting entries.
    #[must_use]
    pub const fn posting_count(&self) -> u32 {
        self.posting_count
    }

    /// Total indexed token occurrences.
    #[must_use]
    pub const fn position_count(&self) -> u32 {
        self.position_count
    }

    /// Maximum token length of any non-null document.
    #[must_use]
    pub const fn max_doc_length(&self) -> u32 {
        self.max_doc_length
    }

    /// Whether the indexed column contains null values.
    #[must_use]
    pub const fn has_nulls(&self) -> bool {
        self.has_nulls
    }

    /// Byte width of entries in [`TextSection::Lengths`].
    #[must_use]
    pub const fn length_width(&self) -> u8 {
        self.length_width
    }

    /// Byte width of entries in [`TextSection::Frequencies`].
    #[must_use]
    pub const fn freq_width(&self) -> u8 {
        self.freq_width
    }

    /// Byte length of the serialized header prefix.
    #[must_use]
    pub const fn header_len(&self) -> usize {
        self.header_len
    }
}

/// Borrowed immutable byte slices for one detached text posting index.
///
/// Unused optional ranges may be omitted (`None`) when running selective
/// operations (for example, omitting `frequencies`, `lengths`, and `positions`
/// for a term count, or omitting `frequencies` and `lengths` for an unscored
/// phrase).
#[derive(Debug, Clone, Copy)]
pub struct TextIndexRanges<'a> {
    /// Serialized [`TextIndexHeader`] bytes.
    pub header: &'a [u8],
    /// [`TextSection::Dictionary`] bytes.
    pub dictionary: &'a [u8],
    /// [`TextSection::Ids`] bytes.
    pub ids: &'a [u8],
    /// [`TextSection::Nulls`] bytes when present.
    pub nulls: Option<&'a [u8]>,
    /// [`TextSection::Frequencies`] bytes when supplied.
    pub frequencies: Option<&'a [u8]>,
    /// [`TextSection::Lengths`] bytes when supplied.
    pub lengths: Option<&'a [u8]>,
    /// [`TextSection::Positions`] bytes when supplied.
    pub positions: Option<&'a [u8]>,
}

impl<'a> TextIndexRanges<'a> {
    /// Slices all section ranges from a single encoded archive buffer without
    /// reading or decoding section payloads.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when the header or section directory
    /// is truncated, out of bounds, overlapping, or out of order.
    pub fn from_archive(bytes: &'a [u8]) -> Result<Self, SearchError> {
        let parsed = TextIndexHeader::parse(bytes)?;
        let dir_start = parsed.header_len;
        let dir_end = dir_start
            .checked_add(SECTION_DIR_BYTES)
            .ok_or_else(|| SearchError::corrupt("section directory overflows usize"))?;
        if bytes.len() < dir_end {
            return Err(SearchError::corrupt(
                "text index section directory is truncated",
            ));
        }

        let mut spans: [Range<usize>; SECTION_COUNT] = std::array::from_fn(|_| 0..0);
        let mut cursor = dir_end;
        for (idx, slot) in spans.iter_mut().enumerate() {
            let entry = dir_start + idx * 8;
            let off = read_u32(bytes, entry, "section offset")? as usize;
            let len = read_u32(bytes, entry + 4, "section length")? as usize;
            let end = off
                .checked_add(len)
                .ok_or_else(|| SearchError::corrupt("section range overflows usize"))?;
            if off < cursor || end > bytes.len() {
                return Err(SearchError::corrupt(format!(
                    "section {idx} range {off}..{end} is invalid for {} byte archive",
                    bytes.len()
                )));
            }
            *slot = off..end;
            cursor = end;
        }
        if cursor != bytes.len() {
            return Err(SearchError::corrupt(format!(
                "text index archive has trailing or gap bytes: ended at {cursor}, len {}",
                bytes.len()
            )));
        }

        let nulls_slice = &bytes[spans[TextSection::Nulls as usize].clone()];
        let nulls = if parsed.has_nulls {
            Some(nulls_slice)
        } else if nulls_slice.is_empty() {
            None
        } else {
            return Err(SearchError::corrupt(
                "non-empty nulls section when has_nulls is false",
            ));
        };

        Ok(Self {
            header: &bytes[..parsed.header_len],
            dictionary: &bytes[spans[TextSection::Dictionary as usize].clone()],
            ids: &bytes[spans[TextSection::Ids as usize].clone()],
            nulls,
            frequencies: Some(&bytes[spans[TextSection::Frequencies as usize].clone()]),
            lengths: Some(&bytes[spans[TextSection::Lengths as usize].clone()]),
            positions: Some(&bytes[spans[TextSection::Positions as usize].clone()]),
        })
    }

    /// Replaces the [`TextSection::Nulls`] range slice.
    #[must_use]
    pub const fn with_nulls(mut self, nulls: Option<&'a [u8]>) -> Self {
        self.nulls = nulls;
        self
    }

    /// Replaces the [`TextSection::Dictionary`] range slice.
    #[must_use]
    pub const fn with_dictionary(mut self, dictionary: &'a [u8]) -> Self {
        self.dictionary = dictionary;
        self
    }

    /// Replaces the [`TextSection::Ids`] range slice.
    #[must_use]
    pub const fn with_ids(mut self, ids: &'a [u8]) -> Self {
        self.ids = ids;
        self
    }

    /// Replaces the [`TextSection::Frequencies`] range slice.
    #[must_use]
    pub const fn with_frequencies(mut self, frequencies: Option<&'a [u8]>) -> Self {
        self.frequencies = frequencies;
        self
    }

    /// Replaces the [`TextSection::Lengths`] range slice.
    #[must_use]
    pub const fn with_lengths(mut self, lengths: Option<&'a [u8]>) -> Self {
        self.lengths = lengths;
        self
    }

    /// Replaces the [`TextSection::Positions`] range slice.
    #[must_use]
    pub const fn with_positions(mut self, positions: Option<&'a [u8]>) -> Self {
        self.positions = positions;
        self
    }
}

/// Number of terms grouped into each CRC32C-verified dictionary page.
pub(super) const DICT_PAGE_TERMS: usize = 64;

/// Computes the domain-separated CRC32C authenticating dictionary page
/// `page_idx`'s packed offset table slots (`prev_key_end`, `key_ends`,
/// `term_entry_starts`, and `ids_term_offsets`).
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if `page_idx` or any table slot lies out of bounds.
pub(super) fn dictionary_table_page_crc32c(
    tables: &[u8],
    terms: usize,
    page_idx: usize,
) -> Result<u32, SearchError> {
    let lo = page_idx
        .checked_mul(DICT_PAGE_TERMS)
        .ok_or_else(|| SearchError::corrupt("dictionary page index overflows"))?;
    if lo >= terms {
        return Err(SearchError::corrupt("dictionary page index out of bounds"));
    }
    let hi = (lo + DICT_PAGE_TERMS).min(terms);
    let prev_key_end = if lo == 0 {
        0
    } else {
        read_u32(tables, (lo - 1) * 4, "dictionary page key start")?
    };
    let key_ends_bytes = tables
        .get(lo * 4..hi * 4)
        .ok_or_else(|| SearchError::corrupt("dictionary page key_ends out of bounds"))?;
    let entry_starts_bytes = tables
        .get((terms + lo) * 4..(terms + hi + 1) * 4)
        .ok_or_else(|| SearchError::corrupt("dictionary page term_entry_starts out of bounds"))?;
    let ids_offs_bytes = tables
        .get((2 * terms + 1 + lo) * 4..(2 * terms + 1 + hi + 1) * 4)
        .ok_or_else(|| SearchError::corrupt("dictionary page ids_term_offsets out of bounds"))?;
    let page_u32 = u32::try_from(page_idx)
        .map_err(|_| SearchError::corrupt("dictionary page index exceeds u32"))?;
    let mut crc = crc32c::crc32c(&[b'W', b'T', b'O', TextSection::Dictionary as u8]);
    crc = crc32c::crc32c_append(crc, &page_u32.to_le_bytes());
    crc = crc32c::crc32c_append(crc, &prev_key_end.to_le_bytes());
    crc = crc32c::crc32c_append(crc, key_ends_bytes);
    crc = crc32c::crc32c_append(crc, entry_starts_bytes);
    Ok(crc32c::crc32c_append(crc, ids_offs_bytes))
}

/// Computes the domain-separated CRC32C for dictionary page `page_idx` (`DICT_PAGE_TERMS` terms),
/// chunking the variable-length key-bytes hash against `work`.
///
/// Covers `key_ends[lo..hi]`, `term_entry_starts[lo..=hi]`, `ids_term_offsets[lo..=hi]`, and
/// `dict_bytes[key_start..key_end]`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if any table slot or key span lies out of bounds,
/// or interruptions observed while metering `dict_bytes` CRC hashing.
pub(super) fn dictionary_page_crc32c(
    tables: &[u8],
    dict_bytes: &[u8],
    terms: usize,
    page_idx: usize,
    work: &mut TextWork,
) -> Result<u32, SearchError> {
    let lo = page_idx
        .checked_mul(DICT_PAGE_TERMS)
        .ok_or_else(|| SearchError::corrupt("dictionary page index overflows"))?;
    if lo >= terms {
        return Err(SearchError::corrupt("dictionary page index out of bounds"));
    }
    let hi = (lo + DICT_PAGE_TERMS).min(terms);
    let key_start = if lo == 0 {
        0
    } else {
        read_u32(tables, (lo - 1) * 4, "dictionary page key start")? as usize
    };
    let key_end = read_u32(tables, (hi - 1) * 4, "dictionary page key end")? as usize;
    if key_start > key_end || key_end > dict_bytes.len() {
        return Err(SearchError::corrupt(
            "dictionary page key span out of bounds",
        ));
    }
    let key_ends_bytes = tables
        .get(lo * 4..hi * 4)
        .ok_or_else(|| SearchError::corrupt("dictionary page key_ends out of bounds"))?;
    let entry_starts_bytes = tables
        .get((terms + lo) * 4..(terms + hi + 1) * 4)
        .ok_or_else(|| SearchError::corrupt("dictionary page term_entry_starts out of bounds"))?;
    let ids_offs_bytes = tables
        .get((2 * terms + 1 + lo) * 4..(2 * terms + 1 + hi + 1) * 4)
        .ok_or_else(|| SearchError::corrupt("dictionary page ids_term_offsets out of bounds"))?;
    let mut crc = crc32c::crc32c(&[b'W', b'T', b'D', TextSection::Dictionary as u8]);
    let page_u32 = u32::try_from(page_idx)
        .map_err(|_| SearchError::corrupt("dictionary page index exceeds u32"))?;
    crc = crc32c::crc32c_append(crc, &page_u32.to_le_bytes());
    crc = crc32c::crc32c_append(crc, key_ends_bytes);
    crc = crc32c::crc32c_append(crc, entry_starts_bytes);
    crc = crc32c::crc32c_append(crc, ids_offs_bytes);
    crc32c_chunked(crc, &dict_bytes[key_start..key_end], work)
}

/// Computes the domain-separated CRC32C for one offset page (`BLOCK` entries =
/// `BLOCK + 1` offsets) of [`TextSection::Positions`].
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if `page_idx` or its offset slice lies out of bounds.
pub(super) fn positions_offset_page_crc32c(
    offsets: &[u8],
    posting_count: usize,
    page_idx: usize,
) -> Result<u32, SearchError> {
    let lo = page_idx
        .checked_mul(BLOCK)
        .ok_or_else(|| SearchError::corrupt("positions offset page overflows"))?;
    if lo >= posting_count {
        return Err(SearchError::corrupt(
            "positions offset page index out of bounds",
        ));
    }
    let hi = (lo + BLOCK).min(posting_count);
    let page_offsets = offsets
        .get(lo * 4..(hi + 1) * 4)
        .ok_or_else(|| SearchError::corrupt("positions offset page out of bounds"))?;
    let page_u32 = u32::try_from(page_idx)
        .map_err(|_| SearchError::corrupt("positions offset page exceeds u32"))?;
    let mut crc = crc32c::crc32c(&[b'W', b'T', b'P', TextSection::Positions as u8]);
    crc = crc32c::crc32c_append(crc, &page_u32.to_le_bytes());
    Ok(crc32c::crc32c_append(crc, page_offsets))
}

/// Validated zero-allocation view over [`TextSection::Dictionary`].
#[derive(Debug, Clone, Copy)]
pub(super) struct DictionaryView<'a> {
    /// Number of terms.
    term_count: u32,
    /// Total posting entries across all terms.
    posting_count: u32,
    /// Total byte length of [`TextSection::Ids`].
    ids_len: usize,
    /// Concatenated `key_ends`, `term_entry_starts`, `ids_term_offsets` (`u32` LE).
    tables: &'a [u8],
    /// Concatenated UTF-8 dictionary key bytes.
    dict_bytes: &'a [u8],
    /// Per-page trailing key+table CRC32C trailers (`terms.div_ceil(DICT_PAGE_TERMS) * 4` bytes).
    page_crcs: &'a [u8],
    /// Per-page trailing offset-table CRC32C trailers (`terms.div_ceil(DICT_PAGE_TERMS) * 4` bytes).
    table_crcs: &'a [u8],
}

impl<'a> DictionaryView<'a> {
    /// Validates the dictionary framing against the header counts and `ids_len`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when table sizes or sentinel offsets
    /// are invalid.
    pub(super) fn open(
        bytes: &'a [u8],
        term_count: u32,
        posting_count: u32,
        ids_len: usize,
    ) -> Result<Self, SearchError> {
        if term_count == 0 {
            if !bytes.is_empty() || ids_len != 0 {
                return Err(SearchError::corrupt(
                    "empty dictionary must have empty dictionary and ids sections",
                ));
            }
            return Ok(Self {
                term_count: 0,
                posting_count: 0,
                ids_len: 0,
                tables: &[],
                dict_bytes: &[],
                page_crcs: &[],
                table_crcs: &[],
            });
        }
        let terms = term_count as usize;
        let table_u32s = terms
            .checked_mul(3)
            .and_then(|v| v.checked_add(2))
            .ok_or_else(|| SearchError::corrupt("dictionary table size overflows"))?;
        let table_bytes = table_u32s
            .checked_mul(4)
            .ok_or_else(|| SearchError::corrupt("dictionary table bytes overflow"))?;
        let tables_end = 4_usize
            .checked_add(table_bytes)
            .ok_or_else(|| SearchError::corrupt("dictionary tables end overflows"))?;
        if bytes.len() < tables_end {
            return Err(SearchError::corrupt("dictionary header is truncated"));
        }
        let dict_bytes_len = read_u32(bytes, 0, "dictionary bytes len")? as usize;
        let pages = terms.div_ceil(DICT_PAGE_TERMS);
        let crcs_len = pages
            .checked_mul(BLOCK_CRC_BYTES)
            .ok_or_else(|| SearchError::corrupt("dictionary crcs size overflows"))?;
        let dict_bytes_end = tables_end
            .checked_add(dict_bytes_len)
            .ok_or_else(|| SearchError::corrupt("dictionary bytes end overflows"))?;
        let page_crcs_end = dict_bytes_end
            .checked_add(crcs_len)
            .ok_or_else(|| SearchError::corrupt("dictionary page crcs end overflows"))?;
        let expected_len = page_crcs_end
            .checked_add(crcs_len)
            .ok_or_else(|| SearchError::corrupt("dictionary total length overflows"))?;
        if bytes.len() != expected_len {
            return Err(SearchError::corrupt(format!(
                "dictionary byte length {} != expected {expected_len}",
                bytes.len()
            )));
        }
        let view = Self {
            term_count,
            posting_count,
            ids_len,
            tables: &bytes[4..tables_end],
            dict_bytes: &bytes[tables_end..dict_bytes_end],
            page_crcs: &bytes[dict_bytes_end..page_crcs_end],
            table_crcs: &bytes[page_crcs_end..],
        };
        if view.table_u32(terms)? != 0 || view.table_u32(terms + terms)? != posting_count {
            return Err(SearchError::corrupt(
                "dictionary term_entry_starts sentinels are invalid",
            ));
        }
        let ids_base = 2 * terms + 1;
        if view.table_u32(ids_base)? != 0 || view.table_u32(ids_base + terms)? as usize != ids_len {
            return Err(SearchError::corrupt(
                "dictionary ids_term_offsets sentinels are invalid",
            ));
        }
        if view.table_u32(terms - 1)? as usize != dict_bytes_len {
            return Err(SearchError::corrupt(
                "dictionary final key_end does not match dict_bytes_len",
            ));
        }
        Ok(view)
    }

    /// Lazily verifies the domain-separated CRC32C of dictionary offset table page `page_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if any table slot or stored offset-table CRC32C mismatches.
    fn verify_table_page(&self, page_idx: usize) -> Result<(), SearchError> {
        let computed =
            dictionary_table_page_crc32c(self.tables, self.term_count as usize, page_idx)?;
        let stored = read_u32(
            self.table_crcs,
            page_idx * 4,
            "dictionary table page crc32c",
        )?;
        if computed != stored {
            return Err(SearchError::corrupt(format!(
                "dictionary table page {page_idx} crc32c mismatch"
            )));
        }
        Ok(())
    }

    /// Lazily verifies the offset tables and key-bytes CRC32C of dictionary page `page_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if any table slot, key span, or stored page CRC32C
    /// mismatches, or interruptions observed while metering key-bytes CRC hashing.
    fn verify_page(&self, page_idx: usize, work: &mut TextWork) -> Result<(), SearchError> {
        self.verify_table_page(page_idx)?;
        let computed = dictionary_page_crc32c(
            self.tables,
            self.dict_bytes,
            self.term_count as usize,
            page_idx,
            work,
        )?;
        let stored = read_u32(self.page_crcs, page_idx * 4, "dictionary page crc32c")?;
        if computed != stored {
            return Err(SearchError::corrupt(format!(
                "dictionary page {page_idx} crc32c mismatch"
            )));
        }
        Ok(())
    }

    /// Reads one `u32` slot from the packed offset tables.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `slot` lies out of bounds.
    fn table_u32(&self, slot: usize) -> Result<u32, SearchError> {
        read_u32(self.tables, slot * 4, "dictionary table slot")
    }

    /// Number of terms in the dictionary.
    pub(super) const fn term_count(&self) -> usize {
        self.term_count as usize
    }

    /// Returns the validated UTF-8 normalized key bytes of dictionary term `id`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `id` or its key span is out of
    /// bounds, its page CRC32C fails, or the stored bytes are not valid UTF-8,
    /// plus interruptions observed while metering page CRC hashing and UTF-8
    /// validation.
    pub(super) fn term_key_inner(
        &self,
        id: u32,
        work: &mut TextWork,
    ) -> Result<ValidatedKey<'a>, SearchError> {
        let idx = id as usize;
        if idx >= self.term_count as usize {
            return Err(SearchError::corrupt("dictionary term id out of bounds"));
        }
        self.verify_page(idx / DICT_PAGE_TERMS, work)?;
        let start = if idx == 0 {
            0
        } else {
            self.table_u32(idx - 1)? as usize
        };
        let end = self.table_u32(idx)? as usize;
        if start >= end || end > self.dict_bytes.len() {
            return Err(SearchError::corrupt("dictionary key span is invalid"));
        }
        let key = &self.dict_bytes[start..end];
        #[cfg(test)]
        DICT_KEY_READS_FOR_TEST.with(|slot| {
            if let Some(obs) = &mut *slot.borrow_mut() {
                obs.current += 1;
            }
        });
        validate_utf8_chunked(key, work)
    }

    /// Checks available [`WorkUnit::Terms`] room (polling [`TextWork::check`]
    /// when exhausted), reads and validates the UTF-8 key at `id`, and then
    /// advances [`WorkUnit::Terms`] by one unit.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `id` or its key span is invalid or
    /// non-UTF-8, plus interruptions observed at [`WorkUnit::Terms`] or page-CRC
    /// [`WorkUnit::InputBytes`] checks.
    pub(super) fn metered_term_key(
        &self,
        id: u32,
        work: &mut TextWork,
    ) -> Result<ValidatedKey<'a>, SearchError> {
        if work.room(WorkUnit::Terms) == 0 {
            work.check()?;
        }
        let key = self.term_key_inner(id, work)?;
        work.advance(WorkUnit::Terms, 1)?;
        Ok(key)
    }

    /// Validates `id` and its immediate dictionary neighbors (`id - 1` and
    /// `id + 1`) for UTF-8 validity and strict ascending byte order, metering
    /// every actual dictionary key read against [`WorkUnit::Terms`], and returns
    /// all observed `(ordinal, key)` pairs.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `id` or a neighbor is out of
    /// bounds, contains invalid UTF-8, or violates strict ascending order, plus
    /// interruptions observed at [`WorkUnit::Terms`] checks.
    pub(super) fn probe_key(
        &self,
        id: u32,
        work: &mut TextWork,
    ) -> Result<ProbeNeighborhood<'a>, SearchError> {
        let key = self.metered_term_key(id, work)?;
        let left = if id > 0 {
            let left_key = self.metered_term_key(id - 1, work)?;
            if left_key.raw_bytes() >= key.raw_bytes() {
                return Err(SearchError::corrupt(
                    "dictionary keys are not strictly ascending",
                ));
            }
            Some((id - 1, left_key))
        } else {
            None
        };
        let right = if (id as usize) + 1 < self.term_count as usize {
            let right_key = self.metered_term_key(id + 1, work)?;
            if key.raw_bytes() >= right_key.raw_bytes() {
                return Err(SearchError::corrupt(
                    "dictionary keys are not strictly ascending",
                ));
            }
            Some((id + 1, right_key))
        } else {
            None
        };
        Ok(ProbeNeighborhood {
            left,
            mid: (id, key),
            right,
        })
    }

    /// Binary-searches for `key` in the sorted dictionary while verifying UTF-8
    /// validity and strict ascending order across every probed slot, neighbor,
    /// and retained search edge, metering every actual dictionary key read
    /// against [`WorkUnit::Terms`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if inspected dictionary spans are invalid,
    /// non-UTF-8, or not strictly ascending, plus interruptions observed at
    /// [`WorkUnit::Terms`] checks.
    pub(super) fn find(
        &self,
        key: &[u8],
        work: &mut TextWork,
    ) -> Result<Option<(u32, ValidatedKey<'a>)>, SearchError> {
        let mut low = 0usize;
        let mut high = self.term_count as usize;
        let mut low_edge: Option<(u32, ValidatedKey<'a>)> = None;
        let mut high_edge: Option<(u32, ValidatedKey<'a>)> = None;
        while low < high {
            let middle = low + (high - low) / 2;
            let id = u32::try_from(middle)
                .map_err(|_| SearchError::corrupt("dictionary term index overflows u32"))?;
            let probe = self.probe_key(id, work)?;
            check_probe_edges(
                &probe,
                low_edge.as_ref().map(|(ord, k)| (*ord, k.as_str())),
                high_edge.as_ref().map(|(ord, k)| (*ord, k.as_str())),
            )?;
            match probe.mid.1.raw_bytes().cmp(key) {
                std::cmp::Ordering::Less => {
                    low_edge = Some(probe.right.unwrap_or(probe.mid));
                    low = middle + 1;
                }
                std::cmp::Ordering::Greater => {
                    high_edge = Some(probe.left.unwrap_or(probe.mid));
                    high = middle;
                }
                std::cmp::Ordering::Equal => return Ok(Some(probe.mid)),
            }
        }
        Ok(None)
    }

    /// Returns the posting entry index range `e0..e1` of dictionary term `id`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when entry bounds are invalid or empty.
    pub(super) fn term_entry_range(&self, id: u32) -> Result<Range<u32>, SearchError> {
        let idx = id as usize;
        if idx >= self.term_count as usize {
            return Err(SearchError::corrupt("dictionary term id out of bounds"));
        }
        self.verify_table_page(idx / DICT_PAGE_TERMS)?;
        let base = self.term_count as usize;
        let start = self.table_u32(base + idx)?;
        let end = self.table_u32(base + idx + 1)?;
        if start >= end || end > self.posting_count {
            return Err(SearchError::corrupt(
                "dictionary term entry range is invalid",
            ));
        }
        Ok(start..end)
    }

    /// Returns the byte range inside [`TextSection::Ids`] of dictionary term `id`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when byte bounds are invalid or empty.
    pub(super) fn term_ids_range(&self, id: u32) -> Result<Range<usize>, SearchError> {
        let idx = id as usize;
        if idx >= self.term_count as usize {
            return Err(SearchError::corrupt("dictionary term id out of bounds"));
        }
        self.verify_table_page(idx / DICT_PAGE_TERMS)?;
        let base = 2 * (self.term_count as usize) + 1;
        let start = self.table_u32(base + idx)? as usize;
        let end = self.table_u32(base + idx + 1)? as usize;
        if start >= end || end > self.ids_len {
            return Err(SearchError::corrupt("dictionary ids byte range is invalid"));
        }
        Ok(start..end)
    }
}

/// Validated view over [`TextSection::Nulls`].
#[derive(Debug, Clone, Copy)]
pub(super) struct NullsView<'a> {
    /// Validity bitmap when `has_nulls` is true (`1` = valid, `0` = null).
    bitmap: Option<&'a [u8]>,
    /// Row count of the indexed batch.
    row_count: u32,
}

impl<'a> NullsView<'a> {
    /// Opens and validates the null validity section length in O(1) without
    /// scanning validity pages.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `has_nulls` expects a paged bitmap
    /// that is missing or wrong-sized, or when a non-empty slice accompanies
    /// `has_nulls == false`.
    pub(super) fn open(
        bytes: Option<&'a [u8]>,
        has_nulls: bool,
        row_count: u32,
    ) -> Result<Self, SearchError> {
        if !has_nulls {
            if let Some(slice) = bytes
                && !slice.is_empty()
            {
                return Err(SearchError::corrupt(
                    "non-empty nulls slice supplied when has_nulls is false",
                ));
            }
            return Ok(Self {
                bitmap: None,
                row_count,
            });
        }
        let slice = bytes
            .ok_or_else(|| SearchError::corrupt("nulls section required when has_nulls is true"))?;
        let expected_len = paged_nulls_len(row_count)?;
        if slice.len() != expected_len {
            return Err(SearchError::corrupt(format!(
                "nulls section length {} != expected {expected_len}",
                slice.len()
            )));
        }
        Ok(Self {
            bitmap: Some(slice),
            row_count,
        })
    }

    /// Returns whether the index carries any null rows.
    pub(super) const fn has_nulls(&self) -> bool {
        self.bitmap.is_some()
    }

    /// Returns whether `row` is null, lazily verifying the enclosing validity
    /// page's CRC32C (and final-byte zero padding when reading the tail page).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the enclosing validity page is out
    /// of bounds, fails CRC32C verification, or carries non-zero trailing
    /// padding bits on the tail page.
    pub(super) fn is_null(&self, row: u32) -> Result<bool, SearchError> {
        let Some(bitmap) = self.bitmap else {
            return Ok(false);
        };
        if row >= self.row_count {
            return Ok(false);
        }
        let idx = row as usize;
        let byte_idx = idx / 8;
        let page_idx = byte_idx / NULLS_PAGE_BYTES;
        let in_page_byte = byte_idx % NULLS_PAGE_BYTES;
        let total_bytes = (self.row_count as usize).div_ceil(8);
        let page_payload_bytes = NULLS_PAGE_BYTES.min(total_bytes - page_idx * NULLS_PAGE_BYTES);
        let page_stride = NULLS_PAGE_BYTES + BLOCK_CRC_BYTES;
        let page_start = page_idx * page_stride;
        let payload = bitmap
            .get(page_start..page_start + page_payload_bytes)
            .ok_or_else(|| SearchError::corrupt("nulls page payload out of bounds"))?;
        let expected_crc = read_u32(bitmap, page_start + page_payload_bytes, "nulls page crc32c")?;
        let page_id = u32::try_from(page_idx)
            .map_err(|_| SearchError::corrupt("nulls page index overflows u32"))?;
        if expected_crc != section_block_crc32c(TextSection::Nulls, page_id, 0, payload) {
            return Err(SearchError::corrupt(format!(
                "nulls page {page_id} failed crc32c"
            )));
        }
        let page_count = total_bytes.div_ceil(NULLS_PAGE_BYTES);
        if page_idx + 1 == page_count {
            let rem = (self.row_count as usize) % 8;
            if rem != 0 {
                let mask = (1u8 << rem) - 1;
                if let Some(&last) = payload.last()
                    && (last & !mask) != 0
                {
                    return Err(SearchError::corrupt(
                        "nulls section has non-zero trailing padding bits",
                    ));
                }
            }
        }
        Ok((payload[in_page_byte] & (1u8 << (idx % 8))) == 0)
    }
}

/// Validated O(1) random-access view over [`TextSection::Lengths`].
#[derive(Debug, Clone, Copy)]
pub(super) struct LengthsView<'a> {
    /// Raw packed length bytes.
    bytes: &'a [u8],
    /// Byte width per row (`1`, `2`, or `4`).
    width: u8,
    /// Number of rows.
    row_count: u32,
    /// Maximum allowed length from the header.
    max_doc_length: u32,
}

impl<'a> LengthsView<'a> {
    /// Opens and validates the lengths range against header metadata.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when the lengths range is missing or
    /// its length does not equal `row_count * width`.
    pub(super) fn open(
        bytes: Option<&'a [u8]>,
        row_count: u32,
        width: u8,
        max_doc_length: u32,
    ) -> Result<Self, SearchError> {
        let slice = bytes.ok_or_else(|| SearchError::corrupt("lengths section is missing"))?;
        let expected = paged_section_len(row_count, width)?;
        if slice.len() != expected {
            return Err(SearchError::corrupt(format!(
                "lengths section length {} != expected {expected}",
                slice.len()
            )));
        }
        Ok(Self {
            bytes: slice,
            width,
            row_count,
            max_doc_length,
        })
    }

    /// Reads and validates the token count of `row`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `row` is out of bounds, fails
    /// page CRC32C verification, exceeds `max_doc_length`, or is non-zero for
    /// a null row.
    pub(super) fn read(
        &self,
        row: u32,
        is_null: bool,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        if row >= self.row_count {
            return Err(SearchError::corrupt("length read row out of bounds"));
        }
        let len = read_paged_uint(
            self.bytes,
            TextSection::Lengths,
            row,
            self.row_count,
            self.width,
        )?;
        if len > self.max_doc_length || (is_null && len != 0) {
            return Err(SearchError::corrupt(format!(
                "row {row} stores invalid length {len} (max {}, null={is_null})",
                self.max_doc_length
            )));
        }
        work.record(|probe| &mut probe.length_reads, 1);
        Ok(len)
    }
}

/// Validated O(1) random-access view over [`TextSection::Frequencies`].
#[derive(Debug, Clone, Copy)]
pub(super) struct FrequenciesView<'a> {
    /// Raw packed frequency bytes.
    bytes: &'a [u8],
    /// Byte width per posting entry (`1`, `2`, or `4`).
    width: u8,
    /// Total posting entries.
    posting_count: u32,
    /// Maximum allowed frequency from the header.
    max_doc_length: u32,
}

impl<'a> FrequenciesView<'a> {
    /// Opens and validates the frequencies range against header metadata.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when the frequencies range is missing
    /// or its byte length does not equal `posting_count * width`.
    pub(super) fn open(
        bytes: Option<&'a [u8]>,
        posting_count: u32,
        width: u8,
        max_doc_length: u32,
    ) -> Result<Self, SearchError> {
        let slice = bytes.ok_or_else(|| SearchError::corrupt("frequencies section is missing"))?;
        let expected = paged_section_len(posting_count, width)?;
        if slice.len() != expected {
            return Err(SearchError::corrupt(format!(
                "frequencies section length {} != expected {expected}",
                slice.len()
            )));
        }
        Ok(Self {
            bytes: slice,
            width,
            posting_count,
            max_doc_length,
        })
    }

    /// Reads and validates the term frequency `tf` of posting `entry_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `entry_idx` is out of bounds,
    /// fails page CRC32C verification, or `tf` is zero or exceeds
    /// `max_doc_length` or `row_length`.
    pub(super) fn read(
        &self,
        entry_idx: u32,
        row_length: u32,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        if entry_idx >= self.posting_count {
            return Err(SearchError::corrupt("frequency entry index out of bounds"));
        }
        let tf = read_paged_uint(
            self.bytes,
            TextSection::Frequencies,
            entry_idx,
            self.posting_count,
            self.width,
        )?;
        if tf == 0 || tf > self.max_doc_length || tf > row_length {
            return Err(SearchError::corrupt(format!(
                "posting entry {entry_idx} stores invalid frequency {tf} for length {row_length}"
            )));
        }
        work.record(|probe| &mut probe.frequency_reads, 1);
        Ok(tf)
    }
}

/// Validated view over [`TextSection::Positions`].
#[derive(Debug, Clone, Copy)]
pub(super) struct PositionsView<'a> {
    /// Total posting entries.
    posting_count: u32,
    /// Maximum document length from header.
    max_doc_length: u32,
    /// `(posting_count + 1)` little-endian `u32` byte offsets into `data`.
    offsets: &'a [u8],
    /// Per-offset-page CRC32C trailers (`posting_count.div_ceil(BLOCK) * 4` bytes).
    offset_crcs: &'a [u8],
    /// Concatenated varint-encoded per-entry `(position, start, len)` streams.
    data: &'a [u8],
}

impl<'a> PositionsView<'a> {
    /// Opens and validates the positions section framing in O(1).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when the positions section is missing,
    /// truncated, or has invalid sentinel offsets.
    pub(super) fn open(
        bytes: Option<&'a [u8]>,
        posting_count: u32,
        max_doc_length: u32,
    ) -> Result<Self, SearchError> {
        let slice = bytes.ok_or_else(|| SearchError::corrupt("positions section is missing"))?;
        if posting_count == 0 {
            if !slice.is_empty() {
                return Err(SearchError::corrupt(
                    "non-empty positions section when posting_count is zero",
                ));
            }
            return Ok(Self {
                posting_count: 0,
                max_doc_length,
                offsets: &[],
                offset_crcs: &[],
                data: &[],
            });
        }
        let offsets_len = (posting_count as usize)
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| SearchError::corrupt("positions offset table overflows"))?;
        let offset_crcs_len = (posting_count as usize)
            .div_ceil(BLOCK)
            .checked_mul(BLOCK_CRC_BYTES)
            .ok_or_else(|| SearchError::corrupt("positions offset crcs overflow"))?;
        let table_len = offsets_len
            .checked_add(offset_crcs_len)
            .ok_or_else(|| SearchError::corrupt("positions header table overflows"))?;
        if slice.len() < table_len {
            return Err(SearchError::corrupt("positions offset table is truncated"));
        }
        let (offsets, rest) = slice.split_at(offsets_len);
        let (offset_crcs, data) = rest.split_at(offset_crcs_len);
        let first = read_u32(offsets, 0, "positions first offset")?;
        let last = read_u32(offsets, posting_count as usize * 4, "positions last offset")?;
        if first != 0 || last as usize != data.len() {
            return Err(SearchError::corrupt(
                "positions section sentinel offsets do not match payload length",
            ));
        }
        Ok(Self {
            posting_count,
            max_doc_length,
            offsets,
            offset_crcs,
            data,
        })
    }

    /// Reads and validates all `(position, start, end)` hits of posting
    /// `entry_idx` into `out`, metering consumed hits and entry CRC hashing
    /// against `WorkUnit::Postings` and `WorkUnit::InputBytes`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] for offset-table or entry CRC32C checksum
    /// mismatches, truncated/malformed varints, empty entry streams, non-ascending
    /// positions, `position >= max_doc_length`, `position == u32::MAX`,
    /// `start >= end`, or `position >= row_length` when `row_length` is
    /// supplied; [`SearchError::Resource`] when `out` growth is refused; and
    /// interruptions observed at posting or CRC input checks.
    pub(super) fn read_entry(
        &self,
        entry_idx: u32,
        row_length: Option<u32>,
        out: &mut Charged<Hit>,
        work: &mut TextWork,
    ) -> Result<usize, SearchError> {
        if entry_idx >= self.posting_count {
            return Err(SearchError::corrupt("positions entry index out of bounds"));
        }
        let idx = entry_idx as usize;
        let page_idx = idx / BLOCK;
        let expected_off_crc = read_u32(
            self.offset_crcs,
            page_idx * 4,
            "positions offset page crc32c",
        )?;
        let computed_off_crc =
            positions_offset_page_crc32c(self.offsets, self.posting_count as usize, page_idx)?;
        if expected_off_crc != computed_off_crc {
            return Err(SearchError::corrupt(format!(
                "positions offset page {page_idx} failed crc32c"
            )));
        }
        let start_off = read_u32(self.offsets, idx * 4, "positions entry start")? as usize;
        let end_off = read_u32(self.offsets, (idx + 1) * 4, "positions entry end")? as usize;
        if start_off >= end_off || end_off > self.data.len() {
            return Err(SearchError::corrupt(format!(
                "positions entry {entry_idx} has invalid slice {start_off}..{end_off}"
            )));
        }
        let entry_bytes = &self.data[start_off..end_off];
        if entry_bytes.len() <= BLOCK_CRC_BYTES {
            return Err(SearchError::corrupt(format!(
                "positions entry {entry_idx} is truncated"
            )));
        }
        let (stream, crc_bytes) = entry_bytes.split_at(entry_bytes.len() - BLOCK_CRC_BYTES);
        let expected_crc = read_u32(crc_bytes, 0, "positions entry crc32c")?;
        let computed_crc =
            section_block_crc32c_metered(TextSection::Positions, entry_idx, 0, stream, work)?;
        if expected_crc != computed_crc {
            return Err(SearchError::corrupt(format!(
                "positions entry {entry_idx} failed crc32c"
            )));
        }
        let mut cursor = 0usize;
        let mut previous: Option<(u32, u32)> = None;
        let mut count = 0usize;

        while cursor < stream.len() {
            let mut room = work.room(WorkUnit::Postings);
            if room == 0 {
                work.check()?;
                room = work.room(WorkUnit::Postings);
            }
            let mut read_in_chunk = 0usize;
            while cursor < stream.len() && read_in_chunk < room {
                let raw_pos = decode_u32_varint(stream, &mut cursor)?;
                let pos = match previous {
                    None => raw_pos,
                    Some((prev_pos, _)) => {
                        if raw_pos == 0 {
                            return Err(SearchError::corrupt(
                                "non-ascending position delta 0 in posting entry",
                            ));
                        }
                        prev_pos
                            .checked_add(raw_pos)
                            .ok_or_else(|| SearchError::corrupt("position overflows u32"))?
                    }
                };
                if pos == u32::MAX
                    || pos >= self.max_doc_length
                    || row_length.is_some_and(|len| pos >= len)
                {
                    return Err(SearchError::corrupt(format!(
                        "posting entry {entry_idx} stores impossible position {pos} (max {}, row_len {row_length:?})",
                        self.max_doc_length
                    )));
                }
                let raw_start = decode_u32_varint(stream, &mut cursor)?;
                let src_start = match previous {
                    None => raw_start,
                    Some((_, prev_end)) => prev_end
                        .checked_add(raw_start)
                        .ok_or_else(|| SearchError::corrupt("source start overflows u32"))?,
                };
                if src_start < pos {
                    return Err(SearchError::corrupt(format!(
                        "posting entry {entry_idx} position {pos} exceeds source byte offset {src_start}"
                    )));
                }
                if let Some((prev_pos, prev_end)) = previous
                    && (src_start - prev_end) < (pos - prev_pos - 1)
                {
                    return Err(SearchError::corrupt(format!(
                        "posting entry {entry_idx} position gap {prev_pos}..{pos} exceeds source gap {prev_end}..{src_start}"
                    )));
                }
                let src_len = decode_u32_varint(stream, &mut cursor)?;
                if src_len == 0 {
                    return Err(SearchError::corrupt("zero-length source span in positions"));
                }
                let src_end = src_start
                    .checked_add(src_len)
                    .ok_or_else(|| SearchError::corrupt("source end overflows u32"))?;
                out.push(
                    Hit {
                        position: pos,
                        start: src_start,
                        end: src_end,
                    },
                    work,
                )?;
                previous = Some((pos, src_end));
                read_in_chunk += 1;
                count += 1;
            }
            work.record(|probe| &mut probe.positions_read, read_in_chunk);
            work.advance(WorkUnit::Postings, read_in_chunk)?;
        }

        if count == 0 {
            return Err(SearchError::corrupt(format!(
                "positions entry {entry_idx} decoded zero positions"
            )));
        }
        Ok(count)
    }
}

/// Returns the minimum byte width (`1`, `2`, or `4`) capable of storing `max_val`.
#[must_use]
pub(super) const fn width_for_max(max_val: u32) -> u8 {
    if max_val <= u8::MAX as u32 {
        1
    } else if max_val <= u16::MAX as u32 {
        2
    } else {
        4
    }
}

/// Encodes `value` as an unsigned LEB128 varint into `out`.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] if `out` growth is refused.
pub(super) fn encode_u32_varint(
    mut value: u32,
    out: &mut Charged<u8>,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte, work)?;
            return Ok(());
        }
        out.push(byte | 0x80, work)?;
    }
}

/// Returns the encoded byte length of `value` as an unsigned LEB128 varint.
#[must_use]
pub(super) const fn varint_len(mut value: u32) -> u32 {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

/// Decodes one unsigned LEB128 `u32` varint from `bytes` starting at `*cursor`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] on premature EOF, non-canonical overlong
/// 5th byte overflow, or varint exceeding 5 bytes.
pub(super) fn decode_u32_varint(bytes: &[u8], cursor: &mut usize) -> Result<u32, SearchError> {
    let mut value = 0u32;
    let mut shift = 0u32;
    for step in 0..MAX_VARINT_BYTES {
        let Some(&byte) = bytes.get(*cursor) else {
            return Err(SearchError::corrupt("truncated varint in text index"));
        };
        *cursor += 1;
        if step == MAX_VARINT_BYTES - 1 && byte > 0x0f {
            return Err(SearchError::corrupt("varint overflows u32"));
        }
        value |= u32::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err(SearchError::corrupt("varint exceeds 5 bytes"))
}

/// Reads a little-endian `u32` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when fewer than 4 bytes remain at `offset`.
pub(super) fn read_u32(bytes: &[u8], offset: usize, label: &str) -> Result<u32, SearchError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| SearchError::corrupt(format!("truncated {label} at offset {offset}")))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| SearchError::corrupt(format!("invalid {label} width")))?;
    Ok(u32::from_le_bytes(arr))
}

/// Reads a little-endian `i32` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when fewer than 4 bytes remain at `offset`.
pub(super) fn read_i32(bytes: &[u8], offset: usize, label: &str) -> Result<i32, SearchError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| SearchError::corrupt(format!("truncated {label} at offset {offset}")))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| SearchError::corrupt(format!("invalid {label} width")))?;
    Ok(i32::from_le_bytes(arr))
}

/// Reads an unsigned integer of `width` (`1`, `2`, or `4`) bytes at `index`.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when the slot lies out of bounds or `width`
/// is invalid.
fn read_packed_uint(bytes: &[u8], index: usize, width: u8) -> Result<u32, SearchError> {
    let off = index
        .checked_mul(width as usize)
        .ok_or_else(|| SearchError::corrupt("packed integer index overflows"))?;
    match width {
        1 => bytes
            .get(off)
            .map(|&b| u32::from(b))
            .ok_or_else(|| SearchError::corrupt("packed u8 out of bounds")),
        2 => {
            let slice = bytes
                .get(off..off + 2)
                .ok_or_else(|| SearchError::corrupt("packed u16 out of bounds"))?;
            let arr: [u8; 2] = slice
                .try_into()
                .map_err(|_| SearchError::corrupt("invalid u16 slice"))?;
            Ok(u32::from(u16::from_le_bytes(arr)))
        }
        4 => read_u32(bytes, off, "packed u32"),
        _ => Err(SearchError::corrupt(format!(
            "unsupported packed integer width {width}"
        ))),
    }
}

/// Appends an unsigned integer of `width` (`1`, `2`, or `4`) bytes to `out`.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] if `out` growth is refused, or
/// [`SearchError::Invalid`] if `value` does not fit `width`.
pub(super) fn write_packed_uint(
    value: u32,
    width: u8,
    out: &mut Charged<u8>,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    match width {
        1 => {
            let v = u8::try_from(value)
                .map_err(|_| SearchError::invalid("value exceeds packed u8 width"))?;
            out.push(v, work)
        }
        2 => {
            let v = u16::try_from(value)
                .map_err(|_| SearchError::invalid("value exceeds packed u16 width"))?;
            out.extend_from_slice(&v.to_le_bytes(), work)
        }
        4 => out.extend_from_slice(&value.to_le_bytes(), work),
        _ => Err(SearchError::invalid(format!(
            "unsupported packed integer width {width}"
        ))),
    }
}
