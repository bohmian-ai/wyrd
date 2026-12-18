//! Authoritative streaming extraction of opt-in trace-owner sensitive attributes.
//!
//! Shared identically across exact evaluation, opt-in `WYHX` posting index construction, and
//! lazy single-occurrence winning excerpt reads so indexed and exact paths can never drift.
//!
//! - Uses `json.rs` metered `Cursor` and `variant.rs` container/metadata navigation with zero
//!   `serde_json::Value` trees and zero Rust call-stack recursion.
//! - Charges every scratch, decode, and container frame buffer through `TextWork`.
//! - Meters every scanned byte (including leading Unicode whitespace, keys, and large skipped
//!   strings) against [`WorkUnit::InputBytes`] (`<= 64 KiB` per check window).
//! - Excludes JSON syntax, unknown part types, external reference targets (`uri`/`ref`/etc.),
//!   malformed JSON (whole field produces zero hits), and non-UTF-8 binary values.

use super::binding::{HistoryBinding, SensitiveField};
use super::json::{Cursor, JsonErr, JsonScratch, Unescape};
use super::plan::{TextRef, resolve_path};
use super::search::{Field, PartKind};
use super::variant::{Container, Metadata, binary, string, value_len};
use crate::vortex::text::{ChargeKind, Charged, SearchError, TextWork, WorkUnit};

/// Provenance key inside an object frame so out-of-order JSON `"type"` filters stay exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceKey {
    /// `"content"` member.
    Content,
    /// `"text"` member.
    Text,
    /// `"response"` member.
    Response,
    /// Any other eligible non-reference key.
    Other,
}

/// One staged occurrence buffered in [`SensitiveScratch`] until the enclosing field validates.
#[derive(Clone, Copy, Debug)]
struct StagedOcc {
    /// Byte span in `SensitiveScratch::arena` for optional message role.
    role: Option<(usize, usize)>,
    /// Classified part kind (`Text` or `ToolResponse`).
    kind: PartKind,
    /// Zero-based message ordinal.
    message: usize,
    /// Zero-based part ordinal.
    part: usize,
    /// Zero-based text ordinal within the part (sibling identity for multi-string parts).
    text_ordinal: usize,
    /// Byte span in `SensitiveScratch::arena` for decoded UTF-8 text.
    text: (usize, usize),
    /// Byte offset of the source slice inside the row's Variant `value` bytes.
    val_off: usize,
    /// Byte length of the source slice inside the row's Variant `value` bytes.
    val_len: usize,
    /// Whether the source slice inside `value` is JSON-escaped (`true`) or raw UTF-8 (`false`).
    escaped: bool,
    /// Provenance key inside its owning JSON/Variant object.
    source_key: SourceKey,
}

/// Open frame in the iterative JSON sensitive walk.
#[derive(Clone, Copy, Debug)]
enum JsonFrame {
    /// Array `[...]` consuming elements one at a time.
    Array {
        /// `occs.len()` checkpoint on `[`.
        mark_occ: usize,
        /// Enclosing message role, if any.
        role: Option<(usize, usize)>,
        /// Fixed message ordinal passed down unless elements are message objects.
        message: usize,
        /// Next element index.
        index: usize,
        /// Top-level array directly at JSON root.
        is_root: bool,
        /// Array inside a `ToolResponse` `"response"` field (increments `text_ordinal`).
        is_response_list: bool,
        /// Enclosing part ordinal when `is_response_list` or nested inside a part.
        fixed_part: usize,
        /// Override part kind inherited from enclosing object/field.
        kind: PartKind,
        /// Source key inherited from enclosing member.
        source_key: SourceKey,
    },
    /// Object `{...}` consuming members one at a time.
    Object {
        /// `occs.len()` checkpoint on `{`.
        mark_occ: usize,
        /// `arena.len()` checkpoint on `{`.
        mark_arena: usize,
        /// Whether the next token is immediately after `{` (no `,` expected yet).
        first_member: bool,
        /// Inherited role from enclosing message frame, if any.
        parent_role: Option<(usize, usize)>,
        /// Explicit `"role"` string encountered inside this object, if any.
        own_role: Option<(usize, usize)>,
        /// Explicit `"type"` part classification (`Text` or `ToolResponse`), if present.
        typed_kind: Option<PartKind>,
        /// Set when `"type"` is present with an unknown or non-string value.
        unknown_type: bool,
        /// Whether `"parts"` was present on this object.
        has_parts: bool,
        /// Whether this object is a message element of a root array.
        root_elem: bool,
        /// Enclosing message ordinal.
        message: usize,
        /// Enclosing part ordinal.
        part: usize,
        /// Next `text_ordinal` for scalar values inside this object.
        next_text_ord: usize,
        /// Base part kind inherited from owning field/parent.
        base_kind: PartKind,
        /// Whether nested inside a `"response"` array.
        in_response_list: bool,
        /// Source key inherited from enclosing member when transparent.
        inherited_key: SourceKey,
    },
}

/// Classification of one Native Variant object's `"type"`/`"role"`/`"parts"` envelope.
struct NativeObjInfo {
    /// Explicit part type when `"type"` is `"text"` or `"tool_call_response"`.
    typed_kind: Option<PartKind>,
    /// True when `"type"` is present with an unknown or non-string value.
    unknown_type: bool,
    /// True when `"parts"` key is present on this object.
    has_parts: bool,
    /// True if this object has `"content"` (preferred over fallback `"text"` when typed `"text"`).
    has_content: bool,
    /// Optional explicit `"role"` span in `arena`.
    own_role: Option<(usize, usize)>,
}

/// Open frame in the iterative Native Variant sensitive walk.
#[derive(Clone, Copy, Debug)]
struct NativeFrame {
    /// Start byte offset of this Variant container within the resolved field slice.
    start: usize,
    /// Exclusive end byte offset of this Variant container within the resolved field slice.
    end: usize,
    /// Next child index inside `Container`.
    next: usize,
    /// Total child count of this container.
    count: usize,
    /// Role span in `SensitiveScratch::arena`, if any.
    role: Option<(usize, usize)>,
    /// Classified kind of this container (`Text` or `ToolResponse`).
    kind: PartKind,
    /// Enclosing message ordinal.
    message: usize,
    /// Enclosing part ordinal.
    part: usize,
    /// `occs.len()` checkpoint when container opened.
    mark_occ: usize,
    /// For typed `"text"` / `"tool_call_response"`, restrict admitted member keys.
    typed_only: Option<PartKind>,
    /// Compact bitflags (`FLAG_*`) capturing container classification.
    flags: u8,
}

/// Borrowed occurrence yielded by [`extract_field_occurrences`] after whole-field validation.
#[derive(Clone, Copy, Debug)]
pub(super) struct SensitiveOccurrence<'a> {
    /// Optional message role.
    pub(super) role: Option<&'a str>,
    /// Recorded part kind (`Text` or `ToolResponse`).
    pub(super) kind: PartKind,
    /// Zero-based message ordinal.
    pub(super) message: usize,
    /// Zero-based part ordinal.
    pub(super) part: usize,
    /// Zero-based text ordinal within the part (sibling identity for multi-string parts).
    pub(super) text_ordinal: usize,
    /// Validated UTF-8 text.
    pub(super) text: &'a str,
    /// Byte offset of the source slice inside the row's Variant `value` bytes.
    pub(super) val_off: usize,
    /// Byte length of the source slice inside the row's Variant `value` bytes.
    pub(super) val_len: usize,
    /// Whether the source slice requires JSON unescaping (`true`) or is raw UTF-8 (`false`).
    pub(super) escaped: bool,
}

/// Reusable `TextWork`-charged scratch buffers shared across row scans and excerpt reads.
pub(super) struct SensitiveScratch {
    /// Skip stack passed to [`Cursor::skip_metered`].
    json_skip_stack: Charged<u8>,
    /// Iterative walk stack for JSON containers.
    json_frames: Charged<JsonFrame>,
    /// Iterative walk stack for Native Variant containers.
    native_frames: Charged<NativeFrame>,
    /// Staged occurrences pending whole-field validation.
    occs: Charged<StagedOcc>,
    /// Contiguous UTF-8 arena backing staged roles and texts.
    arena: Charged<u8>,
    /// Scratch buffer for decoding key/type names when escaped.
    key_tmp: Charged<u8>,
}

impl SensitiveScratch {
    /// Allocates zero bytes upfront; all growth is admitted lazily via `work`.
    pub(super) fn new(work: &TextWork) -> Self {
        Self {
            json_skip_stack: Charged::new(work, ChargeKind::Scratch),
            json_frames: Charged::new(work, ChargeKind::Scratch),
            native_frames: Charged::new(work, ChargeKind::Scratch),
            occs: Charged::new(work, ChargeKind::Scratch),
            arena: Charged::new(work, ChargeKind::Scratch),
            key_tmp: Charged::new(work, ChargeKind::Scratch),
        }
    }

    /// Resets per-field staging buffers while retaining admitted capacity across rows.
    fn clear_field(&mut self) {
        self.json_skip_stack.clear();
        self.json_frames.clear();
        self.native_frames.clear();
        self.occs.clear();
        self.arena.clear();
        self.key_tmp.clear();
    }

    /// Pushes UTF-8 string bytes (unescaping JSON if needed) into `arena` and returns the span.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on growth refusal or [`SearchError::Invalid`] if invalid
    /// UTF-8 results.
    fn push_json_str(
        &mut self,
        bytes: &[u8],
        text: TextRef,
        work: &mut TextWork,
    ) -> Result<(usize, usize), SearchError> {
        let raw = &bytes[text.range()];
        let start = self.arena.len();
        if text.escaped {
            self.arena.reserve(raw.len(), work)?;
            for b in Unescape::new(raw) {
                self.arena.push(b, work)?;
            }
        } else {
            self.arena.extend_from_slice(raw, work)?;
        }
        std::str::from_utf8(&self.arena[start..]).map_err(|_| SearchError::Invalid {
            detail: "sensitive JSON text is not valid UTF-8".to_owned(),
        })?;
        Ok((start, self.arena.len()))
    }

    /// Pushes validated raw UTF-8 bytes into `arena` and returns the span.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on growth refusal or interruption observed during sizing.
    fn push_utf8(
        &mut self,
        bytes: &[u8],
        work: &mut TextWork,
    ) -> Result<(usize, usize), SearchError> {
        let start = self.arena.len();
        self.arena.extend_from_slice(bytes, work)?;
        Ok((start, self.arena.len()))
    }

    /// Copies JSON key/type bytes (unescaped when needed) into `key_tmp` for exact comparisons.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on growth refusal or interruption observed during sizing.
    fn decode_json_key(
        &mut self,
        bytes: &[u8],
        text: TextRef,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.key_tmp.clear();
        let raw = &bytes[text.range()];
        if text.escaped {
            self.key_tmp.reserve(raw.len(), work)?;
            for b in Unescape::new(raw) {
                self.key_tmp.push(b, work)?;
            }
        } else {
            self.key_tmp.extend_from_slice(raw, work)?;
        }
        Ok(())
    }
}

/// Adapter pairing `json_skip_stack` with `TextWork` for [`Cursor::skip_metered`].
struct MeteredSkip<'a> {
    /// Admitted delimiter stack.
    stack: &'a mut Charged<u8>,
    /// Caller work guard for admission and `InputBytes` metering.
    work: &'a mut TextWork,
}

impl JsonScratch for MeteredSkip<'_> {
    fn push_container(&mut self, byte: u8) -> Result<(), JsonErr> {
        self.stack.push(byte, self.work).map_err(JsonErr::Search)
    }

    fn stack_len(&self) -> usize {
        self.stack.len()
    }

    fn stack_top(&self, base: usize) -> Option<u8> {
        self.stack.get(base..).and_then(<[u8]>::last).copied()
    }

    fn truncate_stack(&mut self, len: usize) {
        self.stack.truncate(len);
    }

    fn meter_bytes(&mut self, bytes: usize) -> Result<(), JsonErr> {
        meter_input_bytes(self.work, bytes).map_err(JsonErr::Search)
    }
}

/// Advances [`WorkUnit::InputBytes`] in chunks never exceeding `WorkUnit::InputBytes.limit()`.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if interrupted across chunks.
pub(super) fn meter_input_bytes(work: &mut TextWork, mut bytes: usize) -> Result<(), SearchError> {
    while bytes > 0 {
        let room = work.room(WorkUnit::InputBytes);
        if room == 0 {
            work.check()?;
            let after = work.room(WorkUnit::InputBytes).max(1);
            let step = bytes.min(after);
            work.advance(WorkUnit::InputBytes, step)?;
            bytes -= step;
        } else {
            let step = bytes.min(room);
            work.advance(WorkUnit::InputBytes, step)?;
            bytes -= step;
        }
    }
    Ok(())
}

/// Checks in `O(dict_keys)` with zero allocations whether `metadata` contains `key`.
pub(super) fn meta_contains_key(metadata: &[u8], key: &[u8]) -> bool {
    let Some(dict) = Metadata::new(metadata) else {
        return false;
    };
    let mut idx = 0_usize;
    while let Some(name) = dict.name(idx) {
        if name == key {
            return true;
        }
        idx += 1;
    }
    false
}

/// Maps public search [`Field`] to its optional [`SensitiveField`] tag.
pub(super) const fn as_sensitive_field(field: Field) -> Option<SensitiveField> {
    match field {
        Field::Input | Field::Output => None,
        Field::SystemInstructions => Some(SensitiveField::SystemInstructions),
        Field::ToolCallArguments => Some(SensitiveField::ToolCallArguments),
        Field::ToolCallResult => Some(SensitiveField::ToolCallResult),
        Field::RetrievalDocuments => Some(SensitiveField::RetrievalDocuments),
    }
}

/// Resolves a sensitive field mapped from [`HistoryBinding`] if present.
pub(super) fn bound_sensitive_path(binding: &HistoryBinding, field: Field) -> Option<&[String]> {
    as_sensitive_field(field).and_then(|sf| binding.sensitive_path(sf))
}

/// Default part classification when extracting standalone sensitive fields.
const fn default_kind_for(field: SensitiveField) -> PartKind {
    match field {
        SensitiveField::ToolCallResult => PartKind::ToolResponse,
        SensitiveField::SystemInstructions
        | SensitiveField::ToolCallArguments
        | SensitiveField::RetrievalDocuments => PartKind::Text,
    }
}

/// Whether `key` names an external reference or non-prose identifier that must never be tokenized.
fn is_excluded_key(key: &[u8]) -> bool {
    matches!(
        key,
        b"uri"
            | b"url"
            | b"href"
            | b"ref"
            | b"$ref"
            | b"reference"
            | b"external_ref"
            | b"external_reference"
            | b"id"
            | b"call_id"
            | b"tool_call_id"
            | b"doc_id"
            | b"document_id"
            | b"file_id"
            | b"span_id"
            | b"trace_id"
            | b"mime_type"
            | b"content_type"
            | b"encoding"
    ) || key.ends_with(b"_uri")
        || key.ends_with(b"_url")
        || key.ends_with(b"_href")
        || key.ends_with(b"_ref")
}

/// Whether `key` names a primary content-carrying field inside retrieval documents.
fn is_retrieval_content_key(key: &[u8]) -> bool {
    matches!(
        key,
        b"content"
            | b"text"
            | b"body"
            | b"snippet"
            | b"chunk"
            | b"document"
            | b"title"
            | b"summary"
            | b"page_content"
            | b"parts"
    )
}

/// Whether an untyped key `key` is admissible for `field`.
fn key_admitted(field: SensitiveField, key: &[u8]) -> bool {
    if is_excluded_key(key) {
        return false;
    }
    match field {
        SensitiveField::RetrievalDocuments => is_retrieval_content_key(key),
        SensitiveField::SystemInstructions => matches!(
            key,
            b"content" | b"text" | b"instructions" | b"prompt" | b"parts"
        ),
        SensitiveField::ToolCallResult => matches!(
            key,
            b"response" | b"result" | b"output" | b"content" | b"text" | b"parts" | b"message"
        ),
        SensitiveField::ToolCallArguments => true,
    }
}

/// Classifies an untyped key into [`SourceKey`] for out-of-order `"type"` reconciliation.
fn classify_source_key(key: &[u8]) -> SourceKey {
    match key {
        b"content" => SourceKey::Content,
        b"text" => SourceKey::Text,
        b"response" => SourceKey::Response,
        _ => SourceKey::Other,
    }
}

/// Resolves `path` in `(metadata, value)` and invokes `emit` for every validated sensitive
/// occurrence of `field` in deterministic source order.
///
/// Whole malformed JSON payloads or non-UTF-8 binary blobs yield zero inferred hits without error;
/// resource refusals, cancellation, and deadline expiry propagate immediately.
///
/// Validates `bytes` as UTF-8 incrementally in `<= work.input_room(4)?.min(4096)`-byte chunks
/// without any trailing whole-buffer UTF-8 re-scan, metering [`WorkUnit::InputBytes`] on each
/// chunk before scanning further.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if interrupted across chunks.
fn validate_utf8_metered(bytes: &[u8], work: &mut TextWork) -> Result<bool, SearchError> {
    let mut at = 0_usize;
    while at < bytes.len() {
        let room = work.input_room(4)?.min(4096);
        let end = (at + room).min(bytes.len());
        let valid_end = match std::str::from_utf8(&bytes[at..end]) {
            Ok(_) => end,
            Err(err) => {
                if err.error_len().is_some() || end == bytes.len() {
                    return Ok(false);
                }
                if err.valid_up_to() > 0 {
                    // Advance up to the straddling boundary so the next iteration calls
                    // `work.input_room(4)` and validates the full multi-byte scalar within room.
                    at + err.valid_up_to()
                } else {
                    let mut width = 2_usize;
                    while width <= 4 {
                        if at + width <= bytes.len()
                            && std::str::from_utf8(&bytes[at..at + width]).is_ok()
                        {
                            break;
                        }
                        width += 1;
                    }
                    if width > 4 || at + width > bytes.len() {
                        return Ok(false);
                    }
                    at + width
                }
            }
        };
        meter_input_bytes(work, valid_end - at)?;
        at = valid_end;
    }
    Ok(true)
}

/// Counts leading Unicode whitespace bytes in validated UTF-8 `bytes` incrementally in
/// `<= work.input_room(4)?.min(4096)` chunks, metering [`WorkUnit::InputBytes`] across each chunk.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if interrupted across chunks.
///
/// # Panics
///
/// Never panics: `bytes` was verified UTF-8 by [`validate_utf8_metered`] and slice boundaries are
/// split only at validated UTF-8 scalar boundaries.
fn trim_start_metered(bytes: &[u8], work: &mut TextWork) -> Result<usize, SearchError> {
    let mut at = 0_usize;
    while at < bytes.len() {
        let room = work.input_room(4)?.min(4096);
        let end = (at + room).min(bytes.len());
        let chunk_str = match std::str::from_utf8(&bytes[at..end]) {
            Ok(s) => s,
            Err(err) => {
                if err.valid_up_to() > 0 {
                    std::str::from_utf8(&bytes[at..at + err.valid_up_to()])
                        .expect("prefix up to valid_up_to is valid UTF-8")
                } else {
                    let mut width = 2_usize;
                    while width <= 4 {
                        if at + width <= bytes.len()
                            && std::str::from_utf8(&bytes[at..at + width]).is_ok()
                        {
                            break;
                        }
                        width += 1;
                    }
                    if width > 4 || at + width > bytes.len() {
                        return Ok(at);
                    }
                    std::str::from_utf8(&bytes[at..at + width])
                        .expect("validated single UTF-8 scalar")
                }
            }
        };
        for (rel, ch) in chunk_str.char_indices() {
            if !ch.is_whitespace() {
                if rel > 0 {
                    meter_input_bytes(work, rel)?;
                }
                return Ok(at + rel);
            }
        }
        meter_input_bytes(work, chunk_str.len())?;
        at += chunk_str.len();
    }
    Ok(bytes.len())
}

/// Extracts all eligible occurrences from the bound `path` inside `(metadata, value)` and invokes
/// `emit` in structural order after validating the whole field.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] on scratch refusal, [`SearchError::Invalid`] when escaped
/// JSON fails UTF-8 decoding, or [`SearchError::Cancelled`] / [`SearchError::Deadline`] on
/// interruption during [`WorkUnit::InputBytes`] metering.
///
/// # Panics
///
/// Never panics: staged `arena` role and occurrence text ranges were UTF-8 validated on insertion.
pub(super) fn extract_field_occurrences(
    metadata: &[u8],
    value: &[u8],
    path: &[String],
    field: SensitiveField,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
    mut emit: impl FnMut(SensitiveOccurrence<'_>, &mut TextWork) -> Result<bool, SearchError>,
) -> Result<(), SearchError> {
    scratch.clear_field();
    let Some(dict) = Metadata::new(metadata) else {
        return Ok(());
    };
    let Some(range) = resolve_path(&dict, value, path) else {
        return Ok(());
    };
    let field_base = range.start;
    let raw_slice = &value[range];
    let base_kind = default_kind_for(field);

    if let Some(str_range) = string(raw_slice) {
        let bytes = &raw_slice[str_range.clone()];
        if !validate_utf8_metered(bytes, work)? {
            return Ok(());
        }
        extract_text_or_json(
            bytes,
            field_base + str_range.start,
            field,
            base_kind,
            scratch,
            work,
        )?;
    } else if let Some(bin_range) = binary(raw_slice) {
        let bytes = &raw_slice[bin_range.clone()];
        if !validate_utf8_metered(bytes, work)? {
            return Ok(());
        }
        extract_text_or_json(
            bytes,
            field_base + bin_range.start,
            field,
            base_kind,
            scratch,
            work,
        )?;
    } else if Container::new(raw_slice).is_some() {
        extract_native(dict, raw_slice, field_base, field, base_kind, scratch, work)?;
    }

    for i in 0..scratch.occs.len() {
        let occ = scratch.occs[i];
        let role = occ.role.map(|(s, e)| {
            std::str::from_utf8(&scratch.arena[s..e]).expect("staged role was validated UTF-8")
        });
        let text = std::str::from_utf8(&scratch.arena[occ.text.0..occ.text.1])
            .expect("staged text was validated UTF-8");
        if !emit(
            SensitiveOccurrence {
                role,
                kind: occ.kind,
                message: occ.message,
                part: occ.part,
                text_ordinal: occ.text_ordinal,
                text,
                val_off: occ.val_off,
                val_len: occ.val_len,
                escaped: occ.escaped,
            },
            work,
        )? {
            break;
        }
    }
    Ok(())
}

/// Decodes one winning sensitive occurrence directly from its recorded `(val_off, val_len,
/// escaped)` slice inside the row's Variant `value` bytes without touching siblings or unrelated
/// fields.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if `(val_off, val_len)` is out of bounds or fails UTF-8
/// validation, [`SearchError::Resource`] on growth refusal, or [`SearchError::Cancelled`] /
/// [`SearchError::Deadline`] if interrupted while metering the winning slice bytes.
pub(super) fn extract_direct_slice(
    value: &[u8],
    val_off: u32,
    val_len: u32,
    escaped: bool,
    out: &mut Charged<u8>,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    let off = val_off as usize;
    let len = val_len as usize;
    let end = off.checked_add(len).ok_or_else(|| SearchError::Corrupt {
        detail: "sensitive excerpt slice range overflows usize".to_owned(),
    })?;
    let raw = value.get(off..end).ok_or_else(|| SearchError::Corrupt {
        detail: "winning sensitive excerpt slice out of bounds".to_owned(),
    })?;
    meter_input_bytes(work, raw.len())?;
    let start = out.len();
    if escaped {
        out.reserve(raw.len(), work)?;
        for b in Unescape::new(raw) {
            out.push(b, work)?;
        }
    } else {
        out.extend_from_slice(raw, work)?;
    }
    std::str::from_utf8(&out[start..]).map_err(|_| SearchError::Corrupt {
        detail: "winning sensitive excerpt slice is not valid UTF-8".to_owned(),
    })?;
    Ok(())
}

/// Extracts occurrences from a plain UTF-8 or JSON string, metering leading Unicode whitespace.
///
/// # Errors
///
/// Returns [`SearchError::Resource`], [`SearchError::Invalid`], or work interruptions propagated
/// from metered UTF-8/JSON scanning.
fn extract_text_or_json(
    bytes: &[u8],
    val_base: usize,
    field: SensitiveField,
    base_kind: PartKind,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    let leading_bytes = trim_start_metered(bytes, work)?;
    let trimmed = &bytes[leading_bytes..];
    if trimmed.is_empty() {
        return Ok(());
    }
    if matches!(trimmed[0], b'{' | b'[') {
        match parse_json_sensitive(
            trimmed,
            val_base + leading_bytes,
            field,
            base_kind,
            scratch,
            work,
        ) {
            Ok(()) => Ok(()),
            Err(JsonErr::Unsupported) => {
                scratch.occs.clear();
                scratch.arena.clear();
                Ok(())
            }
            Err(JsonErr::Search(err)) => Err(err),
            Err(JsonErr::Refused(refused)) => Err(SearchError::Resource {
                detail: format!("sensitive scratch refused {} bytes", refused.requested),
            }),
        }
    } else {
        let text = scratch.push_utf8(bytes, work)?;
        scratch.occs.push(
            StagedOcc {
                role: None,
                kind: base_kind,
                message: 0,
                part: 0,
                text_ordinal: 0,
                text,
                val_off: val_base,
                val_len: bytes.len(),
                escaped: false,
                source_key: SourceKey::Other,
            },
            work,
        )?;
        Ok(())
    }
}

/// Parses structured JSON `bytes` (starting at `val_base` in `value`) iteratively into
/// `scratch.occs`.
///
/// # Errors
///
/// Returns [`JsonErr::Unsupported`] on malformed JSON or [`JsonErr::Search`] on resource refusal
/// or work interruption.
///
/// # Panics
///
/// Never panics: container frame type invariant holds for every matched array slot.
fn parse_json_sensitive(
    bytes: &[u8],
    val_base: usize,
    field: SensitiveField,
    base_kind: PartKind,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<(), JsonErr> {
    let mut cursor = Cursor::new(bytes, 0, bytes.len());
    open_json_root(&mut cursor, base_kind, scratch, work)?;
    loop {
        let Some(top) = scratch.json_frames.last().copied() else {
            cursor.ws_metered(&mut MeteredSkip {
                stack: &mut scratch.json_skip_stack,
                work,
            })?;
            return if cursor.is_eof() {
                Ok(())
            } else {
                Err(JsonErr::Unsupported)
            };
        };
        match top {
            JsonFrame::Array {
                mark_occ,
                role,
                message,
                mut index,
                is_root,
                is_response_list,
                fixed_part,
                kind,
                source_key,
            } => {
                cursor.ws_metered(&mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                })?;
                if index == 0 && cursor.peek() == Some(b']') {
                    cursor.expect_metered(
                        &mut MeteredSkip {
                            stack: &mut scratch.json_skip_stack,
                            work,
                        },
                        b']',
                    )?;
                    scratch.json_frames.pop();
                    continue;
                }
                if index > 0 {
                    match cursor.bump().ok_or(JsonErr::Unsupported)? {
                        b',' => {
                            meter_input_bytes(work, 1).map_err(JsonErr::Search)?;
                            cursor.ws_metered(&mut MeteredSkip {
                                stack: &mut scratch.json_skip_stack,
                                work,
                            })?;
                        }
                        b']' => {
                            meter_input_bytes(work, 1).map_err(JsonErr::Search)?;
                            scratch.json_frames.pop();
                            continue;
                        }
                        _ => return Err(JsonErr::Unsupported),
                    }
                }
                let arr_idx = scratch.json_frames.len() - 1;
                let elem_part = if is_response_list { fixed_part } else { index };
                let elem_msg = if is_root { 0 } else { message };
                let elem_ord = if is_response_list {
                    scratch.occs.len() - mark_occ
                } else {
                    0
                };
                let pushed = step_json_value(
                    &mut cursor,
                    bytes,
                    val_base,
                    kind,
                    role,
                    elem_msg,
                    elem_part,
                    elem_ord,
                    is_root,
                    is_response_list,
                    source_key,
                    scratch,
                    work,
                )?;
                index += 1;
                let JsonFrame::Array { index: slot, .. } = &mut scratch.json_frames[arr_idx] else {
                    unreachable!("parent array frame remained at arr_idx")
                };
                *slot = index;
                let _ = pushed;
            }
            JsonFrame::Object {
                mark_occ,
                mark_arena,
                first_member,
                parent_role,
                mut own_role,
                mut typed_kind,
                mut unknown_type,
                mut has_parts,
                root_elem,
                message,
                part,
                mut next_text_ord,
                base_kind,
                in_response_list,
                inherited_key,
            } => {
                cursor.ws_metered(&mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                })?;
                if first_member {
                    if cursor.peek() == Some(b'}') {
                        cursor.expect_metered(
                            &mut MeteredSkip {
                                stack: &mut scratch.json_skip_stack,
                                work,
                            },
                            b'}',
                        )?;
                        finalize_json_object(scratch);
                        continue;
                    }
                } else {
                    match cursor.bump().ok_or(JsonErr::Unsupported)? {
                        b',' => {
                            meter_input_bytes(work, 1).map_err(JsonErr::Search)?;
                            cursor.ws_metered(&mut MeteredSkip {
                                stack: &mut scratch.json_skip_stack,
                                work,
                            })?;
                        }
                        b'}' => {
                            meter_input_bytes(work, 1).map_err(JsonErr::Search)?;
                            finalize_json_object(scratch);
                            continue;
                        }
                        _ => return Err(JsonErr::Unsupported),
                    }
                }
                let obj_idx = scratch.json_frames.len() - 1;
                let key_ref = cursor.member_metered(&mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                })?;
                scratch
                    .decode_json_key(bytes, key_ref, work)
                    .map_err(JsonErr::Search)?;
                if &scratch.key_tmp[..] == b"type" {
                    if cursor.peek() == Some(b'"') {
                        let val_ref = cursor.string_metered(&mut MeteredSkip {
                            stack: &mut scratch.json_skip_stack,
                            work,
                        })?;
                        scratch
                            .decode_json_key(bytes, val_ref, work)
                            .map_err(JsonErr::Search)?;
                        match &scratch.key_tmp[..] {
                            b"text" => typed_kind = Some(PartKind::Text),
                            b"tool_call_response" => typed_kind = Some(PartKind::ToolResponse),
                            _ => unknown_type = true,
                        }
                    } else {
                        unknown_type = true;
                        cursor.skip_metered(&mut MeteredSkip {
                            stack: &mut scratch.json_skip_stack,
                            work,
                        })?;
                    }
                } else if &scratch.key_tmp[..] == b"role" {
                    if cursor.peek() == Some(b'"') {
                        let val_ref = cursor.string_metered(&mut MeteredSkip {
                            stack: &mut scratch.json_skip_stack,
                            work,
                        })?;
                        own_role = Some(
                            scratch
                                .push_json_str(bytes, val_ref, work)
                                .map_err(JsonErr::Search)?,
                        );
                    } else {
                        cursor.skip_metered(&mut MeteredSkip {
                            stack: &mut scratch.json_skip_stack,
                            work,
                        })?;
                    }
                } else if &scratch.key_tmp[..] == b"parts" {
                    has_parts = true;
                    if cursor.peek() == Some(b'[') {
                        cursor.expect_metered(
                            &mut MeteredSkip {
                                stack: &mut scratch.json_skip_stack,
                                work,
                            },
                            b'[',
                        )?;
                        scratch.json_frames[obj_idx] = JsonFrame::Object {
                            mark_occ,
                            mark_arena,
                            first_member: false,
                            parent_role,
                            own_role,
                            typed_kind,
                            unknown_type,
                            has_parts,
                            root_elem,
                            message,
                            part,
                            next_text_ord,
                            base_kind,
                            in_response_list,
                            inherited_key,
                        };
                        scratch
                            .json_frames
                            .push(
                                JsonFrame::Array {
                                    mark_occ: scratch.occs.len(),
                                    role: own_role.or(parent_role),
                                    message: if root_elem { part } else { message },
                                    index: 0,
                                    is_root: false,
                                    is_response_list: false,
                                    fixed_part: 0,
                                    kind: base_kind,
                                    source_key: SourceKey::Other,
                                },
                                work,
                            )
                            .map_err(JsonErr::Search)?;
                        continue;
                    }
                    cursor.skip_metered(&mut MeteredSkip {
                        stack: &mut scratch.json_skip_stack,
                        work,
                    })?;
                } else if unknown_type || !key_admitted(field, &scratch.key_tmp) {
                    cursor.skip_metered(&mut MeteredSkip {
                        stack: &mut scratch.json_skip_stack,
                        work,
                    })?;
                } else {
                    let src_key = classify_source_key(&scratch.key_tmp);
                    let eff_kind = typed_kind.unwrap_or(base_kind);
                    let is_resp = src_key == SourceKey::Response;
                    let resp_arr = is_resp && cursor.peek() == Some(b'[');
                    let before = scratch.occs.len();
                    let pushed = step_json_value(
                        &mut cursor,
                        bytes,
                        val_base,
                        eff_kind,
                        own_role.or(parent_role),
                        if root_elem && has_parts {
                            part
                        } else {
                            message
                        },
                        part,
                        next_text_ord,
                        false,
                        resp_arr,
                        src_key,
                        scratch,
                        work,
                    )?;
                    if !pushed {
                        next_text_ord += scratch.occs.len() - before;
                    }
                    scratch.json_frames[obj_idx] = JsonFrame::Object {
                        mark_occ,
                        mark_arena,
                        first_member: false,
                        parent_role,
                        own_role,
                        typed_kind,
                        unknown_type,
                        has_parts,
                        root_elem,
                        message,
                        part,
                        next_text_ord,
                        base_kind,
                        in_response_list,
                        inherited_key,
                    };
                    continue;
                }
                scratch.json_frames[obj_idx] = JsonFrame::Object {
                    mark_occ,
                    mark_arena,
                    first_member: false,
                    parent_role,
                    own_role,
                    typed_kind,
                    unknown_type,
                    has_parts,
                    root_elem,
                    message,
                    part,
                    next_text_ord,
                    base_kind,
                    in_response_list,
                    inherited_key,
                };
            }
        }
    }
}

/// Pushes a root JSON `{` or `[` frame onto `scratch.json_frames`.
/// Opens the root JSON container (`{` or `[`) into `scratch.json_frames`.
///
/// # Errors
///
/// Returns [`JsonErr::Unsupported`] if root is not `{` or `[`, or [`JsonErr::Search`] on scratch
/// refusal or work interruption.
fn open_json_root(
    cursor: &mut Cursor<'_>,
    base_kind: PartKind,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<(), JsonErr> {
    match cursor.peek().ok_or(JsonErr::Unsupported)? {
        b'{' => {
            cursor.expect_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b'{',
            )?;
            scratch
                .json_frames
                .push(
                    JsonFrame::Object {
                        mark_occ: scratch.occs.len(),
                        mark_arena: scratch.arena.len(),
                        first_member: true,
                        parent_role: None,
                        own_role: None,
                        typed_kind: None,
                        unknown_type: false,
                        has_parts: false,
                        root_elem: false,
                        message: 0,
                        part: 0,
                        next_text_ord: 0,
                        base_kind,
                        in_response_list: false,
                        inherited_key: SourceKey::Other,
                    },
                    work,
                )
                .map_err(JsonErr::Search)
        }
        b'[' => {
            cursor.expect_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b'[',
            )?;
            scratch
                .json_frames
                .push(
                    JsonFrame::Array {
                        mark_occ: scratch.occs.len(),
                        role: None,
                        message: 0,
                        index: 0,
                        is_root: true,
                        is_response_list: false,
                        fixed_part: 0,
                        kind: base_kind,
                        source_key: SourceKey::Other,
                    },
                    work,
                )
                .map_err(JsonErr::Search)
        }
        _ => Err(JsonErr::Unsupported),
    }
}

/// Consumes one JSON value at `cursor`: emits string leaf or opens container frame (returning `true`).
///
/// # Errors
///
/// Returns [`JsonErr::Unsupported`] on malformed JSON or [`JsonErr::Search`] on resource refusal,
/// invalid UTF-8 decoding, or work interruption.
#[expect(
    clippy::too_many_arguments,
    reason = "single-step non-recursive JSON value dispatch"
)]
fn step_json_value(
    cursor: &mut Cursor<'_>,
    bytes: &[u8],
    val_base: usize,
    kind: PartKind,
    role: Option<(usize, usize)>,
    message: usize,
    part: usize,
    text_ordinal: usize,
    root_elem: bool,
    is_response_list: bool,
    source_key: SourceKey,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<bool, JsonErr> {
    match cursor.peek().ok_or(JsonErr::Unsupported)? {
        b'"' => {
            let text_ref = cursor.string_metered(&mut MeteredSkip {
                stack: &mut scratch.json_skip_stack,
                work,
            })?;
            let span = scratch
                .push_json_str(bytes, text_ref, work)
                .map_err(JsonErr::Search)?;
            if span.1 > span.0 {
                scratch
                    .occs
                    .push(
                        StagedOcc {
                            role,
                            kind,
                            message,
                            part,
                            text_ordinal,
                            text: span,
                            val_off: val_base + text_ref.start,
                            val_len: text_ref.end - text_ref.start,
                            escaped: text_ref.escaped,
                            source_key,
                        },
                        work,
                    )
                    .map_err(JsonErr::Search)?;
            }
            Ok(false)
        }
        b'{' => {
            cursor.expect_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b'{',
            )?;
            scratch
                .json_frames
                .push(
                    JsonFrame::Object {
                        mark_occ: scratch.occs.len(),
                        mark_arena: scratch.arena.len(),
                        first_member: true,
                        parent_role: role,
                        own_role: None,
                        typed_kind: None,
                        unknown_type: false,
                        has_parts: false,
                        root_elem,
                        message: if root_elem { 0 } else { message },
                        part,
                        next_text_ord: text_ordinal,
                        base_kind: kind,
                        in_response_list: is_response_list,
                        inherited_key: source_key,
                    },
                    work,
                )
                .map_err(JsonErr::Search)?;
            Ok(true)
        }
        b'[' => {
            cursor.expect_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b'[',
            )?;
            scratch
                .json_frames
                .push(
                    JsonFrame::Array {
                        mark_occ: scratch.occs.len(),
                        role,
                        message,
                        index: 0,
                        is_root: false,
                        is_response_list,
                        fixed_part: part,
                        kind,
                        source_key,
                    },
                    work,
                )
                .map_err(JsonErr::Search)?;
            Ok(true)
        }
        b't' => cursor
            .literal_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b"true",
            )
            .map(|()| false),
        b'f' => cursor
            .literal_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b"false",
            )
            .map(|()| false),
        b'n' => cursor
            .literal_metered(
                &mut MeteredSkip {
                    stack: &mut scratch.json_skip_stack,
                    work,
                },
                b"null",
            )
            .map(|()| false),
        _ => cursor
            .number_metered(&mut MeteredSkip {
                stack: &mut scratch.json_skip_stack,
                work,
            })
            .map(|()| false),
    }
}

/// Pops a completed JSON object frame and reconciles out-of-order `"type"` / `"role"` / `"parts"`.
fn finalize_json_object(scratch: &mut SensitiveScratch) {
    let Some(JsonFrame::Object {
        mark_occ,
        mark_arena,
        parent_role,
        own_role,
        typed_kind,
        unknown_type,
        has_parts,
        root_elem,
        part,
        in_response_list,
        ..
    }) = scratch.json_frames.pop()
    else {
        return;
    };
    if unknown_type {
        scratch.occs.truncate(mark_occ);
        scratch.arena.truncate(mark_arena);
        return;
    }
    let effective_role = own_role.or(parent_role);
    let has_content = scratch.occs[mark_occ..]
        .iter()
        .any(|o| o.source_key == SourceKey::Content);
    let mut write = mark_occ;
    for read in mark_occ..scratch.occs.len() {
        let mut occ = scratch.occs[read];
        let keep = match typed_kind {
            Some(PartKind::Text) => {
                if has_content {
                    occ.source_key == SourceKey::Content
                } else {
                    occ.source_key == SourceKey::Text
                }
            }
            Some(PartKind::ToolResponse) => occ.source_key == SourceKey::Response,
            None => true,
        };
        if !keep {
            continue;
        }
        if let Some(tk) = typed_kind {
            occ.kind = tk;
        }
        if occ.role.is_none() {
            occ.role = effective_role;
        }
        if root_elem && (has_parts || own_role.is_some()) && typed_kind.is_none() {
            occ.message = part;
            if !has_parts {
                occ.part = 0;
            }
        }
        if in_response_list {
            occ.source_key = SourceKey::Response;
        }
        scratch.occs[write] = occ;
        write += 1;
    }
    scratch.occs.truncate(write);

    if !in_response_list && !has_parts && write > mark_occ {
        let mut ord = 0_usize;
        let mut prev_mp = (scratch.occs[mark_occ].message, scratch.occs[mark_occ].part);
        for occ in &mut scratch.occs[mark_occ..] {
            let mp = (occ.message, occ.part);
            if mp != prev_mp {
                ord = 0;
                prev_mp = mp;
            }
            occ.text_ordinal = ord;
            ord += 1;
        }
    }
}

/// Inspects a Native Variant object's `"type"`, `"role"`, `"parts"`, and `"content"` keys in O(fields).
///
/// # Errors
///
/// Returns [`SearchError::Resource`] or work interruption observed during role/key metering.
fn inspect_native_object(
    dict: &Metadata<'_>,
    slice: &[u8],
    obj: &Container<'_>,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<NativeObjInfo, SearchError> {
    let mut info = NativeObjInfo {
        typed_kind: None,
        unknown_type: false,
        has_parts: false,
        has_content: false,
        own_role: None,
    };
    for idx in 0..obj.count {
        let Some((id, range)) = obj.field(idx) else {
            continue;
        };
        let Some(name) = dict.name(id) else {
            continue;
        };
        meter_input_bytes(work, name.len())?;
        let child = &slice[range];
        match name {
            b"type" => {
                if let Some(sr) = string(child)
                    && let Ok(s) = std::str::from_utf8(&child[sr])
                {
                    match s {
                        "text" => info.typed_kind = Some(PartKind::Text),
                        "tool_call_response" => info.typed_kind = Some(PartKind::ToolResponse),
                        _ => info.unknown_type = true,
                    }
                } else {
                    info.unknown_type = true;
                }
            }
            b"role" => {
                if let Some(sr) = string(child)
                    && let Ok(s) = std::str::from_utf8(&child[sr])
                {
                    info.own_role = Some(scratch.push_utf8(s.as_bytes(), work)?);
                }
            }
            b"parts" => {
                info.has_parts = true;
            }
            b"content" => {
                info.has_content = true;
            }
            _ => {}
        }
    }
    Ok(info)
}

/// Extracts occurrences from a Native Variant object or list iteratively without recursion.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] on growth refusal or work interruption observed during
/// Variant traversal and scalar validation.
fn extract_native(
    dict: Metadata<'_>,
    raw: &[u8],
    val_base: usize,
    field: SensitiveField,
    base_kind: PartKind,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    if !push_native_frame(
        &dict,
        raw,
        0,
        raw.len(),
        None,
        base_kind,
        0,
        0,
        0,
        true,
        false,
        scratch,
        work,
    )? {
        return Ok(());
    }
    loop {
        let Some(mut frame) = scratch.native_frames.last().copied() else {
            return Ok(());
        };
        if frame.next >= frame.count {
            scratch.native_frames.pop();
            continue;
        }
        let frame_idx = scratch.native_frames.len() - 1;
        let container_slice = &raw[frame.start..frame.end];
        let Some(container) = Container::new(container_slice) else {
            scratch.native_frames.pop();
            continue;
        };
        let child_idx = frame.next;
        frame.next += 1;
        scratch.native_frames[frame_idx] = frame;

        if frame.is_object() {
            let Some((id, range)) = container.field(child_idx) else {
                continue;
            };
            let Some(name) = dict.name(id) else {
                continue;
            };
            if name == b"type" || name == b"role" {
                continue;
            }
            if frame.has_parts_key_only() && name != b"parts" {
                continue;
            }
            if let Some(tk) = frame.typed_only {
                let wanted = match tk {
                    PartKind::Text => {
                        if frame.prefer_content() {
                            name == b"content"
                        } else {
                            name == b"text"
                        }
                    }
                    PartKind::ToolResponse => name == b"response",
                };
                if !wanted {
                    continue;
                }
            } else if !frame.is_message_obj() && !key_admitted(field, name) {
                continue;
            }
            let child_start = frame.start + range.start;
            let child_end = frame.start + range.end;
            let child_slice = &raw[child_start..child_end];
            let child_msg = if frame.is_root() && frame.is_message_obj() {
                frame.part
            } else {
                frame.message
            };
            let is_parts = frame.is_message_obj() && name == b"parts";
            let is_resp = name == b"response" && Container::list(child_slice).is_some();
            if is_parts {
                if let Some(list) = Container::list(child_slice)
                    .filter(|_| value_len(child_slice) == Some(child_slice.len()))
                {
                    meter_input_bytes(work, 4)?;
                    scratch.native_frames.push(
                        NativeFrame {
                            start: child_start,
                            end: child_end,
                            next: 0,
                            count: list.count,
                            role: frame.role,
                            kind: frame.kind,
                            message: child_msg,
                            part: 0,
                            mark_occ: scratch.occs.len(),
                            typed_only: None,
                            flags: 0,
                        },
                        work,
                    )?;
                }
                continue;
            }
            let src_key = classify_source_key(name);
            let _ = emit_or_push_native(
                &dict,
                raw,
                val_base,
                child_start,
                child_end,
                child_slice,
                frame.role,
                frame.kind,
                child_msg,
                frame.part,
                scratch.occs.len() - frame.mark_occ,
                frame.mark_occ,
                false,
                is_resp,
                src_key,
                scratch,
                work,
            )?;
        } else {
            let Some((_, range)) = container.child(child_idx) else {
                continue;
            };
            let child_start = frame.start + range.start;
            let child_end = frame.start + range.end;
            let child_slice = &raw[child_start..child_end];
            let elem_part = if frame.is_response_list() {
                frame.part
            } else {
                child_idx
            };
            let (elem_ord, child_mark_occ) = if frame.is_response_list() {
                (scratch.occs.len() - frame.mark_occ, frame.mark_occ)
            } else {
                (0, scratch.occs.len())
            };
            let _ = emit_or_push_native(
                &dict,
                raw,
                val_base,
                child_start,
                child_end,
                child_slice,
                frame.role,
                frame.kind,
                frame.message,
                elem_part,
                elem_ord,
                child_mark_occ,
                frame.is_root(),
                frame.is_response_list(),
                SourceKey::Other,
                scratch,
                work,
            )?;
        }
    }
}

impl NativeFrame {
    /// Object container flag.
    const FLAG_OBJECT: u8 = 1 << 0;
    /// Root container/element flag.
    const FLAG_ROOT: u8 = 1 << 1;
    /// Inside a `"response"` array.
    const FLAG_RESPONSE_LIST: u8 = 1 << 2;
    /// Prefer `"content"` over `"text"` in typed `"text"` object.
    const FLAG_PREFER_CONTENT: u8 = 1 << 3;
    /// Message envelope holding `"parts"`.
    const FLAG_MESSAGE_OBJ: u8 = 1 << 4;

    /// Whether this container is a Native object.
    const fn is_object(self) -> bool {
        (self.flags & Self::FLAG_OBJECT) != 0
    }

    /// Whether this container is at the top level.
    const fn is_root(self) -> bool {
        (self.flags & Self::FLAG_ROOT) != 0
    }

    /// Whether this list represents `"response"` elements.
    const fn is_response_list(self) -> bool {
        (self.flags & Self::FLAG_RESPONSE_LIST) != 0
    }

    /// Whether typed `"text"` prefers `"content"` over `"text"`.
    const fn prefer_content(self) -> bool {
        (self.flags & Self::FLAG_PREFER_CONTENT) != 0
    }

    /// Whether this object is a message container with `"parts"`.
    const fn is_message_obj(self) -> bool {
        (self.flags & Self::FLAG_MESSAGE_OBJ) != 0
    }

    /// Whether this frame is a `{parts, ...}` message envelope admitting only `"parts"`.
    const fn has_parts_key_only(self) -> bool {
        self.is_message_obj() && self.typed_only.is_none()
    }
}

/// Pushes a Native Variant object/list frame if well-formed and not an unknown `"type"`.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] on growth refusal or work interruption during inspection and
/// frame stack push.
#[expect(
    clippy::too_many_arguments,
    reason = "initializes one NativeFrame directly on Charged stack"
)]
fn push_native_frame(
    dict: &Metadata<'_>,
    raw: &[u8],
    start: usize,
    end: usize,
    role: Option<(usize, usize)>,
    kind: PartKind,
    message: usize,
    part: usize,
    mark_occ: usize,
    is_root: bool,
    is_response_list: bool,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<bool, SearchError> {
    let slice = &raw[start..end];
    let Some(container) = Container::new(slice).filter(|_| value_len(slice) == Some(slice.len()))
    else {
        return Ok(false);
    };
    meter_input_bytes(work, 4)?;
    if let Some(obj) = Container::object(slice) {
        let info = inspect_native_object(dict, slice, &obj, scratch, work)?;
        if info.unknown_type {
            return Ok(false);
        }
        let eff_role = info.own_role.or(role);
        let eff_kind = if is_response_list && kind == PartKind::ToolResponse {
            PartKind::ToolResponse
        } else {
            info.typed_kind.unwrap_or(kind)
        };
        let is_msg = info.typed_kind.is_none() && (info.has_parts || info.own_role.is_some());
        let msg_ord = if is_root && is_msg { part } else { message };
        let part_ord = if is_root && is_msg && !info.has_parts {
            0
        } else {
            part
        };
        let mut flags = NativeFrame::FLAG_OBJECT;
        if is_root {
            flags |= NativeFrame::FLAG_ROOT;
        }
        if is_response_list {
            flags |= NativeFrame::FLAG_RESPONSE_LIST;
        }
        if info.has_content {
            flags |= NativeFrame::FLAG_PREFER_CONTENT;
        }
        if is_msg && info.has_parts {
            flags |= NativeFrame::FLAG_MESSAGE_OBJ;
        }
        scratch.native_frames.push(
            NativeFrame {
                start,
                end,
                next: 0,
                count: container.count,
                role: eff_role,
                kind: eff_kind,
                message: msg_ord,
                part: part_ord,
                mark_occ,
                typed_only: info.typed_kind,
                flags,
            },
            work,
        )?;
        Ok(true)
    } else {
        let mut flags = 0_u8;
        if is_root {
            flags |= NativeFrame::FLAG_ROOT;
        }
        if is_response_list {
            flags |= NativeFrame::FLAG_RESPONSE_LIST;
        }
        scratch.native_frames.push(
            NativeFrame {
                start,
                end,
                next: 0,
                count: container.count,
                role,
                kind,
                message,
                part,
                mark_occ,
                typed_only: None,
                flags,
            },
            work,
        )?;
        Ok(true)
    }
}

/// Emits one Native Variant string/binary scalar or pushes a nested container frame.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] on growth refusal or work interruption during scalar
/// validation and container inspection.
#[expect(
    clippy::too_many_arguments,
    reason = "single-step Native Variant scalar/container dispatch"
)]
fn emit_or_push_native(
    dict: &Metadata<'_>,
    raw: &[u8],
    val_base: usize,
    child_start: usize,
    child_end: usize,
    child_slice: &[u8],
    role: Option<(usize, usize)>,
    kind: PartKind,
    message: usize,
    part: usize,
    text_ordinal: usize,
    part_occ_base: usize,
    is_root: bool,
    is_response_list: bool,
    source_key: SourceKey,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<bool, SearchError> {
    if let Some(str_range) = string(child_slice) {
        let bytes = &child_slice[str_range.clone()];
        if validate_utf8_metered(bytes, work)? && !bytes.is_empty() {
            let text = scratch.push_utf8(bytes, work)?;
            scratch.occs.push(
                StagedOcc {
                    role,
                    kind,
                    message,
                    part,
                    text_ordinal,
                    text,
                    val_off: val_base + child_start + str_range.start,
                    val_len: str_range.end - str_range.start,
                    escaped: false,
                    source_key,
                },
                work,
            )?;
        }
        return Ok(false);
    }
    if let Some(bin_range) = binary(child_slice) {
        let bytes = &child_slice[bin_range.clone()];
        if validate_utf8_metered(bytes, work)? && !bytes.is_empty() {
            let text = scratch.push_utf8(bytes, work)?;
            scratch.occs.push(
                StagedOcc {
                    role,
                    kind,
                    message,
                    part,
                    text_ordinal,
                    text,
                    val_off: val_base + child_start + bin_range.start,
                    val_len: bin_range.end - bin_range.start,
                    escaped: false,
                    source_key,
                },
                work,
            )?;
        }
        return Ok(false);
    }
    if Container::new(child_slice).is_some() {
        return push_native_frame(
            dict,
            raw,
            child_start,
            child_end,
            role,
            kind,
            message,
            part,
            part_occ_base,
            is_root,
            is_response_list,
            scratch,
            work,
        );
    }
    meter_input_bytes(work, child_slice.len().min(16))?;
    Ok(false)
}
