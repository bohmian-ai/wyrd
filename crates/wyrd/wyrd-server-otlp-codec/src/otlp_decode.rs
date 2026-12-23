//! Allocation-free OTLP wire preflight for server-owned decode adapters.

use std::borrow::Cow;
use std::mem::size_of;

use wyrd_tonic::otlp::common::v1::{
    AnyValue, ArrayValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList, any_value,
};
use wyrd_tonic::otlp::input::{AttributeList, AttributePool, PoolRange, ResourceInput, ScopeInput};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, span};
use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
use wyrd_tonic::otlp::traces_input::{EventInput, LinkInput, SpanInput, StatusInput, TraceInput};

/// Maximum deprecated protobuf group nesting accepted by the bounded scanner.
pub(crate) const MAX_WIRE_GROUP_DEPTH: usize = 8;

/// Ceilings and projected widths one request's preflight is charged against.
///
/// The ingress that owns the table definitions supplies every value, so the
/// codec never names a storage layout. A width the signal does not project is
/// zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeBudget {
    /// Largest accepted encoded request, in bytes.
    pub request_bytes: usize,
    /// Largest accepted generated or projected size, in bytes.
    pub expanded_bytes: usize,
    /// Deepest accepted `AnyValue` nesting.
    pub value_depth: usize,
    /// Fixed bytes of one projected record row.
    pub row: usize,
    /// Fixed bytes of one nested span event.
    pub event: usize,
    /// Fixed bytes of one nested span link.
    pub link: usize,
    /// Fixed bytes of one nested metric exemplar.
    pub exemplar: usize,
}

/// Why the codec refused one export.
///
/// Internal to the server tier: ingress converts it to its own refusal before
/// a client sees it.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DecodeError {
    /// The request is malformed; the text is the client-safe detail.
    #[error("{0}")]
    Decode(String),
    /// The request, or what it expands to, exceeds its budget.
    #[error("OTLP payload of {bytes} bytes exceeds the {limit}-byte limit")]
    PayloadTooLarge {
        /// Observed size in bytes.
        bytes: u64,
        /// Exceeded ceiling in bytes.
        limit: u64,
    },
}

/// Exact adapter facts established without constructing generated messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtlpDecodePlan {
    /// Encoded protobuf bytes inspected by the preflight.
    pub wire_bytes: usize,
    /// Generated request storage admitted before prost construction.
    pub decode_bytes: usize,
    /// Conservative canonical Arrow-plus-managed output the request projects to.
    pub projected_bytes: usize,
}

impl OtlpDecodePlan {
    /// Returns the generated-request backing the caller reserves before
    /// generated decode.
    ///
    /// Projected Arrow output is not charged here: Scribe charges it when it
    /// is materialized.
    #[must_use]
    pub const fn reservation_bytes(&self) -> usize {
        self.decode_bytes
    }
}

/// Resource envelope copies each descendant row may retain: the attribute
/// encoding, the promoted `service.name`, and entity-reference offsets.
pub(crate) const RESOURCE_FAN_OUT: usize = 3;

/// Scope and metric-descriptor copies each descendant row may retain.
pub(crate) const GROUP_FAN_OUT: usize = 2;

/// Record payload copies one row may retain: its canonical columns plus
/// promoted attribute values and correlation text.
const RECORD_FAN_OUT: usize = 2;

/// Maximum nesting of open resource, scope, metric, and record frames.
const MAX_OUTPUT_FRAMES: usize = 4;

/// Refuses a request whose typed backing or projected output exceeds the
/// derived expanded-data ceiling.
///
/// # Errors
///
/// Returns [`DecodeError::PayloadTooLarge`] naming the first bound exceeded.
pub(crate) fn enforce_expanded_ceiling(
    decode_bytes: usize,
    projected_bytes: usize,
    budget: DecodeBudget,
) -> Result<(), DecodeError> {
    let limit = budget.expanded_bytes;
    for bytes in [decode_bytes, projected_bytes] {
        if bytes > limit {
            return Err(DecodeError::PayloadTooLarge {
                bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
                limit: u64::try_from(limit).unwrap_or(u64::MAX),
            });
        }
    }
    Ok(())
}

/// One open resource, scope, metric, or record while projecting output.
#[derive(Clone, Copy, Debug, Default)]
struct OutputFrame {
    /// Typed backing bytes charged when the frame opened.
    decode_start: usize,
    /// Generated struct layout of the element, which is not projected payload.
    layout: usize,
    /// Rows projected when the frame opened.
    rows_start: usize,
    /// Typed backing bytes owned by already-closed child frames.
    children: usize,
}

/// Conservative projected canonical output of one OTLP request.
///
/// The preflight opens a frame for each resource, scope, metric, and record
/// and closes it with the typed payload backing charged meanwhile. A closed record
/// charges its fixed row width plus [`RECORD_FAN_OUT`] copies of the backing
/// it owns; a closed group charges its own backing once per descendant row,
/// times its fan-out, because every row repeats its envelope. Typed backing
/// is an upper bound on the payload bytes projection re-encodes, and charging
/// on close keeps the bound independent of protobuf field order. Arithmetic
/// saturates so an overflow reads as an over-limit request.
#[derive(Debug, Default)]
pub(crate) struct ProjectedOutput {
    /// Projected output bytes charged so far.
    bytes: usize,
    /// Records closed so far.
    rows: usize,
    /// Open frames, innermost last.
    frames: [OutputFrame; MAX_OUTPUT_FRAMES],
    /// Number of open frames.
    depth: usize,
}

impl ProjectedOutput {
    /// Returns the projected output bytes charged so far.
    pub(crate) const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Charges fixed-width output that does not depend on typed backing, such
    /// as one nested event, link, or exemplar.
    pub(crate) const fn add(&mut self, bytes: usize) {
        self.bytes = self.bytes.saturating_add(bytes);
    }

    /// Opens a frame at the current typed backing total, before the caller
    /// charges the element's generated struct `layout`.
    ///
    /// # Panics
    ///
    /// Panics when more than [`MAX_OUTPUT_FRAMES`] frames are open, which the
    /// fixed OTLP message hierarchy never produces.
    pub(crate) fn open(&mut self, decode_now: usize, layout: usize) {
        self.frames[self.depth] = OutputFrame {
            decode_start: decode_now,
            layout,
            rows_start: self.rows,
            children: 0,
        };
        self.depth += 1;
    }

    /// Closes the innermost frame and returns the payload backing it owns
    /// (excluding child frames and its own struct layout), crediting its whole
    /// backing to the enclosing frame.
    ///
    /// # Panics
    ///
    /// Panics when no frame is open, which a balanced preflight never does.
    fn close(&mut self, decode_now: usize) -> (usize, OutputFrame) {
        self.depth -= 1;
        let frame = self.frames[self.depth];
        let total = decode_now.saturating_sub(frame.decode_start);
        if let Some(parent) = self.depth.checked_sub(1) {
            let parent = &mut self.frames[parent];
            parent.children = parent.children.saturating_add(total);
        }
        (
            total
                .saturating_sub(frame.children)
                .saturating_sub(frame.layout),
            frame,
        )
    }

    /// Closes one resource, scope, or metric group, charging its own backing
    /// `fan_out` times for every row projected beneath it.
    pub(crate) fn close_group(&mut self, decode_now: usize, fan_out: usize) {
        let (own, frame) = self.close(decode_now);
        let rows = self.rows - frame.rows_start;
        self.add(own.saturating_mul(fan_out).saturating_mul(rows));
    }

    /// Closes one record, charging its fixed row width plus its payload copies.
    pub(crate) fn close_record(&mut self, decode_now: usize, row_bytes: usize) {
        let (own, _) = self.close(decode_now);
        self.rows += 1;
        self.add(row_bytes.saturating_add(own.saturating_mul(RECORD_FAN_OUT)));
    }
}

/// How many of each view and pooled value a borrowed decode of one trace
/// export holds, counted by [`preflight_trace_protobuf`].
///
/// Resource and scope attributes are decoded into owned messages, so they are
/// not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TracePoolCounts {
    /// Resource groups.
    pub(crate) resources: usize,
    /// Scope groups.
    pub(crate) scopes: usize,
    /// Spans.
    pub(crate) spans: usize,
    /// Span events.
    pub(crate) events: usize,
    /// Span links.
    pub(crate) links: usize,
    /// Span, event, and link attribute entries, nested entries included.
    pub(crate) entries: usize,
    /// Array items.
    pub(crate) values: usize,
}

/// Bounded counters used while walking one trace export.
#[derive(Debug)]
struct TraceWireFacts {
    /// Ceilings and projected widths supplied by ingress.
    budget: DecodeBudget,
    /// Public-layout and exact backing capacity required by the typed request.
    decode_bytes: usize,
    /// Conservative projected canonical output.
    output: ProjectedOutput,
    /// The views and pooled values a borrowed decode holds.
    pool: TracePoolCounts,
}

impl TraceWireFacts {
    /// Creates the fixed counter set with the root request allocation included.
    fn new(budget: DecodeBudget) -> Self {
        Self {
            budget,
            decode_bytes: size_of::<ExportTraceServiceRequest>(),
            output: ProjectedOutput::default(),
            pool: TracePoolCounts::default(),
        }
    }
}

/// Signal-specific decode-byte and optional pool accounting for shared OTLP
/// preflight traversal.
pub(crate) trait WireAccounting {
    /// Configured maximum nesting depth for `AnyValue` and protobuf groups.
    fn value_depth(&self) -> usize;

    /// Mutable reference to the running typed decode-byte total.
    fn decode_bytes_mut(&mut self) -> &mut usize;

    /// Mutable references to `(entries, values)` pool counters when this
    /// signal supports borrowed pooled decoding.
    fn pool_counts_mut(&mut self) -> Option<(&mut usize, &mut usize)> {
        None
    }

    /// Charges generated layouts or backing capacity bytes.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error on arithmetic overflow.
    fn add_decode_bytes(&mut self, amount: usize) -> Result<(), DecodeError> {
        let decode_bytes = self.decode_bytes_mut();
        *decode_bytes = decode_bytes
            .checked_add(amount)
            .ok_or_else(|| malformed("OTLP protobuf capacity overflow"))?;
        Ok(())
    }

    /// Charges one retained attribute layout and optional pooled entry.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error on arithmetic overflow.
    fn add_attribute(&mut self) -> Result<(), DecodeError> {
        if let Some((entries, _)) = self.pool_counts_mut() {
            *entries += 1;
        }
        self.add_decode_bytes(size_of::<KeyValue>())
    }

    /// Charges one retained `AnyValue` array item layout and optional pooled value.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error on arithmetic overflow.
    fn add_array_value(&mut self) -> Result<(), DecodeError> {
        self.add_decode_bytes(size_of::<AnyValue>())?;
        if let Some((_, values)) = self.pool_counts_mut() {
            *values += 1;
        }
        Ok(())
    }

    /// Runs `f` without retaining signal-specific pool counts (for resource
    /// and scope attributes that decode into owned messages).
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `f`.
    fn with_unpooled<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, DecodeError>,
    ) -> Result<T, DecodeError> {
        let saved = self
            .pool_counts_mut()
            .map(|(entries, values)| (*entries, *values));
        let result = f(self);
        if let (Some((saved_entries, saved_values)), Some((entries, values))) =
            (saved, self.pool_counts_mut())
        {
            *entries = saved_entries;
            *values = saved_values;
        }
        result
    }
}

impl WireAccounting for TraceWireFacts {
    fn value_depth(&self) -> usize {
        self.budget.value_depth
    }

    fn decode_bytes_mut(&mut self) -> &mut usize {
        &mut self.decode_bytes
    }

    fn pool_counts_mut(&mut self) -> Option<(&mut usize, &mut usize)> {
        Some((&mut self.pool.entries, &mut self.pool.values))
    }
}

/// One parsed protobuf field borrowing its original wire storage.
#[derive(Clone, Copy, Debug)]
pub(crate) enum WireValue<'a> {
    /// Varint field value.
    Varint(u64),
    /// Fixed-width 64-bit value.
    Fixed64(u64),
    /// Length-delimited field payload.
    Bytes(&'a [u8]),
    /// Fixed-width 32-bit value.
    Fixed32(u32),
    /// Deprecated group field whose contents were framing-validated and skipped.
    Group,
}

/// Non-materializing protobuf cursor over one message body.
#[derive(Debug)]
pub(crate) struct WireFields<'a> {
    /// Complete borrowed message bytes.
    bytes: &'a [u8],
    /// Next unread byte offset.
    pub(crate) cursor: usize,
    /// Maximum deprecated-group nesting accepted by this cursor.
    group_depth_limit: usize,
}

impl<'a> WireFields<'a> {
    /// Creates a cursor without allocating or copying the message.
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            cursor: 0,
            group_depth_limit: MAX_WIRE_GROUP_DEPTH,
        }
    }

    /// Creates a cursor using an operator-lowered group-depth ceiling.
    pub(crate) fn with_group_depth(bytes: &'a [u8], group_depth_limit: usize) -> Self {
        Self {
            bytes,
            cursor: 0,
            group_depth_limit: group_depth_limit.min(MAX_WIRE_GROUP_DEPTH),
        }
    }

    /// Reads the next field while validating protobuf framing.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error for invalid tags, wire
    /// types, varints, lengths, or truncated fixed-width values.
    pub(crate) fn next(&mut self) -> Result<Option<(u32, WireValue<'a>)>, DecodeError> {
        if self.cursor == self.bytes.len() {
            return Ok(None);
        }
        let key = self.read_varint()?;
        let tag = u32::try_from(key >> 3).map_err(|_| malformed("invalid protobuf tag"))?;
        if tag == 0 {
            return Err(malformed("protobuf tag zero is invalid"));
        }
        let value = match key & 7 {
            0 => WireValue::Varint(self.read_varint()?),
            1 => WireValue::Fixed64(self.read_fixed_u64()?),
            2 => {
                let length = usize::try_from(self.read_varint()?)
                    .map_err(|_| malformed("protobuf length does not fit usize"))?;
                let end = self
                    .cursor
                    .checked_add(length)
                    .ok_or_else(|| malformed("protobuf length overflow"))?;
                let value = self
                    .bytes
                    .get(self.cursor..end)
                    .ok_or_else(|| malformed("truncated protobuf field"))?;
                self.cursor = end;
                WireValue::Bytes(value)
            }
            3 => {
                self.skip_group(tag)?;
                WireValue::Group
            }
            5 => WireValue::Fixed32(self.read_fixed_u32()?),
            _ => return Err(malformed("unsupported protobuf wire type")),
        };
        Ok(Some((tag, value)))
    }

    /// Reads one canonical protobuf varint from the current cursor. A
    /// single-byte varint, the common case for tags and short lengths,
    /// returns before the general loop.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error for truncation or a value
    /// wider than ten bytes.
    pub(crate) fn read_varint(&mut self) -> Result<u64, DecodeError> {
        if let Some(&byte) = self.bytes.get(self.cursor)
            && byte < 0x80
        {
            self.cursor += 1;
            return Ok(u64::from(byte));
        }
        let mut value = 0_u64;
        for shift in (0..70).step_by(7) {
            let byte = *self
                .bytes
                .get(self.cursor)
                .ok_or_else(|| malformed("truncated protobuf varint"))?;
            self.cursor += 1;
            if shift == 63 && byte > 1 {
                return Err(malformed("protobuf varint overflow"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(malformed("protobuf varint exceeds ten bytes"))
    }

    /// Reads one little-endian fixed64 value.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error when eight bytes are absent.
    fn read_fixed_u64(&mut self) -> Result<u64, DecodeError> {
        let end = self
            .cursor
            .checked_add(8)
            .ok_or_else(|| malformed("protobuf fixed64 overflow"))?;
        let bytes: [u8; 8] = self
            .bytes
            .get(self.cursor..end)
            .ok_or_else(|| malformed("truncated protobuf fixed64"))?
            .try_into()
            .map_err(|_| malformed("invalid protobuf fixed64"))?;
        self.cursor = end;
        Ok(u64::from_le_bytes(bytes))
    }

    /// Skips one little-endian fixed32 value.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error when four bytes are absent.
    fn read_fixed_u32(&mut self) -> Result<u32, DecodeError> {
        let end = self
            .cursor
            .checked_add(4)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| malformed("truncated protobuf fixed32"))?;
        let bytes: [u8; 4] = self
            .bytes
            .get(self.cursor..end)
            .ok_or_else(|| malformed("truncated protobuf fixed32"))?
            .try_into()
            .map_err(|_| malformed("invalid protobuf fixed32"))?;
        self.cursor = end;
        Ok(u32::from_le_bytes(bytes))
    }

    /// Skips one unknown protobuf group, including nested groups.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error for invalid framing,
    /// truncation, or a mismatched end-group tag.
    fn skip_group(&mut self, group_tag: u32) -> Result<(), DecodeError> {
        if self.group_depth_limit == 0 {
            return Err(malformed("protobuf group nesting depth exceeded"));
        }
        let mut tags = [0_u32; MAX_WIRE_GROUP_DEPTH];
        tags[0] = group_tag;
        let mut depth = 1_usize;
        loop {
            let key = self.read_varint()?;
            let tag = u32::try_from(key >> 3).map_err(|_| malformed("invalid protobuf tag"))?;
            if tag == 0 {
                return Err(malformed("protobuf tag zero is invalid"));
            }
            let wire_type = key & 7;
            if wire_type == 4 {
                let index = depth
                    .checked_sub(1)
                    .ok_or_else(|| malformed("protobuf group depth underflow"))?;
                let expected = tags
                    .get(index)
                    .ok_or_else(|| malformed("protobuf group depth overflow"))?;
                if *expected != tag {
                    return Err(malformed("mismatched protobuf end-group tag"));
                }
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            } else if wire_type == 3 {
                if depth == self.group_depth_limit {
                    return Err(malformed("protobuf group nesting depth exceeded"));
                }
                let slot = tags
                    .get_mut(depth)
                    .ok_or_else(|| malformed("protobuf group nesting depth exceeded"))?;
                *slot = tag;
                depth += 1;
            } else {
                self.skip_value(wire_type)?;
            }
        }
    }

    /// Skips one already-keyed protobuf value while validating its framing.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error for invalid wire types,
    /// lengths, varints, groups, or truncated fixed-width values.
    fn skip_value(&mut self, wire_type: u64) -> Result<(), DecodeError> {
        match wire_type {
            0 => {
                self.read_varint()?;
            }
            1 => {
                self.read_fixed_u64()?;
            }
            2 => {
                let length = usize::try_from(self.read_varint()?)
                    .map_err(|_| malformed("protobuf length does not fit usize"))?;
                self.cursor = self
                    .cursor
                    .checked_add(length)
                    .filter(|end| *end <= self.bytes.len())
                    .ok_or_else(|| malformed("truncated protobuf field"))?;
            }
            5 => {
                self.read_fixed_u32()?;
            }
            _ => return Err(malformed("unsupported protobuf wire type")),
        }
        Ok(())
    }
}

/// Preflights one OTLP trace protobuf body before generated-type allocation.
///
/// Unknown fields are framing-validated and skipped without allocation. Known
/// trace/resource/scope/span/attribute fields contribute exact public-layout
/// and backing capacities to the returned decode plan.
///
/// # Errors
///
/// Returns the stable malformed-request error for invalid framing, nesting, or
/// configured limit excess.
pub fn preflight_trace_protobuf(
    bytes: &[u8],
    budget: DecodeBudget,
) -> Result<(OtlpDecodePlan, TracePoolCounts), DecodeError> {
    if bytes.len() > budget.request_bytes {
        return Err(DecodeError::PayloadTooLarge {
            bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            limit: u64::try_from(budget.request_bytes).unwrap_or(u64::MAX),
        });
    }
    let mut facts = TraceWireFacts::new(budget);
    let mut fields = WireFields::with_group_depth(bytes, budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        if tag == 1 {
            let WireValue::Bytes(resource) = value else {
                return Err(malformed("trace resources must be length-delimited"));
            };
            facts
                .output
                .open(facts.decode_bytes, size_of::<ResourceSpans>());
            facts.add_decode_bytes(size_of::<ResourceSpans>())?;
            facts.pool.resources += 1;
            visit_resource_spans(resource, &mut facts)?;
            facts
                .output
                .close_group(facts.decode_bytes, RESOURCE_FAN_OUT);
        }
    }
    enforce_expanded_ceiling(facts.decode_bytes, facts.output.bytes(), budget)?;
    Ok((
        OtlpDecodePlan {
            wire_bytes: bytes.len(),
            decode_bytes: facts.decode_bytes,
            projected_bytes: facts.output.bytes(),
        },
        facts.pool,
    ))
}

/// Byte lengths of a message's singular length-delimited fields, kept
/// last-wins while the message is walked once.
///
/// Protobuf retains only the final occurrence of a singular field, so the
/// preflight charges each one after the walk instead of rescanning the message
/// per field.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LastLengths<const N: usize>([Option<usize>; N]);

impl<const N: usize> Default for LastLengths<N> {
    /// No field seen yet.
    fn default() -> Self {
        Self([None; N])
    }
}

impl<const N: usize> LastLengths<N> {
    /// Records one occurrence of the singular field at `index`.
    ///
    /// # Errors
    ///
    /// Returns the same wrong-wire refusal a rescan would, when the occurrence
    /// is not length-delimited.
    fn record(&mut self, index: usize, value: WireValue<'_>) -> Result<(), DecodeError> {
        let WireValue::Bytes(value) = value else {
            return Err(wrong_wire("singular bytes field"));
        };
        self.0[index] = Some(value.len());
        Ok(())
    }

    /// Keeps every field `later` carries, as merging a later message does.
    pub(crate) fn merge(&mut self, later: Self) {
        for (slot, value) in self.0.iter_mut().zip(later.0) {
            if value.is_some() {
                *slot = value;
            }
        }
    }

    /// Charges every retained field's bytes.
    ///
    /// # Errors
    ///
    /// Returns the stable malformed-request error on arithmetic overflow.
    pub(crate) fn charge(self, facts: &mut impl WireAccounting) -> Result<(), DecodeError> {
        self.0
            .into_iter()
            .flatten()
            .try_for_each(|bytes| facts.add_decode_bytes(bytes))
    }
}

/// Visits one `ResourceSpans` message and its nested scope groups.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid wire shapes or limits.
fn visit_resource_spans(bytes: &[u8], facts: &mut TraceWireFacts) -> Result<(), DecodeError> {
    let mut schema_url = LastLengths::<1>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(resource)) => visit_resource(resource, facts)?,
            (2, WireValue::Bytes(scope)) => {
                facts
                    .output
                    .open(facts.decode_bytes, size_of::<ScopeSpans>());
                facts.add_decode_bytes(size_of::<ScopeSpans>())?;
                facts.pool.scopes += 1;
                visit_scope_spans(scope, facts)?;
                facts.output.close_group(facts.decode_bytes, GROUP_FAN_OUT);
            }
            (3, value) => schema_url.record(0, value)?,
            (1 | 2, _) => return Err(wrong_wire("resource spans")),
            _ => {}
        }
    }
    schema_url.charge(facts)
}

/// Visits all occurrences merged into one optional resource field.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid resource framing,
/// wrong wire types, or configured limits.
pub(crate) fn visit_merged_resource(
    bytes: &[u8],
    wanted_tag: u32,
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    let mut fields = WireFields::with_group_depth(bytes, facts.value_depth());
    while let Some((tag, value)) = fields.next()? {
        if tag != wanted_tag {
            continue;
        }
        let WireValue::Bytes(resource) = value else {
            return Err(wrong_wire("optional resource"));
        };
        visit_resource(resource, facts)?;
    }
    Ok(())
}

/// Visits one OTLP resource and counts attribute/entity backing storage.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
pub(crate) fn visit_resource(
    bytes: &[u8],
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    facts.with_unpooled(|facts| {
        let mut fields = WireFields::with_group_depth(bytes, facts.value_depth());
        while let Some((tag, value)) = fields.next()? {
            match (tag, value) {
                (1, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
                (3, WireValue::Bytes(entity)) => {
                    facts.add_decode_bytes(size_of::<EntityRef>())?;
                    facts
                        .add_decode_bytes(entity_ref_decode_bytes(entity, facts.value_depth())?)?;
                }
                (2, WireValue::Varint(_)) => {}
                (1..=3, _) => return Err(wrong_wire("resource")),
                _ => {}
            }
        }
        Ok(())
    })
}

/// Visits all occurrences merged into one optional instrumentation scope field.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid scope framing, wrong
/// wire types, or configured limits.
pub(crate) fn visit_merged_scope(
    bytes: &[u8],
    wanted_tag: u32,
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    let mut scope_text = LastLengths::<2>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.value_depth());
    while let Some((tag, value)) = fields.next()? {
        if tag != wanted_tag {
            continue;
        }
        let WireValue::Bytes(scope) = value else {
            return Err(wrong_wire("instrumentation scope"));
        };
        scope_text.merge(visit_scope(scope, facts)?);
    }
    scope_text.charge(facts)
}

/// Visits one instrumentation scope and its repeated attributes.
///
/// Returns its retained name and version lengths, which merge across every
/// occurrence of the scope in its enclosing scope group.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
pub(crate) fn visit_scope(
    bytes: &[u8],
    facts: &mut impl WireAccounting,
) -> Result<LastLengths<2>, DecodeError> {
    facts.with_unpooled(|facts| {
        let mut text = LastLengths::<2>::default();
        let mut fields = WireFields::with_group_depth(bytes, facts.value_depth());
        while let Some((tag, value)) = fields.next()? {
            match (tag, value) {
                (3, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
                (1 | 2, value) => text.record(usize::try_from(tag - 1).unwrap_or(0), value)?,
                (4, WireValue::Varint(_)) => {}
                (3 | 4, _) => return Err(wrong_wire("instrumentation scope")),
                _ => {}
            }
        }
        Ok(text)
    })
}

/// Visits one `ScopeSpans` message and its repeated spans.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
fn visit_scope_spans(bytes: &[u8], facts: &mut TraceWireFacts) -> Result<(), DecodeError> {
    let mut scope_text = LastLengths::<2>::default();
    let mut schema_url = LastLengths::<1>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(scope)) => scope_text.merge(visit_scope(scope, facts)?),
            (2, WireValue::Bytes(span)) => {
                facts.output.open(facts.decode_bytes, size_of::<Span>());
                facts.add_decode_bytes(size_of::<Span>())?;
                facts.pool.spans += 1;
                visit_span(span, facts)?;
                facts
                    .output
                    .close_record(facts.decode_bytes, facts.budget.row);
            }
            (3, value) => schema_url.record(0, value)?,
            (1, _) => return Err(wrong_wire("optional OTLP message")),
            (2, _) => return Err(wrong_wire("scope spans")),
            _ => {}
        }
    }
    scope_text.charge(facts)?;
    schema_url.charge(facts)
}

/// Visits one span, including events, links, and attributes.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
fn visit_span(bytes: &[u8], facts: &mut TraceWireFacts) -> Result<(), DecodeError> {
    let mut text = LastLengths::<5>::default();
    let mut status_message = LastLengths::<1>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1..=5, value) => text.record(usize::try_from(tag - 1).unwrap_or(0), value)?,
            (9, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (11, WireValue::Bytes(event)) => {
                facts.output.add(facts.budget.event);
                facts.add_decode_bytes(size_of::<wyrd_tonic::otlp::trace::v1::span::Event>())?;
                facts.pool.events += 1;
                visit_span_event(event, facts)?;
            }
            (13, WireValue::Bytes(link)) => {
                facts.output.add(facts.budget.link);
                facts.add_decode_bytes(size_of::<wyrd_tonic::otlp::trace::v1::span::Link>())?;
                facts.pool.links += 1;
                visit_span_link(link, facts)?;
            }
            (15, WireValue::Bytes(status)) => status_message.merge(visit_status(status, facts)?),
            (15, _) => return Err(wrong_wire("optional OTLP message")),
            (6 | 10 | 12 | 14, WireValue::Varint(_))
            | (7 | 8, WireValue::Fixed64(_))
            | (16, WireValue::Fixed32(_)) => {}
            (6..=16, _) => return Err(wrong_wire("span")),
            _ => {}
        }
    }
    text.charge(facts)?;
    status_message.charge(facts)
}

/// Returns the retained decode bytes contributed by one entity reference.
///
/// Accounts for the final singular `schema_url` and `type` strings plus every
/// repeated `id_keys` and `description_keys` element layout and backing bytes.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid framing, wrong known
/// wire types, excess group depth, or arithmetic overflow.
fn entity_ref_decode_bytes(bytes: &[u8], value_depth: usize) -> Result<usize, DecodeError> {
    let mut text = LastLengths::<2>::default();
    let mut total = 0_usize;
    let mut fields = WireFields::with_group_depth(bytes, value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 2, value) => text.record(usize::try_from(tag - 1).unwrap_or(0), value)?,
            (3 | 4, WireValue::Bytes(value)) => {
                total = total
                    .checked_add(size_of::<String>())
                    .and_then(|bytes| bytes.checked_add(value.len()))
                    .ok_or_else(|| malformed("OTLP protobuf capacity overflow"))?;
            }
            (3 | 4, _) => return Err(wrong_wire("entity reference")),
            _ => {}
        }
    }
    for len in text.0.into_iter().flatten() {
        total = total
            .checked_add(len)
            .ok_or_else(|| malformed("OTLP protobuf capacity overflow"))?;
    }
    Ok(total)
}

/// Visits one span status, returning its retained message length, which
/// merges across every occurrence of the status in its span.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid framing or limits.
fn visit_status(bytes: &[u8], facts: &TraceWireFacts) -> Result<LastLengths<1>, DecodeError> {
    let mut message = LastLengths::<1>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, value) => message.record(0, value)?,
            (3, WireValue::Varint(_)) => {}
            (3, _) => return Err(wrong_wire("span status")),
            _ => {}
        }
    }
    Ok(message)
}

/// Visits one span event and its repeated attributes.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
fn visit_span_event(bytes: &[u8], facts: &mut TraceWireFacts) -> Result<(), DecodeError> {
    let mut name = LastLengths::<1>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, value) => name.record(0, value)?,
            (3, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (1, WireValue::Fixed64(_)) | (4, WireValue::Varint(_)) => {}
            (1 | 3 | 4, _) => return Err(wrong_wire("span event")),
            _ => {}
        }
    }
    name.charge(facts)
}

/// Visits one span link and its identifier, trace-state, and attributes.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
fn visit_span_link(bytes: &[u8], facts: &mut TraceWireFacts) -> Result<(), DecodeError> {
    let mut text = LastLengths::<3>::default();
    let mut fields = WireFields::with_group_depth(bytes, facts.budget.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1..=3, value) => text.record(usize::try_from(tag - 1).unwrap_or(0), value)?,
            (4, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (5, WireValue::Varint(_)) | (6, WireValue::Fixed32(_)) => {}
            (4..=6, _) => return Err(wrong_wire("span link")),
            _ => {}
        }
    }
    text.charge(facts)
}

/// Visits one key/value attribute and its optional recursive value.
///
/// The entry is walked once. Its value, almost always one occurrence carrying
/// one oneof field, is visited directly; anything protobuf must merge takes
/// the general [`visit_merged_any_value`] path, so both charge the same bytes.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields or limits.
pub(crate) fn visit_attribute(
    bytes: &[u8],
    value_depth: usize,
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    facts.add_attribute()?;
    let mut key = LastLengths::<1>::default();
    let mut value_body = None;
    let mut value_count = 0_usize;
    let mut fields = WireFields::with_group_depth(bytes, facts.value_depth());
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, value) => key.record(0, value)?,
            (2, WireValue::Bytes(body)) => {
                value_body = Some(body);
                value_count = value_count.saturating_add(1);
            }
            (2, _) => return Err(wrong_wire("optional any value")),
            _ => {}
        }
    }
    key.charge(facts)?;
    if let (1, Some(body)) = (value_count, value_body) {
        return visit_any_value(body, value_depth + 1, facts);
    }
    visit_merged_any_value(
        AnyValueBodies::Repeated {
            parent: bytes,
            tag: 2,
        },
        value_depth + 1,
        facts,
    )
}

/// Visits one recursive OTLP `AnyValue` body without constructing it.
///
/// A body carrying exactly one oneof field, the shape every exporter writes,
/// is charged from that field alone; a body protobuf must merge goes through
/// [`visit_merged_any_value`].
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields, excess
/// depth, or configured capacity excess.
fn visit_any_value(
    bytes: &[u8],
    depth: usize,
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    if depth > facts.value_depth() {
        return Err(malformed("OTLP value nesting depth exceeded"));
    }
    let mut only = None;
    let mut oneofs = 0_usize;
    let mut fields = WireFields::with_group_depth(bytes, facts.value_depth());
    while let Some((tag, value)) = fields.next()? {
        if (1..=7).contains(&tag) {
            only = Some((tag, value));
            oneofs = oneofs.saturating_add(1);
        }
    }
    let Some((tag, value)) = only.filter(|_| oneofs == 1) else {
        return visit_merged_any_value(AnyValueBodies::Single(bytes), depth, facts);
    };
    validate_any_value_wire(tag, value)?;
    visit_selected_value(tag, value, depth, facts)
}

/// Charges the retained oneof field of one `AnyValue`.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields, excess
/// depth, or configured capacity excess.
fn visit_selected_value(
    tag: u32,
    value: WireValue<'_>,
    depth: usize,
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    match (tag, value) {
        (1 | 7, WireValue::Bytes(value)) => facts.add_decode_bytes(value.len()),
        (2 | 3, WireValue::Varint(_)) | (4, WireValue::Fixed64(_)) => Ok(()),
        (5, WireValue::Bytes(array)) => {
            let mut values = WireFields::with_group_depth(array, facts.value_depth());
            while let Some((value_tag, value)) = values.next()? {
                if let (1, WireValue::Bytes(value)) = (value_tag, value) {
                    facts.add_array_value()?;
                    visit_any_value(value, depth + 1, facts)?;
                } else if value_tag == 1 {
                    return Err(wrong_wire("OTLP value array"));
                }
            }
            Ok(())
        }
        (6, WireValue::Bytes(list)) => {
            let mut values = WireFields::with_group_depth(list, facts.value_depth());
            while let Some((value_tag, value)) = values.next()? {
                if let (1, WireValue::Bytes(value)) = (value_tag, value) {
                    visit_attribute(value, depth, facts)?;
                } else if value_tag == 1 {
                    return Err(wrong_wire("OTLP key/value list"));
                }
            }
            Ok(())
        }
        _ => Err(wrong_wire("OTLP any value")),
    }
}

/// Visits every retained field in the selected final oneof run of merged
/// `AnyValue` bodies.
///
/// # Errors
///
/// Returns a malformed-request error for framing, depth, or ordinal overflow,
/// or propagates any error returned by `visitor`.
fn try_for_each_retained_oneof(
    bodies: AnyValueBodies<'_>,
    selection: AnyValueSelection,
    group_depth_limit: usize,
    mut visitor: impl FnMut(u32, WireValue<'_>) -> Result<(), DecodeError>,
) -> Result<(), DecodeError> {
    let mut ordinal = 0_usize;
    bodies.try_for_each(|body| {
        let mut fields = WireFields::with_group_depth(body, group_depth_limit);
        while let Some((tag, value)) = fields.next()? {
            if !(1..=7).contains(&tag) {
                continue;
            }
            ordinal = ordinal
                .checked_add(1)
                .ok_or_else(|| malformed("OTLP oneof occurrence overflow"))?;
            if ordinal < selection.run_start || tag != selection.tag {
                continue;
            }
            visitor(tag, value)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Visits only the retained final oneof run across merged `AnyValue` bodies.
///
/// # Errors
///
/// Returns a stable malformed-request error for invalid nested fields, excess
/// depth, or configured capacity excess.
pub(crate) fn visit_merged_any_value(
    bodies: AnyValueBodies<'_>,
    depth: usize,
    facts: &mut impl WireAccounting,
) -> Result<(), DecodeError> {
    if depth > facts.value_depth() {
        return Err(malformed("OTLP value nesting depth exceeded"));
    }
    let selection = select_any_value_bodies(bodies)?;
    try_for_each_retained_oneof(bodies, selection, facts.value_depth(), |tag, value| {
        visit_selected_value(tag, value, depth, facts)
    })
}

/// Constructs one trace export using capacities derived from the preflighted wire.
///
/// Every repeated field is counted before its owning generated message is
/// created. Strings and byte fields copy into exact-capacity backing storage,
/// so the second pass cannot grow a generated collection after admission.
///
/// # Errors
///
/// Returns the stable malformed-request error when a known field has the wrong
/// wire type, text is not UTF-8, framing is invalid, or a count overflows.
pub(crate) fn decode_trace_protobuf(
    bytes: &[u8],
) -> Result<ExportTraceServiceRequest, DecodeError> {
    let resource_count = repeated_message_count(bytes, 1)?;
    let mut resource_spans = Vec::with_capacity(resource_count);
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(value)) => resource_spans.push(decode_resource_spans(value)?),
            (1, _) => return Err(wrong_wire("trace resource spans")),
            _ => {}
        }
    }
    Ok(ExportTraceServiceRequest { resource_spans })
}

/// One message's first decode pass: for each field tag below `N`, how often
/// it occurs as a length-delimited value and its last such body.
///
/// Decoding a message takes this pass and then one pass over its fields that
/// validates every known field's wire type, sets scalars, and pushes repeated
/// children into vectors sized from [`Self::count`]. A singular string or
/// message keeps protobuf's last-wins rule through [`Self::last`], and a
/// singular message occurring once decodes from its one body; one repeated
/// across occurrences merges through its multi-pass fallback.
pub(crate) struct Scanned<'a, const N: usize> {
    /// The scanned message bytes.
    bytes: &'a [u8],
    /// Length-delimited occurrences per tag.
    counts: [usize; N],
    /// Final length-delimited body per tag.
    last: [Option<&'a [u8]>; N],
}

impl<'a, const N: usize> Scanned<'a, N> {
    /// Scans `bytes` once.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error for invalid framing or count
    /// overflow.
    pub(crate) fn of(bytes: &'a [u8]) -> Result<Self, DecodeError> {
        let mut scanned = Self {
            bytes,
            counts: [0; N],
            last: [None; N],
        };
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next()? {
            let (Some(index), WireValue::Bytes(body)) =
                (usize::try_from(tag).ok().filter(|index| *index < N), value)
            else {
                continue;
            };
            scanned.counts[index] = scanned.counts[index]
                .checked_add(1)
                .ok_or_else(|| malformed("OTLP repeated-field count overflow"))?;
            scanned.last[index] = Some(body);
        }
        Ok(scanned)
    }

    /// Length-delimited occurrences of `tag`.
    pub(crate) fn count(&self, tag: usize) -> usize {
        self.counts[tag]
    }

    /// The final length-delimited body of `tag`.
    pub(crate) fn last(&self, tag: usize) -> Option<&'a [u8]> {
        self.last[tag]
    }

    /// The final `tag` text, or empty when absent.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error when it is not UTF-8.
    pub(crate) fn string(&self, tag: usize) -> Result<String, DecodeError> {
        Ok(self
            .last(tag)
            .map(fixed_string)
            .transpose()?
            .unwrap_or_default())
    }

    /// The final `tag` bytes, or empty when absent.
    pub(crate) fn owned_bytes(&self, tag: usize) -> Vec<u8> {
        self.last(tag).map_or_else(Vec::new, fixed_bytes)
    }

    /// The singular message `tag`: absent, decoded by `single` from its one
    /// body, or merged across every occurrence by `merged`.
    ///
    /// # Errors
    ///
    /// Returns the decoder's malformed-request error.
    pub(crate) fn singular<T>(
        &self,
        tag: u32,
        single: impl FnOnce(&'a [u8]) -> Result<T, DecodeError>,
        merged: impl FnOnce(&'a [u8], u32) -> Result<Option<T>, DecodeError>,
    ) -> Result<Option<T>, DecodeError> {
        let index = usize::try_from(tag).unwrap_or(usize::MAX);
        match (self.counts[index], self.last[index]) {
            (0, _) => Ok(None),
            (1, Some(body)) => single(body).map(Some),
            _ => merged(self.bytes, tag),
        }
    }
}

/// Counts repeated length-delimited messages without retaining descriptors.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, a wrong known wire
/// type, or cardinality overflow.
pub(crate) fn repeated_message_count(bytes: &[u8], wanted_tag: u32) -> Result<usize, DecodeError> {
    let mut count = 0_usize;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == wanted_tag {
            if !matches!(value, WireValue::Bytes(_)) {
                return Err(wrong_wire("repeated OTLP message"));
            }
            count = count
                .checked_add(1)
                .ok_or_else(|| malformed("OTLP repeated-field count overflow"))?;
        }
    }
    Ok(count)
}

/// Returns the final retained bytes occurrence for one singular field.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or a wrong known wire
/// type.
pub(crate) fn last_bytes_field(
    bytes: &[u8],
    wanted_tag: u32,
) -> Result<Option<&[u8]>, DecodeError> {
    let mut retained = None;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == wanted_tag {
            let WireValue::Bytes(value) = value else {
                return Err(wrong_wire("singular bytes field"));
            };
            retained = Some(value);
        }
    }
    Ok(retained)
}

/// Returns the final retained child bytes across merged parent messages.
///
/// # Errors
///
/// Returns a malformed-request error for invalid parent/child framing or wire
/// types.
pub(crate) fn last_bytes_across_messages(
    bytes: &[u8],
    parent_tag: u32,
    child_tag: u32,
) -> Result<Option<&[u8]>, DecodeError> {
    let mut retained = None;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == parent_tag {
            let WireValue::Bytes(body) = value else {
                return Err(wrong_wire("optional OTLP message"));
            };
            if let Some(value) = last_bytes_field(body, child_tag)? {
                retained = Some(value);
            }
        }
    }
    Ok(retained)
}

/// Counts inner repeated messages across every occurrence of one parent field.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, a wrong parent wire
/// type, or count overflow.
fn repeated_count_across_messages(
    bytes: &[u8],
    parent_tag: u32,
    child_tag: u32,
) -> Result<(usize, usize), DecodeError> {
    let mut occurrences = 0_usize;
    let mut children = 0_usize;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == parent_tag {
            let WireValue::Bytes(value) = value else {
                return Err(wrong_wire("optional OTLP message"));
            };
            occurrences = occurrences
                .checked_add(1)
                .ok_or_else(|| malformed("OTLP message occurrence overflow"))?;
            children = children
                .checked_add(repeated_message_count(value, child_tag)?)
                .ok_or_else(|| malformed("OTLP repeated-field count overflow"))?;
        }
    }
    Ok((occurrences, children))
}

/// Copies UTF-8 bytes into a string whose capacity is exactly the wire length.
///
/// # Errors
///
/// Returns a malformed-request error when the bytes are not valid UTF-8.
pub(crate) fn fixed_string(bytes: &[u8]) -> Result<String, DecodeError> {
    let text = std::str::from_utf8(bytes).map_err(|_| malformed("invalid protobuf string"))?;
    let mut value = String::with_capacity(bytes.len());
    value.push_str(text);
    Ok(value)
}

/// Copies bytes into a vector whose capacity is exactly the wire length.
pub(crate) fn fixed_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut value = Vec::with_capacity(bytes.len());
    value.extend_from_slice(bytes);
    value
}

/// Applies protobuf's low-32-bit unsigned varint conversion without a cast.
pub(crate) fn protobuf_u32(value: u64) -> u32 {
    let bytes = value.to_le_bytes();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Applies protobuf's low-32-bit signed varint conversion without a cast.
pub(crate) fn protobuf_i32(value: u64) -> i32 {
    let bytes = value.to_le_bytes();
    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Reinterprets one protobuf signed varint's complete two's-complement bits.
pub(crate) fn protobuf_i64(value: u64) -> i64 {
    i64::from_le_bytes(value.to_le_bytes())
}

/// Constructs one resource group and all of its scope groups.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or known wire types.
fn decode_resource_spans(bytes: &[u8]) -> Result<ResourceSpans, DecodeError> {
    let scanned = Scanned::<4>::of(bytes)?;
    let resource = scanned.singular(1, decode_resource, decode_merged_resource)?;
    let mut scope_spans = Vec::with_capacity(scanned.count(2));
    let schema_url = scanned.string(3)?;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Bytes(value)) => scope_spans.push(decode_scope_spans(value)?),
            (1 | 3, WireValue::Bytes(_)) => {}
            (1..=3, _) => return Err(wrong_wire("resource spans")),
            _ => {}
        }
    }
    Ok(ResourceSpans {
        resource,
        scope_spans,
        schema_url,
    })
}

/// Constructs one resource from its single encoded occurrence.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or known wire types.
pub(crate) fn decode_resource(bytes: &[u8]) -> Result<Resource, DecodeError> {
    let scanned = Scanned::<4>::of(bytes)?;
    let mut resource = Resource {
        attributes: Vec::with_capacity(scanned.count(1)),
        entity_refs: Vec::with_capacity(scanned.count(3)),
        ..Resource::default()
    };
    merge_resource(bytes, &mut resource)?;
    Ok(resource)
}

/// Merges every occurrence of one singular resource message into one value.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or known wire types.
pub(crate) fn decode_merged_resource(
    bytes: &[u8],
    wanted_tag: u32,
) -> Result<Option<Resource>, DecodeError> {
    let (occurrences, attribute_count) = repeated_count_across_messages(bytes, wanted_tag, 1)?;
    if occurrences == 0 {
        return Ok(None);
    }
    let (_, entity_count) = repeated_count_across_messages(bytes, wanted_tag, 3)?;
    let mut resource = Resource {
        attributes: Vec::with_capacity(attribute_count),
        entity_refs: Vec::with_capacity(entity_count),
        ..Resource::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == wanted_tag {
            let WireValue::Bytes(value) = value else {
                return Err(wrong_wire("resource"));
            };
            merge_resource(value, &mut resource)?;
        }
    }
    Ok(Some(resource))
}

/// Merges one encoded resource occurrence into its fixed-capacity destination.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or known wire types.
fn merge_resource(bytes: &[u8], resource: &mut Resource) -> Result<(), DecodeError> {
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(value)) => resource.attributes.push(decode_key_value(value)?),
            (2, WireValue::Varint(value)) => {
                resource.dropped_attributes_count = protobuf_u32(value);
            }
            (3, WireValue::Bytes(value)) => resource.entity_refs.push(decode_entity_ref(value)?),
            (1..=3, _) => return Err(wrong_wire("resource")),
            _ => {}
        }
    }
    Ok(())
}

/// Constructs one entity reference, including its repeated identifying keys.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_entity_ref(bytes: &[u8]) -> Result<EntityRef, DecodeError> {
    let scanned = Scanned::<5>::of(bytes)?;
    let schema_url = scanned.string(1)?;
    let r#type = scanned.string(2)?;
    let mut id_keys = Vec::with_capacity(scanned.count(3));
    let mut description_keys = Vec::with_capacity(scanned.count(4));
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 2, WireValue::Bytes(_)) => {}
            (3, WireValue::Bytes(value)) => id_keys.push(fixed_string(value)?),
            (4, WireValue::Bytes(value)) => description_keys.push(fixed_string(value)?),
            (1..=4, _) => return Err(wrong_wire("entity reference")),
            _ => {}
        }
    }
    Ok(EntityRef {
        schema_url,
        r#type,
        id_keys,
        description_keys,
    })
}

/// Constructs one scope group and its exact-capacity span vector.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or known wire types.
fn decode_scope_spans(bytes: &[u8]) -> Result<ScopeSpans, DecodeError> {
    let scanned = Scanned::<4>::of(bytes)?;
    let scope = scanned.singular(1, decode_scope, decode_merged_scope)?;
    let mut spans = Vec::with_capacity(scanned.count(2));
    let schema_url = scanned.string(3)?;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Bytes(value)) => spans.push(decode_span(value)?),
            (1 | 3, WireValue::Bytes(_)) => {}
            (1..=3, _) => return Err(wrong_wire("scope spans")),
            _ => {}
        }
    }
    Ok(ScopeSpans {
        scope,
        spans,
        schema_url,
    })
}

/// Constructs one instrumentation scope from its single encoded occurrence.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
pub(crate) fn decode_scope(bytes: &[u8]) -> Result<InstrumentationScope, DecodeError> {
    let scanned = Scanned::<5>::of(bytes)?;
    let mut scope = InstrumentationScope {
        name: scanned.string(1)?,
        version: scanned.string(2)?,
        attributes: Vec::with_capacity(scanned.count(3)),
        ..InstrumentationScope::default()
    };
    merge_scope(bytes, &mut scope)?;
    Ok(scope)
}

/// Merges every occurrence of one singular instrumentation scope.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
pub(crate) fn decode_merged_scope(
    bytes: &[u8],
    wanted_tag: u32,
) -> Result<Option<InstrumentationScope>, DecodeError> {
    let (occurrences, attribute_count) = repeated_count_across_messages(bytes, wanted_tag, 3)?;
    if occurrences == 0 {
        return Ok(None);
    }
    let mut scope = InstrumentationScope {
        name: last_bytes_across_messages(bytes, wanted_tag, 1)?
            .map(fixed_string)
            .transpose()?
            .unwrap_or_default(),
        version: last_bytes_across_messages(bytes, wanted_tag, 2)?
            .map(fixed_string)
            .transpose()?
            .unwrap_or_default(),
        attributes: Vec::with_capacity(attribute_count),
        ..InstrumentationScope::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == wanted_tag {
            let WireValue::Bytes(value) = value else {
                return Err(wrong_wire("instrumentation scope"));
            };
            merge_scope(value, &mut scope)?;
        }
    }
    Ok(Some(scope))
}

/// Merges one encoded scope occurrence into its fixed-capacity destination.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn merge_scope(bytes: &[u8], scope: &mut InstrumentationScope) -> Result<(), DecodeError> {
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 2, WireValue::Bytes(_)) => {}
            (3, WireValue::Bytes(value)) => scope.attributes.push(decode_key_value(value)?),
            (4, WireValue::Varint(value)) => {
                scope.dropped_attributes_count = protobuf_u32(value);
            }
            (1..=4, _) => return Err(wrong_wire("instrumentation scope")),
            _ => {}
        }
    }
    Ok(())
}

/// Constructs one span including events, links, status, and attributes.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_span(bytes: &[u8]) -> Result<Span, DecodeError> {
    let scanned = Scanned::<17>::of(bytes)?;
    let mut span = Span {
        trace_id: scanned.owned_bytes(1),
        span_id: scanned.owned_bytes(2),
        trace_state: scanned.string(3)?,
        parent_span_id: scanned.owned_bytes(4),
        name: scanned.string(5)?,
        attributes: Vec::with_capacity(scanned.count(9)),
        events: Vec::with_capacity(scanned.count(11)),
        links: Vec::with_capacity(scanned.count(13)),
        status: scanned.singular(15, decode_status, decode_merged_status)?,
        ..Span::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (6, WireValue::Varint(value)) => span.kind = protobuf_i32(value),
            (7, WireValue::Fixed64(value)) => span.start_time_unix_nano = value,
            (8, WireValue::Fixed64(value)) => span.end_time_unix_nano = value,
            (9, WireValue::Bytes(value)) => span.attributes.push(decode_key_value(value)?),
            (10, WireValue::Varint(value)) => {
                span.dropped_attributes_count = protobuf_u32(value);
            }
            (11, WireValue::Bytes(value)) => span.events.push(decode_event(value)?),
            (12, WireValue::Varint(value)) => span.dropped_events_count = protobuf_u32(value),
            (13, WireValue::Bytes(value)) => span.links.push(decode_link(value)?),
            (14, WireValue::Varint(value)) => span.dropped_links_count = protobuf_u32(value),
            (1..=5 | 15, WireValue::Bytes(_)) => {}
            (16, WireValue::Fixed32(value)) => span.flags = value,
            (1..=16, _) => return Err(wrong_wire("span")),
            _ => {}
        }
    }
    Ok(span)
}

/// Constructs one span event.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_event(bytes: &[u8]) -> Result<span::Event, DecodeError> {
    let scanned = Scanned::<5>::of(bytes)?;
    let mut event = span::Event {
        name: scanned.string(2)?,
        attributes: Vec::with_capacity(scanned.count(3)),
        ..span::Event::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Fixed64(value)) => event.time_unix_nano = value,
            (2, WireValue::Bytes(_)) => {}
            (3, WireValue::Bytes(value)) => event.attributes.push(decode_key_value(value)?),
            (4, WireValue::Varint(value)) => {
                event.dropped_attributes_count = protobuf_u32(value);
            }
            (1..=4, _) => return Err(wrong_wire("span event")),
            _ => {}
        }
    }
    Ok(event)
}

/// Constructs one span link.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_link(bytes: &[u8]) -> Result<span::Link, DecodeError> {
    let scanned = Scanned::<7>::of(bytes)?;
    let mut link = span::Link {
        trace_id: scanned.owned_bytes(1),
        span_id: scanned.owned_bytes(2),
        trace_state: scanned.string(3)?,
        attributes: Vec::with_capacity(scanned.count(4)),
        ..span::Link::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1..=3, WireValue::Bytes(_)) => {}
            (4, WireValue::Bytes(value)) => link.attributes.push(decode_key_value(value)?),
            (5, WireValue::Varint(value)) => {
                link.dropped_attributes_count = protobuf_u32(value);
            }
            (6, WireValue::Fixed32(value)) => link.flags = value,
            (1..=6, _) => return Err(wrong_wire("span link")),
            _ => {}
        }
    }
    Ok(link)
}

/// Constructs one span status.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_merged_status(bytes: &[u8], wanted_tag: u32) -> Result<Option<Status>, DecodeError> {
    let (occurrences, _) = repeated_count_across_messages(bytes, wanted_tag, u32::MAX)?;
    if occurrences == 0 {
        return Ok(None);
    }
    let mut status = Status {
        message: last_bytes_across_messages(bytes, wanted_tag, 2)?
            .map(fixed_string)
            .transpose()?
            .unwrap_or_default(),
        ..Status::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag == wanted_tag {
            let WireValue::Bytes(value) = value else {
                return Err(wrong_wire("span status"));
            };
            merge_status(value, &mut status)?;
        }
    }
    Ok(Some(status))
}

/// Constructs one span status from its single encoded occurrence.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_status(bytes: &[u8]) -> Result<Status, DecodeError> {
    let mut status = Status {
        message: Scanned::<3>::of(bytes)?.string(2)?,
        ..Status::default()
    };
    merge_status(bytes, &mut status)?;
    Ok(status)
}

/// Merges one encoded span status into its destination.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn merge_status(bytes: &[u8], status: &mut Status) -> Result<(), DecodeError> {
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Bytes(_)) => {}
            (3, WireValue::Varint(value)) => status.code = protobuf_i32(value),
            (2 | 3, _) => return Err(wrong_wire("span status")),
            _ => {}
        }
    }
    Ok(())
}

/// Constructs one key/value entry and its recursive optional value.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
///
/// The entry is walked once; a wrongly typed key or value is still refused
/// only after the value and key decode, the order a rescan reports them in.
pub(crate) fn decode_key_value(bytes: &[u8]) -> Result<KeyValue, DecodeError> {
    let (mut key, mut value_body, mut values, mut wrong_wire_type) = (None, None, 0_usize, false);
    let mut fields = WireFields::new(bytes);
    while let Some((tag, wire_value)) = fields.next()? {
        match (tag, wire_value) {
            (1, WireValue::Bytes(body)) => key = Some(body),
            (2, WireValue::Bytes(body)) => {
                value_body = Some(body);
                values = values.saturating_add(1);
            }
            (1 | 2, _) => wrong_wire_type = true,
            _ => {}
        }
    }
    let value = match (values, value_body) {
        (0, _) => None,
        (1, Some(body)) => Some(decode_any_value(body)?),
        _ => decode_merged_any_value(bytes, 2)?,
    };
    let key = key.map(fixed_string).transpose()?.unwrap_or_default();
    if wrong_wire_type {
        return Err(wrong_wire("key/value"));
    }
    Ok(KeyValue { key, value })
}

/// Borrowed encoded bodies that merge into one singular `AnyValue` message.
#[derive(Clone, Copy)]
pub(crate) enum AnyValueBodies<'a> {
    /// One ordinary array element body.
    Single(&'a [u8]),
    /// Repeated singular-message occurrences inside a parent message.
    Repeated {
        /// Parent message containing the occurrences.
        parent: &'a [u8],
        /// Singular message field tag to merge.
        tag: u32,
    },
}

impl AnyValueBodies<'_> {
    /// Visits every encoded body in protobuf merge order without collecting it.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error for parent framing or a wrong outer
    /// wire type, or propagates an error returned by `visitor`.
    pub(crate) fn try_for_each(
        self,
        mut visitor: impl FnMut(&[u8]) -> Result<(), DecodeError>,
    ) -> Result<usize, DecodeError> {
        match self {
            Self::Single(body) => {
                visitor(body)?;
                Ok(1)
            }
            Self::Repeated { parent, tag } => {
                let mut count = 0_usize;
                let mut fields = WireFields::new(parent);
                while let Some((field_tag, value)) = fields.next()? {
                    if field_tag == tag {
                        let WireValue::Bytes(body) = value else {
                            return Err(wrong_wire("optional any value"));
                        };
                        count = count
                            .checked_add(1)
                            .ok_or_else(|| malformed("OTLP message occurrence overflow"))?;
                        visitor(body)?;
                    }
                }
                Ok(count)
            }
        }
    }
}

/// Final oneof run selected across merged `AnyValue` message occurrences.
#[derive(Clone, Copy, Default)]
pub(crate) struct AnyValueSelection {
    /// Selected oneof field tag, or zero for an empty value.
    pub(crate) tag: u32,
    /// Ordinal of the first field in the final same-variant merge run.
    pub(crate) run_start: usize,
    /// Repeated nested elements contributed by that final message run.
    pub(crate) nested_count: usize,
}

/// Constructs one recursive OTLP value with fixed nested collection capacity.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
///
/// A body carrying exactly one oneof field, the shape every exporter writes,
/// is built from that field without a separate selection pass; any body
/// protobuf must merge takes [`decode_any_value_bodies`].
pub(crate) fn decode_any_value(bytes: &[u8]) -> Result<AnyValue, DecodeError> {
    let mut only = None;
    let mut oneofs = 0_usize;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if (1..=7).contains(&tag) {
            only = Some((tag, value));
            oneofs = oneofs.saturating_add(1);
        }
    }
    let Some((tag, value)) = only.filter(|_| oneofs == 1) else {
        return decode_any_value_bodies(AnyValueBodies::Single(bytes));
    };
    validate_any_value_wire(tag, value)?;
    let value = match (tag, value) {
        (1, WireValue::Bytes(bytes)) => any_value::Value::StringValue(fixed_string(bytes)?),
        (2, WireValue::Varint(value)) => any_value::Value::BoolValue(value != 0),
        (3, WireValue::Varint(value)) => any_value::Value::IntValue(protobuf_i64(value)),
        (4, WireValue::Fixed64(value)) => any_value::Value::DoubleValue(f64::from_bits(value)),
        (5, WireValue::Bytes(bytes)) => {
            let mut array = ArrayValue {
                values: Vec::with_capacity(repeated_message_count(bytes, 1)?),
            };
            merge_array_value(bytes, &mut array)?;
            any_value::Value::ArrayValue(array)
        }
        (6, WireValue::Bytes(bytes)) => {
            let mut list = KeyValueList {
                values: Vec::with_capacity(repeated_message_count(bytes, 1)?),
            };
            merge_key_value_list(bytes, &mut list)?;
            any_value::Value::KvlistValue(list)
        }
        (7, WireValue::Bytes(bytes)) => any_value::Value::BytesValue(fixed_bytes(bytes)),
        _ => return Err(wrong_wire("OTLP any value")),
    };
    Ok(AnyValue { value: Some(value) })
}

/// Merges every occurrence of a singular `AnyValue` field.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
pub(crate) fn decode_merged_any_value(
    bytes: &[u8],
    wanted_tag: u32,
) -> Result<Option<AnyValue>, DecodeError> {
    let bodies = AnyValueBodies::Repeated {
        parent: bytes,
        tag: wanted_tag,
    };
    let present = bodies.try_for_each(|_| Ok(()))?;
    if present == 0 {
        return Ok(None);
    }
    decode_any_value_bodies(bodies).map(Some)
}

/// Selects the final protobuf oneof run and its exact nested element count.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, wire types, or
/// cardinality overflow.
fn select_any_value_bodies(bodies: AnyValueBodies<'_>) -> Result<AnyValueSelection, DecodeError> {
    let mut selection = AnyValueSelection::default();
    let mut ordinal = 0_usize;
    bodies.try_for_each(|body| {
        let mut fields = WireFields::new(body);
        while let Some((tag, value)) = fields.next()? {
            if !(1..=7).contains(&tag) {
                continue;
            }
            validate_any_value_wire(tag, value)?;
            ordinal = ordinal
                .checked_add(1)
                .ok_or_else(|| malformed("OTLP oneof occurrence overflow"))?;
            if selection.tag != tag || !matches!(tag, 5 | 6) {
                selection = AnyValueSelection {
                    tag,
                    run_start: ordinal,
                    nested_count: 0,
                };
            }
            if let WireValue::Bytes(nested) = value
                && matches!(tag, 5 | 6)
            {
                selection.nested_count = selection
                    .nested_count
                    .checked_add(repeated_message_count(nested, 1)?)
                    .ok_or_else(|| malformed("OTLP nested value count overflow"))?;
            }
        }
        Ok(())
    })?;
    Ok(selection)
}

/// Decodes a protobuf-ordered sequence of merged `AnyValue` bodies.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, wire types,
/// or nested capacity overflow.
fn decode_any_value_bodies(bodies: AnyValueBodies<'_>) -> Result<AnyValue, DecodeError> {
    let selection = select_any_value_bodies(bodies)?;

    let mut value = match selection.tag {
        5 => Some(any_value::Value::ArrayValue(ArrayValue {
            values: Vec::with_capacity(selection.nested_count),
        })),
        6 => Some(any_value::Value::KvlistValue(KeyValueList {
            values: Vec::with_capacity(selection.nested_count),
        })),
        _ => None,
    };
    try_for_each_retained_oneof(
        bodies,
        selection,
        MAX_WIRE_GROUP_DEPTH,
        |tag, wire_value| {
            value = match (tag, wire_value, value.take()) {
                (1, WireValue::Bytes(bytes), _) => {
                    Some(any_value::Value::StringValue(fixed_string(bytes)?))
                }
                (2, WireValue::Varint(value), _) => Some(any_value::Value::BoolValue(value != 0)),
                (3, WireValue::Varint(value), _) => {
                    Some(any_value::Value::IntValue(protobuf_i64(value)))
                }
                (4, WireValue::Fixed64(value), _) => {
                    Some(any_value::Value::DoubleValue(f64::from_bits(value)))
                }
                (5, WireValue::Bytes(bytes), Some(any_value::Value::ArrayValue(mut array))) => {
                    merge_array_value(bytes, &mut array)?;
                    Some(any_value::Value::ArrayValue(array))
                }
                (6, WireValue::Bytes(bytes), Some(any_value::Value::KvlistValue(mut list))) => {
                    merge_key_value_list(bytes, &mut list)?;
                    Some(any_value::Value::KvlistValue(list))
                }
                (7, WireValue::Bytes(bytes), _) => {
                    Some(any_value::Value::BytesValue(fixed_bytes(bytes)))
                }
                _ => return Err(wrong_wire("OTLP any value")),
            };
            Ok(())
        },
    )?;
    Ok(AnyValue { value })
}

/// Validates the generated wire type for one `AnyValue` oneof field.
///
/// # Errors
///
/// Returns a malformed-request error when `value` has the wrong wire type.
pub(crate) fn validate_any_value_wire(tag: u32, value: WireValue<'_>) -> Result<(), DecodeError> {
    if matches!(
        (tag, value),
        (1 | 5 | 6 | 7, WireValue::Bytes(_))
            | (2 | 3, WireValue::Varint(_))
            | (4, WireValue::Fixed64(_))
    ) {
        Ok(())
    } else {
        Err(wrong_wire("OTLP any value"))
    }
}

/// Merges one encoded array occurrence into a fixed-capacity destination.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn merge_array_value(bytes: &[u8], value: &mut ArrayValue) -> Result<(), DecodeError> {
    let mut fields = WireFields::new(bytes);
    while let Some((tag, wire_value)) = fields.next()? {
        match (tag, wire_value) {
            (1, WireValue::Bytes(item)) => value.values.push(decode_any_value(item)?),
            (1, _) => return Err(wrong_wire("OTLP value array")),
            _ => {}
        }
    }
    Ok(())
}

/// Merges one encoded key/value-list occurrence into a fixed destination.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn merge_key_value_list(bytes: &[u8], value: &mut KeyValueList) -> Result<(), DecodeError> {
    let mut fields = WireFields::new(bytes);
    while let Some((tag, wire_value)) = fields.next()? {
        match (tag, wire_value) {
            (1, WireValue::Bytes(item)) => value.values.push(decode_key_value(item)?),
            (1, _) => return Err(wrong_wire("OTLP key/value list")),
            _ => {}
        }
    }
    Ok(())
}

/// Borrows one preflighted trace export straight from its protobuf wire.
///
/// Text and bytes borrow `bytes`; attributes land in the input's pool. The
/// export is walked once, plus one pass per span for its events and links.
/// Returns `None` when [`decode_trace_protobuf`] must decide instead: for any
/// framing, wire-type, or UTF-8 refusal, and for any encoding protobuf merges,
/// which is a singular message (resource, scope, status, attribute value)
/// occurring twice or an `AnyValue` carrying two oneof fields. Repeated
/// scalars and strings keep protobuf's last-wins rule here.
///
/// `counts` sizes every view and pool exactly, so the input never outgrows
/// the generated request [`OtlpDecodePlan::reservation_bytes`] admitted.
pub(crate) fn decode_trace_input(bytes: &[u8], counts: TracePoolCounts) -> Option<TraceInput<'_>> {
    let mut decoder = TraceInputDecoder {
        pool: PoolDecoder::new(bytes, counts.entries, counts.values),
        input: TraceInput {
            resources: Vec::with_capacity(counts.resources),
            scopes: Vec::with_capacity(counts.scopes),
            spans: Vec::with_capacity(counts.spans),
            events: Vec::with_capacity(counts.events),
            links: Vec::with_capacity(counts.links),
            pool: AttributePool::default(),
        },
    };
    decoder.request(bytes)?;
    decoder.input.pool = decoder.pool.finish()?;
    Some(decoder.input)
}

/// One trace protobuf export, borrowed from its wire whenever
/// [`decode_trace_input`] can.
#[derive(Debug)]
pub enum DecodedTrace<'a> {
    /// Borrowed straight from the wire.
    Borrowed(TraceInput<'a>),
    /// Built by [`decode_trace_protobuf`] for an encoding protobuf merges.
    Generated(Box<ExportTraceServiceRequest>),
}

/// Decodes one preflighted trace export, borrowing it when possible.
///
/// # Errors
///
/// Returns the stable malformed-request error [`decode_trace_protobuf`]
/// returns for a refused export.
pub fn decode_trace(
    bytes: &[u8],
    counts: TracePoolCounts,
) -> Result<DecodedTrace<'_>, DecodeError> {
    match decode_trace_input(bytes, counts) {
        Some(input) => Ok(DecodedTrace::Borrowed(input)),
        None => {
            decode_trace_protobuf(bytes).map(|request| DecodedTrace::Generated(Box::new(request)))
        }
    }
}

/// Fills one [`TraceInput`] from protobuf wire; see [`decode_trace_input`].
#[derive(Debug)]
struct TraceInputDecoder<'a> {
    /// The export's attributes, pooled as they are reached.
    pool: PoolDecoder<'a>,
    /// The input being filled; its pool is moved in when the walk ends.
    input: TraceInput<'a>,
}

impl<'a> TraceInputDecoder<'a> {
    /// Walks the export's resource groups.
    fn request(&mut self, bytes: &'a [u8]) -> Option<()> {
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (1, WireValue::Bytes(group)) => self.resource_spans(group)?,
                (1, _) => return None,
                _ => {}
            }
        }
        Some(())
    }

    /// Walks one resource group and its scope groups.
    fn resource_spans(&mut self, bytes: &'a [u8]) -> Option<()> {
        let first_scope = self.input.scopes.len();
        let (mut resource, mut resources, mut schema_url) = (None, 0_usize, "");
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (1, WireValue::Bytes(body)) => (resource, resources) = (Some(body), resources + 1),
                (2, WireValue::Bytes(body)) => self.scope_spans(body)?,
                (3, WireValue::Bytes(body)) => schema_url = text(body)?,
                (1..=3, _) => return None,
                _ => {}
            }
        }
        if resources > 1 {
            return None;
        }
        self.input.resources.push(ResourceInput {
            resource: match resource {
                Some(body) => Some(Cow::Owned(decode_resource(body).ok()?)),
                None => None,
            },
            schema_url,
            scopes: first_scope..self.input.scopes.len(),
        });
        Some(())
    }

    /// Walks one scope group and its spans.
    fn scope_spans(&mut self, bytes: &'a [u8]) -> Option<()> {
        let first_span = self.input.spans.len();
        let (mut scope, mut scopes, mut schema_url) = (None, 0_usize, "");
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (1, WireValue::Bytes(body)) => (scope, scopes) = (Some(body), scopes + 1),
                (2, WireValue::Bytes(body)) => self.span(body)?,
                (3, WireValue::Bytes(body)) => schema_url = text(body)?,
                (1..=3, _) => return None,
                _ => {}
            }
        }
        if scopes > 1 {
            return None;
        }
        self.input.scopes.push(ScopeInput {
            scope: match scope {
                Some(body) => Some(Cow::Owned(decode_scope(body).ok()?)),
                None => None,
            },
            schema_url,
            records: first_span..self.input.spans.len(),
        });
        Some(())
    }

    /// Walks one span, then its events and links, so each list stays
    /// contiguous.
    fn span(&mut self, bytes: &'a [u8]) -> Option<()> {
        let first_entry = self.pool.entries();
        let mut span = SpanInput {
            trace_id: &[],
            span_id: &[],
            trace_state: "",
            parent_span_id: &[],
            flags: 0,
            name: "",
            kind: 0,
            start_time_unix_nano: 0,
            end_time_unix_nano: 0,
            attributes: AttributeList::Pooled(PoolRange::default()),
            dropped_attributes_count: 0,
            events: 0..0,
            dropped_events_count: 0,
            links: 0..0,
            dropped_links_count: 0,
            status: None,
        };
        let (mut status, mut statuses) = (None, 0_usize);
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (1, WireValue::Bytes(body)) => span.trace_id = body,
                (2, WireValue::Bytes(body)) => span.span_id = body,
                (3, WireValue::Bytes(body)) => span.trace_state = text(body)?,
                (4, WireValue::Bytes(body)) => span.parent_span_id = body,
                (5, WireValue::Bytes(body)) => span.name = text(body)?,
                (6, WireValue::Varint(value)) => span.kind = protobuf_i32(value),
                (7, WireValue::Fixed64(value)) => span.start_time_unix_nano = value,
                (8, WireValue::Fixed64(value)) => span.end_time_unix_nano = value,
                (9, WireValue::Bytes(body)) => self.pool.entry(body)?,
                (10, WireValue::Varint(value)) => {
                    span.dropped_attributes_count = protobuf_u32(value);
                }
                (11 | 13, WireValue::Bytes(_)) => {}
                (12, WireValue::Varint(value)) => span.dropped_events_count = protobuf_u32(value),
                (14, WireValue::Varint(value)) => span.dropped_links_count = protobuf_u32(value),
                (15, WireValue::Bytes(body)) => (status, statuses) = (Some(body), statuses + 1),
                (16, WireValue::Fixed32(value)) => span.flags = value,
                (1..=16, _) => return None,
                _ => {}
            }
        }
        if statuses > 1 {
            return None;
        }
        span.attributes = AttributeList::Pooled(self.pool.range_from(first_entry));
        span.status = match status {
            Some(body) => Some(status_input(body)?),
            None => None,
        };
        let (first_event, first_link) = (self.input.events.len(), self.input.links.len());
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (11, WireValue::Bytes(body)) => self.event(body)?,
                (13, WireValue::Bytes(body)) => self.link(body)?,
                _ => {}
            }
        }
        span.events = first_event..self.input.events.len();
        span.links = first_link..self.input.links.len();
        self.input.spans.push(span);
        Some(())
    }

    /// Walks one span event.
    fn event(&mut self, bytes: &'a [u8]) -> Option<()> {
        let first_entry = self.pool.entries();
        let (mut time_unix_nano, mut name, mut dropped_attributes_count) = (0, "", 0);
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (1, WireValue::Fixed64(value)) => time_unix_nano = value,
                (2, WireValue::Bytes(body)) => name = text(body)?,
                (3, WireValue::Bytes(body)) => self.pool.entry(body)?,
                (4, WireValue::Varint(value)) => dropped_attributes_count = protobuf_u32(value),
                (1..=4, _) => return None,
                _ => {}
            }
        }
        let attributes = AttributeList::Pooled(self.pool.range_from(first_entry));
        self.input.events.push(EventInput {
            time_unix_nano,
            name,
            attributes,
            dropped_attributes_count,
        });
        Some(())
    }

    /// Walks one span link.
    fn link(&mut self, bytes: &'a [u8]) -> Option<()> {
        let first_entry = self.pool.entries();
        let mut link = LinkInput {
            trace_id: &[],
            span_id: &[],
            trace_state: "",
            attributes: AttributeList::Pooled(PoolRange::default()),
            dropped_attributes_count: 0,
            flags: 0,
        };
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            match (tag, value) {
                (1, WireValue::Bytes(body)) => link.trace_id = body,
                (2, WireValue::Bytes(body)) => link.span_id = body,
                (3, WireValue::Bytes(body)) => link.trace_state = text(body)?,
                (4, WireValue::Bytes(body)) => self.pool.entry(body)?,
                (5, WireValue::Varint(value)) => {
                    link.dropped_attributes_count = protobuf_u32(value);
                }
                (6, WireValue::Fixed32(value)) => link.flags = value,
                (1..=6, _) => return None,
                _ => {}
            }
        }
        link.attributes = AttributeList::Pooled(self.pool.range_from(first_entry));
        self.input.links.push(link);
        Some(())
    }
}

#[path = "otlp_decode_pool.rs"]
mod pool;
pub(crate) use pool::PoolDecoder;

/// Reads one span status.
fn status_input(bytes: &[u8]) -> Option<StatusInput<'_>> {
    let mut status = StatusInput {
        message: "",
        code: 0,
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next().ok()? {
        match (tag, value) {
            (2, WireValue::Bytes(body)) => status.message = text(body)?,
            (3, WireValue::Varint(value)) => status.code = protobuf_i32(value),
            (2 | 3, _) => return None,
            _ => {}
        }
    }
    Some(status)
}

/// Borrows one protobuf string, refusing invalid UTF-8.
pub(crate) fn text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok()
}

/// Constructs the stable malformed error for a known field's wire mismatch.
pub(crate) fn wrong_wire(field: &str) -> DecodeError {
    malformed(&format!("invalid protobuf wire type for {field}"))
}

/// Constructs the existing stable malformed OTLP refusal.
pub(crate) fn malformed(message: &str) -> DecodeError {
    DecodeError::Decode(message.to_owned())
}

/// OTLP trace protobuf decoder tests and shared wire/capacity assertions.
#[cfg(test)]
#[path = "otlp_decode_tests.rs"]
pub(crate) mod tests;
