//! Span-consumer bindings, metadata/body projections, and 1-hop inbound-link
//! / conversation retrieval over detached file-local indexes.
//!
//! Relationship expansion lives strictly outside key lookup and comparison:
//! - [`span_trace_id_binding`], [`span_incoming_link_binding`], and
//!   [`span_conversation_id_binding`] construct generic [`IdentityBinding`]s
//!   from [`SPAN_FIELDS`] and [`SPAN_LINK_FIELDS`].
//! - [`resolve_direct_linked_traces`] resolves visible linking rows first
//!   before deriving direct linking trace IDs via single-dispatch scalar
//!   extraction, then resolves all visible direct owners across all files in
//!   each file's service/time row order without expanding indirect hops or
//!   duplicating rows.
//! - [`resolve_conversation_across_files`] resolves non-null conversation IDs
//!   independently of trace ownership and incoming links.
//! - [`select_span_metadata`] reads only [`FieldClass::Metadata`] columns
//!   with zero body decodes while admitting both row structs and owned string
//!   bytes, while [`decode_span_bodies`] decodes `attributes` Variant payloads
//!   as the positive body-decode control.

use std::ops::Deref;

use arrow::array::{
    Array, ArrayRef, BinaryArray, FixedSizeBinaryArray, Int32Array, Int64Array, StringArray,
    StructArray, TimestampNanosecondArray,
};
use arrow::compute::{SortColumn, SortOptions, lexsort_to_indices, take};
use arrow::record_batch::RecordBatch;
use base64::Engine as _;
use parquet_variant::Variant;
use wyrd_queue::variant::variant_cell_to_json;

use super::binding::{IdentityBinding, KeyShape, VisibilityMask};
use super::error::{IdentityError, coordinate};
use super::index::{ReopenedIdentity, exact_lookup, exact_lookup_many};
use super::work::{Charged, IdentityCharge, IdentityWork, WorkUnit};
use crate::tables::fields::{CanonicalField, FieldClass};
use crate::tables::traces::spans::{SPAN_FIELDS, SPAN_LINK_FIELDS};
use crate::vortex::text::ChargeKind;

/// Canonical column name for owning trace identifiers in `bifrost.traces.spans`.
const TRACE_ID_COL: &str = "trace_id";
/// Canonical column name for incoming span links in `bifrost.traces.spans`.
const LINKS_COL: &str = "links";
/// Canonical column name for promoted conversation identifiers in `bifrost.traces.spans`.
const CONVERSATION_ID_COL: &str = "gen_ai_conversation_id";

/// Looks up a declared field in `fields`.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `name` is absent from `fields`.
fn span_field(fields: &[CanonicalField], name: &str) -> Result<CanonicalField, IdentityError> {
    fields
        .iter()
        .copied()
        .find(|field| field.name == name)
        .ok_or_else(|| IdentityError::invalid(format!("missing canonical span field {name:?}")))
}

/// Builds the [`IdentityBinding`] for scalar owning `trace_id` (`FixedBinary(16)`).
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `field_id` is non-positive or the
/// canonical field declaration is incompatible.
pub fn span_trace_id_binding(field_id: Option<i32>) -> Result<IdentityBinding, IdentityError> {
    let field = span_field(SPAN_FIELDS, TRACE_ID_COL)?;
    IdentityBinding::scalar(field_id, field.name, KeyShape::FixedBinary(16))
}

/// Builds the [`IdentityBinding`] for repeated incoming link targets
/// (`links[*].trace_id`, `FixedBinary(16)`).
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when any field ID is non-positive or the
/// canonical field declaration is incompatible.
pub fn span_incoming_link_binding(
    links_field_id: Option<i32>,
    link_trace_id_field_id: Option<i32>,
) -> Result<IdentityBinding, IdentityError> {
    let links = span_field(SPAN_FIELDS, LINKS_COL)?;
    let link_trace = span_field(&SPAN_LINK_FIELDS, TRACE_ID_COL)?;
    IdentityBinding::repeated_struct_field(
        links_field_id,
        links.name,
        link_trace_id_field_id,
        link_trace.name,
        KeyShape::FixedBinary(16),
    )
}

/// Builds the [`IdentityBinding`] for nullable scalar `gen_ai_conversation_id` (`Utf8`).
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `field_id` is non-positive or the
/// canonical field declaration is incompatible.
pub fn span_conversation_id_binding(
    field_id: Option<i32>,
) -> Result<IdentityBinding, IdentityError> {
    let field = span_field(SPAN_FIELDS, CONVERSATION_ID_COL)?;
    IdentityBinding::scalar(field_id, field.name, KeyShape::Utf8)
}

/// One hourly or file-local span partition participating in retrieval.
#[derive(Clone, Copy, Debug)]
pub struct TraceFileSlice<'a> {
    /// Canonical projected span batch in file-local service/time row order.
    pub batch: &'a RecordBatch,
    /// Caller-supplied visibility mask for this file.
    pub visibility: &'a VisibilityMask,
    /// Optional reopened index for scalar owning `trace_id` (`None` falls back to exact scan).
    pub trace_id_index: Option<&'a ReopenedIdentity<'a>>,
    /// Optional reopened index for repeated `links[*].trace_id` (`None` falls back to exact scan).
    pub incoming_link_index: Option<&'a ReopenedIdentity<'a>>,
    /// Optional reopened index for scalar `gen_ai_conversation_id` (`None` falls back to exact scan).
    pub conversation_id_index: Option<&'a ReopenedIdentity<'a>>,
}

/// Matching file-local row coordinates for one file in a multi-file selection.
#[derive(Debug)]
pub struct FileRowSelection {
    /// Zero-based index of the file in the caller's slice.
    pub file_index: usize,
    /// Deduplicated matching visible row coordinates in file-local order.
    pub rows: Charged<u32>,
}

/// Resolves `target_trace_id` and every directly inbound-linking trace across
/// all `files`, applying visibility before deriving linking trace IDs.
///
/// Admits all proportional scratch and output collections before growth.
/// Preserves file-local service/time row order, excludes hidden witnesses and
/// indirect (two-hop) links, includes unlinked siblings of direct linking
/// traces in other files, and deduplicates output coordinates even when a
/// witness span carries duplicate links.
///
/// # Errors
///
/// Returns [`IdentityError`] on invalid bindings/visibility, corrupt required
/// ranges, memory refusal, or interruption without returning partial results.
pub fn resolve_direct_linked_traces(
    files: &[TraceFileSlice<'_>],
    target_trace_id: [u8; 16],
    trace_binding: &IdentityBinding,
    link_binding: &IdentityBinding,
    work: &mut IdentityWork,
) -> Result<Charged<FileRowSelection>, IdentityError> {
    work.check()?;
    for file in files {
        file.visibility.ensure_rows(file.batch.num_rows())?;
    }

    let mut allowed_traces: Charged<[u8; 16]> = Charged::new(work, ChargeKind::Scratch);
    allowed_traces.push(target_trace_id, work)?;

    for file in files {
        let linking_rows = match file.incoming_link_index {
            Some(reopened) => reopened.lookup(&target_trace_id, Some(file.visibility), work)?,
            None => exact_lookup(
                file.batch,
                link_binding,
                &target_trace_id,
                Some(file.visibility),
                work,
            )?,
        };
        if linking_rows.is_empty() {
            continue;
        }

        let resolved_owners = trace_binding.resolve_batch(file.batch)?;
        resolved_owners.collect_scalar_keys_for_rows(
            &linking_rows,
            work,
            |owner_slice| {
                owner_slice
                    .try_into()
                    .map_err(|_| IdentityError::invalid("owning trace_id is not 16 bytes"))
            },
            |owner, work| {
                if !allowed_traces.contains(&owner) {
                    allowed_traces.push(owner, work)?;
                }
                Ok(())
            },
        )?;
    }

    allowed_traces.sort_and_dedup();
    let mut key_refs: Charged<&[u8]> =
        Charged::with_capacity(allowed_traces.len(), work, ChargeKind::Scratch)?;
    for trace in allowed_traces.iter() {
        key_refs.push(trace.as_slice(), work)?;
    }

    let mut selections = Charged::with_capacity(files.len(), work, ChargeKind::Output)?;
    for (file_index, file) in files.iter().enumerate() {
        let rows = match file.trace_id_index {
            Some(reopened) => reopened.lookup_many(&key_refs, Some(file.visibility), work)?,
            None => exact_lookup_many(
                file.batch,
                trace_binding,
                &key_refs,
                Some(file.visibility),
                work,
            )?,
        };
        selections.push(FileRowSelection { file_index, rows }, work)?;
    }

    drop(key_refs);
    drop(allowed_traces);
    Ok(selections)
}

/// Independent direct exact walk over raw batches in service/time order for
/// 1-hop inbound-linked trace retrieval.
///
/// Applies visibility before reading linking trace IDs, then scans every file
/// in file-local row order for direct owners.
///
/// # Errors
///
/// Returns [`IdentityError`] on invalid bindings/visibility, resource refusal,
/// or interruption.
pub fn exact_direct_linked_trace_walk(
    files: &[(&RecordBatch, &VisibilityMask)],
    target_trace_id: [u8; 16],
    trace_binding: &IdentityBinding,
    link_binding: &IdentityBinding,
    work: &mut IdentityWork,
) -> Result<Charged<FileRowSelection>, IdentityError> {
    work.check()?;
    let mut slices = Charged::with_capacity(files.len(), work, ChargeKind::Scratch)?;
    for &(batch, visibility) in files {
        slices.push(
            TraceFileSlice {
                batch,
                visibility,
                trace_id_index: None,
                incoming_link_index: None,
                conversation_id_index: None,
            },
            work,
        )?;
    }
    resolve_direct_linked_traces(&slices, target_trace_id, trace_binding, link_binding, work)
}

/// Resolves visible rows matching `conversation_id` across all `files`.
///
/// Missing/null conversation IDs (`None`) never form a group and return empty
/// selections for every file without performing lookups.
///
/// # Errors
///
/// Returns [`IdentityError`] on invalid bindings/visibility, corrupt required
/// ranges, resource refusal, or interruption without partial output.
pub fn resolve_conversation_across_files(
    files: &[TraceFileSlice<'_>],
    conversation_id: Option<&str>,
    conversation_binding: &IdentityBinding,
    work: &mut IdentityWork,
) -> Result<Charged<FileRowSelection>, IdentityError> {
    work.check()?;
    for file in files {
        file.visibility.ensure_rows(file.batch.num_rows())?;
    }

    let mut selections = Charged::with_capacity(files.len(), work, ChargeKind::Output)?;
    let Some(target_id) = conversation_id else {
        for file_index in 0..files.len() {
            selections.push(
                FileRowSelection {
                    file_index,
                    rows: Charged::new(work, ChargeKind::Output),
                },
                work,
            )?;
        }
        return Ok(selections);
    };

    for (file_index, file) in files.iter().enumerate() {
        let rows = match file.conversation_id_index {
            Some(reopened) => reopened.lookup(target_id.as_bytes(), Some(file.visibility), work)?,
            None => exact_lookup(
                file.batch,
                conversation_binding,
                target_id.as_bytes(),
                Some(file.visibility),
                work,
            )?,
        };
        selections.push(FileRowSelection { file_index, rows }, work)?;
        #[cfg(test)]
        notify_after_file_selection(file_index, selections.len(), work);
    }
    Ok(selections)
}

/// Type of the test-only observer invoked right after a file selection commits.
#[cfg(test)]
type AfterFileSelectionHook = Box<dyn FnMut(usize, usize, &mut IdentityWork)>;

#[cfg(test)]
thread_local! {
    /// Active test hook invoked after each completed file inside
    /// [`resolve_conversation_across_files`].
    static AFTER_FILE_SELECTION_HOOK: std::cell::RefCell<Option<AfterFileSelectionHook>> =
        std::cell::RefCell::new(None);
}

/// Installs a one-shot scope hook called after each file finishes in
/// [`resolve_conversation_across_files`].
#[cfg(test)]
pub(super) fn with_after_file_selection_hook_for_test<R>(
    hook: impl FnMut(usize, usize, &mut IdentityWork) + 'static,
    operation: impl FnOnce() -> R,
) -> R {
    let previous = AFTER_FILE_SELECTION_HOOK.with(|cell| cell.borrow_mut().replace(Box::new(hook)));
    let result = operation();
    AFTER_FILE_SELECTION_HOOK.with(|cell| *cell.borrow_mut() = previous);
    result
}

/// Invokes the active [`AFTER_FILE_SELECTION_HOOK`] if one is installed.
#[cfg(test)]
fn notify_after_file_selection(file_index: usize, selections_len: usize, work: &mut IdentityWork) {
    let mut active = AFTER_FILE_SELECTION_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = active.as_mut() {
        hook(file_index, selections_len, work);
    }
    AFTER_FILE_SELECTION_HOOK.with(|cell| *cell.borrow_mut() = active);
}

/// Projected span metadata fields selected without decoding message bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanMetadataRow {
    /// 16-byte owning trace identifier.
    pub trace_id: [u8; 16],
    /// 8-byte span identifier.
    pub span_id: [u8; 8],
    /// Optional 8-byte parent span identifier.
    pub parent_span_id: Option<[u8; 8]>,
    /// Span operation name.
    pub name: String,
    /// OTLP span kind.
    pub kind: i32,
    /// Start timestamp in UTC nanoseconds.
    pub start_time_unix_nano: i64,
    /// End timestamp in UTC nanoseconds.
    pub end_time_unix_nano: i64,
    /// Duration in nanoseconds.
    pub duration_nano: i64,
    /// Optional status code.
    pub status_code: Option<i32>,
    /// Optional promoted `service_name`.
    pub service_name: Option<String>,
    /// Optional promoted `gen_ai_conversation_id`.
    pub gen_ai_conversation_id: Option<String>,
}

/// Selected metadata rows with live reservations covering both the row structs
/// and every owned nested `String` buffer without allocating a shadow byte buffer.
#[derive(Debug)]
pub struct ChargedSpanMetadata {
    /// Admitted row structs.
    rows: Charged<SpanMetadataRow>,
    /// Reservation-only byte admission covering all owned `String` heap payloads.
    _string_charge: IdentityCharge,
}

impl Deref for ChargedSpanMetadata {
    type Target = [SpanMetadataRow];

    /// Borrows the projected metadata rows.
    fn deref(&self) -> &[SpanMetadataRow] {
        &self.rows
    }
}

/// Decoded span body payloads with live reservations covering both JSON value
/// structs and actual decoded nested heap allocations without a shadow buffer.
#[derive(Debug)]
pub struct ChargedSpanBodies {
    /// Admitted decoded JSON values.
    values: Charged<serde_json::Value>,
    /// Reservation-only byte admission covering decoded nested JSON heap storage.
    _payload_charge: IdentityCharge,
}

impl Deref for ChargedSpanBodies {
    type Target = [serde_json::Value];

    /// Borrows the decoded Variant JSON payloads.
    fn deref(&self) -> &[serde_json::Value] {
        &self.values
    }
}

/// Ensures `column_name` is declared with [`FieldClass::Metadata`] in [`SPAN_FIELDS`].
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] if `column_name` is not declared as
/// metadata in [`SPAN_FIELDS`] or is absent from `batch`.
fn require_metadata_column<'b>(
    batch: &'b RecordBatch,
    column_name: &str,
) -> Result<&'b ArrayRef, IdentityError> {
    let field = span_field(SPAN_FIELDS, column_name)?;
    if field.class != FieldClass::Metadata {
        return Err(IdentityError::invalid(format!(
            "column {column_name:?} is {:?}, not Metadata",
            field.class
        )));
    }
    batch.column_by_name(column_name).ok_or_else(|| {
        IdentityError::invalid(format!("span batch is missing column {column_name:?}"))
    })
}

/// Projects metadata-only columns for selected `rows` without touching or
/// decoding message body columns (`attributes`, `events`, `links`,
/// `status_message`, `resource_attributes`, `scope_attributes`).
///
/// Admits both the row vector and every owned string's heap byte length before
/// allocating.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `batch` lacks canonical metadata
/// columns or any coordinate in `rows` is out of bounds,
/// [`IdentityError::Resource`] on refused reservation, and interruptions
/// observed during projection.
pub fn select_span_metadata(
    batch: &RecordBatch,
    rows: &[u32],
    work: &mut IdentityWork,
) -> Result<ChargedSpanMetadata, IdentityError> {
    work.check()?;
    let trace_ids = require_metadata_column(batch, "trace_id")?
        .as_any()
        .downcast_ref::<FixedSizeBinaryArray>()
        .ok_or_else(|| IdentityError::invalid("trace_id is not FixedSizeBinary"))?;
    let span_ids = require_metadata_column(batch, "span_id")?
        .as_any()
        .downcast_ref::<FixedSizeBinaryArray>()
        .ok_or_else(|| IdentityError::invalid("span_id is not FixedSizeBinary"))?;
    let parent_span_ids = require_metadata_column(batch, "parent_span_id")?
        .as_any()
        .downcast_ref::<FixedSizeBinaryArray>()
        .ok_or_else(|| IdentityError::invalid("parent_span_id is not FixedSizeBinary"))?;
    let names = require_metadata_column(batch, "name")?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| IdentityError::invalid("name is not Utf8"))?;
    let kinds = require_metadata_column(batch, "kind")?
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| IdentityError::invalid("kind is not Int32"))?;
    let starts = require_metadata_column(batch, "start_time_unix_nano")?
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .ok_or_else(|| IdentityError::invalid("start_time_unix_nano is not TimestampNanosecond"))?;
    let ends = require_metadata_column(batch, "end_time_unix_nano")?
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .ok_or_else(|| IdentityError::invalid("end_time_unix_nano is not TimestampNanosecond"))?;
    let durations = require_metadata_column(batch, "duration_nano")?
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or_else(|| IdentityError::invalid("duration_nano is not Int64"))?;
    let status_codes = require_metadata_column(batch, "status_code")?
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| IdentityError::invalid("status_code is not Int32"))?;
    let service_names = require_metadata_column(batch, "service_name")?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| IdentityError::invalid("service_name is not Utf8"))?;
    let conversation_ids = require_metadata_column(batch, "gen_ai_conversation_id")?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| IdentityError::invalid("gen_ai_conversation_id is not Utf8"))?;

    let mut out = Charged::with_capacity(rows.len(), work, ChargeKind::Output)?;
    let mut string_charge = work.reserve_bytes(0, ChargeKind::Output)?;
    let num_rows = batch.num_rows();
    let mut idx = 0usize;
    while idx < rows.len() {
        let take_count = (rows.len() - idx).min(work.room(WorkUnit::Rows));
        for &row_u32 in &rows[idx..idx + take_count] {
            let row = usize::try_from(row_u32)
                .map_err(|_| IdentityError::invalid("row coordinate overflows usize"))?;
            if row >= num_rows {
                return Err(IdentityError::invalid(format!(
                    "selected row {row} exceeds batch row count {num_rows}"
                )));
            }
            let name_str = names.value(row);
            let svc_opt = service_names
                .is_valid(row)
                .then(|| service_names.value(row));
            let conv_opt = conversation_ids
                .is_valid(row)
                .then(|| conversation_ids.value(row));
            let owned_len = name_str
                .len()
                .saturating_add(svc_opt.map_or(0, str::len))
                .saturating_add(conv_opt.map_or(0, str::len));
            work.grow_charge(&mut string_charge, owned_len)?;

            let trace_id: [u8; 16] = trace_ids
                .value(row)
                .try_into()
                .map_err(|_| IdentityError::invalid("trace_id value is not 16 bytes"))?;
            let span_id: [u8; 8] = span_ids
                .value(row)
                .try_into()
                .map_err(|_| IdentityError::invalid("span_id value is not 8 bytes"))?;
            let parent_span_id = if parent_span_ids.is_valid(row) {
                let bytes: [u8; 8] = parent_span_ids
                    .value(row)
                    .try_into()
                    .map_err(|_| IdentityError::invalid("parent_span_id value is not 8 bytes"))?;
                Some(bytes)
            } else {
                None
            };
            out.push(
                SpanMetadataRow {
                    trace_id,
                    span_id,
                    parent_span_id,
                    name: name_str.to_owned(),
                    kind: kinds.value(row),
                    start_time_unix_nano: starts.value(row),
                    end_time_unix_nano: ends.value(row),
                    duration_nano: durations.value(row),
                    status_code: status_codes.is_valid(row).then(|| status_codes.value(row)),
                    service_name: svc_opt.map(str::to_owned),
                    gen_ai_conversation_id: conv_opt.map(str::to_owned),
                },
                work,
            )?;
        }
        idx += take_count;
        work.advance(WorkUnit::Rows, take_count)?;
    }
    Ok(ChargedSpanMetadata {
        rows: out,
        _string_charge: string_charge,
    })
}

/// Estimates nested heap storage (`String`, `Vec`, `serde_json::Map`) needed
/// when materializing `variant` into [`serde_json::Value`] without allocating.
fn measure_variant_json_heap_bytes(variant: &Variant<'_, '_>, depth: usize) -> usize {
    if depth >= 128 {
        return 0;
    }
    match variant {
        Variant::String(s) => s.len(),
        Variant::ShortString(s) => s.len(),
        Variant::Binary(b) => b.len().saturating_mul(2).saturating_add(24),
        Variant::Object(object) => {
            let count = object.len();
            let mut total = if count == 0 {
                0
            } else {
                // `serde_json::Map` uses `indexmap::IndexMap` under `preserve_order`:
                // `Vec<(usize /* hash */, String, Value)>` plus `hashbrown` index table.
                let buckets = if count < 4 {
                    4usize
                } else {
                    count
                        .saturating_mul(8)
                        .saturating_div(7)
                        .saturating_add(1)
                        .next_power_of_two()
                };
                let entries_bytes = count.saturating_mul(
                    size_of::<usize>()
                        .saturating_add(size_of::<String>())
                        .saturating_add(size_of::<serde_json::Value>()),
                );
                let table_bytes = buckets
                    .saturating_mul(size_of::<usize>())
                    .saturating_add(buckets.max(16))
                    .saturating_add(16);
                entries_bytes.saturating_add(table_bytes)
            };
            for (key, child) in object.iter() {
                total = total
                    .saturating_add(key.len())
                    .saturating_add(measure_variant_json_heap_bytes(&child, depth + 1));
            }
            total
        }
        Variant::List(list) => {
            let mut total = 0usize;
            for child in list.iter() {
                let elem_bytes = size_of::<serde_json::Value>()
                    .saturating_add(measure_variant_json_heap_bytes(&child, depth + 1));
                total = total.saturating_add(elem_bytes);
            }
            total
        }
        Variant::Date(_)
        | Variant::TimestampMicros(_)
        | Variant::TimestampNanos(_)
        | Variant::Time(_)
        | Variant::Uuid(_) => 32,
        _ => 0,
    }
}

/// Converts `variant` directly into [`serde_json::Value`] without serializing
/// an intermediate JSON text buffer, returning `None` for temporal/decimal
/// variants that delegate to [`variant_cell_to_json`].
fn try_variant_to_json_direct(
    variant: &Variant<'_, '_>,
    depth: usize,
) -> Option<serde_json::Value> {
    if depth >= 128 {
        return Some(serde_json::Value::Null);
    }
    match variant {
        Variant::Null => Some(serde_json::Value::Null),
        Variant::BooleanTrue => Some(serde_json::Value::Bool(true)),
        Variant::BooleanFalse => Some(serde_json::Value::Bool(false)),
        Variant::Int8(v) => Some(serde_json::Value::Number(i64::from(*v).into())),
        Variant::Int16(v) => Some(serde_json::Value::Number(i64::from(*v).into())),
        Variant::Int32(v) => Some(serde_json::Value::Number(i64::from(*v).into())),
        Variant::Int64(v) => Some(serde_json::Value::Number((*v).into())),
        Variant::Float(v) => Some(
            serde_json::Number::from_f64(f64::from(*v))
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
        ),
        Variant::Double(v) => Some(
            serde_json::Number::from_f64(*v)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
        ),
        Variant::String(s) => Some(serde_json::Value::String((*s).to_owned())),
        Variant::ShortString(s) => Some(serde_json::Value::String(s.as_str().to_owned())),
        Variant::Binary(b) => Some(serde_json::Value::String(
            base64::engine::general_purpose::STANDARD.encode(b),
        )),
        Variant::Uuid(u) => Some(serde_json::Value::String(u.to_string())),
        Variant::Object(object) => {
            let mut map = serde_json::Map::with_capacity(object.len());
            for (key, child) in object.iter() {
                let value = try_variant_to_json_direct(&child, depth + 1)?;
                map.insert(key.to_owned(), value);
            }
            Some(serde_json::Value::Object(map))
        }
        Variant::List(list) => {
            let mut items = Vec::with_capacity(list.len());
            for child in list.iter() {
                items.push(try_variant_to_json_direct(&child, depth + 1)?);
            }
            Some(serde_json::Value::Array(items))
        }
        _ => None,
    }
}

/// Decodes message-body `attributes` Variant payloads for selected `rows`,
/// recording `body_decodes` and admitting Variant payload bytes on [`IdentityWork`].
///
/// Serves as the positive control demonstrating that body decoding is
/// observed when span payloads are requested and absent during
/// [`select_span_metadata`].
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `attributes` is missing or malformed,
/// any row coordinate is out of bounds, or Variant decoding fails;
/// [`IdentityError::Resource`] on refused reservation; and interruptions.
pub fn decode_span_bodies(
    batch: &RecordBatch,
    rows: &[u32],
    work: &mut IdentityWork,
) -> Result<ChargedSpanBodies, IdentityError> {
    work.check()?;
    let attributes = batch
        .column_by_name("attributes")
        .ok_or_else(|| IdentityError::invalid("span batch is missing attributes column"))?;
    let variant_struct = attributes
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| IdentityError::invalid("attributes is not Variant Struct"))?;
    let metadata_col = variant_struct
        .column_by_name("metadata")
        .and_then(|c| c.as_any().downcast_ref::<BinaryArray>())
        .ok_or_else(|| IdentityError::invalid("attributes Variant lacks Binary metadata"))?;
    let value_col = variant_struct
        .column_by_name("value")
        .and_then(|c| c.as_any().downcast_ref::<BinaryArray>())
        .ok_or_else(|| IdentityError::invalid("attributes Variant lacks Binary value"))?;

    let num_rows = batch.num_rows();
    let mut out = Charged::with_capacity(rows.len(), work, ChargeKind::Output)?;
    let mut payload_charge = work.reserve_bytes(0, ChargeKind::Output)?;
    let mut idx = 0usize;
    while idx < rows.len() {
        let take_count = (rows.len() - idx).min(work.room(WorkUnit::Rows));
        for &row_u32 in &rows[idx..idx + take_count] {
            let row = usize::try_from(row_u32)
                .map_err(|_| IdentityError::invalid("row coordinate overflows usize"))?;
            if row >= num_rows {
                return Err(IdentityError::invalid(format!(
                    "selected row {row} exceeds batch row count {num_rows}"
                )));
            }
            let decoded = if attributes.is_null(row)
                || !metadata_col.is_valid(row)
                || !value_col.is_valid(row)
            {
                serde_json::Value::Null
            } else {
                let variant = Variant::try_new(metadata_col.value(row), value_col.value(row))
                    .map_err(|err| {
                        IdentityError::invalid(format!(
                            "failed to inspect span body Variant at {row}: {err:?}"
                        ))
                    })?;
                let bytes = measure_variant_json_heap_bytes(&variant, 0);
                work.grow_charge(&mut payload_charge, bytes)?;
                match try_variant_to_json_direct(&variant, 0) {
                    Some(value) => value,
                    None => variant_cell_to_json(attributes.as_ref(), row).map_err(|err| {
                        IdentityError::invalid(format!(
                            "failed to decode span body Variant at {row}: {err:?}"
                        ))
                    })?,
                }
            };
            work.record(|probe| &mut probe.body_decodes, 1);
            out.push(decoded, work)?;
        }
        idx += take_count;
        work.advance(WorkUnit::Rows, take_count)?;
    }
    Ok(ChargedSpanBodies {
        values: out,
        _payload_charge: payload_charge,
    })
}

/// Orders a projected canonical span batch into `SpansTable`'s service/time
/// layout (`deployment_environment` asc nulls first, `service_name` asc nulls
/// first, `service_version` asc nulls first, `start_time_unix_nano` desc).
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when required sort columns are missing or
/// Arrow sorting fails.
pub fn sort_span_batch_service_time(batch: &RecordBatch) -> Result<RecordBatch, IdentityError> {
    coordinate(batch.num_rows(), "batch rows")?;
    if batch.num_rows() <= 1 {
        return Ok(batch.clone());
    }
    let col =
        |name: &str, descending: bool, nulls_first: bool| -> Result<SortColumn, IdentityError> {
            let values = batch
                .column_by_name(name)
                .ok_or_else(|| IdentityError::invalid(format!("missing sort column {name:?}")))?;
            Ok(SortColumn {
                values: values.clone(),
                options: Some(SortOptions {
                    descending,
                    nulls_first,
                }),
            })
        };
    let sort_columns = vec![
        col("deployment_environment", false, true)?,
        col("service_name", false, true)?,
        col("service_version", false, true)?,
        col("start_time_unix_nano", true, false)?,
    ];
    let indices = lexsort_to_indices(&sort_columns, None)
        .map_err(|err| IdentityError::invalid(format!("service/time sort failed: {err}")))?;
    let columns: Vec<ArrayRef> = batch
        .columns()
        .iter()
        .map(|column| take(column.as_ref(), &indices, None))
        .collect::<Result<_, _>>()
        .map_err(|err| IdentityError::invalid(format!("service/time take failed: {err}")))?;
    RecordBatch::try_new(batch.schema(), columns)
        .map_err(|err| IdentityError::invalid(format!("sorted batch build failed: {err}")))
}
