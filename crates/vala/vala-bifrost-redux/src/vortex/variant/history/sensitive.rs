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
use super::json::{Cursor, JsonErr, JsonScratch};
use super::plan::{TextRef, resolve_path};
use super::search::{Field, PartKind};
use super::variant::{Container, Metadata, binary, string, value_len};
use crate::vortex::text::{ChargeKind, Charged, ChargedString, SearchError, TextWork, WorkUnit};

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
        /// Array that defines part boundaries (`is_root` or `"parts"`).
        is_part_list: bool,
        /// Array inside a `ToolResponse` `"response"` field (marks `SourceKey::Response`).
        is_response_list: bool,
        /// Enclosing part ordinal preserved across non-part-list nested arrays.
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
    /// Contiguous validated UTF-8 arena backing staged roles and texts without revalidation.
    arena: ChargedString,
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
            arena: ChargedString::new(work, ChargeKind::Scratch),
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

    /// Pushes validated UTF-8 JSON string bytes (unescaping raw consumed bytes in bounded chunks
    /// when needed) into `arena`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on growth refusal, [`SearchError::Invalid`] if invalid
    /// UTF-8 results, or interruptions observed during chunked unescaping/validation.
    fn push_json_str(
        &mut self,
        bytes: &[u8],
        text: TextRef,
        work: &mut TextWork,
    ) -> Result<(usize, usize), SearchError> {
        let raw = &bytes[text.range()];
        let start = self.arena.len();
        if text.escaped {
            unescape_raw_metered(
                raw,
                work,
                |chunk, work| self.arena.push_str(chunk, work),
                || SearchError::Invalid {
                    detail: "sensitive JSON text is not valid UTF-8".to_owned(),
                },
            )?;
        } else if !push_utf8_chunks(raw, &mut self.arena, work)? {
            return Err(SearchError::Invalid {
                detail: "sensitive JSON text is not valid UTF-8".to_owned(),
            });
        }
        Ok((start, self.arena.len()))
    }

    /// Validates `bytes` as UTF-8 in bounded chunks and appends them to `arena`, returning `None`
    /// if invalid UTF-8 is encountered.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on growth refusal or interruption observed during sizing
    /// or chunked UTF-8 metering.
    fn push_validated_utf8(
        &mut self,
        bytes: &[u8],
        work: &mut TextWork,
    ) -> Result<Option<(usize, usize)>, SearchError> {
        let start = self.arena.len();
        if !push_utf8_chunks(bytes, &mut self.arena, work)? {
            self.arena.truncate(start);
            return Ok(None);
        }
        Ok(Some((start, self.arena.len())))
    }

    /// Copies JSON key/type bytes (unescaped with exact raw input metering when needed) into
    /// `key_tmp`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on growth refusal, [`SearchError::Invalid`] on invalid
    /// UTF-8, or interruption observed during raw escape decoding.
    fn decode_json_key(
        &mut self,
        bytes: &[u8],
        text: TextRef,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.key_tmp.clear();
        let raw = &bytes[text.range()];
        if text.escaped {
            unescape_raw_metered(
                raw,
                work,
                |chunk, work| self.key_tmp.extend_from_slice(chunk.as_bytes(), work),
                || SearchError::Invalid {
                    detail: "sensitive JSON key is not valid UTF-8".to_owned(),
                },
            )?;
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

    fn input_room(&mut self, min_bytes: usize) -> Result<usize, JsonErr> {
        self.work.input_room(min_bytes).map_err(JsonErr::Search)
    }

    fn meter_bytes(&mut self, bytes: usize) -> Result<(), JsonErr> {
        meter_input_bytes(self.work, bytes).map_err(JsonErr::Search)
    }
}

/// Parses 4 hex digits from `raw[..4]`, mirroring parser-validated JSON `\uXXXX`.
fn parse_hex4(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .filter_map(|digit| char::from(*digit).to_digit(16))
        .fold(0, |unit, digit| unit * 16 + digit)
}

/// Validates one UTF-8 prefix slice from `bytes[at..scan_end]`, handling scalars straddling
/// `scan_end` when `allow_straddle` is true.
pub(super) fn next_utf8_chunk(
    bytes: &[u8],
    at: usize,
    scan_end: usize,
    allow_straddle: bool,
) -> Option<&str> {
    match std::str::from_utf8(&bytes[at..scan_end]) {
        Ok(s) => Some(s),
        Err(err) => {
            if err.error_len().is_some() || !allow_straddle {
                return None;
            }
            if err.valid_up_to() > 0 {
                std::str::from_utf8(&bytes[at..at + err.valid_up_to()]).ok()
            } else {
                for width in 2..=4 {
                    if at + width <= bytes.len()
                        && let Ok(s) = std::str::from_utf8(&bytes[at..at + width])
                    {
                        return Some(s);
                    }
                }
                None
            }
        }
    }
}

/// Unescapes parser-validated JSON string bytes `raw` in bounded `<= 4 KiB` /
/// `input_room(12)` chunks, metering **exact raw consumed input bytes** (not
/// shorter decoded output) and validating literal UTF-8 segments once inline.
///
/// # Errors
///
/// Propagates `SearchError::Resource` from `push_str`,
/// `SearchError::Cancelled`/`SearchError::Deadline` from [`WorkUnit::InputBytes`],
/// and `invalid_utf8()` when literal bytes contain malformed UTF-8.
fn unescape_raw_metered(
    raw: &[u8],
    work: &mut TextWork,
    mut push_str: impl FnMut(&str, &mut TextWork) -> Result<(), SearchError>,
    invalid_utf8: impl FnOnce() -> SearchError,
) -> Result<(), SearchError> {
    let mut at = 0usize;
    let mut since = 0usize;
    let mut cap = work.input_room(12)?.min(4_096);
    while at < raw.len() {
        if since + 12 > cap && since > 0 {
            work.advance(WorkUnit::InputBytes, since)?;
            since = 0;
            cap = work.input_room(12)?.min(4_096);
        }
        if raw[at] == b'\\' {
            let Some(&kind) = raw.get(at + 1) else {
                since += 1;
                break;
            };
            let (ch, consumed) = match kind {
                b'b' => ('\x08', 2),
                b'f' => ('\x0c', 2),
                b'n' => ('\n', 2),
                b'r' => ('\r', 2),
                b't' => ('\t', 2),
                b'u' => {
                    let hex1 = &raw[at + 2..(at + 6).min(raw.len())];
                    let mut consumed = 2 + hex1.len();
                    let mut unit = parse_hex4(hex1);
                    if (0xd800..=0xdbff).contains(&unit)
                        && raw.get(at + consumed..at + consumed + 2) == Some(b"\\u")
                    {
                        let hex2_lo = at + consumed + 2;
                        if let Some(hex2) = raw.get(hex2_lo..hex2_lo + 4)
                            && hex2.iter().all(u8::is_ascii_hexdigit)
                        {
                            let low = parse_hex4(hex2);
                            if (0xdc00..=0xdfff).contains(&low) {
                                consumed += 6;
                                unit = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
                            }
                        }
                    }
                    (
                        char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER),
                        consumed,
                    )
                }
                other => (char::from(other), 2),
            };
            let mut buf = [0_u8; 4];
            push_str(ch.encode_utf8(&mut buf), work)?;
            at += consumed;
            since += consumed;
            continue;
        }

        let avail = cap.saturating_sub(since).max(4);
        let limit = (at + avail).min(raw.len());
        let mut scan_end = at;
        while scan_end < limit && raw[scan_end] != b'\\' {
            scan_end += 1;
        }
        let allow_straddle = scan_end < raw.len() && raw[scan_end] != b'\\';
        let Some(chunk_str) = next_utf8_chunk(raw, at, scan_end, allow_straddle) else {
            return Err(invalid_utf8());
        };
        push_str(chunk_str, work)?;
        at += chunk_str.len();
        since += chunk_str.len();
    }
    if since > 0 {
        work.advance(WorkUnit::InputBytes, since)?;
    }
    Ok(())
}

/// Advances [`WorkUnit::InputBytes`] in chunks never exceeding remaining room or `WorkUnit::InputBytes.limit()`.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if interrupted across chunks.
pub(super) fn meter_input_bytes(work: &mut TextWork, mut bytes: usize) -> Result<(), SearchError> {
    while bytes > 0 {
        let room = work.input_room(1)?.min(4_096);
        let step = bytes.min(room);
        work.advance(WorkUnit::InputBytes, step)?;
        bytes -= step;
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

/// Validates `bytes` as UTF-8 incrementally in `<= work.input_room(4)?.min(4096)`-byte chunks
/// and invokes `emit_str` on each validated `&str` chunk plus its byte base offset, metering
/// [`WorkUnit::InputBytes`].
///
/// # Errors
///
/// Propagates [`SearchError`] from `emit_str` or interruption checks.
fn visit_utf8_chunks(
    bytes: &[u8],
    work: &mut TextWork,
    mut emit_str: impl FnMut(usize, &str, &mut TextWork) -> Result<(), SearchError>,
) -> Result<bool, SearchError> {
    let mut at = 0_usize;
    while at < bytes.len() {
        let room = work.input_room(4)?.min(4096);
        let end = (at + room).min(bytes.len());
        let Some(chunk_str) = next_utf8_chunk(bytes, at, end, end < bytes.len()) else {
            return Ok(false);
        };
        emit_str(at, chunk_str, work)?;
        meter_input_bytes(work, chunk_str.len())?;
        at += chunk_str.len();
    }
    Ok(true)
}

/// Validates `bytes` as UTF-8 in bounded chunks and pushes each validated `&str` slice directly
/// into `out`.
///
/// # Errors
///
/// Propagates growth refusal or work interruption errors.
fn push_utf8_chunks(
    bytes: &[u8],
    out: &mut ChargedString,
    work: &mut TextWork,
) -> Result<bool, SearchError> {
    visit_utf8_chunks(bytes, work, |_at, chunk, work| out.push_str(chunk, work))
}

/// Validates `bytes` as UTF-8 and finds the byte offset of the first non-whitespace scalar in one
/// bounded chunked pass using [`visit_utf8_chunks`], returning `Ok(None)` if invalid UTF-8 is
/// encountered.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if interrupted across chunks.
fn validate_utf8_and_trim_start(
    bytes: &[u8],
    work: &mut TextWork,
) -> Result<Option<usize>, SearchError> {
    let mut first_non_ws: Option<usize> = None;
    let valid = visit_utf8_chunks(bytes, work, |at, chunk, _work| {
        if first_non_ws.is_none()
            && let Some((rel, _)) = chunk.char_indices().find(|&(_, ch)| !ch.is_whitespace())
        {
            first_non_ws = Some(at + rel);
        }
        Ok(())
    })?;
    Ok(valid.then(|| first_non_ws.unwrap_or(bytes.len())))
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

    if let Some(str_range) = string(raw_slice).or_else(|| binary(raw_slice)) {
        let bytes = &raw_slice[str_range.clone()];
        let Some(leading_bytes) = validate_utf8_and_trim_start(bytes, work)? else {
            return Ok(());
        };
        extract_text_or_json(
            bytes,
            leading_bytes,
            field_base + str_range.start,
            field,
            base_kind,
            scratch,
            work,
        )?;
    } else if Container::new(raw_slice).is_some() {
        extract_native(dict, raw_slice, field_base, field, base_kind, scratch, work)?;
    }

    let arena = scratch.arena.as_str();
    for i in 0..scratch.occs.len() {
        if i > 0 && i % WorkUnit::Terms.limit() == 0 {
            work.check()?;
        }
        let occ = scratch.occs[i];
        let role = occ.role.map(|(s, e)| &arena[s..e]);
        let text = &arena[occ.text.0..occ.text.1];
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
/// escaped)` slice inside the row's Variant `value` bytes into `out` (`ChargedString`),
/// keeping UTF-8 validated without a post-decode buffer re-scan.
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
    out: &mut ChargedString,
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
    let start = out.len();
    if escaped {
        unescape_raw_metered(
            raw,
            work,
            |chunk, work| out.push_str(chunk, work),
            || SearchError::Corrupt {
                detail: "winning sensitive excerpt slice is not valid UTF-8".to_owned(),
            },
        )?;
    } else if !push_utf8_chunks(raw, out, work)? {
        out.truncate(start);
        return Err(SearchError::Corrupt {
            detail: "winning sensitive excerpt slice is not valid UTF-8".to_owned(),
        });
    }
    Ok(())
}

/// Extracts occurrences from a UTF-8 plain text or JSON string whose UTF-8 validity and
/// `leading_bytes` whitespace prefix were checked by [`validate_utf8_and_trim_start`].
///
/// # Errors
///
/// Returns [`SearchError::Resource`], [`SearchError::Invalid`], or work interruptions propagated
/// from metered JSON scanning or scratch reservation.
fn extract_text_or_json(
    bytes: &[u8],
    leading_bytes: usize,
    val_base: usize,
    field: SensitiveField,
    base_kind: PartKind,
    scratch: &mut SensitiveScratch,
    work: &mut TextWork,
) -> Result<(), SearchError> {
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
        let Some(text) = scratch.push_validated_utf8(bytes, work)? else {
            return Ok(());
        };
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
                is_part_list,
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
                let elem_part = if is_part_list { index } else { fixed_part };
                let elem_msg = if is_root { 0 } else { message };
                let elem_ord = if is_part_list {
                    0
                } else {
                    scratch.occs.len() - mark_occ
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
                                    is_part_list: true,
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
                        is_part_list: true,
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
                        is_part_list: false,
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
        normalize_text_ordinals(&mut scratch.occs[mark_occ..]);
    }
}

/// Assigns strictly ascending `text_ordinal` (`0, 1, ...`) per `(message, part)` slice
/// in preserved source occurrence order without colliding across nested sibling arrays.
fn normalize_text_ordinals(occs: &mut [StagedOcc]) {
    if occs.is_empty() {
        return;
    }
    let mut ord = 0_usize;
    let mut prev_mp = (occs[0].message, occs[0].part);
    for occ in occs {
        let mp = (occ.message, occ.part);
        if mp != prev_mp {
            ord = 0;
            prev_mp = mp;
        }
        occ.text_ordinal = ord;
        ord += 1;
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
                meter_input_bytes(work, 1)?;
                if let Some(sr) = string(child) {
                    match &child[sr] {
                        b"text" => info.typed_kind = Some(PartKind::Text),
                        b"tool_call_response" => info.typed_kind = Some(PartKind::ToolResponse),
                        _ => info.unknown_type = true,
                    }
                } else {
                    info.unknown_type = true;
                }
            }
            b"role" => {
                if let Some(sr) = string(child) {
                    let bytes = &child[sr];
                    if let Some(span) = scratch.push_validated_utf8(bytes, work)? {
                        info.own_role = Some(span);
                    }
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
            normalize_text_ordinals(&mut scratch.occs);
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
                            flags: NativeFrame::FLAG_PART_LIST,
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
            let elem_part = if frame.is_part_list() {
                child_idx
            } else {
                frame.part
            };
            let (elem_ord, child_mark_occ) = if frame.is_part_list() {
                (0, scratch.occs.len())
            } else {
                (scratch.occs.len() - frame.mark_occ, frame.mark_occ)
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
    /// Array that defines part boundaries (`is_root` or `"parts"`).
    const FLAG_PART_LIST: u8 = 1 << 5;

    /// Whether this container is a Native object.
    const fn is_object(self) -> bool {
        (self.flags & Self::FLAG_OBJECT) != 0
    }

    /// Whether this container is at the top level.
    const fn is_root(self) -> bool {
        (self.flags & Self::FLAG_ROOT) != 0
    }

    /// Whether this list defines part ordinals (`is_root` or `"parts"`).
    const fn is_part_list(self) -> bool {
        (self.flags & Self::FLAG_PART_LIST) != 0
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
            flags |= NativeFrame::FLAG_ROOT | NativeFrame::FLAG_PART_LIST;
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
        if !bytes.is_empty()
            && let Some(text) = scratch.push_validated_utf8(bytes, work)?
        {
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
        if !bytes.is_empty()
            && let Some(text) = scratch.push_validated_utf8(bytes, work)?
        {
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

/// Unit tests directly exercising bounded raw-input escape decoding invariants
/// that end-to-end searches cannot isolate below enclosing pre-validation passes.
#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::execution::memory_pool::UnboundedMemoryPool;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    /// Verifies directly against `unescape_raw_metered` (without any enclosing
    /// `validate_utf8_and_trim_start` pre-scan) that raw JSON escape runs exceeding
    /// `WorkUnit::InputBytes` (64 KiB) while collapsing to < 64 KiB decoded bytes
    /// cancel within bounded `InputBytes` intervals, release all grants, and
    /// otherwise meter exact consumed raw input length (`raw.len()`).
    ///
    /// # Panics
    ///
    /// Panics if `unescape_raw_metered` fails to cancel within `WorkUnit::InputBytes`,
    /// leaks `ChargedString` reservations, alters decoded output parity, or
    /// under-meters consumed `InputBytes` below `raw.len()`.
    #[test]
    fn unescape_raw_metered_enforces_raw_byte_budget_and_output_parity() {
        // 15_000 `\u0041` escapes = 90_000 raw bytes (> 64 KiB WorkUnit::InputBytes limit),
        // collapsing to only 15_000 decoded bytes (< 64 KiB). Must cancel on raw input even
        // without an enclosing `validate_utf8_and_trim_start` pre-scan, and must meter raw.len().
        let raw_payload = "\\u0041".repeat(15_000);
        let raw = raw_payload.as_bytes();
        let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::new(UnboundedMemoryPool::default());

        let token = CancellationToken::new();
        let mut cancel_work = TextWork::new(
            Arc::clone(&pool),
            1 << 20,
            token,
            Instant::now() + Duration::from_secs(30),
        )
        .with_observations();
        cancel_work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
        let mut cancel_out = ChargedString::new(&cancel_work, ChargeKind::Scratch);
        let err = unescape_raw_metered(
            raw,
            &mut cancel_work,
            |chunk, w| cancel_out.push_str(chunk, w),
            || SearchError::Invalid {
                detail: "invalid utf8".to_owned(),
            },
        )
        .expect_err("raw > 64 KiB escape run must cancel even when decoded < 64 KiB");
        assert!(matches!(err, SearchError::Cancelled { .. }));
        let cancel_obs = cancel_work.observations().expect("obs");
        assert!(cancel_obs.completed_units(WorkUnit::InputBytes) > 0);
        assert!(
            cancel_obs
                .intervals_including_exit(WorkUnit::InputBytes)
                .iter()
                .all(|&d| d <= WorkUnit::InputBytes.limit())
        );
        drop(cancel_out);
        assert_eq!(cancel_work.held_bytes(), 0);

        let token2 = CancellationToken::new();
        let mut ok_work = TextWork::new(
            pool,
            1 << 20,
            token2,
            Instant::now() + Duration::from_secs(30),
        )
        .with_observations();
        let mut decoded = ChargedString::new(&ok_work, ChargeKind::Scratch);
        unescape_raw_metered(
            raw,
            &mut ok_work,
            |chunk, w| decoded.push_str(chunk, w),
            || SearchError::Invalid {
                detail: "invalid utf8".to_owned(),
            },
        )
        .expect("full unescape succeeds");
        assert_eq!(decoded.len(), 15_000);
        assert_eq!(decoded.as_str(), "A".repeat(15_000));
        let ok_obs = ok_work.observations().expect("obs");
        assert_eq!(ok_obs.completed_units(WorkUnit::InputBytes), raw.len());
        assert!(
            ok_obs
                .intervals_including_exit(WorkUnit::InputBytes)
                .iter()
                .all(|&d| d <= WorkUnit::InputBytes.limit())
        );
        drop(decoded);
        assert_eq!(ok_work.held_bytes(), 0);
    }
}
