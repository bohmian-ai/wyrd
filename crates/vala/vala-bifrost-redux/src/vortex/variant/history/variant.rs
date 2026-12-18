//! Bounds-checked navigation of stored Parquet Variant bytes by exact byte range.
//!
//! History coding cuts recorded values out of a row and splices them back byte for byte, so it
//! needs the exact range of each object field and list element rather than decoded values. Every
//! read here is checked; malformed bytes yield `None`, which callers treat as an unsupported
//! value that keeps its canonical form.

use std::ops::Range;

/// Basic type of a primitive value.
const PRIMITIVE: u8 = 0;
/// Basic type of a short string.
const SHORT_STRING: u8 = 1;
/// Basic type of an object.
const OBJECT: u8 = 2;
/// Basic type of a list.
const LIST: u8 = 3;
/// Primitive type id of a long string.
const STRING: u8 = 16;

/// Read a little-endian unsigned integer of `width` bytes at `at`.
fn uint(bytes: &[u8], at: usize, width: usize) -> Option<usize> {
    let field = bytes.get(at..at.checked_add(width)?)?;
    let mut value = 0_usize;
    for byte in field.iter().rev() {
        value = value.checked_mul(256)? | usize::from(*byte);
    }
    Some(value)
}

/// Whether `value` starts with a list.
pub(super) fn is_list(value: &[u8]) -> bool {
    value.first().is_some_and(|header| header & 0b11 == LIST)
}

/// The dictionary of one row's Variant metadata.
#[derive(Clone, Copy, Debug)]
pub(super) struct Metadata<'m> {
    /// The metadata bytes.
    bytes: &'m [u8],
    /// Width of each dictionary offset.
    width: usize,
    /// Number of dictionary strings.
    size: usize,
}

impl<'m> Metadata<'m> {
    /// Parse version-1 metadata.
    pub(super) fn new(bytes: &'m [u8]) -> Option<Self> {
        let header = *bytes.first()?;
        if header & 0x0f != 1 {
            return None;
        }
        let width = usize::from(header >> 6) + 1;
        let size = uint(bytes, 1, width)?;
        Some(Self { bytes, width, size })
    }

    /// The dictionary string with `id`.
    pub(super) fn name(&self, id: usize) -> Option<&'m [u8]> {
        if id >= self.size {
            return None;
        }
        let offsets = 1 + self.width;
        let strings = offsets + (self.size + 1) * self.width;
        let start = uint(self.bytes, offsets + id * self.width, self.width)?;
        let end = uint(self.bytes, offsets + (id + 1) * self.width, self.width)?;
        self.bytes
            .get(strings.checked_add(start)?..strings.checked_add(end)?)
    }
}

/// The exact encoded length of the value starting at `value[0]`.
pub(super) fn value_len(value: &[u8]) -> Option<usize> {
    let header = *value.first()?;
    let len = match header & 0b11 {
        PRIMITIVE => {
            1 + match header >> 2 {
                0..=2 => 0,
                3 => 1,
                4 => 2,
                5 | 11 | 14 => 4,
                6 | 7 | 12 | 13 | 17..=19 => 8,
                8 => 5,
                9 => 9,
                10 => 17,
                15 | STRING => 4 + uint(value, 1, 4)?,
                20 => 16,
                _ => return None,
            }
        }
        SHORT_STRING => 1 + usize::from(header >> 2),
        _ => Container::new(value)?.len,
    };
    (len <= value.len()).then_some(len)
}

/// The UTF-8 payload range of the string that is exactly `value`.
pub(super) fn string(value: &[u8]) -> Option<Range<usize>> {
    let header = *value.first()?;
    let start = match header & 0b11 {
        SHORT_STRING => 1,
        PRIMITIVE if header >> 2 == STRING => 5,
        _ => return None,
    };
    if value_len(value)? != value.len() {
        return None;
    }
    std::str::from_utf8(&value[start..]).ok()?;
    Some(start..value.len())
}

/// The raw payload range of the binary primitive that is exactly `value`.
pub(super) fn binary(value: &[u8]) -> Option<Range<usize>> {
    let header = *value.first()?;
    if header & 0b11 != PRIMITIVE || (header >> 2) != 15 {
        return None;
    }
    if value_len(value)? != value.len() {
        return None;
    }
    Some(5..value.len())
}

/// The header layout of one object or list.
#[derive(Clone, Copy, Debug)]
pub(super) struct Container<'v> {
    /// The value bytes, starting at the header.
    bytes: &'v [u8],
    /// Whether this is an object.
    object: bool,
    /// Number of fields or elements.
    pub(super) count: usize,
    /// Width of each field id; zero for a list.
    id_width: usize,
    /// Start of the field ids.
    ids_at: usize,
    /// Width of each offset.
    offset_width: usize,
    /// Start of the offsets.
    offsets_at: usize,
    /// Start of the field values.
    values_at: usize,
    /// Exact encoded length of the whole container.
    len: usize,
}

impl<'v> Container<'v> {
    /// Parse the object or list header at `value[0]`.
    pub(super) fn new(value: &'v [u8]) -> Option<Self> {
        let header = *value.first()?;
        let value_header = header >> 2;
        let offset_width = usize::from(value_header & 0b11) + 1;
        let (object, id_width, large) = match header & 0b11 {
            OBJECT => (
                true,
                usize::from((value_header >> 2) & 0b11) + 1,
                (value_header >> 4) & 1 == 1,
            ),
            LIST => (false, 0, (value_header >> 2) & 1 == 1),
            _ => return None,
        };
        let count_width = if large { 4 } else { 1 };
        let count = uint(value, 1, count_width)?;
        let ids_at = 1 + count_width;
        let offsets_at = ids_at.checked_add(count.checked_mul(id_width)?)?;
        let values_at = offsets_at.checked_add(count.checked_add(1)?.checked_mul(offset_width)?)?;
        let len = values_at.checked_add(uint(
            value,
            offsets_at + count * offset_width,
            offset_width,
        )?)?;
        (len <= value.len()).then_some(Self {
            bytes: value,
            object,
            count,
            id_width,
            ids_at,
            offset_width,
            offsets_at,
            values_at,
            len,
        })
    }

    /// The object at `value[0]`.
    pub(super) fn object(value: &'v [u8]) -> Option<Self> {
        Self::new(value).filter(|container| container.object)
    }

    /// The list that is exactly `value`.
    pub(super) fn list(value: &'v [u8]) -> Option<Self> {
        Self::new(value).filter(|container| !container.object && container.len == value.len())
    }

    /// The start of the value of field or element `index`.
    fn value_start(&self, index: usize) -> Option<usize> {
        self.values_at.checked_add(uint(
            self.bytes,
            self.offsets_at + index * self.offset_width,
            self.offset_width,
        )?)
    }

    /// The dictionary id and exact value range of object field `index`.
    pub(super) fn field(&self, index: usize) -> Option<(usize, Range<usize>)> {
        if !self.object || index >= self.count {
            return None;
        }
        let id = uint(
            self.bytes,
            self.ids_at + index * self.id_width,
            self.id_width,
        )?;
        let start = self.value_start(index)?;
        let end = start.checked_add(value_len(self.bytes.get(start..self.len)?)?)?;
        Some((id, start..end))
    }

    /// The field id, for an object, and exact value range of field or element `index`.
    pub(super) fn child(&self, index: usize) -> Option<(Option<usize>, Range<usize>)> {
        if self.object {
            return self.field(index).map(|(id, range)| (Some(id), range));
        }
        if index >= self.count {
            return None;
        }
        let start = self.value_start(index)?;
        let end = start.checked_add(value_len(self.bytes.get(start..self.len)?)?)?;
        Some((None, start..end))
    }

    /// The exact value range of the field named `name`, if present.
    pub(super) fn find(&self, metadata: &Metadata<'_>, name: &[u8]) -> Option<Range<usize>> {
        (0..self.count).find_map(|index| {
            let (id, range) = self.field(index)?;
            (metadata.name(id)? == name).then_some(range)
        })
    }

    /// The range of list element `index` when elements are contiguous and exactly sized.
    ///
    /// Only that layout is reproduced by recomputing offsets from element lengths, so any other
    /// layout is unsupported.
    pub(super) fn element(&self, index: usize) -> Option<Range<usize>> {
        if self.object || index >= self.count {
            return None;
        }
        let start = self.value_start(index)?;
        let end = self.value_start(index + 1)?;
        let exact = value_len(self.bytes.get(start..end)?)? == end - start;
        ((index > 0 || start == self.values_at) && exact).then_some(start..end)
    }

    /// Header bytes before the first element of a list: header, count and offsets.
    pub(super) fn values_at(&self) -> usize {
        self.values_at
    }
}

#[cfg(test)]
mod tests {
    use parquet_variant::VariantBuilder;

    use super::{Container, Metadata, string, value_len};

    /// Field ranges and element ranges are exact sub-slices that re-read as the same values.
    #[test]
    fn exact_ranges_of_built_values() {
        let mut builder = VariantBuilder::new();
        let mut object = builder.new_object();
        object.insert("n", 7_i8);
        let mut list = object.new_list("items");
        list.append_value("short");
        list.append_value("x".repeat(80).as_str());
        list.finish();
        object.finish();
        let (metadata, value) = builder.finish();
        let metadata = Metadata::new(&metadata).expect("metadata");
        let outer = Container::object(&value).expect("object");
        assert_eq!(value_len(&value), Some(value.len()));
        let items = outer.find(&metadata, b"items").expect("items");
        let list = Container::list(&value[items.clone()]).expect("list");
        assert_eq!(list.count, 2);
        let short = list.element(0).expect("first");
        let long = list.element(1).expect("second");
        let first = &value[items.start + short.start..items.start + short.end];
        let second = &value[items.start + long.start..items.start + long.end];
        assert_eq!(&first[string(first).expect("short string")], b"short");
        assert_eq!(second[string(second).expect("long string")].len(), 80);
        assert!(outer.find(&metadata, b"absent").is_none());
    }
}
