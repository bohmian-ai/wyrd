//! Self-contained encoded history archive and independent reopen/decode/occurrence readers.
//!
//! [`EncodedHistory::encode`] encodes a batch's histories using [`HistoryRegion`]'s builder,
//! rollover, and retry mechanics, sealing each completed region into [`SealedRegionBytes`] and
//! writing only uncommitted/canonical rows, a minimal null-validity bitmap, and the archive
//! directory into a single byte buffer retained against `work.output` with zero retained Arrow
//! handles or `Store`/`Builder` state.
//!
//! [`ReopenedHistory::open`] reopens the archive solely from `&[u8]` and the retained
//! [`HistoryBinding`], charging its parsed region directory and temporary read/decode scratch to
//! `work.grant` without disturbing `work.output`.

use std::ops::Range;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, RecordBatch, StructArray};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer};
use arrow::datatypes::SchemaRef;

use super::binding::{HistoryBinding, LogicalField};
use super::decode::Output;
use super::encode::encode_regions;
use super::format::{
    RegionWalk, ReopenedRegion, SealOutcome, SealedRegionBytes, binding_encoded_len,
    encode_binding_into, seal_region, u32_at, u64_at, validate_encoded_binding,
};
use super::json::Unescape;
use super::plan::{Form, Kind, Messages, Plan, Stop, TextRef, history_fields_for};
use super::region::Span;
use super::work::{Charge, HistoryWork, TrackedVec};
use super::{HistoryError, NodeId, Occurrence, PartId};

/// Magic header identifying an encoded history archive (`WYHA`).
const ARCHIVE_MAGIC: &[u8; 4] = b"WYHA";
/// Current archive format version.
const ARCHIVE_VERSION: u32 = 1;
/// Fixed archive header size in bytes.
const ARCHIVE_HEADER_BYTES: usize = 53;
/// Region directory entry size in bytes (`offset: u32, len: u32`).
const REGION_DIR_ENTRY_BYTES: usize = 8;
/// Canonical row directory entry size in bytes (`row_index: u64, meta_off/len: u32*2, value_off/len: u32*2`).
const CANONICAL_ROW_BYTES: usize = 24;

/// Non-bound columns and target schema held separately from the encoded history archive.
#[derive(Clone, Debug)]
pub struct UnrelatedColumns {
    /// Target Arrow schema of the complete batch.
    schema: SchemaRef,
    /// Every column of the batch except the bound history Variant column, in schema order.
    columns: Vec<ArrayRef>,
    /// Row count when known from the columns or source batch.
    expected_rows: Option<usize>,
}

impl UnrelatedColumns {
    /// Retain every column of `batch` except the Variant column resolved by `binding`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `binding` cannot resolve a valid Variant storage
    /// column in `batch`.
    pub fn from_batch_without(
        batch: &RecordBatch,
        binding: &HistoryBinding,
    ) -> Result<Self, HistoryError> {
        let bound = binding.resolve_column(batch)?;
        let columns = batch
            .columns()
            .iter()
            .enumerate()
            .filter(|&(idx, _)| idx != bound.index)
            .map(|(_, col)| Arc::clone(col))
            .collect();
        Ok(Self {
            schema: batch.schema(),
            columns,
            expected_rows: Some(batch.num_rows()),
        })
    }

    /// Construct unrelated columns from a target `schema` and the `N - 1` non-bound `columns`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `columns.len() + 1 != schema.fields().len()` or
    /// when `columns` have mismatched row counts.
    pub fn new(schema: SchemaRef, columns: Vec<ArrayRef>) -> Result<Self, HistoryError> {
        if columns.len() + 1 != schema.fields().len() {
            return Err(HistoryError::Input {
                detail: "unrelated columns count does not match schema minus bound column",
            });
        }
        let expected_rows = columns.first().map(Array::len);
        if let Some(rows) = expected_rows
            && columns.iter().any(|col| col.len() != rows)
        {
            return Err(HistoryError::Input {
                detail: "unrelated columns have mismatched row counts",
            });
        }
        Ok(Self {
            schema,
            columns,
            expected_rows,
        })
    }

    /// Target schema of the batch.
    #[must_use]
    pub const fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// Unrelated columns in schema order (omitting the bound column).
    #[must_use]
    pub fn columns(&self) -> &[ArrayRef] {
        &self.columns
    }

    /// Validate `self` against `binding`, `effective_field_id`, and `rows`, returning
    /// `(bound_index, bound_fields)`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column count, row counts, `binding` /
    /// `effective_field_id` resolution, or column data types do not match `self.schema`.
    fn resolve_for_decode(
        &self,
        binding: &HistoryBinding,
        effective_field_id: Option<i32>,
        rows: usize,
    ) -> Result<(usize, arrow::datatypes::Fields), HistoryError> {
        if self.columns.len() + 1 != self.schema.fields().len() {
            return Err(HistoryError::Input {
                detail: "unrelated columns count does not match schema minus bound column",
            });
        }
        if self.expected_rows.is_some_and(|r| r != rows)
            || self.columns.iter().any(|col| col.len() != rows)
        {
            return Err(HistoryError::Input {
                detail: "unrelated column row count does not match encoded history",
            });
        }
        let bound_index = binding.resolve_schema_index_with_id(&self.schema, effective_field_id)?;
        let arrow::datatypes::DataType::Struct(bound_fields) =
            self.schema.field(bound_index).data_type()
        else {
            return Err(HistoryError::Input {
                detail: "bound column in schema is not Variant storage",
            });
        };
        let mut col_iter = self.columns.iter();
        for (schema_idx, field) in self.schema.fields().iter().enumerate() {
            if schema_idx == bound_index {
                continue;
            }
            let Some(col) = col_iter.next() else {
                return Err(HistoryError::Input {
                    detail: "unrelated columns missing entry",
                });
            };
            if !col.data_type().equals_datatype(field.data_type()) {
                return Err(HistoryError::Input {
                    detail: "unrelated column type does not match target schema",
                });
            }
        }
        Ok((bound_index, bound_fields.clone()))
    }
}

/// Self-contained encoded history archive bytes retained against `HistoryWork::output`.
///
/// Holds zero Arrow handles, zero `RecordBatch` references, and zero in-memory `Store`/`Builder`
/// allocations. Dropping `EncodedHistory` (or calling [`Self::into_raw_bytes`]) releases its
/// output budget reservation.
#[derive(Debug)]
pub struct EncodedHistory {
    /// Complete archive buffer.
    bytes: TrackedVec<u8>,
    /// Required output budget charge covering `bytes`.
    _charge: Charge,
}

impl EncodedHistory {
    /// Encode the bound histories of `batch` into a single independent byte archive.
    ///
    /// Completed regions are sealed into [`SealedRegionBytes`] against `work.output` as optional
    /// output; if an optional region seal is refused, that region is dropped with all charges
    /// released and its rows fall back to canonical. If final archive assembly hits output refusal
    /// while optional sealed regions remain live, those optional regions are dropped and canonical
    /// archive assembly is retried once. Only when required canonical storage itself cannot fit on
    /// `work.output` does this fail with [`HistoryError::Resource`], leaving all charges at zero.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `binding` fails to resolve on `batch`,
    /// [`HistoryError::Cancelled`] when cancelled (propagated without entering canonical fallback),
    /// and [`HistoryError::Resource`] when required canonical write output admission fails.
    pub fn encode(
        batch: &RecordBatch,
        binding: &HistoryBinding,
        work: &mut HistoryWork,
    ) -> Result<Self, HistoryError> {
        let encoded = encode_regions(
            batch,
            binding,
            work,
            |builder, region_binding, field_id, work, regions, dir, parts| match seal_region(
                builder,
                region_binding,
                field_id,
                work,
                parts,
            )? {
                SealOutcome::Sealed(sealed) => Ok(regions.push(dir, sealed).is_ok()),
                SealOutcome::Refused => Ok(false),
            },
        )?;

        let total_rows = batch.num_rows();
        let effective_field_id = encoded.resolved_field_id;
        let parts = encoded.parts;
        let bound = encoded.bound;
        let mut regions = encoded.regions;
        let mut directory = encoded.directory;

        let result = if regions.is_empty() {
            Self::assemble_archive(
                total_rows,
                &bound,
                binding,
                effective_field_id,
                &[],
                work,
                parts,
            )
        } else {
            match Self::assemble_archive(
                total_rows,
                &bound,
                binding,
                effective_field_id,
                &regions,
                work,
                parts,
            ) {
                Ok(archive) => Ok(archive),
                Err(HistoryError::Resource { .. }) => {
                    drop(regions);
                    drop(directory);
                    regions = TrackedVec::new();
                    directory = work.output_charge("history regions");
                    Self::assemble_archive(
                        total_rows,
                        &bound,
                        binding,
                        effective_field_id,
                        &[],
                        work,
                        parts,
                    )
                }
                Err(other) => Err(other),
            }
        };
        drop(regions);
        drop(directory);
        result
    }

    /// Assemble the self-contained archive buffer from sealed regions and remaining canonical rows.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] when cancellation fires during measurement, assembly, or
    /// publishing, and [`HistoryError::Resource`] when `work.output` refuses the required archive
    /// buffer allocation or any size overflows `u32`.
    fn assemble_archive(
        total_rows: usize,
        bound: &super::binding::BoundColumn<'_>,
        binding: &HistoryBinding,
        effective_field_id: Option<i32>,
        regions: &[SealedRegionBytes],
        work: &mut HistoryWork,
        parts: usize,
    ) -> Result<Self, HistoryError> {
        let (canonical_count, canonical_payloads_len) =
            measure_canonical(total_rows, bound, regions, work, parts)?;

        let binding_len = binding_encoded_len(binding).map_err(HistoryError::from)?;
        let nulls = bound.column.nulls();
        let (has_nulls, nulls_len) = match nulls {
            Some(_) => (1_u8, total_rows.div_ceil(8)),
            None => (0_u8, 0_usize),
        };
        let dir_len = regions
            .len()
            .checked_mul(REGION_DIR_ENTRY_BYTES)
            .ok_or(overflow_resource())?;
        let canonical_table_len = canonical_count
            .checked_mul(CANONICAL_ROW_BYTES)
            .ok_or(overflow_resource())?;
        let regions_total_len = regions.iter().try_fold(0_usize, |acc, r| {
            acc.checked_add(r.as_bytes().len())
                .ok_or_else(overflow_resource)
        })?;

        let binding_off = ARCHIVE_HEADER_BYTES
            .checked_add(dir_len)
            .ok_or(overflow_resource())?;
        let nulls_off = binding_off
            .checked_add(binding_len)
            .ok_or(overflow_resource())?;
        let canonical_table_off = nulls_off
            .checked_add(nulls_len)
            .ok_or(overflow_resource())?;
        let canonical_payloads_off = canonical_table_off
            .checked_add(canonical_table_len)
            .ok_or(overflow_resource())?;
        let regions_start = canonical_payloads_off
            .checked_add(canonical_payloads_len)
            .ok_or(overflow_resource())?;
        let total_len = regions_start
            .checked_add(regions_total_len)
            .ok_or(overflow_resource())?;

        // Validate all offsets fit u32 before admitting.
        let _ = u32::try_from(total_len).map_err(|_| overflow_resource())?;
        let total_rows_u64 = u64::try_from(total_rows).map_err(|_| overflow_resource())?;
        let region_count_u32 = to_u32_resource(regions.len())?;
        let nulls_off_u32 = to_u32_resource(nulls_off)?;
        let nulls_len_u32 = to_u32_resource(nulls_len)?;
        let canonical_count_u32 = to_u32_resource(canonical_count)?;
        let canonical_table_off_u32 = to_u32_resource(canonical_table_off)?;
        let canonical_payloads_off_u32 = to_u32_resource(canonical_payloads_off)?;
        let canonical_payloads_len_u32 = to_u32_resource(canonical_payloads_len)?;
        let binding_off_u32 = to_u32_resource(binding_off)?;
        let binding_len_u32 = to_u32_resource(binding_len)?;

        work.before_archive_assembly(parts)?;
        let mut charge = work.output_charge("history encoded archive");
        let mut out = TrackedVec::new();
        out.reserve_total(&mut charge, total_len)?;

        // Write fixed header (53 bytes).
        out.extend_from_slice(&mut charge, ARCHIVE_MAGIC)?;
        out.extend_from_slice(&mut charge, &ARCHIVE_VERSION.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &total_rows_u64.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &region_count_u32.to_le_bytes())?;
        out.push(&mut charge, has_nulls)?;
        out.extend_from_slice(&mut charge, &nulls_off_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &nulls_len_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &canonical_count_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &canonical_table_off_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &canonical_payloads_off_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &canonical_payloads_len_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &binding_off_u32.to_le_bytes())?;
        out.extend_from_slice(&mut charge, &binding_len_u32.to_le_bytes())?;

        // Write region directory.
        let mut region_cursor = regions_start;
        for region in regions {
            let off = to_u32_resource(region_cursor)?;
            let len = to_u32_resource(region.as_bytes().len())?;
            out.extend_from_slice(&mut charge, &off.to_le_bytes())?;
            out.extend_from_slice(&mut charge, &len.to_le_bytes())?;
            region_cursor += region.as_bytes().len();
        }

        // Write binding metadata.
        encode_binding_into(binding, effective_field_id, &mut out, &mut charge)?;

        // Write minimal null-validity bitmap if present.
        if let Some(nulls) = nulls {
            let start = out.len();
            out.extend_filled(&mut charge, nulls_len, 0)?;
            for row in 0..total_rows {
                if nulls.is_valid(row) {
                    out[start + row / 8] |= 1_u8 << (row % 8);
                }
            }
        }

        // Write canonical row table, then canonical payloads (never committed rows).
        write_canonical_sections(
            total_rows,
            bound,
            regions,
            &mut out,
            &mut charge,
            work,
            parts,
        )?;

        // Write sealed regions.
        for region in regions {
            work.check_cancelled(parts)?;
            out.extend_from_slice(&mut charge, region.as_bytes())?;
        }

        work.check_cancelled(parts)?;
        debug_assert_eq!(out.len(), total_len);
        Ok(Self {
            bytes: out,
            _charge: charge,
        })
    }

    /// Borrow the complete serialized archive bytes while keeping the output charge live.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Number of sealed regions in this archive.
    #[must_use]
    pub fn region_count(&self) -> usize {
        u32_at(&self.bytes, 16, 0, "region count")
            .ok()
            .and_then(|c| usize::try_from(c).ok())
            .unwrap_or(0)
    }

    /// Borrow the serialized bytes of sealed region `index`, if present.
    #[must_use]
    pub fn region_bytes(&self, index: usize) -> Option<&[u8]> {
        if index >= self.region_count() {
            return None;
        }
        let dir_at = ARCHIVE_HEADER_BYTES + index * REGION_DIR_ENTRY_BYTES;
        let off =
            usize::try_from(u32_at(&self.bytes, dir_at, index, "region offset").ok()?).ok()?;
        let len =
            usize::try_from(u32_at(&self.bytes, dir_at + 4, index, "region len").ok()?).ok()?;
        let end = off.checked_add(len)?;
        self.bytes.get(off..end)
    }

    /// Detach the raw archive bytes as an owned `Vec<u8>`, releasing the output charge on drop.
    #[must_use]
    pub fn into_raw_bytes(self) -> Vec<u8> {
        self.bytes.into_output()
    }
}

/// Decoded entry from the archive's canonical row table.
#[derive(Clone, Copy, Debug)]
struct CanonicalRowRecord {
    /// Original batch row index.
    index: usize,
    /// Offset of `metadata` inside `canonical_payloads`.
    meta_off: usize,
    /// Byte length of `metadata`.
    meta_len: usize,
    /// Offset of `value` inside `canonical_payloads`.
    value_off: usize,
    /// Byte length of `value`.
    value_len: usize,
}

/// Reopened view over an encoded history archive (`&[u8]` + retained [`HistoryBinding`]).
///
/// Independent of any Arrow handles, `RecordBatch`, builder, or live output buffer.
#[derive(Debug)]
pub struct ReopenedHistory<'a> {
    /// Borrowed archive byte buffer.
    bytes: &'a [u8],
    /// Retained binding validated against the archive header.
    binding: &'a HistoryBinding,
    /// Stamped `PARQUET:field_id` recorded in the archive header, if any.
    recorded_field_id: Option<i32>,
    /// Total row count of the encoded batch.
    rows: usize,
    /// Whether the bound Variant column has an explicit null-validity bitmap.
    has_nulls: bool,
    /// Byte range of the packed null-validity bitmap inside `bytes`.
    nulls_range: Range<usize>,
    /// Number of uncommitted/canonical rows stored in `canonical_table`.
    canonical_count: usize,
    /// Borrowed `canonical_table` slice.
    canonical_table: &'a [u8],
    /// Borrowed `canonical_payloads` slice.
    canonical_payloads: &'a [u8],
    /// Reopened sealed regions, charged to `work.grant` via `_charge`.
    regions: TrackedVec<ReopenedRegion<'a>>,
    /// Working grant charge covering `regions`.
    _charge: Charge,
}

impl<'a> ReopenedHistory<'a> {
    /// Open an archive purely from `bytes` and its retained `binding`.
    ///
    /// Releases any stale escaped-text allocation on `work` on entry, validates the header,
    /// encoded binding (with zero heap allocations), contiguous section boundaries, canonical
    /// packed payload partition, region directory, and complete disjoint `0..row_count` coverage
    /// before exposing any reader operations.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] when cancelled, [`HistoryError::Resource`] when
    /// `work.grant` cannot admit the parsed region directory, [`HistoryError::Input`] when
    /// `binding` differs from the archive's recorded binding, and [`HistoryError::Corrupt`] when
    /// the archive header, directory, any region header, packed partitions, or row coverage are
    /// invalid.
    pub fn open(
        bytes: &'a [u8],
        binding: &'a HistoryBinding,
        work: &mut HistoryWork,
    ) -> Result<Self, HistoryError> {
        work.release_escapes();
        work.check_cancelled(0)?;
        if bytes.len() < ARCHIVE_HEADER_BYTES {
            return Err(corrupt("truncated archive header"));
        }
        if &bytes[0..4] != ARCHIVE_MAGIC {
            return Err(corrupt("bad archive magic"));
        }
        if u32_at(bytes, 4, 0, "archive version")? != ARCHIVE_VERSION {
            return Err(corrupt("unsupported archive version"));
        }
        let rows = usize::try_from(u64_at(bytes, 8, 0, "archive rows")?)
            .map_err(|_| corrupt("archive rows"))?;
        let region_count = usize::try_from(u32_at(bytes, 16, 0, "region count")?)
            .map_err(|_| corrupt("region count"))?;
        let has_nulls = match bytes[20] {
            0 => false,
            1 => true,
            _ => return Err(corrupt("null flag")),
        };
        let nulls_off = usize::try_from(u32_at(bytes, 21, 0, "nulls off")?)
            .map_err(|_| corrupt("nulls off"))?;
        let nulls_len = usize::try_from(u32_at(bytes, 25, 0, "nulls len")?)
            .map_err(|_| corrupt("nulls len"))?;
        let canonical_count = usize::try_from(u32_at(bytes, 29, 0, "canonical count")?)
            .map_err(|_| corrupt("canonical count"))?;
        let canonical_table_off = usize::try_from(u32_at(bytes, 33, 0, "canonical table off")?)
            .map_err(|_| corrupt("canonical table off"))?;
        let canonical_payloads_off =
            usize::try_from(u32_at(bytes, 37, 0, "canonical payloads off")?)
                .map_err(|_| corrupt("canonical payloads off"))?;
        let canonical_payloads_len =
            usize::try_from(u32_at(bytes, 41, 0, "canonical payloads len")?)
                .map_err(|_| corrupt("canonical payloads len"))?;
        let binding_off = usize::try_from(u32_at(bytes, 45, 0, "binding off")?)
            .map_err(|_| corrupt("binding off"))?;
        let binding_len = usize::try_from(u32_at(bytes, 49, 0, "binding len")?)
            .map_err(|_| corrupt("binding len"))?;

        let dir_len = region_count
            .checked_mul(REGION_DIR_ENTRY_BYTES)
            .ok_or_else(|| corrupt("region directory overflow"))?;
        let dir_end = ARCHIVE_HEADER_BYTES
            .checked_add(dir_len)
            .ok_or_else(|| corrupt("region directory overflow"))?;
        if dir_end > bytes.len() {
            return Err(corrupt("truncated region directory"));
        }

        let binding_end = binding_off
            .checked_add(binding_len)
            .ok_or_else(|| corrupt("binding overflow"))?;
        if binding_off != dir_end || binding_end > bytes.len() {
            return Err(corrupt("binding bounds"));
        }
        let recorded_field_id =
            validate_encoded_binding(&bytes[binding_off..binding_end], binding, 0)?;

        let expected_nulls_len = if has_nulls { rows.div_ceil(8) } else { 0 };
        if nulls_len != expected_nulls_len {
            return Err(corrupt("null bitmap length"));
        }
        let nulls_end = nulls_off
            .checked_add(nulls_len)
            .ok_or_else(|| corrupt("null bitmap overflow"))?;
        if nulls_off != binding_end || nulls_end > bytes.len() {
            return Err(corrupt("null bitmap bounds"));
        }

        let canonical_table_len = canonical_count
            .checked_mul(CANONICAL_ROW_BYTES)
            .ok_or_else(|| corrupt("canonical table overflow"))?;
        let canonical_table_end = canonical_table_off
            .checked_add(canonical_table_len)
            .ok_or_else(|| corrupt("canonical table overflow"))?;
        if canonical_table_off != nulls_end || canonical_table_end > bytes.len() {
            return Err(corrupt("canonical table bounds"));
        }

        let canonical_payloads_end = canonical_payloads_off
            .checked_add(canonical_payloads_len)
            .ok_or_else(|| corrupt("canonical payloads overflow"))?;
        if canonical_payloads_off != canonical_table_end || canonical_payloads_end > bytes.len() {
            return Err(corrupt("canonical payloads bounds"));
        }

        let canonical_table = &bytes[canonical_table_off..canonical_table_end];
        let canonical_payloads = &bytes[canonical_payloads_off..canonical_payloads_end];
        validate_canonical_partition(canonical_count, canonical_table, canonical_payloads, rows)?;

        let mut region_cursor = canonical_payloads_end;
        for idx in 0..region_count {
            let entry_at = ARCHIVE_HEADER_BYTES + idx * REGION_DIR_ENTRY_BYTES;
            let off = usize::try_from(u32_at(bytes, entry_at, idx, "region offset")?)
                .map_err(|_| corrupt("region offset"))?;
            let len = usize::try_from(u32_at(bytes, entry_at + 4, idx, "region len")?)
                .map_err(|_| corrupt("region len"))?;
            let end = off
                .checked_add(len)
                .ok_or_else(|| corrupt("region bounds overflow"))?;
            if off != region_cursor || end > bytes.len() {
                return Err(corrupt("region bounds"));
            }
            region_cursor = end;
        }
        if region_cursor != bytes.len() {
            return Err(corrupt("trailing bytes after archive regions"));
        }

        let mut charge = work.charge("history reopen directory");
        let mut regions = TrackedVec::new();
        regions.reserve_total(&mut charge, region_count)?;
        let mut prev_region_number: Option<usize> = None;
        for idx in 0..region_count {
            let entry_at = ARCHIVE_HEADER_BYTES + idx * REGION_DIR_ENTRY_BYTES;
            let off = usize::try_from(u32_at(bytes, entry_at, idx, "region offset")?)
                .map_err(|_| corrupt("region offset"))?;
            let len = usize::try_from(u32_at(bytes, entry_at + 4, idx, "region len")?)
                .map_err(|_| corrupt("region len"))?;
            let end = off + len;
            let reopened = match ReopenedRegion::open(&bytes[off..end], binding, work) {
                Ok(region) => region,
                Err(HistoryError::Input { .. }) => {
                    return Err(HistoryError::Corrupt {
                        region: idx,
                        detail: "region binding disagrees with archive",
                    });
                }
                Err(other) => return Err(other),
            };
            if reopened.containing_field_id() != recorded_field_id {
                return Err(HistoryError::Corrupt {
                    region: idx,
                    detail: "region field id disagrees with archive",
                });
            }
            let region_number = reopened.region_number();
            if prev_region_number.is_some_and(|prev| region_number <= prev) {
                return Err(HistoryError::Corrupt {
                    region: idx,
                    detail: "duplicate or non-increasing region number",
                });
            }
            prev_region_number = Some(region_number);
            regions.push(&mut charge, reopened)?;
        }

        validate_archive_coverage(
            &regions,
            canonical_count,
            canonical_table,
            canonical_payloads,
            rows,
        )?;

        Ok(Self {
            bytes,
            binding,
            recorded_field_id,
            rows,
            has_nulls,
            nulls_range: nulls_off..nulls_end,
            canonical_count,
            canonical_table,
            canonical_payloads,
            regions,
            _charge: charge,
        })
    }

    /// Stamped `PARQUET:field_id` recorded in this archive's header, if any.
    #[must_use]
    pub const fn containing_field_id(&self) -> Option<i32> {
        self.recorded_field_id
    }

    /// Validated binding governing this archive.
    #[must_use]
    pub const fn binding(&self) -> &HistoryBinding {
        self.binding
    }

    /// Number of canonical fallback rows recorded outside sealed regions.
    #[must_use]
    pub const fn canonical_count(&self) -> usize {
        self.canonical_count
    }

    /// Total rows in this archive.
    #[must_use]
    pub const fn row_count(&self) -> usize {
        self.rows
    }

    /// Number of sealed regions in this archive.
    #[must_use]
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    /// Borrow reopened region `index`, if present.
    #[must_use]
    pub fn region(&self, index: usize) -> Option<&ReopenedRegion<'a>> {
        self.regions.get(index)
    }

    /// Archive-relative byte range of sealed region `index`, if present.
    #[must_use]
    pub fn region_byte_range(&self, index: usize) -> Option<Range<usize>> {
        if index >= self.regions.len() {
            return None;
        }
        let at = ARCHIVE_HEADER_BYTES + index * REGION_DIR_ENTRY_BYTES;
        let off = usize::try_from(u32_at(self.bytes, at, index, "region offset").ok()?).ok()?;
        let len = usize::try_from(u32_at(self.bytes, at + 4, index, "region len").ok()?).ok()?;
        let end = off.checked_add(len)?;
        (end <= self.bytes.len()).then_some(off..end)
    }

    /// Total distinct parts across all sealed regions.
    #[must_use]
    pub fn distinct_parts(&self) -> usize {
        self.regions
            .iter()
            .map(ReopenedRegion::distinct_parts)
            .sum()
    }

    /// Last node of the committed history of batch row `row` for `logical_field`, or `None` when
    /// `row` is canonical or missing that field.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any accessed region metadata is damaged.
    pub fn endpoint(
        &self,
        row: usize,
        logical_field: LogicalField,
    ) -> Result<Option<NodeId>, HistoryError> {
        for region in self.regions.iter() {
            if let Some(node) = region.endpoint(row, logical_field)? {
                return Ok(Some(node));
            }
        }
        Ok(None)
    }

    /// Validated parent of `node_id` in its owning region.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `node_id`'s region does not exist or its parent link
    /// or slot/part ranges are damaged.
    pub fn parent(&self, node_id: NodeId) -> Result<Option<NodeId>, HistoryError> {
        self.find_region(node_id.region)?.parent(node_id)
    }

    /// Interned part referenced by `slot` of `node_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `node_id` or its slot/part is damaged.
    pub fn node_part_target(
        &self,
        node_id: NodeId,
        slot: usize,
    ) -> Result<Option<PartId>, HistoryError> {
        self.find_region(node_id.region)?
            .node_part_target(node_id, slot)
    }

    /// Archive-relative byte range of `part_id`'s recorded payload.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` or its payload range is damaged.
    pub fn part_payload_range(&self, part_id: PartId) -> Result<Range<usize>, HistoryError> {
        let (reg_idx, region) = self.find_region_with_index(part_id.region)?;
        let base = self
            .region_byte_range(reg_idx)
            .ok_or_else(|| corrupt("region range"))?
            .start;
        let local = region.part_payload_range(part_id)?;
        Ok(base + local.start..base + local.end)
    }

    /// Recorded payload bytes of `part_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` or its payload range is damaged.
    pub fn part_payload(&self, part_id: PartId) -> Result<&'a [u8], HistoryError> {
        self.find_region(part_id.region)?.part_payload(part_id)
    }

    /// First eligible UTF-8 text of `part_id`, if present.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` or its text range/UTF-8 is damaged.
    pub fn part_text(&self, part_id: PartId) -> Result<Option<&'a str>, HistoryError> {
        self.find_region(part_id.region)?.part_text(part_id)
    }

    /// Bytes of committed histories when canonical fallback rows were also retained (`0` when all
    /// rows were committed).
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any region row or endpoint is damaged.
    pub fn residual_shared_part_bytes(&self) -> Result<usize, HistoryError> {
        if self.canonical_count == 0 {
            return Ok(0);
        }
        let mut total = 0_usize;
        for region in self.regions.iter() {
            total = total
                .checked_add(region.residual_shared_part_bytes()?)
                .ok_or_else(|| corrupt("shared byte total overflow"))?;
        }
        Ok(total)
    }

    /// Archive-relative 4-byte range of `node_id`'s `parent` field.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `node_id` or its region is invalid.
    pub fn node_parent_field_range(&self, node_id: NodeId) -> Result<Range<usize>, HistoryError> {
        let (reg_idx, region) = self.find_region_with_index(node_id.region)?;
        let base = self
            .region_byte_range(reg_idx)
            .ok_or_else(|| corrupt("region range"))?
            .start;
        let local = region.node_parent_field_range(node_id)?;
        Ok(base + local.start..base + local.end)
    }

    /// Archive-relative 8-byte `(payload_off, payload_len)` field range of `part_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `part_id` or its region is invalid.
    pub fn part_payload_field_range(&self, part_id: PartId) -> Result<Range<usize>, HistoryError> {
        let (reg_idx, region) = self.find_region_with_index(part_id.region)?;
        let base = self
            .region_byte_range(reg_idx)
            .ok_or_else(|| corrupt("region range"))?
            .start;
        let local = region.part_payload_field_range(part_id)?;
        Ok(base + local.start..base + local.end)
    }

    /// Archive-relative 9-byte record range of batch row `row`'s `logical_field` endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any accessed region row or endpoint is invalid.
    pub fn row_endpoint_range(
        &self,
        row: usize,
        logical_field: LogicalField,
    ) -> Result<Option<Range<usize>>, HistoryError> {
        for (reg_idx, region) in self.regions.iter().enumerate() {
            if let Some(local) = region.row_endpoint_range(row, logical_field)? {
                let base = self
                    .region_byte_range(reg_idx)
                    .ok_or_else(|| corrupt("region range"))?
                    .start;
                return Ok(Some(base + local.start..base + local.end));
            }
        }
        Ok(None)
    }

    /// Reconstruct the complete [`RecordBatch`] from this archive and `unrelated` columns.
    ///
    /// All required output buffers (`metadata`, `value`, optional null bitmap, and batch column
    /// lists) are admitted against `work.grant` before growth. On refusal, temporary read charges
    /// return to their pre-call level (`ReopenedHistory`'s directory charge stays intact) and
    /// `work.output` stays unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `unrelated` disagrees with `binding` or row count,
    /// [`HistoryError::Resource`] when `work.grant` cannot cover the decoded batch,
    /// [`HistoryError::Corrupt`] when any archive record, link, or range is inconsistent, and
    /// [`HistoryError::Cancelled`] when cancelled.
    pub fn decode(
        &self,
        unrelated: &UnrelatedColumns,
        work: &mut HistoryWork,
    ) -> Result<RecordBatch, HistoryError> {
        work.release_escapes();
        let work = &*work;
        let mut parts = 0_usize;
        let mut tick = |count: usize| {
            parts += count;
            work.check_cancelled(parts)
        };
        tick(0)?;

        let (bound_index, bound_fields) =
            unrelated.resolve_for_decode(self.binding, self.recorded_field_id, self.rows)?;
        let mut charge = work.charge("history archive decode");

        // Pass 1: validate complete 0..rows partition across regions and canonical rows, and
        // validate every committed node chain before allocating decode buffers.
        let mut reg_cursor = RegionRowCursor::new(&self.regions)?;
        let mut canon_idx = 0_usize;
        let mut meta_total = 0_usize;
        let mut value_total = 0_usize;
        for row in 0..self.rows {
            tick(0)?;
            let in_region = reg_cursor.peek_row(&self.regions) == Some(row);
            let canonical = if canon_idx < self.canonical_count {
                Some(self.canonical_row(canon_idx)?)
            } else {
                None
            };
            let in_canonical = canonical.is_some_and(|rec| rec.index == row);
            if in_region && in_canonical {
                return Err(corrupt("duplicate row in region and canonical"));
            }
            let (meta_len, value_len) = if in_region {
                let (reg_idx, row_pos) = reg_cursor.take(&self.regions)?;
                self.regions[reg_idx].row_sizes(row_pos)?
            } else if let Some(rec) = canonical.filter(|_| in_canonical) {
                canon_idx += 1;
                (rec.meta_len, rec.value_len)
            } else {
                return Err(corrupt("missing row in history archive"));
            };
            meta_total = meta_total
                .checked_add(meta_len)
                .ok_or_else(|| corrupt("metadata total overflow"))?;
            value_total = value_total
                .checked_add(value_len)
                .ok_or_else(|| corrupt("value total overflow"))?;
        }
        if !reg_cursor.is_exhausted(&self.regions) || canon_idx != self.canonical_count {
            return Err(corrupt("trailing or unsorted rows in history archive"));
        }

        // Pre-admit required decode buffers on work.grant before growth.
        let mut metadata = Output::new(&mut charge, self.rows, meta_total)?;
        let mut value = Output::new(&mut charge, self.rows, value_total)?;
        let nulls = if self.has_nulls {
            let mut bitmap = TrackedVec::new();
            bitmap.reserve_total(&mut charge, self.nulls_range.len())?;
            bitmap.extend_from_slice(&mut charge, &self.bytes[self.nulls_range.clone()])?;
            Some(NullBuffer::new(BooleanBuffer::new(
                Buffer::from_vec(bitmap.into_output()),
                0,
                self.rows,
            )))
        } else {
            None
        };

        // Pass 2: materialize metadata and value arrays in row order.
        let mut reg_cursor = RegionRowCursor::new(&self.regions)?;
        let mut canon_idx = 0_usize;
        for row in 0..self.rows {
            tick(0)?;
            if reg_cursor.peek_row(&self.regions) == Some(row) {
                let (reg_idx, row_pos) = reg_cursor.take(&self.regions)?;
                let region = &self.regions[reg_idx];
                let meta = region.row_metadata(row_pos)?;
                metadata.bytes.extend_from_slice(&mut charge, meta)?;
                region.write_row_value(row_pos, &mut value.bytes, &mut charge, &mut tick)?;
            } else {
                let rec = self.canonical_row(canon_idx)?;
                canon_idx += 1;
                let (meta, val) = self.canonical_slices(rec)?;
                metadata.bytes.extend_from_slice(&mut charge, meta)?;
                value.bytes.extend_from_slice(&mut charge, val)?;
            }
            metadata.end_row(&mut charge)?;
            value.end_row(&mut charge)?;
        }

        let mut children = TrackedVec::new();
        children.reserve_total(&mut charge, 2)?;
        children.push(&mut charge, metadata.finish()?)?;
        children.push(&mut charge, value.finish()?)?;
        let bound_col = StructArray::try_new(bound_fields, children.into_output(), nulls)
            .map_err(|_| corrupt("rebuilt bound Variant column"))?;
        let bound_col: ArrayRef = Arc::new(bound_col);

        let mut columns = TrackedVec::new();
        columns.reserve_total(&mut charge, unrelated.schema().fields().len())?;
        for col in unrelated.columns().iter().take(bound_index) {
            columns.push(&mut charge, Arc::clone(col))?;
        }
        columns.push(&mut charge, bound_col)?;
        for col in unrelated.columns().iter().skip(bound_index) {
            columns.push(&mut charge, Arc::clone(col))?;
        }

        RecordBatch::try_new(Arc::clone(unrelated.schema()), columns.into_output())
            .map_err(|_| corrupt("rebuilt batch"))
    }

    /// Stream every eligible occurrence across committed regions and canonical fallback rows,
    /// strictly honoring [`Self::binding`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when `work.grant` cannot admit canonical occurrence
    /// collection, [`HistoryError::Corrupt`] when canonical archive metadata is damaged, and
    /// [`HistoryError::Cancelled`] when cancelled.
    pub fn occurrences<'b>(
        &'b self,
        work: &'b mut HistoryWork,
    ) -> Result<ReopenedOccurrences<'b>, HistoryError> {
        let (mut text_charge, mut text) = work.begin_escapes();
        work.check_cancelled(0)?;
        let mut charge = work.charge("history reopened occurrence read");
        let mut hits = TrackedVec::new();
        let mut parts = 0_usize;

        if self.canonical_count > 0 {
            let mut plan = Plan::new(work.charge("history reopened read scratch"));
            let mut prev_row = None;
            for idx in 0..self.canonical_count {
                let rec = self.canonical_row(idx)?;
                if rec.index >= self.rows || prev_row.is_some_and(|prev| rec.index <= prev) {
                    return Err(corrupt("invalid canonical row index"));
                }
                prev_row = Some(rec.index);
                work.before_canonical_row(rec.index, parts)?;
                let (meta, value) = self.canonical_slices(rec)?;
                let value_base = rec.value_off;
                for (field_tag, found) in history_fields_for(meta, value, self.binding)
                    .into_iter()
                    .enumerate()
                {
                    let Some((range, form)) = found else {
                        continue;
                    };
                    let Some(field) = u8::try_from(field_tag)
                        .ok()
                        .and_then(LogicalField::from_tag)
                    else {
                        continue;
                    };
                    let (first_hit, first_text) = (hits.len(), text.len());
                    let res = collect_canonical_field(
                        work,
                        &mut parts,
                        &mut plan,
                        &mut hits,
                        &mut charge,
                        &mut text,
                        &mut text_charge,
                        rec.index,
                        field,
                        form,
                        meta,
                        value,
                        value_base,
                        range,
                    );
                    match res {
                        Ok(()) => {}
                        Err(Stop::Unsupported) => {
                            hits.truncate(first_hit);
                            text.truncate(first_text);
                        }
                        Err(Stop::Refused(refused)) => return Err(refused.into()),
                        Err(Stop::Failed(error)) => return Err(error),
                    }
                }
            }
        }

        work.lend_escapes((text_charge, text));
        Ok(ReopenedOccurrences {
            history: self,
            work,
            parts,
            reg_idx: 0,
            walk: RegionWalk::default(),
            hits,
            next_hit: 0,
            failed: false,
            _charge: charge,
        })
    }

    /// Find the reopened region whose header carries `region_number`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when no region in this archive matches `region_number`.
    fn find_region(&self, region_number: usize) -> Result<&ReopenedRegion<'a>, HistoryError> {
        self.find_region_with_index(region_number)
            .map(|(_, region)| region)
    }

    /// Find the index and reopened region whose header carries `region_number`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when no region in this archive matches `region_number`.
    fn find_region_with_index(
        &self,
        region_number: usize,
    ) -> Result<(usize, &ReopenedRegion<'a>), HistoryError> {
        self.regions
            .iter()
            .enumerate()
            .find(|(_, region)| region.region_number() == region_number)
            .ok_or(HistoryError::Corrupt {
                region: region_number,
                detail: "missing region",
            })
    }

    /// Decode and bounds-check canonical row record `index`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `index` or any field offset is out of bounds.
    fn canonical_row(&self, index: usize) -> Result<CanonicalRowRecord, HistoryError> {
        canonical_row_from_slices(self.canonical_table, self.canonical_payloads, index)
    }

    /// Borrow validated `(metadata, value)` slices for `rec`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `rec`'s metadata or value slice is out of bounds.
    fn canonical_slices(
        &self,
        rec: CanonicalRowRecord,
    ) -> Result<(&'a [u8], &'a [u8]), HistoryError> {
        let meta = self
            .canonical_payloads
            .get(rec.meta_off..rec.meta_off + rec.meta_len)
            .ok_or_else(|| corrupt("canonical metadata"))?;
        let value = self
            .canonical_payloads
            .get(rec.value_off..rec.value_off + rec.value_len)
            .ok_or_else(|| corrupt("canonical value"))?;
        Ok((meta, value))
    }

    /// Visit every eligible occurrence across canonical fallback rows in row/field/message order.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] on cancellation, [`HistoryError::Resource`] if temporary
    /// scratch admission fails, and [`HistoryError::Corrupt`] on damaged canonical row metadata.
    pub(super) fn for_each_canonical_occurrence(
        &self,
        work: &mut HistoryWork,
        mut emit: impl FnMut(
            usize,
            LogicalField,
            Option<&str>,
            Kind,
            usize,
            usize,
            usize,
            &str,
        ) -> Result<(), HistoryError>,
    ) -> Result<(), HistoryError> {
        if self.canonical_count == 0 {
            return Ok(());
        }
        work.check_cancelled(0)?;
        let mut charge = work.charge("history canonical index scan");
        let mut plan = Plan::new(work.charge("history canonical index scratch"));
        let mut hits = TrackedVec::new();
        let mut text = TrackedVec::new();
        let mut text_charge = work.charge("history canonical index text");
        let mut parts = 0_usize;
        let mut prev_row = None;
        for idx in 0..self.canonical_count {
            let rec = self.canonical_row(idx)?;
            if rec.index >= self.rows || prev_row.is_some_and(|prev| rec.index <= prev) {
                return Err(corrupt("invalid canonical row index"));
            }
            prev_row = Some(rec.index);
            work.before_canonical_row(rec.index, parts)?;
            let (meta, value) = self.canonical_slices(rec)?;
            let value_base = rec.value_off;
            for (field_tag, found) in history_fields_for(meta, value, self.binding)
                .into_iter()
                .enumerate()
            {
                let Some((range, form)) = found else {
                    continue;
                };
                let Some(field) = u8::try_from(field_tag)
                    .ok()
                    .and_then(LogicalField::from_tag)
                else {
                    continue;
                };
                hits.clear();
                text.clear();
                let res = collect_canonical_field(
                    work,
                    &mut parts,
                    &mut plan,
                    &mut hits,
                    &mut charge,
                    &mut text,
                    &mut text_charge,
                    rec.index,
                    field,
                    form,
                    meta,
                    value,
                    value_base,
                    range,
                );
                match res {
                    Ok(()) => {}
                    Err(Stop::Unsupported) => continue,
                    Err(Stop::Refused(refused)) => return Err(refused.into()),
                    Err(Stop::Failed(error)) => return Err(error),
                }
                let mut prev_msg_part: Option<(usize, usize)> = None;
                let mut text_ord = 0_usize;
                for hit in hits.iter() {
                    if prev_msg_part != Some((hit.message, hit.part)) {
                        prev_msg_part = Some((hit.message, hit.part));
                        text_ord = 0;
                    }
                    let role = hit
                        .role
                        .map(|loc| resolve_canonical_loc(self.canonical_payloads, &text, loc))
                        .transpose()?;
                    let resolved = resolve_canonical_loc(self.canonical_payloads, &text, hit.text)?;
                    emit(
                        hit.row,
                        hit.field,
                        role,
                        hit.kind,
                        hit.message,
                        hit.part,
                        text_ord,
                        resolved,
                    )?;
                    text_ord += 1;
                }
            }
        }
        Ok(())
    }

    /// Lazily resolves a single occurrence text for canonical row `target_row` into `out` (admitted
    /// against `text_work`) without decoding any other row.
    ///
    /// # Errors
    ///
    /// Returns [`super::search::CandidateError::History`] when `target_row` or its targeted
    /// occurrence cannot be resolved or `history_work` cancels/refuses, and
    /// [`super::search::CandidateError::Search`] when `text_work` refuses `out` growth.
    #[expect(
        clippy::too_many_arguments,
        reason = "writes single canonical occurrence UTF-8 directly into Charged<u8> output"
    )]
    pub(super) fn canonical_occurrence_text(
        &self,
        target_row: usize,
        field: LogicalField,
        message: usize,
        part_ordinal: usize,
        text_ordinal: usize,
        out: &mut crate::vortex::text::Charged<u8>,
        work: &mut HistoryWork,
        text_work: &mut crate::vortex::text::TextWork,
    ) -> Result<(), super::search::CandidateError> {
        let mut lo = 0_usize;
        let mut hi = self.canonical_count;
        let mut found_rec = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let rec = self.canonical_row(mid)?;
            match rec.index.cmp(&target_row) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    found_rec = Some(rec);
                    break;
                }
            }
        }
        let rec = found_rec.ok_or_else(|| corrupt("missing canonical occurrence row"))?;
        let (meta, value) = self.canonical_slices(rec)?;
        let found = history_fields_for(meta, value, self.binding)
            .into_iter()
            .nth(field.tag() as usize)
            .flatten()
            .ok_or_else(|| corrupt("missing canonical field"))?;
        let (range, form) = found;
        let mut charge = work.charge("history canonical excerpt");
        let mut plan = Plan::new(work.charge("history canonical excerpt scratch"));
        let mut hits = TrackedVec::new();
        let mut text = TrackedVec::new();
        let mut text_charge = work.charge("history canonical excerpt text");
        let mut parts = 0_usize;
        collect_canonical_field(
            work,
            &mut parts,
            &mut plan,
            &mut hits,
            &mut charge,
            &mut text,
            &mut text_charge,
            rec.index,
            field,
            form,
            meta,
            value,
            rec.value_off,
            range,
        )
        .map_err(|stop| match stop {
            Stop::Unsupported => corrupt("unsupported canonical occurrence"),
            Stop::Refused(refused) => refused.into(),
            Stop::Failed(error) => error,
        })?;
        let mut prev_msg_part: Option<(usize, usize)> = None;
        let mut text_ord = 0_usize;
        for hit in hits.iter() {
            if prev_msg_part != Some((hit.message, hit.part)) {
                prev_msg_part = Some((hit.message, hit.part));
                text_ord = 0;
            }
            if hit.message == message && hit.part == part_ordinal && text_ord == text_ordinal {
                let s = resolve_canonical_loc(self.canonical_payloads, &text, hit.text)?;
                out.extend_from_slice(s.as_bytes(), text_work)?;
                return Ok(());
            }
            text_ord += 1;
        }
        Err(corrupt("missing canonical occurrence text").into())
    }

    /// Returns whether `row` is non-null in the archived Variant null validity bitmap.
    fn row_is_valid(&self, row: usize) -> bool {
        !self.has_nulls || ((self.bytes[self.nulls_range.start + (row / 8)] >> (row % 8)) & 1) == 1
    }

    /// Streams each non-null row's `(row_idx, metadata, value)` for rows whose metadata contains
    /// any key in `fast_keys`, skipping sealed-row value reconstruction on unaffected rows.
    ///
    /// # Errors
    ///
    /// Returns [`super::search::CandidateError::History`] on archive corruption, cancellation, or
    /// memory refusal, and propagates [`crate::vortex::text::SearchError`] from `visit`.
    pub(super) fn for_each_sensitive_row(
        &self,
        fast_keys: &[&[u8]],
        work: &mut HistoryWork,
        mut visit: impl FnMut(usize, &[u8], &[u8]) -> Result<(), crate::vortex::text::SearchError>,
    ) -> Result<(), super::search::CandidateError> {
        if fast_keys.is_empty() || self.rows == 0 {
            return Ok(());
        }
        work.check_cancelled(0)?;
        let mut charge = work.charge("history archive sensitive scan");
        let mut buf: TrackedVec<u8> = TrackedVec::new();
        let mut parts = 0_usize;
        let mut reg_cursor = RegionRowCursor::new(&self.regions)?;
        let mut canon_idx = 0_usize;
        for row in 0..self.rows {
            work.check_cancelled(parts)?;
            let in_region = reg_cursor.peek_row(&self.regions) == Some(row);
            if in_region {
                let (reg_idx, row_pos) = reg_cursor.take(&self.regions)?;
                if !self.row_is_valid(row) {
                    continue;
                }
                let region = &self.regions[reg_idx];
                let meta = region.row_metadata(row_pos)?;
                if !fast_keys
                    .iter()
                    .any(|key| super::sensitive::meta_contains_key(meta, key))
                {
                    continue;
                }
                let (_meta_len, val_len) = region.row_sizes(row_pos)?;
                buf.clear();
                buf.reserve_total(&mut charge, val_len)
                    .map_err(HistoryError::from)?;
                let mut tick = |count: usize| {
                    parts += count;
                    work.check_cancelled(parts)
                };
                region.write_row_value(row_pos, &mut buf, &mut charge, &mut tick)?;
                visit(row, meta, &buf)?;
            } else if canon_idx < self.canonical_count {
                let rec = self.canonical_row(canon_idx)?;
                if rec.index != row {
                    return Err(corrupt("missing row in history archive").into());
                }
                canon_idx += 1;
                if !self.row_is_valid(row) {
                    continue;
                }
                let (meta, val) = self.canonical_slices(rec)?;
                if !fast_keys
                    .iter()
                    .any(|key| super::sensitive::meta_contains_key(meta, key))
                {
                    continue;
                }
                visit(row, meta, val)?;
            } else {
                return Err(corrupt("missing row in history archive").into());
            }
        }
        Ok(())
    }

    /// Reads ONLY `target_row`'s `(metadata, value)` for lazy winning sensitive excerpt resolution.
    ///
    /// # Errors
    ///
    /// Returns [`super::search::CandidateError::History`] on missing/corrupt row, cancellation, or
    /// memory refusal, and propagates [`crate::vortex::text::SearchError`] from `visit`.
    pub(super) fn visit_row_attributes(
        &self,
        target_row: usize,
        work: &mut HistoryWork,
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), crate::vortex::text::SearchError>,
    ) -> Result<(), super::search::CandidateError> {
        if target_row >= self.rows || !self.row_is_valid(target_row) {
            return Err(corrupt("missing winning sensitive row").into());
        }
        // Check canonical rows via binary search first.
        let mut lo = 0_usize;
        let mut hi = self.canonical_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let rec = self.canonical_row(mid)?;
            match rec.index.cmp(&target_row) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let (meta, val) = self.canonical_slices(rec)?;
                    visit(meta, val)?;
                    return Ok(());
                }
            }
        }
        // Locate target_row inside its sealed region via per-region row_record binary search.
        for region in self.regions.iter() {
            let count = region.row_count();
            if count == 0 {
                continue;
            }
            let first = region.row_record(0)?.index;
            let last = region.row_record(count - 1)?.index;
            if target_row < first || target_row > last {
                continue;
            }
            let mut r_lo = 0_usize;
            let mut r_hi = count;
            while r_lo < r_hi {
                let mid = r_lo + (r_hi - r_lo) / 2;
                let idx = region.row_record(mid)?.index;
                match idx.cmp(&target_row) {
                    std::cmp::Ordering::Less => r_lo = mid + 1,
                    std::cmp::Ordering::Greater => r_hi = mid,
                    std::cmp::Ordering::Equal => {
                        let meta = region.row_metadata(mid)?;
                        let (_ml, val_len) = region.row_sizes(mid)?;
                        let mut charge = work.charge("history sensitive excerpt row");
                        let mut buf: TrackedVec<u8> = TrackedVec::new();
                        buf.reserve_total(&mut charge, val_len)
                            .map_err(HistoryError::from)?;
                        let mut parts = 0_usize;
                        let mut tick = |c: usize| {
                            parts += c;
                            work.check_cancelled(parts)
                        };
                        region.write_row_value(mid, &mut buf, &mut charge, &mut tick)?;
                        visit(meta, &buf)?;
                        return Ok(());
                    }
                }
            }
        }
        Err(corrupt("winning sensitive row not found in archive").into())
    }
}

/// Resolve a canonical text or role location to UTF-8 `&str`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `loc` is out of bounds or invalid UTF-8.
fn resolve_canonical_loc<'s>(
    payloads: &'s [u8],
    escaped: &'s [u8],
    loc: CanonicalLoc,
) -> Result<&'s str, HistoryError> {
    let bytes = match loc {
        CanonicalLoc::Payload(span) => payloads.get(span.range()),
        CanonicalLoc::Escaped(span) => escaped.get(span.range()),
    };
    bytes
        .and_then(|slice| std::str::from_utf8(slice).ok())
        .ok_or_else(|| corrupt("canonical occurrence UTF-8"))
}

/// Where a canonical occurrence's text lives.
#[derive(Clone, Copy, Debug)]
enum CanonicalLoc {
    /// Byte span inside [`ReopenedHistory::canonical_payloads`].
    Payload(Span),
    /// Byte span inside [`HistoryWork::escaped_text`].
    Escaped(Span),
}

/// One collected occurrence from a canonical row.
#[derive(Clone, Copy, Debug)]
struct CanonicalHit {
    /// Input row index.
    row: usize,
    /// Bound logical field.
    field: LogicalField,
    /// Optional role string location.
    role: Option<CanonicalLoc>,
    /// Recorded part kind.
    kind: Kind,
    /// Message ordinal.
    message: usize,
    /// Part ordinal.
    part: usize,
    /// Decoded text location.
    text: CanonicalLoc,
}

/// Iterator over every eligible occurrence of a [`ReopenedHistory`]: committed regions lazily,
/// then canonical rows.
#[derive(Debug)]
pub struct ReopenedOccurrences<'a> {
    /// Reopened archive.
    history: &'a ReopenedHistory<'a>,
    /// Read work holding cancellation and lent escaped text.
    work: &'a HistoryWork,
    /// Processed part count for cancellation checks.
    parts: usize,
    /// Active region index.
    reg_idx: usize,
    /// Active region lazy walk cursor.
    walk: RegionWalk,
    /// Pre-collected canonical hits.
    hits: TrackedVec<CanonicalHit>,
    /// Next canonical hit index.
    next_hit: usize,
    /// Whether an error terminated iteration.
    failed: bool,
    /// Grant charge covering `hits`.
    _charge: Charge,
}

impl<'a> ReopenedOccurrences<'a> {
    /// Yield the next committed occurrence from `self.history.regions`, or `None` once all
    /// sealed regions are exhausted.
    ///
    /// # Errors
    ///
    /// Returns `Some(Err(...))` with [`HistoryError::Cancelled`] or [`HistoryError::Corrupt`]
    /// when region traversal encounters cancellation or damaged region records.
    fn next_committed(&mut self) -> Option<Result<Occurrence<'a>, HistoryError>> {
        while let Some(region) = self.history.regions.get(self.reg_idx) {
            if let Some(item) = self.walk.next(region, self.work, &mut self.parts) {
                return Some(item);
            }
            self.reg_idx += 1;
            self.walk = RegionWalk::default();
        }
        None
    }

    /// Yield the next canonical occurrence from `self.hits`, or `None` once all canonical hits are
    /// exhausted.
    ///
    /// # Errors
    ///
    /// Returns `Some(Err(...))` with [`HistoryError::Corrupt`] when resolving a text or role span
    /// encounters invalid UTF-8 or out-of-bounds indices.
    fn next_canonical(&mut self) -> Option<Result<Occurrence<'a>, HistoryError>> {
        let hit = *self.hits.get(self.next_hit)?;
        self.next_hit += 1;
        Some(self.resolve_hit(hit))
    }

    /// Resolve `hit` into a borrowed [`Occurrence`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any text or role span is invalid UTF-8 or out of
    /// bounds.
    fn resolve_hit(&self, hit: CanonicalHit) -> Result<Occurrence<'a>, HistoryError> {
        Ok(Occurrence {
            row: hit.row,
            field: hit.field.name(),
            role: hit.role.map(|loc| self.resolve_loc(loc)).transpose()?,
            kind: hit.kind.name(),
            message: hit.message,
            part: hit.part,
            text: self.resolve_loc(hit.text)?,
        })
    }

    /// Resolve `loc` to valid UTF-8 `&'a str`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when `loc` is out of bounds or invalid UTF-8.
    fn resolve_loc(&self, loc: CanonicalLoc) -> Result<&'a str, HistoryError> {
        let bytes = match loc {
            CanonicalLoc::Payload(span) => self.history.canonical_payloads.get(span.range()),
            CanonicalLoc::Escaped(span) => self.work.escaped_text().get(span.range()),
        };
        bytes
            .and_then(|slice| std::str::from_utf8(slice).ok())
            .ok_or_else(|| corrupt("canonical occurrence UTF-8"))
    }
}

impl<'a> Iterator for ReopenedOccurrences<'a> {
    type Item = Result<Occurrence<'a>, HistoryError>;

    /// Next occurrence across committed regions and canonical fallback rows.
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = match self.work.check_cancelled(self.parts) {
            Ok(()) => self.next_committed().or_else(|| self.next_canonical()),
            Err(error) => Some(Err(error)),
        };
        self.failed = matches!(item, Some(Err(_)));
        item
    }
}

/// Collect occurrences of one bound history field on a canonical row.
///
/// # Errors
///
/// Returns [`Stop::Unsupported`] when the canonical field is malformed or unsupported,
/// [`Stop::Refused`] when hit or unescape admission fails, and [`Stop::Failed`] when cancelled.
#[expect(
    clippy::too_many_arguments,
    reason = "borrows mutable pass buffers directly without extra wrapper struct"
)]
fn collect_canonical_field(
    work: &HistoryWork,
    parts: &mut usize,
    plan: &mut Plan,
    hits: &mut TrackedVec<CanonicalHit>,
    charge: &mut Charge,
    text: &mut TrackedVec<u8>,
    text_charge: &mut Charge,
    row: usize,
    field: LogicalField,
    form: Form,
    meta: &[u8],
    value: &[u8],
    value_base: usize,
    range: Range<usize>,
) -> Result<(), Stop> {
    let field_base = value_base + range.start;
    let source = &value[range];
    let mut messages = Messages::open(form, meta, source).ok_or(Stop::Unsupported)?;
    let mut message = 0_usize;
    while messages.next(plan)? {
        let role = match plan.role {
            Some(role_ref) => Some(locate_canonical(
                source,
                field_base,
                role_ref,
                text,
                text_charge,
            )?),
            None => None,
        };
        for index in 0..plan.parts.len() {
            *parts += 1;
            work.check_cancelled(*parts)?;
            let part = plan.parts[index];
            for at in part.texts.0..part.texts.1 {
                let resolved =
                    locate_canonical(source, field_base, plan.texts[at], text, text_charge)?;
                hits.push(
                    charge,
                    CanonicalHit {
                        row,
                        field,
                        role,
                        kind: part.kind,
                        message,
                        part: index,
                        text: resolved,
                    },
                )
                .map_err(Stop::Refused)?;
            }
        }
        message += 1;
    }
    Ok(())
}

/// Resolve `text_ref` inside `source` (starting at `field_base` inside `canonical_payloads`) or
/// Resolve a canonical text or role span into `canonical_payloads` or decode escapes into
/// `escaped`.
///
/// # Errors
///
/// Returns [`Stop::Refused`] when admitting unescaped text bytes fails.
fn locate_canonical(
    source: &[u8],
    field_base: usize,
    text_ref: TextRef,
    escaped: &mut TrackedVec<u8>,
    escaped_charge: &mut Charge,
) -> Result<CanonicalLoc, Stop> {
    if !text_ref.escaped {
        return Ok(CanonicalLoc::Payload(Span {
            start: field_base + text_ref.start,
            end: field_base + text_ref.end,
        }));
    }
    let raw = &source[text_ref.range()];
    let start = escaped.len();
    escaped
        .extend_bounded(escaped_charge, raw.len(), Unescape::new(raw))
        .map_err(Stop::Refused)?;
    Ok(CanonicalLoc::Escaped(Span {
        start,
        end: escaped.len(),
    }))
}

/// Cursor walking committed row indices monotonically across sealed regions.
struct RegionRowCursor {
    /// Current sealed region index.
    reg_idx: usize,
    /// Current row ordinal inside that region.
    row_pos: usize,
    /// Cached row count of the current region.
    reg_rows: usize,
    /// Cached next row index, if any.
    next_row: Option<usize>,
}

impl RegionRowCursor {
    /// Initialize cursor at the first committed row of `regions`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any region row record is malformed.
    fn new(regions: &[ReopenedRegion<'_>]) -> Result<Self, HistoryError> {
        let mut cursor = Self {
            reg_idx: 0,
            row_pos: 0,
            reg_rows: 0,
            next_row: None,
        };
        cursor.advance_nonempty(regions)?;
        Ok(cursor)
    }

    /// Position onto the next region that has unread rows.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any region row record is malformed.
    fn advance_nonempty(&mut self, regions: &[ReopenedRegion<'_>]) -> Result<(), HistoryError> {
        while self.reg_idx < regions.len() {
            let count = regions[self.reg_idx].row_count();
            if self.row_pos < count {
                self.reg_rows = count;
                self.next_row = Some(regions[self.reg_idx].row_record(self.row_pos)?.index);
                return Ok(());
            }
            self.reg_idx += 1;
            self.row_pos = 0;
        }
        self.reg_rows = 0;
        self.next_row = None;
        Ok(())
    }

    /// Next committed row index without advancing.
    const fn peek_row(&self, _regions: &[ReopenedRegion<'_>]) -> Option<usize> {
        self.next_row
    }

    /// Consume the current committed row and return `(region_index, row_pos)`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when region rows are unsorted, overlapping, or malformed.
    fn take(&mut self, regions: &[ReopenedRegion<'_>]) -> Result<(usize, usize), HistoryError> {
        let pos = (self.reg_idx, self.row_pos);
        self.row_pos += 1;
        if self.row_pos < self.reg_rows {
            let next = regions[self.reg_idx].row_record(self.row_pos)?.index;
            if self.next_row.is_some_and(|prev| next <= prev) {
                return Err(corrupt("unsorted region rows"));
            }
            self.next_row = Some(next);
        } else {
            self.reg_idx += 1;
            self.row_pos = 0;
            let prev = self.next_row;
            self.advance_nonempty(regions)?;
            if let (Some(prev), Some(next)) = (prev, self.next_row)
                && next <= prev
            {
                return Err(corrupt("overlapping region rows"));
            }
        }
        Ok(pos)
    }

    /// Whether all committed rows in all regions were consumed.
    const fn is_exhausted(&self, _regions: &[ReopenedRegion<'_>]) -> bool {
        self.next_row.is_none()
    }
}

/// Cursor walking committed row indices across `SealedRegionBytes` during archive assembly.
struct SealedBytesRowCursor {
    /// Current sealed region index.
    reg_idx: usize,
    /// Current row ordinal inside that region.
    row_pos: usize,
    /// Cached row count of the current region.
    reg_rows: usize,
    /// Cached next row index, if any.
    next_row: Option<usize>,
}

impl SealedBytesRowCursor {
    /// Initialize cursor at the first committed row of `regions`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any sealed region header or row record is invalid.
    fn new(regions: &[SealedRegionBytes]) -> Result<Self, HistoryError> {
        let mut cursor = Self {
            reg_idx: 0,
            row_pos: 0,
            reg_rows: 0,
            next_row: None,
        };
        cursor.advance_nonempty(regions)?;
        Ok(cursor)
    }

    /// Advance to the next region with unread rows.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any sealed region header or row record is invalid.
    fn advance_nonempty(&mut self, regions: &[SealedRegionBytes]) -> Result<(), HistoryError> {
        while self.reg_idx < regions.len() {
            let count = regions[self.reg_idx].row_count()?;
            if self.row_pos < count {
                self.reg_rows = count;
                self.next_row = Some(regions[self.reg_idx].row_index_at(self.row_pos)?);
                return Ok(());
            }
            self.reg_idx += 1;
            self.row_pos = 0;
        }
        self.reg_rows = 0;
        self.next_row = None;
        Ok(())
    }

    /// Next committed row index, if any.
    const fn peek(&self) -> Option<usize> {
        self.next_row
    }

    /// Advance past the current committed row.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any sealed region header or row record is invalid.
    fn bump(&mut self, regions: &[SealedRegionBytes]) -> Result<(), HistoryError> {
        self.row_pos += 1;
        if self.row_pos < self.reg_rows {
            self.next_row = Some(regions[self.reg_idx].row_index_at(self.row_pos)?);
        } else {
            self.reg_idx += 1;
            self.row_pos = 0;
            self.advance_nonempty(regions)?;
        }
        Ok(())
    }
}

/// Decode and validate a canonical row record directly from borrowed archive slices.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] when `index` or any field offset is out of bounds.
fn canonical_row_from_slices(
    canonical_table: &[u8],
    canonical_payloads: &[u8],
    index: usize,
) -> Result<CanonicalRowRecord, HistoryError> {
    let at = index
        .checked_mul(CANONICAL_ROW_BYTES)
        .ok_or_else(|| corrupt("canonical row offset"))?;
    if at + CANONICAL_ROW_BYTES > canonical_table.len() {
        return Err(corrupt("canonical row out of bounds"));
    }
    let row_index = usize::try_from(u64_at(canonical_table, at, 0, "canonical row index")?)
        .map_err(|_| corrupt("canonical row index"))?;
    let meta_off = usize::try_from(u32_at(canonical_table, at + 8, 0, "canonical meta off")?)
        .map_err(|_| corrupt("canonical meta off"))?;
    let meta_len = usize::try_from(u32_at(canonical_table, at + 12, 0, "canonical meta len")?)
        .map_err(|_| corrupt("canonical meta len"))?;
    let value_off = usize::try_from(u32_at(canonical_table, at + 16, 0, "canonical value off")?)
        .map_err(|_| corrupt("canonical value off"))?;
    let value_len = usize::try_from(u32_at(canonical_table, at + 20, 0, "canonical value len")?)
        .map_err(|_| corrupt("canonical value len"))?;
    let meta_end = meta_off
        .checked_add(meta_len)
        .ok_or_else(|| corrupt("canonical meta overflow"))?;
    let value_end = value_off
        .checked_add(value_len)
        .ok_or_else(|| corrupt("canonical value overflow"))?;
    if meta_end > canonical_payloads.len() || value_end > canonical_payloads.len() {
        return Err(corrupt("canonical payload range"));
    }
    Ok(CanonicalRowRecord {
        index: row_index,
        meta_off,
        meta_len,
        value_off,
        value_len,
    })
}

/// Validate that `canonical_table` forms an exact contiguous partition of `canonical_payloads`
/// with strictly increasing row indices in `0..rows`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] if canonical entries alias, overlap, omit payload bytes, or
/// contain unsorted/out-of-range row indices.
fn validate_canonical_partition(
    canonical_count: usize,
    canonical_table: &[u8],
    canonical_payloads: &[u8],
    rows: usize,
) -> Result<(), HistoryError> {
    let mut expected_off = 0_usize;
    let mut prev_index = None;
    for idx in 0..canonical_count {
        let rec = canonical_row_from_slices(canonical_table, canonical_payloads, idx)?;
        if rec.index >= rows || prev_index.is_some_and(|prev| rec.index <= prev) {
            return Err(corrupt("unsorted or invalid canonical row index"));
        }
        prev_index = Some(rec.index);
        if rec.meta_off != expected_off {
            return Err(corrupt("non-contiguous canonical metadata range"));
        }
        let val_off = rec.meta_off + rec.meta_len;
        if rec.value_off != val_off {
            return Err(corrupt("non-contiguous canonical value range"));
        }
        expected_off = rec.value_off + rec.value_len;
    }
    if expected_off != canonical_payloads.len() {
        return Err(corrupt("omitted or trailing canonical payload bytes"));
    }
    Ok(())
}

/// Validate complete, disjoint, strictly increasing coverage of `0..rows` across committed
/// `regions` and `canonical_table`.
///
/// # Errors
///
/// Returns [`HistoryError::Corrupt`] if any row is missing, duplicated, unsorted, or overlapping,
/// or if any region record is malformed.
fn validate_archive_coverage(
    regions: &[ReopenedRegion<'_>],
    canonical_count: usize,
    canonical_table: &[u8],
    canonical_payloads: &[u8],
    rows: usize,
) -> Result<(), HistoryError> {
    let mut reg_cursor = RegionRowCursor::new(regions)?;
    let mut canon_idx = 0_usize;
    for row in 0..rows {
        let in_region = reg_cursor.peek_row(regions) == Some(row);
        let canonical = if canon_idx < canonical_count {
            Some(canonical_row_from_slices(
                canonical_table,
                canonical_payloads,
                canon_idx,
            )?)
        } else {
            None
        };
        let in_canonical = canonical.is_some_and(|rec| rec.index == row);
        if in_region && in_canonical {
            return Err(corrupt("duplicate row in region and canonical"));
        }
        if in_region {
            let _ = reg_cursor.take(regions)?;
        } else if in_canonical {
            canon_idx += 1;
        } else {
            return Err(corrupt("missing row in history archive"));
        }
    }
    if !reg_cursor.is_exhausted(regions) || canon_idx != canonical_count {
        return Err(corrupt("trailing or unsorted rows in history archive"));
    }
    Ok(())
}

/// Count canonical rows and total canonical payload bytes without allocating, polling cancellation.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] when cancelled, [`HistoryError::Resource`] when canonical
/// payload length overflows `usize`, and [`HistoryError::Corrupt`] on invalid region row tables.
fn measure_canonical(
    total_rows: usize,
    bound: &super::binding::BoundColumn<'_>,
    regions: &[SealedRegionBytes],
    work: &mut HistoryWork,
    parts: usize,
) -> Result<(usize, usize), HistoryError> {
    work.before_canonical_measure(parts)?;
    let mut cursor = SealedBytesRowCursor::new(regions)?;
    let mut canonical_count = 0_usize;
    let mut payloads_len = 0_usize;
    for row in 0..total_rows {
        work.check_cancelled(parts)?;
        if cursor.peek() == Some(row) {
            cursor.bump(regions)?;
        } else {
            canonical_count += 1;
            payloads_len = payloads_len
                .checked_add(bound.metadata.value(row).len())
                .and_then(|n| n.checked_add(bound.value.value(row).len()))
                .ok_or_else(overflow_resource)?;
        }
    }
    Ok((canonical_count, payloads_len))
}

/// Write `canonical_table` and `canonical_payloads` for uncommitted rows only, polling cancellation.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] when cancelled, [`HistoryError::Resource`] when `out`
/// cannot grow within `charge` or sizes overflow `u32`, and [`HistoryError::Corrupt`] on invalid
/// region row tables.
fn write_canonical_sections(
    total_rows: usize,
    bound: &super::binding::BoundColumn<'_>,
    regions: &[SealedRegionBytes],
    out: &mut TrackedVec<u8>,
    charge: &mut Charge,
    work: &HistoryWork,
    parts: usize,
) -> Result<(), HistoryError> {
    let mut cursor = SealedBytesRowCursor::new(regions)?;
    let mut payload_cursor = 0_u32;
    for row in 0..total_rows {
        work.check_cancelled(parts)?;
        if cursor.peek() == Some(row) {
            cursor.bump(regions)?;
            continue;
        }
        let meta = bound.metadata.value(row);
        let val = bound.value.value(row);
        let meta_len = to_u32_resource(meta.len())?;
        let val_len = to_u32_resource(val.len())?;
        let val_off = payload_cursor
            .checked_add(meta_len)
            .ok_or_else(overflow_resource)?;
        let row_u64 = u64::try_from(row).map_err(|_| overflow_resource())?;

        out.extend_from_slice(charge, &row_u64.to_le_bytes())?;
        out.extend_from_slice(charge, &payload_cursor.to_le_bytes())?;
        out.extend_from_slice(charge, &meta_len.to_le_bytes())?;
        out.extend_from_slice(charge, &val_off.to_le_bytes())?;
        out.extend_from_slice(charge, &val_len.to_le_bytes())?;

        payload_cursor = val_off.checked_add(val_len).ok_or_else(overflow_resource)?;
    }

    let mut cursor = SealedBytesRowCursor::new(regions)?;
    for row in 0..total_rows {
        work.check_cancelled(parts)?;
        if cursor.peek() == Some(row) {
            cursor.bump(regions)?;
            continue;
        }
        out.extend_from_slice(charge, bound.metadata.value(row))?;
        out.extend_from_slice(charge, bound.value.value(row))?;
    }
    Ok(())
}

/// Convert `value` to `u32` or fail with [`HistoryError::Resource`].
///
/// # Errors
///
/// Returns [`HistoryError::Resource`] when `value > u32::MAX`.
fn to_u32_resource(value: usize) -> Result<u32, HistoryError> {
    u32::try_from(value).map_err(|_| overflow_resource())
}

/// Resource error for archive sizes exceeding `u32` offsets.
const fn overflow_resource() -> HistoryError {
    HistoryError::Resource {
        requested: usize::MAX,
    }
}

/// Archive-level corruption error.
const fn corrupt(detail: &'static str) -> HistoryError {
    HistoryError::Corrupt { region: 0, detail }
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;
