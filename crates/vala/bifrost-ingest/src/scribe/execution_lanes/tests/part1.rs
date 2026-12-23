use std::str::FromStr;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, Int64Array, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::ipc::writer::StreamWriter;
use arrow::record_batch::RecordBatch;
use uuid::Uuid;
use wyrd_runtime::{PermissionSet, Principal, PrincipalKind};
use wyrd_spec::auth::Attribution;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::managed_columns::{
    ACT_PRINCIPAL_ID, DEPLOYMENT_ENVIRONMENT, SERVICE_NAME, SERVICE_VERSION, SUB_PRINCIPAL_ID,
    SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME, SUBJECT_VERSION, WORKLOAD_CARD_UID,
    WYRD_INGESTED_AT, WYRD_REQUEST_ID, WYRD_ROW_ID,
};

use bytes::Bytes;

use super::{
    DecodeContext, ReplayRetirementSettlement, ScribeIngressCpuPool, ScribePersistenceCpuOp,
    ScribePersistenceCpuPool, ScribeWalCleanup, ScribeWalIoOp, ScribeWalIoPool, WalHoldKind,
    WalSegmentRef, conform_to_registered, decode, decode_rows, record_lane_saturation,
    source_schema_fingerprint, stamp_correlation_columns, wait_lane_drained,
};
use crate::contracts::{IngressPayload, ScribeError, StampedAttribution};
use crate::resources::{BifrostRole, BifrostRuntimeResources, ScribeMemoryCategory};
use crate::schema::SchemaFingerprint;
use crate::scribe::replay::ReplayedSealKey;
use crate::scribe::seal_key::SealKey;
use crate::stream_identity::StreamIdentity;
use crate::tables::managed_columns::ensure_managed_columns;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;
use wyrd_runtime::resources::{Workload, WorkloadManager};

fn principal() -> Principal {
    Principal::new(
        PrincipalId::new(Uuid::now_v7()),
        PrincipalKind::User,
        crate::test_support::tenant(),
        PermissionSet::new(),
    )
}

/// Build the default stamping context these unit cases decode under.
///
/// Every field but the principal, its Card UID scope, and the request
/// identity is the production default.
fn stamping_context<'a>(
    principal: &'a Principal,
    card_scope: Option<&'a [CardUid]>,
    request_id: &'a RequestId,
) -> super::DecodeContext<'a> {
    super::DecodeContext {
        definition: None,
        attribution: Attribution::direct(principal.id).into(),
        workload: principal.workload_uid.as_ref(),
        card_scope,
        dimensions: None,
        expected_schema_fingerprint: Some(SchemaFingerprint([0_u8; 32])),
        request_id,
        receipt_micros: receipt_now(),
        registered_schema: None,
        conform: None,
    }
}

/// The current admission instant, for fixtures whose event times are
/// derived from the same clock.
///
/// # Panics
///
/// Panics when the system clock cannot be read as microseconds since the epoch.
fn receipt_now() -> i64 {
    super::current_receipt_micros().expect("the receipt clock is readable")
}

fn batch(fields: Vec<Field>, columns: Vec<ArrayRef>) -> RecordBatch {
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("test batch")
}

#[test]
fn stamping_preserves_untouched_user_array_identity() {
    let value = Arc::new(Int64Array::from(vec![1_i64, 2_i64])) as ArrayRef;
    let rows = batch(
        vec![Field::new("value", DataType::Int64, false)],
        vec![Arc::clone(&value)],
    );
    let stamped = stamp_correlation_columns(
        &rows,
        &stamping_context(&principal(), None, &RequestId::now_v7()),
    )
    .expect("stamp");
    let value_index = stamped.schema().index_of("value").expect("value column");
    assert!(Arc::ptr_eq(&value, stamped.column(value_index)));
}

/// Native stamping writes the complete canonical physical schema.
///
/// # Panics
///
/// Panics when stamping fails, when the stamped batch has no nullable all-null
/// `run_id`, or when its fingerprint differs from the canonical managed schema
/// for the same user field.
#[test]
fn native_stamping_materializes_nullable_run_id() {
    let rows = batch(
        vec![Field::new("value", DataType::Int64, false)],
        vec![Arc::new(Int64Array::from(vec![1_i64, 2_i64]))],
    );

    let stamped = stamp_correlation_columns(
        &rows,
        &stamping_context(&principal(), None, &RequestId::now_v7()),
    )
    .expect("stamp native batch");

    let run_id = stamped.schema().index_of("run_id").expect("run_id field");
    assert!(stamped.schema().field(run_id).is_nullable());
    assert_eq!(stamped.column(run_id).null_count(), stamped.num_rows());
    let expected = Schema::new(crate::tables::managed_columns::ensure_managed_columns(
        vec![Field::new("value", DataType::Int64, false)],
    ));
    assert_eq!(
        SchemaFingerprint::from_arrow_schema(stamped.schema().as_ref()),
        SchemaFingerprint::from_arrow_schema(&expected),
    );
}

/// The user columns the cast tests register, in Iceberg's Arrow form.
fn cast_table_columns() -> Vec<Field> {
    let element = |data_type| Arc::new(Field::new("element", data_type, true));
    vec![
        Field::new("i", DataType::Int32, true),
        Field::new("u", DataType::Int64, true),
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            true,
        ),
        Field::new("s", DataType::Utf8, true),
        Field::new("b", DataType::LargeBinary, true),
        Field::new("l", DataType::List(element(DataType::Int32)), true),
        Field::new("n", DataType::List(element(DataType::Int64)), true),
    ]
}

/// Decode `rows` as one canonical batch for a table registered with
/// [`cast_table_columns`], the path every production writer takes.
///
/// # Errors
///
/// Returns the decode refusal for `rows`.
///
/// # Panics
///
/// Panics when the registered schema does not convert to Iceberg.
fn decode_for_cast_table(rows: RecordBatch) -> Result<RecordBatch, ScribeError> {
    let registered = crate::tables::iceberg_schema_for(&Schema::new(ensure_managed_columns(
        cast_table_columns(),
    )))
    .expect("the registered schema converts to Iceberg");
    decode(
        IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![rows])),
        &DecodeContext {
            attribution: Attribution::direct(principal().id).into(),
            workload: None,
            card_scope: principal().card_scope(),
            dimensions: None,
            expected_schema_fingerprint: Some(source_schema_fingerprint(&Schema::new(
                cast_table_columns(),
            ))),
            request_id: &RequestId::now_v7(),
            receipt_micros: receipt_now(),
            definition: None,
            registered_schema: Some(&Arc::new(registered)),
            conform: None,
        },
    )
}

/// One valid row and one null row of narrower spellings for every
/// [`cast_table_columns`] column. The `ts` column holds the instant `1`
/// labelled `ts_zone`, or a naive reading when it is `None`.
///
/// The writer sends `Int8`, `UInt32`, a `UTC` zone, `LargeUtf8`, `Binary`,
/// a `List<Int16>` with Arrow's default `item` element, and a `List<Int64>`
/// differing only in that element name.
fn narrow_spellings(ts_zone: Option<&str>) -> RecordBatch {
    let item = |data_type| DataType::List(Arc::new(Field::new("item", data_type, true)));
    let mut items = arrow::array::ListBuilder::new(arrow::array::Int16Builder::new());
    items.values().append_value(7);
    items.append(true);
    items.append(false);
    let mut renamed = arrow::array::ListBuilder::new(arrow::array::Int64Builder::new());
    renamed.values().append_value(9);
    renamed.append(true);
    renamed.append(false);
    batch(
        vec![
            Field::new("i", DataType::Int8, true),
            Field::new("u", DataType::UInt32, true),
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, ts_zone.map(Into::into)),
                true,
            ),
            Field::new("s", DataType::LargeUtf8, true),
            Field::new("b", DataType::Binary, true),
            Field::new("l", item(DataType::Int16), true),
            Field::new("n", item(DataType::Int64), true),
        ],
        vec![
            Arc::new(arrow::array::Int8Array::from(vec![Some(-3), None])),
            Arc::new(arrow::array::UInt32Array::from(vec![Some(u32::MAX), None])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![Some(1), None]).with_timezone_opt(ts_zone),
            ),
            Arc::new(arrow::array::LargeStringArray::from(vec![Some("x"), None])),
            Arc::new(arrow::array::BinaryArray::from(vec![
                Some(b"y".as_slice()),
                None,
            ])),
            Arc::new(items.finish()),
            Arc::new(renamed.finish()),
        ],
    )
}

/// Remembered conform plans conform exactly as a fresh plan does, and a
/// second batch of the same sent shape reuses the first one's plan.
///
/// # Panics
///
/// Panics when the registered schema does not convert, a batch is
/// refused, the remembered result differs from the fresh one, or the
/// second batch rebuilds the plan.
#[test]
fn remembered_conform_plan_matches_a_fresh_plan_and_is_reused() {
    let registered = Arc::new(
        crate::tables::iceberg_schema_for(&Schema::new(cast_table_columns()))
            .expect("the registered schema converts to Iceberg"),
    );
    let plans = super::ConformPlans::default();

    let first = plans
        .conform(&narrow_spellings(Some("UTC")), &registered)
        .expect("the first batch conforms");
    let second = plans
        .conform(&narrow_spellings(Some("UTC")), &registered)
        .expect("the second batch conforms");

    assert_eq!(
        first,
        super::conform_to_registered(&narrow_spellings(Some("UTC")), &registered)
            .expect("a fresh plan conforms")
    );
    assert!(
        Arc::ptr_eq(&first.schema(), &second.schema()),
        "the second batch of one sent shape reuses the remembered plan"
    );
}

/// The selected schema's top-level requiredness decides which nulls a
/// scalar may carry, whatever the sender's Arrow field declares.
///
/// A nullable sent field holding a null is refused for a required
/// registered column; the same field holding only values conforms as
/// required; an optional registered column keeps its null.
///
/// # Panics
///
/// Panics when a registered schema does not convert, a required column
/// admits a null, valid values are refused or keep the sender's
/// nullability, or an optional column refuses its null.
#[test]
fn registered_requiredness_decides_scalar_nulls() {
    let registered = |nullable| {
        crate::tables::iceberg_schema_for(&Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            nullable,
        )]))
        .expect("the registered schema converts to Iceberg")
    };
    let sent = |values: Vec<Option<i64>>| {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "value",
                DataType::Int64,
                true,
            )])),
            vec![Arc::new(arrow::array::Int64Array::from(values))],
        )
        .expect("the sent batch satisfies its own schema")
    };

    assert!(matches!(
        conform_to_registered(&sent(vec![Some(1), None]), &registered(false)),
        Err(ScribeError::InvalidFrame)
    ));
    let valid = conform_to_registered(&sent(vec![Some(1), Some(2)]), &registered(false))
        .expect("non-null values conform to a required column");
    assert!(!valid.schema().field(0).is_nullable());
    let optional = conform_to_registered(&sent(vec![Some(1), None]), &registered(true))
        .expect("an optional column keeps its null");
    assert_eq!(optional.column(0).null_count(), 1);
}

/// Spellings Iceberg stores as the registered column type are cast to it.
///
/// Each [`narrow_spellings`] column decodes to exactly the registered
/// layout, nested names included, with its values intact.
///
/// # Panics
///
/// Panics when the batch is refused, a column keeps its sent layout, or a
/// value is lost.
#[test]
fn same_iceberg_type_spellings_cast_to_the_registered_type() {
    let stamped = decode_for_cast_table(narrow_spellings(Some("UTC")))
        .expect("same-Iceberg-type spellings are accepted");

    for declared in &cast_table_columns() {
        let schema = stamped.schema();
        let arrived = schema
            .field_with_name(declared.name())
            .expect("declared field");
        assert_eq!(
            super::layout(arrived.data_type()),
            super::layout(declared.data_type()),
            "`{}` arrives as {:?}",
            declared.name(),
            arrived.data_type()
        );
        let column = stamped
            .column_by_name(declared.name())
            .expect("declared column");
        assert_eq!(
            column.null_count(),
            1,
            "`{}` keeps its null",
            declared.name()
        );
    }
    let ints = stamped
        .column_by_name("u")
        .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
        .expect("u is Int64");
    assert_eq!(ints.value(0), i64::from(u32::MAX));
}

/// A zoned timestamp in any display zone is stored as the same instant
/// under the `+00:00` label.
///
/// # Panics
///
/// Panics when a zone label is refused, kept, or changes the instant.
#[test]
fn a_zone_label_never_changes_the_instant() {
    for zone in ["America/Chicago", "-05:00", "+09:00"] {
        let stamped = decode_for_cast_table(narrow_spellings(Some(zone)))
            .unwrap_or_else(|error| panic!("`{zone}` is accepted: {error:?}"));

        let ts = stamped
            .column_by_name("ts")
            .and_then(|column| column.as_any().downcast_ref::<TimestampMicrosecondArray>())
            .expect("ts is a microsecond timestamp");
        assert_eq!(ts.timezone(), Some(iceberg::arrow::UTC_TIME_ZONE), "{zone}");
        assert_eq!(ts.value(0), 1, "{zone}");
    }
}

/// A naive timestamp is a wall-clock reading with no instant, so it is
/// refused for a zoned column rather than guessed as UTC.
///
/// # Panics
///
/// Panics when the naive batch is accepted.
#[test]
fn a_naive_timestamp_is_refused_for_a_zoned_column() {
    assert!(matches!(
        decode_for_cast_table(narrow_spellings(None)),
        Err(ScribeError::FingerprintMismatch { .. })
    ));
}

/// A wider `Int64` sent for an `Int32` column is a different Iceberg type
/// and is refused rather than cast.
///
/// # Panics
///
/// Panics when the wider batch is accepted.
#[test]
fn a_wider_type_is_refused() {
    let wider = batch(
        vec![Field::new("i", DataType::Int64, true)],
        vec![Arc::new(Int64Array::from(vec![Some(1_i64)]))],
    );

    assert!(matches!(
        decode_for_cast_table(wider),
        Err(ScribeError::FingerprintMismatch { .. })
    ));
}

/// A canonical built-in's validator refusal reaches the caller unchanged.
///
/// An undeclared column also changes the storage fingerprint, so this
/// proves the table's validator runs first and its catalogued
/// `UndeclaredField` is not reduced to a fingerprint mismatch.
///
/// # Panics
///
/// Panics when the definition is missing or the decode does not refuse
/// with the catalogued `UndeclaredField`.
#[test]
fn canonical_validator_refusal_keeps_its_catalogued_code() {
    let definition =
        crate::tables::builtin_table("traces", "spans").expect("spans is built in");
    let mut fields = (definition.arrow_fields)();
    fields.push(Field::new("surprise", DataType::Utf8, true));
    let rows = RecordBatch::new_empty(Arc::new(Schema::new(fields)));

    let refusal = decode(
        ipc_payload(&rows),
        &DecodeContext {
            attribution: Attribution::direct(principal().id).into(),
            workload: None,
            card_scope: principal().card_scope(),
            dimensions: None,
            expected_schema_fingerprint: Some(SchemaFingerprint((definition
                .schema_fingerprint)(
            ))),
            request_id: &RequestId::now_v7(),
            receipt_micros: receipt_now(),
            definition: Some(definition),
            registered_schema: None,
            conform: None,
        },
    )
    .expect_err("an undeclared column is refused");

    assert!(
        matches!(
            refusal,
            ScribeError::ContractViolation(BifrostError::UndeclaredField { ref field, row: 0 })
                if field == "surprise"
        ),
        "{refusal:?}"
    );
}

/// A raw Arrow writer's `series_id` is replaced by the one the point's
/// identity derives, so admission stores the OTLP path's id.
///
/// # Panics
///
/// Panics when the point does not project or decode, or the decoded id
/// is the forged one rather than the projected one.
#[test]
fn a_raw_metric_series_id_is_overwritten_at_admission() {
    use arrow::array::FixedSizeBinaryArray;
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value};
    use wyrd_tonic::otlp::metrics::v1::{
        Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
        number_data_point,
    };

    let request = [ResourceMetrics {
        scope_metrics: vec![ScopeMetrics {
            metrics: vec![Metric {
                name: "queue.depth".to_owned(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        attributes: vec![KeyValue {
                            key: "queue".to_owned(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::StringValue("jobs".to_owned())),
                            }),
                        }],
                        time_unix_nano: 20,
                        value: Some(number_data_point::Value::AsInt(4)),
                        ..NumberDataPoint::default()
                    }],
                })),
                ..Metric::default()
            }],
            ..ScopeMetrics::default()
        }],
        ..ResourceMetrics::default()
    }];
    let (projected, _) =
        crate::tables::metrics::project_resource_metrics(&request, None, usize::MAX)
            .expect("the gauge projects");
    let projected = crate::tables::signal::without_correlation_columns(&projected)
        .expect("correlation columns split off");
    let series_ids = |batch: &RecordBatch| {
        batch
            .column_by_name("series_id")
            .and_then(|column| column.as_any().downcast_ref::<FixedSizeBinaryArray>())
            .expect("series_id is FixedSizeBinary(16)")
            .value(0)
            .to_vec()
    };
    let expected = series_ids(&projected);
    let at = projected.schema().index_of("series_id").expect("series_id");
    let mut columns = projected.columns().to_vec();
    columns[at] = Arc::new(
        FixedSizeBinaryArray::try_from_iter([[0xab_u8; 16]].into_iter()).expect("forged id"),
    );
    let raw = RecordBatch::try_new(projected.schema(), columns).expect("raw batch");
    let definition =
        crate::tables::builtin_table("metrics", "points").expect("points is built in");

    let decoded = decode(
        ipc_payload(&raw),
        &DecodeContext {
            attribution: Attribution::direct(principal().id).into(),
            workload: None,
            card_scope: principal().card_scope(),
            dimensions: None,
            expected_schema_fingerprint: Some(SchemaFingerprint((definition
                .schema_fingerprint)(
            ))),
            request_id: &RequestId::now_v7(),
            receipt_micros: receipt_now(),
            definition: Some(definition),
            registered_schema: None,
            conform: None,
        },
    )
    .expect("the raw point decodes");

    assert_eq!(series_ids(&decoded), expected);
    assert_ne!(series_ids(&decoded), vec![0xab_u8; 16]);
}

/// A decision projected for the audit log decodes, row-attributed, with
/// the decision's own subject/actor pair and request in the envelope.
///
/// The delivering frame's request and transport identity must never
/// replace the decision's, so the carried values survive stamping.
///
/// # Panics
///
/// Panics when the decode refuses the row or the pair or request is not
/// the decision's own.
#[test]
fn audit_rows_keep_their_own_subject_and_actor() {
    let definition =
        crate::tables::builtin_table("system", "audit_log").expect("audit_log is built in");
    let pair = Attribution::new(
        PrincipalId::new(Uuid::now_v7()),
        PrincipalId::new(Uuid::now_v7()),
    );
    let event = wyrd_spec::vala::api::AuditEvent::new(
        RequestId::now_v7(),
        None,
        "cards.read".to_owned(),
        "cards".to_owned(),
        None,
        pair,
        wyrd_spec::auth::PrincipalKindTag::User,
        "cards:read".to_owned(),
        wyrd_spec::vala::api::AuditOutcome::Allowed,
    );
    let rows = crate::tables::staged::StagedRow::project(&[
        crate::tables::audit::projection::stage_audit_event(event.clone(), chrono::Utc::now())
            .expect("valid projection"),
    ])
    .expect("one row builds");

    let decoded = decode(
        ipc_payload(&rows),
        &DecodeContext {
            attribution: StampedAttribution::Rows,
            workload: None,
            card_scope: None,
            dimensions: None,
            expected_schema_fingerprint: Some(SchemaFingerprint((definition
                .schema_fingerprint)(
            ))),
            request_id: &RequestId::now_v7(),
            receipt_micros: receipt_now(),
            definition: Some(definition),
            registered_schema: None,
            conform: None,
        },
    )
    .expect("an audit decision decodes");

    let text = |name: &str| {
        decoded
            .column_by_name(name)
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .map(|column| column.value(0).to_owned())
    };
    assert_eq!(
        text(SUB_PRINCIPAL_ID),
        Some(pair.sub_principal_id.to_string())
    );
    assert_eq!(
        text(ACT_PRINCIPAL_ID),
        Some(pair.act_principal_id.to_string())
    );
    assert_eq!(
        text(WYRD_REQUEST_ID),
        Some(event.request_id.as_str().to_owned()),
        "the decision's request, not the delivering frame's"
    );
}

/// Doubles `projected` into two rows whose shared dimensions are all the
/// forged label `"forged"`, then appends each row's workload and subject
/// Card uid from `origins`.
///
/// # Panics
///
/// Panics when a column cannot be doubled or the batch does not build.
fn forged_dimension_rows(
    projected: &RecordBatch,
    origins: [(Option<&str>, Option<&str>); 2],
) -> RecordBatch {
    let schema = projected.schema();
    let mut fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    let mut columns: Vec<ArrayRef> = fields
        .iter()
        .zip(projected.columns())
        .map(|(field, column)| {
            if crate::tables::SHARED_DIMENSIONS.contains(&field.name().as_str()) {
                Arc::new(StringArray::from(vec!["forged"; 2])) as ArrayRef
            } else {
                arrow::compute::concat(&[column.as_ref(), column.as_ref()]).expect("two rows")
            }
        })
        .collect();
    for (name, column) in [
        (WORKLOAD_CARD_UID, origins.map(|(workload, _)| workload)),
        (SUBJECT_CARD_UID, origins.map(|(_, subject)| subject)),
    ] {
        fields.push(Field::new(name, DataType::Utf8, true));
        columns.push(Arc::new(StringArray::from(column.to_vec())));
    }
    batch(fields, columns)
}

/// Frame dimensions in `prod` describing `subject` as the Agent `planner`
/// and `checkout` and `billing` as the Services of those names, all at
/// version `2`.
fn planner_checkout_billing_dimensions(
    subject: &CardUid,
    checkout: &CardUid,
    billing: &CardUid,
) -> crate::tables::FrameDimensions {
    let descriptor = |kind, name: &str| crate::tables::CardDescriptor {
        kind,
        name: name.to_owned(),
        version: "2".to_owned(),
    };
    crate::tables::FrameDimensions {
        environment: Some("prod".to_owned()),
        cards: vec![
            (
                subject.clone(),
                descriptor(wyrd_spec::envelope::CardKind::Agent, "planner"),
            ),
            (
                checkout.clone(),
                descriptor(wyrd_spec::envelope::CardKind::Service, "checkout"),
            ),
            (
                billing.clone(),
                descriptor(wyrd_spec::envelope::CardKind::Service, "billing"),
            ),
        ],
    }
}

/// A built-in table's shared dimensions are stamped from the frame's
/// accepted context over whatever the rows carried: each row's Service
/// from its own workload, so a mixed-origin frame keeps every origin, a
/// row without a described workload keeps its observed Service, a row
/// without a subject gets null subject columns, and a subject without a
/// descriptor refuses.
///
/// # Panics
///
/// Panics when a stamped dimension or the refusal differs.
#[test]
fn built_in_rows_take_their_dimensions_from_the_frame_context() {
    let definition =
        crate::tables::builtin_table("system", "audit_log").expect("audit_log is built in");
    let event = wyrd_spec::vala::api::AuditEvent::new(
        RequestId::now_v7(),
        None,
        "cards.read".to_owned(),
        "cards".to_owned(),
        None,
        Attribution::direct(PrincipalId::new(Uuid::now_v7())),
        wyrd_spec::auth::PrincipalKindTag::User,
        "cards:read".to_owned(),
        wyrd_spec::vala::api::AuditOutcome::Allowed,
    );
    let projected = crate::tables::staged::StagedRow::project(&[
        crate::tables::audit::projection::stage_audit_event(event, chrono::Utc::now())
            .expect("valid projection"),
    ])
    .expect("one row builds");
    let uid = || CardUid::new(Uuid::now_v7().to_string()).expect("card uid");
    let (subject, checkout, billing) = (uid(), uid(), uid());
    // Two rows, each naming its own workload and subject; every other
    // dimension the rows carry is a forged label.
    let rows = |origins| forged_dimension_rows(&projected, origins);
    let mut dimensions = planner_checkout_billing_dimensions(&subject, &checkout, &billing);
    let scope = [subject.clone()];
    let request_id = RequestId::now_v7();
    let principal = principal();
    let stamp = |origins, dimensions: &crate::tables::FrameDimensions| {
        let mut context = stamping_context(&principal, Some(&scope), &request_id);
        context.attribution = StampedAttribution::Rows;
        context.definition = Some(definition);
        context.dimensions = Some(dimensions);
        stamp_correlation_columns(&rows(origins), &context)
    };
    let text = |stamped: &RecordBatch, name: &str| {
        stamped
            .column_by_name(name)
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("a dimension is Utf8")
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let pair = |first: Option<&str>, second: Option<&str>| {
        vec![first.map(str::to_owned), second.map(str::to_owned)]
    };
    let both = |value: &str| pair(Some(value), Some(value));

    let mixed = [
        (Some(checkout.as_str()), Some(subject.as_str())),
        (Some(billing.as_str()), Some(subject.as_str())),
    ];
    let stamped = stamp(mixed, &dimensions).expect("attributed rows stamp");
    assert_eq!(
        text(&stamped, SERVICE_NAME),
        pair(Some("checkout"), Some("billing")),
        "each row keeps its own workload's Service"
    );
    assert_eq!(text(&stamped, SERVICE_VERSION), both("2"));
    assert_eq!(text(&stamped, DEPLOYMENT_ENVIRONMENT), both("prod"));
    assert_eq!(text(&stamped, SUBJECT_KIND), both("Agent"));
    assert_eq!(text(&stamped, SUBJECT_NAME), both("planner"));
    assert_eq!(text(&stamped, SUBJECT_VERSION), both("2"));

    dimensions.environment = None;
    let undescribed = uid();
    let unowned = stamp(
        [(None, None), (Some(undescribed.as_str()), None)],
        &dimensions,
    )
    .expect("unattributed rows stamp");
    assert_eq!(
        text(&unowned, SERVICE_NAME),
        both("forged"),
        "rows without a described workload keep their Service"
    );
    assert_eq!(text(&unowned, DEPLOYMENT_ENVIRONMENT), both("forged"));
    assert_eq!(
        text(&unowned, SUBJECT_NAME),
        pair(None, None),
        "no subject, no label"
    );

    dimensions.cards.retain(|(uid, _)| *uid != subject);
    assert!(
        matches!(stamp(mixed, &dimensions), Err(ScribeError::CardScopeDenied)),
        "a subject without a descriptor refuses"
    );
}

/// Stamping writes the one admission instant as `wyrd_ingested_at` on every
/// row and writes no per-row batch column.
///
/// # Panics
///
/// Panics when the stamped batch carries `wyrd_batch_id`, or when any row's
/// ingestion time differs from the admission instant in the context.
#[test]
fn stamping_writes_the_admission_instant_and_no_batch_column() {
    /// Fixed admission instant, distinct from any live clock reading, so every
    /// stamped row can be compared against one exact value.
    const ADMITTED_AT: i64 = 1_700_000_000_123_456;
    let rows = batch(
        vec![Field::new("value", DataType::Int64, false)],
        vec![Arc::new(Int64Array::from(vec![1_i64, 2_i64]))],
    );
    let principal = principal();
    let request_id = RequestId::now_v7();
    let mut context = stamping_context(&principal, None, &request_id);
    context.receipt_micros = ADMITTED_AT;

    let stamped = stamp_correlation_columns(&rows, &context).expect("stamp");

    assert!(
        stamped.schema().index_of("wyrd_batch_id").is_err(),
        "rows carry no per-row batch identity"
    );
    let ingested = stamped
        .column_by_name(WYRD_INGESTED_AT)
        .expect("ingestion time is stamped")
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .expect("ingestion time is a microsecond timestamp");
    assert!(
        ingested.iter().all(|value| value == Some(ADMITTED_AT)),
        "every row carries the admission instant"
    );
}

/// Stamping mints unique, strictly monotonic 16-byte UUIDv7 `wyrd_row_id`
/// values across byte-identical rows in one batch, and refuses a
/// caller-supplied `wyrd_row_id` column.
///
/// # Panics
///
/// Panics when `wyrd_row_id` is absent, wrong type, nullable, non-UUIDv7,
/// not strictly increasing across identical rows, or when a caller-supplied
/// `wyrd_row_id` is accepted.
#[test]
fn stamping_mints_unique_monotonic_row_ids_and_refuses_caller_supplied() {
    let identical = batch(
        vec![Field::new("value", DataType::Int64, false)],
        vec![Arc::new(Int64Array::from(vec![42_i64; 64]))],
    );
    let principal = principal();
    let request_id = RequestId::now_v7();
    let mut context = stamping_context(&principal, None, &request_id);
    context.expected_schema_fingerprint =
        Some(source_schema_fingerprint(identical.schema().as_ref()));

    let stamped =
        decode_rows(&identical, &context, false).expect("decode_rows stamps identical batch");
    let field = stamped
        .schema()
        .field_with_name(WYRD_ROW_ID)
        .expect("wyrd_row_id field")
        .clone();
    assert_eq!(field.data_type(), &DataType::FixedSizeBinary(16));
    assert!(!field.is_nullable());

    let row_ids = stamped
        .column_by_name(WYRD_ROW_ID)
        .expect("wyrd_row_id column")
        .as_any()
        .downcast_ref::<arrow::array::FixedSizeBinaryArray>()
        .expect("wyrd_row_id is FixedSizeBinary(16)");
    assert_eq!(row_ids.len(), 64);
    assert_eq!(row_ids.null_count(), 0);

    let mut previous: Option<&[u8]> = None;
    for row in 0..row_ids.len() {
        let raw = row_ids.value(row);
        let parsed = Uuid::from_slice(raw).expect("16-byte UUID");
        assert_eq!(parsed.get_version(), Some(uuid::Version::SortRand));
        if let Some(prev) = previous {
            assert!(
                prev < raw,
                "wyrd_row_id must be strictly monotonic within one batch"
            );
        }
        previous = Some(raw);
    }

    let forged = batch(
        vec![
            Field::new("value", DataType::Int64, false),
            Field::new(WYRD_ROW_ID, DataType::FixedSizeBinary(16), false),
        ],
        vec![
            Arc::new(Int64Array::from(vec![42_i64])),
            Arc::new(
                arrow::array::FixedSizeBinaryArray::try_from_iter(std::iter::once(
                    [0xaa_u8; 16],
                ))
                .expect("forged row id"),
            ),
        ],
    );
    assert!(
        matches!(
            decode_rows(&forged, &context, false),
            Err(ScribeError::InvalidFrame)
        ),
        "caller-supplied wyrd_row_id must be refused"
    );
}

/// A row-attributed frame stamps each row's own subject and actor and
/// refuses a value that is not a principal id, while a frame pair still
/// refuses caller-supplied principal columns.
///
/// # Panics
///
/// Panics when a decode outcome or a stamped principal differs.
#[test]
fn row_attributed_frames_stamp_each_rows_own_pair() {
    let (first, second) = (
        PrincipalId::new(Uuid::now_v7()).to_string(),
        PrincipalId::new(Uuid::now_v7()).to_string(),
    );
    let rows = |sub: &str| {
        batch(
            vec![
                Field::new("value", DataType::Int64, false),
                Field::new(SUB_PRINCIPAL_ID, DataType::Utf8, false),
                Field::new(ACT_PRINCIPAL_ID, DataType::Utf8, false),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1_i64, 2_i64])),
                Arc::new(StringArray::from(vec![sub, second.as_str()])),
                Arc::new(StringArray::from(vec![second.as_str(), first.as_str()])),
            ],
        )
    };
    let attributed = rows(&first);
    let principal = principal();
    let request_id = RequestId::now_v7();
    let mut context = stamping_context(&principal, None, &request_id);
    context.expected_schema_fingerprint = Some(
        crate::contracts::projected_source_schema_fingerprint(attributed.schema().as_ref()),
    );
    assert!(
        matches!(
            decode_rows(&attributed, &context, false),
            Err(ScribeError::InvalidFrame)
        ),
        "a frame pair refuses caller-supplied principals"
    );

    context.attribution = StampedAttribution::Rows;
    let stamped = decode_rows(&attributed, &context, false).expect("row pairs decode");
    let text = |name: &str| {
        stamped
            .column_by_name(name)
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("a principal column is stamped")
            .iter()
            .map(|value| value.expect("stamped principals are non-null").to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(text(SUB_PRINCIPAL_ID), [first.clone(), second.clone()]);
    assert_eq!(text(ACT_PRINCIPAL_ID), [second.clone(), first.clone()]);
    assert!(matches!(
        decode_rows(&rows("not-a-principal"), &context, false),
        Err(ScribeError::InvalidFrame)
    ));
}

/// A row-attributed canonical span decodes with its producer's accepted
/// environment and request, while a public frame supplying either is
/// refused: a forged environment as a contract violation and a request as
/// a reserved column.
///
/// # Panics
///
/// Panics when the span fixture does not project, or a decode outcome or
/// carried value differs.
#[test]
fn row_attributed_spans_carry_their_accepted_environment_and_request() {
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    let definition =
        crate::tables::builtin_table("traces", "spans").expect("spans is built in");
    let resource = ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans: vec![Span {
                trace_id: vec![1; 16],
                span_id: vec![2; 8],
                name: "chat".to_owned(),
                start_time_unix_nano: 1,
                end_time_unix_nano: 2,
                ..Span::default()
            }],
            ..ScopeSpans::default()
        }],
        ..ResourceSpans::default()
    };
    let (projected, _) =
        crate::tables::traces::project_resource_spans(&[resource], None, usize::MAX)
            .expect("the span projects");
    let with = |carried: &[(&str, &str)]| {
        let schema = projected.schema();
        let mut fields: Vec<Field> =
            schema.fields().iter().map(|f| f.as_ref().clone()).collect();
        let mut columns = projected.columns().to_vec();
        for (name, value) in carried {
            let column = Arc::new(StringArray::from(vec![*value])) as ArrayRef;
            if let Ok(index) = schema.index_of(name) {
                columns[index] = column;
            } else {
                fields.push(Field::new(*name, DataType::Utf8, false));
                columns.push(column);
            }
        }
        batch(fields, columns)
    };
    let request = RequestId::now_v7();
    let pair = PrincipalId::new(Uuid::now_v7()).to_string();
    let principal = principal();
    let frame_request = RequestId::now_v7();
    let mut context = stamping_context(&principal, None, &frame_request);
    context.definition = Some(definition);
    context.expected_schema_fingerprint =
        Some(SchemaFingerprint((definition.schema_fingerprint)()));
    context.attribution = StampedAttribution::Rows;
    let stamped = decode_rows(
        &with(&[
            (DEPLOYMENT_ENVIRONMENT, "prod"),
            (WYRD_REQUEST_ID, request.as_str()),
            (SUB_PRINCIPAL_ID, &pair),
            (ACT_PRINCIPAL_ID, &pair),
        ]),
        &context,
        false,
    )
    .expect("an accepted origin decodes");
    let text = |name: &str| {
        stamped
            .column_by_name(name)
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("the column is Utf8")
            .value(0)
            .to_owned()
    };
    assert_eq!(text(DEPLOYMENT_ENVIRONMENT), "prod");
    assert_eq!(text(WYRD_REQUEST_ID), request.as_str());

    context.attribution = Attribution::direct(principal.id).into();
    let forged = decode_rows(&with(&[(DEPLOYMENT_ENVIRONMENT, "prod")]), &context, false);
    assert!(
        matches!(
            forged,
            Err(ScribeError::ContractViolation(
                BifrostError::SchemaParse { .. }
            ))
        ),
        "a public environment must derive from the resource: {forged:?}"
    );
    assert!(
        matches!(
            decode_rows(
                &with(&[(WYRD_REQUEST_ID, request.as_str())]),
                &context,
                false
            ),
            Err(ScribeError::InvalidFrame)
        ),
        "a public frame never supplies its request"
    );
}

#[test]
fn ingress_cpu_runs_on_named_rayon_thread() {
    assert!(
        ScribeIngressCpuPool::new(1)
            .worker_name()
            .starts_with("wyrd-scribe-ingress-cpu-")
    );
}

#[tokio::test]
async fn ingress_cpu_runs_bounded_projection_jobs_on_its_lane() {
    let pool = ScribeIngressCpuPool::new_with_capacity(1, 1);
    let worker_name = pool
        .run(None, || {
            Ok(std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned())
        })
        .await
        .expect("projection job completes");
    assert!(worker_name.starts_with("wyrd-scribe-ingress-cpu-"));
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.depth, 0);
    assert_eq!(snapshot.completed, 1);
    assert_eq!(snapshot.failed, 0);
    assert_eq!(snapshot.panicked, 0);
}

#[tokio::test]
async fn rayon_lane_panic_releases_permit_and_returns_typed_error() {
    let pool = ScribeIngressCpuPool::new_with_capacity(1, 1);
    let error = pool
        .run(None, || -> Result<(), crate::contracts::ScribeError> {
            panic!("intentional lane panic");
        })
        .await
        .expect_err("panic must become a typed error");
    assert!(matches!(
        error,
        crate::contracts::ScribeError::Internal { .. }
    ));
    let result = pool
        .run(None, || Ok::<_, crate::contracts::ScribeError>(()))
        .await;
    assert!(result.is_ok(), "panic must release the queue permit");
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.depth, 0);
    assert_eq!(snapshot.panicked, 1);
}

/// An already-idle lane must settle the drain without needing a wake edge.
///
/// The lane worker publishes `notify_waiters()` only on a terminal, so a
/// drain that arrives after the last job finished will never see another
/// edge. It has to observe the zeroed counter directly or hang.
#[tokio::test]
async fn drain_returns_immediately_when_lane_is_already_idle() {
    let depth = AtomicUsize::new(0);
    let drained = Notify::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_lane_drained(&depth, &drained),
    )
    .await
    .expect("an idle lane must not park the drain");
}

/// A terminal published concurrently with the drain must still wake it.
///
/// Covers the ordinary concurrent case: a worker reaches its terminal on
/// another thread while the drain is waiting, and the drain settles rather
/// than parking. This is coverage, **not** a lost-wakeup regression test —
/// the lost-wakeup window in the pre-`enable` implementation spans only the
/// few instructions between sampling `depth` and registering the waiter,
/// and a sibling thread cannot be steered into it (this test passes against
/// the unfixed implementation). The registration-before-sample ordering in
/// [`wait_lane_drained`] rests on Tokio's documented `Notified::enable`
/// contract, not on this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_observes_terminal_published_concurrently() {
    for iteration in 0..2_000 {
        let depth = Arc::new(AtomicUsize::new(1));
        let drained = Arc::new(Notify::new());
        let worker_depth = Arc::clone(&depth);
        let worker_drained = Arc::clone(&drained);
        // Mirror a lane worker terminal exactly: decrement, then notify.
        let worker = std::thread::spawn(move || {
            worker_depth.fetch_sub(1, Ordering::AcqRel);
            worker_drained.notify_waiters();
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_lane_drained(&depth, &drained),
        )
        .await
        .unwrap_or_else(|_| {
            panic!("drain missed a concurrent terminal on iteration {iteration}")
        });
        worker.join().expect("lane terminal thread");
    }
}

/// Draining the production ingress pool settles after real submitted work.
///
/// Exercises the drain through `ScribeIngressCpuPool::drain`, so the Rayon
/// closure — not a hand-built counter — is what publishes the terminal,
/// and asserts the lane's own counter reaches zero with it. Guards the
/// production drain path against ordinary regressions such as a missing
/// notify or a counter that never settles; it does not reach the narrow
/// lost-wakeup interleaving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ingress_pool_drain_settles_after_submitted_work() {
    let pool = ScribeIngressCpuPool::new(2);
    for iteration in 0..500 {
        let job = pool.run(None, || Ok::<_, crate::contracts::ScribeError>(()));
        let (job_result, drain_result) = tokio::join!(
            job,
            tokio::time::timeout(std::time::Duration::from_secs(5), pool.drain())
        );
        assert!(job_result.is_ok(), "lane job {iteration} must succeed");
        drain_result
            .unwrap_or_else(|_| panic!("ingress drain parked on iteration {iteration}"));
        assert_eq!(pool.snapshot().depth, 0);
    }
}

#[test]
fn persistence_cpu_runs_on_separate_named_rayon_thread() {
    assert!(
        ScribePersistenceCpuPool::new(1)
            .worker_name()
            .starts_with("wyrd-scribe-persistence-cpu-")
    );
}

/// Canceling an awaiter cannot release bytes still owned by detached Rayon work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canceled_persistence_waiter_retains_memory_until_job_exit() {
    let roles = BifrostRuntimeResources::composed_for_test(
        1024 * 1024 * 1024,
        1024 * 1024 * 1024,
        [BifrostRole::Scribe],
    );
    let scribe = roles.scribe().expect("Scribe role");
    let memory = scribe
        .try_reserve_ingress(ScribeMemoryCategory::Raw, 4096)
        .expect("root-backed test lease");
    let pool = ScribePersistenceCpuPool::new(1);
    let submitted = pool.clone();
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let waiter = tokio::spawn(async move {
        submitted
            .submit(ScribePersistenceCpuOp::HoldMemory(Box::new(
                super::HoldMemoryOp {
                    memory,
                    started: started_tx,
                    release: release_rx,
                },
            )))
            .await
    });
    tokio::task::spawn_blocking(move || started_rx.recv())
        .await
        .expect("start waiter")
        .expect("detached job started");
    waiter.abort();
    assert_eq!(
        scribe
            .snapshot()
            .expect("charged snapshot")
            .scribe_memory_used_bytes,
        4096
    );
    release_tx.send(()).expect("release detached job");
    pool.drain().await;
    assert_eq!(
        scribe
            .snapshot()
            .expect("settled snapshot")
            .scribe_memory_used_bytes,
        0
    );
}

/// The process workload manager of a one-lane test process.
fn one_lane() -> WorkloadManager {
    wyrd_runtime::resources::ProcessResources::new(
        std::num::NonZeroUsize::MIN,
        1 << 30,
        1 << 30,
    )
    .workloads()
    .clone()
}

/// Waits, bounded, until `count` acquirers queue for a lane.
fn await_waiting(workloads: &WorkloadManager, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while workloads.lanes().waiting() < count {
        assert!(
            std::time::Instant::now() < deadline,
            "no Scribe job queued for the held lane"
        );
        std::thread::yield_now();
    }
}

/// An ingress job waits for a shared CPU lane another workload holds and
/// then runs as its tenant's Bifrost work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_jobs_run_on_the_shared_cpu_lanes() {
    let workloads = one_lane();
    let gateway = workloads.begin(Workload::Gateway, None, None);
    let held = workloads.lanes().acquire(gateway.context()).await;
    let mut pool = ScribeIngressCpuPool::new_with_capacity(1, 1);
    pool.join_lanes(&workloads);
    let tenant = wyrd_spec::ids::DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id");
    let job = tokio::spawn(async move {
        pool.run(Some(tenant), || {
            Ok(wyrd_runtime::resources::WorkContext::current())
        })
        .await
    });
    let waiter = workloads.clone();
    tokio::task::spawn_blocking(move || await_waiting(&waiter, 1))
        .await
        .expect("waiting check");
    drop(held);
    let context = job
        .await
        .expect("ingress waiter")
        .expect("ingress job completes")
        .expect("the job runs on a lane");
    assert_eq!(context.workload, Workload::Bifrost);
    assert_eq!(
        context.tenant,
        Some(tenant),
        "the lane serves the job's tenant"
    );
}

/// Under critical allocator pressure with ledger room, a fresh external
/// write is refused admission as busy, the existing capacity answer, while
/// accepted persistence still runs; once pressure recovers a fresh write
/// is admitted again.
///
/// # Panics
/// Panics when fresh ingress runs under critical pressure, persistence
/// does not drain, or ingress stays refused after recovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn critical_pressure_refuses_fresh_ingress_but_drains_persistence() {
    use wyrd_runtime::resources::PressureState;
    let roles = BifrostRuntimeResources::composed_for_test(
        1024 * 1024 * 1024,
        1024 * 1024 * 1024,
        [BifrostRole::Scribe],
    );
    let memory = roles
        .scribe()
        .expect("Scribe role")
        .try_reserve_ingress(ScribeMemoryCategory::Raw, 4096)
        .expect("root-backed test lease");
    let workloads = one_lane();
    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    let mut ingress = ScribeIngressCpuPool::new_with_capacity(1, 1);
    ingress.join_lanes(&workloads);
    let mut persistence = ScribePersistenceCpuPool::new(1);
    persistence.join_lanes(&workloads);
    let tenant = wyrd_spec::ids::DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id");

    let refused = ingress.admit(Some(tenant)).map(|_| ());
    assert!(
        matches!(refused, Err(ScribeError::IngestBusy { .. })),
        "fresh ingress is refused under critical pressure: {refused:?}"
    );
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    release_tx.send(()).expect("pre-released job");
    // The stalled-ownership job always ends with its own sentinel error.
    let _ = persistence
        .submit(ScribePersistenceCpuOp::HoldMemory(Box::new(
            super::HoldMemoryOp {
                memory,
                started: started_tx,
                release: release_rx,
            },
        )))
        .await;
    assert!(
        started_rx.try_recv().is_ok(),
        "accepted persistence drains under critical pressure"
    );

    overcommitted.set(0);
    workloads.sample(0);
    assert!(
        ingress
            .admit(Some(tenant))
            .expect("a fresh write is admitted once pressure recovers")
            .is_some()
    );
}

/// A persistence job waits for a shared CPU lane another workload holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistence_jobs_run_on_the_shared_cpu_lanes() {
    let roles = BifrostRuntimeResources::composed_for_test(
        1024 * 1024 * 1024,
        1024 * 1024 * 1024,
        [BifrostRole::Scribe],
    );
    let memory = roles
        .scribe()
        .expect("Scribe role")
        .try_reserve_ingress(ScribeMemoryCategory::Raw, 4096)
        .expect("root-backed test lease");
    let workloads = one_lane();
    let gateway = workloads.begin(Workload::Gateway, None, None);
    let held = workloads.lanes().acquire(gateway.context()).await;
    let mut pool = ScribePersistenceCpuPool::new(1);
    pool.join_lanes(&workloads);
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    release_tx.send(()).expect("pre-released job");
    let submitted = pool.clone();
    let job = tokio::spawn(async move {
        submitted
            .submit(ScribePersistenceCpuOp::HoldMemory(Box::new(
                super::HoldMemoryOp {
                    memory,
                    started: started_tx,
                    release: release_rx,
                },
            )))
            .await
    });
    let waiter = workloads.clone();
    tokio::task::spawn_blocking(move || await_waiting(&waiter, 1))
        .await
        .expect("waiting check");
    assert!(
        started_rx.try_recv().is_err(),
        "the job waits while the lane is held"
    );
    drop(held);
    // The stalled-ownership job always ends with its own sentinel error.
    let _ = job.await.expect("persistence waiter");
    assert!(
        started_rx.try_recv().is_ok(),
        "the job ran once the lane was released"
    );
}

/// Builds a two-shard WAL for cleanup tests.
fn cleanup_wal() -> (tempfile::TempDir, crate::scribe::wal::WalWriter) {
    let wal_root = tempfile::TempDir::new().expect("WAL directory");
    let writer = crate::scribe::wal::WalWriter::new(
        wal_root.path(),
        [3_u8; 16],
        2,
        crate::scribe::wal::WalConfig::default(),
    )
    .expect("WAL writer");
    (wal_root, writer)
}

/// Names a segment that was never written; cleanup tolerates it.
fn segment(name: &str) -> WalSegmentRef {
    WalSegmentRef {
        path: std::path::PathBuf::from(name),
    }
}

/// Background WAL cleanup runs on the pool's extra threads, so a held
/// retirement never keeps a foreground sync from running, even when only
/// one worker is configured.
///
/// One worker gets one background permit and one extra thread. With
/// shard 0's retirement held on that thread, shard 1's waits for the
/// permit before it reaches the lane, while a sync still runs on the
/// configured worker. Drain waits for both shards' cleanup.
///
/// # Panics
///
/// Panics if shard 1's retirement reaches the lane while shard 0 holds
/// the only permit, the sync waits behind cleanup, or drain returns early.
#[tokio::test]
async fn background_cleanup_never_holds_every_wal_worker() {
    const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
    let (_root, writer) = cleanup_wal();
    let lane = ScribeWalIoPool::new(1);
    let shard = |id| {
        ScribeWalCleanup::new(
            lane.clone(),
            writer.handle_for_shard(id).expect("WAL handle"),
        )
    };
    let (first, second) = (shard(0), shard(1));
    let (reached, release) = lane.hold_next_for_test(WalHoldKind::Retire);

    first.retire(vec![segment("first.wal")], crate::scribe::wal::WalLsn::END);
    tokio::time::timeout(BOUND, reached)
        .await
        .expect("the first retirement runs")
        .expect("the hold reports");
    second.retire(vec![segment("second.wal")], crate::scribe::wal::WalLsn::END);
    tokio::task::yield_now().await;
    assert_eq!(
        lane.retire_submissions_for_test(),
        1,
        "the second retirement waits for the only background permit"
    );
    tokio::time::timeout(
        BOUND,
        lane.submit(ScribeWalIoOp::SyncWal {
            wal: writer.handle_for_shard(0).expect("WAL handle"),
            segments: Vec::new(),
        }),
    )
    .await
    .expect("a sync does not wait behind background cleanup")
    .expect("the sync completes");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), lane.drain())
            .await
            .is_err(),
        "drain waits for held background cleanup"
    );

    drop(release);
    tokio::time::timeout(BOUND, lane.drain())
        .await
        .expect("drain returns once cleanup ends");
    assert_eq!(lane.retire_submissions_for_test(), 2);
}

/// Cleanup handed off while a shard's batch runs merges into one next
/// batch, so a slow disk cannot pile up waiting tasks, and a waiter is
/// answered only after the work handed off before it.
///
/// # Panics
///
/// Panics if the held batch does not run, the waiter is answered before
/// the merged batch, or the three later retirements run as more than one
/// batch.
#[tokio::test]
async fn cleanup_handed_off_during_a_batch_merges_into_one_batch() {
    const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
    let (_root, writer) = cleanup_wal();
    let lane = ScribeWalIoPool::new(1);
    let cleanup = ScribeWalCleanup::new(
        lane.clone(),
        writer.handle_for_shard(0).expect("WAL handle"),
    );
    let (reached, release) = lane.hold_next_for_test(WalHoldKind::Retire);

    cleanup.retire(vec![segment("held.wal")], crate::scribe::wal::WalLsn::END);
    tokio::time::timeout(BOUND, reached)
        .await
        .expect("the first batch runs")
        .expect("the hold reports");
    for name in ["a.wal", "b.wal", "c.wal"] {
        cleanup.retire(vec![segment(name)], crate::scribe::wal::WalLsn::END);
        // Let any task a hand-off spawned take its work before the next.
        tokio::task::yield_now().await;
    }
    let mut finished = cleanup.finished();
    tokio::task::yield_now().await;
    assert!(
        finished.try_recv().is_err(),
        "the waiter is not answered while earlier cleanup is held"
    );

    drop(release);
    tokio::time::timeout(BOUND, finished)
        .await
        .expect("the waiter is answered")
        .expect("the backlog answers before it exits")
        .expect("the boundary is reported as reached");
    assert_eq!(
        lane.retire_submissions_for_test(),
        2,
        "the three later retirements ran as one batch"
    );
    tokio::time::timeout(BOUND, lane.drain())
        .await
        .expect("drain returns once cleanup ends");
}

#[test]
fn wal_io_runs_on_separate_named_rayon_thread() {
    assert!(
        ScribeWalIoPool::new(1)
            .worker_name()
            .starts_with("wyrd-scribe-wal-io-")
    );
}

/// Every concrete execution lane publishes its closed idle gauge series at construction.
#[tokio::test(flavor = "current_thread")]
async fn scribe_execution_lanes_register_closed_idle_gauges() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let ingress = ScribeIngressCpuPool::new(1);
    let persistence = ScribePersistenceCpuPool::new(1);
    let wal_io = ScribeWalIoPool::new(1);

    let snapshot = recorder.snapshot();
    let expected = [
        "bifrost_scribe_lane_queued{lane=\"ingress\"}",
        "bifrost_scribe_lane_active{lane=\"ingress\"}",
        "bifrost_scribe_lane_queued{lane=\"persistence\"}",
        "bifrost_scribe_lane_active{lane=\"persistence\"}",
        "bifrost_scribe_lane_queued{lane=\"wal_io\"}",
        "bifrost_scribe_lane_active{lane=\"wal_io\"}",
    ];
    assert_eq!(snapshot.gauges.len(), expected.len());
    for series in expected {
        assert_eq!(snapshot.gauges.get(series), Some(&0.0), "{series}");
    }

    let worker_ingress = ingress.clone();
    let worker_persistence = persistence.clone();
    let worker_wal_io = wal_io.clone();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("lane test runtime")
            .block_on(exercise_lane_owners(
                &worker_ingress,
                &worker_persistence,
                &worker_wal_io,
            ));
    })
    .join()
    .expect("lane operation thread");

    for owner in [
        ingress.snapshot(),
        persistence.snapshot(),
        wal_io.snapshot(),
    ] {
        assert_eq!(owner.depth, 0);
        assert_eq!(owner.completed + owner.failed, 1);
    }

    let drained = recorder.snapshot();
    for series in expected {
        assert_eq!(drained.gauges.get(series), Some(&0.0), "{series}");
    }
}

/// Executes and drains one bounded operation through every concrete lane owner.
async fn exercise_lane_owners(
    ingress: &ScribeIngressCpuPool,
    persistence: &ScribePersistenceCpuPool,
    wal_io: &ScribeWalIoPool,
) {
    ingress
        .run(None, || Ok::<_, ScribeError>(()))
        .await
        .expect("ingress job");
    let replayed = ReplayedSealKey {
        stream: StreamIdentity::new(
            crate::stream_identity::NodeId::generate(),
            crate::stream_identity::WriterEpoch::new(1),
        ),
        seal_key: idle_seal_key(),
        shard_id: 0,
        wal_lane: 0,
        data_records: Vec::new(),
        append_metas: Vec::new(),
        wal_segments: Vec::new(),
        commits: Vec::new(),
    };
    let _ = persistence
        .submit(ScribePersistenceCpuOp::RestoreReplay {
            replayed: Box::new(replayed),
        })
        .await;
    let root = tempfile::tempdir().expect("WAL root");
    let writer = crate::scribe::wal::WalWriter::new(
        root.path(),
        *crate::stream_identity::NodeId::generate().as_bytes(),
        1,
        crate::scribe::wal::WalConfig::default(),
    )
    .expect("WAL writer");
    wal_io
        .submit(crate::scribe::execution_lanes::ScribeWalIoOp::SyncWal {
            wal: writer.handle_for_shard(0).expect("WAL handle"),
            segments: Vec::new(),
        })
        .await
        .expect("WAL sync");
    ingress.drain().await;
    persistence.drain().await;
    wal_io.drain().await;
}

/// Builds the stable owner-local seal key used by lane transition proof.
fn idle_seal_key() -> SealKey {
    SealKey::new(
        crate::test_support::tenant(),
        crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Bifrost, "idle"),
        crate::test_support::day_partition(2026, 1, 1),
    )
}

/// Incremental replay settlement never retains more than one completed group.
#[test]
fn replay_retirement_settlement_has_one_pending_group() {
    let root = tempfile::tempdir().expect("WAL root");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let writer = crate::scribe::wal::WalWriter::new(
        root.path(),
        *node.as_bytes(),
        1,
        crate::scribe::wal::WalConfig::default(),
    )
    .expect("WAL writer");
    let wal = writer.handle_for_shard(0).expect("WAL handle");
    let manifest_path = crate::scribe::replay::shard_manifest_path(root.path(), stream, 0);
    let shard_dir = manifest_path.parent().expect("shard directory");
    std::fs::create_dir_all(shard_dir).expect("shard directory");
    let seal_key = idle_seal_key();
    let mut settlement = ReplayRetirementSettlement::new(root.path());
    for index in 1_u64..=2 {
        let path = shard_dir.join(format!("{}.wal", index - 1));
        crate::scribe::wal::WalSegment::create(
            &path,
            crate::scribe::wal::SegmentHeader::new(*node.as_bytes(), 1, index - 1, 0),
        )
        .expect("retirement fixture");
        let segment = crate::scribe::wal::WalSegmentRef { path };
        wal.retain_segments(std::slice::from_ref(&segment))
            .expect("generation reference");
        let retirement = crate::scribe::shards::ReplayRetirement {
            wal: wal.clone(),
            segments: vec![segment.clone()],
            stream,
            seal_key: seal_key.clone(),
            sealed_lsn: crate::scribe::wal::WalLsn::new(index),
        };
        settlement.settle(&retirement, 0).expect("settlement");
        assert!(!segment.path.exists(), "settled segment retires");
        settlement
            .settle(&retirement, 0)
            .expect("settlement retry is idempotent");
    }
    assert_eq!(settlement.high_water(), 1);
    assert_eq!(
        crate::scribe::manifest::read_manifest(&manifest_path)
            .expect("manifest read")
            .expect("manifest")
            .get_sealed_lsn(&seal_key),
        Some(crate::scribe::wal::WalLsn::new(2))
    );
}

/// Projected payloads retain their caller-provided run identifier as the
/// correlation value used by the projected-observation path.
///
/// # Panics
///
/// Panics when the projected payload is refused or when its `run_id` column is
/// missing, not UTF-8, or not the caller's value.
#[test]
fn projected_run_id_remains_correlation_data() {
    let rows = batch(
        vec![Field::new("run_id", DataType::Utf8, false)],
        vec![Arc::new(StringArray::from(vec!["client-run"]))],
    );
    let error = decode(
        IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
            rows.clone(),
        ])),
        &DecodeContext {
            attribution: Attribution::direct(principal().id).into(),
            workload: None,
            card_scope: principal().card_scope(),
            dimensions: None,
            expected_schema_fingerprint: Some(source_schema_fingerprint(
                rows.schema().as_ref(),
            )),
            request_id: &RequestId::now_v7(),
            receipt_micros: receipt_now(),
            definition: None,
            registered_schema: None,
            conform: None,
        },
    )
    .expect("projected run_id is correlation data");
    let run_id = error
        .column_by_name("run_id")
        .expect("projected run_id remains present")
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("run_id is Utf8");
    assert_eq!(run_id.value(0), "client-run");
}

/// Encodes a `RecordBatch` as Arrow IPC bytes for native ingress tests.
fn ipc_bytes(b: &RecordBatch) -> Bytes {
    let mut payload = Vec::new();
    let mut w = StreamWriter::try_new(&mut payload, b.schema().as_ref()).expect("IPC writer");
    w.write(b).expect("IPC write");
    w.finish().expect("IPC finish");
    payload.into()
}

