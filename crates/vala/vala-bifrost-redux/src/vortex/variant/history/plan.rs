//! One recorded message at a time, located in its source bytes.
//!
//! A recorded history is either a native Variant list of message objects or a Variant string
//! holding the same structure as JSON. Both parsers fill the same [`Plan`]: the message's exact
//! byte range, its role and every part with its kind and eligible text, all as ranges into the
//! source. Encoding and canonical fallback reads use this one parser, so a value yields the same
//! occurrences whether or not it was shared.

use std::ops::Range;

use super::HistoryError;
use super::binding::{HistoryBinding, HistoryShape};
use super::json::JsonMessages;
use super::native::{Frame, NativeMessages};
use super::variant::{Container, Metadata, is_list, value_len};
use super::work::{Charge, Refused, TrackedVec};

/// Recorded part type with searchable text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A `text` part; its `content` is eligible text.
    Text,
    /// A `tool_call_response` part; its textual response is eligible tool text.
    ToolResponse,
    /// Any other part type, retained without text.
    Other,
}

impl Kind {
    /// The recorded type name of a part with text.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::ToolResponse => "tool_call_response",
            Self::Other => "",
        }
    }

    /// The kind recorded under the type name `name`.
    pub(super) fn of(name: &[u8]) -> Self {
        match name {
            b"text" => Self::Text,
            b"tool_call_response" => Self::ToolResponse,
            _ => Self::Other,
        }
    }

    /// Stable binary tag for this part kind.
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::Text => 0,
            Self::ToolResponse => 1,
            Self::Other => 2,
        }
    }

    /// Decode a part kind from its binary tag.
    pub(super) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Text),
            1 => Some(Self::ToolResponse),
            2 => Some(Self::Other),
            _ => None,
        }
    }
}

/// A string inside the source, still JSON-escaped when `escaped`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TextRef {
    /// First byte of the string content.
    pub(super) start: usize,
    /// One past the last byte of the string content.
    pub(super) end: usize,
    /// Whether the content contains JSON escapes that decoding must resolve.
    pub(super) escaped: bool,
}

impl TextRef {
    /// The content's byte range in the source.
    pub(super) const fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

/// One recorded part of the current message.
#[derive(Clone, Copy, Debug)]
pub(super) struct PartPlan {
    /// The part's exact byte range in the source.
    pub(super) start: usize,
    /// One past the part's last byte.
    pub(super) end: usize,
    /// The recorded part type.
    pub(super) kind: Kind,
    /// This part's eligible texts in [`Plan::texts`].
    pub(super) texts: (usize, usize),
}

/// Scratch describing the current message, reused message after message.
#[derive(Debug)]
pub(super) struct Plan {
    /// Charge covering every scratch buffer below.
    pub(super) charge: Charge,
    /// The message's exact byte range, including a JSON separator before it.
    pub(super) chunk: Range<usize>,
    /// The message role when it is a string.
    pub(super) role: Option<TextRef>,
    /// Parts in recorded order.
    pub(super) parts: TrackedVec<PartPlan>,
    /// Eligible texts of every part, grouped by part.
    pub(super) texts: TrackedVec<TextRef>,
    /// Nesting stack while validating skipped JSON values.
    pub(super) stack: TrackedVec<u8>,
    /// Region part ids of the current message's parts.
    pub(super) ids: TrackedVec<u32>,
    /// Field ids the native part or message being interned references.
    pub(super) refs: TrackedVec<u32>,
    /// Open containers while walking a native value for its field ids.
    pub(super) frames: TrackedVec<Frame>,
}

impl Plan {
    /// Empty scratch charged to `charge`.
    pub(super) fn new(charge: Charge) -> Self {
        Self {
            charge,
            chunk: 0..0,
            role: None,
            parts: TrackedVec::new(),
            texts: TrackedVec::new(),
            stack: TrackedVec::new(),
            ids: TrackedVec::new(),
            refs: TrackedVec::new(),
            frames: TrackedVec::new(),
        }
    }

    /// Forget the previous message, keeping capacity.
    pub(super) fn clear(&mut self) {
        self.chunk = 0..0;
        self.role = None;
        self.parts.clear();
        self.texts.clear();
        self.stack.clear();
        self.ids.clear();
        self.refs.clear();
        self.frames.clear();
    }

    /// Record `text` as the next eligible text.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Refused`] when the scratch growth cannot be admitted.
    pub(super) fn push_text(&mut self, text: TextRef) -> Result<(), Stop> {
        self.texts
            .push(&mut self.charge, text)
            .map_err(Stop::Refused)
    }

    /// Record one part whose texts were pushed since `first_text`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Refused`] when the scratch growth cannot be admitted.
    pub(super) fn push_part(
        &mut self,
        start: usize,
        end: usize,
        kind: Kind,
        first_text: usize,
    ) -> Result<(), Stop> {
        let part = PartPlan {
            start,
            end,
            kind,
            texts: (first_text, self.texts.len()),
        };
        self.parts
            .push(&mut self.charge, part)
            .map_err(Stop::Refused)
    }
}

/// Why message parsing stopped early.
#[derive(Debug)]
pub(super) enum Stop {
    /// The value is not a supported history and keeps its canonical form.
    Unsupported,
    /// Scratch could not be admitted.
    Refused(Refused),
    /// Required work failed: cancellation or a refused required read.
    Failed(HistoryError),
}

impl From<HistoryError> for Stop {
    /// Required failures propagate unchanged.
    fn from(error: HistoryError) -> Self {
        Self::Failed(error)
    }
}

/// How a history field is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    /// A Variant string expected to hold JSON.
    Json,
    /// A native Variant list.
    Native,
}

/// Resolve an explicit key path `path` through nested Variant objects in `value`.
pub(super) fn resolve_path(
    dictionary: &Metadata<'_>,
    value: &[u8],
    path: &[String],
) -> Option<Range<usize>> {
    let mut range = 0..value.len();
    for segment in path {
        let slice = value.get(range.clone())?;
        let object = Container::object(slice).filter(|_| value_len(slice) == Some(slice.len()))?;
        let sub = object.find(dictionary, segment.as_bytes())?;
        range = range.start + sub.start..range.start + sub.end;
    }
    Some(range)
}

/// The exact value range and form of each bound history field in `value`, indexed by
/// [`LogicalField`] tag (`0` = input, `1` = output).
///
/// The row must be one well-formed Variant object under `metadata`; unbound logical fields and
/// missing paths stay `None`.
pub(super) fn history_fields_for(
    metadata: &[u8],
    value: &[u8],
    binding: &HistoryBinding,
) -> [Option<(Range<usize>, Form)>; 2] {
    let (Some(dictionary), Some(_)) = (
        Metadata::new(metadata),
        Container::object(value).filter(|_| value_len(value) == Some(value.len())),
    ) else {
        return [None, None];
    };
    let mut found = [None, None];
    for field in binding.fields() {
        let HistoryShape::GenAiMessages = field.shape();
        let Some(range) = resolve_path(&dictionary, value, field.path()) else {
            continue;
        };
        let form = if is_list(&value[range.clone()]) {
            Form::Native
        } else {
            Form::Json
        };
        found[usize::from(field.logical_field().tag())] = Some((range, form));
    }
    found
}

/// Default OTel `GenAI` field extraction helper for existing unit tests.
#[cfg(test)]
pub(super) fn history_fields(metadata: &[u8], value: &[u8]) -> [Option<(Range<usize>, Form)>; 2] {
    history_fields_for(
        metadata,
        value,
        &crate::tables::traces::history::default_span_history_binding(),
    )
}

/// The messages of one recorded history, parsed one at a time.
#[derive(Debug)]
pub(super) enum Messages<'s> {
    /// JSON text.
    Json(JsonMessages<'s>),
    /// A native Variant list.
    Native(NativeMessages<'s>),
}

impl<'s> Messages<'s> {
    /// Open the history recorded as `value` in `form`, under the row's `metadata`.
    ///
    /// Returns `None` when the value is not a history this parser supports.
    pub(super) fn open(form: Form, metadata: &'s [u8], value: &'s [u8]) -> Option<Self> {
        match form {
            Form::Json => {
                let payload = super::variant::string(value)?;
                JsonMessages::open(value, payload).map(Self::Json)
            }
            Form::Native => NativeMessages::open(metadata, value).map(Self::Native),
        }
    }

    /// Fill `plan` with the next message; `false` once every message was read and the value
    /// ended well-formed.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the history is malformed and [`Stop::Refused`] when
    /// scratch cannot be admitted.
    pub(super) fn next(&mut self, plan: &mut Plan) -> Result<bool, Stop> {
        plan.clear();
        match self {
            Self::Json(messages) => messages.next(plan),
            Self::Native(messages) => messages.next(plan),
        }
    }

    /// The dictionary part `part` of the current message, or the message outside its parts when
    /// `None`, is read under, having filled `plan.refs` with the field ids it references; `None`
    /// for JSON, which references no dictionary.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when a native value is malformed or names an id its
    /// dictionary lacks, and [`Stop::Refused`] when the walk's scratch cannot be admitted.
    pub(super) fn refs(
        &self,
        plan: &mut Plan,
        part: Option<usize>,
    ) -> Result<Option<Metadata<'s>>, Stop> {
        match self {
            Self::Json(_) => Ok(None),
            Self::Native(messages) => {
                messages.refs(plan, part)?;
                Ok(Some(messages.dictionary()))
            }
        }
    }

    /// The bytes every message occupies, valid once [`Self::next`] returned `false`.
    ///
    /// Everything before is the string header or the list header and offsets; everything after is
    /// the JSON array's closing bracket and whitespace. Both stay in the row's residual bytes.
    pub(super) fn body(&self) -> Range<usize> {
        match self {
            Self::Json(messages) => messages.payload_start()..messages.tail().start,
            Self::Native(messages) => messages.values_at()..messages.source().len(),
        }
    }
}
