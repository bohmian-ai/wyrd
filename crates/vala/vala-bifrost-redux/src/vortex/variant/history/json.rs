//! Validating, allocation-free reads of a history recorded as JSON text.
//!
//! The parser walks the text once per read and reports each message as byte ranges into it, so a
//! message's exact spelling, whitespace and escapes survive coding unchanged. Only nesting while
//! skipping an uninteresting value needs memory, and that stack lives in the charged [`Plan`].
//! Anything that is not a well-formed array of message objects, or that repeats a key the history
//! model reads, is unsupported and keeps its canonical form.

use std::ops::Range;

use super::plan::{Kind, Plan, Stop, TextRef};
use super::work::Refused;
use crate::vortex::text::SearchError;

/// JSON parse or meter error unifying `HistoryWork` and `TextWork` callers.
#[derive(Debug)]
pub(super) enum JsonErr {
    /// Input is not well-formed JSON matching the expected structural rule.
    Unsupported,
    /// `HistoryWork` scratch admission refused container depth growth.
    Refused(Refused),
    /// `TextWork` budget, cancellation, or deadline interrupted scanning.
    Search(SearchError),
}

impl From<JsonErr> for Stop {
    /// Maps JSON parse errors onto [`Stop`] for [`JsonMessages`].
    fn from(err: JsonErr) -> Self {
        match err {
            JsonErr::Unsupported | JsonErr::Search(_) => Self::Unsupported,
            JsonErr::Refused(refused) => Self::Refused(refused),
        }
    }
}

/// Scratch stack and input-byte meter shared between [`JsonMessages`] and sensitive extraction.
pub(super) trait JsonScratch {
    /// Pushes one container delimiter (`b'{'` or `b'['`) onto the skip stack.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Refused`] or [`JsonErr::Search`] on memory refusal.
    fn push_container(&mut self, byte: u8) -> Result<(), JsonErr>;
    /// Current skip stack depth.
    fn stack_len(&self) -> usize;
    /// Top delimiter at or above `base`, if non-empty above `base`.
    fn stack_top(&self, base: usize) -> Option<u8>;
    /// Truncates the skip stack back to `len`.
    fn truncate_stack(&mut self, len: usize);
    /// Returns remaining byte room before the next bounded work check.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Search`] when work cancellation or deadline fires.
    fn input_room(&mut self, min_bytes: usize) -> Result<usize, JsonErr>;
    /// Meters `bytes` of JSON input consumed.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Search`] when work cancellation or deadline fires.
    fn meter_bytes(&mut self, bytes: usize) -> Result<(), JsonErr>;
}

impl JsonScratch for Plan {
    fn push_container(&mut self, byte: u8) -> Result<(), JsonErr> {
        self.stack
            .push(&mut self.charge, byte)
            .map_err(JsonErr::Refused)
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

    #[inline]
    fn input_room(&mut self, _min_bytes: usize) -> Result<usize, JsonErr> {
        Ok(usize::MAX)
    }

    #[inline]
    fn meter_bytes(&mut self, _bytes: usize) -> Result<(), JsonErr> {
        Ok(())
    }
}

/// Key naming a message's role.
const ROLE: &[u8] = b"role";
/// Key naming a message's parts.
const PARTS: &[u8] = b"parts";
/// Key naming a part's type.
const TYPE: &[u8] = b"type";
/// Key naming a text part's content.
const CONTENT: &[u8] = b"content";
/// Key naming a tool response's result.
const RESPONSE: &[u8] = b"response";

/// One unsupported value.
const UNSUPPORTED: Stop = Stop::Unsupported;

/// A position in JSON text with checked single-step reads.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cursor<'s> {
    /// The whole recorded field value; positions index it.
    bytes: &'s [u8],
    /// The next unread byte.
    at: usize,
    /// One past the last byte of the JSON text.
    end: usize,
}

impl<'s> Cursor<'s> {
    /// Builds a JSON cursor over `bytes[start..end]`.
    pub(super) const fn new(bytes: &'s [u8], start: usize, end: usize) -> Self {
        Self {
            bytes,
            at: start,
            end,
        }
    }

    /// Whether the cursor has reached `end`.
    pub(super) const fn is_eof(&self) -> bool {
        self.at == self.end
    }

    /// The next byte, without consuming it.
    pub(super) fn peek(&self) -> Option<u8> {
        (self.at < self.end).then(|| self.bytes[self.at])
    }

    /// Consume and return the next byte.
    pub(super) fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    /// Skip JSON whitespace.
    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    /// Skip JSON whitespace while metering consumed bytes within remaining input room.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Search`] if metering observes cancellation or deadline expiration.
    pub(super) fn ws_metered<S: JsonScratch>(&mut self, scratch: &mut S) -> Result<(), JsonErr> {
        let mut chunk_start = self.at;
        let mut cap = scratch.input_room(1)?.min(4096);
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            if self.at - chunk_start >= cap {
                scratch.meter_bytes(self.at - chunk_start)?;
                chunk_start = self.at;
                cap = scratch.input_room(1)?.min(4096);
            }
            self.at += 1;
        }
        if self.at > chunk_start {
            scratch.meter_bytes(self.at - chunk_start)?;
        }
        Ok(())
    }

    /// Consume `byte` or stop as unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the next byte is not `byte`.
    pub(super) fn expect(&mut self, byte: u8) -> Result<(), Stop> {
        if self.bump() == Some(byte) {
            Ok(())
        } else {
            Err(UNSUPPORTED)
        }
    }

    /// Consume a string, returning its validated content range.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the string is unterminated, holds a raw control byte or an
    /// invalid escape.
    fn string(&mut self) -> Result<TextRef, Stop> {
        self.expect(b'"')?;
        let start = self.at;
        let mut escaped = false;
        loop {
            match self.bump().ok_or(UNSUPPORTED)? {
                b'"' => {
                    return Ok(TextRef {
                        start,
                        end: self.at - 1,
                        escaped,
                    });
                }
                b'\\' => {
                    escaped = true;
                    self.escape()?;
                }
                0..=0x1f => return Err(UNSUPPORTED),
                _ => {}
            }
        }
    }

    /// Consume a string while metering all consumed bytes within remaining input room.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] on malformed string/escape or [`JsonErr::Search`] on work
    /// interruption.
    pub(super) fn string_metered<S: JsonScratch>(
        &mut self,
        scratch: &mut S,
    ) -> Result<TextRef, JsonErr> {
        self.expect_metered(scratch, b'"')?;
        let mut metered_at = self.at;
        let start = self.at;
        let mut escaped = false;
        let mut cap = scratch.input_room(12)?.min(4096);
        loop {
            if self.at - metered_at >= cap {
                scratch.meter_bytes(self.at - metered_at)?;
                metered_at = self.at;
                cap = scratch.input_room(12)?.min(4096);
            }
            match self.bump().ok_or(JsonErr::Unsupported)? {
                b'"' => {
                    scratch.meter_bytes(self.at - metered_at)?;
                    return Ok(TextRef {
                        start,
                        end: self.at - 1,
                        escaped,
                    });
                }
                b'\\' => {
                    if self.at.saturating_sub(metered_at) + 11 > cap {
                        scratch.meter_bytes(self.at - metered_at)?;
                        metered_at = self.at;
                        cap = scratch.input_room(12)?.min(4096);
                    }
                    escaped = true;
                    self.escape().map_err(|_| JsonErr::Unsupported)?;
                }
                0..=0x1f => return Err(JsonErr::Unsupported),
                _ => {}
            }
        }
    }

    /// Validate one escape after its backslash, including surrogate pairing.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the escape is unknown, truncated or an unpaired surrogate.
    fn escape(&mut self) -> Result<(), Stop> {
        match self.bump().ok_or(UNSUPPORTED)? {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => Ok(()),
            b'u' => {
                let unit = self.hex4()?;
                match unit {
                    0xd800..=0xdbff => {
                        self.expect(b'\\')?;
                        self.expect(b'u')?;
                        if (0xdc00..=0xdfff).contains(&self.hex4()?) {
                            Ok(())
                        } else {
                            Err(UNSUPPORTED)
                        }
                    }
                    0xdc00..=0xdfff => Err(UNSUPPORTED),
                    _ => Ok(()),
                }
            }
            _ => Err(UNSUPPORTED),
        }
    }

    /// Consume four hex digits.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when fewer than four hex digits follow.
    fn hex4(&mut self) -> Result<u32, Stop> {
        let mut unit = 0;
        for _ in 0..4 {
            let digit = char::from(self.bump().ok_or(UNSUPPORTED)?)
                .to_digit(16)
                .ok_or(UNSUPPORTED)?;
            unit = unit * 16 + digit;
        }
        Ok(unit)
    }

    /// Consume one or more decimal digits while metering consumed bytes within remaining input room.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] when no decimal digit follows or [`JsonErr::Search`] on
    /// interruption.
    fn digits_metered<S: JsonScratch>(&mut self, scratch: &mut S) -> Result<(), JsonErr> {
        if !matches!(self.peek(), Some(b'0'..=b'9')) {
            return Err(JsonErr::Unsupported);
        }
        let mut chunk_start = self.at;
        let mut cap = scratch.input_room(1)?.min(4096);
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            if self.at - chunk_start >= cap {
                scratch.meter_bytes(self.at - chunk_start)?;
                chunk_start = self.at;
                cap = scratch.input_room(1)?.min(4096);
            }
            self.at += 1;
        }
        if self.at > chunk_start {
            scratch.meter_bytes(self.at - chunk_start)?;
        }
        Ok(())
    }

    /// Consume the literal `word`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the text does not continue with `word`.
    fn literal(&mut self, word: &[u8]) -> Result<(), Stop> {
        let end = self.at.checked_add(word.len()).ok_or(UNSUPPORTED)?;
        if end <= self.end && &self.bytes[self.at..end] == word {
            self.at = end;
            Ok(())
        } else {
            Err(UNSUPPORTED)
        }
    }

    /// Consume `byte` while metering 1 byte, or stop as unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] if the next byte is not `byte`, or [`JsonErr::Search`] on
    /// interruption.
    pub(super) fn expect_metered<S: JsonScratch>(
        &mut self,
        scratch: &mut S,
        byte: u8,
    ) -> Result<(), JsonErr> {
        if self.bump() == Some(byte) {
            scratch.meter_bytes(1)
        } else {
            Err(JsonErr::Unsupported)
        }
    }

    /// Consume `word` while metering `word.len()` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] if `word` does not match, or [`JsonErr::Search`] on
    /// interruption.
    pub(super) fn literal_metered<S: JsonScratch>(
        &mut self,
        scratch: &mut S,
        word: &[u8],
    ) -> Result<(), JsonErr> {
        self.literal(word).map_err(|_| JsonErr::Unsupported)?;
        scratch.meter_bytes(word.len())
    }

    /// Consume a JSON number while metering its bytes incrementally in bounded chunks.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] if not a number, or [`JsonErr::Search`] on interruption.
    pub(super) fn number_metered<S: JsonScratch>(
        &mut self,
        scratch: &mut S,
    ) -> Result<(), JsonErr> {
        if self.peek() == Some(b'-') {
            self.at += 1;
            scratch.meter_bytes(1)?;
        }
        if self.peek() == Some(b'0') {
            self.at += 1;
            scratch.meter_bytes(1)?;
        } else {
            self.digits_metered(scratch)?;
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            scratch.meter_bytes(1)?;
            self.digits_metered(scratch)?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            scratch.meter_bytes(1)?;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
                scratch.meter_bytes(1)?;
            }
            self.digits_metered(scratch)?;
        }
        Ok(())
    }

    /// Consume one scalar or open one container using `scratch` (`Plan` or sensitive meter).
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] on malformed JSON and [`JsonErr::Refused`] /
    /// [`JsonErr::Search`] on admission refusal or work interruption.
    fn open_value_metered<S: JsonScratch>(&mut self, scratch: &mut S) -> Result<bool, JsonErr> {
        match self.peek().ok_or(JsonErr::Unsupported)? {
            open @ (b'{' | b'[') => {
                self.at += 1;
                scratch.meter_bytes(1)?;
                self.ws_metered(scratch)?;
                let close = if open == b'{' { b'}' } else { b']' };
                if self.peek() == Some(close) {
                    self.at += 1;
                    scratch.meter_bytes(1)?;
                    return Ok(false);
                }
                scratch.push_container(open)?;
                if open == b'{' {
                    self.member_metered(scratch)?;
                }
                Ok(true)
            }
            b'"' => self.string_metered(scratch).map(|_| false),
            b't' => {
                self.literal(b"true").map_err(|_| JsonErr::Unsupported)?;
                scratch.meter_bytes(4)?;
                Ok(false)
            }
            b'f' => {
                self.literal(b"false").map_err(|_| JsonErr::Unsupported)?;
                scratch.meter_bytes(5)?;
                Ok(false)
            }
            b'n' => {
                self.literal(b"null").map_err(|_| JsonErr::Unsupported)?;
                scratch.meter_bytes(4)?;
                Ok(false)
            }
            _ => self.number_metered(scratch).map(|()| false),
        }
    }

    /// Consume an object key and its colon with metered input bytes.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] when the key/colon is malformed or [`JsonErr::Search`] on
    /// interruption.
    pub(super) fn member_metered<S: JsonScratch>(
        &mut self,
        scratch: &mut S,
    ) -> Result<TextRef, JsonErr> {
        let key = self.string_metered(scratch)?;
        self.ws_metered(scratch)?;
        self.expect(b':').map_err(|_| JsonErr::Unsupported)?;
        scratch.meter_bytes(1)?;
        self.ws_metered(scratch)?;
        Ok(key)
    }

    /// Consume one complete value of any shape, validating and metering it without recursion.
    ///
    /// # Errors
    ///
    /// Returns [`JsonErr::Unsupported`] on malformed JSON and [`JsonErr::Refused`] /
    /// [`JsonErr::Search`] on admission refusal or work interruption.
    pub(super) fn skip_metered<S: JsonScratch>(&mut self, scratch: &mut S) -> Result<(), JsonErr> {
        let base = scratch.stack_len();
        let mut opened = self.open_value_metered(scratch)?;
        loop {
            if opened {
                self.ws_metered(scratch)?;
                opened = self.open_value_metered(scratch)?;
                continue;
            }
            let Some(top) = scratch.stack_top(base) else {
                return Ok(());
            };
            self.ws_metered(scratch)?;
            match (top, self.bump().ok_or(JsonErr::Unsupported)?) {
                (b'{', b',') => {
                    scratch.meter_bytes(1)?;
                    self.ws_metered(scratch)?;
                    self.member_metered(scratch)?;
                    opened = self.open_value_metered(scratch)?;
                }
                (b'[', b',') => {
                    scratch.meter_bytes(1)?;
                    self.ws_metered(scratch)?;
                    opened = self.open_value_metered(scratch)?;
                }
                (b'{', b'}') | (b'[', b']') => {
                    scratch.meter_bytes(1)?;
                    scratch.truncate_stack(scratch.stack_len() - 1);
                }
                _ => return Err(JsonErr::Unsupported),
            }
        }
    }

    /// Consume one complete value of any shape, validating it without recursion.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the value is malformed, and [`Stop::Refused`] when the skip stack cannot be admitted.
    fn skip(&mut self, plan: &mut Plan) -> Result<(), Stop> {
        self.skip_metered(plan).map_err(Stop::from)
    }

    /// Visit each member of the object at the cursor, ending after its closing brace.
    ///
    /// `visit` must consume exactly the member's value.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the object is malformed, and whatever `visit` returns.
    fn object(
        &mut self,
        plan: &mut Plan,
        mut visit: impl FnMut(&mut Self, &mut Plan, TextRef) -> Result<(), Stop>,
    ) -> Result<(), Stop> {
        self.expect(b'{')?;
        self.ws();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(());
        }
        loop {
            let key = self.string()?;
            self.ws();
            self.expect(b':')?;
            self.ws();
            visit(self, plan, key)?;
            self.ws();
            match self.bump().ok_or(UNSUPPORTED)? {
                b',' => self.ws(),
                b'}' => return Ok(()),
                _ => return Err(UNSUPPORTED),
            }
        }
    }

    /// Visit each element of the array at the cursor, ending after its closing bracket.
    ///
    /// `visit` must consume exactly one element.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the array is malformed, and whatever `visit` returns.
    fn array(
        &mut self,
        plan: &mut Plan,
        mut visit: impl FnMut(&mut Self, &mut Plan) -> Result<(), Stop>,
    ) -> Result<(), Stop> {
        self.expect(b'[')?;
        self.ws();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(());
        }
        loop {
            visit(self, plan)?;
            self.ws();
            match self.bump().ok_or(UNSUPPORTED)? {
                b',' => self.ws(),
                b']' => return Ok(()),
                _ => return Err(UNSUPPORTED),
            }
        }
    }

    /// A string member value, or `None` after skipping any other value.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the value is malformed, and [`Stop::Refused`] when the skip stack cannot be admitted.
    fn string_or_skip(&mut self, plan: &mut Plan) -> Result<Option<TextRef>, Stop> {
        if self.peek() == Some(b'"') {
            return self.string().map(Some);
        }
        self.skip(plan).map(|()| None)
    }

    /// Whether the string content `text` spells `name` once unescaped.
    pub(super) fn spells(&self, text: TextRef, name: &[u8]) -> bool {
        let raw = &self.bytes[text.range()];
        if text.escaped {
            Unescape::new(raw).eq(name.iter().copied())
        } else {
            raw == name
        }
    }

    /// The part kind recorded under the type string `text`.
    fn kind(&self, text: TextRef) -> Kind {
        [Kind::Text, Kind::ToolResponse]
            .into_iter()
            .find(|kind| self.spells(text, kind.name().as_bytes()))
            .unwrap_or(Kind::Other)
    }

    /// Fill one part: its range, type and eligible texts.
    ///
    /// Members may come in any order, so texts are kept only once the type is known. A part that
    /// is not an object is opaque: it keeps its position and bytes and yields no text, as in a
    /// native list.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the part is malformed or repeats a key the model reads,
    /// and [`Stop::Refused`] when scratch cannot be admitted.
    fn part(&mut self, plan: &mut Plan) -> Result<(), Stop> {
        let start = self.at;
        let first_text = plan.texts.len();
        if self.peek() != Some(b'{') {
            self.skip(plan)?;
            return plan.push_part(start, self.at, Kind::Other, first_text);
        }
        let (mut kind, mut content, mut response, mut nested) = (None, None, None, false);
        self.object(plan, |cursor, plan, key| {
            if cursor.spells(key, TYPE) {
                let text = cursor.string_or_skip(plan)?;
                let found = text.map_or(Kind::Other, |text| cursor.kind(text));
                if kind.replace(found).is_some() {
                    return Err(UNSUPPORTED);
                }
            } else if cursor.spells(key, CONTENT) {
                if content.replace(cursor.string_or_skip(plan)?).is_some() {
                    return Err(UNSUPPORTED);
                }
            } else if cursor.spells(key, RESPONSE) {
                nested = cursor.peek() == Some(b'[');
                let text = if nested {
                    cursor.nested_texts(plan)?;
                    None
                } else {
                    cursor.string_or_skip(plan)?
                };
                if response.replace(text).is_some() {
                    return Err(UNSUPPORTED);
                }
            } else {
                cursor.skip(plan)?;
            }
            Ok(())
        })?;
        let kind = kind.unwrap_or(Kind::Other);
        if !(kind == Kind::ToolResponse && nested) {
            plan.texts.truncate(first_text);
        }
        if let (Kind::Text, Some(text), _) | (Kind::ToolResponse, _, Some(text)) =
            (kind, content.flatten(), response.flatten())
        {
            plan.push_text(text)?;
        }
        plan.push_part(start, self.at, kind, first_text)
    }

    /// Push the content of every `text` part in the response array at the cursor.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the array is malformed or an element repeats a key the model
    /// reads, and [`Stop::Refused`] when scratch cannot be admitted.
    fn nested_texts(&mut self, plan: &mut Plan) -> Result<(), Stop> {
        self.array(plan, |cursor, plan| {
            if cursor.peek() != Some(b'{') {
                return cursor.skip(plan);
            }
            let (mut kind, mut content) = (None, None);
            cursor.object(plan, |cursor, plan, key| {
                if cursor.spells(key, TYPE) {
                    let text = cursor.string_or_skip(plan)?;
                    if kind.replace(text.map(|text| cursor.kind(text))).is_some() {
                        return Err(UNSUPPORTED);
                    }
                } else if cursor.spells(key, CONTENT) {
                    if content.replace(cursor.string_or_skip(plan)?).is_some() {
                        return Err(UNSUPPORTED);
                    }
                } else {
                    cursor.skip(plan)?;
                }
                Ok(())
            })?;
            if let (Some(Some(Kind::Text)), Some(Some(text))) = (kind, content) {
                plan.push_text(text)?;
            }
            Ok(())
        })
    }

    /// Fill `plan` with the message object at the cursor.
    ///
    /// A well-formed message object missing `parts` is accepted with zero parts while preserving
    /// any `role`; non-array `parts` values or repeated `role`/`parts` keys remain unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the message is malformed, has non-array `parts`, or
    /// repeats a key the model reads, and [`Stop::Refused`] when scratch cannot be admitted.
    fn message(&mut self, plan: &mut Plan) -> Result<(), Stop> {
        let (mut role, mut parts) = (None, false);
        self.object(plan, |cursor, plan, key| {
            if cursor.spells(key, ROLE) {
                if role.replace(cursor.string_or_skip(plan)?).is_some() {
                    return Err(UNSUPPORTED);
                }
            } else if cursor.spells(key, PARTS) {
                if std::mem::replace(&mut parts, true) {
                    return Err(UNSUPPORTED);
                }
                cursor.array(plan, Self::part)?;
            } else {
                cursor.skip(plan)?;
            }
            Ok(())
        })?;
        plan.role = role.flatten();
        Ok(())
    }
}

/// The messages of one JSON history, read one at a time.
#[derive(Clone, Copy, Debug)]
pub(super) struct JsonMessages<'s> {
    /// The cursor, after the last message read.
    cursor: Cursor<'s>,
    /// First byte of the JSON text.
    payload_start: usize,
    /// Whether no message has been read yet.
    first: bool,
    /// Start of the bytes after the last message, once the array closed.
    tail: Option<usize>,
}

impl<'s> JsonMessages<'s> {
    /// Read the JSON text at `payload` inside the recorded field `value`.
    pub(super) fn open(value: &'s [u8], payload: Range<usize>) -> Option<Self> {
        (payload.end <= value.len()).then_some(Self {
            cursor: Cursor {
                bytes: value,
                at: payload.start,
                end: payload.end,
            },
            payload_start: payload.start,
            first: true,
            tail: None,
        })
    }

    /// Fill `plan` with the next message; `false` once the array closed at the end of the text.
    ///
    /// The first message's range starts at the text, so it carries the opening bracket; later
    /// ranges carry the separator before them.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the text is not a well-formed message array, and
    /// [`Stop::Refused`] when scratch cannot be admitted.
    pub(super) fn next(&mut self, plan: &mut Plan) -> Result<bool, Stop> {
        if self.tail.is_some() {
            return Ok(false);
        }
        let start = self.cursor.at;
        self.cursor.ws();
        if self.first {
            self.cursor.expect(b'[')?;
            self.cursor.ws();
        } else {
            match self.cursor.bump().ok_or(UNSUPPORTED)? {
                b',' => self.cursor.ws(),
                b']' => {
                    self.cursor.ws();
                    if self.cursor.at != self.cursor.end {
                        return Err(UNSUPPORTED);
                    }
                    self.tail = Some(start);
                    return Ok(false);
                }
                _ => return Err(UNSUPPORTED),
            }
        }
        self.first = false;
        self.cursor.message(plan)?;
        plan.chunk = start..self.cursor.at;
        Ok(true)
    }

    /// First byte of the JSON text.
    pub(super) const fn payload_start(&self) -> usize {
        self.payload_start
    }

    /// Bytes after the last message: whitespace and the closing bracket.
    pub(super) fn tail(&self) -> Range<usize> {
        self.tail.unwrap_or(self.cursor.end)..self.cursor.end
    }
}

/// The UTF-8 bytes of validated JSON string content with its escapes resolved.
#[derive(Clone, Debug)]
pub(super) struct Unescape<'s> {
    /// Remaining raw content.
    raw: &'s [u8],
    /// Encoded bytes of the current escape not yet yielded.
    pending: [u8; 4],
    /// Next pending byte.
    pending_at: usize,
    /// Number of pending bytes.
    pending_len: usize,
}

impl<'s> Unescape<'s> {
    /// Resolve the escapes of content the parser already validated.
    pub(super) const fn new(raw: &'s [u8]) -> Self {
        Self {
            raw,
            pending: [0; 4],
            pending_at: 0,
            pending_len: 0,
        }
    }

    /// Consume four hex digits from the raw content.
    fn hex4(&mut self) -> u32 {
        let (digits, rest) = self.raw.split_at(self.raw.len().min(4));
        self.raw = rest;
        digits
            .iter()
            .filter_map(|digit| char::from(*digit).to_digit(16))
            .fold(0, |unit, digit| unit * 16 + digit)
    }
}

impl Iterator for Unescape<'_> {
    type Item = u8;

    /// The next unescaped byte.
    fn next(&mut self) -> Option<u8> {
        if self.pending_at < self.pending_len {
            self.pending_at += 1;
            return Some(self.pending[self.pending_at - 1]);
        }
        let (&byte, rest) = self.raw.split_first()?;
        self.raw = rest;
        if byte != b'\\' {
            return Some(byte);
        }
        let (&kind, rest) = self.raw.split_first()?;
        self.raw = rest;
        let unescaped = match kind {
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                let mut unit = self.hex4();
                if (0xd800..=0xdbff).contains(&unit) {
                    self.raw = self.raw.get(2..).unwrap_or_default();
                    let low = self.hex4();
                    unit = 0x10000 + ((unit - 0xd800) << 10) + low.wrapping_sub(0xdc00);
                }
                let encoded = char::from_u32(unit)
                    .unwrap_or(char::REPLACEMENT_CHARACTER)
                    .encode_utf8(&mut self.pending)
                    .len();
                self.pending_len = encoded;
                self.pending_at = 1;
                return Some(self.pending[0]);
            }
            other => other,
        };
        Some(unescaped)
    }
}

#[cfg(test)]
mod tests {
    use super::{JsonMessages, Unescape};
    use crate::vortex::variant::history::plan::{Kind, Plan};
    use crate::vortex::variant::history::work::HistoryWork;

    /// Escapes, including a surrogate pair, resolve to the UTF-8 the text spells.
    #[test]
    fn unescape_resolves_every_escape() {
        let raw = br#"a\n\u0041\"\ud83d\ude00\/"#;
        let decoded: Vec<u8> = Unescape::new(raw).collect();
        assert_eq!(decoded, "a\nA\"\u{1f600}/".as_bytes());
    }

    /// Messages carry their separators, parts carry their exact text, and bad JSON stops.
    #[test]
    fn messages_and_parts_are_exact_ranges() {
        let work = HistoryWork::observed(1 << 20);
        let mut plan = Plan::new(work.charge("json test"));
        let text = br#" [ {"x":[1,{"y":null}],"role":"user","parts":[{"type":"text","content":"hi"}]} , {"parts":[]} ] "#;
        let mut messages = JsonMessages::open(text, 0..text.len()).expect("open");
        plan.clear();
        assert!(messages.next(&mut plan).expect("first"));
        assert_eq!(plan.chunk.start, 0);
        assert_eq!(text[plan.chunk.end - 1], b'}');
        let role = plan.role.expect("role");
        assert_eq!(&text[role.range()], b"user");
        assert_eq!(plan.parts.len(), 1);
        assert_eq!(plan.parts[0].kind, Kind::Text);
        assert_eq!(&text[plan.texts[0].range()], b"hi");
        let first_end = plan.chunk.end;
        plan.clear();
        assert!(messages.next(&mut plan).expect("second"));
        assert_eq!(plan.chunk.start, first_end);
        assert!(plan.role.is_none() && plan.parts.is_empty());
        plan.clear();
        assert!(!messages.next(&mut plan).expect("end"));
        assert_eq!(&text[messages.tail()], b" ] ");

        let missing_parts = br#"[{"role":"a"}]"#;
        let mut messages = JsonMessages::open(missing_parts, 0..missing_parts.len()).expect("open");
        plan.clear();
        assert!(messages.next(&mut plan).expect("missing parts accepted"));
        let role = plan.role.expect("role");
        assert_eq!(&missing_parts[role.range()], b"a");
        assert!(plan.parts.is_empty());
        plan.clear();
        assert!(!messages.next(&mut plan).expect("end"));

        for bad in [
            &b"[]"[..],
            b"[{\"role\":\"a\",\"parts\":null}]",
            b"[{\"role\":\"a\",\"role\":\"b\",\"parts\":[]}]",
            b"[{\"parts\":[],\"parts\":[]}]",
            b"[{\"parts\":[]}] x",
        ] {
            let mut messages = JsonMessages::open(bad, 0..bad.len()).expect("open");
            let mut failed = false;
            for _ in 0..3 {
                plan.clear();
                match messages.next(&mut plan) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            assert!(failed, "{}", String::from_utf8_lossy(bad));
        }
    }

    /// A non-object part is opaque: it keeps its ordinal and exact bytes, and its siblings are read.
    #[test]
    fn opaque_part_keeps_position() {
        let work = HistoryWork::observed(1 << 20);
        let mut plan = Plan::new(work.charge("json test"));
        let text = br#"[{"parts":[null,{"type":"text","content":"A"},[1,{"k":"v"}]]}]"#;
        let mut messages = JsonMessages::open(text, 0..text.len()).expect("open");
        plan.clear();
        assert!(messages.next(&mut plan).expect("message"));
        let kinds: Vec<_> = plan.parts.iter().map(|part| part.kind).collect();
        assert_eq!(kinds, [Kind::Other, Kind::Text, Kind::Other]);
        assert_eq!(&text[plan.parts[0].start..plan.parts[0].end], b"null");
        assert_eq!(
            &text[plan.parts[2].start..plan.parts[2].end],
            br#"[1,{"k":"v"}]"#
        );
        assert_eq!(plan.texts.len(), 1);
        assert_eq!(&text[plan.texts[0].range()], b"A");
    }
}
