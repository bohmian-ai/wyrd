//! `FieldResolver` for `wyrd.cards` reserved columns.
#![deny(missing_docs)]

use wyrd_spec::error::WyrdError;
use wyrd_spec::query::{FieldRef, QueryFieldErrorDetail, ValueType};

use crate::query::{FieldColumn, FieldResolver};

/// Reserved columns the card query surface accepts. `card_uid` compares as
/// the canonical lowercase UUID text, so `card_uid in [...]` names a bounded
/// set of exact versions in one listing. `name_version` is `name@version`, so
/// `name_version in [...]` does the same for a caller that knows a version's
/// name and version but not its UID.
const CARD_RESERVED_FIELDS: &[&str] = &[
    "created_at",
    "updated_at",
    "status",
    "name",
    "kind",
    "card_uid",
    "name_version",
];

/// Resolves reserved card columns for metadata-query compilation.
pub struct CardFieldResolver;

impl FieldResolver for CardFieldResolver {
    fn surface(&self) -> &'static str {
        "cards"
    }

    fn valid_fields(&self) -> &'static [&'static str] {
        CARD_RESERVED_FIELDS
    }

    fn resolve(&self, field: &FieldRef) -> Result<FieldColumn, WyrdError> {
        match field {
            FieldRef::Reserved(name) => match name.as_str() {
                "created_at" => Ok(FieldColumn::Typed {
                    column: "created_at",
                    ty: ValueType::Timestamp,
                }),
                "updated_at" => Ok(FieldColumn::Typed {
                    column: "updated_at",
                    ty: ValueType::Timestamp,
                }),
                "status" => Ok(FieldColumn::Typed {
                    column: "status",
                    ty: ValueType::Str,
                }),
                "name" => Ok(FieldColumn::Typed {
                    column: "name",
                    ty: ValueType::Str,
                }),
                "kind" => Ok(FieldColumn::Typed {
                    column: "kind",
                    ty: ValueType::Str,
                }),
                "card_uid" => Ok(FieldColumn::Typed {
                    column: "card_uid::text",
                    ty: ValueType::Str,
                }),
                "name_version" => Ok(FieldColumn::Typed {
                    column: "(name || '@' || version)",
                    ty: ValueType::Str,
                }),
                other => Err(WyrdError::query_invalid_field_detail(
                    format!("unknown card field {other:?}"),
                    QueryFieldErrorDetail {
                        reason: "unknown_field",
                        field: Some(other),
                        surface: Some("cards"),
                        valid_fields: CARD_RESERVED_FIELDS,
                        ..Default::default()
                    },
                )),
            },
            FieldRef::Attribute(_) => Err(WyrdError::query_invalid_field_detail(
                "attributes are queryable on trace surfaces, not cards; use labels or annotations",
                QueryFieldErrorDetail {
                    reason: "unknown_field",
                    surface: Some("cards"),
                    valid_fields: CARD_RESERVED_FIELDS,
                    ..Default::default()
                },
            )),
            FieldRef::Label(_) | FieldRef::Annotation(_) => {
                unreachable!("labels/annotations are lowered by the compiler")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{Execute, Postgres, QueryBuilder};
    use wyrd_spec::query::MetadataQuery;

    use super::CardFieldResolver;
    use crate::query::compile_query;

    /// A set of exact Card UIDs compiles to one bound array comparison on the
    /// UUID's text form.
    ///
    /// # Panics
    /// Panics when the filter does not parse or compiles differently.
    #[test]
    fn card_uid_in_compiles_to_one_bound_array() {
        let query = MetadataQuery::parse(
            r#"card_uid in ["0190f5f4-0000-7000-8000-000000000001", "0190f5f4-0000-7000-8000-000000000002"]"#,
        )
        .expect("the filter parses");
        let mut qb = QueryBuilder::<Postgres>::new("");
        compile_query(&query, &CardFieldResolver, &mut qb).expect("the filter compiles");
        assert_eq!(qb.build().sql().as_str(), "card_uid::text = ANY($1)");
    }

    /// A set of exact `name@version` identities compiles to one bound array
    /// comparison, so a listing selects those versions and no others of their
    /// names.
    ///
    /// # Panics
    /// Panics when the filter does not parse or compiles differently.
    #[test]
    fn name_version_in_compiles_to_one_bound_array() {
        let query = MetadataQuery::parse(r#"name_version in ["checkout@1.0.0", "checkout@2.1.0"]"#)
            .expect("the filter parses");
        let mut qb = QueryBuilder::<Postgres>::new("");
        compile_query(&query, &CardFieldResolver, &mut qb).expect("the filter compiles");
        assert_eq!(
            qb.build().sql().as_str(),
            "(name || '@' || version) = ANY($1)"
        );
    }
}
