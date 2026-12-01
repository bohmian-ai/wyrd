//! Bounded footer proof for an immutable object Forge is asked to promote.
//!
//! Promotion adds a `DataFile` to a table without writing a byte, so the value
//! that lands in the manifest is evidence Scribe recorded, not evidence the
//! promoter computed. Size and checksum prove only that the object is the one
//! the row names — they say nothing about whether the statistics inside that
//! evidence describe the object's actual contents. This module re-derives the
//! `DataFile` projection from the object's own footer exactly as Scribe derived
//! it, so the promoter can compare the two and refuse a disagreement before any
//! catalog work begins.
//!
//! The file is opened by the standard Vortex reader; structural validity is
//! its job, not a Wyrd size policy.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
use bytes::Bytes;
use iceberg::spec::{DataFile, NestedField, Schema, Type};
use vortex::file::OpenOptionsSessionExt;
use vortex::io::runtime::BlockingRuntime;
use vortex::io::runtime::current::CurrentThreadRuntime;

use super::seal::VortexSeal;
use super::{bifrost_session, evidence};
use crate::scribe::promotion::ScribeDataFileV1;
use crate::tables::fields::PARQUET_FIELD_ID;

/// The magic a Vortex file begins and ends with.
const VORTEX_MAGIC: &[u8; 4] = b"VTXF";

/// What re-reading one promoted object's footer proved about the object.
pub struct PromotedObjectFooter {
    /// Iceberg projection of the object's own footer.
    data_file: DataFile,
    /// Lowercase hex Wyrd schema fingerprint the seal carries.
    schema_fingerprint: String,
    /// Top-level columns the object carries Bloom filters for.
    bloom_columns: BTreeSet<String>,
}

impl PromotedObjectFooter {
    /// Opens one promoted object's footer and projects it as Scribe did.
    ///
    /// The trailer must be present and well formed and the file must open; the
    /// object must carry the Bifrost seal, and every field of its sealed schema
    /// must carry the id one of `table_schemas` — the table's retained
    /// schemas, newest first — assigns the field at the same path. The id
    /// check is explicit because a Vortex file resolves columns by name and
    /// would accept an object numbered differently from its table. The object
    /// body is never decoded, so the cost is one footer regardless of object
    /// size.
    ///
    /// # Errors
    ///
    /// Returns a description of the refusal when the trailer magic is absent,
    /// the file does not open, the seal is missing or malformed,
    /// `table_schemas` is empty, a field's id is absent or differs from every
    /// schema's (naming the first schema's disagreement), or the footer has no
    /// Iceberg projection.
    pub fn decode(
        bytes: &Bytes,
        object_key: &str,
        table_schemas: &[Arc<Schema>],
        file_size: u64,
    ) -> Result<Self, String> {
        let length = u64::try_from(bytes.len())
            .map_err(|_| "promoted object size exceeds u64".to_owned())?;
        if length != file_size {
            return Err("promoted object read a different length than it reports".to_owned());
        }
        if !bytes.ends_with(VORTEX_MAGIC) {
            return Err("promoted object trailer magic is invalid".to_owned());
        }
        let runtime = CurrentThreadRuntime::new();
        let file = bifrost_session(runtime.handle())
            .open_options()
            .include_metadata()
            .open_buffer(bytes.to_vec())
            .map_err(|error| format!("promoted object footer does not parse: {error}"))?;
        let seal = VortexSeal::read_own(&file)
            .map_err(|refusal| format!("promoted object was not sealed by Bifrost: {refusal}"))?;
        let schema = seal.schema();
        if !table_schemas
            .iter()
            .any(|table| verify_registered_field_ids(schema, table).is_ok())
        {
            let first = table_schemas
                .first()
                .ok_or_else(|| "promoted object has no table schema to match".to_owned())?;
            verify_registered_field_ids(schema, first)?;
        }
        let footer = file.footer();
        let data_file = evidence::iceberg_data_file(schema, footer, object_key, file_size)
            .map_err(|error| {
                format!("promoted object footer has no Iceberg projection: {error}")
            })?;
        Ok(Self {
            data_file,
            schema_fingerprint: seal.identity().schema_fingerprint.clone(),
            bloom_columns: evidence::bloom_columns(footer),
        })
    }

    /// Projects the decoded footer into the persisted evidence shape.
    ///
    /// # Errors
    ///
    /// Returns a description of the refusal when a bound the footer produced has
    /// no binary single-value serialization, which would make the physical file
    /// and the persisted evidence incomparable rather than merely unequal.
    pub fn metrics(&self) -> Result<ScribeDataFileV1, String> {
        ScribeDataFileV1::from_data_file(&self.data_file)
            .map_err(|error| format!("promoted object footer has no persisted projection: {error}"))
    }

    /// Borrows the lowercase hex schema fingerprint the seal carries.
    #[must_use]
    pub fn schema_fingerprint(&self) -> &str {
        &self.schema_fingerprint
    }

    /// Borrows the top-level columns the object carries Bloom filters for,
    /// the physical trace of the Bloom policy it was sealed under.
    #[must_use]
    pub const fn bloom_columns(&self) -> &BTreeSet<String> {
        &self.bloom_columns
    }

    /// Borrows the Iceberg projection of the object's own footer.
    #[must_use]
    pub fn data_file(&self) -> &DataFile {
        &self.data_file
    }
}

/// Refuses an object whose sealed field ids differ from its table's.
///
/// Every top-level column is matched to the table field of the same name and
/// checked by [`verify_field_id`], so a column the table lacks, a missing id,
/// or a different id anywhere in the tree refuses the object.
///
/// # Errors
///
/// Returns a description naming the first column whose id disagrees.
fn verify_registered_field_ids(schema: &ArrowSchema, table_schema: &Schema) -> Result<(), String> {
    for column in schema.fields() {
        let registered = table_schema.field_by_name(column.name()).ok_or_else(|| {
            format!(
                "promoted object column {} is not in its table",
                column.name()
            )
        })?;
        verify_field_id(column, registered)?;
    }
    Ok(())
}

/// Checks one sealed field and its descendants against one table field.
///
/// The field must carry the table field's id. A Variant's storage struct is a
/// leaf of the table schema. A struct's children are matched by name; a
/// list's element and a map's key and value are matched by position.
///
/// # Errors
///
/// Returns a description naming the field whose id is missing or differs, or
/// whose nesting does not match the table field's type.
fn verify_field_id(field: &Field, registered: &NestedField) -> Result<(), String> {
    let id = field.metadata().get(PARQUET_FIELD_ID);
    if id.and_then(|id| id.parse::<i32>().ok()) != Some(registered.id) {
        return Err(format!(
            "promoted object column {} carries field id {} but its table assigns {}",
            field.name(),
            id.map_or("none", String::as_str),
            registered.id
        ));
    }
    let nesting = || {
        format!(
            "promoted object column {} does not match its table's nesting",
            field.name()
        )
    };
    match (registered.field_type.as_ref(), field.data_type()) {
        (Type::Primitive(_), data_type) if !data_type.is_nested() => Ok(()),
        // A Variant is one Iceberg field: its id sits on the storage struct,
        // whose `metadata` and `value` children are unnumbered encoding.
        (Type::Variant(_), DataType::Struct(_)) => Ok(()),
        (Type::Struct(children), DataType::Struct(fields)) => fields.iter().try_for_each(|child| {
            let registered = children.field_by_name(child.name()).ok_or_else(nesting)?;
            verify_field_id(child, registered)
        }),
        (
            Type::List(list),
            DataType::List(element) | DataType::LargeList(element) | DataType::ListView(element),
        ) => verify_field_id(element, &list.element_field),
        (Type::Map(map), DataType::Map(entries, _)) => match entries.data_type() {
            DataType::Struct(fields) if fields.len() == 2 => {
                verify_field_id(&fields[0], &map.key_field)?;
                verify_field_id(&fields[1], &map.value_field)
            }
            _ => Err(nesting()),
        },
        _ => Err(nesting()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Forge accepts the table's own ids and refuses any other numbering.
    ///
    /// # Panics
    ///
    /// Panics when a schema stamped with the registered ids is refused, or
    /// when a schema whose ids are absent or shifted, at the top level or
    /// inside a nested list element, is accepted.
    #[test]
    fn field_ids_must_match_the_registered_table() {
        let definition = crate::tables::builtin_table("traces", "spans").expect("spans definition");
        let physical = (definition.schema)();
        let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&physical)
            .expect("the physical schema has an Iceberg projection");
        let stamped = crate::tables::stamp_registered_field_ids(
            &arrow::record_batch::RecordBatch::new_empty(Arc::clone(&physical)),
            &registered,
        )
        .expect("every physical field is registered")
        .schema();
        verify_registered_field_ids(&stamped, &registered)
            .expect("the registered ids are accepted");

        assert!(
            verify_registered_field_ids(&physical, &registered).is_err(),
            "a file without ids is refused"
        );

        let shifted = iceberg::spec::Schema::builder()
            .with_fields(registered.as_struct().fields().iter().map(|field| {
                let mut field = field.as_ref().clone();
                if field.name == "events"
                    && let iceberg::spec::Type::List(list) = field.field_type.as_mut()
                {
                    let mut element = list.element_field.as_ref().clone();
                    element.id += 10_000;
                    list.element_field = Arc::new(element);
                }
                Arc::new(field)
            }))
            .build()
            .expect("the shifted schema builds");
        assert!(
            verify_registered_field_ids(&stamped, &shifted).is_err(),
            "a nested element numbered differently from its table is refused"
        );
    }
}
