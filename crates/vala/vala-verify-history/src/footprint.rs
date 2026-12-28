//! What encoded JSON occupies once decoded.
//!
//! A few encoded bytes can decode into far more memory: `1,` is one
//! [`Value`]. [`Footprint`] bounds that from the encoding alone, so it is
//! charged before anything is decoded or copied.

use std::io;

use serde::Serialize;
use serde_json::Value;
use wyrd_spec::verification::execution::Producer;
use wyrd_spec::verification::state::{
    AcceptedPublication, ControlRecord, InvocationRecord, RecordedApproval,
};

/// One element of an array.
const ELEMENT: u64 = size_of::<Value>() as u64;

/// One member of an object: its value, key and hash, and at most two buckets
/// of an index and a control byte.
const MEMBER: u64 = ELEMENT + (size_of::<String>() + 8 + 2 * (size_of::<usize>() + 1)) as u64;

/// The control bytes an object's table ends with.
const TABLE: u64 = 16;

/// The smallest allocation; a string rounds up to a whole number of them.
const SMALLEST: u64 = 16;

/// What a state adds for each fact beside the fact's own content: its row, in
/// a directory that at most doubles and exists twice while it grows.
const ROW: u64 = 3 * largest(&[
    size_of::<Value>(),
    size_of::<InvocationRecord>(),
    size_of::<Producer>(),
    size_of::<AcceptedPublication>(),
    size_of::<ControlRecord>(),
    size_of::<RecordedApproval>(),
]);

/// The largest of `sizes`.
const fn largest(sizes: &[usize]) -> u64 {
    let (mut largest, mut at) = (0, 0);
    while at < sizes.len() {
        if sizes[at] > largest {
            largest = sizes[at];
        }
        at += 1;
    }
    largest as u64
}

/// A scan of one JSON text, which keeps none of it.
///
/// Growing by doubling, `n` elements or members are allocated at most
/// `2 * n + 2` places, whatever the first allocation: four for the first and
/// two for each that follows.
#[derive(Debug, Clone, Copy, Default)]
pub struct Footprint {
    /// The encoded bytes.
    pub encoded: u64,
    /// The most the decoded value allocates.
    pub decoded: u64,
    /// Whether each open container is an object, the innermost lowest. No
    /// decodable text nests deeper than it holds.
    objects: u128,
    /// The bytes of the open string, if one is.
    string: Option<u64>,
    /// Whether the next byte of the open string is escaped.
    escaped: bool,
}

impl Footprint {
    /// What `item` encodes to and then occupies decoded.
    ///
    /// # Errors
    /// Returns the JSON error when it does not encode.
    pub fn of(item: &impl Serialize) -> Result<Self, serde_json::Error> {
        let mut scan = Self::default();
        serde_json::to_writer(&mut scan, item)?;
        scan.decoded += ROW;
        Ok(scan)
    }

    /// The most a map or growing list of `count` entries, each a `T`,
    /// allocates beside what the entries point to: one node before the first,
    /// and then places at least a third full, the ones it grows out of
    /// included. An empty one allocates nothing.
    #[must_use]
    pub const fn directory<T>(count: usize) -> u64 {
        if count == 0 {
            return 0;
        }
        ((12 + 3 * count) * size_of::<T>()) as u64
    }

    /// The most `item`, one encoded fact, occupies decoded.
    pub(crate) fn decoded(item: &[u8]) -> u64 {
        let mut scan = Self::default();
        scan.scan(item);
        scan.decoded + ROW
    }

    /// Continue with `bytes`.
    fn scan(&mut self, mut bytes: &[u8]) {
        self.encoded += bytes.len() as u64;
        while let Some((byte, rest)) = bytes.split_first() {
            bytes = if let Some(length) = self.string {
                self.text(length, bytes)
            } else {
                self.structure(*byte);
                rest
            };
        }
    }

    /// Count the nonempty `bytes` that belong to the open string, `length`
    /// bytes long so far, up to its next escape or end, and return the rest.
    fn text<'a>(&mut self, length: u64, bytes: &'a [u8]) -> &'a [u8] {
        if self.escaped {
            self.escaped = false;
            self.string = Some(length + 1);
            return &bytes[1..];
        }
        let special = |byte: &u8| matches!(byte, b'"' | b'\\');
        let plain = bytes.iter().position(special).unwrap_or(bytes.len());
        let length = length + plain as u64;
        self.string = Some(length);
        let Some((byte, rest)) = bytes[plain..].split_first() else {
            return &[];
        };
        if *byte == b'"' {
            self.decoded += length.next_multiple_of(SMALLEST);
            self.string = None;
        } else {
            self.escaped = true;
        }
        rest
    }

    /// Count `byte`, which is outside every string.
    fn structure(&mut self, byte: u8) {
        match byte {
            b'"' => self.string = Some(0),
            b'[' => {
                self.objects <<= 1;
                self.decoded += 4 * ELEMENT;
            }
            b'{' => {
                self.objects = self.objects << 1 | 1;
                self.decoded += 4 * MEMBER + TABLE;
            }
            b',' if self.objects & 1 == 1 => self.decoded += 2 * MEMBER,
            b',' => self.decoded += 2 * ELEMENT,
            b']' | b'}' => self.objects >>= 1,
            _ => {}
        }
    }
}

impl io::Write for Footprint {
    /// Scan `bytes`.
    ///
    /// # Errors
    /// Never fails.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.scan(bytes);
        Ok(bytes.len())
    }

    /// Nothing is held.
    ///
    /// # Errors
    /// Never fails.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::Footprint;

    /// What `value` allocates at least: the content and elements it holds,
    /// whatever its capacities are.
    fn held(value: &Value) -> u64 {
        let inner = match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.capacity() * size_of::<Value>(),
            Value::Object(members) => {
                let entry = size_of::<String>() + size_of::<Value>() + 2 * size_of::<usize>();
                members.keys().map(String::len).sum::<usize>() + members.len() * entry
            }
            _ => 0,
        } as u64;
        let nested: u64 = match value {
            Value::Array(items) => items.iter().map(held).sum(),
            Value::Object(members) => members.values().map(held).sum(),
            _ => 0,
        };
        inner + nested
    }

    /// A decoded value never holds more than its scan allows, and small
    /// integers are charged the many times larger memory they decode into.
    /// Punctuation inside a string is only its bytes, and the scan is the
    /// same however the text is cut.
    ///
    /// # Panics
    /// Panics when a value outgrows its scan, or text counts as structure.
    #[test]
    fn a_scan_bounds_what_is_decoded() {
        for length in [0, 1, 4, 5, 1_000, 29_127, 70_000] {
            for value in [
                Value::from(vec![1; length]),
                json!({ "a": vec![json!({ "b": "c" }); length] }),
                (0..length).map(|at| (at.to_string(), json!(at))).collect(),
            ] {
                let text = value.to_string();
                let scan = Footprint::of(&value).expect("it encodes");
                assert_eq!(scan.encoded, text.len() as u64);
                assert_eq!(scan.decoded, Footprint::decoded(text.as_bytes()));
                let decoded: Value = serde_json::from_str(&text).expect("it decodes");
                assert!(held(&decoded) <= scan.decoded, "{length}");
            }
        }
        let integers = Footprint::of(&vec![1; 100_000]).expect("it encodes");
        assert!(integers.decoded > 50 * integers.encoded, "{integers:?}");
        let text = Footprint::of(&r#"[{,",\"#.repeat(1_000)).expect("it encodes");
        assert!(text.decoded < 2 * text.encoded, "{text:?}");
    }
}
