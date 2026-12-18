//! Detached immutable byte format for file-local exact identifier indexes.
//!
//! Each encoded index produces separately addressable byte ranges:
//! - `metadata`: validated header, effective binding identity, row count,
//!   range sizes, and `row_ids` CRC32C protected by CRC32C.
//! - `bloom`: optional split-block Bloom filter (`vortex::bloom` / `Sbbf`) for
//!   possible-file pruning, protected by CRC32C.
//! - `key_directory`: sorted distinct non-null keys, cumulative row-list
//!   offsets, and per-key coordinate-slice CRC32C checksums, protected by
//!   CRC32C.
//! - `row_ids`: contiguous little-endian `u32` file-local row coordinates per
//!   key, sliced by exact `(start..end)` range on lookup and verified against
//!   both the directory-bound per-key CRC32C and `row_count`/strict-order
//!   invariants before returning any rows.
//!
//! Every proportional scratch and output buffer is admitted through [`Charged`]
//! on [`IdentityWork`] before allocation.

use std::io::Write;
use std::ops::Range;

use parquet::bloom_filter::{BITSET_MAX_LENGTH, BITSET_MIN_LENGTH, Sbbf};

use super::binding::{ExtractionMode, IdentityBinding, KeyShape};
use super::error::{IdentityError, coordinate};
use super::work::{Charged, IdentityCharge, IdentityWork, WorkUnit};
use crate::parquet::writer_properties::BLOOM_FPP;
use crate::vortex::bloom::{ALGORITHM_V1, BloomValue, filter_bytes};
use crate::vortex::text::ChargeKind;

/// Magic bytes identifying the metadata range (`WYID`).
const META_MAGIC: [u8; 4] = *b"WYID";
/// Current format version.
const FORMAT_VERSION: u32 = 1;
/// Fixed prefix bytes before variable column/child names in metadata.
const META_FIXED_BYTES: usize = 55;
/// Trailing CRC32C byte length in checksummed ranges.
const CRC_BYTES: usize = 4;

/// Magic bytes identifying the optional Bloom pruning range (`WIBL`).
const BLOOM_MAGIC: [u8; 4] = *b"WIBL";
/// Header bytes of the Bloom pruning range (`magic + algorithm + bitset_len + crc32c`).
const BLOOM_HEADER_BYTES: usize = 16;

/// Magic bytes identifying the sorted key directory range (`WIKD`).
const DIR_MAGIC: [u8; 4] = *b"WIKD";
/// Header bytes of the key directory range (`magic + distinct_keys + crc32c`).
const DIR_HEADER_BYTES: usize = 12;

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
    let (row_ids, row_ids_crc32c) = encode_row_ids(header.total_entries, sorted_entries, work)?;
    let key_directory = encode_key_directory(
        header.binding.key_shape(),
        header.distinct_keys,
        header.total_key_bytes,
        sorted_entries,
        key_arena,
        &row_ids,
        work,
    )?;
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

/// Encodes the `row_ids` range (`magic + total_entries + payload_crc32c + [u32; total_entries]`)
/// and returns `(encoded_bytes, payload_crc32c)`.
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
) -> Result<(Charged<u8>, u32), IdentityError> {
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
    for &(_, row) in sorted_entries {
        buf.extend_from_slice(&row.to_le_bytes(), work)?;
    }
    let payload_crc = crc32c::crc32c(&buf[ROW_IDS_HEADER_BYTES..]);
    buf[8..12].copy_from_slice(&payload_crc.to_le_bytes());
    Ok((buf, payload_crc))
}

/// Encodes the `key_directory` range with per-key coordinate CRCs and overall
/// CRC32C protection using only admitted [`Charged`] scratch and output buffers.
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
) -> Result<Charged<u8>, IdentityError> {
    let keys_count = usize::try_from(distinct_keys)
        .map_err(|_| IdentityError::invalid("distinct key count overflows usize"))?;
    // Each distinct key stores `row_end: u32` and `row_crc: u32` (8 bytes).
    let body_bytes = match key_shape {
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
        .checked_add(body_bytes)
        .ok_or_else(|| IdentityError::invalid("key directory size overflows"))?;

    let mut row_ends: Charged<u32> = Charged::with_capacity(keys_count, work, ChargeKind::Scratch)?;
    let mut row_crcs: Charged<u32> = Charged::with_capacity(keys_count, work, ChargeKind::Scratch)?;
    let mut key_spans: Charged<Range<usize>> =
        Charged::with_capacity(keys_count, work, ChargeKind::Scratch)?;

    if keys_count > 0 {
        let mut idx = 0usize;
        while idx < sorted_entries.len() {
            let span = sorted_entries[idx].0.clone();
            let key = &key_arena[span.clone()];
            let mut next = idx + 1;
            while next < sorted_entries.len() && &key_arena[sorted_entries[next].0.clone()] == key {
                next += 1;
            }
            let slice_start = ROW_IDS_HEADER_BYTES + idx * 4;
            let slice_end = ROW_IDS_HEADER_BYTES + next * 4;
            let row_crc = crc32c::crc32c(&row_ids[slice_start..slice_end]);
            row_ends.push(coordinate(next, "row_ids entries")?, work)?;
            row_crcs.push(row_crc, work)?;
            key_spans.push(span, work)?;
            idx = next;
        }
    }

    let mut buf = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    buf.extend_from_slice(&DIR_MAGIC, work)?;
    buf.extend_from_slice(&distinct_keys.to_le_bytes(), work)?;
    buf.extend_from_slice(&0_u32.to_le_bytes(), work)?;

    for end in row_ends.iter() {
        buf.extend_from_slice(&end.to_le_bytes(), work)?;
    }
    for crc in row_crcs.iter() {
        buf.extend_from_slice(&crc.to_le_bytes(), work)?;
    }

    match key_shape {
        KeyShape::FixedBinary(_) => {
            for span in key_spans.iter() {
                buf.extend_from_slice(&key_arena[span.clone()], work)?;
            }
        }
        KeyShape::Utf8 => {
            let mut key_offset = 0usize;
            for span in key_spans.iter() {
                key_offset = key_offset
                    .checked_add(span.len())
                    .ok_or_else(|| IdentityError::invalid("UTF-8 key arena overflows"))?;
                let end = coordinate(key_offset, "UTF-8 key arena")?;
                buf.extend_from_slice(&end.to_le_bytes(), work)?;
            }
            for span in key_spans.iter() {
                buf.extend_from_slice(&key_arena[span.clone()], work)?;
            }
        }
    }

    drop((row_ends, row_crcs, key_spans));
    let crc = compute_directory_crc(&buf);
    buf[8..12].copy_from_slice(&crc.to_le_bytes());
    Ok(buf)
}

/// Computes CRC32C over the key directory header (`[0..8]`) and body (`[12..]`).
fn compute_directory_crc(bytes: &[u8]) -> u32 {
    let crc = crc32c::crc32c(&bytes[0..8]);
    crc32c::crc32c_append(crc, &bytes[12..])
}

/// [`std::io::Write`] adapter streaming Bloom bitset bytes straight into an
/// admitted [`Charged<u8>`] buffer without intermediate `Vec` allocation.
struct ChargedBitsetWriter<'a, 'w> {
    /// Target admitted output buffer.
    buf: &'a mut Charged<u8>,
    /// Work context tracking capacity and interruptions.
    work: &'a mut IdentityWork,
    /// Preserved error from `extend_from_slice`.
    error: Option<IdentityError>,
    /// Lifetime anchor.
    _marker: std::marker::PhantomData<&'w ()>,
}

impl Write for ChargedBitsetWriter<'_, '_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if let Err(err) = self.buf.extend_from_slice(data, self.work) {
            let msg = err.to_string();
            self.error = Some(err);
            return Err(std::io::Error::other(msg));
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Encodes the optional `vortex::bloom` (`Sbbf`) pruning range with admitted
/// scratch covering the filter's internal `Vec<Block>`.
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
        idx += 1;
        while idx < sorted_entries.len() && &key_arena[sorted_entries[idx].0.clone()] == key {
            idx += 1;
        }
    }
    filter.fold_to_target_fpp(BLOOM_FPP);

    let total_bytes = BLOOM_HEADER_BYTES
        .checked_add(num_bytes)
        .ok_or_else(|| IdentityError::invalid("Bloom range size overflows"))?;
    let mut buf = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    buf.extend_from_slice(&BLOOM_MAGIC, work)?;
    buf.extend_from_slice(&ALGORITHM_V1.to_le_bytes(), work)?;
    buf.extend_from_slice(&0_u32.to_le_bytes(), work)?;
    buf.extend_from_slice(&0_u32.to_le_bytes(), work)?;

    let mut writer = ChargedBitsetWriter {
        buf: &mut buf,
        work,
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

    let bitset_len = coordinate(buf.len() - BLOOM_HEADER_BYTES, "Bloom bitset")?;
    buf[8..12].copy_from_slice(&bitset_len.to_le_bytes());
    let crc = compute_bloom_crc(&buf);
    buf[12..16].copy_from_slice(&crc.to_le_bytes());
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

/// Computes CRC32C over the Bloom range header (`[0..12]`) and bitset (`[16..]`).
fn compute_bloom_crc(bytes: &[u8]) -> u32 {
    let crc = crc32c::crc32c(&bytes[0..12]);
    crc32c::crc32c_append(crc, &bytes[16..])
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

/// Validates and parses the `metadata` range without allocating.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when the header, CRC32C, lengths, or
/// encoded descriptors fail validation.
pub(super) fn parse_metadata(bytes: &[u8]) -> Result<ParsedMetadata<'_>, IdentityError> {
    if bytes.len() < META_FIXED_BYTES + CRC_BYTES {
        return Err(IdentityError::corrupt(
            "identity metadata range is truncated",
        ));
    }
    let crc_offset = bytes.len() - CRC_BYTES;
    let stored_crc = u32_le(bytes, crc_offset)?;
    let computed_crc = crc32c::crc32c(&bytes[..crc_offset]);
    if stored_crc != computed_crc {
        return Err(IdentityError::corrupt("identity metadata CRC32C mismatch"));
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
    let col_len = usize::try_from(u32_le(bytes, 43)?)
        .map_err(|_| IdentityError::corrupt("column name length overflows"))?;
    let child_raw = i32_le(bytes, 47)?;
    if child_raw < 0 {
        return Err(IdentityError::corrupt(
            "negative child field id in identity metadata",
        ));
    }
    let child_field_id = (child_raw > 0).then_some(child_raw);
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

/// Validates required range headers and lengths against `meta` at reopen time.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when any required range is truncated,
/// oversized, carries a bad magic or CRC32C, or mismatches `meta`.
pub(super) fn validate_range_headers(
    meta: &ParsedMetadata<'_>,
    ranges: DetachedIdentityRanges<'_>,
) -> Result<(), IdentityError> {
    if ranges.key_directory.len() != meta.key_dir_bytes {
        return Err(IdentityError::corrupt(
            "key directory length does not match metadata",
        ));
    }
    if ranges.key_directory.len() < DIR_HEADER_BYTES || ranges.key_directory[0..4] != DIR_MAGIC {
        return Err(IdentityError::corrupt("key directory header is invalid"));
    }
    if u32_le(ranges.key_directory, 4)? != meta.distinct_keys {
        return Err(IdentityError::corrupt(
            "key directory distinct key count mismatch",
        ));
    }
    let dir_crc = u32_le(ranges.key_directory, 8)?;
    if dir_crc != compute_directory_crc(ranges.key_directory) {
        return Err(IdentityError::corrupt("key directory CRC32C mismatch"));
    }

    let keys_count = usize::try_from(meta.distinct_keys)
        .map_err(|_| IdentityError::corrupt("distinct_keys overflows usize"))?;
    let min_dir_bytes = match meta.key_shape {
        KeyShape::FixedBinary(width) => {
            let w = usize::try_from(width)
                .map_err(|_| IdentityError::corrupt("fixed width overflows usize"))?;
            let exact = DIR_HEADER_BYTES
                .checked_add(
                    keys_count
                        .checked_mul(8 + w)
                        .ok_or_else(|| IdentityError::corrupt("key directory size overflows"))?,
                )
                .ok_or_else(|| IdentityError::corrupt("key directory size overflows"))?;
            if ranges.key_directory.len() != exact {
                return Err(IdentityError::corrupt(
                    "fixed-width key directory length mismatch",
                ));
            }
            exact
        }
        KeyShape::Utf8 => DIR_HEADER_BYTES
            .checked_add(
                keys_count
                    .checked_mul(12)
                    .ok_or_else(|| IdentityError::corrupt("key directory size overflows"))?,
            )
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
    if ranges.row_ids[0..4] != ROW_IDS_MAGIC
        || u32_le(ranges.row_ids, 4)? != meta.total_entries
        || u32_le(ranges.row_ids, 8)? != meta.row_ids_crc32c
    {
        return Err(IdentityError::corrupt("row_ids header is invalid"));
    }

    match (meta.bloom_present, ranges.bloom) {
        (true, None) => {
            return Err(IdentityError::corrupt(
                "metadata declares Bloom range but none was provided",
            ));
        }
        (false, Some(_)) => {
            return Err(IdentityError::corrupt(
                "unexpected Bloom range provided when metadata omits Bloom",
            ));
        }
        (true, Some(bloom)) => {
            validate_bloom_slice(bloom)?;
        }
        (false, None) => {}
    }

    Ok(())
}

/// Validates and returns the `Sbbf` bitset slice from a `bloom` range.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] if the Bloom header, algorithm, CRC32C,
/// or bitset length is invalid.
pub(super) fn validate_bloom_slice(bytes: &[u8]) -> Result<&[u8], IdentityError> {
    if bytes.len() < BLOOM_HEADER_BYTES || bytes[0..4] != BLOOM_MAGIC {
        return Err(IdentityError::corrupt("Bloom range header is invalid"));
    }
    let algorithm = u32_le(bytes, 4)?;
    if algorithm != ALGORITHM_V1 {
        return Err(IdentityError::corrupt(format!(
            "unsupported Bloom algorithm {algorithm}"
        )));
    }
    let bitset_len = usize::try_from(u32_le(bytes, 8)?)
        .map_err(|_| IdentityError::corrupt("Bloom bitset length overflows"))?;
    let is_valid_len = (BITSET_MIN_LENGTH..=BITSET_MAX_LENGTH).contains(&bitset_len)
        && bitset_len.is_power_of_two();
    if !is_valid_len || bytes.len() != BLOOM_HEADER_BYTES + bitset_len {
        return Err(IdentityError::corrupt("Bloom bitset length is invalid"));
    }
    let stored_crc = u32_le(bytes, 12)?;
    if stored_crc != compute_bloom_crc(bytes) {
        return Err(IdentityError::corrupt("Bloom range CRC32C mismatch"));
    }
    Ok(&bytes[BLOOM_HEADER_BYTES..])
}

/// Admits and constructs one reusable [`Sbbf`] filter from a validated bitset
/// without allocating a duplicate accounting vector.
///
/// # Errors
///
/// Returns [`IdentityError::Resource`], [`IdentityError::Cancelled`], or
/// [`IdentityError::Deadline`] if the Bloom filter's internal `Vec<Block>`
/// reservation is refused or interrupted.
pub(super) fn open_admitted_bloom(
    bitset: &[u8],
    work: &mut IdentityWork,
) -> Result<(Sbbf, IdentityCharge), IdentityError> {
    let charge = work.reserve_bytes(bitset.len(), ChargeKind::Scratch)?;
    Ok((Sbbf::new(bitset), charge))
}

/// Probes an already-admitted [`Sbbf`] filter for `key` with zero allocation.
#[must_use]
pub(super) fn bloom_may_contain(filter: &Sbbf, key: &[u8]) -> bool {
    BloomValue::Bytes(key).with_bytes(|bytes| filter.check(bytes))
}

/// Matched key coordinate range and its directory-bound CRC32C checksum.
#[derive(Clone, Debug)]
pub(super) struct KeyRowSlice {
    /// Entry index range inside `row_ids`.
    pub(super) entry_range: Range<usize>,
    /// CRC32C of that exact slice recorded inside the CRC-protected directory.
    pub(super) expected_crc: u32,
}

/// Looks up `key` inside `key_directory`, returning its [`KeyRowSlice`] if present.
///
/// Records each full key comparison in `work` and checks interruption at
/// [`WorkUnit::Keys`] boundaries.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when offsets, UTF-8 key bytes, or sort
/// ordering are inconsistent, and interruptions observed during binary search.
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

    let mut low = 0usize;
    let mut high = keys_count;
    while low < high {
        let mid = low + (high - low) / 2;
        let candidate = read_dir_key(key_directory, key_shape, keys_count, mid)?;
        work.record(|probe| &mut probe.full_key_comparisons, 1);
        work.advance(WorkUnit::Keys, 1)?;
        match candidate.cmp(target) {
            std::cmp::Ordering::Less => low = mid + 1,
            std::cmp::Ordering::Greater => high = mid,
            std::cmp::Ordering::Equal => {
                let start = if mid == 0 {
                    0
                } else {
                    usize::try_from(read_row_end(key_directory, mid - 1)?)
                        .map_err(|_| IdentityError::corrupt("row_ids start offset overflows"))?
                };
                let end = usize::try_from(read_row_end(key_directory, mid)?)
                    .map_err(|_| IdentityError::corrupt("row_ids end offset overflows"))?;
                let expected_crc = read_row_crc(key_directory, keys_count, mid)?;
                let max_entries = usize::try_from(total_entries)
                    .map_err(|_| IdentityError::corrupt("total_entries overflows"))?;
                if start >= end || end > max_entries {
                    return Err(IdentityError::corrupt(
                        "key directory row_ids range is out of order or bounds",
                    ));
                }
                return Ok(Some(KeyRowSlice {
                    entry_range: start..end,
                    expected_crc,
                }));
            }
        }
    }
    Ok(None)
}

/// Verifies the directory-bound coordinate payload CRC32C and decodes every
/// row coordinate once in bounded [`WorkUnit::Rows`] chunks.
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
    if crc32c::crc32c(slice) != key_slice.expected_crc {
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

/// Reads the `row_end` offset for key index `idx` from `key_directory`.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when the directory offset is truncated.
fn read_row_end(key_directory: &[u8], idx: usize) -> Result<u32, IdentityError> {
    u32_le(key_directory, DIR_HEADER_BYTES + idx * 4)
}

/// Reads the per-key `row_ids` payload CRC32C for key index `idx`.
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when the directory CRC entry is truncated.
fn read_row_crc(key_directory: &[u8], keys_count: usize, idx: usize) -> Result<u32, IdentityError> {
    let row_crcs_base = DIR_HEADER_BYTES + keys_count * 4;
    u32_le(key_directory, row_crcs_base + idx * 4)
}

/// Reads key bytes at index `idx` from `key_directory`, validating offsets and
/// UTF-8 validity when `key_shape` is [`KeyShape::Utf8`].
///
/// # Errors
///
/// Returns [`IdentityError::Corrupt`] when offsets or key bytes are out of
/// bounds or non-UTF-8.
fn read_dir_key(
    key_directory: &[u8],
    key_shape: KeyShape,
    keys_count: usize,
    idx: usize,
) -> Result<&[u8], IdentityError> {
    let body_base = DIR_HEADER_BYTES + keys_count * 8;
    match key_shape {
        KeyShape::FixedBinary(width) => {
            let w = usize::try_from(width)
                .map_err(|_| IdentityError::corrupt("fixed binary width overflows"))?;
            let start = body_base + idx * w;
            let end = start + w;
            key_directory
                .get(start..end)
                .ok_or_else(|| IdentityError::corrupt("fixed-width directory key out of bounds"))
        }
        KeyShape::Utf8 => {
            let key_ends_base = body_base;
            let arena_base = key_ends_base + keys_count * 4;
            let start = if idx == 0 {
                0usize
            } else {
                usize::try_from(u32_le(key_directory, key_ends_base + (idx - 1) * 4)?)
                    .map_err(|_| IdentityError::corrupt("UTF-8 key start overflows"))?
            };
            let end = usize::try_from(u32_le(key_directory, key_ends_base + idx * 4)?)
                .map_err(|_| IdentityError::corrupt("UTF-8 key end overflows"))?;
            if start > end {
                return Err(IdentityError::corrupt(
                    "UTF-8 key offsets are not monotonic",
                ));
            }
            let slice = key_directory
                .get(arena_base + start..arena_base + end)
                .ok_or_else(|| IdentityError::corrupt("UTF-8 directory key out of bounds"))?;
            std::str::from_utf8(slice)
                .map_err(|_| IdentityError::corrupt("directory key is not valid UTF-8"))?;
            Ok(slice)
        }
    }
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

/// Inserts `key` into an existing encoded Bloom range and updates its CRC32C
/// so tests can exercise a real Bloom false-positive without modifying
/// `key_directory`.
///
/// # Panics
///
/// Panics when `bloom` is malformed or writing the updated bitset fails.
#[cfg(test)]
pub(super) fn inject_bloom_false_positive_for_test(bloom: &mut [u8], key: &[u8]) {
    let bitset_len = validate_bloom_slice(bloom)
        .expect("valid Bloom range")
        .len();
    let mut filter = Sbbf::new(&bloom[BLOOM_HEADER_BYTES..]);
    BloomValue::Bytes(key).with_bytes(|bytes| filter.insert(bytes));
    let mut updated = Vec::with_capacity(bitset_len);
    filter
        .write_bitset(&mut updated)
        .expect("write updated bitset");
    assert_eq!(updated.len(), bitset_len);
    bloom[BLOOM_HEADER_BYTES..].copy_from_slice(&updated);
    let crc = compute_bloom_crc(bloom);
    bloom[12..16].copy_from_slice(&crc.to_le_bytes());
}
