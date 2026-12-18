//! Detached immutable byte format for file-local exact identifier indexes.
//!
//! Each encoded index produces separately addressable byte ranges:
//! - `metadata`: validated header, effective binding identity, row count,
//!   range sizes, and `row_ids` CRC32C protected by CRC32C.
//! - `bloom`: optional paged split-block Bloom filter (`vortex::bloom` / `Sbbf`)
//!   for possible-file pruning, with O(1) header framing and lazy per-page
//!   CRC32C verification on probe.
//! - `key_directory`: sorted distinct non-null keys partitioned into
//!   independently verifiable pages of up to [`DIR_PAGE_KEYS`] keys, each
//!   protected by a page- and section-bound CRC32C validated lazily on access.
//! - `row_ids`: contiguous little-endian `u32` file-local row coordinates per
//!   key, sliced by exact `(start..end)` range on lookup and verified lazily
//!   against both the directory-bound per-key CRC32C and `row_count`/strict-order
//!   invariants before returning any rows.
//!
//! Every proportional scratch and output buffer is admitted through [`Charged`]
//! on [`IdentityWork`] before allocation.

use std::io::Write;
use std::ops::Range;

use parquet::bloom_filter::Sbbf;

use super::binding::{ExtractionMode, IdentityBinding, KeyShape};
use super::error::{IdentityError, coordinate};
use super::work::{Charged, IdentityWork, WorkUnit};
use crate::parquet::writer_properties::BLOOM_FPP;
use crate::vortex::bloom::{
    ALGORITHM_V1, BloomValue, SBBF_BLOCK_BYTES, filter_bytes, is_valid_bitset_length,
    sbbf_block_index, sbbf_check_block, sbbf_hash_value,
};
use crate::vortex::text::ChargeKind;

/// Magic bytes identifying the metadata range (`WYID`).
const META_MAGIC: [u8; 4] = *b"WYID";
/// Current format version.
const FORMAT_VERSION: u32 = 1;
/// Fixed prefix bytes before variable column/child names in metadata.
const META_FIXED_BYTES: usize = 55;
/// Hard ceiling on encoded metadata range bytes so malformed metadata rejects in O(1).
const MAX_METADATA_BYTES: usize = 64 * 1024;
/// Trailing CRC32C byte length in checksummed headers and pages.
const CRC_BYTES: usize = 4;

/// Magic bytes identifying the optional Bloom pruning range (`WIBL`).
const BLOOM_MAGIC: [u8; 4] = *b"WIBL";
/// Domain tag bound into each Bloom page CRC32C (`WIBP`).
const BLOOM_PAGE_DOMAIN: [u8; 4] = *b"WIBP";
/// Maximum SBBF 32-byte blocks grouped into one lazily verified Bloom page (1 KiB payload).
const BLOOM_PAGE_BLOCKS: usize = 32;
/// Header bytes of the Bloom pruning range (`magic + algorithm + bitset_len + header_crc32c`).
const BLOOM_HEADER_BYTES: usize = 16;

/// Magic bytes identifying the sorted key directory range (`WIKD`).
const DIR_MAGIC: [u8; 4] = *b"WIKD";
/// Domain tag bound into each key directory page CRC32C (`WIKP`).
const DIR_PAGE_DOMAIN: [u8; 4] = *b"WIKP";
/// Domain tag bound into each key directory offset-table page CRC32C (`WIKO`).
const DIR_OFFSET_DOMAIN: [u8; 4] = *b"WIKO";
/// Maximum distinct keys packed into one lazily verified directory page.
pub(super) const DIR_PAGE_KEYS: usize = 64;
/// Number of directory page offsets grouped into each CRC32C-verified offset page.
const DIR_OFFSET_PAGE_SLOTS: usize = 128;
/// Header bytes of the paged key directory range
/// (`magic + distinct_keys + page_keys + page_count + header_crc32c`).
const DIR_HEADER_BYTES: usize = 20;

/// Magic bytes identifying the row-coordinate range (`WIRI`).
const ROW_IDS_MAGIC: [u8; 4] = *b"WIRI";
/// Header bytes of the row-coordinate range (`magic + total_entries + row_ids_crc32c`).
pub(super) const ROW_IDS_HEADER_BYTES: usize = 12;

/// Metadata flag indicating the optional Bloom pruning range is present.
const FLAG_BLOOM_PRESENT: u8 = 0x01;

/// Configuration options for building a file-local exact identifier index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityBuildOptions {
    /// Whether to emit the optional split-block Bloom pruning range when the
    /// column contains at least one non-null key.
    pub enable_bloom: bool,
}

impl Default for IdentityBuildOptions {
    /// Enables optional Bloom pruning by default.
    fn default() -> Self {
        Self { enable_bloom: true }
    }
}

/// Borrowed view of separately addressable immutable index byte ranges.
///
/// Absence of an index (uncovered file) is represented at the caller boundary
/// by `Option<DetachedIdentityRanges<'_>> = None`; once coverage is declared,
/// `metadata`, `key_directory`, and `row_ids` are required ranges whose damage
/// fails deterministically with [`IdentityError::Corrupt`].
#[derive(Clone, Copy, Debug)]
pub struct DetachedIdentityRanges<'a> {
    /// Required metadata descriptor bytes.
    pub metadata: &'a [u8],
    /// Optional Bloom pruning range bytes (`Some` iff metadata declares Bloom).
    pub bloom: Option<&'a [u8]>,
    /// Required sorted key directory bytes.
    pub key_directory: &'a [u8],
    /// Required file-local row coordinate bytes.
    pub row_ids: &'a [u8],
}

/// Owned detached byte ranges after releasing [`IdentityWork`] reservations.
///
/// Used when handing immutable ranges to storage or reopening after dropping
/// all builder and batch state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedIdentityRanges {
    /// Required metadata descriptor bytes.
    pub metadata: Vec<u8>,
    /// Optional Bloom pruning range bytes.
    pub bloom: Option<Vec<u8>>,
    /// Required sorted key directory bytes.
    pub key_directory: Vec<u8>,
    /// Required file-local row coordinate bytes.
    pub row_ids: Vec<u8>,
}

impl OwnedIdentityRanges {
    /// Borrows all immutable ranges as [`DetachedIdentityRanges`].
    #[must_use]
    pub fn as_detached(&self) -> DetachedIdentityRanges<'_> {
        DetachedIdentityRanges {
            metadata: &self.metadata,
            bloom: self.bloom.as_deref(),
            key_directory: &self.key_directory,
            row_ids: &self.row_ids,
        }
    }
}

/// Encoded file-local exact identifier ranges retained against [`IdentityWork`].
#[derive(Debug)]
pub struct EncodedIdentity {
    /// Required metadata range.
    pub(super) metadata: Charged<u8>,
    /// Optional Bloom pruning range.
    pub(super) bloom: Option<Charged<u8>>,
    /// Required key directory range.
    pub(super) key_directory: Charged<u8>,
    /// Required row-coordinate range.
    pub(super) row_ids: Charged<u8>,
}

impl EncodedIdentity {
    /// Borrows the encoded ranges without copying.
    #[must_use]
    pub fn as_detached(&self) -> DetachedIdentityRanges<'_> {
        DetachedIdentityRanges {
            metadata: &self.metadata,
            bloom: self.bloom.as_deref(),
            key_directory: &self.key_directory,
            row_ids: &self.row_ids,
        }
    }

    /// Consumes this encoded output into plain byte vectors, releasing its
    /// [`IdentityWork`] output reservations.
    #[must_use]
    pub fn into_owned_ranges(self) -> OwnedIdentityRanges {
        OwnedIdentityRanges {
            metadata: self.metadata.into_owned_vec(),
            bloom: self.bloom.map(Charged::into_owned_vec),
            key_directory: self.key_directory.into_owned_vec(),
            row_ids: self.row_ids.into_owned_vec(),
        }
    }
}

/// Borrowed extraction descriptor decoded without heap allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExtractionRef<'a> {
    /// Scalar column.
    Scalar,
    /// Repeated child field inside a list of structs.
    RepeatedStructField {
        /// Child field name borrowed from `metadata`.
        field_name: &'a str,
        /// Optional effective positive `PARQUET:field_id`.
        field_id: Option<i32>,
    },
}

/// Zero-allocation metadata decoded from the `metadata` byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ParsedMetadata<'a> {
    /// Total rows in the source file/batch.
    pub(super) row_count: u32,
    /// Distinct non-null keys in `key_directory`.
    pub(super) distinct_keys: u32,
    /// Total `(key, row)` entries in `row_ids`.
    pub(super) total_entries: u32,
    /// Expected byte length of `key_directory`.
    pub(super) key_dir_bytes: usize,
    /// Expected byte length of `row_ids`.
    pub(super) row_ids_bytes: usize,
    /// CRC32C of the `row_ids` coordinate payload.
    pub(super) row_ids_crc32c: u32,
    /// Whether the optional `bloom` range must be present.
    pub(super) bloom_present: bool,
    /// Bound key shape.
    pub(super) key_shape: KeyShape,
    /// Effective top-level `PARQUET:field_id`, if stamped or supplied.
    pub(super) effective_field_id: Option<i32>,
    /// Top-level column name at encoding time.
    pub(super) column_name: &'a str,
    /// Extraction mode encoded in this index.
    pub(super) extraction: ExtractionRef<'a>,
}

/// Borrowed zero-copy view over a lazily verified paged Bloom range.
#[derive(Clone, Copy, Debug)]
pub(super) struct BorrowedBloom<'a> {
    /// Borrowed page bytes starting immediately after the Bloom header.
    pages: &'a [u8],
    /// Total 32-byte SBBF blocks across the filter (power of two).
    num_blocks: usize,
    /// SBBF blocks packed into each CRC32C-protected page.
    blocks_per_page: usize,
    /// Byte stride of each page (`blocks_per_page * 32 + 4`).
    page_stride: usize,
}

impl BorrowedBloom<'_> {
    /// Probes `key` lazily by checksum-verifying only the single Bloom page
    /// containing `key`'s target 32-byte SBBF block, with zero heap allocation.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] if the accessed Bloom page fails
    /// bounds or CRC32C validation.
    pub(super) fn may_contain(
        self,
        key: &[u8],
        work: &mut IdentityWork,
    ) -> Result<bool, IdentityError> {
        let hash = sbbf_hash_value(&BloomValue::Bytes(key));
        let block_idx = sbbf_block_index(self.num_blocks, hash);
        let page_idx = block_idx / self.blocks_per_page;
        let in_page_block = block_idx % self.blocks_per_page;

        let page_start = page_idx * self.page_stride;
        let page_end = page_start + self.page_stride;
        let page_slice = self
            .pages
            .get(page_start..page_end)
            .ok_or_else(|| IdentityError::corrupt("Bloom page slice out of bounds"))?;
        let payload_len = self.page_stride - CRC_BYTES;
        let payload = &page_slice[..payload_len];
        let stored_crc = u32_le(page_slice, payload_len)?;

        work.record(|probe| &mut probe.bloom_pages_validated, 1);
        work.record(|probe| &mut probe.bytes_touched, page_slice.len());

        let expected_crc = compute_bloom_page_crc(page_idx, payload)?;
        if stored_crc != expected_crc {
            return Err(IdentityError::corrupt("Bloom page CRC32C mismatch"));
        }

        let block_off = in_page_block * SBBF_BLOCK_BYTES;
        let block_slice = payload
            .get(block_off..block_off + SBBF_BLOCK_BYTES)
            .ok_or_else(|| IdentityError::corrupt("Bloom block slice out of bounds"))?;
        let block: &[u8; SBBF_BLOCK_BYTES] = block_slice
            .try_into()
            .map_err(|_| IdentityError::corrupt("Bloom block length mismatch"))?;
        Ok(sbbf_check_block(block, hash))
    }
}

/// Input summary passed to [`encode_ranges`] and [`encode_metadata`].
pub(super) struct EncodeHeaderInput<'a> {
    /// Caller-supplied field binding.
    pub(super) binding: &'a IdentityBinding,
    /// Effective top-level `PARQUET:field_id`, if stamped or supplied.
    pub(super) effective_field_id: Option<i32>,
    /// Effective nested child `PARQUET:field_id`, if stamped or supplied.
    pub(super) effective_child_field_id: Option<i32>,
    /// Total rows in the source batch.
    pub(super) row_count: u32,
    /// Distinct non-null keys encoded.
    pub(super) distinct_keys: u32,
    /// Total `(key, row)` entries encoded.
    pub(super) total_entries: u32,
    /// Sum of distinct key byte lengths.
    pub(super) total_key_bytes: usize,
    /// Build options (such as optional Bloom filter generation).
    pub(super) options: IdentityBuildOptions,
}

/// Encodes all ranges from deduplicated, `(key_bytes, row)`-sorted entries.
///
/// # Errors
///
/// Returns [`IdentityError::Resource`], [`IdentityError::Cancelled`], or
/// [`IdentityError::Deadline`] if any scratch or output admission fails or is
/// interrupted, or [`IdentityError::Invalid`] when lengths overflow `u32`.
pub(super) fn encode_ranges(
    header: &EncodeHeaderInput<'_>,
    sorted_entries: &[(Range<usize>, u32)],
    key_arena: &[u8],
    work: &mut IdentityWork,
) -> Result<EncodedIdentity, IdentityError> {
    let mut row_ids = encode_row_ids(header.total_entries, sorted_entries, work)?;
    let (key_directory, row_ids_crc32c) = encode_key_directory(
        header.binding.key_shape(),
        header.distinct_keys,
        header.total_key_bytes,
        sorted_entries,
        key_arena,
        &row_ids,
        work,
    )?;
    row_ids[8..12].copy_from_slice(&row_ids_crc32c.to_le_bytes());

    let bloom = if header.options.enable_bloom && header.distinct_keys > 0 {
        Some(encode_bloom(
            header.distinct_keys,
            sorted_entries,
            key_arena,
            work,
        )?)
    } else {
        None
    };
    let metadata = encode_metadata(
        header,
        key_directory.len(),
        row_ids.len(),
        row_ids_crc32c,
        bloom.is_some(),
        work,
    )?;

    Ok(EncodedIdentity {
        metadata,
        bloom,
        key_directory,
        row_ids,
    })
}

/// Encodes the `row_ids` range (`magic + total_entries + crc_placeholder + [u32; total_entries]`)
/// without performing a redundant whole-buffer checksum pass.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `total_entries` overflows byte
/// sizing, or [`IdentityError::Resource`] / [`IdentityError::Cancelled`] /
/// [`IdentityError::Deadline`] when output admission fails or is interrupted.
fn encode_row_ids(
    total_entries: u32,
    sorted_entries: &[(Range<usize>, u32)],
    work: &mut IdentityWork,
) -> Result<Charged<u8>, IdentityError> {
    let entries_len = usize::try_from(total_entries)
        .map_err(|_| IdentityError::invalid("entry count overflows usize"))?;
    let total_bytes = ROW_IDS_HEADER_BYTES
        .checked_add(
            entries_len
                .checked_mul(4)
                .ok_or_else(|| IdentityError::invalid("row_ids byte size overflows"))?,
        )
        .ok_or_else(|| IdentityError::invalid("row_ids byte size overflows"))?;
    let mut buf = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    buf.extend_from_slice(&ROW_IDS_MAGIC, work)?;
    buf.extend_from_slice(&total_entries.to_le_bytes(), work)?;
    buf.extend_from_slice(&0_u32.to_le_bytes(), work)?;
    let mut idx = 0usize;
    while idx < sorted_entries.len() {
        let take = (sorted_entries.len() - idx).min(work.room(WorkUnit::Rows));
        for &(_, row) in &sorted_entries[idx..idx + take] {
            buf.extend_from_slice(&row.to_le_bytes(), work)?;
        }
        idx += take;
        work.advance(WorkUnit::Rows, take)?;
    }
    Ok(buf)
}

/// Computes the domain-separated CRC32C covering one offset-table page of
/// `page_ends` slots in `key_directory`.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if `off_page_idx` or its offset slice
/// lies out of bounds.
fn dir_offset_page_crc(
    key_directory: &[u8],
    page_count: usize,
    off_page_idx: usize,
) -> Result<u32, IdentityError> {
    let lo = off_page_idx
        .checked_mul(DIR_OFFSET_PAGE_SLOTS)
        .ok_or_else(|| IdentityError::corrupt("directory offset page overflows"))?;
    if lo >= page_count {
        return Err(IdentityError::corrupt(
            "directory offset page index out of bounds",
        ));
    }
    let hi = (lo + DIR_OFFSET_PAGE_SLOTS).min(page_count);
    let slots = key_directory
        .get(DIR_HEADER_BYTES + lo * 4..DIR_HEADER_BYTES + hi * 4)
        .ok_or_else(|| IdentityError::corrupt("directory offset page out of bounds"))?;
    let off_page_u32 = u32::try_from(off_page_idx)
        .map_err(|_| IdentityError::corrupt("directory offset page index exceeds u32"))?;
    let mut crc = crc32c::crc32c(&DIR_OFFSET_DOMAIN);
    crc = crc32c::crc32c_append(crc, &off_page_u32.to_le_bytes());
    Ok(crc32c::crc32c_append(crc, slots))
}

/// Computes the page- and section-bound CRC32C prefix up to the page body.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `page_idx` or `page_key_count`
/// overflows `u32`.
fn compute_dir_page_crc_prefix(
    page_idx: usize,
    page_key_count: usize,
) -> Result<u32, IdentityError> {
    let page_u32 = coordinate(page_idx, "key directory page index")?;
    let keys_u32 = coordinate(page_key_count, "key directory page key count")?;
    let crc = crc32c::crc32c(&DIR_PAGE_DOMAIN);
    let crc = crc32c::crc32c_append(crc, &page_u32.to_le_bytes());
    Ok(crc32c::crc32c_append(crc, &keys_u32.to_le_bytes()))
}

/// Computes the page- and section-bound CRC32C for a key directory page,
/// metering variable-length `page_body` cumulatively through `work`.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `page_idx` or `page_key_count`
/// overflows `u32`, or [`IdentityError::Cancelled`] / [`IdentityError::Deadline`]
/// when observed during chunked CRC hashing.
pub(super) fn compute_dir_page_crc(
    page_idx: usize,
    page_key_count: usize,
    page_body: &[u8],
    work: &mut IdentityWork,
) -> Result<u32, IdentityError> {
    let crc = compute_dir_page_crc_prefix(page_idx, page_key_count)?;
    work.hash_crc32c_chunked(crc, page_body)
}

/// Computes the page- and section-bound CRC32C for one Bloom page.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `page_idx` overflows `u32`.
fn compute_bloom_page_crc(page_idx: usize, page_payload: &[u8]) -> Result<u32, IdentityError> {
    let page_u32 = coordinate(page_idx, "Bloom page index")?;
    let crc = crc32c::crc32c(&BLOOM_PAGE_DOMAIN);
    let crc = crc32c::crc32c_append(crc, &page_u32.to_le_bytes());
    Ok(crc32c::crc32c_append(crc, page_payload))
}

/// Encodes the paged `key_directory` range in one streaming pass over fixed
/// `64`-key pages without archive-proportional scratch vectors, and derives the
/// combined `row_ids` payload CRC32C from the per-key coordinate CRCs.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] on coordinate overflow, or
/// [`IdentityError::Resource`] / [`IdentityError::Cancelled`] /
/// [`IdentityError::Deadline`] on admission refusal or interruption.
fn encode_key_directory(
    key_shape: KeyShape,
    distinct_keys: u32,
    total_key_bytes: usize,
    sorted_entries: &[(Range<usize>, u32)],
    key_arena: &[u8],
    row_ids: &[u8],
    work: &mut IdentityWork,
) -> Result<(Charged<u8>, u32), IdentityError> {
    let keys_count = usize::try_from(distinct_keys)
        .map_err(|_| IdentityError::invalid("distinct key count overflows usize"))?;
    let page_count = keys_count.div_ceil(DIR_PAGE_KEYS);
    let page_table_bytes = page_count
        .checked_mul(4)
        .ok_or_else(|| IdentityError::invalid("key directory page table overflows"))?;
    // Each page carries `row_start_base: u32` (4B) and trailing `page_crc32c: u32` (4B).
    let page_overhead = page_count
        .checked_mul(8)
        .ok_or_else(|| IdentityError::invalid("key directory page overhead overflows"))?;
    let offset_page_count = page_count.div_ceil(DIR_OFFSET_PAGE_SLOTS);
    let offset_crcs_bytes = offset_page_count
        .checked_mul(CRC_BYTES)
        .ok_or_else(|| IdentityError::invalid("key directory offset crcs overflow"))?;
    let key_payload_bytes = match key_shape {
        KeyShape::FixedBinary(width) => {
            let w = usize::try_from(width)
                .map_err(|_| IdentityError::invalid("fixed binary width overflows"))?;
            keys_count
                .checked_mul(8 + w)
                .ok_or_else(|| IdentityError::invalid("key directory size overflows"))?
        }
        KeyShape::Utf8 => keys_count
            .checked_mul(12)
            .and_then(|n| n.checked_add(total_key_bytes))
            .ok_or_else(|| IdentityError::invalid("key directory size overflows"))?,
    };
    let total_bytes = DIR_HEADER_BYTES
        .checked_add(page_table_bytes)
        .and_then(|n| n.checked_add(page_overhead))
        .and_then(|n| n.checked_add(key_payload_bytes))
        .and_then(|n| n.checked_add(offset_crcs_bytes))
        .ok_or_else(|| IdentityError::invalid("key directory size overflows"))?;

    let mut buf = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    let page_keys_u32 = coordinate(DIR_PAGE_KEYS, "directory page keys")?;
    let page_count_u32 = coordinate(page_count, "directory page count")?;
    buf.extend_from_slice(&DIR_MAGIC, work)?;
    buf.extend_from_slice(&distinct_keys.to_le_bytes(), work)?;
    buf.extend_from_slice(&page_keys_u32.to_le_bytes(), work)?;
    buf.extend_from_slice(&page_count_u32.to_le_bytes(), work)?;
    let header_crc = crc32c::crc32c(&buf[0..16]);
    buf.extend_from_slice(&header_crc.to_le_bytes(), work)?;
    buf.extend_filled(page_table_bytes, 0, work)?;

    let pages_base = buf.len();
    let mut entry_idx = 0usize;
    let mut page_idx = 0usize;
    let mut row_start_base = 0_u32;
    let mut row_ids_crc = 0_u32;

    while entry_idx < sorted_entries.len() {
        // Fixed-capacity stack staging for one directory page (<= 64 keys).
        let mut page_entries = [(0usize, 0usize, 0_u32, 0_u32); DIR_PAGE_KEYS];
        let mut k = 0usize;

        while k < DIR_PAGE_KEYS && entry_idx < sorted_entries.len() {
            let span = &sorted_entries[entry_idx].0;
            let key = &key_arena[span.start..span.end];
            let mut next = entry_idx + 1;
            while next < sorted_entries.len() {
                let take = (sorted_entries.len() - next).min(work.room(WorkUnit::Rows));
                let mut matched = 0usize;
                for item in &sorted_entries[next..next + take] {
                    if &key_arena[item.0.start..item.0.end] == key {
                        matched += 1;
                    } else {
                        break;
                    }
                }
                next += matched;
                if matched > 0 {
                    work.advance(WorkUnit::Rows, matched)?;
                }
                if matched < take {
                    break;
                }
            }

            let slice_start = ROW_IDS_HEADER_BYTES + entry_idx * 4;
            let slice_end = ROW_IDS_HEADER_BYTES + next * 4;
            let slice_len = slice_end - slice_start;
            let mut row_crc = 0_u32;
            let mut crc_pos = slice_start;
            while crc_pos < slice_end {
                let rows_left = (slice_end - crc_pos) / 4;
                let take_rows = rows_left.min(work.room(WorkUnit::Rows)).max(1);
                let byte_end = (crc_pos + take_rows * 4).min(slice_end);
                row_crc = crc32c::crc32c_append(row_crc, &row_ids[crc_pos..byte_end]);
                crc_pos = byte_end;
                work.advance(WorkUnit::Rows, take_rows)?;
            }

            row_ids_crc = if entry_idx == 0 {
                row_crc
            } else {
                crc32c::crc32c_combine(row_ids_crc, row_crc, slice_len)
            };
            let row_end = coordinate(next, "row_ids entries")?;
            page_entries[k] = (span.start, span.end, row_end, row_crc);
            k += 1;
            entry_idx = next;
            work.advance(WorkUnit::Keys, 1)?;
        }

        let page_body_start = buf.len();
        buf.extend_from_slice(&row_start_base.to_le_bytes(), work)?;
        for &(_, _, row_end, _) in &page_entries[..k] {
            buf.extend_from_slice(&row_end.to_le_bytes(), work)?;
        }
        for &(_, _, _, row_crc) in &page_entries[..k] {
            buf.extend_from_slice(&row_crc.to_le_bytes(), work)?;
        }

        match key_shape {
            KeyShape::FixedBinary(_) => {
                for &(start, end, _, _) in &page_entries[..k] {
                    buf.extend_from_slice(&key_arena[start..end], work)?;
                }
            }
            KeyShape::Utf8 => {
                let mut key_offset = 0usize;
                for &(start, end, _, _) in &page_entries[..k] {
                    key_offset = key_offset
                        .checked_add(end - start)
                        .ok_or_else(|| IdentityError::invalid("UTF-8 key arena overflows"))?;
                    let local_end = coordinate(key_offset, "UTF-8 page key arena")?;
                    buf.extend_from_slice(&local_end.to_le_bytes(), work)?;
                }
                for &(start, end, _, _) in &page_entries[..k] {
                    buf.extend_from_slice(&key_arena[start..end], work)?;
                }
            }
        }

        let page_crc = compute_dir_page_crc(page_idx, k, &buf[page_body_start..], work)?;
        buf.extend_from_slice(&page_crc.to_le_bytes(), work)?;

        let rel_end = coordinate(buf.len() - pages_base, "key directory page end")?;
        let slot = DIR_HEADER_BYTES + page_idx * 4;
        buf[slot..slot + 4].copy_from_slice(&rel_end.to_le_bytes());

        row_start_base = page_entries[k - 1].2;
        page_idx += 1;
    }

    if page_idx != page_count {
        return Err(IdentityError::invalid(
            "key directory page count mismatch during encoding",
        ));
    }

    for off_page_idx in 0..offset_page_count {
        let crc = dir_offset_page_crc(&buf, page_count, off_page_idx)?;
        buf.extend_from_slice(&crc.to_le_bytes(), work)?;
    }

    Ok((buf, row_ids_crc))
}

/// [`std::io::Write`] adapter streaming Bloom bitset bytes straight into an
/// admitted [`Charged<u8>`] buffer in CRC32C-protected pages without intermediate
/// staging `Vec` allocations.
struct PagedBloomWriter<'a, 'w> {
    /// Target admitted output buffer.
    buf: &'a mut Charged<u8>,
    /// Work context tracking capacity and interruptions.
    work: &'a mut IdentityWork,
    /// Payload bytes per Bloom page (`blocks_per_page * 32`).
    page_payload_bytes: usize,
    /// Current 0-based page index.
    page_idx: usize,
    /// Payload bytes appended to the current page so far.
    in_page: usize,
    /// Byte offset in `buf` where the current page payload started.
    page_start: usize,
    /// Preserved error from `extend_from_slice` or CRC computation.
    error: Option<IdentityError>,
    /// Lifetime anchor.
    _marker: std::marker::PhantomData<&'w ()>,
}

impl Write for PagedBloomWriter<'_, '_> {
    /// Streams raw Bloom bitset slices into CRC32C-protected output pages.
    ///
    /// Checks interruption at [`WorkUnit::Keys`] boundaries per completed page
    /// and preserves any [`IdentityError`] in `self.error`.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::Error`] wrapping `IdentityError` when buffer
    /// admission, page index sizing, or cancellation/deadline checks fail.
    fn write(&mut self, mut data: &[u8]) -> std::io::Result<usize> {
        let total = data.len();
        while !data.is_empty() {
            let take = data.len().min(self.page_payload_bytes - self.in_page);
            if let Err(err) = self.buf.extend_from_slice(&data[..take], self.work) {
                let msg = err.to_string();
                self.error = Some(err);
                return Err(std::io::Error::other(msg));
            }
            self.in_page += take;
            data = &data[take..];

            if self.in_page == self.page_payload_bytes {
                let crc = match compute_bloom_page_crc(self.page_idx, &self.buf[self.page_start..])
                {
                    Ok(crc) => crc,
                    Err(err) => {
                        let msg = err.to_string();
                        self.error = Some(err);
                        return Err(std::io::Error::other(msg));
                    }
                };
                if let Err(err) = self.buf.extend_from_slice(&crc.to_le_bytes(), self.work) {
                    let msg = err.to_string();
                    self.error = Some(err);
                    return Err(std::io::Error::other(msg));
                }
                let page_blocks = (self.page_payload_bytes / SBBF_BLOCK_BYTES).max(1);
                if let Err(err) = self.work.advance(WorkUnit::Keys, page_blocks) {
                    let msg = err.to_string();
                    self.error = Some(err);
                    return Err(std::io::Error::other(msg));
                }
                self.page_idx += 1;
                self.in_page = 0;
                self.page_start = self.buf.len();
            }
        }
        Ok(total)
    }

    /// Completes the [`Write`] contract; page framing occurs inline during [`Self::write`].
    ///
    /// # Errors
    ///
    /// Never fails on its own (`Ok(())`).
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Computes `(blocks_per_page, page_count, page_stride)` for a valid SBBF
/// `bitset_len` (`32..=BITSET_MAX_LENGTH`, power of two).
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if `bitset_len` is not a valid SBBF size.
fn bloom_page_geometry(bitset_len: usize) -> Result<(usize, usize, usize), IdentityError> {
    if !is_valid_bitset_length(bitset_len) {
        return Err(IdentityError::corrupt("Bloom bitset length is invalid"));
    }
    let num_blocks = bitset_len / SBBF_BLOCK_BYTES;
    let blocks_per_page = num_blocks.min(BLOOM_PAGE_BLOCKS);
    let page_count = num_blocks / blocks_per_page;
    let page_stride = blocks_per_page * SBBF_BLOCK_BYTES + CRC_BYTES;
    Ok((blocks_per_page, page_count, page_stride))
}

/// Encodes the optional `vortex::bloom` (`Sbbf`) pruning range with admitted
/// scratch covering the filter's internal `Vec<Block>` and paged per-block CRC32C.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] if Bloom sizing fails, or
/// [`IdentityError::Resource`] / [`IdentityError::Cancelled`] /
/// [`IdentityError::Deadline`] on admission refusal or interruption.
fn encode_bloom(
    distinct_keys: u32,
    sorted_entries: &[(Range<usize>, u32)],
    key_arena: &[u8],
    work: &mut IdentityWork,
) -> Result<Charged<u8>, IdentityError> {
    let num_bytes = filter_bytes(u64::from(distinct_keys), BLOOM_FPP)
        .map_err(|err| IdentityError::invalid(format!("Bloom sizing failed: {err}")))?;
    let _sbbf_charge = work.reserve_bytes(num_bytes, ChargeKind::Scratch)?;
    let mut filter = Sbbf::new_with_num_of_bytes(num_bytes);

    let mut idx = 0usize;
    while idx < sorted_entries.len() {
        let key = &key_arena[sorted_entries[idx].0.clone()];
        BloomValue::Bytes(key).with_bytes(|bytes| filter.insert(bytes));
        work.advance(WorkUnit::Keys, 1)?;
        idx += 1;
        while idx < sorted_entries.len() {
            let take = (sorted_entries.len() - idx).min(work.room(WorkUnit::Rows));
            let mut matched = 0usize;
            for item in &sorted_entries[idx..idx + take] {
                if &key_arena[item.0.clone()] == key {
                    matched += 1;
                } else {
                    break;
                }
            }
            idx += matched;
            if matched > 0 {
                work.advance(WorkUnit::Rows, matched)?;
            }
            if matched < take {
                break;
            }
        }
    }
    filter.fold_to_target_fpp(BLOOM_FPP);

    let actual_bitset_len = filter
        .num_blocks()
        .checked_mul(SBBF_BLOCK_BYTES)
        .ok_or_else(|| IdentityError::invalid("Bloom bitset size overflows"))?;
    let (blocks_per_page, page_count, page_stride) = bloom_page_geometry(actual_bitset_len)
        .map_err(|_| IdentityError::invalid("folded Bloom bitset size is invalid"))?;
    let bitset_len_u32 = coordinate(actual_bitset_len, "Bloom bitset")?;
    let total_bytes = BLOOM_HEADER_BYTES
        .checked_add(
            page_count
                .checked_mul(page_stride)
                .ok_or_else(|| IdentityError::invalid("Bloom range size overflows"))?,
        )
        .ok_or_else(|| IdentityError::invalid("Bloom range size overflows"))?;

    let mut buf = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    buf.extend_from_slice(&BLOOM_MAGIC, work)?;
    buf.extend_from_slice(&ALGORITHM_V1.to_le_bytes(), work)?;
    buf.extend_from_slice(&bitset_len_u32.to_le_bytes(), work)?;
    let header_crc = crc32c::crc32c(&buf[0..12]);
    buf.extend_from_slice(&header_crc.to_le_bytes(), work)?;

    let page_start = buf.len();
    let mut writer = PagedBloomWriter {
        buf: &mut buf,
        work,
        page_payload_bytes: blocks_per_page * SBBF_BLOCK_BYTES,
        page_idx: 0,
        in_page: 0,
        page_start,
        error: None,
        _marker: std::marker::PhantomData,
    };
    if let Err(err) = filter.write_bitset(&mut writer) {
        if let Some(identity_err) = writer.error.take() {
            return Err(identity_err);
        }
        return Err(IdentityError::invalid(format!(
            "failed to write Bloom bitset: {err}"
        )));
    }
    if writer.in_page != 0 || writer.page_idx != page_count {
        return Err(IdentityError::invalid("Bloom bitset writer ended mid-page"));
    }

    Ok(buf)
}

/// Exposes [`encode_bloom`] to unit tests for single-step memory-admission bounds.
///
/// # Errors
///
/// Returns the [`IdentityError`] failures documented on [`encode_bloom`].
#[cfg(test)]
pub(super) fn encode_bloom_for_test(
    distinct_keys: u32,
    sorted_entries: &[(Range<usize>, u32)],
    key_arena: &[u8],
    work: &mut IdentityWork,
) -> Result<Charged<u8>, IdentityError> {
    encode_bloom(distinct_keys, sorted_entries, key_arena, work)
}

/// Computes the unpaged `Sbbf` bitset length declared inside an encoded Bloom header.
///
/// # Panics
///
/// Panics when `bloom` does not carry a valid Bloom header.
#[cfg(test)]
pub(super) fn bloom_bitset_len_for_test(bloom: &[u8]) -> usize {
    validate_bloom_header(bloom)
        .expect("valid Bloom header")
        .num_blocks
        * SBBF_BLOCK_BYTES
}

/// Encodes the metadata descriptor range with trailing CRC32C.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when header lengths overflow `u32`, or
/// [`IdentityError::Resource`] / [`IdentityError::Cancelled`] /
/// [`IdentityError::Deadline`] on admission refusal or interruption.
fn encode_metadata(
    header: &EncodeHeaderInput<'_>,
    key_dir_bytes: usize,
    row_ids_bytes: usize,
    row_ids_crc32c: u32,
    bloom_present: bool,
    work: &mut IdentityWork,
) -> Result<Charged<u8>, IdentityError> {
    let col_bytes = header.binding.column_name().as_bytes();
    let (extraction_tag, child_field_id, child_bytes) = match header.binding.extraction() {
        ExtractionMode::Scalar => (0_u8, 0_i32, &[][..]),
        ExtractionMode::RepeatedStructField { field_name, .. } => (
            1_u8,
            header.effective_child_field_id.unwrap_or(0),
            field_name.as_bytes(),
        ),
    };
    let (shape_tag, fixed_width) = match header.binding.key_shape() {
        KeyShape::FixedBinary(width) => (0_u8, width),
        KeyShape::Utf8 => (1_u8, 0_u32),
    };

    let col_len = coordinate(col_bytes.len(), "column name")?;
    let child_len = coordinate(child_bytes.len(), "child field name")?;
    let key_dir_len = coordinate(key_dir_bytes, "key directory bytes")?;
    let row_ids_len = coordinate(row_ids_bytes, "row_ids bytes")?;

    let total_bytes = META_FIXED_BYTES
        .checked_add(col_bytes.len())
        .and_then(|n| n.checked_add(child_bytes.len()))
        .and_then(|n| n.checked_add(CRC_BYTES))
        .ok_or_else(|| IdentityError::invalid("metadata byte size overflows"))?;
    if total_bytes > MAX_METADATA_BYTES {
        return Err(IdentityError::invalid(format!(
            "metadata byte size {total_bytes} exceeds limit {MAX_METADATA_BYTES}"
        )));
    }

    let mut buf = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    buf.extend_from_slice(&META_MAGIC, work)?;
    buf.extend_from_slice(&FORMAT_VERSION.to_le_bytes(), work)?;
    buf.extend_from_slice(&header.row_count.to_le_bytes(), work)?;
    buf.extend_from_slice(&header.distinct_keys.to_le_bytes(), work)?;
    buf.extend_from_slice(&header.total_entries.to_le_bytes(), work)?;
    buf.extend_from_slice(&key_dir_len.to_le_bytes(), work)?;
    buf.extend_from_slice(&row_ids_len.to_le_bytes(), work)?;
    buf.extend_from_slice(&row_ids_crc32c.to_le_bytes(), work)?;
    buf.push(if bloom_present { FLAG_BLOOM_PRESENT } else { 0 }, work)?;
    buf.push(shape_tag, work)?;
    buf.extend_from_slice(&fixed_width.to_le_bytes(), work)?;
    buf.push(extraction_tag, work)?;
    buf.extend_from_slice(&header.effective_field_id.unwrap_or(0).to_le_bytes(), work)?;
    buf.extend_from_slice(&col_len.to_le_bytes(), work)?;
    buf.extend_from_slice(&child_field_id.to_le_bytes(), work)?;
    buf.extend_from_slice(&child_len.to_le_bytes(), work)?;
    buf.extend_from_slice(col_bytes, work)?;
    buf.extend_from_slice(child_bytes, work)?;

    let crc = crc32c::crc32c(&buf);
    buf.extend_from_slice(&crc.to_le_bytes(), work)?;
    Ok(buf)
}

/// Validates and parses the bounded `metadata` range without allocating.
///
/// Enforces fixed magic/version bounds, `MAX_METADATA_BYTES`, and exact length
/// agreement BEFORE computing CRC32C so malformed oversized metadata rejects in
/// strict O(1) time.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when the header, bounds, CRC32C,
/// lengths, or encoded descriptors fail validation.
pub(super) fn parse_metadata<'a>(
    bytes: &'a [u8],
    work: &mut IdentityWork,
) -> Result<ParsedMetadata<'a>, IdentityError> {
    if bytes.len() < META_FIXED_BYTES + CRC_BYTES {
        return Err(IdentityError::corrupt(
            "identity metadata range is truncated",
        ));
    }
    if bytes.len() > MAX_METADATA_BYTES {
        return Err(IdentityError::corrupt(
            "identity metadata range exceeds maximum bounded size",
        ));
    }
    if bytes[0..4] != META_MAGIC {
        return Err(IdentityError::corrupt("identity metadata magic mismatch"));
    }
    let version = u32_le(bytes, 4)?;
    if version != FORMAT_VERSION {
        return Err(IdentityError::corrupt(format!(
            "unsupported identity format version {version}"
        )));
    }
    let col_len = usize::try_from(u32_le(bytes, 43)?)
        .map_err(|_| IdentityError::corrupt("column name length overflows"))?;
    let child_len = usize::try_from(u32_le(bytes, 51)?)
        .map_err(|_| IdentityError::corrupt("child name length overflows"))?;
    let expected_len = META_FIXED_BYTES
        .checked_add(col_len)
        .and_then(|n| n.checked_add(child_len))
        .and_then(|n| n.checked_add(CRC_BYTES))
        .ok_or_else(|| IdentityError::corrupt("identity metadata length overflows"))?;
    if bytes.len() != expected_len {
        return Err(IdentityError::corrupt(
            "identity metadata byte length mismatch",
        ));
    }

    work.record(|probe| &mut probe.bytes_touched, bytes.len());
    let crc_offset = bytes.len() - CRC_BYTES;
    let stored_crc = u32_le(bytes, crc_offset)?;
    let computed_crc = crc32c::crc32c(&bytes[..crc_offset]);
    if stored_crc != computed_crc {
        return Err(IdentityError::corrupt("identity metadata CRC32C mismatch"));
    }

    let row_count = u32_le(bytes, 8)?;
    let distinct_keys = u32_le(bytes, 12)?;
    let total_entries = u32_le(bytes, 16)?;
    let key_dir_bytes = usize::try_from(u32_le(bytes, 20)?)
        .map_err(|_| IdentityError::corrupt("key_dir_bytes overflows usize"))?;
    let row_ids_bytes = usize::try_from(u32_le(bytes, 24)?)
        .map_err(|_| IdentityError::corrupt("row_ids_bytes overflows usize"))?;
    let row_ids_crc32c = u32_le(bytes, 28)?;
    let flags = bytes[32];
    if flags & !FLAG_BLOOM_PRESENT != 0 {
        return Err(IdentityError::corrupt("unknown identity metadata flags"));
    }
    let bloom_present = (flags & FLAG_BLOOM_PRESENT) != 0;
    let shape_tag = bytes[33];
    let fixed_width = u32_le(bytes, 34)?;
    let key_shape = match (shape_tag, fixed_width) {
        (0, w) if w > 0 => KeyShape::FixedBinary(w),
        (1, 0) => KeyShape::Utf8,
        _ => {
            return Err(IdentityError::corrupt(
                "invalid key shape descriptor in identity metadata",
            ));
        }
    };
    let extraction_tag = bytes[38];
    let effective_raw = i32_le(bytes, 39)?;
    if effective_raw < 0 {
        return Err(IdentityError::corrupt(
            "negative field id in identity metadata",
        ));
    }
    let effective_field_id = (effective_raw > 0).then_some(effective_raw);
    let child_raw = i32_le(bytes, 47)?;
    if child_raw < 0 {
        return Err(IdentityError::corrupt(
            "negative child field id in identity metadata",
        ));
    }
    let child_field_id = (child_raw > 0).then_some(child_raw);

    let col_start = META_FIXED_BYTES;
    let col_end = col_start + col_len;
    let column_name = std::str::from_utf8(&bytes[col_start..col_end])
        .map_err(|_| IdentityError::corrupt("column name is not valid UTF-8"))?;
    if column_name.is_empty() {
        return Err(IdentityError::corrupt(
            "empty column name in identity metadata",
        ));
    }

    let child_name = std::str::from_utf8(&bytes[col_end..col_end + child_len])
        .map_err(|_| IdentityError::corrupt("child field name is not valid UTF-8"))?;
    let extraction = match extraction_tag {
        0 if child_len == 0 && child_field_id.is_none() => ExtractionRef::Scalar,
        1 if !child_name.is_empty() => ExtractionRef::RepeatedStructField {
            field_name: child_name,
            field_id: child_field_id,
        },
        _ => {
            return Err(IdentityError::corrupt(
                "invalid extraction mode in identity metadata",
            ));
        }
    };

    if distinct_keys > total_entries || (distinct_keys == 0 && (total_entries > 0 || bloom_present))
    {
        return Err(IdentityError::corrupt(
            "inconsistent key/entry/bloom counts in identity metadata",
        ));
    }

    Ok(ParsedMetadata {
        row_count,
        distinct_keys,
        total_entries,
        key_dir_bytes,
        row_ids_bytes,
        row_ids_crc32c,
        bloom_present,
        key_shape,
        effective_field_id,
        column_name,
        extraction,
    })
}

/// Validates fixed range headers and enclosing byte bounds in strict O(1) time
/// without scanning directory pages, row coordinates, or Bloom bitset pages.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when any required range is truncated,
/// oversized, carries a bad magic or header CRC32C, or mismatches `meta`.
pub(super) fn validate_range_headers<'a>(
    meta: &ParsedMetadata<'_>,
    ranges: DetachedIdentityRanges<'a>,
    work: &mut IdentityWork,
) -> Result<Option<BorrowedBloom<'a>>, IdentityError> {
    if ranges.key_directory.len() != meta.key_dir_bytes {
        return Err(IdentityError::corrupt(
            "key directory length does not match metadata",
        ));
    }
    if ranges.key_directory.len() < DIR_HEADER_BYTES || ranges.key_directory[0..4] != DIR_MAGIC {
        return Err(IdentityError::corrupt("key directory header is invalid"));
    }
    work.record(|probe| &mut probe.bytes_touched, DIR_HEADER_BYTES);
    if u32_le(ranges.key_directory, 16)? != crc32c::crc32c(&ranges.key_directory[0..16]) {
        return Err(IdentityError::corrupt(
            "key directory header CRC32C mismatch",
        ));
    }
    if u32_le(ranges.key_directory, 4)? != meta.distinct_keys {
        return Err(IdentityError::corrupt(
            "key directory distinct key count mismatch",
        ));
    }
    let page_keys = usize::try_from(u32_le(ranges.key_directory, 8)?)
        .map_err(|_| IdentityError::corrupt("key directory page_keys overflows usize"))?;
    let page_count = usize::try_from(u32_le(ranges.key_directory, 12)?)
        .map_err(|_| IdentityError::corrupt("key directory page_count overflows usize"))?;
    let keys_count = usize::try_from(meta.distinct_keys)
        .map_err(|_| IdentityError::corrupt("distinct_keys overflows usize"))?;
    if page_keys != DIR_PAGE_KEYS || page_count != keys_count.div_ceil(DIR_PAGE_KEYS) {
        return Err(IdentityError::corrupt(
            "key directory page geometry mismatch",
        ));
    }

    let pages_base = DIR_HEADER_BYTES
        .checked_add(
            page_count
                .checked_mul(4)
                .ok_or_else(|| IdentityError::corrupt("key directory page table overflows"))?,
        )
        .ok_or_else(|| IdentityError::corrupt("key directory header overflows"))?;
    let page_overhead = page_count
        .checked_mul(8)
        .ok_or_else(|| IdentityError::corrupt("key directory page overhead overflows"))?;
    let offset_crcs_bytes = page_count
        .div_ceil(DIR_OFFSET_PAGE_SLOTS)
        .checked_mul(CRC_BYTES)
        .ok_or_else(|| IdentityError::corrupt("key directory offset crcs overflow"))?;
    let min_dir_bytes = match meta.key_shape {
        KeyShape::FixedBinary(width) => {
            let w = usize::try_from(width)
                .map_err(|_| IdentityError::corrupt("fixed width overflows usize"))?;
            let exact = pages_base
                .checked_add(page_overhead)
                .and_then(|n| n.checked_add(keys_count.checked_mul(8 + w)?))
                .and_then(|n| n.checked_add(offset_crcs_bytes))
                .ok_or_else(|| IdentityError::corrupt("key directory size overflows"))?;
            if ranges.key_directory.len() != exact {
                return Err(IdentityError::corrupt(
                    "fixed-width key directory length mismatch",
                ));
            }
            exact
        }
        KeyShape::Utf8 => pages_base
            .checked_add(page_overhead)
            .and_then(|n| n.checked_add(keys_count.checked_mul(12)?))
            .and_then(|n| n.checked_add(offset_crcs_bytes))
            .ok_or_else(|| IdentityError::corrupt("key directory size overflows"))?,
    };
    if ranges.key_directory.len() < min_dir_bytes {
        return Err(IdentityError::corrupt("key directory is truncated"));
    }

    let entries = usize::try_from(meta.total_entries)
        .map_err(|_| IdentityError::corrupt("total_entries overflows usize"))?;
    let expected_row_ids = ROW_IDS_HEADER_BYTES
        .checked_add(
            entries
                .checked_mul(4)
                .ok_or_else(|| IdentityError::corrupt("row_ids size overflows"))?,
        )
        .ok_or_else(|| IdentityError::corrupt("row_ids size overflows"))?;
    if meta.row_ids_bytes != expected_row_ids || ranges.row_ids.len() != expected_row_ids {
        return Err(IdentityError::corrupt(
            "row_ids length does not match metadata",
        ));
    }
    work.record(|probe| &mut probe.bytes_touched, ROW_IDS_HEADER_BYTES);
    if ranges.row_ids[0..4] != ROW_IDS_MAGIC
        || u32_le(ranges.row_ids, 4)? != meta.total_entries
        || u32_le(ranges.row_ids, 8)? != meta.row_ids_crc32c
    {
        return Err(IdentityError::corrupt("row_ids header is invalid"));
    }

    match (meta.bloom_present, ranges.bloom) {
        (true, None) => Err(IdentityError::corrupt(
            "metadata declares Bloom range but none was provided",
        )),
        (false, Some(_)) => Err(IdentityError::corrupt(
            "unexpected Bloom range provided when metadata omits Bloom",
        )),
        (true, Some(bloom)) => {
            work.record(|probe| &mut probe.bytes_touched, BLOOM_HEADER_BYTES);
            Ok(Some(validate_bloom_header(bloom)?))
        }
        (false, None) => Ok(None),
    }
}

/// Validates ONLY the fixed 16-byte Bloom header and enclosing byte length in
/// O(1) time without touching bitset pages or allocating.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if the Bloom header, CRC32C, algorithm,
/// or enclosing byte length is invalid.
fn validate_bloom_header(bytes: &[u8]) -> Result<BorrowedBloom<'_>, IdentityError> {
    if bytes.len() < BLOOM_HEADER_BYTES || bytes[0..4] != BLOOM_MAGIC {
        return Err(IdentityError::corrupt("Bloom range header is invalid"));
    }
    if u32_le(bytes, 12)? != crc32c::crc32c(&bytes[0..12]) {
        return Err(IdentityError::corrupt("Bloom header CRC32C mismatch"));
    }
    let algorithm = u32_le(bytes, 4)?;
    if algorithm != ALGORITHM_V1 {
        return Err(IdentityError::corrupt(format!(
            "unsupported Bloom algorithm {algorithm}"
        )));
    }
    let bitset_len = usize::try_from(u32_le(bytes, 8)?)
        .map_err(|_| IdentityError::corrupt("Bloom bitset length overflows"))?;
    let (blocks_per_page, page_count, page_stride) = bloom_page_geometry(bitset_len)?;
    let expected_len = BLOOM_HEADER_BYTES
        .checked_add(
            page_count
                .checked_mul(page_stride)
                .ok_or_else(|| IdentityError::corrupt("Bloom byte length overflows"))?,
        )
        .ok_or_else(|| IdentityError::corrupt("Bloom byte length overflows"))?;
    if bytes.len() != expected_len {
        return Err(IdentityError::corrupt("Bloom range length is invalid"));
    }
    Ok(BorrowedBloom {
        pages: &bytes[BLOOM_HEADER_BYTES..],
        num_blocks: bitset_len / SBBF_BLOCK_BYTES,
        blocks_per_page,
        page_stride,
    })
}

/// Matched key coordinate range and its directory-bound CRC32C checksum.
#[derive(Clone, Debug)]
pub(super) struct KeyRowSlice {
    /// Entry index range inside `row_ids`.
    pub(super) entry_range: Range<usize>,
    /// CRC32C of that exact slice recorded inside the CRC-protected directory.
    pub(super) expected_crc: u32,
}

/// Borrowed view of one lazily validated key directory page.
#[derive(Clone, Copy, Debug)]
pub(super) struct DirPageView<'a> {
    /// Page body bytes (everything before the trailing 4-byte page CRC32C).
    body: &'a [u8],
    /// Number of distinct keys in this page (`1..=DIR_PAGE_KEYS`).
    key_count: usize,
    /// Bound key shape.
    key_shape: KeyShape,
}

impl<'a> DirPageView<'a> {
    /// Reads `row_start_base` for local key `0` on this page.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] when the page header is truncated.
    fn row_start_base(self) -> Result<u32, IdentityError> {
        u32_le(self.body, 0)
    }

    /// Reads the `row_end` offset for local key `local_idx` on this page.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] when the offset is out of bounds.
    fn row_end(self, local_idx: usize) -> Result<u32, IdentityError> {
        u32_le(self.body, 4 + local_idx * 4)
    }

    /// Reads the per-key `row_ids` CRC32C for local key `local_idx` on this page.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] when the CRC slot is out of bounds.
    fn row_crc(self, local_idx: usize) -> Result<u32, IdentityError> {
        let crcs_base = 4 + self.key_count * 4;
        u32_le(self.body, crcs_base + local_idx * 4)
    }

    /// Reads key bytes at `local_idx`, validating offsets and metering UTF-8
    /// validation cumulatively against `work`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] when offsets or UTF-8 bytes are invalid,
    /// and propagates interruptions observed during UTF-8 metering.
    pub(super) fn key_at(
        self,
        local_idx: usize,
        work: &mut IdentityWork,
    ) -> Result<&'a [u8], IdentityError> {
        let payload_base = 4 + self.key_count * 8;
        match self.key_shape {
            KeyShape::FixedBinary(width) => {
                let w = usize::try_from(width)
                    .map_err(|_| IdentityError::corrupt("fixed binary width overflows"))?;
                let start = payload_base + local_idx * w;
                let end = start + w;
                self.body
                    .get(start..end)
                    .ok_or_else(|| IdentityError::corrupt("fixed-width page key out of bounds"))
            }
            KeyShape::Utf8 => {
                let key_ends_base = payload_base;
                let arena_base = key_ends_base + self.key_count * 4;
                let start = if local_idx == 0 {
                    0usize
                } else {
                    usize::try_from(u32_le(self.body, key_ends_base + (local_idx - 1) * 4)?)
                        .map_err(|_| IdentityError::corrupt("UTF-8 page key start overflows"))?
                };
                let end = usize::try_from(u32_le(self.body, key_ends_base + local_idx * 4)?)
                    .map_err(|_| IdentityError::corrupt("UTF-8 page key end overflows"))?;
                if start > end {
                    return Err(IdentityError::corrupt(
                        "UTF-8 page key offsets are not monotonic",
                    ));
                }
                let slice = self
                    .body
                    .get(arena_base + start..arena_base + end)
                    .ok_or_else(|| IdentityError::corrupt("UTF-8 page key out of bounds"))?;
                work.validate_utf8_chunked(slice, true)?;
                Ok(slice)
            }
        }
    }

    /// Extracts the validated [`KeyRowSlice`] for `local_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] if entry bounds exceed `total_entries`
    /// or `start >= end`.
    fn row_slice(self, local_idx: usize, total_entries: u32) -> Result<KeyRowSlice, IdentityError> {
        let start_u32 = if local_idx == 0 {
            self.row_start_base()?
        } else {
            self.row_end(local_idx - 1)?
        };
        let end_u32 = self.row_end(local_idx)?;
        let expected_crc = self.row_crc(local_idx)?;
        let start = usize::try_from(start_u32)
            .map_err(|_| IdentityError::corrupt("row_ids start offset overflows"))?;
        let end = usize::try_from(end_u32)
            .map_err(|_| IdentityError::corrupt("row_ids end offset overflows"))?;
        let max_entries = usize::try_from(total_entries)
            .map_err(|_| IdentityError::corrupt("total_entries overflows"))?;
        if start >= end || end > max_entries {
            return Err(IdentityError::corrupt(
                "key directory row_ids range is out of order or bounds",
            ));
        }
        Ok(KeyRowSlice {
            entry_range: start..end,
            expected_crc,
        })
    }
}

/// Lazily slices and CRC32C-validates one key directory page (`page_idx`).
///
/// Binds `DIR_PAGE_DOMAIN`, `page_idx`, and the page's expected key count into
/// the page's CRC32C so page swaps, cross-section substitutions, and page-offset
/// corruption fail deterministically on first access.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if page offsets, bounds, key layout, or
/// page CRC32C fail validation.
pub(super) fn open_dir_page<'a>(
    key_directory: &'a [u8],
    key_shape: KeyShape,
    keys_count: usize,
    page_count: usize,
    page_idx: usize,
    work: &mut IdentityWork,
) -> Result<DirPageView<'a>, IdentityError> {
    let pages_base = DIR_HEADER_BYTES + page_count * 4;
    let offset_crcs_len = page_count.div_ceil(DIR_OFFSET_PAGE_SLOTS) * CRC_BYTES;
    let offset_crcs_base = key_directory
        .len()
        .checked_sub(offset_crcs_len)
        .ok_or_else(|| IdentityError::corrupt("key directory offset crcs truncated"))?;

    let verify_offset_page = |off_page_idx: usize| -> Result<(), IdentityError> {
        let computed = dir_offset_page_crc(key_directory, page_count, off_page_idx)?;
        let stored = u32_le(key_directory, offset_crcs_base + off_page_idx * 4)?;
        if computed != stored {
            return Err(IdentityError::corrupt(format!(
                "key directory offset page {off_page_idx} CRC32C mismatch"
            )));
        }
        Ok(())
    };
    let end_off_page = page_idx / DIR_OFFSET_PAGE_SLOTS;
    verify_offset_page(end_off_page)?;
    if page_idx > 0 {
        let start_off_page = (page_idx - 1) / DIR_OFFSET_PAGE_SLOTS;
        if start_off_page != end_off_page {
            verify_offset_page(start_off_page)?;
        }
    }

    let rel_start = if page_idx == 0 {
        0usize
    } else {
        usize::try_from(u32_le(
            key_directory,
            DIR_HEADER_BYTES + (page_idx - 1) * 4,
        )?)
        .map_err(|_| IdentityError::corrupt("key directory page start overflows"))?
    };
    let rel_end = usize::try_from(u32_le(key_directory, DIR_HEADER_BYTES + page_idx * 4)?)
        .map_err(|_| IdentityError::corrupt("key directory page end overflows"))?;
    if rel_start >= rel_end || pages_base + rel_end > offset_crcs_base {
        return Err(IdentityError::corrupt(
            "key directory page offsets are not monotonic",
        ));
    }
    let page_slice = key_directory
        .get(pages_base + rel_start..pages_base + rel_end)
        .ok_or_else(|| IdentityError::corrupt("key directory page slice out of bounds"))?;

    let expected_k = if page_idx + 1 < page_count {
        DIR_PAGE_KEYS
    } else {
        keys_count - page_idx * DIR_PAGE_KEYS
    };
    if expected_k == 0 || page_slice.len() < 8 + expected_k * 8 {
        return Err(IdentityError::corrupt("key directory page is truncated"));
    }
    match key_shape {
        KeyShape::FixedBinary(width) => {
            let w = usize::try_from(width)
                .map_err(|_| IdentityError::corrupt("fixed binary width overflows"))?;
            let exact = 8 + expected_k * (8 + w);
            if page_slice.len() != exact {
                return Err(IdentityError::corrupt(
                    "fixed-width key directory page length mismatch",
                ));
            }
        }
        KeyShape::Utf8 => {
            if page_slice.len() < 8 + expected_k * 12 {
                return Err(IdentityError::corrupt(
                    "UTF-8 key directory page is truncated",
                ));
            }
        }
    }

    let body_len = page_slice.len() - CRC_BYTES;
    let body = &page_slice[..body_len];
    let stored_crc = u32_le(page_slice, body_len)?;

    work.record(|probe| &mut probe.directory_pages_read, 1);
    work.record(|probe| &mut probe.bytes_touched, page_slice.len());

    let crc_prefix = compute_dir_page_crc_prefix(page_idx, expected_k)?;
    let expected_crc = work.hash_crc32c_chunked(crc_prefix, body)?;
    if stored_crc != expected_crc {
        return Err(IdentityError::corrupt("key directory page CRC32C mismatch"));
    }

    let page = DirPageView {
        body,
        key_count: expected_k,
        key_shape,
    };
    if page_idx == 0 && page.row_start_base()? != 0 {
        return Err(IdentityError::corrupt(
            "first key directory page has non-zero row_start_base",
        ));
    }
    Ok(page)
}

/// Looks up `target` inside paged `key_directory`, validating only the `O(log P)`
/// pages visited during two-level binary search.
///
/// Records each full key comparison in `work` and checks interruption at
/// [`WorkUnit::Keys`] boundaries.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when page headers, CRCs, offsets, or
/// UTF-8 key bytes fail validation, and interruptions observed during binary
/// search.
pub(super) fn find_key_row_range(
    key_directory: &[u8],
    key_shape: KeyShape,
    distinct_keys: u32,
    total_entries: u32,
    target: &[u8],
    work: &mut IdentityWork,
) -> Result<Option<KeyRowSlice>, IdentityError> {
    let keys_count = usize::try_from(distinct_keys)
        .map_err(|_| IdentityError::corrupt("distinct_keys overflows usize"))?;
    if keys_count == 0 {
        return Ok(None);
    }

    let page_count = keys_count.div_ceil(DIR_PAGE_KEYS);
    let mut low_p = 0usize;
    let mut high_p = page_count;
    let mut candidate_page: Option<DirPageView<'_>> = None;

    while low_p < high_p {
        let mid_p = low_p + (high_p - low_p) / 2;
        let page = open_dir_page(
            key_directory,
            key_shape,
            keys_count,
            page_count,
            mid_p,
            work,
        )?;
        let first_key = page.key_at(0, work)?;
        work.record(|probe| &mut probe.full_key_comparisons, 1);
        work.advance(WorkUnit::Keys, 1)?;
        match first_key.cmp(target) {
            std::cmp::Ordering::Equal => {
                return Ok(Some(page.row_slice(0, total_entries)?));
            }
            std::cmp::Ordering::Less => {
                candidate_page = Some(page);
                low_p = mid_p + 1;
            }
            std::cmp::Ordering::Greater => {
                high_p = mid_p;
            }
        }
    }

    let Some(page) = candidate_page else {
        return Ok(None);
    };

    let mut low = 1usize;
    let mut high = page.key_count;
    while low < high {
        let mid = low + (high - low) / 2;
        let candidate = page.key_at(mid, work)?;
        work.record(|probe| &mut probe.full_key_comparisons, 1);
        work.advance(WorkUnit::Keys, 1)?;
        match candidate.cmp(target) {
            std::cmp::Ordering::Less => low = mid + 1,
            std::cmp::Ordering::Greater => high = mid,
            std::cmp::Ordering::Equal => {
                return Ok(Some(page.row_slice(mid, total_entries)?));
            }
        }
    }
    Ok(None)
}

/// Verifies the directory-bound coordinate payload CRC32C lazily on access and
/// decodes every row coordinate once in bounded [`WorkUnit::Rows`] chunks.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] on CRC32C mismatch, out-of-range, or
/// non-ascending row coordinates, or [`IdentityError::Resource`] /
/// [`IdentityError::Cancelled`] / [`IdentityError::Deadline`] on admission or
/// interruption failures.
pub(super) fn decode_row_range_into(
    row_ids: &[u8],
    key_slice: KeyRowSlice,
    row_count: u32,
    is_visible: impl Fn(usize) -> bool,
    out: &mut Charged<u32>,
    work: &mut IdentityWork,
) -> Result<(), IdentityError> {
    let byte_start = ROW_IDS_HEADER_BYTES + key_slice.entry_range.start * 4;
    let byte_end = ROW_IDS_HEADER_BYTES + key_slice.entry_range.end * 4;
    let slice = row_ids
        .get(byte_start..byte_end)
        .ok_or_else(|| IdentityError::corrupt("row_ids entry slice out of bounds"))?;
    work.record(|probe| &mut probe.bytes_touched, slice.len());
    let actual_crc = work.hash_crc32c_chunked(0, slice)?;
    if actual_crc != key_slice.expected_crc {
        return Err(IdentityError::corrupt(
            "row_ids coordinate slice CRC32C mismatch",
        ));
    }

    let count = key_slice.entry_range.len();
    let mut idx = 0usize;
    let mut prev: Option<u32> = None;

    while idx < count {
        let take = (count - idx).min(work.room(WorkUnit::Rows));
        for step in 0..take {
            let row = u32_le(slice, (idx + step) * 4)?;
            #[cfg(test)]
            super::work::record_raw_coordinate_read();
            if row >= row_count || prev.is_some_and(|before| row <= before) {
                return Err(IdentityError::corrupt(format!(
                    "row coordinate {row} is out of range {row_count} or not strictly ascending"
                )));
            }
            prev = Some(row);
            let row_usize = usize::try_from(row)
                .map_err(|_| IdentityError::corrupt("row coordinate overflows usize"))?;
            if is_visible(row_usize) {
                out.push(row, work)?;
            }
        }
        idx += take;
        work.advance(WorkUnit::Rows, take)?;
    }

    Ok(())
}

/// Reads a little-endian `u32` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if `offset..offset + 4` is out of bounds.
fn u32_le(bytes: &[u8], offset: usize) -> Result<u32, IdentityError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| IdentityError::corrupt("truncated u32 in identity range"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a little-endian `i32` at `offset` in `bytes`.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if `offset..offset + 4` is out of bounds.
fn i32_le(bytes: &[u8], offset: usize) -> Result<i32, IdentityError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| IdentityError::corrupt("truncated i32 in identity range"))?;
    Ok(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Inserts `key` into an existing paged Bloom range and updates only its target
/// page's CRC32C so tests can exercise a real Bloom false-positive without
/// modifying `key_directory` or touching unrelated Bloom pages.
///
/// # Panics
///
/// Panics when `bloom` is malformed or writing the updated block fails.
#[cfg(test)]
pub(super) fn inject_bloom_false_positive_for_test(bloom: &mut [u8], key: &[u8]) {
    let borrowed = validate_bloom_header(bloom).expect("valid Bloom range");
    let hash = sbbf_hash_value(&BloomValue::Bytes(key));
    let block_idx = sbbf_block_index(borrowed.num_blocks, hash);
    let page_idx = block_idx / borrowed.blocks_per_page;
    let in_page_block = block_idx % borrowed.blocks_per_page;
    let page_stride = borrowed.page_stride;
    let payload_len = page_stride - CRC_BYTES;

    let page_abs_start = BLOOM_HEADER_BYTES + page_idx * page_stride;
    let page_slice = &mut bloom[page_abs_start..page_abs_start + page_stride];
    let stored_crc = u32_le(page_slice, payload_len).expect("page crc");
    assert_eq!(
        stored_crc,
        compute_bloom_page_crc(page_idx, &page_slice[..payload_len]).expect("compute page crc")
    );

    let block_off = in_page_block * SBBF_BLOCK_BYTES;
    let mut single_block = Sbbf::new(&page_slice[block_off..block_off + SBBF_BLOCK_BYTES]);
    BloomValue::Bytes(key).with_bytes(|bytes| single_block.insert(bytes));
    let mut updated = Vec::with_capacity(SBBF_BLOCK_BYTES);
    single_block
        .write_bitset(&mut updated)
        .expect("write updated block");
    assert_eq!(updated.len(), SBBF_BLOCK_BYTES);
    page_slice[block_off..block_off + SBBF_BLOCK_BYTES].copy_from_slice(&updated);

    let new_crc =
        compute_bloom_page_crc(page_idx, &page_slice[..payload_len]).expect("recompute page crc");
    page_slice[payload_len..].copy_from_slice(&new_crc.to_le_bytes());
}
