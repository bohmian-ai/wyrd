//! File-local exact identifier encoding on [`EncodedIdentity`], detached
//! reader [`ReopenedIdentity`], and exact batch fallback.
//!
//! [`EncodedIdentity::encode`] resolves the bound field once into a concrete
//! typed traversal (keeping scalar and repeated extraction distinct) and builds
//! separately addressable detached ranges. [`ReopenedIdentity::open`] reopens
//! those detached ranges without builder or batch state, admits any optional
//! Bloom state once for reuse across probes, verifies full key equality against
//! the sorted directory, and validates coordinate integrity before returning
//! visible file-local row coordinates.
//!
//! When an index is absent (uncovered file), [`exact_lookup`] and
//! [`exact_lookup_many`] execute the same single-dispatch traversal and key
//! comparison rules directly against the Arrow column.

use std::ops::Range;

use arrow::array::{GenericListArray, OffsetSizeTrait, StructArray};
use arrow::record_batch::RecordBatch;

use super::binding::{
    ExtractionMode, IdentityBinding, KeyShape, LeafReader, TraversalConsumer, VisibilityMask,
    drive_repeated_rows, drive_scalar_rows,
};
use super::error::{IdentityError, coordinate};
use super::format::{
    BorrowedBloom, DetachedIdentityRanges, EncodeHeaderInput, EncodedIdentity, ExtractionRef,
    IdentityBuildOptions, ParsedMetadata, decode_row_range_into, encode_ranges, find_key_row_range,
    parse_metadata, validate_range_headers,
};
use super::work::{Charged, IdentityWork, WorkUnit};
use crate::vortex::text::ChargeKind;

/// Single-dispatch traversal consumer collecting `(key_span, row)` pairs into
/// admitted scratch buffers for [`EncodedIdentity::encode`].
struct CollectKeysConsumer<'a> {
    /// Admitted key arena holding extracted raw key bytes.
    key_arena: &'a mut Charged<u8>,
    /// Admitted `(arena_span, row_u32)` pairs awaiting sorting and deduplication.
    entries: &'a mut Charged<(Range<usize>, u32)>,
}

impl CollectKeysConsumer<'_> {
    /// Appends one extracted key and row coordinate into admitted scratch.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] if coordinates overflow `u32`, or
    /// [`IdentityError::Resource`] / [`IdentityError::Cancelled`] /
    /// [`IdentityError::Deadline`] on admission refusal or interruption.
    fn push_entry(
        &mut self,
        row: usize,
        key: &[u8],
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        let row_u32 = coordinate(row, "row coordinate")?;
        let start = self.key_arena.len();
        self.key_arena.extend_from_slice(key, work)?;
        let end = self.key_arena.len();
        self.entries.push((start..end, row_u32), work)
    }
}

impl<'a> TraversalConsumer<'a> for CollectKeysConsumer<'_> {
    type Output = ();

    fn run_scalar<L: LeafReader<'a>>(
        mut self,
        rows: usize,
        values: L,
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        drive_scalar_rows(rows, values, work, |row, key, work| {
            self.push_entry(row, key, work)
        })
    }

    fn run_repeated<O: OffsetSizeTrait, L: LeafReader<'a>>(
        mut self,
        rows: usize,
        list: &'a GenericListArray<O>,
        elements: &'a StructArray,
        values: L,
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        drive_repeated_rows(
            rows,
            list,
            elements,
            values,
            None,
            work,
            |row, key, work| {
                self.push_entry(row, key, work)?;
                Ok(false)
            },
        )
    }
}

impl EncodedIdentity {
    /// Encodes every non-null key of the field bound by `binding` in `batch`.
    ///
    /// Resolves the field identity and concrete traversal once before walking
    /// rows. Duplicate keys within the same row (e.g., repeated links to the
    /// same target trace) are deduplicated so each `(key, row)` pair appears at
    /// most once, preserving sorted file-local row order. Null values and null
    /// list elements are excluded and never form a group.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when `binding` fails to resolve on
    /// `batch` or coordinates overflow `u32`, [`IdentityError::Resource`] when
    /// scratch or output admission fails, and [`IdentityError::Cancelled`] /
    /// [`IdentityError::Deadline`] when interrupted.
    pub fn encode(
        batch: &RecordBatch,
        binding: &IdentityBinding,
        options: IdentityBuildOptions,
        work: &mut IdentityWork,
    ) -> Result<Self, IdentityError> {
        work.check()?;
        let resolved = binding.resolve_batch(batch)?;
        let row_count = coordinate(resolved.len(), "batch rows")?;

        let mut key_arena: Charged<u8> = Charged::new(work, ChargeKind::Scratch);
        let mut entries: Charged<(Range<usize>, u32)> = Charged::new(work, ChargeKind::Scratch);

        resolved.execute(
            CollectKeysConsumer {
                key_arena: &mut key_arena,
                entries: &mut entries,
            },
            work,
        )?;

        work.check()?;
        entries.sort_unstable_by(|a, b| {
            key_arena[a.0.clone()]
                .cmp(&key_arena[b.0.clone()])
                .then(a.1.cmp(&b.1))
        });
        entries.dedup_in_place(|left, right| {
            left.1 == right.1 && key_arena[left.0.clone()] == key_arena[right.0.clone()]
        });

        let mut distinct_keys = 0usize;
        let mut total_key_bytes = 0usize;
        let mut prev_range: Option<&Range<usize>> = None;
        for (range, _) in entries.iter() {
            let is_new =
                prev_range.is_none_or(|prev| key_arena[prev.clone()] != key_arena[range.clone()]);
            if is_new {
                distinct_keys += 1;
                total_key_bytes = total_key_bytes
                    .checked_add(range.len())
                    .ok_or_else(|| IdentityError::invalid("distinct key bytes overflow"))?;
            }
            prev_range = Some(range);
        }

        let distinct_u32 = coordinate(distinct_keys, "distinct keys")?;
        let total_entries = coordinate(entries.len(), "row entries")?;
        let encoded = encode_ranges(
            &EncodeHeaderInput {
                binding,
                effective_field_id: resolved.effective_field_id(),
                effective_child_field_id: resolved.effective_child_field_id(),
                row_count,
                distinct_keys: distinct_u32,
                total_entries,
                total_key_bytes,
                options,
            },
            &entries,
            &key_arena,
            work,
        )?;
        drop((entries, key_arena));
        Ok(encoded)
    }
}

/// Reopened immutable file-local exact identifier index reader.
///
/// Borrows detached byte ranges with zero references to builder state or input
/// Arrow batches, and retains only borrowed O(1) header framing for optional
/// Bloom pruning without per-open copies.
#[derive(Debug)]
pub struct ReopenedIdentity<'a> {
    /// Detached immutable byte ranges.
    ranges: DetachedIdentityRanges<'a>,
    /// Row count in the indexed file/batch.
    row_count: u32,
    /// Number of distinct keys.
    distinct_keys: u32,
    /// Total `(key, row)` entries.
    total_entries: u32,
    /// Resolved key shape.
    key_shape: KeyShape,
    /// Optional effective field ID.
    effective_field_id: Option<i32>,
    /// Optional borrowed paged Bloom view probed lazily without heap allocation.
    bloom: Option<BorrowedBloom<'a>>,
}

impl<'a> ReopenedIdentity<'a> {
    /// Reopens detached immutable index ranges against `binding` in strict O(1)
    /// time without copying Bloom bitsets or scanning directory/row payloads.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] if any required header or enclosing
    /// range framing fails validation, [`IdentityError::Invalid`] if the ranges
    /// belong to a different field or key shape than `binding`, and
    /// interruptions observed at entry.
    pub fn open(
        ranges: DetachedIdentityRanges<'a>,
        binding: &IdentityBinding,
        work: &mut IdentityWork,
    ) -> Result<Self, IdentityError> {
        work.check()?;
        let meta = parse_metadata(ranges.metadata, work)?;
        validate_binding_compatibility(&meta, binding)?;
        let bloom = validate_range_headers(&meta, ranges, work)?;
        Ok(Self {
            ranges,
            row_count: meta.row_count,
            distinct_keys: meta.distinct_keys,
            total_entries: meta.total_entries,
            key_shape: meta.key_shape,
            effective_field_id: meta.effective_field_id,
            bloom,
        })
    }

    /// Returns the total number of rows in the indexed file/batch.
    #[must_use]
    pub const fn row_count(&self) -> u32 {
        self.row_count
    }

    /// Returns the number of distinct non-null keys in this file's index.
    #[must_use]
    pub const fn distinct_keys(&self) -> u32 {
        self.distinct_keys
    }

    /// Returns the key shape of this index.
    #[must_use]
    pub const fn key_shape(&self) -> KeyShape {
        self.key_shape
    }

    /// Returns the effective `PARQUET:field_id` recorded in metadata, if any.
    #[must_use]
    pub const fn effective_field_id(&self) -> Option<i32> {
        self.effective_field_id
    }

    /// Looks up all visible file-local row coordinates matching `key`.
    ///
    /// Returned coordinates are strictly ascending in file-local row order.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when `key` violates the bound key
    /// shape or `visibility` row count mismatches, [`IdentityError::Corrupt`]
    /// on corrupt directory, checksum, or row coordinates,
    /// [`IdentityError::Resource`] on refused reservations, and interruptions
    /// observed during lookup or decode.
    pub fn lookup(
        &self,
        key: &[u8],
        visibility: Option<&VisibilityMask>,
        work: &mut IdentityWork,
    ) -> Result<Charged<u32>, IdentityError> {
        work.check()?;
        let target = self.key_shape.validate_bytes_metered(key, work)?;
        if let Some(vis) = visibility {
            vis.ensure_rows(usize::try_from(self.row_count).unwrap_or(usize::MAX))?;
        }

        if self.distinct_keys == 0 {
            return Ok(Charged::new(work, ChargeKind::Output));
        }

        if let Some(bloom) = self.bloom {
            work.record(|probe| &mut probe.bloom_probes, 1);
            let may_contain = bloom.may_contain(target, work)?;
            work.advance(WorkUnit::Keys, 1)?;
            if !may_contain {
                work.record(|probe| &mut probe.bloom_pruned, 1);
                return Ok(Charged::new(work, ChargeKind::Output));
            }
        }

        work.record(|probe| &mut probe.lookup_range_reads, 1);
        let Some(key_slice) = find_key_row_range(
            self.ranges.key_directory,
            self.key_shape,
            self.distinct_keys,
            self.total_entries,
            target,
            work,
        )?
        else {
            return Ok(Charged::new(work, ChargeKind::Output));
        };

        let mut out = Charged::new(work, ChargeKind::Output);
        work.record(|probe| &mut probe.lookup_range_reads, 1);
        decode_row_range_into(
            self.ranges.row_ids,
            key_slice,
            self.row_count,
            |row| visibility.is_none_or(|vis| vis.is_visible(row)),
            &mut out,
            work,
        )?;
        Ok(out)
    }

    /// Looks up all visible file-local row coordinates matching any key in `keys`.
    ///
    /// Reuses the borrowed paged Bloom view lazily across every key probe and
    /// returns sorted, deduplicated coordinates in file-local row order.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::lookup`] without emitting partial output.
    pub fn lookup_many(
        &self,
        keys: &[&[u8]],
        visibility: Option<&VisibilityMask>,
        work: &mut IdentityWork,
    ) -> Result<Charged<u32>, IdentityError> {
        work.check()?;
        if let Some(vis) = visibility {
            vis.ensure_rows(usize::try_from(self.row_count).unwrap_or(usize::MAX))?;
        }
        let mut validated = 0usize;
        while validated < keys.len() {
            let take = (keys.len() - validated).min(work.room(WorkUnit::Keys));
            for &key in &keys[validated..validated + take] {
                self.key_shape.validate_bytes_metered(key, work)?;
            }
            validated += take;
            work.advance(WorkUnit::Keys, take)?;
        }

        let mut merged = Charged::new(work, ChargeKind::Output);
        if self.distinct_keys == 0 || keys.is_empty() {
            return Ok(merged);
        }

        for &key in keys {
            if let Some(bloom) = self.bloom {
                work.record(|probe| &mut probe.bloom_probes, 1);
                let may_contain = bloom.may_contain(key, work)?;
                work.advance(WorkUnit::Keys, 1)?;
                if !may_contain {
                    work.record(|probe| &mut probe.bloom_pruned, 1);
                    continue;
                }
            }

            work.record(|probe| &mut probe.lookup_range_reads, 1);
            let Some(key_slice) = find_key_row_range(
                self.ranges.key_directory,
                self.key_shape,
                self.distinct_keys,
                self.total_entries,
                key,
                work,
            )?
            else {
                work.advance(WorkUnit::Keys, 1)?;
                continue;
            };

            work.record(|probe| &mut probe.lookup_range_reads, 1);
            decode_row_range_into(
                self.ranges.row_ids,
                key_slice,
                self.row_count,
                |row| visibility.is_none_or(|vis| vis.is_visible(row)),
                &mut merged,
                work,
            )?;
        }

        merged.sort_and_dedup();
        Ok(merged)
    }
}

/// Verifies that opened index metadata matches the caller's `binding`,
/// honoring effective field IDs across renames while rejecting missing or
/// conflicting IDs.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] if the key shape, field ID, column name,
/// or extraction mode mismatches `binding`.
fn validate_binding_compatibility(
    meta: &ParsedMetadata<'_>,
    binding: &IdentityBinding,
) -> Result<(), IdentityError> {
    if meta.key_shape != binding.key_shape() {
        return Err(IdentityError::invalid(format!(
            "index key shape {:?} does not match binding {:?}",
            meta.key_shape,
            binding.key_shape()
        )));
    }
    match (binding.field_id(), meta.effective_field_id) {
        (Some(expected), Some(actual)) => {
            if expected != actual {
                return Err(IdentityError::invalid(format!(
                    "index field id {actual} does not match binding {expected}"
                )));
            }
        }
        (Some(expected), None) => {
            return Err(IdentityError::invalid(format!(
                "index has no effective field id, binding requires {expected}"
            )));
        }
        (None, _) => {
            if meta.column_name != binding.column_name() {
                return Err(IdentityError::invalid(format!(
                    "index column {:?} does not match binding {:?}",
                    meta.column_name,
                    binding.column_name()
                )));
            }
        }
    }
    match (&meta.extraction, binding.extraction()) {
        (ExtractionRef::Scalar, ExtractionMode::Scalar) => {}
        (
            ExtractionRef::RepeatedStructField {
                field_name: meta_name,
                field_id: meta_id,
            },
            ExtractionMode::RepeatedStructField {
                field_name: bind_name,
                field_id: bind_id,
            },
        ) => match (*bind_id, *meta_id) {
            (Some(expected), Some(actual)) => {
                if expected != actual {
                    return Err(IdentityError::invalid(format!(
                        "index child field id {actual} does not match binding {expected}"
                    )));
                }
            }
            (Some(expected), None) => {
                return Err(IdentityError::invalid(format!(
                    "index child field has no effective id, binding requires {expected}"
                )));
            }
            (None, _) => {
                if *meta_name != bind_name.as_str() {
                    return Err(IdentityError::invalid(format!(
                        "index child field {meta_name:?} does not match binding {bind_name:?}"
                    )));
                }
            }
        },
        _ => {
            return Err(IdentityError::invalid(
                "index extraction mode does not match binding",
            ));
        }
    }
    Ok(())
}

/// Single-dispatch traversal consumer evaluating exact key membership directly
/// on an Arrow batch for [`exact_lookup_many`].
struct ExactLookupConsumer<'a> {
    /// Target keys validated against the column's [`KeyShape`].
    keys: &'a [&'a [u8]],
    /// Optional caller-supplied row visibility mask.
    visibility: Option<&'a VisibilityMask>,
    /// Output buffer holding matching visible file-local row coordinates.
    out: &'a mut Charged<u32>,
}

impl ExactLookupConsumer<'_> {
    /// Compares `candidate` against every target key and records full-key checks.
    fn matches_any(&self, candidate: &[u8], work: &mut IdentityWork) -> bool {
        for &target in self.keys {
            work.record(|probe| &mut probe.full_key_comparisons, 1);
            if candidate == target {
                return true;
            }
        }
        false
    }
}

impl<'a> TraversalConsumer<'a> for ExactLookupConsumer<'_> {
    type Output = ();

    fn run_scalar<L: LeafReader<'a>>(
        self,
        rows: usize,
        values: L,
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        let mut row = 0usize;
        while row < rows {
            let take = (rows - row).min(work.room(super::work::WorkUnit::Rows));
            for current in row..row + take {
                if self.visibility.is_some_and(|vis| !vis.is_visible(current)) {
                    continue;
                }
                if let Some(candidate) = values.key_at(current)
                    && self.matches_any(candidate, work)
                {
                    let row_u32 = coordinate(current, "row coordinate")?;
                    self.out.push(row_u32, work)?;
                }
            }
            row += take;
            work.advance(super::work::WorkUnit::Rows, take)?;
        }
        Ok(())
    }

    fn run_repeated<O: OffsetSizeTrait, L: LeafReader<'a>>(
        self,
        rows: usize,
        list: &'a GenericListArray<O>,
        elements: &'a StructArray,
        values: L,
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        drive_repeated_rows(
            rows,
            list,
            elements,
            values,
            self.visibility,
            work,
            |row, candidate, work| {
                if self.matches_any(candidate, work) {
                    let row_u32 = coordinate(row, "row coordinate")?;
                    self.out.push(row_u32, work)?;
                    return Ok(true);
                }
                Ok(false)
            },
        )
    }
}

/// Evaluates exact key equality directly against `batch` when index coverage is
/// absent, returning matching visible file-local row coordinates in file order.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `binding` fails to resolve, `key`
/// violates `binding.key_shape()`, or `visibility` row count mismatches;
/// [`IdentityError::Resource`] when output admission fails; and interruptions
/// observed during scanning.
pub fn exact_lookup(
    batch: &RecordBatch,
    binding: &IdentityBinding,
    key: &[u8],
    visibility: Option<&VisibilityMask>,
    work: &mut IdentityWork,
) -> Result<Charged<u32>, IdentityError> {
    exact_lookup_many(batch, binding, &[key], visibility, work)
}

/// Evaluates exact key equality for `keys` directly against `batch` when index
/// coverage is absent, returning matching visible file-local row coordinates
/// in file order without duplicates.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `binding` fails to resolve, any key
/// violates `binding.key_shape()`, or `visibility` row count mismatches;
/// [`IdentityError::Resource`] when output admission fails; and interruptions
/// observed during scanning.
pub fn exact_lookup_many(
    batch: &RecordBatch,
    binding: &IdentityBinding,
    keys: &[&[u8]],
    visibility: Option<&VisibilityMask>,
    work: &mut IdentityWork,
) -> Result<Charged<u32>, IdentityError> {
    work.check()?;
    let resolved = binding.resolve_batch(batch)?;
    if let Some(vis) = visibility {
        vis.ensure_rows(resolved.len())?;
    }
    for &key in keys {
        binding.key_shape().validate_bytes_metered(key, work)?;
    }

    let mut out = Charged::new(work, ChargeKind::Output);
    if keys.is_empty() || resolved.is_empty() {
        return Ok(out);
    }

    work.record(|probe| &mut probe.exact_fallback_scans, 1);
    resolved.execute(
        ExactLookupConsumer {
            keys,
            visibility,
            out: &mut out,
        },
        work,
    )?;
    Ok(out)
}
