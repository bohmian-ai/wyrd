//! Borrowed views over the attribute, resource, and scope parts every `OTLP`
//! signal shares.
//!
//! A decoder fills an [`AttributePool`] straight from the request bytes, and
//! an already generated message is read through the same [`Attributes`] and
//! [`ValueRef`] handles, so a consumer handles both sources with one
//! implementation.

use std::borrow::Cow;
use std::ops::Range;

use super::common::v1::any_value::Value;
use super::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use super::resource::v1::Resource;

/// Positions `start..end` of one list in an [`AttributePool`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolRange {
    /// First position.
    pub start: usize,
    /// One past the last position.
    pub end: usize,
}

/// One `OTLP` value stored in an [`AttributePool`], borrowing its text and
/// bytes from the request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PooledValue<'a> {
    /// An absent or unset value.
    Empty,
    /// A string value.
    String(&'a str),
    /// A boolean value.
    Bool(bool),
    /// A signed integer value.
    Int(i64),
    /// A double value.
    Double(f64),
    /// A bytes value.
    Bytes(&'a [u8]),
    /// An array whose items are [`AttributePool::values`] in this range.
    Array(PoolRange),
    /// A key/value list whose entries are [`AttributePool::entries`] in this
    /// range.
    Kvlist(PoolRange),
}

/// One `OTLP` key/value entry stored in an [`AttributePool`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PooledEntry<'a> {
    /// The entry key.
    pub key: &'a str,
    /// The entry value.
    pub value: PooledValue<'a>,
}

/// Every attribute entry and array item of one borrowed `OTLP` request,
/// flattened into two vectors.
///
/// A decoder that borrows its request appends here instead of building the
/// generated message tree, so a whole request's attributes take two
/// allocations. Each list occupies a contiguous [`PoolRange`]; nested lists
/// are referenced by range.
#[derive(Debug, Default)]
pub struct AttributePool<'a> {
    /// Key/value entries of every attribute list and key/value list.
    pub entries: Vec<PooledEntry<'a>>,
    /// Items of every array value.
    pub values: Vec<PooledValue<'a>>,
}

impl<'a> AttributePool<'a> {
    /// The pooled attribute list at `range`.
    #[must_use]
    pub fn attributes(&self, range: PoolRange) -> Attributes<'_> {
        Attributes::Pooled(self, range)
    }

    /// Read one attribute list of an input this pool belongs to.
    #[must_use]
    pub fn list(&self, list: AttributeList<'a>) -> Attributes<'_> {
        match list {
            AttributeList::Generated(entries) => Attributes::Generated(entries),
            AttributeList::Pooled(range) => self.attributes(range),
        }
    }

    /// Read the pooled value at `index` of [`Self::values`].
    ///
    /// # Panics
    ///
    /// Panics when `index` is not below the length of [`Self::values`].
    #[must_use]
    pub fn value(&self, index: usize) -> ValueRef<'_> {
        ValueRef::pooled(self, self.values[index])
    }
}

/// One attribute list of a flattened `OTLP` input, by source.
#[derive(Debug, Clone, Copy)]
pub enum AttributeList<'a> {
    /// A generated message's entries.
    Generated(&'a [KeyValue]),
    /// Entries of the input's [`AttributePool`].
    Pooled(PoolRange),
}

/// One resource group of a flattened `OTLP` input.
///
/// The resource itself is decoded once per group, so a wire decoder owns it
/// and a generated input borrows it.
#[derive(Debug)]
pub struct ResourceInput<'a> {
    /// The group's resource, when present.
    pub resource: Option<Cow<'a, Resource>>,
    /// The group's schema URL.
    pub schema_url: &'a str,
    /// The group's scope groups, as positions in the input's scope list.
    pub scopes: Range<usize>,
}

/// One scope group of a flattened `OTLP` input.
#[derive(Debug)]
pub struct ScopeInput<'a> {
    /// The group's instrumentation scope, when present.
    pub scope: Option<Cow<'a, InstrumentationScope>>,
    /// The group's schema URL.
    pub schema_url: &'a str,
    /// The group's records (spans or log records), as positions in the
    /// input's record list.
    pub records: Range<usize>,
}

/// One `OTLP` attribute collection, borrowed from either a generated message
/// or an [`AttributePool`].
///
/// A consumer reads collections through this handle, so a decoded request and
/// a borrowed one are handled by one implementation.
#[derive(Debug, Clone, Copy)]
pub enum Attributes<'a> {
    /// Entries of a generated message.
    Generated(&'a [KeyValue]),
    /// Entries of a borrowed request's pool.
    Pooled(&'a AttributePool<'a>, PoolRange),
}

/// One attribute entry read through [`Attributes`].
#[derive(Debug, Clone, Copy)]
pub struct Attribute<'a> {
    /// The entry key.
    pub key: &'a str,
    /// The entry value; [`ValueRef::Empty`] when absent or unset.
    pub value: ValueRef<'a>,
}

/// One `OTLP` value read through [`Attributes`] or [`Values`].
#[derive(Debug, Clone, Copy)]
pub enum ValueRef<'a> {
    /// An absent or unset value.
    Empty,
    /// A string value.
    String(&'a str),
    /// A boolean value.
    Bool(bool),
    /// A signed integer value.
    Int(i64),
    /// A double value.
    Double(f64),
    /// A bytes value.
    Bytes(&'a [u8]),
    /// An array value.
    Array(Values<'a>),
    /// A key/value list value.
    Kvlist(Attributes<'a>),
}

/// The items of one `OTLP` array value.
#[derive(Debug, Clone, Copy)]
pub enum Values<'a> {
    /// Items of a generated message.
    Generated(&'a [AnyValue]),
    /// Items of a borrowed request's pool.
    Pooled(&'a AttributePool<'a>, PoolRange),
}

impl<'a> Attributes<'a> {
    /// The number of entries, duplicates included.
    #[must_use]
    pub fn len(self) -> usize {
        match self {
            Self::Generated(entries) => entries.len(),
            Self::Pooled(_, range) => range.end - range.start,
        }
    }

    /// Whether the collection has no entries.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The entry at `index`.
    ///
    /// # Panics
    ///
    /// Panics when `index` is not below [`Self::len`].
    #[must_use]
    pub fn get(self, index: usize) -> Attribute<'a> {
        match self {
            Self::Generated(entries) => {
                let entry = &entries[index];
                Attribute {
                    key: &entry.key,
                    value: entry.value.as_ref().map_or(ValueRef::Empty, ValueRef::of),
                }
            }
            Self::Pooled(pool, range) => {
                let entry = &pool.entries[range.start..range.end][index];
                Attribute {
                    key: entry.key,
                    value: ValueRef::pooled(pool, entry.value),
                }
            }
        }
    }

    /// The entries in request order.
    pub fn iter(self) -> impl DoubleEndedIterator<Item = Attribute<'a>> + ExactSizeIterator {
        (0..self.len()).map(move |index| self.get(index))
    }
}

impl<'a> From<&'a [KeyValue]> for Attributes<'a> {
    fn from(entries: &'a [KeyValue]) -> Self {
        Self::Generated(entries)
    }
}

impl<'a> From<&'a Vec<KeyValue>> for Attributes<'a> {
    fn from(entries: &'a Vec<KeyValue>) -> Self {
        Self::Generated(entries)
    }
}

impl<'a, const N: usize> From<&'a [KeyValue; N]> for Attributes<'a> {
    fn from(entries: &'a [KeyValue; N]) -> Self {
        Self::Generated(entries)
    }
}

impl<'a> Values<'a> {
    /// The number of items.
    #[must_use]
    pub fn len(self) -> usize {
        match self {
            Self::Generated(items) => items.len(),
            Self::Pooled(_, range) => range.end - range.start,
        }
    }

    /// Whether the array has no items.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The items in request order.
    pub fn iter(self) -> impl Iterator<Item = ValueRef<'a>> {
        (0..self.len()).map(move |index| match self {
            Self::Generated(items) => ValueRef::of(&items[index]),
            Self::Pooled(pool, range) => ValueRef::pooled(pool, pool.values[range.start + index]),
        })
    }
}

impl<'a> ValueRef<'a> {
    /// Read one generated value.
    #[must_use]
    pub fn of(value: &'a AnyValue) -> Self {
        match &value.value {
            None => Self::Empty,
            Some(Value::StringValue(text)) => Self::String(text),
            Some(Value::BoolValue(flag)) => Self::Bool(*flag),
            Some(Value::IntValue(number)) => Self::Int(*number),
            Some(Value::DoubleValue(number)) => Self::Double(*number),
            Some(Value::BytesValue(bytes)) => Self::Bytes(bytes),
            Some(Value::ArrayValue(array)) => Self::Array(Values::Generated(&array.values)),
            Some(Value::KvlistValue(list)) => Self::Kvlist(Attributes::Generated(&list.values)),
        }
    }

    /// Read one pooled value of `pool`.
    fn pooled(pool: &'a AttributePool<'a>, value: PooledValue<'a>) -> Self {
        match value {
            PooledValue::Empty => Self::Empty,
            PooledValue::String(text) => Self::String(text),
            PooledValue::Bool(flag) => Self::Bool(flag),
            PooledValue::Int(number) => Self::Int(number),
            PooledValue::Double(number) => Self::Double(number),
            PooledValue::Bytes(bytes) => Self::Bytes(bytes),
            PooledValue::Array(range) => Self::Array(Values::Pooled(pool, range)),
            PooledValue::Kvlist(range) => Self::Kvlist(Attributes::Pooled(pool, range)),
        }
    }
}
