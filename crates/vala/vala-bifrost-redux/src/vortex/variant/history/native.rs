//! Reads of a history recorded as a native Variant list of message objects.
//!
//! Every range points into the recorded list value. Field names resolve through the row's
//! metadata dictionary, so the same bytes under another dictionary are a different history; the
//! caller keys native parts and messages by that dictionary.

use super::plan::{Kind, Plan, Stop, TextRef};
use super::variant::{Container, Metadata, string};

/// The messages of one native history, read one at a time.
#[derive(Clone, Copy, Debug)]
pub(super) struct NativeMessages<'s> {
    /// The recorded list value; ranges index it.
    source: &'s [u8],
    /// The row's metadata dictionary.
    metadata: Metadata<'s>,
    /// The list header.
    list: Container<'s>,
    /// Next message index.
    next: usize,
}

impl<'s> NativeMessages<'s> {
    /// Read the non-empty list that is exactly `value`, under the row's `metadata`.
    pub(super) fn open(metadata: &'s [u8], value: &'s [u8]) -> Option<Self> {
        let list = Container::list(value).filter(|list| list.count > 0)?;
        Some(Self {
            source: value,
            metadata: Metadata::new(metadata)?,
            list,
            next: 0,
        })
    }

    /// Fill `plan` with the next message; `false` after the last one.
    pub(super) fn next(&mut self, plan: &mut Plan) -> Result<bool, Stop> {
        if self.next == self.list.count {
            return Ok(false);
        }
        let chunk = self.list.element(self.next).ok_or(Stop::Unsupported)?;
        self.next += 1;
        let message = Container::object(&self.source[chunk.clone()])
            .filter(|_| super::variant::value_len(&self.source[chunk.clone()]) == Some(chunk.len()))
            .ok_or(Stop::Unsupported)?;
        let mut parts = None;
        for index in 0..message.count {
            let (id, range) = message.field(index).ok_or(Stop::Unsupported)?;
            let range = chunk.start + range.start..chunk.start + range.end;
            match self.metadata.name(id).ok_or(Stop::Unsupported)? {
                b"role" => plan.role = self.text(range.start, range.end),
                b"parts" => parts = Some(range),
                _ => {}
            }
        }
        let parts = parts.ok_or(Stop::Unsupported)?;
        let list = Container::list(&self.source[parts.clone()]).ok_or(Stop::Unsupported)?;
        for index in 0..list.count {
            let part = list.element(index).ok_or(Stop::Unsupported)?;
            self.part(plan, parts.start + part.start, parts.start + part.end)?;
        }
        plan.chunk = chunk;
        Ok(true)
    }

    /// The string exactly at `start..end`, as text.
    fn text(&self, start: usize, end: usize) -> Option<TextRef> {
        let payload = string(&self.source[start..end])?;
        Some(TextRef {
            start: start + payload.start,
            end: start + payload.end,
            escaped: false,
        })
    }

    /// The value of the object field named `name` in the object at `start..end`.
    fn field(&self, object: &Container<'_>, start: usize, name: &[u8]) -> Option<(usize, usize)> {
        let range = object.find(&self.metadata, name)?;
        Some((start + range.start, start + range.end))
    }

    /// Fill one part at `start..end`: its type and eligible texts.
    fn part(&self, plan: &mut Plan, start: usize, end: usize) -> Result<(), Stop> {
        let first_text = plan.texts.len();
        let Some(object) = Container::object(&self.source[start..end]) else {
            return plan.push_part(start, end, Kind::Other, first_text);
        };
        let kind = self
            .field(&object, start, b"type")
            .and_then(|(at, to)| self.text(at, to))
            .map_or(Kind::Other, |text| Kind::of(&self.source[text.range()]));
        let texts = |name: &[u8]| self.field(&object, start, name);
        match kind {
            Kind::Text => {
                if let Some(text) = texts(b"content").and_then(|(at, to)| self.text(at, to)) {
                    plan.push_text(text)?;
                }
            }
            Kind::ToolResponse => {
                if let Some((at, to)) = texts(b"response") {
                    if let Some(text) = self.text(at, to) {
                        plan.push_text(text)?;
                    } else if let Some(list) = Container::list(&self.source[at..to]) {
                        self.nested_texts(plan, &list, at)?;
                    }
                }
            }
            Kind::Other => {}
        }
        plan.push_part(start, end, kind, first_text)
    }

    /// Push the content of every `text` part in the response `list` starting at `at`.
    fn nested_texts(&self, plan: &mut Plan, list: &Container<'_>, at: usize) -> Result<(), Stop> {
        for index in 0..list.count {
            let element = list.element(index).ok_or(Stop::Unsupported)?;
            let start = at + element.start;
            let Some(object) = Container::object(&self.source[start..at + element.end]) else {
                continue;
            };
            let is_text = self
                .field(&object, start, b"type")
                .and_then(|(from, to)| self.text(from, to))
                .is_some_and(|text| Kind::of(&self.source[text.range()]) == Kind::Text);
            let content = self
                .field(&object, start, b"content")
                .and_then(|(from, to)| self.text(from, to));
            if let (true, Some(text)) = (is_text, content) {
                plan.push_text(text)?;
            }
        }
        Ok(())
    }

    /// The recorded list value the ranges index.
    pub(super) const fn source(&self) -> &'s [u8] {
        self.source
    }

    /// Bytes before the first message: list header, count and offsets.
    pub(super) fn values_at(&self) -> usize {
        self.list.values_at()
    }
}
