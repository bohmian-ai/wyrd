//! Interruptible scan of one JSON array for the source ranges of its elements.

use std::ops::Range;

use super::HistoryError;
use super::budget::{BYTE_INTERVAL, Meter};

/// Deepest nesting the scanner follows.
///
/// JSON text has no nesting limit of its own, unlike a native Variant. The open containers are
/// kept in a fixed bitmap, so a deeper array is reported as [`Step::Ineligible`] and its whole
/// string stays ordinary, still byte for byte.
const MAX_NESTING: usize = 1_024;

/// Bytes of the longest token read without looking for cancellation, an escape like `\u0061`.
const LONGEST_TOKEN: usize = 6;

/// One step of an array scan.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// The source range of the next element, without surrounding whitespace.
    Element(Range<usize>),
    /// The array and the text ended together.
    End,
    /// The text is not one JSON array within [`MAX_NESTING`].
    Ineligible,
}

/// Kinds of the open containers, one bit each, set for objects.
#[derive(Debug, Default)]
struct Nesting {
    /// The bits, innermost last.
    objects: [u64; MAX_NESTING / 64],
    /// Open containers.
    depth: usize,
}

impl Nesting {
    /// Open a container, or return `None` past the limit.
    fn push(&mut self, object: bool) -> Option<()> {
        let word = self.objects.get_mut(self.depth / 64)?;
        let bit = 1 << (self.depth % 64);
        *word = if object { *word | bit } else { *word & !bit };
        self.depth += 1;
        Some(())
    }

    /// Whether the innermost open container is an object.
    fn in_object(&self) -> bool {
        self.depth > 0 && self.objects[(self.depth - 1) / 64] >> ((self.depth - 1) % 64) & 1 == 1
    }
}

/// Scans the elements of a UTF-8 JSON text holding one array.
///
/// The text is checked against the JSON grammar as it is scanned, with no allocation and a
/// cancellation check inside even one long string.
pub(super) struct JsonArray<'a> {
    /// The JSON text.
    text: &'a [u8],
    /// Next unread byte.
    at: usize,
    /// End of the text already reported as work, which may lie past the text.
    reported: usize,
    /// Elements returned so far.
    elements: usize,
}

impl<'a> JsonArray<'a> {
    /// Start scanning `text`.
    pub(super) fn new(text: &'a [u8]) -> Self {
        Self {
            text,
            at: 0,
            reported: 0,
            elements: 0,
        }
    }

    /// The next unread byte.
    ///
    /// Work is reported here, before the byte is read, together with the rest of the longest
    /// token that may follow it. No caller reads further than that without another call.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn peek(&mut self, meter: &mut Meter<'_>) -> Result<Option<u8>, HistoryError> {
        const STRETCH: usize = BYTE_INTERVAL / 16;
        if self.at + LONGEST_TOKEN > self.reported {
            meter.bytes(STRETCH)?;
            self.reported += STRETCH;
        }
        Ok(self.text.get(self.at).copied())
    }

    /// Skip whitespace.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn space(&mut self, meter: &mut Meter<'_>) -> Result<(), HistoryError> {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek(meter)? {
            self.at += 1;
        }
        Ok(())
    }

    /// Consume `byte` after whitespace if it is next.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn take(&mut self, byte: u8, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        self.space(meter)?;
        let found = self.peek(meter)? == Some(byte);
        self.at += usize::from(found);
        Ok(found)
    }

    /// Advance to the next element.
    ///
    /// Call until it returns something other than [`Step::Element`]; an element is only known
    /// to belong to a valid array once [`Step::End`] arrives.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn next(&mut self, meter: &mut Meter<'_>) -> Result<Step, HistoryError> {
        if self.elements == 0 {
            if !self.take(b'[', meter)? {
                return Ok(Step::Ineligible);
            }
            if self.take(b']', meter)? {
                return self.finish(meter);
            }
        } else if self.take(b']', meter)? {
            return self.finish(meter);
        } else if !self.take(b',', meter)? {
            return Ok(Step::Ineligible);
        }
        self.space(meter)?;
        let start = self.at;
        if !self.value(meter)? {
            return Ok(Step::Ineligible);
        }
        self.elements += 1;
        Ok(Step::Element(start..self.at))
    }

    /// Accept the end of the array only at the end of the text.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn finish(&mut self, meter: &mut Meter<'_>) -> Result<Step, HistoryError> {
        self.space(meter)?;
        Ok(if self.at == self.text.len() {
            Step::End
        } else {
            Step::Ineligible
        })
    }

    /// Consume one value, returning whether it was valid.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn value(&mut self, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        let mut open = Nesting::default();
        loop {
            self.space(meter)?;
            let container = self.peek(meter)?.filter(|byte| matches!(byte, b'{' | b'['));
            if let Some(byte) = container {
                let object = byte == b'{';
                self.at += 1;
                if open.push(object).is_none() {
                    return Ok(false);
                }
                if !self.take(if object { b'}' } else { b']' }, meter)? {
                    if object && !self.key(meter)? {
                        return Ok(false);
                    }
                    continue;
                }
                open.depth -= 1;
            } else if !self.scalar(meter)? {
                return Ok(false);
            }
            // A value just ended: close finished containers until one continues.
            loop {
                if open.depth == 0 {
                    return Ok(true);
                }
                let object = open.in_object();
                if self.take(b',', meter)? {
                    if object && !self.key(meter)? {
                        return Ok(false);
                    }
                    break;
                }
                if !self.take(if object { b'}' } else { b']' }, meter)? {
                    return Ok(false);
                }
                open.depth -= 1;
            }
        }
    }

    /// Consume an object key and its colon, returning whether both were valid.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn key(&mut self, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        self.space(meter)?;
        Ok(self.peek(meter)? == Some(b'"') && self.string(meter)? && self.take(b':', meter)?)
    }

    /// Consume a string, number or literal, returning whether it was valid.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn scalar(&mut self, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        let literal: &[u8] = match self.peek(meter)? {
            Some(b'"') => return self.string(meter),
            Some(b't') => b"true",
            Some(b'f') => b"false",
            Some(b'n') => b"null",
            _ => return self.number(meter),
        };
        let found = self.text[self.at..].starts_with(literal);
        self.at += literal.len();
        Ok(found)
    }

    /// Consume a string from its opening quote, returning whether it was valid.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn string(&mut self, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        self.at += 1;
        loop {
            let Some(byte) = self.peek(meter)? else {
                return Ok(false);
            };
            self.at += 1;
            match byte {
                b'"' => return Ok(true),
                b'\\' => {
                    let escape = self.peek(meter)?;
                    self.at += 1;
                    match escape {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                        Some(b'u') => {
                            let digits = self.text.get(self.at..self.at + 4);
                            if !digits.is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) {
                                return Ok(false);
                            }
                            self.at += 4;
                        }
                        _ => return Ok(false),
                    }
                }
                0..=0x1f => return Ok(false),
                _ => {}
            }
        }
    }

    /// Consume a run of digits, returning whether there was at least one.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn digits(&mut self, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        let start = self.at;
        while self.peek(meter)?.is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        Ok(self.at > start)
    }

    /// Consume a number, returning whether it was valid.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn number(&mut self, meter: &mut Meter<'_>) -> Result<bool, HistoryError> {
        if self.peek(meter)? == Some(b'-') {
            self.at += 1;
        }
        if self.peek(meter)? == Some(b'0') {
            self.at += 1;
        } else if !self.digits(meter)? {
            return Ok(false);
        }
        if self.peek(meter)? == Some(b'.') {
            self.at += 1;
            if !self.digits(meter)? {
                return Ok(false);
            }
        }
        if let Some(b'e' | b'E') = self.peek(meter)? {
            self.at += 1;
            if let Some(b'+' | b'-') = self.peek(meter)? {
                self.at += 1;
            }
            return self.digits(meter);
        }
        Ok(true)
    }
}
