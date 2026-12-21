//! The physical-table schema comparison registration reconciles against.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Fields, Schema};
use wyrd_types::variant::{variant_field, variant_storage_type};

use super::physical_schema_matches;

/// A Variant and an ordinary Struct with its storage children are
/// different physical schemas in both directions, at the top level and
/// nested under a Struct or a List.
///
/// # Panics
///
/// Panics when any placement compares a Variant equal to its storage
/// Struct, or a Variant stops matching itself.
#[test]
fn physical_schema_keeps_variant_identity_at_any_depth() {
    let variant = variant_field("payload", true);
    let storage = Field::new("payload", variant_storage_type(), true);
    let struct_child = |field: &Field| {
        Field::new(
            "outer",
            DataType::Struct(Fields::from(vec![field.clone()])),
            true,
        )
    };
    let list_element =
        |field: &Field| Field::new("outer", DataType::List(Arc::new(field.clone())), true);
    let placements = [
        ("top level", variant.clone(), storage.clone()),
        (
            "struct child",
            struct_child(&variant),
            struct_child(&storage),
        ),
        (
            "list element",
            list_element(&variant),
            list_element(&storage),
        ),
    ];
    for (placement, variant, storage) in placements {
        let variant = Schema::new(vec![variant]);
        let storage = Schema::new(vec![storage]);
        assert!(physical_schema_matches(&variant, &variant), "{placement}");
        assert!(!physical_schema_matches(&variant, &storage), "{placement}");
        assert!(!physical_schema_matches(&storage, &variant), "{placement}");
    }
}

/// The same columns in a different order are a different physical schema.
///
/// Position is the whole comparison: nothing consults a declared Iceberg
/// field id to call two orderings the same table.
///
/// # Panics
///
/// Panics when a reordered schema compares equal in either direction.
#[test]
fn physical_schema_rejects_reordered_columns() {
    let declared = Schema::new(vec![
        Field::new("attempt", DataType::Int64, false),
        Field::new("operation", DataType::Utf8, false),
    ]);
    let reordered = Schema::new(vec![
        Field::new("operation", DataType::Utf8, false),
        Field::new("attempt", DataType::Int64, false),
    ]);

    assert!(!physical_schema_matches(&declared, &reordered));
    assert!(!physical_schema_matches(&reordered, &declared));
}
