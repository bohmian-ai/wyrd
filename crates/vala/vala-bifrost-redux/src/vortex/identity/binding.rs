//! Field bindings, single-dispatch typed traversal, and visibility masks.
//!
//! [`IdentityBinding`] binds an exact identifier lookup once to a field's
//! stable identity (optional `PARQUET:field_id` and column name), its
//! [`KeyShape`], and its [`ExtractionMode`] (scalar vs repeated struct field in
//! a list column). [`IdentityBinding::resolve_batch`] resolves column identity,
//! effective field IDs, ambiguity checks, and the concrete leaf/list types
//! **once** before entering any row loop.

use arrow::array::{
    Array, ArrayRef, BinaryArray, FixedSizeBinaryArray, GenericListArray, LargeStringArray,
    OffsetSizeTrait, StringArray, StringViewArray, StructArray,
};
use arrow::datatypes::{DataType, Field};
use arrow::record_batch::RecordBatch;

use super::error::{IdentityError, coordinate};
use super::work::{IdentityWork, WorkUnit};
use crate::tables::fields::PARQUET_FIELD_ID;

/// Physical key representation shared across exact identifier lookups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyShape {
    /// Fixed-width binary identifier of `width` bytes (for example, 16-byte trace IDs).
    FixedBinary(u32),
    /// Variable-length UTF-8 string identifier (for example, conversation IDs).
    Utf8,
}

impl KeyShape {
    /// Validates `key` against this shape and returns its canonical lookup bytes.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when a fixed-width key has the wrong
    /// byte length or a UTF-8 key is not valid UTF-8.
    pub fn validate_bytes(self, key: &[u8]) -> Result<&[u8], IdentityError> {
        match self {
            Self::FixedBinary(width) => {
                let expected = usize::try_from(width)
                    .map_err(|_| IdentityError::invalid("fixed binary width overflows usize"))?;
                if key.len() != expected {
                    return Err(IdentityError::invalid(format!(
                        "expected {expected}-byte key, got {} bytes",
                        key.len()
                    )));
                }
                Ok(key)
            }
            Self::Utf8 => {
                std::str::from_utf8(key)
                    .map_err(|_| IdentityError::invalid("UTF-8 key is not valid UTF-8"))?;
                Ok(key)
            }
        }
    }

    /// Validates `key` against this shape, metering variable-length UTF-8 validation
    /// cumulatively against `work` in `<= 4 KiB` chunks (`<= 64 KiB` check intervals).
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when a fixed-width key has the wrong
    /// byte length or a UTF-8 key is invalid, and propagates work interruptions
    /// across long UTF-8 keys.
    pub(super) fn validate_bytes_metered<'a>(
        self,
        key: &'a [u8],
        work: &mut IdentityWork,
    ) -> Result<&'a [u8], IdentityError> {
        match self {
            Self::FixedBinary(width) => {
                let expected = usize::try_from(width)
                    .map_err(|_| IdentityError::invalid("fixed binary width overflows usize"))?;
                if key.len() != expected {
                    return Err(IdentityError::invalid(format!(
                        "expected {expected}-byte key, got {} bytes",
                        key.len()
                    )));
                }
                Ok(key)
            }
            Self::Utf8 => {
                work.validate_utf8_chunked(key, false)?;
                Ok(key)
            }
        }
    }
}

/// How keys are extracted from a bound Arrow column.
///
/// Scalar extraction yields at most one key per row; repeated struct-field
/// extraction walks one list element per entry without mixing semantics.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExtractionMode {
    /// Scalar top-level column: each non-null row yields one key.
    Scalar,
    /// List of structs: each non-null list element yields one key from the
    /// named child field when both element and child value are non-null.
    RepeatedStructField {
        /// Child field name inside the list element struct.
        field_name: String,
        /// Optional positive `PARQUET:field_id` of the child field.
        field_id: Option<i32>,
    },
}

/// Caller-supplied binding from a physical Arrow field to exact key lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityBinding {
    /// Optional positive `PARQUET:field_id` of the top-level column.
    field_id: Option<i32>,
    /// Non-empty top-level column name.
    column_name: String,
    /// Key shape enforced for encoding, reopening, and lookup.
    key_shape: KeyShape,
    /// Scalar vs repeated extraction rule.
    extraction: ExtractionMode,
}

impl IdentityBinding {
    /// Binds a scalar identifier column.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when `column_name` is empty,
    /// `field_id` is non-positive, or `FixedBinary(0)` is requested.
    pub fn scalar(
        field_id: Option<i32>,
        column_name: impl Into<String>,
        key_shape: KeyShape,
    ) -> Result<Self, IdentityError> {
        Self::new(field_id, column_name, key_shape, ExtractionMode::Scalar)
    }

    /// Binds a repeated identifier field inside a list-of-structs column.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when any column/child name is empty,
    /// any `field_id` is non-positive, or `FixedBinary(0)` is requested.
    pub fn repeated_struct_field(
        field_id: Option<i32>,
        column_name: impl Into<String>,
        child_field_id: Option<i32>,
        child_field_name: impl Into<String>,
        key_shape: KeyShape,
    ) -> Result<Self, IdentityError> {
        let child_name = child_field_name.into();
        if child_name.is_empty() {
            return Err(IdentityError::invalid("child field name is empty"));
        }
        if matches!(child_field_id, Some(id) if id <= 0) {
            return Err(IdentityError::invalid("child field id must be positive"));
        }
        Self::new(
            field_id,
            column_name,
            key_shape,
            ExtractionMode::RepeatedStructField {
                field_name: child_name,
                field_id: child_field_id,
            },
        )
    }

    /// Validates and constructs an [`IdentityBinding`].
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when `column_name` is empty,
    /// `field_id` is non-positive, or `FixedBinary(0)` is requested.
    fn new(
        field_id: Option<i32>,
        column_name: impl Into<String>,
        key_shape: KeyShape,
        extraction: ExtractionMode,
    ) -> Result<Self, IdentityError> {
        let column_name = column_name.into();
        if column_name.is_empty() {
            return Err(IdentityError::invalid("column name is empty"));
        }
        if matches!(field_id, Some(id) if id <= 0) {
            return Err(IdentityError::invalid("column field id must be positive"));
        }
        if matches!(key_shape, KeyShape::FixedBinary(0)) {
            return Err(IdentityError::invalid(
                "fixed binary width must be positive",
            ));
        }
        Ok(Self {
            field_id,
            column_name,
            key_shape,
            extraction,
        })
    }

    /// Optional positive `PARQUET:field_id` of the bound column.
    #[must_use]
    pub const fn field_id(&self) -> Option<i32> {
        self.field_id
    }

    /// Name of the bound top-level column.
    #[must_use]
    pub fn column_name(&self) -> &str {
        &self.column_name
    }

    /// Key shape of the bound identifier.
    #[must_use]
    pub const fn key_shape(&self) -> KeyShape {
        self.key_shape
    }

    /// Extraction mode (scalar vs repeated struct field).
    #[must_use]
    pub const fn extraction(&self) -> &ExtractionMode {
        &self.extraction
    }

    /// Resolves the bound column once against `batch`, validating schema types,
    /// effective field IDs (preserving caller-supplied IDs on unstamped schemas),
    /// and rejecting duplicate or conflicting `PARQUET:field_id` metadata.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when the column or nested child is
    /// missing, duplicated, carries invalid, duplicate, or conflicting field
    /// IDs, has an incompatible Arrow type, or when `batch.num_rows()` exceeds
    /// `u32`.
    pub fn resolve_batch<'b>(
        &self,
        batch: &'b RecordBatch,
    ) -> Result<ResolvedKeyColumn<'b>, IdentityError> {
        coordinate(batch.num_rows(), "batch rows")?;
        let schema = batch.schema_ref();
        let resolved_top = resolve_field_identity(
            schema.fields(),
            self.field_id,
            &self.column_name,
            "top-level column",
        )?;
        let array = batch.column(resolved_top.index);

        let (traversal, effective_child_field_id) = match &self.extraction {
            ExtractionMode::Scalar => {
                let leaf = resolve_leaf_kind(array, self.key_shape)?;
                (ResolvedTraversal::Scalar(leaf), None)
            }
            ExtractionMode::RepeatedStructField {
                field_name,
                field_id,
            } => {
                let (repeated, effective_child_id) =
                    resolve_list_struct(array, *field_id, field_name, self.key_shape)?;
                (ResolvedTraversal::Repeated(repeated), effective_child_id)
            }
        };

        Ok(ResolvedKeyColumn {
            rows: batch.num_rows(),
            effective_field_id: resolved_top.effective_field_id,
            effective_child_field_id,
            key_shape: self.key_shape,
            traversal,
        })
    }
}

/// Resolved field slot and effective stable field ID.
struct ResolvedFieldSlot {
    /// Column or struct-child index in the parent field list.
    index: usize,
    /// Effective positive `PARQUET:field_id` from schema stamp or caller binding.
    effective_field_id: Option<i32>,
}

/// Parses optional `PARQUET:field_id` metadata on `field`, rejecting non-positive
/// or unparseable IDs.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `PARQUET:field_id` is malformed or
/// non-positive.
fn parse_optional_field_id(field: &Field, what: &str) -> Result<Option<i32>, IdentityError> {
    let Some(raw) = field.metadata().get(PARQUET_FIELD_ID) else {
        return Ok(None);
    };
    let parsed = raw
        .parse::<i32>()
        .map_err(|_| IdentityError::invalid(format!("invalid {PARQUET_FIELD_ID} on {what}")))?;
    if parsed <= 0 {
        return Err(IdentityError::invalid(format!(
            "{PARQUET_FIELD_ID} on {what} must be positive"
        )));
    }
    Ok(Some(parsed))
}

/// Resolves a single field index by `PARQUET:field_id` (when stamped) or by
/// unique `name`, rejecting any duplicate IDs across `fields` and preserving the
/// validated effective field ID (`physical.or(supplied)`).
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when any `PARQUET:field_id` in `fields`
/// is invalid or duplicated, when the target is missing or duplicated by name,
/// or when supplied and physical IDs disagree.
fn resolve_field_identity(
    fields: &[std::sync::Arc<Field>],
    supplied_id: Option<i32>,
    name: &str,
    what: &str,
) -> Result<ResolvedFieldSlot, IdentityError> {
    let mut any_stamped = false;
    let mut id_match: Option<usize> = None;

    for (idx, field) in fields.iter().enumerate() {
        if let Some(parsed) = parse_optional_field_id(field, what)? {
            any_stamped = true;
            for prev in &fields[..idx] {
                if parse_optional_field_id(prev, what)? == Some(parsed) {
                    return Err(IdentityError::invalid(format!(
                        "duplicate {PARQUET_FIELD_ID} {parsed} on {what}"
                    )));
                }
            }
            if supplied_id == Some(parsed) {
                id_match = Some(idx);
            }
        }
    }

    let index = if let (true, Some(target_id)) = (any_stamped, supplied_id) {
        id_match.ok_or_else(|| {
            IdentityError::invalid(format!(
                "{what} with {PARQUET_FIELD_ID} {target_id} not found"
            ))
        })?
    } else {
        let mut name_match = None;
        for (idx, field) in fields.iter().enumerate() {
            if field.name() == name {
                if name_match.is_some() {
                    return Err(IdentityError::invalid(format!(
                        "duplicate {what} named {name:?}"
                    )));
                }
                name_match = Some(idx);
            }
        }
        name_match
            .ok_or_else(|| IdentityError::invalid(format!("missing {what} named {name:?}")))?
    };

    let physical_id = parse_optional_field_id(&fields[index], what)?;
    if let (Some(expected), Some(actual)) = (supplied_id, physical_id)
        && expected != actual
    {
        return Err(IdentityError::invalid(format!(
            "{what} {name:?} has {PARQUET_FIELD_ID} {actual}, expected {expected}"
        )));
    }
    let effective_field_id = physical_id.or(supplied_id);
    if physical_id.is_none()
        && let Some(eff) = effective_field_id
    {
        for (idx, field) in fields.iter().enumerate() {
            if idx != index && parse_optional_field_id(field, what)? == Some(eff) {
                return Err(IdentityError::invalid(format!(
                    "effective {PARQUET_FIELD_ID} {eff} conflicts with another {what}"
                )));
            }
        }
    }

    Ok(ResolvedFieldSlot {
        index,
        effective_field_id,
    })
}

/// Sealed leaf reader used for monomorphized single-dispatch row traversal.
pub trait LeafReader<'a>: Copy {
    /// Returns the non-null key slice at `index`, or `None` when null.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds for the underlying Arrow array
    /// (`index >= len`). All internal callers validate row and offset bounds
    /// before invoking this method.
    fn key_at(self, index: usize) -> Option<&'a [u8]>;
}

impl<'a> LeafReader<'a> for &'a FixedSizeBinaryArray {
    #[inline]
    fn key_at(self, index: usize) -> Option<&'a [u8]> {
        self.is_valid(index).then(|| self.value(index))
    }
}

/// Validated `BinaryArray` storing fixed-width binary keys (such as Vortex
/// storage schema representations of `FixedSizeBinary`).
#[derive(Clone, Copy, Debug)]
pub struct FixedWidthBinaryReader<'a>(&'a BinaryArray);

impl<'a> LeafReader<'a> for FixedWidthBinaryReader<'a> {
    #[inline]
    fn key_at(self, index: usize) -> Option<&'a [u8]> {
        self.0.is_valid(index).then(|| self.0.value(index))
    }
}

impl<'a> LeafReader<'a> for &'a StringArray {
    #[inline]
    fn key_at(self, index: usize) -> Option<&'a [u8]> {
        self.is_valid(index).then(|| self.value(index).as_bytes())
    }
}

impl<'a> LeafReader<'a> for &'a LargeStringArray {
    #[inline]
    fn key_at(self, index: usize) -> Option<&'a [u8]> {
        self.is_valid(index).then(|| self.value(index).as_bytes())
    }
}

impl<'a> LeafReader<'a> for &'a StringViewArray {
    #[inline]
    fn key_at(self, index: usize) -> Option<&'a [u8]> {
        self.is_valid(index).then(|| self.value(index).as_bytes())
    }
}

/// Concrete typed leaf array chosen once at column resolution.
#[derive(Clone, Copy, Debug)]
enum ResolvedLeaf<'a> {
    /// Native `FixedSizeBinaryArray`.
    FixedSizeBinary(&'a FixedSizeBinaryArray),
    /// Fixed-width values carried in a `BinaryArray`.
    BinaryFixed(FixedWidthBinaryReader<'a>),
    /// `Utf8` string array.
    Utf8(&'a StringArray),
    /// `LargeUtf8` string array.
    LargeUtf8(&'a LargeStringArray),
    /// `Utf8View` string array.
    Utf8View(&'a StringViewArray),
}

/// Concrete typed list-of-structs representation chosen once at resolution.
#[derive(Clone, Copy, Debug)]
enum ResolvedRepeated<'a> {
    /// 32-bit offset `List<Struct<...>>`.
    List(&'a GenericListArray<i32>, &'a StructArray, ResolvedLeaf<'a>),
    /// 64-bit offset `LargeList<Struct<...>>`.
    LargeList(&'a GenericListArray<i64>, &'a StructArray, ResolvedLeaf<'a>),
}

/// Single-dispatch concrete traversal plan for a resolved column.
#[derive(Clone, Copy, Debug)]
enum ResolvedTraversal<'a> {
    /// Scalar column traversal.
    Scalar(ResolvedLeaf<'a>),
    /// Repeated list-of-structs traversal.
    Repeated(ResolvedRepeated<'a>),
}

/// Resolves an Arrow leaf array once against `key_shape`.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when the Arrow type mismatches
/// `key_shape` or any valid element of a `Binary` column has the wrong byte
/// width.
fn resolve_leaf_kind(
    array: &ArrayRef,
    key_shape: KeyShape,
) -> Result<ResolvedLeaf<'_>, IdentityError> {
    match key_shape {
        KeyShape::FixedBinary(width) => {
            let expected = usize::try_from(width)
                .map_err(|_| IdentityError::invalid("fixed binary width overflows usize"))?;
            if let Some(arr) = array.as_any().downcast_ref::<FixedSizeBinaryArray>() {
                if usize::try_from(arr.value_length()).ok() != Some(expected) {
                    return Err(IdentityError::invalid(format!(
                        "expected FixedSizeBinary({expected}), got FixedSizeBinary({})",
                        arr.value_length()
                    )));
                }
                Ok(ResolvedLeaf::FixedSizeBinary(arr))
            } else if let Some(arr) = array.as_any().downcast_ref::<BinaryArray>() {
                for idx in 0..arr.len() {
                    if arr.is_valid(idx) && arr.value(idx).len() != expected {
                        return Err(IdentityError::invalid(format!(
                            "binary key at element {idx} has {} bytes, expected {expected}",
                            arr.value(idx).len()
                        )));
                    }
                }
                Ok(ResolvedLeaf::BinaryFixed(FixedWidthBinaryReader(arr)))
            } else {
                Err(IdentityError::invalid(format!(
                    "expected FixedSizeBinary({expected}) or Binary, got {}",
                    array.data_type()
                )))
            }
        }
        KeyShape::Utf8 => {
            if let Some(arr) = array.as_any().downcast_ref::<StringArray>() {
                Ok(ResolvedLeaf::Utf8(arr))
            } else if let Some(arr) = array.as_any().downcast_ref::<LargeStringArray>() {
                Ok(ResolvedLeaf::LargeUtf8(arr))
            } else if let Some(arr) = array.as_any().downcast_ref::<StringViewArray>() {
                Ok(ResolvedLeaf::Utf8View(arr))
            } else {
                Err(IdentityError::invalid(format!(
                    "expected Utf8/LargeUtf8/Utf8View, got {}",
                    array.data_type()
                )))
            }
        }
    }
}

/// Resolves a `List<Struct<...>>` or `LargeList<Struct<...>>` child key field
/// once, validating types and child `PARQUET:field_id`.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when the column is not a list of structs,
/// the child field is missing, duplicated, or ambiguous, or the child type
/// mismatches `key_shape`.
fn resolve_list_struct<'a>(
    array: &'a ArrayRef,
    child_field_id: Option<i32>,
    child_field_name: &str,
    key_shape: KeyShape,
) -> Result<(ResolvedRepeated<'a>, Option<i32>), IdentityError> {
    let any = array.as_any();
    if let Some(list) = any.downcast_ref::<GenericListArray<i32>>() {
        let (struct_arr, leaf, eff_id) = resolve_struct_child(
            list.values(),
            list.data_type(),
            child_field_id,
            child_field_name,
            key_shape,
        )?;
        Ok((ResolvedRepeated::List(list, struct_arr, leaf), eff_id))
    } else if let Some(list) = any.downcast_ref::<GenericListArray<i64>>() {
        let (struct_arr, leaf, eff_id) = resolve_struct_child(
            list.values(),
            list.data_type(),
            child_field_id,
            child_field_name,
            key_shape,
        )?;
        Ok((ResolvedRepeated::LargeList(list, struct_arr, leaf), eff_id))
    } else {
        Err(IdentityError::invalid(format!(
            "expected List or LargeList of Struct for repeated keys, got {}",
            array.data_type()
        )))
    }
}

/// Resolves `child_field_name` inside the struct element of a list array.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] when `values_array` is not a
/// `StructArray` or the named/identified child field is invalid.
fn resolve_struct_child<'a>(
    values_array: &'a ArrayRef,
    list_type: &DataType,
    child_field_id: Option<i32>,
    child_field_name: &str,
    key_shape: KeyShape,
) -> Result<(&'a StructArray, ResolvedLeaf<'a>, Option<i32>), IdentityError> {
    let Some(struct_arr) = values_array.as_any().downcast_ref::<StructArray>() else {
        return Err(IdentityError::invalid(format!(
            "expected Struct elements inside {list_type}, got {}",
            values_array.data_type()
        )));
    };
    let child_fields = match list_type {
        DataType::List(elem) | DataType::LargeList(elem) => match elem.data_type() {
            DataType::Struct(fields) => fields,
            other => {
                return Err(IdentityError::invalid(format!(
                    "expected Struct element field, got {other}"
                )));
            }
        },
        _ => {
            return Err(IdentityError::invalid(format!(
                "expected List or LargeList, got {list_type}"
            )));
        }
    };
    let resolved = resolve_field_identity(
        child_fields,
        child_field_id,
        child_field_name,
        "list element field",
    )?;
    let leaf = resolve_leaf_kind(struct_arr.column(resolved.index), key_shape)?;
    Ok((struct_arr, leaf, resolved.effective_field_id))
}

/// Visitor implemented by concrete batch operations (encoding and exact fallback)
/// over single-dispatch monomorphized column traversals.
pub trait TraversalConsumer<'a> {
    /// Output produced after traversing the resolved column.
    type Output;

    /// Runs over a monomorphized scalar column traversal.
    ///
    /// # Errors
    ///
    /// Propagates [`IdentityError`] failures from extraction, admission, or
    /// work checks.
    fn run_scalar<L: LeafReader<'a>>(
        self,
        rows: usize,
        values: L,
        work: &mut IdentityWork,
    ) -> Result<Self::Output, IdentityError>;

    /// Runs over a monomorphized repeated list-of-structs traversal.
    ///
    /// # Errors
    ///
    /// Propagates [`IdentityError`] failures from extraction, admission, or
    /// work checks.
    fn run_repeated<O: OffsetSizeTrait, L: LeafReader<'a>>(
        self,
        rows: usize,
        list: &'a GenericListArray<O>,
        elements: &'a StructArray,
        values: L,
        work: &mut IdentityWork,
    ) -> Result<Self::Output, IdentityError>;
}

/// Drives a monomorphized scalar row loop metered at [`WorkUnit::Rows`] bounds.
///
/// # Errors
///
/// Returns [`IdentityError`] from `on_key` or work-limit checks.
pub fn drive_scalar_rows<'a, L: LeafReader<'a>>(
    rows: usize,
    values: L,
    work: &mut IdentityWork,
    mut on_key: impl FnMut(usize, &'a [u8], &mut IdentityWork) -> Result<(), IdentityError>,
) -> Result<(), IdentityError> {
    let mut row = 0usize;
    while row < rows {
        let take = (rows - row).min(work.room(WorkUnit::Rows));
        for current in row..row + take {
            if let Some(key) = values.key_at(current) {
                on_key(current, key, work)?;
            }
        }
        row += take;
        work.advance(WorkUnit::Rows, take)?;
    }
    Ok(())
}

/// Drives a monomorphized repeated list-of-structs traversal, metering both
/// outer rows ([`WorkUnit::Rows`]) and inner link elements ([`WorkUnit::Keys`]).
///
/// # Errors
///
/// Returns [`IdentityError`] when visibility mismatches, list offsets are
/// invalid, `on_key` fails, or work limits observe cancellation/expiry.
pub fn drive_repeated_rows<'a, O: OffsetSizeTrait, L: LeafReader<'a>>(
    rows: usize,
    list: &'a GenericListArray<O>,
    elements: &'a StructArray,
    values: L,
    visibility: Option<&VisibilityMask>,
    work: &mut IdentityWork,
    mut on_row_key: impl FnMut(usize, &'a [u8], &mut IdentityWork) -> Result<bool, IdentityError>,
) -> Result<(), IdentityError> {
    let offsets = list.value_offsets();
    let mut row = 0usize;
    while row < rows {
        let take = (rows - row).min(work.room(WorkUnit::Rows));
        for current in row..row + take {
            if visibility.is_some_and(|vis| !vis.is_visible(current)) || list.is_null(current) {
                continue;
            }
            let start = offsets[current].as_usize();
            let end = offsets[current + 1].as_usize();
            if start > end || end > elements.len() {
                return Err(IdentityError::invalid(format!(
                    "list offsets {start}..{end} out of bounds for {} elements",
                    elements.len()
                )));
            }
            let mut elem = start;
            let mut stop_row = false;
            while elem < end && !stop_row {
                let elem_take = (end - elem).min(work.room(WorkUnit::Keys));
                for current_elem in elem..elem + elem_take {
                    #[cfg(test)]
                    super::work::record_raw_repeated_read();
                    if elements.is_null(current_elem) {
                        continue;
                    }
                    if let Some(bytes) = values.key_at(current_elem)
                        && on_row_key(current, bytes, work)?
                    {
                        stop_row = true;
                        break;
                    }
                }
                elem += elem_take;
                work.advance(WorkUnit::Keys, elem_take)?;
            }
        }
        row += take;
        work.advance(WorkUnit::Rows, take)?;
    }
    Ok(())
}

/// Resolved column accessor bound once to a specific [`RecordBatch`].
#[derive(Clone, Copy, Debug)]
pub struct ResolvedKeyColumn<'a> {
    /// Number of rows in the resolved batch.
    rows: usize,
    /// Effective top-level `PARQUET:field_id`, if stamped or supplied.
    effective_field_id: Option<i32>,
    /// Effective child `PARQUET:field_id` for repeated struct fields, if any.
    effective_child_field_id: Option<i32>,
    /// Key shape validated for this column.
    key_shape: KeyShape,
    /// Single-dispatch traversal plan.
    traversal: ResolvedTraversal<'a>,
}

impl<'a> ResolvedKeyColumn<'a> {
    /// Returns the number of rows in the bound batch.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.rows
    }

    /// Returns `true` when the bound batch has zero rows.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// Returns the effective top-level `PARQUET:field_id`, if any.
    #[must_use]
    pub const fn effective_field_id(&self) -> Option<i32> {
        self.effective_field_id
    }

    /// Returns the effective nested child `PARQUET:field_id`, if any.
    #[must_use]
    pub const fn effective_child_field_id(&self) -> Option<i32> {
        self.effective_child_field_id
    }

    /// Returns the resolved key shape.
    #[must_use]
    pub const fn key_shape(&self) -> KeyShape {
        self.key_shape
    }

    /// Dispatches once into `consumer` with the concrete monomorphized scalar
    /// or repeated column traversal.
    ///
    /// # Errors
    ///
    /// Propagates [`IdentityError`] from `consumer`.
    pub fn execute<C: TraversalConsumer<'a>>(
        &self,
        consumer: C,
        work: &mut IdentityWork,
    ) -> Result<C::Output, IdentityError> {
        match self.traversal {
            ResolvedTraversal::Scalar(leaf) => match leaf {
                ResolvedLeaf::FixedSizeBinary(arr) => consumer.run_scalar(self.rows, arr, work),
                ResolvedLeaf::BinaryFixed(arr) => consumer.run_scalar(self.rows, arr, work),
                ResolvedLeaf::Utf8(arr) => consumer.run_scalar(self.rows, arr, work),
                ResolvedLeaf::LargeUtf8(arr) => consumer.run_scalar(self.rows, arr, work),
                ResolvedLeaf::Utf8View(arr) => consumer.run_scalar(self.rows, arr, work),
            },
            ResolvedTraversal::Repeated(rep) => match rep {
                ResolvedRepeated::List(list, elements, leaf) => match leaf {
                    ResolvedLeaf::FixedSizeBinary(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::BinaryFixed(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::Utf8(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::LargeUtf8(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::Utf8View(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                },
                ResolvedRepeated::LargeList(list, elements, leaf) => match leaf {
                    ResolvedLeaf::FixedSizeBinary(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::BinaryFixed(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::Utf8(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::LargeUtf8(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                    ResolvedLeaf::Utf8View(arr) => {
                        consumer.run_repeated(self.rows, list, elements, arr, work)
                    }
                },
            },
        }
    }

    /// Reads scalar keys for a slice of validated `rows` using a single
    /// resolved leaf dispatch without per-row type branching.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] if this column is repeated, any
    /// coordinate in `rows` is out of bounds or null, or when work checks fail.
    pub fn collect_scalar_keys_for_rows<K>(
        &self,
        rows: &[u32],
        work: &mut IdentityWork,
        mut map_key: impl FnMut(&'a [u8]) -> Result<K, IdentityError>,
        mut on_item: impl FnMut(K, &mut IdentityWork) -> Result<(), IdentityError>,
    ) -> Result<(), IdentityError> {
        let ResolvedTraversal::Scalar(leaf) = self.traversal else {
            return Err(IdentityError::invalid(
                "cannot extract scalar keys from a repeated column",
            ));
        };
        match leaf {
            ResolvedLeaf::FixedSizeBinary(arr) => {
                collect_scalar_slice(self.rows, arr, rows, work, &mut map_key, &mut on_item)
            }
            ResolvedLeaf::BinaryFixed(arr) => {
                collect_scalar_slice(self.rows, arr, rows, work, &mut map_key, &mut on_item)
            }
            ResolvedLeaf::Utf8(arr) => {
                collect_scalar_slice(self.rows, arr, rows, work, &mut map_key, &mut on_item)
            }
            ResolvedLeaf::LargeUtf8(arr) => {
                collect_scalar_slice(self.rows, arr, rows, work, &mut map_key, &mut on_item)
            }
            ResolvedLeaf::Utf8View(arr) => {
                collect_scalar_slice(self.rows, arr, rows, work, &mut map_key, &mut on_item)
            }
        }
    }
}

/// Monomorphized scalar row-list lookup helper metered at [`WorkUnit::Rows`].
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] on out-of-bounds or null row values, or
/// interruption errors from `work`.
fn collect_scalar_slice<'a, L: LeafReader<'a>, K>(
    total_rows: usize,
    leaf: L,
    rows: &[u32],
    work: &mut IdentityWork,
    map_key: &mut impl FnMut(&'a [u8]) -> Result<K, IdentityError>,
    on_item: &mut impl FnMut(K, &mut IdentityWork) -> Result<(), IdentityError>,
) -> Result<(), IdentityError> {
    let mut idx = 0usize;
    while idx < rows.len() {
        let take = (rows.len() - idx).min(work.room(WorkUnit::Rows));
        for &row_u32 in &rows[idx..idx + take] {
            let row = usize::try_from(row_u32)
                .map_err(|_| IdentityError::invalid("row coordinate overflows usize"))?;
            if row >= total_rows {
                return Err(IdentityError::invalid(format!(
                    "row coordinate {row} exceeds batch row count {total_rows}"
                )));
            }
            let key_bytes = leaf
                .key_at(row)
                .ok_or_else(|| IdentityError::invalid(format!("row {row} has null scalar key")))?;
            let mapped = map_key(key_bytes)?;
            on_item(mapped, work)?;
        }
        idx += take;
        work.advance(WorkUnit::Rows, take)?;
    }
    Ok(())
}

/// Caller-supplied visible row selection for a single file or batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibilityMask {
    /// Per-row visibility flags in file-local row order.
    visible: Vec<bool>,
}

impl VisibilityMask {
    /// Constructs a visibility selection where all `rows` are visible.
    #[must_use]
    pub fn all_visible(rows: usize) -> Self {
        Self {
            visible: vec![true; rows],
        }
    }

    /// Constructs a visibility selection from an explicit slice of booleans.
    #[must_use]
    pub fn from_booleans(visible: &[bool]) -> Self {
        Self {
            visible: visible.to_vec(),
        }
    }

    /// Returns the total number of rows covered by this selection.
    #[must_use]
    pub fn len(&self) -> usize {
        self.visible.len()
    }

    /// Returns `true` when the selection covers zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    /// Returns `true` when `row` is visible to the caller.
    #[must_use]
    pub fn is_visible(&self, row: usize) -> bool {
        self.visible.get(row).copied().unwrap_or(false)
    }

    /// Validates that this selection covers `expected_rows`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] when `self.len() != expected_rows`.
    pub fn ensure_rows(&self, expected_rows: usize) -> Result<(), IdentityError> {
        if self.visible.len() != expected_rows {
            return Err(IdentityError::invalid(format!(
                "visibility mask covers {} rows, expected {expected_rows}",
                self.visible.len()
            )));
        }
        Ok(())
    }
}
