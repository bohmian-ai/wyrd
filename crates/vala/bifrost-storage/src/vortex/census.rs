//! Physical byte census and extent reconciliation for Bifrost Vortex files and
//! warehouses.
//!
//! Walks every layout node, data segment, and postscript metadata segment of a
//! sealed Vortex object, attributing each physical extent **exactly once** to
//! its deepest owning [`FieldPath`] (collapsing to the longest common ancestor
//! when multiple fields share a segment, matching
//! [`vortex::file::CompressedFieldSizes`]). Every byte of every file —
//! layout-referenced segments, postscript metadata segments, unreferenced
//! segments, header/alignment padding, and footer/postscript bytes — is
//! reconciled to the exact file size with zero unexplained bytes.
//!
//! When raw file bytes (or a file reader) are provided, flat segments are
//! lazily inspected (unwrapping disk-only Zstd-3 when present) without
//! executing value decompression so the census records exact primary vs
//! wrapped sizes, recursive encoding trees, widths, validity bytes, dictionary
//! structure, and whether any Pco encoding appears anywhere in the stream.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use iceberg::spec::{Manifest, ManifestList, ManifestStatus, TableMetadata};
use serde::{Deserialize, Serialize};
use vortex::array::ArrayRef;
use vortex::array::arrays::Primitive;
use vortex::array::buffer::BufferHandle;
use vortex::array::serde::SerializedArray;
use vortex::buffer::ByteBuffer;
use vortex::dtype::{Field, FieldPath};
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt, BitWidthsView, ByteCodes, ByteFor, DeltaFor,
};
use vortex::file::{DeserializeStep, Footer, OpenOptionsSessionExt, SegmentSpec};
use vortex::layout::layouts::flat::{Flat, zstd_unwrap_segment};
use vortex::layout::{LayoutChildType, LayoutRef};
use vortex::session::VortexSession;

use super::VortexFormatError;
use super::evidence::{field_names, leaf_sizes};

/// Physical role of one Vortex segment in the file's layout tree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentRole {
    /// Column value stream (primitive, ByteFor, BitPacked, FoR, verbatim text, etc.).
    Values,
    /// Standalone validity bitmap or struct validity segment.
    Validity,
    /// Dictionary codes child stream (`codes`).
    DictCodes,
    /// Dictionary values/payload child stream (`values`).
    DictValues,
    /// Independently addressable dictionary index child stream (`index`).
    DictIndex,
    /// Zone-map statistics segment (`zones`).
    ZoneStats,
    /// Bloom filter segment (`wyrd.bloom.*`).
    Bloom,
    /// Variant container segment (`wyrd.variant.*`).
    Variant,
    /// Postscript user-defined metadata segment (seal, col_stats, etc.).
    Metadata,
    /// Segment referenced by multiple distinct fields (attributed to their LCA).
    Shared,
    /// Any other auxiliary segment role.
    Other(String),
}

/// Physical inspection record for one unique physical extent in a Vortex file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentPhysicalCensus {
    /// Segment ID in `footer.segment_map()`, or `None` for postscript metadata segments.
    pub segment_id: Option<u32>,
    /// Postscript metadata key when `segment_id` is `None`.
    pub metadata_key: Option<String>,
    /// Physical byte offset in the file.
    pub offset: u64,
    /// Physical stored byte length on disk.
    pub length: u64,
    /// Dotted field path that owns this segment (`""` for root or cross-column shared).
    pub field_path: String,
    /// `true` when referenced by more than one distinct field path.
    pub shared: bool,
    /// All distinct field paths that referenced this segment in the layout tree.
    pub referenced_fields: Vec<String>,
    /// Classified physical role of this segment.
    pub role: SegmentRole,
    /// Logical rows covered by the owning layout node (0 for postscript metadata).
    pub logical_rows: u64,
    /// Human-readable representation summary (wrapper + recursive encoding tree).
    pub representation: String,
    /// Recursive array encoding IDs observed inside this segment.
    pub encoding_ids: Vec<String>,
    /// Observed storage width in bits (when uniform/known for the primary encoding).
    pub width_bits: Option<u16>,
    /// Unwrapped Layer-1 byte length (`length` when stored raw).
    pub primary_bytes: u64,
    /// Stored on-disk wrapped length when outer-compressed, else `None`.
    pub wrapped_bytes: Option<u64>,
    /// Buffer bytes attributed to validity arrays inside this segment.
    pub validity_bytes: u64,
}

/// Aggregated physical byte breakdown for one field path across a file or warehouse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldPhysicalCensus {
    /// Dotted field path (`""` for root/shared across top-level columns).
    pub field_path: String,
    /// Logical rows attributed to this field.
    pub logical_rows: u64,
    /// Exact stored physical bytes of segments attributed directly to this field.
    pub stored_bytes: u64,
    /// Total Layer-1 primary bytes before outer wrapper compression.
    pub primary_bytes: u64,
    /// Stored bytes of outer-wrapped segments.
    pub wrapped_bytes: u64,
    /// Stored bytes of raw (unwrapped) segments.
    pub unwrapped_bytes: u64,
    /// Buffer bytes attributed to validity structures.
    pub validity_bytes: u64,
    /// Stored bytes in plain value segments.
    pub values_bytes: u64,
    /// Stored bytes in dictionary codes segments.
    pub dict_codes_bytes: u64,
    /// Stored bytes in dictionary values/payload segments.
    pub dict_payload_bytes: u64,
    /// Stored bytes in dictionary index segments.
    pub dict_index_bytes: u64,
    /// Stored bytes in zone-map statistics segments.
    pub zone_stats_bytes: u64,
    /// Stored bytes in Bloom filter segments.
    pub bloom_bytes: u64,
    /// Stored bytes in variant or other auxiliary segments.
    pub other_bytes: u64,
    /// Stored bytes of segments shared across multiple descendant fields.
    pub shared_segment_bytes: u64,
    /// Exact uncompressed bytes from footer statistics (`leaf_sizes`), when present.
    pub uncompressed_stat_bytes: Option<u64>,
    /// Stored bytes grouped by representation summary string.
    pub representations: BTreeMap<String, u64>,
    /// Segment counts grouped by observed encoding ID.
    pub encoding_counts: BTreeMap<String, u64>,
    /// Stored bytes grouped by observed bit width.
    pub widths_bits: BTreeMap<u16, u64>,
}

impl FieldPhysicalCensus {
    /// Merges `other` into `self` across files in a warehouse.
    pub fn merge_from(&mut self, other: &Self) {
        self.logical_rows = self.logical_rows.saturating_add(other.logical_rows);
        self.stored_bytes = self.stored_bytes.saturating_add(other.stored_bytes);
        self.primary_bytes = self.primary_bytes.saturating_add(other.primary_bytes);
        self.wrapped_bytes = self.wrapped_bytes.saturating_add(other.wrapped_bytes);
        self.unwrapped_bytes = self.unwrapped_bytes.saturating_add(other.unwrapped_bytes);
        self.validity_bytes = self.validity_bytes.saturating_add(other.validity_bytes);
        self.values_bytes = self.values_bytes.saturating_add(other.values_bytes);
        self.dict_codes_bytes = self.dict_codes_bytes.saturating_add(other.dict_codes_bytes);
        self.dict_payload_bytes = self
            .dict_payload_bytes
            .saturating_add(other.dict_payload_bytes);
        self.dict_index_bytes = self.dict_index_bytes.saturating_add(other.dict_index_bytes);
        self.zone_stats_bytes = self.zone_stats_bytes.saturating_add(other.zone_stats_bytes);
        self.bloom_bytes = self.bloom_bytes.saturating_add(other.bloom_bytes);
        self.other_bytes = self.other_bytes.saturating_add(other.other_bytes);
        self.shared_segment_bytes = self
            .shared_segment_bytes
            .saturating_add(other.shared_segment_bytes);
        self.uncompressed_stat_bytes =
            match (self.uncompressed_stat_bytes, other.uncompressed_stat_bytes) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        for (repr, bytes) in &other.representations {
            *self.representations.entry(repr.clone()).or_insert(0) += *bytes;
        }
        for (enc, count) in &other.encoding_counts {
            *self.encoding_counts.entry(enc.clone()).or_insert(0) += *count;
        }
        for (&width, &bytes) in &other.widths_bits {
            *self.widths_bits.entry(width).or_insert(0) += bytes;
        }
    }

    /// Accumulates one unique [`SegmentPhysicalCensus`] into this field's buckets.
    fn record_segment(&mut self, seg: &SegmentPhysicalCensus) {
        self.stored_bytes = self.stored_bytes.saturating_add(seg.length);
        self.primary_bytes = self.primary_bytes.saturating_add(seg.primary_bytes);
        if let Some(wrapped) = seg.wrapped_bytes {
            self.wrapped_bytes = self.wrapped_bytes.saturating_add(wrapped);
        } else {
            self.unwrapped_bytes = self.unwrapped_bytes.saturating_add(seg.length);
        }
        self.validity_bytes = self.validity_bytes.saturating_add(seg.validity_bytes);
        if seg.shared {
            self.shared_segment_bytes = self.shared_segment_bytes.saturating_add(seg.length);
        }
        match seg.role {
            SegmentRole::Values => self.values_bytes += seg.length,
            SegmentRole::Validity => self.other_bytes += seg.length,
            SegmentRole::DictCodes => self.dict_codes_bytes += seg.length,
            SegmentRole::DictValues => self.dict_payload_bytes += seg.length,
            SegmentRole::DictIndex => self.dict_index_bytes += seg.length,
            SegmentRole::ZoneStats => self.zone_stats_bytes += seg.length,
            SegmentRole::Bloom => self.bloom_bytes += seg.length,
            SegmentRole::Variant
            | SegmentRole::Metadata
            | SegmentRole::Shared
            | SegmentRole::Other(_) => {
                self.other_bytes += seg.length;
            }
        }
        *self
            .representations
            .entry(seg.representation.clone())
            .or_insert(0) += seg.length;
        for enc in &seg.encoding_ids {
            *self.encoding_counts.entry(enc.clone()).or_insert(0) += 1;
        }
        if let Some(w) = seg.width_bits {
            *self.widths_bits.entry(w).or_insert(0) += seg.length;
        }
    }
}

/// Complete byte-for-byte reconciliation of a single Vortex file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReconciliation {
    /// Exact total on-disk length of the Vortex file.
    pub file_size: u64,
    /// Sum of unique physical extents referenced by the layout tree
    /// (matches `footer.compressed_field_sizes().total()`).
    pub layout_segment_bytes: u64,
    /// Sum of unique physical extents belonging to postscript metadata segments.
    pub metadata_segment_bytes: u64,
    /// Sum of physical extents declared in `segment_map()` but unreferenced by any layout node.
    pub unreferenced_segment_bytes: u64,
    /// Header magic bytes plus alignment gaps between physical extents up to `segments_end`.
    pub header_and_padding_bytes: u64,
    /// Trailing footer flatbuffers and postscript bytes (`file_size - segments_end`).
    pub footer_and_postscript_bytes: u64,
    /// Exact sum of the five disjoint buckets above.
    pub reconciled_total: u64,
}

impl FileReconciliation {
    /// Returns the absolute discrepancy between `reconciled_total` and `file_size`.
    #[must_use]
    pub const fn unexplained_bytes(&self) -> u64 {
        self.file_size.abs_diff(self.reconciled_total)
    }

    /// Accumulates `other` into `self` across files in a warehouse.
    pub fn merge_from(&mut self, other: &Self) {
        self.file_size = self.file_size.saturating_add(other.file_size);
        self.layout_segment_bytes = self
            .layout_segment_bytes
            .saturating_add(other.layout_segment_bytes);
        self.metadata_segment_bytes = self
            .metadata_segment_bytes
            .saturating_add(other.metadata_segment_bytes);
        self.unreferenced_segment_bytes = self
            .unreferenced_segment_bytes
            .saturating_add(other.unreferenced_segment_bytes);
        self.header_and_padding_bytes = self
            .header_and_padding_bytes
            .saturating_add(other.header_and_padding_bytes);
        self.footer_and_postscript_bytes = self
            .footer_and_postscript_bytes
            .saturating_add(other.footer_and_postscript_bytes);
        self.reconciled_total = self.reconciled_total.saturating_add(other.reconciled_total);
    }
}

/// Complete per-field and per-segment physical census of one Vortex file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePhysicalCensus {
    /// Display path or object identity of the inspected file.
    pub path: String,
    /// Logical row count reported by the footer.
    pub logical_rows: u64,
    /// Byte-for-byte reconciliation against `file_size`.
    pub reconciliation: FileReconciliation,
    /// Per-field physical breakdown keyed by dotted field path (`""` for root/shared).
    pub fields: BTreeMap<String, FieldPhysicalCensus>,
    /// One record per unique physical extent (layout + metadata + unreferenced).
    pub segments: Vec<SegmentPhysicalCensus>,
    /// `true` if any inspected segment uses a `vortex.pco` encoding anywhere in its tree.
    pub has_pco: bool,
    /// All distinct array encoding IDs observed across all inspected segments.
    pub observed_encodings: BTreeSet<String>,
}

impl FilePhysicalCensus {
    /// Verifies that every byte in the file is reconciled exactly once and that
    /// field totals equal `reconciliation.layout_segment_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] if any byte is unexplained, double-counted,
    /// or misattributed.
    pub fn validate_reconciliation(&self) -> Result<(), VortexFormatError> {
        if self.reconciliation.unexplained_bytes() != 0 {
            return Err(VortexFormatError::Seal(format!(
                "physical census mismatch for {}: reconciled {} != file_size {}",
                self.path, self.reconciliation.reconciled_total, self.reconciliation.file_size
            )));
        }
        let field_sum: u64 = self.fields.values().map(|f| f.stored_bytes).sum();
        if field_sum != self.reconciliation.layout_segment_bytes {
            return Err(VortexFormatError::Seal(format!(
                "field byte sum mismatch for {}: fields {} != layout segments {}",
                self.path, field_sum, self.reconciliation.layout_segment_bytes
            )));
        }
        Ok(())
    }
}

/// Warehouse-wide physical reconciliation uniting per-file Vortex censuses with
/// Iceberg metadata, non-Vortex objects, directory entries, and `.wyrd` state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarehousePhysicalCensus {
    /// Number of live Vortex files inspected.
    pub live_vortex_files: u64,
    /// Total logical rows across all live Vortex files.
    pub total_logical_rows: u64,
    /// Aggregated file-level Vortex reconciliation across all live Vortex files.
    pub vortex_reconciliation: FileReconciliation,
    /// Aggregated per-field physical breakdown across all live Vortex files.
    pub fields: BTreeMap<String, FieldPhysicalCensus>,
    /// Stored bytes of live Vortex files (equals `vortex_reconciliation.file_size`).
    pub live_vortex_bytes: u64,
    /// Stored bytes of dead/unreferenced Vortex files on disk.
    pub dead_vortex_bytes: u64,
    /// Stored bytes of Parquet files on disk.
    pub parquet_bytes: u64,
    /// Stored bytes of Iceberg metadata JSON and Avro manifest files on disk.
    pub iceberg_metadata_bytes: u64,
    /// Stored bytes of any other regular files under `storage_dir`.
    pub other_storage_file_bytes: u64,
    /// Directory inode entry bytes under `storage_dir` (matches `du -bs` / `measure_directory_tree_bytes`).
    pub storage_dir_entry_bytes: u64,
    /// Total tree bytes under `.wyrd` state directory (files + directory entries).
    pub wyrd_state_bytes: u64,
    /// Exact total on-disk bytes (`storage_dir` tree + `.wyrd` tree).
    pub total_disk_bytes: u64,
    /// Sum of the seven disjoint warehouse byte buckets.
    pub reconciled_total_disk_bytes: u64,
    /// `true` if any live Vortex file uses a `vortex.pco` encoding.
    pub has_pco: bool,
    /// Distinct array encoding IDs observed across all live Vortex files.
    pub observed_encodings: BTreeSet<String>,
}

impl WarehousePhysicalCensus {
    /// Returns the absolute discrepancy between `reconciled_total_disk_bytes` and `total_disk_bytes`.
    #[must_use]
    pub const fn unexplained_bytes(&self) -> u64 {
        self.total_disk_bytes
            .abs_diff(self.reconciled_total_disk_bytes)
    }

    /// Validates that both the warehouse-level total and every nested Vortex
    /// file reconcile with zero unexplained bytes.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] if any warehouse or Vortex byte is unexplained.
    pub fn validate_reconciliation(&self) -> Result<(), VortexFormatError> {
        if self.unexplained_bytes() != 0 {
            return Err(VortexFormatError::Seal(format!(
                "warehouse reconciliation mismatch: reconciled {} != total_disk_bytes {}",
                self.reconciled_total_disk_bytes, self.total_disk_bytes
            )));
        }
        if self.vortex_reconciliation.unexplained_bytes() != 0 {
            return Err(VortexFormatError::Seal(format!(
                "vortex reconciliation mismatch: reconciled {} != live_vortex_bytes {}",
                self.vortex_reconciliation.reconciled_total, self.vortex_reconciliation.file_size
            )));
        }
        let field_sum: u64 = self.fields.values().map(|f| f.stored_bytes).sum();
        if field_sum != self.vortex_reconciliation.layout_segment_bytes {
            return Err(VortexFormatError::Seal(format!(
                "warehouse field byte sum mismatch: fields {} != layout segments {}",
                field_sum, self.vortex_reconciliation.layout_segment_bytes
            )));
        }
        Ok(())
    }

    /// Formats a concise, human-readable per-column and reconciliation report
    /// sorted by descending stored bytes.
    #[must_use]
    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== Physical Warehouse Census ({} live Vortex files, {} rows) ===",
            self.live_vortex_files, self.total_logical_rows
        );
        let _ = writeln!(
            out,
            "total_disk_bytes:      {:>14} ({:.3} GiB)  unexplained={}",
            self.total_disk_bytes,
            self.total_disk_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            self.unexplained_bytes()
        );
        let _ = writeln!(
            out,
            "  live_vortex_bytes:   {:>14}  (layout={}, meta={}, unref={}, pad={}, footer={})",
            self.live_vortex_bytes,
            self.vortex_reconciliation.layout_segment_bytes,
            self.vortex_reconciliation.metadata_segment_bytes,
            self.vortex_reconciliation.unreferenced_segment_bytes,
            self.vortex_reconciliation.header_and_padding_bytes,
            self.vortex_reconciliation.footer_and_postscript_bytes,
        );
        let _ = writeln!(
            out,
            "  dead_vortex_bytes:   {:>14}  parquet={}  iceberg_meta={}  other_files={}  dir_entries={}  wyrd_state={}",
            self.dead_vortex_bytes,
            self.parquet_bytes,
            self.iceberg_metadata_bytes,
            self.other_storage_file_bytes,
            self.storage_dir_entry_bytes,
            self.wyrd_state_bytes,
        );
        let _ = writeln!(
            out,
            "has_pco={}  observed_encodings={:?}",
            self.has_pco, self.observed_encodings
        );
        let mut sorted: Vec<&FieldPhysicalCensus> = self.fields.values().collect();
        sorted.sort_by(|a, b| {
            b.stored_bytes
                .cmp(&a.stored_bytes)
                .then_with(|| a.field_path.cmp(&b.field_path))
        });
        let _ = writeln!(
            out,
            "{:<28} {:>12} {:>12} {:>10} {:>10} {:>10} {:>10} {:>10}  representations",
            "field",
            "stored_B",
            "primary_B",
            "values_B",
            "dcodes_B",
            "dpayld_B",
            "zones_B",
            "bloom_B"
        );
        for f in sorted {
            let name = if f.field_path.is_empty() {
                "<root/shared>"
            } else {
                f.field_path.as_str()
            };
            let mut top_reprs: Vec<(&String, &u64)> = f.representations.iter().collect();
            top_reprs.sort_by(|a, b| b.1.cmp(a.1));
            let repr_str = top_reprs
                .iter()
                .take(3)
                .map(|(k, v)| format!("{k}:{v}"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "{:<28} {:>12} {:>12} {:>10} {:>10} {:>10} {:>10} {:>10}  {}",
                name,
                f.stored_bytes,
                f.primary_bytes,
                f.values_bytes,
                f.dict_codes_bytes,
                f.dict_payload_bytes,
                f.zone_stats_bytes,
                f.bloom_bytes,
                repr_str
            );
        }
        out
    }
}

/// Physical segment source used during inspection to read exact file extents.
enum SegmentBytesSource<'a> {
    /// Borrowed in-memory file image (used by unit tests and buffered writers).
    Slice(&'a [u8]),
    /// Random-access file handle (portable `seek` + `read_exact`).
    File(&'a mut File),
    /// Footer-only mode (no segment payload reads; records layout metadata only).
    None,
}

impl SegmentBytesSource<'_> {
    fn read_extent(
        &mut self,
        offset: u64,
        length: u64,
    ) -> Result<Option<ByteBuffer>, VortexFormatError> {
        let len = usize::try_from(length).map_err(|_| {
            VortexFormatError::Seal(format!("segment length {length} overflows usize"))
        })?;
        match self {
            Self::None => Ok(None),
            Self::Slice(bytes) => {
                let start = usize::try_from(offset).map_err(|_| {
                    VortexFormatError::Seal(format!("segment offset {offset} overflows usize"))
                })?;
                let end = start.checked_add(len).ok_or_else(|| {
                    VortexFormatError::Seal(format!("segment extent {offset}+{length} overflows"))
                })?;
                let slice = bytes.get(start..end).ok_or_else(|| {
                    VortexFormatError::Seal(format!(
                        "segment extent {start}..{end} exceeds buffer length {}",
                        bytes.len()
                    ))
                })?;
                Ok(Some(ByteBuffer::copy_from(slice)))
            }
            Self::File(file) => {
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| VortexFormatError::Seal(format!("seek segment @{offset}: {e}")))?;
                let mut buf = vec![0_u8; len];
                file.read_exact(&mut buf).map_err(|e| {
                    VortexFormatError::Seal(format!("read segment @{offset} ({len} B): {e}"))
                })?;
                Ok(Some(ByteBuffer::from(buf)))
            }
        }
    }
}

/// Attributed layout metadata for one referenced `SegmentId`.
struct SegmentAttribution {
    path: FieldPath,
    referenced_fields: BTreeSet<String>,
    role: SegmentRole,
    logical_rows: u64,
    flat_layout: Option<LayoutRef>,
    layout_encoding: String,
}

/// Synchronously reads and deserializes a Vortex [`Footer`] from `file` of
/// length `file_size` using [`Footer::deserializer`].
fn read_footer_sync(
    file: &mut File,
    file_size: u64,
    session: &VortexSession,
) -> Result<Footer, VortexFormatError> {
    let initial_len = usize::try_from(file_size.min(64 * 1024)).unwrap_or(64 * 1024);
    let initial_offset = file_size.saturating_sub(initial_len as u64);
    file.seek(SeekFrom::Start(initial_offset))
        .map_err(|e| VortexFormatError::Seal(format!("seek footer tail: {e}")))?;
    let mut tail = vec![0_u8; initial_len];
    file.read_exact(&mut tail)
        .map_err(|e| VortexFormatError::Seal(format!("read footer tail: {e}")))?;
    let mut deser =
        Footer::deserializer(ByteBuffer::from(tail), session.clone()).with_size(file_size);
    loop {
        match deser.deserialize().map_err(VortexFormatError::Vortex)? {
            DeserializeStep::Done(footer) => return Ok(footer),
            DeserializeStep::NeedFileSize => {
                deser = deser.with_size(file_size);
            }
            DeserializeStep::NeedMoreData { offset, len } => {
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| VortexFormatError::Seal(format!("seek footer @{offset}: {e}")))?;
                let mut more = vec![0_u8; len];
                file.read_exact(&mut more)
                    .map_err(|e| VortexFormatError::Seal(format!("read footer @{offset}: {e}")))?;
                deser.prefix_data(ByteBuffer::from(more));
            }
        }
    }
}

/// Runs a complete physical census on an on-disk Vortex file at `path`.
///
/// Opens the footer with `session`, walks the layout tree and segment map,
/// inspects every flat segment lazily for encoding/width/validity details, and
/// validates exact byte reconciliation against the file's on-disk length.
///
/// # Errors
///
/// Returns [`VortexFormatError`] if the file cannot be opened, its footer is
/// malformed, or physical reconciliation detects overlapping/unexplained bytes.
pub fn census_vortex_file_path(
    path: &Path,
    session: &VortexSession,
) -> Result<FilePhysicalCensus, VortexFormatError> {
    let file_size = fs::metadata(path)
        .map_err(|e| VortexFormatError::Seal(format!("stat {}: {e}", path.display())))?
        .len();
    let mut file = File::open(path)
        .map_err(|e| VortexFormatError::Seal(format!("open {}: {e}", path.display())))?;
    let footer = read_footer_sync(&mut file, file_size, session)?;
    let mut source = SegmentBytesSource::File(&mut file);
    census_vortex_footer(
        &path.display().to_string(),
        &footer,
        file_size,
        Some(session),
        &mut source,
    )
}

/// Runs a complete physical census on an in-memory Vortex file buffer.
///
/// # Errors
///
/// Returns [`VortexFormatError`] if the footer cannot be opened or byte
/// reconciliation fails.
pub fn census_vortex_buffer(
    label: &str,
    bytes: &[u8],
    session: &VortexSession,
) -> Result<FilePhysicalCensus, VortexFormatError> {
    let vxf = session
        .open_options()
        .open_buffer(ByteBuffer::copy_from(bytes))
        .map_err(VortexFormatError::Vortex)?;
    let mut source = SegmentBytesSource::Slice(bytes);
    census_vortex_footer(
        label,
        vxf.footer(),
        bytes.len() as u64,
        Some(session),
        &mut source,
    )
}

/// Runs a footer-only physical census without reading segment payloads.
///
/// Reconciles 100% of `file_size` across layout segments, metadata segments,
/// unreferenced segments, padding, and footer bytes, and attributes segments
/// identically to [`vortex::file::CompressedFieldSizes`].
///
/// # Errors
///
/// Returns [`VortexFormatError`] if segment metadata is inconsistent or
/// physical extents overlap.
pub fn census_vortex_footer_only(
    label: &str,
    footer: &Footer,
    file_size: u64,
) -> Result<FilePhysicalCensus, VortexFormatError> {
    let mut source = SegmentBytesSource::None;
    census_vortex_footer(label, footer, file_size, None, &mut source)
}

/// Output of walking a Vortex footer's layout tree for physical attribution.
struct LayoutAttribution {
    attribution: HashMap<u32, SegmentAttribution>,
    field_rows: BTreeMap<String, u64>,
    field_paths_seen: BTreeSet<String>,
}

/// Walks the layout tree from `footer.layout()`, attributing every referenced
/// segment ID to its deepest [`FieldPath`] (or LCA when shared).
fn attribute_layout_segments(footer: &Footer) -> Result<LayoutAttribution, VortexFormatError> {
    let mut attribution: HashMap<u32, SegmentAttribution> = HashMap::new();
    let mut field_rows: BTreeMap<String, u64> = BTreeMap::new();
    let mut field_paths_seen: BTreeSet<String> = BTreeSet::new();

    let mut stack: Vec<(LayoutRef, FieldPath, SegmentRole)> = vec![(
        LayoutRef::clone(footer.layout()),
        FieldPath::root(),
        SegmentRole::Values,
    )];
    while let Some((layout, path, inherited_role)) = stack.pop() {
        let dotted = format_field_path(&path);
        field_paths_seen.insert(dotted.clone());
        if !dotted.is_empty() {
            field_rows
                .entry(dotted.clone())
                .or_insert_with(|| layout.row_count());
        }
        let layout_enc = layout.encoding_id().as_ref().to_owned();
        let node_role = classify_layout_role(&layout_enc, &inherited_role);

        for seg_id in layout.segment_ids() {
            let id = *seg_id;
            if let Some(existing) = attribution.get_mut(&id) {
                existing.path = common_prefix(&existing.path, &path);
                existing.referenced_fields.insert(dotted.clone());
                if existing.referenced_fields.len() > 1 {
                    existing.role = SegmentRole::Shared;
                }
            } else {
                let mut refs = BTreeSet::new();
                refs.insert(dotted.clone());
                let flat_layout = layout.as_opt::<Flat>().map(|_| LayoutRef::clone(&layout));
                attribution.insert(
                    id,
                    SegmentAttribution {
                        path: path.clone(),
                        referenced_fields: refs,
                        role: node_role.clone(),
                        logical_rows: layout.row_count(),
                        flat_layout,
                        layout_encoding: layout_enc.clone(),
                    },
                );
            }
        }

        let children = layout.children().map_err(VortexFormatError::Vortex)?;
        for (child, child_type) in children.into_iter().zip(layout.child_types()) {
            let (child_path, child_role) = match child_type {
                LayoutChildType::Field(name) => (path.clone().push(name), SegmentRole::Values),
                LayoutChildType::Auxiliary(aux) => (
                    path.clone(),
                    classify_auxiliary_role(aux.as_ref(), &node_role),
                ),
                LayoutChildType::Chunk(_) => (path.clone(), node_role.clone()),
                LayoutChildType::Transparent(label) => {
                    let transparent_role = if label.as_ref() == "codes" {
                        SegmentRole::DictCodes
                    } else if layout_enc.starts_with("wyrd.bloom")
                        || layout_enc.starts_with("wyrd.auto_bloom")
                        || layout_enc.starts_with("wyrd.ndv")
                    {
                        inherited_role.clone()
                    } else {
                        node_role.clone()
                    };
                    (path.clone(), transparent_role)
                }
            };
            stack.push((child, child_path, child_role));
        }
    }
    Ok(LayoutAttribution {
        attribution,
        field_rows,
        field_paths_seen,
    })
}

/// Collected physical extents and summary totals from a file's segment tables.
struct CollectedExtents {
    records: Vec<(u64, u64, SegmentPhysicalCensus)>,
    layout_segment_bytes: u64,
    metadata_segment_bytes: u64,
    unreferenced_segment_bytes: u64,
    has_pco: bool,
    observed_encodings: BTreeSet<String>,
}

/// Builds one [`SegmentPhysicalCensus`] for an unreferenced data segment.
fn make_unreferenced_segment_record(seg_id: u32, spec: &SegmentSpec) -> SegmentPhysicalCensus {
    let length = u64::from(spec.length);
    SegmentPhysicalCensus {
        segment_id: Some(seg_id),
        metadata_key: None,
        offset: spec.offset,
        length,
        field_path: String::new(),
        shared: false,
        referenced_fields: Vec::new(),
        role: SegmentRole::Other("unreferenced".to_owned()),
        logical_rows: 0,
        representation: "unreferenced".to_owned(),
        encoding_ids: Vec::new(),
        width_bits: None,
        primary_bytes: length,
        wrapped_bytes: None,
        validity_bytes: 0,
    }
}

/// Builds one [`SegmentPhysicalCensus`] for a postscript metadata segment.
fn make_metadata_segment_record(key: &str, spec: &SegmentSpec) -> SegmentPhysicalCensus {
    let length = u64::from(spec.length);
    SegmentPhysicalCensus {
        segment_id: None,
        metadata_key: Some(key.to_owned()),
        offset: spec.offset,
        length,
        field_path: String::new(),
        shared: false,
        referenced_fields: Vec::new(),
        role: SegmentRole::Metadata,
        logical_rows: 0,
        representation: format!("metadata:{key}"),
        encoding_ids: Vec::new(),
        width_bits: None,
        primary_bytes: length,
        wrapped_bytes: None,
        validity_bytes: 0,
    }
}

/// Builds one [`SegmentPhysicalCensus`] per unique extent in `footer.segment_map()`
/// and `footer.metadata_segments()`.
fn collect_physical_extents(
    footer: &Footer,
    attribution: &mut HashMap<u32, SegmentAttribution>,
    session: Option<&VortexSession>,
    source: &mut SegmentBytesSource<'_>,
) -> Result<CollectedExtents, VortexFormatError> {
    let mut records = Vec::new();
    let mut layout_segment_bytes = 0_u64;
    let mut metadata_segment_bytes = 0_u64;
    let mut unreferenced_segment_bytes = 0_u64;
    let mut has_pco = false;
    let mut observed_encodings = BTreeSet::new();

    for (idx, spec) in footer.segment_map().iter().enumerate() {
        let seg_id = u32::try_from(idx)
            .map_err(|_| VortexFormatError::Seal("segment index exceeds u32".to_owned()))?;
        let length = u64::from(spec.length);
        if let Some(attr) = attribution.remove(&seg_id) {
            layout_segment_bytes = layout_segment_bytes.checked_add(length).ok_or_else(|| {
                VortexFormatError::Seal("layout segment byte overflow".to_owned())
            })?;
            let inspected = inspect_segment(
                spec,
                &attr.layout_encoding,
                attr.flat_layout.as_ref(),
                session,
                source,
            )?;
            has_pco |= inspected.has_pco;
            observed_encodings.extend(inspected.encoding_ids.iter().cloned());
            records.push((
                spec.offset,
                length,
                SegmentPhysicalCensus {
                    segment_id: Some(seg_id),
                    metadata_key: None,
                    offset: spec.offset,
                    length,
                    field_path: format_field_path(&attr.path),
                    shared: attr.referenced_fields.len() > 1,
                    referenced_fields: attr.referenced_fields.into_iter().collect(),
                    role: attr.role,
                    logical_rows: attr.logical_rows,
                    representation: inspected.representation,
                    encoding_ids: inspected.encoding_ids,
                    width_bits: inspected.width_bits,
                    primary_bytes: inspected.primary_bytes,
                    wrapped_bytes: inspected.wrapped_bytes,
                    validity_bytes: inspected.validity_bytes,
                },
            ));
        } else {
            unreferenced_segment_bytes = unreferenced_segment_bytes
                .checked_add(length)
                .ok_or_else(|| {
                    VortexFormatError::Seal("unreferenced segment byte overflow".to_owned())
                })?;
            records.push((
                spec.offset,
                length,
                make_unreferenced_segment_record(seg_id, spec),
            ));
        }
    }

    for (key, spec) in footer.metadata_segments() {
        let length = u64::from(spec.length);
        metadata_segment_bytes = metadata_segment_bytes
            .checked_add(length)
            .ok_or_else(|| VortexFormatError::Seal("metadata segment byte overflow".to_owned()))?;
        records.push((spec.offset, length, make_metadata_segment_record(key, spec)));
    }

    Ok(CollectedExtents {
        records,
        layout_segment_bytes,
        metadata_segment_bytes,
        unreferenced_segment_bytes,
        has_pco,
        observed_encodings,
    })
}

/// Verifies disjointness of all physical extents and computes exact padding
/// and footer reconciliation totals against `file_size`.
fn reconcile_extents(
    label: &str,
    footer: &Footer,
    file_size: u64,
    extents: &mut CollectedExtents,
) -> Result<FileReconciliation, VortexFormatError> {
    extents
        .records
        .sort_by_key(|(offset, length, _)| (*offset, *length));
    let mut cursor = 0_u64;
    let mut header_and_padding_bytes = 0_u64;
    for &(offset, length, ref rec) in &extents.records {
        if offset < cursor {
            return Err(VortexFormatError::Seal(format!(
                "overlapping or double-counted physical extent in {label}: offset {offset} < previous end {cursor} (segment {:?}, key {:?})",
                rec.segment_id, rec.metadata_key
            )));
        }
        header_and_padding_bytes = header_and_padding_bytes
            .checked_add(offset - cursor)
            .ok_or_else(|| VortexFormatError::Seal("padding byte overflow".to_owned()))?;
        cursor = offset
            .checked_add(length)
            .ok_or_else(|| VortexFormatError::Seal("extent end overflow".to_owned()))?;
    }
    if cursor > file_size {
        return Err(VortexFormatError::Seal(format!(
            "physical extents end at {cursor} beyond file_size {file_size} in {label}"
        )));
    }
    let segments_end = footer.segments_end().unwrap_or(cursor);
    if segments_end < cursor || segments_end > file_size {
        return Err(VortexFormatError::Seal(format!(
            "invalid segments_end {segments_end} for cursor {cursor} and file_size {file_size} in {label}"
        )));
    }
    header_and_padding_bytes = header_and_padding_bytes
        .checked_add(segments_end - cursor)
        .ok_or_else(|| VortexFormatError::Seal("trailing padding overflow".to_owned()))?;
    let footer_and_postscript_bytes = file_size - segments_end;
    let reconciled_total = extents
        .layout_segment_bytes
        .checked_add(extents.metadata_segment_bytes)
        .and_then(|v| v.checked_add(extents.unreferenced_segment_bytes))
        .and_then(|v| v.checked_add(header_and_padding_bytes))
        .and_then(|v| v.checked_add(footer_and_postscript_bytes))
        .ok_or_else(|| VortexFormatError::Seal("reconciled total overflow".to_owned()))?;
    Ok(FileReconciliation {
        file_size,
        layout_segment_bytes: extents.layout_segment_bytes,
        metadata_segment_bytes: extents.metadata_segment_bytes,
        unreferenced_segment_bytes: extents.unreferenced_segment_bytes,
        header_and_padding_bytes,
        footer_and_postscript_bytes,
        reconciled_total,
    })
}

/// Core physical census engine shared by path, buffer, and footer-only entry points.
fn census_vortex_footer(
    label: &str,
    footer: &Footer,
    file_size: u64,
    session: Option<&VortexSession>,
    source: &mut SegmentBytesSource<'_>,
) -> Result<FilePhysicalCensus, VortexFormatError> {
    let compressed_sizes = footer
        .compressed_field_sizes()
        .map_err(VortexFormatError::Vortex)?;
    let LayoutAttribution {
        mut attribution,
        field_rows,
        field_paths_seen,
    } = attribute_layout_segments(footer)?;
    let mut extents = collect_physical_extents(footer, &mut attribution, session, source)?;
    if extents.layout_segment_bytes != compressed_sizes.total() {
        return Err(VortexFormatError::Seal(format!(
            "layout segment bytes {} disagree with CompressedFieldSizes::total() {}",
            extents.layout_segment_bytes,
            compressed_sizes.total()
        )));
    }
    let reconciliation = reconcile_extents(label, footer, file_size, &mut extents)?;

    let mut fields: BTreeMap<String, FieldPhysicalCensus> = BTreeMap::new();
    for path in field_paths_seen {
        if !path.is_empty() {
            fields
                .entry(path.clone())
                .or_insert_with(|| FieldPhysicalCensus {
                    field_path: path.clone(),
                    logical_rows: field_rows.get(&path).copied().unwrap_or(0),
                    ..FieldPhysicalCensus::default()
                });
        }
    }
    for (names, bytes) in leaf_sizes(footer) {
        let dotted = names.join(".");
        if let Some(entry) = fields.get_mut(&dotted) {
            entry.uncompressed_stat_bytes = Some(
                entry
                    .uncompressed_stat_bytes
                    .unwrap_or(0)
                    .saturating_add(bytes),
            );
        }
    }

    let mut segments_out = Vec::with_capacity(extents.records.len());
    for (_, _, rec) in extents.records {
        let is_layout_segment = rec.segment_id.is_some()
            && !matches!(&rec.role, SegmentRole::Other(s) if s == "unreferenced");
        if is_layout_segment {
            let entry =
                fields
                    .entry(rec.field_path.clone())
                    .or_insert_with(|| FieldPhysicalCensus {
                        field_path: rec.field_path.clone(),
                        logical_rows: field_rows
                            .get(&rec.field_path)
                            .copied()
                            .unwrap_or(rec.logical_rows),
                        ..FieldPhysicalCensus::default()
                    });
            entry.record_segment(&rec);
        }
        segments_out.push(rec);
    }

    let census = FilePhysicalCensus {
        path: label.to_owned(),
        logical_rows: footer.row_count(),
        reconciliation,
        fields,
        segments: segments_out,
        has_pco: extents.has_pco,
        observed_encodings: extents.observed_encodings,
    };
    census.validate_reconciliation()?;
    Ok(census)
}

/// Decoded inspection summary for one physical segment.
struct SegmentInspection {
    representation: String,
    encoding_ids: Vec<String>,
    width_bits: Option<u16>,
    primary_bytes: u64,
    wrapped_bytes: Option<u64>,
    validity_bytes: u64,
    has_pco: bool,
}

fn inspect_segment(
    spec: &SegmentSpec,
    layout_encoding: &str,
    flat_layout: Option<&LayoutRef>,
    session: Option<&VortexSession>,
    source: &mut SegmentBytesSource<'_>,
) -> Result<SegmentInspection, VortexFormatError> {
    let length = u64::from(spec.length);
    let Some(flat_ref) = flat_layout else {
        return Ok(SegmentInspection {
            representation: layout_encoding.to_owned(),
            encoding_ids: Vec::new(),
            width_bits: None,
            primary_bytes: length,
            wrapped_bytes: None,
            validity_bytes: 0,
            has_pco: false,
        });
    };
    let Some(flat) = flat_ref.as_opt::<Flat>() else {
        return Ok(SegmentInspection {
            representation: layout_encoding.to_owned(),
            encoding_ids: Vec::new(),
            width_bits: None,
            primary_bytes: length,
            wrapped_bytes: None,
            validity_bytes: 0,
            has_pco: false,
        });
    };

    let zstd_len = flat.zstd_uncompressed_len();
    let (primary_bytes, wrapped_bytes) = match zstd_len {
        Some(raw) => (raw, Some(length)),
        None => (length, None),
    };
    let wrapper_prefix = if zstd_len.is_some() {
        "zstd->"
    } else {
        "raw->"
    };

    let Some(session) = session else {
        return Ok(SegmentInspection {
            representation: format!("{wrapper_prefix}{layout_encoding}"),
            encoding_ids: Vec::new(),
            width_bits: None,
            primary_bytes,
            wrapped_bytes,
            validity_bytes: 0,
            has_pco: false,
        });
    };
    let Some(raw_bytes) = source.read_extent(spec.offset, length)? else {
        return Ok(SegmentInspection {
            representation: format!("{wrapper_prefix}{layout_encoding}"),
            encoding_ids: Vec::new(),
            width_bits: None,
            primary_bytes,
            wrapped_bytes,
            validity_bytes: 0,
            has_pco: false,
        });
    };

    let mut handle = BufferHandle::new_host(raw_bytes);
    let actual_wrapper_prefix = if let Some(raw_len) = zstd_len {
        let is_wzb2 = handle
            .as_host_opt()
            .is_some_and(|b| b.as_slice().starts_with(b"WZB2"));
        handle = zstd_unwrap_segment(handle, raw_len).map_err(VortexFormatError::Vortex)?;
        if is_wzb2 { "wzb2->" } else { "zstd->" }
    } else {
        "raw->"
    };
    let parts = if let Some(tree) = flat.array_tree().cloned() {
        SerializedArray::from_flatbuffer_and_segment(tree, handle)
            .map_err(VortexFormatError::Vortex)?
    } else {
        SerializedArray::try_from(handle).map_err(VortexFormatError::Vortex)?
    };
    let row_count = usize::try_from(flat.row_count()).map_err(|_| {
        VortexFormatError::Seal(format!(
            "flat segment row count {} overflows usize",
            flat.row_count()
        ))
    })?;
    let decoded = parts
        .decode(flat.dtype(), row_count, flat.array_ctx(), session)
        .map_err(VortexFormatError::Vortex)?;

    let mut encoding_ids = Vec::new();
    let mut width_bits = None;
    let mut validity_bytes = 0_u64;
    let mut has_pco = false;
    let tree_desc = walk_array_tree(
        &decoded,
        &mut encoding_ids,
        &mut width_bits,
        &mut validity_bytes,
        &mut has_pco,
    );

    Ok(SegmentInspection {
        representation: format!("{actual_wrapper_prefix}{tree_desc}"),
        encoding_ids,
        width_bits,
        primary_bytes,
        wrapped_bytes,
        validity_bytes,
        has_pco,
    })
}

/// Walks a lazily decoded Vortex [`ArrayRef`] tree to extract encoding IDs,
/// bit/byte width, validity buffer bytes, and Pco presence without executing
/// value decompression.
fn walk_array_tree(
    array: &ArrayRef,
    encoding_ids: &mut Vec<String>,
    width_bits: &mut Option<u16>,
    validity_bytes: &mut u64,
    has_pco: &mut bool,
) -> String {
    let enc = array.encoding_id().as_ref().to_owned();
    if enc.contains("pco") {
        *has_pco = true;
    }
    encoding_ids.push(enc.clone());

    let local_width: Option<u16> = if let Some(bp) = array.as_opt::<BitPacked>() {
        match bp.bit_widths() {
            BitWidthsView::Global(w) => Some(u16::from(w)),
            BitWidthsView::Blocked(_) => None,
        }
    } else if let Some(bc) = array.as_opt::<ByteCodes>() {
        // Walk exact 8,192-row ByteCodes block headers; report uniform bit width
        // when every block shares one width, else `None`.
        let host = bc.buffer().as_host();
        let raw = host.as_slice();
        let mut pos = 0_usize;
        let mut rem = bc.len();
        let mut uniform: Option<u8> = None;
        let mut mixed = false;
        while rem > 0 && pos + 8 <= raw.len() {
            let rows = rem.min(8_192);
            let w_bits = raw[pos + 4];
            if let Some(prev) = uniform {
                if prev != w_bits {
                    mixed = true;
                    break;
                }
            } else {
                uniform = Some(w_bits);
            }
            let step = 8 + rows * usize::from(w_bits / 8);
            pos = pos.saturating_add(step);
            rem -= rows;
        }
        (!mixed).then_some(uniform).flatten().map(u16::from)
    } else if let Some(bf) = array.as_opt::<ByteFor>() {
        Some(u16::from(bf.data().width()) * 8)
    } else if let Some(df) = array.as_opt::<DeltaFor>() {
        // Read exact per-frame widths from DeltaFor frame headers; report
        // uniform bit width when every frame shares one width, else `None`.
        let host = df.data().buffer().as_host();
        let raw = host.as_slice();
        let mut uniform: Option<u8> = None;
        let mut mixed = false;
        for &fs in df.data().frame_starts() {
            if let Some(&w) = raw.get(fs + 8) {
                if let Some(prev) = uniform {
                    if prev != w {
                        mixed = true;
                        break;
                    }
                } else {
                    uniform = Some(w);
                }
            }
        }
        (!mixed)
            .then_some(uniform)
            .flatten()
            .map(|w| u16::from(w) * 8)
    } else if let Some(prim) = array.as_opt::<Primitive>() {
        u16::try_from(prim.ptype().byte_width() * 8).ok()
    } else {
        None
    };
    if (width_bits.is_none()
        || array.as_opt::<BitPacked>().is_some()
        || array.as_opt::<ByteCodes>().is_some()
        || array.as_opt::<ByteFor>().is_some()
        || array.as_opt::<DeltaFor>().is_some())
        && let Some(w) = local_width
    {
        *width_bits = Some(w);
    }

    let mut child_descs = Vec::new();
    for (name, child) in array.named_children() {
        if name == "validity" {
            *validity_bytes = validity_bytes.saturating_add(array_buffer_bytes(&child));
        } else {
            child_descs.push(walk_array_tree(
                &child,
                encoding_ids,
                width_bits,
                validity_bytes,
                has_pco,
            ));
        }
    }

    let mut label = enc;
    if let Some(w) = local_width {
        let _ = write!(label, "[w={w}b]");
    }
    if !child_descs.is_empty() {
        let _ = write!(label, "({})", child_descs.join(","));
    }
    label
}

/// Sums the raw buffer lengths owned by `array` and its descendants.
fn array_buffer_bytes(array: &ArrayRef) -> u64 {
    let own: u64 = array.buffers().into_iter().map(|b| b.len() as u64).sum();
    let children: u64 = array
        .children()
        .into_iter()
        .map(|c| array_buffer_bytes(&c))
        .sum();
    own.saturating_add(children)
}

fn classify_layout_role(layout_encoding: &str, inherited: &SegmentRole) -> SegmentRole {
    if layout_encoding.starts_with("wyrd.bloom") || layout_encoding.starts_with("wyrd.auto_bloom") {
        SegmentRole::Bloom
    } else if layout_encoding.starts_with("wyrd.ndv") {
        SegmentRole::Other("ndv_hll".to_owned())
    } else if layout_encoding.starts_with("wyrd.variant") {
        SegmentRole::Variant
    } else {
        inherited.clone()
    }
}

fn classify_auxiliary_role(aux_name: &str, parent: &SegmentRole) -> SegmentRole {
    match aux_name {
        "zones" => SegmentRole::ZoneStats,
        "codes" => SegmentRole::DictCodes,
        "values" => SegmentRole::DictValues,
        "index" => SegmentRole::DictIndex,
        "validity" => SegmentRole::Validity,
        "bloom" => SegmentRole::Bloom,
        other if matches!(parent, SegmentRole::Values) => SegmentRole::Other(other.to_owned()),
        _ => parent.clone(),
    }
}

fn format_field_path(path: &FieldPath) -> String {
    field_names(path).join(".")
}

fn common_prefix(left: &FieldPath, right: &FieldPath) -> FieldPath {
    left.parts()
        .iter()
        .zip(right.parts())
        .take_while(|(l, r)| l == r)
        .map(|(l, _)| l.clone())
        .collect::<Vec<Field>>()
        .into()
}

/// Resolves an Iceberg `file://` or relative manifest/data path under `storage_dir`.
fn resolve_local_iceberg_path(uri: &str, storage_dir: &Path, metadata_dir: &Path) -> PathBuf {
    if let Some(rest) = uri.strip_prefix("file://") {
        return PathBuf::from(rest);
    }
    let p = Path::new(uri);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let from_storage = storage_dir.join(p);
    if from_storage.exists() {
        from_storage
    } else {
        metadata_dir.join(p)
    }
}

/// Discovers live `.vortex` data-file paths from the latest Iceberg metadata
/// JSON under `storage_dir`, or falls back to all `.vortex` files on disk when
/// no Iceberg metadata exists.
///
/// # Errors
///
/// Returns [`VortexFormatError`] if `storage_dir` cannot be traversed or any
/// present Iceberg metadata/manifest file cannot be parsed.
pub fn discover_live_vortex_paths(
    storage_dir: &Path,
) -> Result<BTreeSet<PathBuf>, VortexFormatError> {
    let mut metadata_files = Vec::new();
    let mut all_vortex = BTreeSet::new();
    let mut stack = vec![storage_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| VortexFormatError::Seal(format!("read_dir {}: {e}", dir.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| VortexFormatError::Seal(format!("read_dir entry: {e}")))?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) == Some("vortex") {
                all_vortex.insert(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".metadata.json"))
            {
                metadata_files.push(path);
            }
        }
    }
    if metadata_files.is_empty() {
        return Ok(all_vortex);
    }
    let mut latest: Option<(i64, i64, PathBuf, TableMetadata)> = None;
    for path in metadata_files {
        let bytes = fs::read(&path)
            .map_err(|e| VortexFormatError::Seal(format!("read {}: {e}", path.display())))?;
        let meta: TableMetadata = serde_json::from_slice(&bytes)
            .map_err(|e| VortexFormatError::Seal(format!("parse {}: {e}", path.display())))?;
        let key = (meta.last_updated_ms(), meta.last_sequence_number());
        if latest
            .as_ref()
            .is_none_or(|(u, s, p, _)| (key.0, key.1, path.as_path()) > (*u, *s, p.as_path()))
        {
            latest = Some((key.0, key.1, path, meta));
        }
    }
    let Some((_, _, meta_path, meta)) = latest else {
        return Ok(BTreeSet::new());
    };
    let Some(snap) = meta.current_snapshot() else {
        return Ok(BTreeSet::new());
    };
    let meta_dir = meta_path.parent().unwrap_or(storage_dir);
    let list_path = resolve_local_iceberg_path(snap.manifest_list(), storage_dir, meta_dir);
    let list_bytes = fs::read(&list_path)
        .map_err(|e| VortexFormatError::Seal(format!("read {}: {e}", list_path.display())))?;
    let list = ManifestList::parse_with_version(&list_bytes, meta.format_version())
        .map_err(|e| VortexFormatError::Seal(format!("parse manifest list: {e}")))?;
    let mut live = BTreeSet::new();
    for entry in list.entries() {
        let mpath = resolve_local_iceberg_path(&entry.manifest_path, storage_dir, meta_dir);
        let mbytes = fs::read(&mpath)
            .map_err(|e| VortexFormatError::Seal(format!("read {}: {e}", mpath.display())))?;
        let manifest = Manifest::parse_avro(&mbytes)
            .map_err(|e| VortexFormatError::Seal(format!("parse manifest: {e}")))?;
        for me in manifest.entries() {
            if me.status() == ManifestStatus::Deleted {
                continue;
            }
            let fp = resolve_local_iceberg_path(me.data_file().file_path(), storage_dir, meta_dir);
            if fp.extension().and_then(|e| e.to_str()) == Some("vortex") {
                live.insert(fs::canonicalize(&fp).unwrap_or(fp));
            }
        }
    }
    Ok(live)
}

/// Reconciles an entire local ClickBench warehouse (`storage_dir` + optional
/// `wyrd_dir`) against `live_vortex_paths`, verifying 100% byte accounting
/// across every live Vortex file, dead Vortex object, Parquet object, Iceberg
/// metadata file, directory entry, and `.wyrd` state tree.
///
/// # Errors
///
/// Returns [`VortexFormatError`] if any file cannot be traversed/inspected or
/// if any byte fails reconciliation.
pub fn census_warehouse(
    storage_dir: &Path,
    wyrd_dir: Option<&Path>,
    live_vortex_paths: &BTreeSet<std::path::PathBuf>,
    session: &VortexSession,
) -> Result<WarehousePhysicalCensus, VortexFormatError> {
    let mut warehouse = WarehousePhysicalCensus::default();
    let storage_tree_bytes =
        walk_and_classify_storage(storage_dir, live_vortex_paths, session, &mut warehouse)?;
    let wyrd_state_bytes = match wyrd_dir {
        Some(dir) => measure_tree_bytes(dir)?,
        None => 0,
    };
    warehouse.wyrd_state_bytes = wyrd_state_bytes;
    warehouse.total_disk_bytes = storage_tree_bytes
        .checked_add(wyrd_state_bytes)
        .ok_or_else(|| VortexFormatError::Seal("warehouse total_disk_bytes overflow".to_owned()))?;
    warehouse.reconciled_total_disk_bytes = warehouse
        .live_vortex_bytes
        .checked_add(warehouse.dead_vortex_bytes)
        .and_then(|v| v.checked_add(warehouse.parquet_bytes))
        .and_then(|v| v.checked_add(warehouse.iceberg_metadata_bytes))
        .and_then(|v| v.checked_add(warehouse.other_storage_file_bytes))
        .and_then(|v| v.checked_add(warehouse.storage_dir_entry_bytes))
        .and_then(|v| v.checked_add(warehouse.wyrd_state_bytes))
        .ok_or_else(|| VortexFormatError::Seal("warehouse reconciled_total overflow".to_owned()))?;
    warehouse.validate_reconciliation()?;
    Ok(warehouse)
}

fn walk_and_classify_storage(
    storage_dir: &Path,
    live_vortex_paths: &BTreeSet<std::path::PathBuf>,
    session: &VortexSession,
    warehouse: &mut WarehousePhysicalCensus,
) -> Result<u64, VortexFormatError> {
    let root_meta = match fs::symlink_metadata(storage_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(VortexFormatError::Seal(format!(
                "stat {}: {e}",
                storage_dir.display()
            )));
        }
    };
    let mut tree_total = root_meta.len();
    if root_meta.is_dir() {
        warehouse.storage_dir_entry_bytes += root_meta.len();
    } else {
        warehouse.other_storage_file_bytes += root_meta.len();
        return Ok(tree_total);
    }

    let mut stack = vec![storage_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| VortexFormatError::Seal(format!("read_dir {}: {e}", dir.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| VortexFormatError::Seal(format!("read_dir entry: {e}")))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| VortexFormatError::Seal(format!("stat {}: {e}", path.display())))?;
            let len = meta.len();
            tree_total = tree_total
                .checked_add(len)
                .ok_or_else(|| VortexFormatError::Seal("storage tree bytes overflow".to_owned()))?;
            if meta.is_dir() {
                warehouse.storage_dir_entry_bytes += len;
                stack.push(path);
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str());
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            match ext {
                Some("vortex") => {
                    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if live_vortex_paths.contains(&path) || live_vortex_paths.contains(&canonical) {
                        let file_census = census_vortex_file_path(&path, session)?;
                        warehouse.live_vortex_files += 1;
                        warehouse.total_logical_rows += file_census.logical_rows;
                        warehouse.live_vortex_bytes += file_census.reconciliation.file_size;
                        warehouse
                            .vortex_reconciliation
                            .merge_from(&file_census.reconciliation);
                        warehouse.has_pco |= file_census.has_pco;
                        warehouse
                            .observed_encodings
                            .extend(file_census.observed_encodings);
                        for (field_name, field_census) in file_census.fields {
                            warehouse
                                .fields
                                .entry(field_name.clone())
                                .or_insert_with(|| FieldPhysicalCensus {
                                    field_path: field_name,
                                    ..FieldPhysicalCensus::default()
                                })
                                .merge_from(&field_census);
                        }
                    } else {
                        warehouse.dead_vortex_bytes += len;
                    }
                }
                Some("parquet") => {
                    warehouse.parquet_bytes += len;
                }
                Some("avro") => {
                    warehouse.iceberg_metadata_bytes += len;
                }
                _ if file_name.ends_with(".metadata.json") => {
                    warehouse.iceberg_metadata_bytes += len;
                }
                _ => {
                    warehouse.other_storage_file_bytes += len;
                }
            }
        }
    }
    Ok(tree_total)
}

fn measure_tree_bytes(dir: &Path) -> Result<u64, VortexFormatError> {
    let root_meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(VortexFormatError::Seal(format!(
                "stat {}: {e}",
                dir.display()
            )));
        }
    };
    let mut total = root_meta.len();
    if !root_meta.is_dir() {
        return Ok(total);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries = fs::read_dir(&cur)
            .map_err(|e| VortexFormatError::Seal(format!("read_dir {}: {e}", cur.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| VortexFormatError::Seal(format!("read_dir entry: {e}")))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| VortexFormatError::Seal(format!("stat {}: {e}", path.display())))?;
            total = total
                .checked_add(meta.len())
                .ok_or_else(|| VortexFormatError::Seal("tree bytes overflow".to_owned()))?;
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, StringArray, StructArray};
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use arrow::record_batch::RecordBatch;
    use vortex::array::dtype::{DType, Nullability, PType};
    use vortex::file::{Footer, SegmentSpec};
    use vortex::layout::LayoutRef;
    use vortex::layout::layouts::flat::FlatLayout;
    use vortex::layout::layouts::struct_::StructLayout;
    use vortex::layout::segments::SegmentId;
    use vortex::session::registry::ReadContext;
    use wyrd_spec::DataTenantId;

    use super::*;
    use crate::vortex::{
        BifrostVortexWriter, VortexCompressionPreset, VortexWriterOptions, bifrost_process_session,
    };

    /// Real Bifrost Vortex file with primitive, string dictionary, and nested
    /// struct columns reconciles 100% of its file size with zero unexplained
    /// bytes, zero Pco, and exact field attribution matching
    /// `CompressedFieldSizes`.
    #[test]
    fn census_reconciles_nested_fields_padding_and_metadata_exactly() {
        let nested_fields = Fields::from(vec![
            Field::new("inner_id", DataType::Int64, true),
            Field::new("inner_tag", DataType::Utf8, true),
        ]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("ts", DataType::Int64, false),
            Field::new("label", DataType::Utf8, true),
            Field::new("nested", DataType::Struct(nested_fields.clone()), true),
        ]));
        let n = 4096_usize;
        let n_i64 = i64::try_from(n).expect("n fits i64");
        let ts = Arc::new(Int64Array::from_iter_values(
            (0..n_i64).map(|i| 1_700_000_000 + i),
        ));
        let labels = Arc::new(StringArray::from_iter((0..n).map(|i| {
            if i % 17 == 0 {
                None
            } else {
                Some(format!("category_{}", i % 12))
            }
        })));
        let inner_id = Arc::new(Int64Array::from_iter_values((0..n_i64).map(|i| i * 3)));
        let inner_tag = Arc::new(StringArray::from_iter(
            (0..n).map(|i| Some(format!("tag_{}", i % 5))),
        ));
        let nested = Arc::new(
            StructArray::try_new(nested_fields, vec![inner_id, inner_tag], None)
                .expect("build struct"),
        );
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ts, labels, nested])
            .expect("build batch");

        let opts = VortexWriterOptions {
            compression_preset: Some(VortexCompressionPreset::Balanced),
            ..VortexWriterOptions::default()
        };
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            &schema,
            "s3://census/in-memory.vortex",
            opts,
        )
        .expect("writer");
        writer.write(&batch).expect("write");
        let tenant = DataTenantId::new_v7();
        let (_summary, _seal, bytes) = writer.finish(tenant, None).expect("finish");

        let census = census_vortex_buffer("in-memory.vortex", &bytes, &bifrost_process_session())
            .expect("census");
        assert_eq!(census.logical_rows, n as u64);
        assert_eq!(census.reconciliation.file_size, bytes.len() as u64);
        assert_eq!(census.reconciliation.unexplained_bytes(), 0);
        assert!(census.reconciliation.header_and_padding_bytes >= 4);
        assert!(census.reconciliation.footer_and_postscript_bytes > 0);
        assert!(census.reconciliation.metadata_segment_bytes > 0);
        assert!(!census.has_pco);
        assert!(census.fields.contains_key("ts"));
        assert!(census.fields.contains_key("label"));
        assert!(census.fields.contains_key("nested.inner_id"));
        assert!(census.fields.contains_key("nested.inner_tag"));
        assert!(census.fields["ts"].stored_bytes > 0);
        assert!(census.fields["nested.inner_id"].stored_bytes > 0);
        // Sum of all direct field stored bytes equals layout_segment_bytes exactly.
        let field_sum: u64 = census.fields.values().map(|f| f.stored_bytes).sum();
        assert_eq!(field_sum, census.reconciliation.layout_segment_bytes);
    }

    /// A segment referenced by two sibling fields is attributed once to their
    /// longest common ancestor (`shared = true`) and never double-counted.
    #[test]
    fn census_attributes_shared_segment_once_to_common_ancestor() {
        let ctx = ReadContext::new(Arc::from([]));
        let child_dtype = DType::Primitive(PType::I64, Nullability::NonNullable);
        let shared_seg = SegmentId::from(0_u32);
        let a: LayoutRef =
            FlatLayout::new(10, child_dtype.clone(), shared_seg, ctx.clone()).into_layout();
        let b: LayoutRef =
            FlatLayout::new(10, child_dtype.clone(), shared_seg, ctx.clone()).into_layout();
        let struct_dtype = DType::struct_(
            [("a", child_dtype.clone()), ("b", child_dtype)],
            Nullability::NonNullable,
        );
        let root = StructLayout::new(10, struct_dtype, vec![a, b]).into_layout();
        let segments: Arc<[SegmentSpec]> = Arc::from([SegmentSpec {
            offset: 8,
            length: 128,
            alignment: vortex::buffer::Alignment::new(8),
        }]);
        let footer = Footer::new(root, segments, None, ctx);
        let census = census_vortex_footer_only("shared.vortex", &footer, 256).expect("census");
        assert_eq!(census.reconciliation.layout_segment_bytes, 128);
        assert_eq!(census.reconciliation.header_and_padding_bytes, 8);
        assert_eq!(census.reconciliation.footer_and_postscript_bytes, 120);
        assert_eq!(census.reconciliation.unexplained_bytes(), 0);
        assert_eq!(census.fields["a"].stored_bytes, 0);
        assert_eq!(census.fields["b"].stored_bytes, 0);
        assert_eq!(census.fields[""].shared_segment_bytes, 128);
        assert_eq!(census.segments.len(), 1);
        assert!(census.segments[0].shared);
        assert_eq!(census.segments[0].referenced_fields, vec!["a", "b"]);
    }

    /// Overlapping/duplicate physical extents (deliberate double-counting) are
    /// rejected fail-closed by reconciliation.
    #[test]
    fn census_rejects_overlapping_or_double_counted_extents() {
        let ctx = ReadContext::new(Arc::from([]));
        let child_dtype = DType::Primitive(PType::I64, Nullability::NonNullable);
        let a: LayoutRef =
            FlatLayout::new(10, child_dtype.clone(), SegmentId::from(0_u32), ctx.clone())
                .into_layout();
        let b: LayoutRef =
            FlatLayout::new(10, child_dtype.clone(), SegmentId::from(1_u32), ctx.clone())
                .into_layout();
        let struct_dtype = DType::struct_(
            [("a", child_dtype.clone()), ("b", child_dtype)],
            Nullability::NonNullable,
        );
        let root = StructLayout::new(10, struct_dtype, vec![a, b]).into_layout();
        // Deliberately overlap segment 1 inside segment 0 (offset 64 < 8 + 128).
        let segments: Arc<[SegmentSpec]> = Arc::from([
            SegmentSpec {
                offset: 8,
                length: 128,
                alignment: vortex::buffer::Alignment::new(8),
            },
            SegmentSpec {
                offset: 64,
                length: 128,
                alignment: vortex::buffer::Alignment::new(8),
            },
        ]);
        let footer = Footer::new(root, segments, None, ctx);
        let err = census_vortex_footer_only("overlap.vortex", &footer, 512)
            .expect_err("overlapping extents must be rejected");
        assert!(
            err.to_string().contains("overlapping or double-counted"),
            "{err}"
        );
    }
}
