//! Detached file-local text posting index encoder.
//!
//! [`EncodedTextIndex`] encodes one text column in supplied final row order
//! into a self-contained buffer whose six sections ([`TextSection`]) are
//! independently addressable as immutable byte ranges. Every scratch buffer and
//! the final output reservation are admitted against [`TextWork`] before growth;
//! any refusal, cancellation, or deadline drops all scratch before any encoded
//! bytes escape, so no partial field coverage can ever be emitted.

use std::ops::Range;

use arrow::record_batch::RecordBatch;

use super::analyzer::{ANALYZER_PROFILE, Tokenizer, verify_profile};
use super::column::TextColumn;
use super::error::{SearchError, coordinate};
use super::format::{
    BLOCK_CRC_BYTES, COVERAGE_COMPLETE, DICT_PAGE_TERMS, FIXED_HEADER_BYTES, INDEX_MAGIC,
    INDEX_VERSION, MAX_ANALYZER_REVISION_BYTES, NULLS_PAGE_BYTES, SECTION_COUNT, SECTION_DIR_BYTES,
    TextIndexHeader, TextIndexRanges, TextSection, dictionary_page_crc32c,
    dictionary_table_page_crc32c, encode_u32_varint, header_crc32c, paged_nulls_len,
    paged_section_len, positions_offset_page_crc32c, read_u32, section_block_crc32c,
    section_block_crc32c_metered, varint_len, width_for_max, write_packed_uint,
};
#[cfg(test)]
use super::format::{DictionaryView, PositionsView, decode_ids_block, decode_u32_varint};
use super::index::{BLOCK, Collector, Entry};
use super::work::{ChargeKind, Charged, ChargedString, TextWork};

/// Measured layout dimensions computed from sorted analyzed entries before any
/// output buffer is allocated.
struct MeasuredLayout {
    /// Total rows in the column.
    rows: u32,
    /// Distinct dictionary terms.
    terms: u32,
    /// Concatenated dictionary key bytes.
    dict_bytes_len: u32,
    /// Total `(term, row)` posting entries.
    postings: u32,
    /// Total token positions across all entries.
    positions: u32,
    /// Maximum token count of any non-null row.
    max_doc_length: u32,
    /// Whether any row is null.
    has_nulls: bool,
    /// Packed byte width for `Lengths`.
    length_width: u8,
    /// Packed byte width for `Frequencies`.
    freq_width: u8,
    /// Exact byte lengths of each [`TextSection`] in canonical order.
    section_lens: [u32; SECTION_COUNT],
    /// Exact byte offsets of each [`TextSection`] from the archive start.
    section_offs: [u32; SECTION_COUNT],
    /// Total serialized archive byte length.
    total_len: usize,
}

/// Borrowed analyzed inputs consumed by [`write_archive`].
struct ArchiveInputs<'a> {
    /// Positive field ID.
    field_id: i32,
    /// Analyzer revision string.
    analyzer: &'a str,
    /// Analyzer length validated to fit `u32`.
    analyzer_len: u32,
    /// Per-row null flags.
    nulls: &'a [bool],
    /// Per-row token lengths.
    lengths: &'a [u32],
    /// Sorted term/row/position entries.
    entries: &'a [Entry],
    /// Concatenated key bytes indexed by `entries`.
    keys: &'a [u8],
}

/// Self-contained encoded detached text posting index retained against
/// [`ChargeKind::Output`].
#[derive(Debug)]
pub struct EncodedTextIndex {
    /// Serialized archive buffer containing header, directory, and all six sections.
    bytes: Charged<u8>,
}

impl EncodedTextIndex {
    /// Encodes `field` of `batch` in supplied final row order with `field_id`
    /// and the pinned [`ANALYZER_PROFILE`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] when the linked Unicode tables differ
    /// from [`ANALYZER_PROFILE`], [`SearchError::Invalid`] when `field_id <= 0`,
    /// `field` is missing/duplicate/non-string, or coordinates exceed `u32`,
    /// [`SearchError::Resource`] when scratch or finalization output is refused
    /// (emitting zero bytes), and interruptions observed during scanning.
    pub fn encode(
        batch: &RecordBatch,
        field: &str,
        field_id: i32,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        verify_profile()?;
        work.check()?;
        let column = TextColumn::resolve(batch, field)?;
        Self::encode_column(column, field_id, ANALYZER_PROFILE, work)
    }

    /// Encodes a slice of non-null UTF-8 values in supplied final order with
    /// `field_id` and the pinned [`ANALYZER_PROFILE`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] on analyzer mismatch,
    /// [`SearchError::Invalid`] when `field_id <= 0` or coordinates exceed `u32`,
    /// [`SearchError::Resource`] when scratch or output is refused, and
    /// interruptions observed during scanning.
    pub fn encode_strs(
        values: &[&str],
        field_id: i32,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        verify_profile()?;
        work.check()?;
        let column = TextColumn::from_strs(values)?;
        Self::encode_column(column, field_id, ANALYZER_PROFILE, work)
    }

    /// Encodes `column` with an explicit `field_id` and `analyzer` string.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when `field_id <= 0`, `analyzer` is
    /// empty, or coordinates exceed `u32`; [`SearchError::Resource`] when
    /// scratch or finalization output is refused; and interruptions observed
    /// during analysis or serialization.
    pub(super) fn encode_column(
        column: TextColumn<'_>,
        field_id: i32,
        analyzer: &str,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        if field_id <= 0 {
            return Err(SearchError::invalid(format!(
                "text index field id {field_id} must be positive"
            )));
        }
        if analyzer.is_empty() || analyzer.len() > MAX_ANALYZER_REVISION_BYTES {
            return Err(SearchError::invalid("analyzer revision length is invalid"));
        }

        let rows = column.len();
        let mut lengths = Charged::with_capacity(rows, work, ChargeKind::Scratch)?;
        let mut nulls = Charged::with_capacity(rows, work, ChargeKind::Scratch)?;
        let mut entries = Charged::new(work, ChargeKind::Scratch);
        let mut keys = ChargedString::new(work, ChargeKind::Scratch);
        let mut tokenizer = Tokenizer::new(work);
        let mut has_nulls = false;
        let mut max_doc_length = 0u32;

        for row in 0..rows {
            let Some(text) = column.value(row) else {
                has_nulls = true;
                lengths.push(0, work)?;
                nulls.push(true, work)?;
                continue;
            };
            work.record(|probe| &mut probe.body_decodes, 1);
            work.record(|probe| &mut probe.analyzed_rows, 1);
            let mut collector = Collector {
                entries: &mut entries,
                keys: &mut keys,
                row: coordinate(row, "rows")?,
            };
            let length = tokenizer.analyze(text, &mut collector, work)?;
            work.record(|probe| &mut probe.analyzed_tokens, length as usize);
            max_doc_length = max_doc_length.max(length);
            lengths.push(length, work)?;
            nulls.push(false, work)?;
        }
        drop(tokenizer);

        work.check()?;
        entries.sort_unstable_by(|a, b| {
            a.key
                .of(keys.as_str().as_bytes())
                .cmp(b.key.of(keys.as_str().as_bytes()))
                .then(a.row.cmp(&b.row))
                .then(a.hit.position.cmp(&b.hit.position))
        });

        let layout = measure_layout(
            coordinate(rows, "rows")?,
            analyzer.len(),
            &entries,
            keys.as_str().as_bytes(),
            max_doc_length,
            has_nulls,
        )?;

        work.check()?;
        let analyzer_len = coordinate(analyzer.len(), "analyzer length")?;
        let mut out = Charged::with_capacity(layout.total_len, work, ChargeKind::Output)?;
        let inputs = ArchiveInputs {
            field_id,
            analyzer,
            analyzer_len,
            nulls: &nulls,
            lengths: &lengths,
            entries: &entries,
            keys: keys.as_str().as_bytes(),
        };
        write_archive(&mut out, &layout, &inputs, work)?;
        debug_assert_eq!(out.len(), layout.total_len);
        Ok(Self { bytes: out })
    }

    /// Borrows the complete serialized archive bytes while retaining the output charge.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes this index and returns owned archive bytes, releasing the
    /// output reservation.
    #[must_use]
    pub fn into_raw_bytes(self) -> Vec<u8> {
        self.bytes.into_vec()
    }

    /// Parses and returns the header metadata of this encoded index.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the internal buffer header fails validation.
    pub fn header(&self) -> Result<TextIndexHeader<'_>, SearchError> {
        TextIndexHeader::parse(&self.bytes)
    }

    /// Returns borrowed immutable byte slices for every section without
    /// reading section payloads.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the archive framing is invalid.
    pub fn ranges(&self) -> Result<TextIndexRanges<'_>, SearchError> {
        TextIndexRanges::from_archive(&self.bytes)
    }

    /// Returns the byte offset range of `section` inside [`Self::as_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the archive directory is invalid.
    pub fn section_range(&self, section: TextSection) -> Result<Range<usize>, SearchError> {
        let header = TextIndexHeader::parse(&self.bytes)?;
        let dir_entry = header.header_len() + (section as usize) * 8;
        let off = read_u32(&self.bytes, dir_entry, "section offset")? as usize;
        let len = read_u32(&self.bytes, dir_entry + 4, "section length")? as usize;
        let end = off
            .checked_add(len)
            .ok_or_else(|| SearchError::corrupt("section range overflows usize"))?;
        if end > self.bytes.len() {
            return Err(SearchError::corrupt("section range exceeds archive length"));
        }
        Ok(off..end)
    }

    /// Returns the borrowed immutable byte slice of `section`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the archive directory is invalid.
    pub fn section_bytes(&self, section: TextSection) -> Result<&[u8], SearchError> {
        let range = self.section_range(section)?;
        Ok(&self.bytes[range])
    }

    /// Encodes `field` of `batch` with an explicit `analyzer` tag for testing
    /// incompatible-revision recovery.
    ///
    /// # Errors
    ///
    /// Returns the same validation, resource, and interruption errors as
    /// [`Self::encode`].
    #[cfg(test)]
    pub(crate) fn encode_with_analyzer_for_test(
        batch: &RecordBatch,
        field: &str,
        field_id: i32,
        analyzer: &str,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        work.check()?;
        let column = TextColumn::resolve(batch, field)?;
        Self::encode_column(column, field_id, analyzer, work)
    }

    /// Returns a cloned archive buffer where the consumed `target_pos` of
    /// `target_row` in `Positions` is replaced with `impossible_pos` while
    /// keeping the enclosing `Positions` range structurally readable.
    ///
    /// # Panics
    ///
    /// Panics if the archive is malformed or no posting entry for `target_row`
    /// records `target_pos`.
    #[cfg(test)]
    pub(crate) fn with_impossible_position_for_test(
        &self,
        target_row: u32,
        target_pos: u32,
        impossible_pos: u32,
    ) -> Vec<u8> {
        let header = self.header().expect("valid header");
        let ranges = self.ranges().expect("valid ranges");
        let dict = DictionaryView::open(
            ranges.dictionary,
            header.term_count(),
            header.posting_count(),
            ranges.ids.len(),
        )
        .expect("valid dictionary");
        let positions_slice = ranges.positions.expect("positions section");
        let pos_view = PositionsView::open(
            Some(positions_slice),
            header.posting_count(),
            header.max_doc_length(),
        )
        .expect("valid positions");
        let pos_dir_range = self
            .section_range(TextSection::Positions)
            .expect("positions range");

        let mut scratch = TextWork::bounded(1 << 20);
        let mut hits = Charged::new(&scratch, ChargeKind::Scratch);

        for term_idx in 0..dict.term_count() {
            let term_id = u32::try_from(term_idx).expect("u32 term");
            let entry_range = dict.term_entry_range(term_id).expect("entry range");
            let ids_range = dict.term_ids_range(term_id).expect("ids range");
            let ids_slice = &ranges.ids[ids_range];
            let mut cursor = 0usize;
            let mut block_idx = 0u32;
            let mut block_slice: &[u8] = &[];
            let mut block_pos = 0usize;
            let mut block_rem = 0usize;
            let mut prev_row: Option<u32> = None;

            for entry_idx in entry_range {
                if block_rem == 0 {
                    block_slice =
                        decode_ids_block(ids_slice, &mut cursor, term_id, block_idx, &mut scratch)
                            .expect("valid ids block");
                    block_pos = 0;
                    block_rem = BLOCK;
                    block_idx += 1;
                }
                let delta = decode_u32_varint(block_slice, &mut block_pos).expect("row delta");
                block_rem -= 1;
                let row = prev_row.map_or(delta, |p| p + delta);
                prev_row = Some(row);
                if row != target_row {
                    continue;
                }
                hits.clear();
                pos_view
                    .read_entry(entry_idx, None, &mut hits, &mut scratch)
                    .expect("read entry");
                if let Some(slot) = hits.iter().position(|h| h.position == target_pos) {
                    let mut mutated = hits.to_vec();
                    mutated[slot].position = impossible_pos;
                    let mut new_stream = Charged::new(&scratch, ChargeKind::Scratch);
                    for (i, hit) in mutated.iter().enumerate() {
                        let raw_pos = if i == 0 {
                            hit.position
                        } else {
                            hit.position.wrapping_sub(mutated[i - 1].position)
                        };
                        let raw_start = if i == 0 {
                            hit.start
                        } else {
                            hit.start.saturating_sub(mutated[i - 1].end)
                        };
                        let src_len = hit.end - hit.start;
                        encode_u32_varint(raw_pos, &mut new_stream, &mut scratch)
                            .expect("encode pos");
                        encode_u32_varint(raw_start, &mut new_stream, &mut scratch)
                            .expect("encode start");
                        encode_u32_varint(src_len, &mut new_stream, &mut scratch)
                            .expect("encode len");
                    }
                    let crc = section_block_crc32c_metered(
                        TextSection::Positions,
                        entry_idx,
                        0,
                        &new_stream,
                        &mut scratch,
                    )
                    .expect("metered positions crc");
                    new_stream
                        .extend_from_slice(&crc.to_le_bytes(), &mut scratch)
                        .expect("encode crc");

                    let posting_count = header.posting_count() as usize;
                    let offsets_bytes = (posting_count + 1) * 4;
                    let offset_crcs_bytes = posting_count.div_ceil(BLOCK) * BLOCK_CRC_BYTES;
                    let old_start =
                        read_u32(positions_slice, (entry_idx as usize) * 4, "old entry start")
                            .expect("old start") as usize;
                    let old_end = read_u32(
                        positions_slice,
                        (entry_idx as usize + 1) * 4,
                        "old entry end",
                    )
                    .expect("old end") as usize;
                    let old_len = old_end - old_start;
                    let new_len = new_stream.len();

                    let mut out = Vec::with_capacity(self.bytes.len() - old_len + new_len);
                    let splice_at =
                        pos_dir_range.start + offsets_bytes + offset_crcs_bytes + old_start;
                    let splice_end =
                        pos_dir_range.start + offsets_bytes + offset_crcs_bytes + old_end;
                    out.extend_from_slice(&self.bytes[..splice_at]);
                    out.extend_from_slice(&new_stream);
                    out.extend_from_slice(&self.bytes[splice_end..]);

                    let delta_bytes = i64::try_from(new_len).expect("new_len")
                        - i64::try_from(old_len).expect("old_len");
                    for idx in (entry_idx as usize + 1)..=posting_count {
                        let off_at = pos_dir_range.start + idx * 4;
                        let old_val = read_u32(&out, off_at, "offset").expect("offset");
                        let updated =
                            u32::try_from(i64::from(old_val) + delta_bytes).expect("valid offset");
                        out[off_at..off_at + 4].copy_from_slice(&updated.to_le_bytes());
                    }
                    let offset_pages = posting_count.div_ceil(BLOCK);
                    for page_idx in (entry_idx as usize / BLOCK)..offset_pages {
                        let off_crc = positions_offset_page_crc32c(
                            &out[pos_dir_range.start..pos_dir_range.start + offsets_bytes],
                            posting_count,
                            page_idx,
                        )
                        .expect("offset page crc");
                        let crc_at = pos_dir_range.start + offsets_bytes + page_idx * 4;
                        out[crc_at..crc_at + 4].copy_from_slice(&off_crc.to_le_bytes());
                    }
                    let dir_len_at =
                        header.header_len() + (TextSection::Positions as usize) * 8 + 4;
                    let new_pos_len = u32::try_from(
                        i64::try_from(pos_dir_range.len()).expect("pos len") + delta_bytes,
                    )
                    .expect("u32 len");
                    out[dir_len_at..dir_len_at + 4].copy_from_slice(&new_pos_len.to_le_bytes());
                    return out;
                }
            }
        }
        panic!("target row {target_row} records no position {target_pos}");
    }
}

/// Accounts for one completed `Ids` posting block's length varint, payload,
/// and CRC32C trailer, resetting block counters.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] if `block_payload` overflows `u32`.
fn flush_ids_measured(
    ids_bytes_len: &mut usize,
    block_entries: &mut usize,
    block_payload: &mut usize,
) -> Result<(), SearchError> {
    if *block_entries == 0 {
        return Ok(());
    }
    let payload_u32 = coordinate(*block_payload, "ids block bytes")?;
    *ids_bytes_len += varint_len(payload_u32) as usize + *block_payload + BLOCK_CRC_BYTES;
    *block_entries = 0;
    *block_payload = 0;
    Ok(())
}

/// Computes exact byte sizes and offsets for every section before output allocation.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] if encoded table dimensions or byte
/// offsets overflow `u32` or `usize`.
fn measure_layout(
    rows: u32,
    analyzer_len: usize,
    entries: &[Entry],
    keys: &[u8],
    max_doc_length: u32,
    has_nulls: bool,
) -> Result<MeasuredLayout, SearchError> {
    let mut terms = 0usize;
    let mut dict_bytes_len = 0usize;
    let mut postings = 0usize;
    let mut ids_bytes_len = 0usize;
    let mut ids_block_entries = 0usize;
    let mut ids_block_payload = 0usize;
    let mut positions_bytes_len = 0usize;
    let mut max_tf = 0u32;

    let mut first_row: Option<u32> = None;
    let mut cur_tf = 0u32;
    let mut prev_pos = 0u32;
    let mut prev_end = 0u32;

    for (index, entry) in entries.iter().enumerate() {
        let previous = index.checked_sub(1).map(|before| entries[before]);
        let new_term = previous.is_none_or(|before| before.key.of(keys) != entry.key.of(keys));
        let new_entry = new_term || previous.is_some_and(|before| before.row != entry.row);
        if new_term {
            flush_ids_measured(
                &mut ids_bytes_len,
                &mut ids_block_entries,
                &mut ids_block_payload,
            )?;
            terms += 1;
            dict_bytes_len = dict_bytes_len
                .checked_add(entry.key.range().len())
                .ok_or_else(|| SearchError::invalid("dictionary bytes exceed usize"))?;
            first_row = None;
        }
        if new_entry {
            if previous.is_some() {
                max_tf = max_tf.max(cur_tf);
            }
            cur_tf = 1;
            postings += 1;
            let row_delta = first_row.map_or(entry.row, |prev| entry.row - prev);
            first_row = Some(entry.row);
            ids_block_payload += varint_len(row_delta) as usize;
            ids_block_entries += 1;
            if ids_block_entries == BLOCK {
                flush_ids_measured(
                    &mut ids_bytes_len,
                    &mut ids_block_entries,
                    &mut ids_block_payload,
                )?;
            }
            positions_bytes_len += (varint_len(entry.hit.position)
                + varint_len(entry.hit.start)
                + varint_len(entry.hit.end - entry.hit.start))
                as usize
                + BLOCK_CRC_BYTES;
            prev_pos = entry.hit.position;
            prev_end = entry.hit.end;
        } else {
            cur_tf += 1;
            positions_bytes_len += (varint_len(entry.hit.position - prev_pos)
                + varint_len(entry.hit.start - prev_end)
                + varint_len(entry.hit.end - entry.hit.start))
                as usize;
            prev_pos = entry.hit.position;
            prev_end = entry.hit.end;
        }
    }
    flush_ids_measured(
        &mut ids_bytes_len,
        &mut ids_block_entries,
        &mut ids_block_payload,
    )?;
    if !entries.is_empty() {
        max_tf = max_tf.max(cur_tf);
    }

    let terms_u32 = coordinate(terms, "dictionary terms")?;
    let postings_u32 = coordinate(postings, "postings")?;
    let positions_u32 = coordinate(entries.len(), "positions")?;
    let dict_bytes_len_u32 = coordinate(dict_bytes_len, "dictionary bytes")?;
    coordinate(ids_bytes_len, "ids bytes")?;
    coordinate(positions_bytes_len, "positions bytes")?;

    let length_width = width_for_max(max_doc_length);
    let freq_width = width_for_max(max_tf);

    let nulls_len = if has_nulls { paged_nulls_len(rows)? } else { 0 };
    let lengths_len = paged_section_len(rows, length_width)?;
    let dict_len = if terms == 0 {
        0
    } else {
        let dict_pages = terms.div_ceil(DICT_PAGE_TERMS);
        4_usize
            .checked_add((3 * terms + 2) * 4)
            .and_then(|v| v.checked_add(dict_bytes_len))
            .and_then(|v| v.checked_add(dict_pages * BLOCK_CRC_BYTES * 2))
            .ok_or_else(|| SearchError::invalid("dictionary section exceeds usize"))?
    };
    let ids_len = ids_bytes_len;
    let freq_len = paged_section_len(postings_u32, freq_width)?;
    let pos_len = if postings == 0 {
        0
    } else {
        let offset_pages = postings.div_ceil(BLOCK);
        (postings + 1)
            .checked_mul(4)
            .and_then(|v| v.checked_add(offset_pages * BLOCK_CRC_BYTES))
            .and_then(|v| v.checked_add(positions_bytes_len))
            .ok_or_else(|| SearchError::invalid("positions section exceeds usize"))?
    };

    let raw_lens = [nulls_len, lengths_len, dict_len, ids_len, freq_len, pos_len];
    let dir_end = FIXED_HEADER_BYTES
        .checked_add(analyzer_len)
        .and_then(|v| v.checked_add(BLOCK_CRC_BYTES))
        .and_then(|v| v.checked_add(SECTION_DIR_BYTES))
        .ok_or_else(|| SearchError::invalid("header exceeds usize"))?;

    let mut section_lens = [0u32; SECTION_COUNT];
    let mut section_offs = [0u32; SECTION_COUNT];
    let mut cursor = dir_end;
    for (idx, &len) in raw_lens.iter().enumerate() {
        section_offs[idx] = coordinate(cursor, "section offset")?;
        section_lens[idx] = coordinate(len, "section length")?;
        cursor = cursor
            .checked_add(len)
            .ok_or_else(|| SearchError::invalid("archive size exceeds usize"))?;
    }
    coordinate(cursor, "archive size")?;

    Ok(MeasuredLayout {
        rows,
        terms: terms_u32,
        dict_bytes_len: dict_bytes_len_u32,
        postings: postings_u32,
        positions: positions_u32,
        max_doc_length,
        has_nulls,
        length_width,
        freq_width,
        section_lens,
        section_offs,
        total_len: cursor,
    })
}

/// Serializes the complete archive into pre-admitted `out`.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if writing
/// is interrupted, [`SearchError::Resource`] if output buffer growth is
/// refused, or [`SearchError::Invalid`] if serialized offsets overflow `u32`.
fn write_archive(
    out: &mut Charged<u8>,
    layout: &MeasuredLayout,
    inputs: &ArchiveInputs<'_>,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    let entries = inputs.entries;
    let keys = inputs.keys;

    // 1. Header (40 + analyzer.len() + 4-byte CRC32C).
    let header_start = out.len();
    out.extend_from_slice(INDEX_MAGIC, work)?;
    out.extend_from_slice(&INDEX_VERSION.to_le_bytes(), work)?;
    out.extend_from_slice(&inputs.field_id.to_le_bytes(), work)?;
    out.push(COVERAGE_COMPLETE, work)?;
    out.push(u8::from(layout.has_nulls), work)?;
    out.push(layout.length_width, work)?;
    out.push(layout.freq_width, work)?;
    out.extend_from_slice(&layout.rows.to_le_bytes(), work)?;
    out.extend_from_slice(&layout.terms.to_le_bytes(), work)?;
    out.extend_from_slice(&layout.postings.to_le_bytes(), work)?;
    out.extend_from_slice(&layout.positions.to_le_bytes(), work)?;
    out.extend_from_slice(&layout.max_doc_length.to_le_bytes(), work)?;
    out.extend_from_slice(&inputs.analyzer_len.to_le_bytes(), work)?;
    out.extend_from_slice(inputs.analyzer.as_bytes(), work)?;
    let hdr_crc = header_crc32c(&out[header_start..]);
    out.extend_from_slice(&hdr_crc.to_le_bytes(), work)?;

    // 2. Section directory (6 * 8 = 48 bytes).
    for idx in 0..SECTION_COUNT {
        out.extend_from_slice(&layout.section_offs[idx].to_le_bytes(), work)?;
        out.extend_from_slice(&layout.section_lens[idx].to_le_bytes(), work)?;
    }

    // 3. Nulls section (paged with per-64-byte page CRC32C).
    if layout.has_nulls {
        let total_bitmap_bytes = (layout.rows as usize).div_ceil(8);
        let page_count = total_bitmap_bytes.div_ceil(NULLS_PAGE_BYTES);
        for page_idx in 0..page_count {
            let byte_lo = page_idx * NULLS_PAGE_BYTES;
            let page_bytes = NULLS_PAGE_BYTES.min(total_bitmap_bytes - byte_lo);
            let page_start = out.len();
            out.extend_filled(page_bytes, 0, work)?;
            let row_lo = byte_lo * 8;
            let row_hi = (row_lo + page_bytes * 8).min(inputs.nulls.len());
            for (offset, &is_null) in inputs.nulls[row_lo..row_hi].iter().enumerate() {
                if !is_null {
                    out[page_start + offset / 8] |= 1u8 << (offset % 8);
                }
            }
            let page_id = coordinate(page_idx, "nulls page")?;
            let page_crc = section_block_crc32c(TextSection::Nulls, page_id, 0, &out[page_start..]);
            out.extend_from_slice(&page_crc.to_le_bytes(), work)?;
        }
    }

    // 4. Lengths section (BLOCK-paged with trailing per-page CRC32C).
    write_paged_uints(
        out,
        TextSection::Lengths,
        inputs.lengths.iter().copied(),
        layout.length_width,
        work,
    )?;

    if layout.terms == 0 {
        return Ok(());
    }

    work.check()?;
    // 5. Dictionary section.
    let terms = layout.terms as usize;
    out.extend_from_slice(&layout.dict_bytes_len.to_le_bytes(), work)?;
    let tables_start = out.len();
    let table_slots = 3 * terms + 2;
    out.extend_filled(table_slots * 4, 0, work)?;
    let dict_bytes_start = out.len();

    let mut term_idx = 0usize;
    let mut entry_idx = 0u32;
    let mut ids_bytes_cursor = 0usize;
    let mut ids_block_entries = 0usize;
    let mut ids_block_payload = 0usize;
    let mut first_row: Option<u32> = None;

    for (index, entry) in entries.iter().enumerate() {
        let previous = index.checked_sub(1).map(|before| entries[before]);
        let new_term = previous.is_none_or(|before| before.key.of(keys) != entry.key.of(keys));
        let new_entry = new_term || previous.is_some_and(|before| before.row != entry.row);
        if new_term {
            flush_ids_measured(
                &mut ids_bytes_cursor,
                &mut ids_block_entries,
                &mut ids_block_payload,
            )?;
            if previous.is_some() {
                write_u32_slot(out, tables_start, terms + term_idx, entry_idx);
                write_u32_slot(
                    out,
                    tables_start,
                    2 * terms + 1 + term_idx,
                    coordinate(ids_bytes_cursor, "ids offset")?,
                );
            }
            let key_slice = entry.key.of(keys);
            out.extend_from_slice(key_slice, work)?;
            let key_end = coordinate(out.len() - dict_bytes_start, "dictionary bytes")?;
            write_u32_slot(out, tables_start, term_idx, key_end);
            term_idx += 1;
            first_row = None;
        }
        if new_entry {
            let delta = first_row.map_or(entry.row, |prev| entry.row - prev);
            first_row = Some(entry.row);
            ids_block_payload += varint_len(delta) as usize;
            ids_block_entries += 1;
            if ids_block_entries == BLOCK {
                flush_ids_measured(
                    &mut ids_bytes_cursor,
                    &mut ids_block_entries,
                    &mut ids_block_payload,
                )?;
            }
            entry_idx += 1;
        }
    }
    flush_ids_measured(
        &mut ids_bytes_cursor,
        &mut ids_block_entries,
        &mut ids_block_payload,
    )?;
    write_u32_slot(out, tables_start, terms + term_idx, entry_idx);
    write_u32_slot(
        out,
        tables_start,
        2 * terms + 1 + term_idx,
        coordinate(ids_bytes_cursor, "ids offset")?,
    );
    let dict_pages = terms.div_ceil(DICT_PAGE_TERMS);
    let dict_bytes_end = out.len();
    for page_idx in 0..dict_pages {
        let crc = dictionary_page_crc32c(
            &out[tables_start..dict_bytes_start],
            &out[dict_bytes_start..dict_bytes_end],
            terms,
            page_idx,
            work,
        )?;
        out.extend_from_slice(&crc.to_le_bytes(), work)?;
    }
    for page_idx in 0..dict_pages {
        let crc =
            dictionary_table_page_crc32c(&out[tables_start..dict_bytes_start], terms, page_idx)?;
        out.extend_from_slice(&crc.to_le_bytes(), work)?;
    }

    work.check()?;
    // 6. Ids section (length-prefixed BLOCK-sized delta-varint blocks + CRC32C).
    let mut ids_block_buf = Charged::new(work, ChargeKind::Scratch);
    let mut ids_term_id = 0u32;
    let mut ids_block_idx = 0u32;
    let mut ids_block_count = 0usize;
    let mut first_row: Option<u32> = None;
    for (index, entry) in entries.iter().enumerate() {
        let previous = index.checked_sub(1).map(|before| entries[before]);
        let new_term = previous.is_none_or(|before| before.key.of(keys) != entry.key.of(keys));
        let new_entry = new_term || previous.is_some_and(|before| before.row != entry.row);
        if new_term {
            if previous.is_some() {
                flush_ids_block(
                    out,
                    &mut ids_block_buf,
                    ids_term_id,
                    &mut ids_block_idx,
                    &mut ids_block_count,
                    work,
                )?;
                ids_term_id += 1;
            }
            ids_block_idx = 0;
            first_row = None;
        }
        if new_entry {
            let delta = first_row.map_or(entry.row, |prev| entry.row - prev);
            first_row = Some(entry.row);
            encode_u32_varint(delta, &mut ids_block_buf, work)?;
            ids_block_count += 1;
            if ids_block_count == BLOCK {
                flush_ids_block(
                    out,
                    &mut ids_block_buf,
                    ids_term_id,
                    &mut ids_block_idx,
                    &mut ids_block_count,
                    work,
                )?;
            }
        }
    }
    flush_ids_block(
        out,
        &mut ids_block_buf,
        ids_term_id,
        &mut ids_block_idx,
        &mut ids_block_count,
        work,
    )?;
    drop(ids_block_buf);

    work.check()?;
    // 7. Frequencies section (BLOCK-paged with trailing per-page CRC32C).
    let mut freq_page_start = out.len();
    let mut freq_page_items = 0usize;
    let mut freq_page_id = 0u32;
    let mut cur_tf = 0u32;
    for (index, entry) in entries.iter().enumerate() {
        let previous = index.checked_sub(1).map(|before| entries[before]);
        let new_entry = previous.is_none_or(|before| {
            before.row != entry.row || before.key.of(keys) != entry.key.of(keys)
        });
        if new_entry {
            if previous.is_some() {
                write_packed_uint(cur_tf, layout.freq_width, out, work)?;
                freq_page_items += 1;
                if freq_page_items == BLOCK {
                    append_page_crc(
                        out,
                        TextSection::Frequencies,
                        &mut freq_page_id,
                        &mut freq_page_start,
                        &mut freq_page_items,
                        work,
                    )?;
                }
            }
            cur_tf = 1;
        } else {
            cur_tf += 1;
        }
    }
    write_packed_uint(cur_tf, layout.freq_width, out, work)?;
    freq_page_items += 1;
    append_page_crc(
        out,
        TextSection::Frequencies,
        &mut freq_page_id,
        &mut freq_page_start,
        &mut freq_page_items,
        work,
    )?;

    work.check()?;
    // 8. Positions section (offsets + offset-page CRCs + per-entry stream + entry CRC32C).
    let pos_offsets_start = out.len();
    let pos_offset_pages = (layout.postings as usize).div_ceil(BLOCK);
    out.extend_filled((layout.postings as usize + 1) * 4, 0, work)?;
    let pos_offset_crcs_start = out.len();
    out.extend_filled(pos_offset_pages * BLOCK_CRC_BYTES, 0, work)?;
    let pos_data_start = out.len();
    let mut pos_entry_start = out.len();
    let mut pos_entry_idx = 0usize;
    let mut prev_pos = 0u32;
    let mut prev_end = 0u32;

    for (index, entry) in entries.iter().enumerate() {
        let previous = index.checked_sub(1).map(|before| entries[before]);
        let new_entry = previous.is_none_or(|before| {
            before.row != entry.row || before.key.of(keys) != entry.key.of(keys)
        });
        if new_entry {
            if previous.is_some() {
                let entry_crc = section_block_crc32c_metered(
                    TextSection::Positions,
                    coordinate(pos_entry_idx, "position entry")?,
                    0,
                    &out[pos_entry_start..],
                    work,
                )?;
                out.extend_from_slice(&entry_crc.to_le_bytes(), work)?;
                pos_entry_idx += 1;
                let off = coordinate(out.len() - pos_data_start, "positions bytes")?;
                write_u32_slot(out, pos_offsets_start, pos_entry_idx, off);
                pos_entry_start = out.len();
            }
            encode_u32_varint(entry.hit.position, out, work)?;
            encode_u32_varint(entry.hit.start, out, work)?;
            encode_u32_varint(entry.hit.end - entry.hit.start, out, work)?;
        } else {
            encode_u32_varint(entry.hit.position - prev_pos, out, work)?;
            encode_u32_varint(entry.hit.start - prev_end, out, work)?;
            encode_u32_varint(entry.hit.end - entry.hit.start, out, work)?;
        }
        prev_pos = entry.hit.position;
        prev_end = entry.hit.end;
    }
    let entry_crc = section_block_crc32c_metered(
        TextSection::Positions,
        coordinate(pos_entry_idx, "position entry")?,
        0,
        &out[pos_entry_start..],
        work,
    )?;
    out.extend_from_slice(&entry_crc.to_le_bytes(), work)?;
    let final_pos_off = coordinate(out.len() - pos_data_start, "positions bytes")?;
    write_u32_slot(out, pos_offsets_start, pos_entry_idx + 1, final_pos_off);
    for page_idx in 0..pos_offset_pages {
        let crc = positions_offset_page_crc32c(
            &out[pos_offsets_start..pos_offset_crcs_start],
            layout.postings as usize,
            page_idx,
        )?;
        write_u32_slot(out, pos_offset_crcs_start, page_idx, crc);
    }

    Ok(())
}

/// Writes `values` in `BLOCK`-entry pages with a trailing CRC32C per page.
///
/// # Errors
///
/// Propagates [`SearchError::Resource`] or [`SearchError::Invalid`] from packed
/// encoding or CRC framing.
fn write_paged_uints(
    out: &mut Charged<u8>,
    section: TextSection,
    values: impl Iterator<Item = u32>,
    width: u8,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    let mut page_start = out.len();
    let mut page_items = 0usize;
    let mut page_id = 0u32;
    for value in values {
        write_packed_uint(value, width, out, work)?;
        page_items += 1;
        if page_items == BLOCK {
            append_page_crc(
                out,
                section,
                &mut page_id,
                &mut page_start,
                &mut page_items,
                work,
            )?;
        }
    }
    append_page_crc(
        out,
        section,
        &mut page_id,
        &mut page_start,
        &mut page_items,
        work,
    )
}

/// Appends the trailing CRC32C for the current page if non-empty and resets
/// page tracking for the next page.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] if output buffer growth is refused.
fn append_page_crc(
    out: &mut Charged<u8>,
    section: TextSection,
    page_id: &mut u32,
    page_start: &mut usize,
    page_items: &mut usize,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    if *page_items == 0 {
        return Ok(());
    }
    let crc = section_block_crc32c(section, *page_id, 0, &out[*page_start..]);
    out.extend_from_slice(&crc.to_le_bytes(), work)?;
    *page_id += 1;
    *page_start = out.len();
    *page_items = 0;
    Ok(())
}

/// Writes one length-prefixed `Ids` posting block and its trailing CRC32C.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] if the block byte length overflows `u32`
/// and [`SearchError::Resource`] if output growth is refused.
fn flush_ids_block(
    out: &mut Charged<u8>,
    block_buf: &mut Charged<u8>,
    term_id: u32,
    block_idx: &mut u32,
    block_count: &mut usize,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    if *block_count == 0 {
        return Ok(());
    }
    let payload_len = coordinate(block_buf.len(), "ids block length")?;
    encode_u32_varint(payload_len, out, work)?;
    out.extend_from_slice(block_buf, work)?;
    let crc = section_block_crc32c_metered(TextSection::Ids, term_id, *block_idx, block_buf, work)?;
    out.extend_from_slice(&crc.to_le_bytes(), work)?;
    block_buf.clear();
    *block_count = 0;
    *block_idx += 1;
    Ok(())
}

/// Writes `value` into little-endian `u32` slot `slot` starting at `base`.
fn write_u32_slot(out: &mut Charged<u8>, base: usize, slot: usize, value: u32) {
    let at = base + slot * 4;
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
