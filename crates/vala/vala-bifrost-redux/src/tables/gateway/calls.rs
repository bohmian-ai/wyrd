//! `bifrost.gateway.calls` — one terminal analytical row per gateway call,
//! recorded whatever the payload capture policy.
//!
//! The user fields are the `GatewayCallPayloadV1` record in declaration order,
//! except that its two canonical payload JSON texts are stored as the Variant
//! columns `request_payload` and `response_payload`, followed by the shared
//! Service and subject dimensions; the catalog appends the managed envelope. Only the gateway capture principal may write the table,
//! which Gate enforces, and the two payload columns require the additional
//! payload-read permission, which Oracle enforces.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Fields};

use wyrd_types::variant::variant_field;

use crate::tables::fields::{boolean, int32, int64, ts_us_utc, utf8};
use crate::tables::{
    DomainTable, PayloadClass, attributed_layout, hourly_layout, sort_asc,
    with_shared_dimensions,
};
use wyrd_spec::vala::api::PhysicalLayoutWire;

/// Redacted request payload Variant column, readable only with payload authority.
pub const REQUEST_PAYLOAD: &str = "request_payload";

/// Redacted response payload Variant column, readable only with payload authority.
pub const RESPONSE_PAYLOAD: &str = "response_payload";

/// Optional resolved `ModelRef` Struct column; present exactly when routing resolved a model.
pub const RESOLVED_MODEL: &str = "resolved_model";

/// The requested model's deployment as a top-level scalar, the column a
/// deployment filter targets so the layout can cluster and Bloom-prune it.
pub const REQUESTED_DEPLOYMENT: &str = "requested_deployment";

/// Built-in definition of `bifrost.gateway.calls`.
pub struct CallsTable;

impl CallsTable {
    /// Arrow type of one normalized usage list.
    ///
    /// Each element is one `GatewayUsageAmount`; the quantity keeps its exact
    /// canonical decimal string rather than a lossy float.
    #[must_use]
    pub fn usage_type() -> DataType {
        DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Struct(Fields::from(vec![
                utf8("dimension", false),
                utf8("unit", false),
                utf8("quantity", false),
            ])),
            false,
        )))
    }

    /// Arrow type of the sorted pricing-version set.
    #[must_use]
    pub fn pricing_versions_type() -> DataType {
        DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Utf8,
            false,
        )))
    }

    /// Arrow type of the captured binary payload object references.
    ///
    /// Each element is one `GatewayPayloadObjectRefV1` in declaration order,
    /// which is also the list's sort key. Only the digest, media type, and
    /// byte length are projected: the bytes live in object storage and their
    /// derived storage key is never persisted here.
    #[must_use]
    pub fn payload_object_refs_type() -> DataType {
        DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Struct(Fields::from(vec![
                utf8("digest", false),
                utf8("content_type", false),
                int64("size_bytes", false),
            ])),
            false,
        )))
    }

    /// Arrow type of the per-call timing summary: one non-null Struct whose
    /// whole-millisecond children are null when unmeasured.
    #[must_use]
    pub fn timing_type() -> DataType {
        DataType::Struct(Fields::from(vec![
            int64("admission_ms", true),
            int64("provider_wait_ms", true),
            int64("first_content_ms", true),
            int64("generation_ms", true),
        ]))
    }

    /// Arrow type of the bounded attempt summaries.
    ///
    /// Each element is one `GatewayCallAttemptV1` in declaration order; its
    /// enums are their snake-case wire names and its decimals exact strings.
    #[must_use]
    pub fn attempts_type() -> DataType {
        DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Struct(Fields::from(vec![
                int64("ordinal", false),
                utf8("kind", false),
                utf8("deployment", false),
                Field::new(
                    "model",
                    DataType::Struct(Fields::from(vec![
                        utf8("deployment", false),
                        utf8("model", false),
                    ])),
                    false,
                ),
                utf8("provider", false),
                utf8("outcome", false),
                utf8("error_code", true),
                utf8("failure", true),
                ts_us_utc("started_at", false),
                int64("duration_ms", false),
                boolean("billable", false),
                Field::new("usage", Self::usage_type(), true),
                utf8("cost", true),
                utf8("currency", true),
                utf8("pricing_version", true),
            ])),
            false,
        )))
    }
}

impl DomainTable for CallsTable {
    const NAMESPACE: &'static str = "gateway";
    const NAME: &'static str = "calls";
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Sensitive;
    /// Both Variant payload columns require payload-read authority.
    const SENSITIVE_PAYLOAD_COLUMNS: &'static [&'static str] = &[REQUEST_PAYLOAD, RESPONSE_PAYLOAD];
    /// A resolved model carries both its deployment and model, or neither.
    const WHOLE_STRUCTS: &'static [&'static str] = &[RESOLVED_MODEL];

    /// The `GatewayCallPayloadV1` fields in contract order.
    ///
    /// Identifiers are canonical UUID strings; attribution is the envelope's
    /// managed subject/actor pair; enums are their snake-case wire names; unsigned integers
    /// widen to the next signed Iceberg type; decimals stay exact strings.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            int32("schema_version", false),
            utf8("call_id", false),
            utf8("request_id", false),
            utf8("operation", false),
            utf8("ingress_dialect", false),
            // A `ModelRef`: its deployment name and model identifier.
            Field::new(
                "requested_model",
                DataType::Struct(Fields::from(vec![
                    utf8("deployment", false),
                    utf8("model", false),
                ])),
                false,
            ),
            utf8(REQUESTED_DEPLOYMENT, false),
            // Optional, so both children are nullable: a required Parquet leaf
            // under a null Struct reads back padded values that a field query
            // would expose. The table validator still refuses a partial model.
            Field::new(
                RESOLVED_MODEL,
                DataType::Struct(Fields::from(vec![
                    utf8("deployment", true),
                    utf8("model", true),
                ])),
                true,
            ),
            utf8("resolved_deployment", true),
            boolean("streaming", false),
            ts_us_utc("started_at", false),
            ts_us_utc("terminal_at", false),
            utf8("outcome", false),
            utf8("error_code", true),
            int64("attempt_count", false),
            Field::new("usage", Self::usage_type(), true),
            utf8("cost", true),
            utf8("currency", true),
            Field::new("pricing_versions", Self::pricing_versions_type(), false),
            int64("capture_policy_version", false),
            variant_field(REQUEST_PAYLOAD, true),
            variant_field(RESPONSE_PAYLOAD, true),
            Field::new(
                "payload_object_refs",
                Self::payload_object_refs_type(),
                false,
            ),
            boolean("refused", false),
            Field::new("timing", Self::timing_type(), false),
            Field::new("attempts", Self::attempts_type(), false),
            utf8("budget_cost", true),
            utf8("budget_currency", true),
            Field::new(
                "budget_pricing_versions",
                Self::pricing_versions_type(),
                false,
            ),
        ])
    }

    /// Hourly partitions on `started_at`, attribution-sorted then clustered
    /// on the requested deployment, Bloom-pruned on the shared attribution
    /// set, `call_id` and the requested deployment.
    ///
    /// Gateway calls are read tenant-wide, often without Service attribution,
    /// so the deployment sort key ahead of time keeps one deployment's calls
    /// in few row groups and its Bloom skips the others.
    fn physical_layout() -> PhysicalLayoutWire {
        let mut layout = attributed_layout(
            hourly_layout,
            "started_at",
            &["call_id", REQUESTED_DEPLOYMENT],
        );
        let time = layout.sort_keys.len() - 1;
        layout
            .sort_keys
            .insert(time, sort_asc(REQUESTED_DEPLOYMENT));
        layout
    }
}

#[cfg(test)]
mod tests {
    use arrow::datatypes::DataType;

    use super::{CallsTable, RESOLVED_MODEL};
    use crate::tables::{DomainTable, builtin_table};
    use wyrd_spec::vala::{
        ACT_PRINCIPAL_ID, RUN_ID, SUB_PRINCIPAL_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID,
        WYRD_INGESTED_AT, WYRD_REQUEST_ID,
    };

    /// Pins the exact contract columns, their nullability, the two model
    /// Structs' child nullability, and the envelope.
    ///
    /// # Panics
    ///
    /// Panics when the built-in stops resolving or any column drifts in name,
    /// order, nullability, or envelope placement.
    #[test]
    fn calls_table_is_the_payload_contract_plus_the_managed_envelope() {
        let definition = builtin_table("gateway", "calls").expect("bifrost.gateway.calls resolves");
        let schema = (definition.schema)();
        let columns = schema
            .fields()
            .iter()
            .map(|field| (field.name().as_str(), field.is_nullable()))
            .collect::<Vec<_>>();
        assert_eq!(
            columns,
            vec![
                ("schema_version", false),
                ("call_id", false),
                ("request_id", false),
                ("operation", false),
                ("ingress_dialect", false),
                ("requested_model", false),
                ("requested_deployment", false),
                ("resolved_model", true),
                ("resolved_deployment", true),
                ("streaming", false),
                ("started_at", false),
                ("terminal_at", false),
                ("outcome", false),
                ("error_code", true),
                ("attempt_count", false),
                ("usage", true),
                ("cost", true),
                ("currency", true),
                ("pricing_versions", false),
                ("capture_policy_version", false),
                ("request_payload", true),
                ("response_payload", true),
                ("payload_object_refs", false),
                ("refused", false),
                ("timing", false),
                ("attempts", false),
                ("budget_cost", true),
                ("budget_currency", true),
                ("budget_pricing_versions", false),
                ("service_name", true),
                ("service_version", true),
                ("deployment_environment", true),
                ("subject_kind", true),
                ("subject_name", true),
                ("subject_version", true),
                (WORKLOAD_CARD_UID, true),
                (SUBJECT_CARD_UID, true),
                (RUN_ID, true),
                (SUB_PRINCIPAL_ID, false),
                (ACT_PRINCIPAL_ID, false),
                (WYRD_REQUEST_ID, false),
                (WYRD_INGESTED_AT, false),
            ]
        );
        assert_eq!(
            definition.sensitive_payload_columns,
            ["request_payload", "response_payload"]
        );
        assert!(matches!(
            schema.field_with_name("usage").expect("usage").data_type(),
            DataType::List(_)
        ));
        // A required model has required children; only the optional resolved
        // model's children are nullable.
        for (model, nullable) in [("requested_model", false), (RESOLVED_MODEL, true)] {
            let DataType::Struct(children) =
                schema.field_with_name(model).expect(model).data_type()
            else {
                panic!("{model} is a Struct");
            };
            let layout = children
                .iter()
                .map(|child| (child.name().as_str(), child.is_nullable()))
                .collect::<Vec<_>>();
            assert_eq!(
                layout,
                [("deployment", nullable), ("model", nullable)],
                "{model}"
            );
        }
        assert!(CallsTable::canonical_fields().is_none());
    }
}
