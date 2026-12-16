//! Reads of a history recorded as a native Variant list of message objects.
//!
//! Every range points into the recorded list value. Field names resolve through the row's
//! metadata dictionary, so the same bytes mean the same history under another dictionary only
//! when every field id they reference names the same key there; [`NativeMessages::refs`] lists
//! those ids so the caller can key native parts and messages by exactly those names.

use super::plan::{Kind, Plan, Stop, TextRef};
use super::variant::{Container, Metadata, string};

/// One open container of a field-id walk: where it starts and its next child.
#[derive(Clone, Copy, Debug)]
pub(super) struct Frame {
    /// First byte of the container in the source.
    start: usize,
    /// Next field or element to visit.
    next: usize,
}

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
    ///
    /// A well-formed object missing `parts` is accepted with zero parts while preserving any
    /// `role`; non-list `parts` values or repeated `role`/`parts` keys remain unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the message is not a well-formed object, has non-list
    /// `parts`, or repeats `role` or `parts`, and [`Stop::Refused`] when scratch cannot be
    /// admitted.
    pub(super) fn next(&mut self, plan: &mut Plan) -> Result<bool, Stop> {
        if self.next == self.list.count {
            return Ok(false);
        }
        let chunk = self.list.element(self.next).ok_or(Stop::Unsupported)?;
        self.next += 1;
        let message = Container::object(&self.source[chunk.clone()])
            .filter(|_| super::variant::value_len(&self.source[chunk.clone()]) == Some(chunk.len()))
            .ok_or(Stop::Unsupported)?;
        let (mut role_seen, mut parts) = (false, None);
        for index in 0..message.count {
            let (id, range) = message.field(index).ok_or(Stop::Unsupported)?;
            let range = chunk.start + range.start..chunk.start + range.end;
            match self.metadata.name(id).ok_or(Stop::Unsupported)? {
                b"role" => {
                    if std::mem::replace(&mut role_seen, true) {
                        return Err(Stop::Unsupported);
                    }
                    plan.role = self.text(range.start, range.end);
                }
                b"parts" => {
                    if parts.is_some() {
                        return Err(Stop::Unsupported);
                    }
                    parts = Some(range);
                }
                _ => {}
            }
        }
        if let Some(parts) = parts {
            let list = Container::list(&self.source[parts.clone()]).ok_or(Stop::Unsupported)?;
            for index in 0..list.count {
                let part = list.element(index).ok_or(Stop::Unsupported)?;
                self.part(plan, parts.start + part.start, parts.start + part.end)?;
            }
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

    /// Fill one part at `start..end`: its type and eligible texts; any non-object is opaque.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when a nested response list is malformed, and
    /// [`Stop::Refused`] when scratch cannot be admitted.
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
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when an element is malformed, and [`Stop::Refused`] when
    /// scratch cannot be admitted.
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

    /// Fill `plan.refs` with every field id that part `part` of the current message references,
    /// or, when `None`, that the message references outside its parts, at any depth.
    ///
    /// The walk keeps its open containers in `plan.frames`, so depth costs charged scratch rather
    /// than stack.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when a container is malformed or an id names no dictionary
    /// key, and [`Stop::Refused`] when scratch cannot be admitted.
    pub(super) fn refs(&self, plan: &mut Plan, part: Option<usize>) -> Result<(), Stop> {
        let Plan {
            charge,
            chunk,
            parts,
            refs,
            frames,
            ..
        } = plan;
        let root = match part {
            Some(index) => parts.get(index).map_or(0..0, |part| part.start..part.end),
            None => chunk.clone(),
        };
        refs.clear();
        frames.clear();
        let source = &self.source[..root.end];
        let mut opened = Container::new(&source[root.start..]).map(|_| Frame {
            start: root.start,
            next: 0,
        });
        loop {
            if let Some(frame) = opened.take() {
                frames.push(charge, frame).map_err(Stop::Refused)?;
            }
            let Some(frame) = frames.last_mut() else {
                return Ok(());
            };
            let container = Container::new(&source[frame.start..]).ok_or(Stop::Unsupported)?;
            if frame.next == container.count {
                let depth = frames.len() - 1;
                frames.truncate(depth);
                continue;
            }
            let (id, child) = container.child(frame.next).ok_or(Stop::Unsupported)?;
            frame.next += 1;
            let start = frame.start;
            if let Some(id) = id {
                self.metadata.name(id).ok_or(Stop::Unsupported)?;
                let id = u32::try_from(id).map_err(|_| Stop::Unsupported)?;
                refs.push(charge, id).map_err(Stop::Refused)?;
            }
            let at = start + child.start;
            let skipped =
                part.is_none() && parts.binary_search_by_key(&at, |part| part.start).is_ok();
            if !skipped {
                opened = Container::new(&source[at..start + child.end])
                    .map(|_| Frame { start: at, next: 0 });
            }
        }
    }

    /// The row's dictionary.
    pub(super) const fn dictionary(&self) -> Metadata<'s> {
        self.metadata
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
