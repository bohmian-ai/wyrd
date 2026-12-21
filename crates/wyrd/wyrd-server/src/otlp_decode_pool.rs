//! Borrowed attribute-pool decoder for OTLP protobuf wire bytes.

use bifrost_oracle::tables::signal::{AttributePool, PoolRange, PooledEntry, PooledValue};

use super::{WireFields, WireValue, protobuf_i64, text};

/// Pools one export's attribute entries and values straight from its wire.
///
/// A nested array or key/value list is pooled after the list holding it, so
/// every list stays contiguous: until [`Self::finish`] resolves it, its
/// placeholder range is its body's offsets in `wire`. Every method returns
/// `None` for wire the generated decoder must decide: a framing, wire-type,
/// or UTF-8 refusal, or an encoding protobuf merges.
#[derive(Debug)]
pub(crate) struct PoolDecoder<'a> {
    /// The whole export.
    wire: &'a [u8],
    /// The pool being filled.
    pool: AttributePool<'a>,
}

impl<'a> PoolDecoder<'a> {
    /// Starts an empty pool over `wire`, sized for `entries` key/value
    /// entries and `values` values.
    pub(crate) fn new(wire: &'a [u8], entries: usize, values: usize) -> Self {
        Self {
            wire,
            pool: AttributePool {
                entries: Vec::with_capacity(entries),
                values: Vec::with_capacity(values),
            },
        }
    }

    /// The number of entries pooled so far.
    pub(crate) fn entries(&self) -> usize {
        self.pool.entries.len()
    }

    /// Pools one top-level value, such as a log body, returning its position
    /// in [`AttributePool::values`].
    pub(crate) fn push_value(&mut self, bytes: &'a [u8]) -> Option<usize> {
        let value = self.value(bytes)?;
        self.pool.values.push(value);
        Some(self.pool.values.len() - 1)
    }

    /// Resolves every placeholder list and yields the finished pool.
    pub(crate) fn finish(mut self) -> Option<AttributePool<'a>> {
        self.resolve_nested()?;
        Some(self.pool)
    }

    /// Pools one key/value entry.
    pub(crate) fn entry(&mut self, bytes: &'a [u8]) -> Option<()> {
        let (mut key, mut value, mut values) = ("", None, 0_usize);
        let mut fields = WireFields::new(bytes);
        while let Some((tag, wire)) = fields.next().ok()? {
            match (tag, wire) {
                (1, WireValue::Bytes(body)) => key = text(body)?,
                (2, WireValue::Bytes(body)) => (value, values) = (Some(body), values + 1),
                (1 | 2, _) => return None,
                _ => {}
            }
        }
        let value = match (values, value) {
            (0, _) => PooledValue::Empty,
            (1, Some(body)) => self.value(body)?,
            _ => return None,
        };
        self.pool.entries.push(PooledEntry { key, value });
        Some(())
    }

    /// Reads one `AnyValue`, leaving a nested list as a placeholder.
    fn value(&self, bytes: &'a [u8]) -> Option<PooledValue<'a>> {
        let (mut only, mut oneofs) = (None, 0_usize);
        let mut fields = WireFields::new(bytes);
        while let Some((tag, value)) = fields.next().ok()? {
            if (1..=7).contains(&tag) {
                (only, oneofs) = (Some((tag, value)), oneofs + 1);
            }
        }
        let Some((tag, value)) = only else {
            return Some(PooledValue::Empty);
        };
        if oneofs > 1 {
            return None;
        }
        Some(match (tag, value) {
            (1, WireValue::Bytes(body)) => PooledValue::String(text(body)?),
            (2, WireValue::Varint(value)) => PooledValue::Bool(value != 0),
            (3, WireValue::Varint(value)) => PooledValue::Int(protobuf_i64(value)),
            (4, WireValue::Fixed64(value)) => PooledValue::Double(f64::from_bits(value)),
            (5, WireValue::Bytes(body)) => PooledValue::Array(self.wire_range(body)),
            (6, WireValue::Bytes(body)) => PooledValue::Kvlist(self.wire_range(body)),
            (7, WireValue::Bytes(body)) => PooledValue::Bytes(body),
            _ => return None,
        })
    }

    /// The offsets of `body`, a subslice of the export, in [`Self::wire`].
    fn wire_range(&self, body: &[u8]) -> PoolRange {
        let start = body.as_ptr().addr() - self.wire.as_ptr().addr();
        PoolRange {
            start,
            end: start + body.len(),
        }
    }

    /// Pools every placeholder list and points it at its items.
    ///
    /// One cursor per pool visits each value once; a list's items are
    /// appended behind the cursor, so their own placeholders are visited too.
    fn resolve_nested(&mut self) -> Option<()> {
        let (mut entry, mut item) = (0, 0);
        loop {
            if entry < self.pool.entries.len() {
                let value = self.resolve(self.pool.entries[entry].value)?;
                self.pool.entries[entry].value = value;
                entry += 1;
            } else if item < self.pool.values.len() {
                let value = self.resolve(self.pool.values[item])?;
                self.pool.values[item] = value;
                item += 1;
            } else {
                return Some(());
            }
        }
    }

    /// Pools a placeholder list's items; any other value is returned as is.
    fn resolve(&mut self, value: PooledValue<'a>) -> Option<PooledValue<'a>> {
        Some(match value {
            PooledValue::Array(body) => PooledValue::Array(self.array(body)?),
            PooledValue::Kvlist(body) => PooledValue::Kvlist(self.kvlist(body)?),
            other => other,
        })
    }

    /// Pools the items of the `ArrayValue` at `body` in the wire.
    fn array(&mut self, body: PoolRange) -> Option<PoolRange> {
        let start = self.pool.values.len();
        let mut fields = WireFields::new(&self.wire[body.start..body.end]);
        while let Some((tag, wire)) = fields.next().ok()? {
            match (tag, wire) {
                (1, WireValue::Bytes(item)) => {
                    let item = self.value(item)?;
                    self.pool.values.push(item);
                }
                (1, _) => return None,
                _ => {}
            }
        }
        Some(PoolRange {
            start,
            end: self.pool.values.len(),
        })
    }

    /// Pools the entries of the `KeyValueList` at `body` in the wire.
    fn kvlist(&mut self, body: PoolRange) -> Option<PoolRange> {
        let start = self.pool.entries.len();
        let mut fields = WireFields::new(&self.wire[body.start..body.end]);
        while let Some((tag, wire)) = fields.next().ok()? {
            match (tag, wire) {
                (1, WireValue::Bytes(entry)) => self.entry(entry)?,
                (1, _) => return None,
                _ => {}
            }
        }
        Some(self.range_from(start))
    }

    /// The pooled entries pushed since `start`.
    pub(crate) fn range_from(&self, start: usize) -> PoolRange {
        PoolRange {
            start,
            end: self.pool.entries.len(),
        }
    }
}
