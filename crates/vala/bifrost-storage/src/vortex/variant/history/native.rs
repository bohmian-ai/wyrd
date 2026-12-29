//! Bounded Variant decoding and its dictionary-independent canonical form.
//!
//! Interning must treat two native values as equal when only their field ids or offset widths
//! differ, so values are compared and stored as a token stream that spells names out:
//!
//! - a scalar or string is its original Variant bytes, so its exact type survives;
//! - an object is [`OBJECT`], a field count, then a name and a value per field in name order;
//! - an array is [`ARRAY`], an element count, then the elements;
//! - a name is zero and its text on first use, then one plus its order of first use;
//! - [`PART`], [`NATIVE_HOLE`] and [`JSON_HOLE`] stand for a value stored elsewhere.
//!
//! Counts, lengths and references are little-endian base-128 integers. Names are numbered per
//! stream, so a stream never depends on the row or element around it.

use std::cmp::Ordering;

use parquet_variant::{EMPTY_VARIANT_METADATA_BYTES, Variant};
use wyrd_spec::vala::api::VARIANT_MAX_DEPTH;

use super::budget::{BYTE_INTERVAL, Budget, Meter, Stop};
use super::frames::FrameWriter;
use super::{HistoryError, HistoryPart};

/// Token opening an object.
pub(super) const OBJECT: u8 = 0x02;
/// Token opening an array.
pub(super) const ARRAY: u8 = 0x03;
/// Token for a separately stored part, followed by its position in the element.
pub(super) const PART: u8 = 0x06;
/// Token for a shared native array, followed by its binding.
pub(super) const NATIVE_HOLE: u8 = 0x0a;
/// Token for a shared embedded JSON string, followed by its binding.
pub(super) const JSON_HOLE: u8 = 0x0e;

/// Header of a long Variant string.
pub(super) const LONG_STRING: u8 = 16 << 2;
/// Header of a Variant binary.
const BINARY: u8 = 15 << 2;
/// Longest string a short-string header can describe.
pub(super) const SHORT_STRING_MAX: usize = 63;
/// Bits in one word of the scratch that marks where fields start.
const WORD_BITS: usize = 64;
/// Encoded bytes of each fixed-width primitive type, header included, by type id. Zero marks
/// the variable-width types.
const PRIMITIVE_BYTES: [usize; 21] = [
    1, 1, 1, 2, 3, 5, 9, 9, 6, 10, 18, 5, 9, 9, 5, 0, 0, 9, 9, 9, 17,
];

/// Read `width` little-endian bytes at `at`.
fn little_endian(bytes: &[u8], at: usize, width: usize) -> Option<usize> {
    let field = bytes.get(at..at.checked_add(width)?)?;
    Some(
        field
            .iter()
            .rev()
            .fold(0, |value, byte| value << 8 | usize::from(*byte)),
    )
}

/// End and kind of the scalar or string at `at`, or `None` when its header is truncated, unknown
/// or belongs to a container.
pub(super) fn leaf(value: &[u8], at: usize) -> Option<(usize, Kind)> {
    let header = *value.get(at)?;
    let bits = usize::from(header >> 2);
    match header & 0b11 {
        0 if header == LONG_STRING || header == BINARY => {
            let text = at + 5;
            let end = text.checked_add(little_endian(value, at + 1, 4)?)?;
            let text = (header == LONG_STRING).then_some(text);
            Some((end, text.map_or(Kind::Scalar, Kind::Text)))
        }
        0 => Some((at + PRIMITIVE_BYTES.get(bits)?, Kind::Scalar)),
        1 => Some((at + 1 + bits, Kind::Text(at + 1))),
        _ => None,
    }
}

/// Whether Wyrd stores `scalar`: floats are finite, and the only decimals are the integers above
/// `i64::MAX` that fit a `u64`.
fn storable(scalar: &Variant<'_, '_>) -> bool {
    match scalar {
        Variant::Decimal4(_) | Variant::Decimal8(_) => false,
        Variant::Decimal16(decimal) => {
            decimal.scale() == 0
                && u64::try_from(decimal.integer())
                    .is_ok_and(|integer| i64::try_from(integer).is_err())
        }
        Variant::Float(float) => float.is_finite(),
        Variant::Double(double) => double.is_finite(),
        _ => true,
    }
}

/// One stored Variant value and where it came from.
#[derive(Clone, Copy)]
pub(super) struct Cell<'a> {
    /// Field-name dictionary bytes.
    pub(super) metadata: &'a [u8],
    /// Value bytes.
    pub(super) value: &'a [u8],
    /// Field the row's column belongs to.
    pub(super) field_id: i32,
    /// Input row.
    pub(super) row: usize,
}

impl Cell<'_> {
    /// The failure for undecodable bytes in this cell.
    fn invalid(&self) -> HistoryError {
        HistoryError::InvalidVariant {
            field_id: self.field_id,
            row: self.row,
        }
    }
}

/// The elements of one array or object, as offsets into its cell's value bytes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Container {
    /// Elements or fields.
    pub(super) count: usize,
    /// Bytes per field id, zero for an array.
    id_width: usize,
    /// Bytes per child offset.
    offset_width: usize,
    /// First field id.
    ids: usize,
    /// First child offset.
    offsets: usize,
    /// First child byte.
    values: usize,
}

/// One value, located but not descended into.
#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    /// A null, boolean, number, time, UUID or binary.
    Scalar,
    /// A string whose text starts here.
    Text(usize),
    /// An array.
    List(Container),
    /// An object.
    Object(Container),
}

/// The extent and shape of one value.
#[derive(Clone, Copy, Debug)]
pub(super) struct Node {
    /// First byte.
    pub(super) at: usize,
    /// One past the last byte.
    pub(super) end: usize,
    /// What it holds.
    pub(super) kind: Kind,
}

/// A cell whose dictionary has been checked, so names and nodes can be read from it.
#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    /// The cell read.
    pub(super) cell: Cell<'a>,
    /// Dictionary entries.
    names: usize,
    /// Bytes per dictionary offset.
    width: usize,
}

impl<'a> Source<'a> {
    /// Read the dictionary header of `cell`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when the header or its offsets are truncated.
    pub(super) fn new(cell: Cell<'a>) -> Result<Self, HistoryError> {
        let header = *cell.metadata.first().ok_or_else(|| cell.invalid())?;
        let width = usize::from(header >> 6) + 1;
        let names = little_endian(cell.metadata, 1, width).ok_or_else(|| cell.invalid())?;
        let source = Self { cell, names, width };
        if header & 0x0f != 1 || source.text_start() > cell.metadata.len() {
            return Err(cell.invalid());
        }
        Ok(source)
    }

    /// First byte of the dictionary's text.
    fn text_start(&self) -> usize {
        1 + self.width * (self.names + 2)
    }

    /// Offset of dictionary entry `id` in the dictionary's text.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] past the last entry.
    fn name_offset(&self, id: usize) -> Result<usize, HistoryError> {
        little_endian(self.cell.metadata, 1 + self.width * (id + 1), self.width)
            .filter(|_| id <= self.names)
            .ok_or_else(|| self.cell.invalid())
    }

    /// The text of dictionary entry `id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when the entry is out of range.
    fn name(&self, id: usize) -> Result<&'a [u8], HistoryError> {
        if id >= self.names {
            return Err(self.cell.invalid());
        }
        self.cell.metadata[self.text_start()..]
            .get(self.name_offset(id)?..self.name_offset(id + 1)?)
            .ok_or_else(|| self.cell.invalid())
    }

    /// Shape of the value starting at `at`, which must end by `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when the value does not fit or has no known
    /// type.
    pub(super) fn node(&self, at: usize, limit: usize) -> Result<Node, HistoryError> {
        self.shape(at)
            .filter(|node| node.end <= limit && limit <= self.cell.value.len())
            .ok_or_else(|| self.cell.invalid())
    }

    /// The whole value.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::node`].
    pub(super) fn root(&self) -> Result<Node, HistoryError> {
        self.node(0, self.cell.value.len())
    }

    /// Decode the header at `at`.
    fn shape(&self, at: usize) -> Option<Node> {
        let value = self.cell.value;
        let header = *value.get(at)?;
        let bits = header >> 2;
        if header & 0b11 < 2 {
            let (end, kind) = leaf(value, at)?;
            return Some(Node { at, end, kind });
        }
        let object = header & 0b11 == 2;
        let large = bits & if object { 0b1_0000 } else { 0b100 } != 0;
        let count_width = if large { 4 } else { 1 };
        let count = little_endian(value, at + 1, count_width)?;
        let offset_width = usize::from(bits & 0b11) + 1;
        let id_width = if object {
            usize::from(bits >> 2 & 0b11) + 1
        } else {
            0
        };
        let ids = at + 1 + count_width;
        let offsets = ids + count * id_width;
        let container = Container {
            count,
            id_width,
            offset_width,
            ids,
            offsets,
            values: offsets + (count + 1) * offset_width,
        };
        let bytes = little_endian(value, offsets + count * offset_width, offset_width)?;
        Some(Node {
            at,
            end: container.values + bytes,
            kind: if object {
                Kind::Object(container)
            } else {
                Kind::List(container)
            },
        })
    }

    /// Child `index` of the container at `parent`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when the child leaves the container.
    pub(super) fn child(
        &self,
        parent: &Node,
        container: &Container,
        index: usize,
    ) -> Result<Node, HistoryError> {
        let start = little_endian(
            self.cell.value,
            container.offsets + index * container.offset_width,
            container.offset_width,
        )
        .ok_or_else(|| self.cell.invalid())?;
        self.node(container.values + start, parent.end)
    }

    /// Dictionary id of field `index`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when the id is truncated.
    fn field(&self, container: &Container, index: usize) -> Result<usize, HistoryError> {
        little_endian(
            self.cell.value,
            container.ids + index * container.id_width,
            container.id_width,
        )
        .ok_or_else(|| self.cell.invalid())
    }

    /// Check the whole cell and return how many object fields it has.
    ///
    /// Everything a later walk relies on is established here: names are UTF-8 and in order,
    /// strings are UTF-8, scalars are ones the Variant library accepts and numbers ones Wyrd
    /// stores, children stay inside their parents without overlapping, and nesting is within
    /// [`VARIANT_MAX_DEPTH`].
    ///
    /// `starts` is scratch with one bit per value byte, charged to `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the scratch does not fit, and [`Stop::Fail`] with
    /// [`HistoryError::InvalidVariant`] for any violation and [`HistoryError::Cancelled`] on
    /// cancellation.
    pub(super) fn validate(
        &self,
        starts: &mut Vec<u64>,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<usize, Stop> {
        let text = &self.cell.metadata[self.text_start()..];
        let end = self.name_offset(self.names)?;
        let text = text.get(..end).ok_or_else(|| self.cell.invalid())?;
        self.utf8(text, meter)?;
        let sorted = self.cell.metadata[0] & 0x10 != 0;
        for id in 0..self.names {
            meter.entries(1)?;
            let name = self.name(id)?;
            // Bytes 0b10xx_xxxx continue a character, so no name may begin with one.
            if name.first().is_some_and(|byte| byte & 0xc0 == 0x80)
                || (sorted && id > 0 && meter.compare(self.name(id - 1)?, name)? != Ordering::Less)
            {
                return Err(self.cell.invalid().into());
            }
        }
        starts.clear();
        budget.fill(starts, self.cell.value.len().div_ceil(WORD_BITS), 0, meter)?;
        let mut fields = 0;
        self.validate_node(&self.root()?, 0, &mut fields, starts, meter)?;
        Ok(fields)
    }

    /// Check that no two fields of the object at `parent` claim the same bytes.
    ///
    /// Field values may be stored in any order, so every start is marked in `starts` and no
    /// field may then hold the start of another. This also keeps a hostile value from describing
    /// a tree larger than itself. `starts` is all zero before and after.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when two fields overlap and
    /// [`HistoryError::Cancelled`] on cancellation.
    fn disjoint(
        &self,
        parent: &Node,
        container: &Container,
        starts: &mut [u64],
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        for index in 0..container.count {
            meter.entries(1)?;
            let at = self.child(parent, container, index)?.at;
            let bit = 1 << (at % WORD_BITS);
            if starts[at / WORD_BITS] & bit != 0 {
                return Err(self.cell.invalid());
            }
            starts[at / WORD_BITS] |= bit;
        }
        for index in 0..container.count {
            meter.entries(1)?;
            let child = self.child(parent, container, index)?;
            let after = child.at + 1;
            let words = after / WORD_BITS..child.end.div_ceil(WORD_BITS);
            for (word, marks) in words.clone().zip(&starts[words]) {
                meter.entries(1)?;
                let mut inside = *marks;
                if word == after / WORD_BITS {
                    inside &= u64::MAX << (after % WORD_BITS);
                }
                if word == child.end / WORD_BITS {
                    inside &= !(u64::MAX << (child.end % WORD_BITS));
                }
                if inside != 0 {
                    return Err(self.cell.invalid());
                }
            }
        }
        for index in 0..container.count {
            meter.entries(1)?;
            starts[self.child(parent, container, index)?.at / WORD_BITS] = 0;
        }
        Ok(())
    }

    /// Check `node` and everything below it, adding its object fields to `fields`.
    ///
    /// `starts` is the zeroed scratch of [`Self::disjoint`].
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::validate`].
    fn validate_node(
        &self,
        node: &Node,
        depth: u32,
        fields: &mut usize,
        starts: &mut [u64],
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        meter.entries(1)?;
        let bytes = &self.cell.value[node.at..node.end];
        let (container, object) = match &node.kind {
            Kind::Text(text) => return self.utf8(&self.cell.value[*text..node.end], meter),
            // A binary has no invalid content; its bounds are already checked.
            Kind::Scalar if bytes[0] == BINARY => return Ok(()),
            Kind::Scalar => {
                return Variant::try_new(EMPTY_VARIANT_METADATA_BYTES, bytes)
                    .ok()
                    .filter(storable)
                    .map(drop)
                    .ok_or_else(|| self.cell.invalid());
            }
            Kind::List(container) => (container, false),
            Kind::Object(container) => (container, true),
        };
        if depth >= VARIANT_MAX_DEPTH {
            return Err(self.cell.invalid());
        }
        if object {
            self.disjoint(node, container, starts, meter)?;
        }
        let mut previous: Option<Node> = None;
        for index in 0..container.count {
            let child = self.child(node, container, index)?;
            if object {
                *fields += 1;
                let name = self.name(self.field(container, index)?)?;
                if index > 0 {
                    let before = self.name(self.field(container, index - 1)?)?;
                    if meter.compare(before, name)? != Ordering::Less {
                        return Err(self.cell.invalid());
                    }
                }
            } else if previous.is_some_and(|previous| child.at < previous.end) {
                return Err(self.cell.invalid());
            }
            self.validate_node(&child, depth + 1, fields, starts, meter)?;
            previous = Some(child);
        }
        Ok(())
    }

    /// Check that `bytes` are UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidVariant`] when they are not and
    /// [`HistoryError::Cancelled`] on cancellation.
    fn utf8(&self, mut bytes: &[u8], meter: &mut Meter<'_>) -> Result<(), HistoryError> {
        while !bytes.is_empty() {
            let chunk = &bytes[..bytes.len().min(BYTE_INTERVAL)];
            meter.bytes(chunk.len())?;
            let valid = match std::str::from_utf8(chunk) {
                Ok(_) => chunk.len(),
                // A character cut by the chunk boundary is checked with the next chunk.
                Err(error) if error.error_len().is_none() && chunk.len() < bytes.len() => {
                    error.valid_up_to()
                }
                Err(_) => return Err(self.cell.invalid()),
            };
            bytes = &bytes[valid..];
        }
        Ok(())
    }

    /// Follow literal object keys from the root of a validated cell.
    ///
    /// Returns `None` when a key is absent or a step is not an object.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn find(
        &self,
        path: &[String],
        meter: &mut Meter<'_>,
    ) -> Result<Option<Node>, HistoryError> {
        let mut node = self.root()?;
        for key in path {
            let Kind::Object(container) = node.kind else {
                return Ok(None);
            };
            let (mut low, mut high) = (0, container.count);
            let mut found = None;
            while low < high {
                meter.entries(1)?;
                let middle = low + (high - low) / 2;
                let name = self.name(self.field(&container, middle)?)?;
                match meter.compare(name, key.as_bytes())? {
                    Ordering::Less => low = middle + 1,
                    Ordering::Greater => high = middle,
                    Ordering::Equal => {
                        found = Some(middle);
                        break;
                    }
                }
            }
            let Some(index) = found else {
                return Ok(None);
            };
            node = self.child(&node, &container, index)?;
        }
        Ok(Some(node))
    }
}

/// Destination of canonical bytes.
pub(super) trait Sink {
    /// Append `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when they do not fit and [`Stop::Fail`] on cancellation.
    fn put(&mut self, bytes: &[u8], meter: &mut Meter<'_>) -> Result<(), Stop>;
}

impl Sink for FrameWriter<'_> {
    /// Append `bytes` to the frames.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`FrameWriter::put`].
    fn put(&mut self, bytes: &[u8], meter: &mut Meter<'_>) -> Result<(), Stop> {
        FrameWriter::put(self, bytes, meter)
    }
}

/// A growing buffer and the budget it is charged to.
pub(super) struct Growing<'a> {
    /// Destination.
    pub(super) out: &'a mut Vec<u8>,
    /// Budget charged as it grows.
    pub(super) budget: &'a mut Budget,
}

impl Sink for Growing<'_> {
    /// Append `bytes` to the buffer.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Budget::append`].
    fn put(&mut self, bytes: &[u8], meter: &mut Meter<'_>) -> Result<(), Stop> {
        self.budget.append(self.out, bytes, meter)
    }
}

/// Append `value` as a little-endian base-128 integer.
///
/// # Errors
///
/// Returns the errors of [`Sink::put`].
pub(super) fn put_number(
    sink: &mut impl Sink,
    mut value: usize,
    meter: &mut Meter<'_>,
) -> Result<(), Stop> {
    let mut bytes = [0; 10];
    let mut len = 0;
    loop {
        let low = u8::try_from(value & 0x7f).unwrap_or(0);
        value >>= 7;
        bytes[len] = if value == 0 { low } else { low | 0x80 };
        len += 1;
        if value == 0 {
            return sink.put(&bytes[..len], meter);
        }
    }
}

/// One shared array left out of a row's residual.
#[derive(Clone, Copy, Debug)]
pub(super) struct Hole {
    /// First byte of the array in the cell's value.
    pub(super) at: usize,
    /// Declared binding.
    pub(super) binding: usize,
}

/// Values a canonical stream refers to instead of containing.
#[derive(Clone, Copy)]
pub(super) enum Cuts<'a> {
    /// Supplied parts of one element, ordered by source position.
    Parts(&'a [HistoryPart]),
    /// Shared arrays of one row.
    Holes(&'a [Hole]),
}

/// Writes canonical streams of one validated cell.
pub(super) struct Canonical<'a, 's> {
    /// The cell read.
    source: Source<'a>,
    /// Stream and order of each dictionary entry's latest first use.
    seen: &'s mut Vec<(u32, u32)>,
    /// The stream being written.
    stream: u32,
    /// Distinct names in it so far.
    names: u32,
    /// Parts matched in it so far.
    matched: usize,
}

impl<'a, 's> Canonical<'a, 's> {
    /// Prepare to write streams of `source`, reusing `seen` as scratch.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the scratch cannot hold the dictionary and [`Stop::Fail`] on
    /// cancellation.
    pub(super) fn new(
        source: Source<'a>,
        seen: &'s mut Vec<(u32, u32)>,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Stop> {
        seen.clear();
        budget.fill(seen, source.names, (0, 0), meter)?;
        Ok(Self {
            source,
            seen,
            stream: 0,
            names: 0,
            matched: 0,
        })
    }

    /// Write `node` as one stream, leaving out `cuts`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the sink is full, and [`Stop::Fail`] on cancellation or when
    /// a supplied part is not exactly one nested value.
    pub(super) fn write(
        &mut self,
        node: &Node,
        cuts: Cuts<'_>,
        sink: &mut impl Sink,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        self.stream = self.stream.checked_add(1).ok_or(Stop::Full)?;
        self.names = 0;
        self.matched = 0;
        self.value(node, cuts, sink, meter)?;
        match cuts {
            Cuts::Parts(parts) if parts.len() != self.matched => {
                Err(HistoryError::InvalidParts.into())
            }
            _ => Ok(()),
        }
    }

    /// Write one value of the current stream.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::write`].
    fn value(
        &mut self,
        node: &Node,
        cuts: Cuts<'_>,
        sink: &mut impl Sink,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        meter.entries(1)?;
        if let Some((token, reference)) = self.cut(node, cuts, meter)? {
            sink.put(&[token], meter)?;
            return put_number(sink, reference, meter);
        }
        let (container, object) = match &node.kind {
            Kind::Scalar | Kind::Text(_) => {
                return sink.put(&self.source.cell.value[node.at..node.end], meter);
            }
            Kind::List(container) => (container, false),
            Kind::Object(container) => (container, true),
        };
        sink.put(&[if object { OBJECT } else { ARRAY }], meter)?;
        put_number(sink, container.count, meter)?;
        for index in 0..container.count {
            if object {
                self.name(self.source.field(container, index)?, sink, meter)?;
            }
            let child = self.source.child(node, container, index)?;
            self.value(&child, cuts, sink, meter)?;
        }
        Ok(())
    }

    /// The token and reference replacing `node`, if it is stored elsewhere.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidParts`] when a part starts here but is not this value and
    /// [`HistoryError::Cancelled`] on cancellation.
    fn cut(
        &mut self,
        node: &Node,
        cuts: Cuts<'_>,
        meter: &mut Meter<'_>,
    ) -> Result<Option<(u8, usize)>, HistoryError> {
        match cuts {
            Cuts::Parts(parts) => {
                let index = parts.partition_point(|part| part.range.start < node.at);
                // A part starting at a container's first byte may only be that container, so the
                // start alone identifies the value.
                let Some(part) = parts.get(index).filter(|part| part.range.start == node.at) else {
                    return Ok(None);
                };
                if part.range.end != node.end {
                    return Err(HistoryError::InvalidParts);
                }
                self.matched += 1;
                Ok(Some((PART, index)))
            }
            Cuts::Holes(holes) => {
                let token = match node.kind {
                    Kind::Text(_) => JSON_HOLE,
                    _ => NATIVE_HOLE,
                };
                for hole in holes {
                    meter.entries(1)?;
                    if hole.at == node.at {
                        return Ok(Some((token, hole.binding)));
                    }
                }
                Ok(None)
            }
        }
    }

    /// Write the field name `id`.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::write`].
    fn name(&mut self, id: usize, sink: &mut impl Sink, meter: &mut Meter<'_>) -> Result<(), Stop> {
        let name = self.source.name(id)?;
        let (stream, order) = self.seen[id];
        if stream == self.stream {
            return put_number(sink, order as usize + 1, meter);
        }
        self.seen[id] = (self.stream, self.names);
        self.names += 1;
        put_number(sink, 0, meter)?;
        put_number(sink, name.len(), meter)?;
        sink.put(name, meter)
    }
}
