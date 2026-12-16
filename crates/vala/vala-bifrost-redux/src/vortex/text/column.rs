//! The selected Arrow text column of a bound batch.

use arrow::array::{Array, LargeStringArray, StringArray, StringViewArray};
use arrow::record_batch::RecordBatch;

use super::error::SearchError;

/// One string column selected by field name or borrowed from distinct strings.
#[derive(Debug, Clone, Copy)]
pub(super) enum TextColumn<'a> {
    /// `Utf8` values.
    Utf8(&'a StringArray),
    /// `LargeUtf8` values.
    Large(&'a LargeStringArray),
    /// `Utf8View` values.
    View(&'a StringViewArray),
    /// Borrowed non-null UTF-8 values.
    Borrowed(&'a [&'a str]),
}

impl<'a> TextColumn<'a> {
    /// Wraps a borrowed slice of non-null UTF-8 values.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when `values.len()` exceeds `u32`
    /// coordinates.
    pub(super) fn from_strs(values: &'a [&'a str]) -> Result<Self, SearchError> {
        super::error::coordinate(values.len(), "rows")?;
        Ok(Self::Borrowed(values))
    }

    /// Selects the only field named `field` in `batch`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when no field or more than one field
    /// has the name, the column is not a string type, or its rows exceed
    /// `u32` coordinates.
    pub(super) fn resolve(batch: &'a RecordBatch, field: &str) -> Result<Self, SearchError> {
        let schema = batch.schema_ref();
        let mut named = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.name() == field)
            .map(|(index, _)| index);
        let index = named
            .next()
            .ok_or_else(|| SearchError::invalid(format!("no field named {field:?}")))?;
        if named.next().is_some() {
            return Err(SearchError::invalid(format!(
                "more than one field is named {field:?}"
            )));
        }
        let array = batch.column(index).as_any();
        let column = if let Some(values) = array.downcast_ref::<StringArray>() {
            Self::Utf8(values)
        } else if let Some(values) = array.downcast_ref::<LargeStringArray>() {
            Self::Large(values)
        } else if let Some(values) = array.downcast_ref::<StringViewArray>() {
            Self::View(values)
        } else {
            return Err(SearchError::invalid(format!(
                "field {field:?} is {}, not a string type",
                batch.column(index).data_type()
            )));
        };
        super::error::coordinate(column.len(), "rows")?;
        Ok(column)
    }

    /// Returns the number of rows.
    pub(super) fn len(self) -> usize {
        match self {
            Self::Utf8(values) => values.len(),
            Self::Large(values) => values.len(),
            Self::View(values) => values.len(),
            Self::Borrowed(values) => values.len(),
        }
    }

    /// Returns the value of `row`, or `None` when it is null.
    pub(super) fn value(self, row: usize) -> Option<&'a str> {
        match self {
            Self::Utf8(values) => values.is_valid(row).then(|| values.value(row)),
            Self::Large(values) => values.is_valid(row).then(|| values.value(row)),
            Self::View(values) => values.is_valid(row).then(|| values.value(row)),
            Self::Borrowed(values) => Some(values[row]),
        }
    }
}
