/// Decode one native ingress payload with fixed request, batch-id, and
/// event-window fixtures, deriving the expected fingerprint from `schema`.
///
/// The `run_id` canonicalization cases differ only in their input schema, so
/// this helper keeps the boilerplate `decode` arguments out of each case.
///
/// # Errors
/// Returns the same [`ScribeError`] as [`decode`] when the payload fails
/// native decoding, schema validation, or physical-field canonicalization.
fn decode_native(
    payload: IngressPayload,
    principal: &Principal,
    schema: &Schema,
) -> Result<RecordBatch, ScribeError> {
    decode(
        payload,
        &DecodeContext {
            attribution: Attribution::direct(principal.id).into(),
            workload: None,
            card_scope: principal.card_scope(),
            dimensions: None,
            expected_schema_fingerprint: Some(source_schema_fingerprint(schema)),
            request_id: &RequestId::now_v7(),
            receipt_micros: receipt_now(),
            definition: None,
            registered_schema: None,
            conform: None,
        },
    )
}

/// Native payloads preserve one valid client run identifier while stamping
/// exactly one authoritative nullable `run_id` column for the physical record.
///
/// # Panics
///
/// Panics when the fixture Card does not parse, decode rejects the valid
/// Utf8 `run_id`, the output does not carry exactly one nullable Utf8
/// `run_id` holding the client value, or an Int64 or duplicated `run_id`
/// is accepted or refused with anything other than `InvalidFrame`.
#[test]
fn native_run_id_is_replaced_by_one_authoritative_nullable_field() {
    let card = CardRef::from_str("Service/python-integration-writer@1.0.0").expect("card");
    let card = CardRef {
        uid: Some(CardUid::new(Uuid::now_v7().to_string()).expect("card uid")),
        ..card
    };
    let principal = crate::test_support::scoped_service(
        vec![card.uid.clone().expect("resolved card uid")],
        PermissionSet::new(),
    );
    let rows = batch(
        vec![
            Field::new("value", DataType::Int64, false),
            Field::new("run_id", DataType::Utf8, false),
            Field::new(SUBJECT_CARD_UID, DataType::Utf8, false),
        ],
        vec![
            Arc::new(Int64Array::from(vec![1_i64])),
            Arc::new(StringArray::from(vec!["client-run"])),
            Arc::new(StringArray::from(vec![uid_text(&card)])),
        ],
    );
    let native = decode_native(
        IngressPayload::ArrowIpc(ipc_bytes(&rows)),
        &principal,
        rows.schema().as_ref(),
    )
    .expect("native run_id is preserved and canonicalized");
    assert_eq!(
        native
            .schema()
            .fields()
            .iter()
            .filter(|f| f.name() == "run_id")
            .count(),
        1
    );
    let run_id_index = native.schema().index_of("run_id").expect("native run_id");
    assert!(native.schema().field(run_id_index).is_nullable());
    let run_id = native
        .column(run_id_index)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("native run_id is Utf8");
    assert_eq!(run_id.value(0), "client-run");

    let invalid_type = batch(
        vec![Field::new("run_id", DataType::Int64, false)],
        vec![Arc::new(Int64Array::from(vec![1_i64]))],
    );
    let invalid = decode_native(
        IngressPayload::ArrowIpc(ipc_bytes(&invalid_type)),
        &principal,
        invalid_type.schema().as_ref(),
    )
    .expect_err("native run_id type is validated");
    assert!(matches!(invalid, ScribeError::InvalidFrame));

    let duplicate = batch(
        vec![
            Field::new("run_id", DataType::Utf8, false),
            Field::new("run_id", DataType::Utf8, false),
        ],
        vec![
            Arc::new(StringArray::from(vec!["first"])),
            Arc::new(StringArray::from(vec!["second"])),
        ],
    );
    let dup_err = decode_native(
        IngressPayload::ArrowIpc(ipc_bytes(&duplicate)),
        &principal,
        duplicate.schema().as_ref(),
    )
    .expect_err("duplicate native physical fields fail closed");
    assert!(matches!(dup_err, ScribeError::InvalidFrame));
}

/// A `card_uid` value outside the service principal's own Card scope is refused
/// during decode, before any writer admission sees the frame.
///
/// # Panics
///
/// Panics when decode accepts the out-of-scope row or refuses it with anything
/// other than `CardScopeDenied`.
#[test]
fn card_scope_rejects_before_writer_admission() {
    let card = resolved_card("Service/billing@1.0.0");
    let principal = crate::test_support::scoped_service(
        vec![card.uid.clone().expect("resolved card uid")],
        PermissionSet::new(),
    );
    let rows = batch(
        vec![Field::new(SUBJECT_CARD_UID, DataType::Utf8, false)],
        vec![Arc::new(StringArray::from(vec![
            Uuid::now_v7().to_string(),
        ]))],
    );
    let error = decode(
        IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
            rows.clone(),
        ])),
        &DecodeContext {
            attribution: Attribution::direct(principal.id).into(),
            workload: None,
            card_scope: principal.card_scope(),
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
    .expect_err("card outside scope");
    assert!(matches!(
        error,
        crate::contracts::ScribeError::CardScopeDenied
    ));
}

/// A duplicated Arrow column name is refused before any correlation or
/// managed-column work, on a dynamic table with no built-in definition.
///
/// `card_uid` is a permitted client correlation column rather than a
/// server-owned one, so a duplicate pair is removed wholesale by the later
/// projection while name lookup only ever sees the first occurrence. An
/// authorized (here null) first column could therefore hide a second,
/// out-of-scope assertion. The shared decode guard rejects the frame first.
///
/// # Panics
///
/// Panics when decode accepts the duplicated column or refuses it with anything
/// other than `InvalidFrame`.
#[test]
fn duplicate_arrow_column_names_fail_closed_for_dynamic_tables() {
    let rows = batch(
        vec![
            Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
            Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
        ],
        vec![
            Arc::new(StringArray::from(vec![None::<&str>])),
            Arc::new(StringArray::from(vec![Some(Uuid::now_v7().to_string())])),
        ],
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
    .expect_err("a duplicated column name fails closed before WAL");
    assert!(matches!(error, ScribeError::InvalidFrame));
}

/// Decode keeps the caller's field order and binds each value to its field by
/// name, so a payload whose fields are not in alphabetical order keeps every
/// value under its own name.
///
/// # Panics
///
/// Panics when decode refuses the payload, when the decoded fields change
/// order, or when either column's value moves to the other field.
#[test]
fn schema_fields_map_by_name_not_position() {
    let rows = batch(
        vec![
            Field::new("second", DataType::Int64, false),
            Field::new("first", DataType::Int64, false),
        ],
        vec![
            Arc::new(Int64Array::from(vec![2_i64])),
            Arc::new(Int64Array::from(vec![1_i64])),
        ],
    );
    let decoded = decode(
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
    .expect("schema is valid");
    assert_eq!(decoded.schema().field(0).name(), "second");
    assert_eq!(decoded.schema().field(1).name(), "first");
    assert_eq!(
        decoded
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        2
    );
    assert_eq!(
        decoded
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        1
    );
}

/// Decode finishes schema validation and server stamping before
/// acknowledgement: the decoded batch carries the principal, event-time,
/// ingestion-time, and request columns, and neither a tenant column nor a
/// per-row batch column.
///
/// # Panics
///
/// Panics when decode refuses the payload, when a stamped managed column is
/// missing, or when a tenant or batch-identity column is present.
#[test]
fn ipc_decode_schema_type_validation_and_stamping_precede_ack() {
    let rows = batch(
        vec![Field::new("value", DataType::Int64, false)],
        vec![Arc::new(Int64Array::from(vec![1_i64]))],
    );
    let decoded = decode(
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
    .expect("schema is valid");
    assert!(decoded.schema().index_of("data_tenant_id").is_err());
    assert!(decoded.schema().index_of(SUB_PRINCIPAL_ID).is_ok());
    assert!(decoded.schema().index_of(ACT_PRINCIPAL_ID).is_ok());
    assert!(decoded.schema().index_of("wyrd_batch_id").is_err());
    assert!(decoded.schema().index_of(WYRD_INGESTED_AT).is_ok());
    assert!(decoded.schema().index_of(WYRD_INGESTED_AT).is_ok());
    assert!(decoded.schema().index_of(WYRD_REQUEST_ID).is_ok());
}

/// The signed UID text of a resolved scope member, as a writer sends it.
///
/// # Panics
/// Panics when `card` carries no UID.
fn uid_text(card: &CardRef) -> String {
    card.uid
        .as_ref()
        .expect("resolved card carries a UID")
        .to_string()
}

/// Builds a card-scoped service principal used by native ingest arms.
///
/// # Panics
/// Panics when the static Card reference or the minted UUIDv7 Card UID
/// fails to parse.
fn scoped_service_principal() -> (Principal, CardRef) {
    let card = CardRef::from_str("Service/python-integration-writer@1.0.0").expect("card");
    let card = CardRef {
        uid: Some(CardUid::new(Uuid::now_v7().to_string()).expect("card uid")),
        ..card
    };
    let principal = crate::test_support::scoped_service(
        vec![card.uid.clone().expect("resolved card uid")],
        PermissionSet::new(),
    );
    (principal, card)
}

/// Encodes one record batch as a native Arrow IPC stream payload.
fn ipc_payload(rows: &RecordBatch) -> IngressPayload {
    let mut payload = Vec::new();
    let mut writer = StreamWriter::try_new(&mut payload, rows.schema().as_ref())
        .expect("IPC writer initializes");
    writer.write(rows).expect("IPC batch writes");
    writer.finish().expect("IPC writer finishes");
    IngressPayload::ArrowIpc(payload.into())
}

/// Field names of a stamped batch, in physical order.
fn stamped_field_names(batch: &RecordBatch) -> Vec<String> {
    batch
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect()
}

/// The canonical managed field-name order for a single `value` user column.
fn canonical_managed_order() -> Vec<String> {
    Schema::new(crate::tables::managed_columns::ensure_managed_columns(
        vec![Field::new("value", DataType::Int64, false)],
    ))
    .fields()
    .iter()
    .map(|field| field.name().clone())
    .collect()
}

/// A stamped native payload has the canonical managed field order the
/// Oracle's pinned sealed-fragment fingerprint requires.
///
/// # Panics
///
/// Panics when the payload is refused or when the stamped field order differs
/// from the canonical managed order.
#[test]
fn native_stamping_lands_in_canonical_managed_order() {
    let (principal, card) = scoped_service_principal();
    let rows = batch(
        vec![
            Field::new("value", DataType::Int64, false),
            Field::new(SUBJECT_CARD_UID, DataType::Utf8, false),
        ],
        vec![
            Arc::new(Int64Array::from(vec![1_i64])),
            Arc::new(StringArray::from(vec![uid_text(&card)])),
        ],
    );
    let decoded = decode(
        ipc_payload(&rows),
        &DecodeContext {
            attribution: Attribution::direct(principal.id).into(),
            workload: None,
            card_scope: principal.card_scope(),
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
    .expect("native ingest is stamped");
    assert_eq!(
        stamped_field_names(&decoded),
        canonical_managed_order(),
        "stamping must yield the canonical managed field order",
    );
}

/// Every server-owned column and any other `wyrd_*` name, such as the
/// unmanaged `wyrd_custom`, is reserved and rejected when a native
/// payload supplies it.
///
/// # Panics
///
/// Panics when a native payload supplying any other managed column is accepted
/// or refused with anything other than `InvalidFrame`.
#[test]
fn native_other_reserved_columns_still_rejected() {
    let (principal, card) = scoped_service_principal();
    for reserved in [
        WYRD_INGESTED_AT,
        WYRD_REQUEST_ID,
        SUB_PRINCIPAL_ID,
        ACT_PRINCIPAL_ID,
        "wyrd_custom",
    ] {
        let rows = batch(
            vec![
                Field::new(reserved, DataType::Utf8, false),
                Field::new(SUBJECT_CARD_UID, DataType::Utf8, false),
            ],
            vec![
                Arc::new(StringArray::from(vec!["caller"])),
                Arc::new(StringArray::from(vec![uid_text(&card)])),
            ],
        );
        let error = decode(
            ipc_payload(&rows),
            &DecodeContext {
                attribution: Attribution::direct(principal.id).into(),
                workload: None,
                card_scope: principal.card_scope(),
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
        .expect_err("server-owned managed columns are reserved");
        assert!(matches!(error, ScribeError::InvalidFrame), "{reserved}");
    }
}

/// Lane saturation emits a closed lane-labelled rejection counter.
///
/// Proves [`record_lane_saturation`] advances
/// `bifrost_scribe_lane_saturation_total{lane}` under the closed lane
/// vocabulary and carries no tenant, table, or request identity, so a lane
/// shedding load is distinguishable in telemetry from a memory rejection.
#[test]
fn lane_saturation_emits_rejection_counter() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        record_lane_saturation("ingress");
        record_lane_saturation("ingress");
    });
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_lane_saturation_total{lane=\"ingress\"}")
            .copied(),
        Some(2)
    );
    assert!(!snapshot.counters.keys().any(|key| {
        ["tenant", "table", "request", "node", "error", "sql"]
            .iter()
            .any(|forbidden| key.contains(forbidden))
    }));
}

/// Resolve one card text into a reference carrying a freshly minted UID.
///
/// Scope members are signed with their registry UID at mint time, so a test
/// scope must model the same shape: identity plus a trusted UID.
fn resolved_card(text: &str) -> CardRef {
    let card = CardRef::from_str(text).expect("scope member parses");
    CardRef {
        uid: Some(CardUid::new(Uuid::now_v7().to_string()).expect("card uid")),
        ..card
    }
}

/// The signed UIDs of resolved `cards`, in order.
///
/// # Panics
/// Panics when any of `cards` carries no UID.
fn member_uids(cards: &[&CardRef]) -> Vec<CardUid> {
    cards
        .iter()
        .map(|card| card.uid.clone().expect("resolved card uid"))
        .collect()
}

/// How a single-row fixture carries its optional `card_uid` correlation.
#[derive(Debug, Clone, Copy)]
enum SuppliedCardUid<'a> {
    /// The batch has no `card_uid` column at all.
    Absent,
    /// The batch has the column and the row's value is null.
    Null,
    /// The batch has the column and the row carries this text.
    Text(&'a str),
}

/// Stamp one single-row batch carrying the supplied optional `card_uid`.
///
/// # Errors
/// Returns the stamping refusal, `CardScopeDenied` for an unauthorized UID.
fn stamp_card_uid(
    principal: &Principal,
    card_uid: SuppliedCardUid<'_>,
) -> Result<RecordBatch, ScribeError> {
    let mut fields = vec![Field::new("value", DataType::Int64, false)];
    let mut columns: Vec<ArrayRef> = vec![Arc::new(Int64Array::from(vec![1_i64]))];
    let value = match card_uid {
        SuppliedCardUid::Absent => None,
        SuppliedCardUid::Null => Some(None),
        SuppliedCardUid::Text(text) => Some(Some(text)),
    };
    if let Some(value) = value {
        fields.push(Field::new(SUBJECT_CARD_UID, DataType::Utf8, true));
        columns.push(Arc::new(StringArray::from(vec![value])));
    }
    stamp_correlation_columns(
        &batch(fields, columns),
        &stamping_context(principal, principal.card_scope(), &RequestId::now_v7()),
    )
}

/// Read the single stamped `card_uid` value of a one-row batch.
///
/// # Panics
/// Panics when the batch has no `Utf8` `card_uid` column.
fn stamped_card_uid(stamped: &RecordBatch) -> Option<String> {
    let index = stamped
        .schema()
        .index_of(SUBJECT_CARD_UID)
        .expect("subject_card_uid column");
    let uids = stamped
        .column(index)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("subject_card_uid is Utf8");
    (!uids.is_null(0)).then(|| uids.value(0).to_owned())
}

/// Optional and scoped Card correlation stamps only signed UIDs.
///
/// # Panics
///
/// Panics when an absent or null correlation does not stamp a null
/// `card_uid`, when a scoped member's signed UID is not stamped unchanged,
/// or when a UID outside the scope, a member's reference text, or
/// malformed text is admitted.
#[test]
fn optional_and_scoped_card_correlations_stamp_signed_uids() {
    let root = resolved_card("Service/checkout@1.0.0");
    let secondary = resolved_card("Agent/planner@2.0.0");
    let principal = crate::test_support::scoped_service(
        member_uids(&[&root, &secondary]),
        PermissionSet::new(),
    );

    for (label, supplied) in [
        ("absent", SuppliedCardUid::Absent),
        ("explicit null", SuppliedCardUid::Null),
    ] {
        let stamped = stamp_card_uid(&principal, supplied)
            .unwrap_or_else(|_| panic!("{label} correlation is admitted"));
        assert_eq!(
            stamped_card_uid(&stamped),
            None,
            "{label} correlation stamps no card_uid"
        );
        for column in [SUB_PRINCIPAL_ID, ACT_PRINCIPAL_ID] {
            let stamped_principal = stamped
                .column_by_name(column)
                .and_then(|values| values.as_any().downcast_ref::<StringArray>())
                .unwrap_or_else(|| panic!("{column} is a Utf8 column"));
            assert_eq!(
                stamped_principal.value(0),
                principal.id.to_string(),
                "{label} correlation still stamps the exact {column}"
            );
        }
    }

    for member in [&root, &secondary] {
        let uid = uid_text(member);
        let stamped = stamp_card_uid(&principal, SuppliedCardUid::Text(&uid))
            .expect("a signed scope member is admitted");
        assert_eq!(
            stamped_card_uid(&stamped),
            Some(uid),
            "{member} stamps its own signed UID, never the root's"
        );
    }

    for (label, supplied) in [
        ("a member's reference text", root.to_string()),
        ("malformed correlation text", "not-a-card-uid".to_owned()),
        ("a UID outside the scope", Uuid::now_v7().to_string()),
    ] {
        let error = stamp_card_uid(&principal, SuppliedCardUid::Text(&supplied))
            .expect_err("{label} fails closed");
        assert!(
            matches!(error, ScribeError::CardScopeDenied),
            "{label} fails closed without registry IO"
        );
    }
}

/// The SYSTEM writer may correlate result rows only with its one signed
/// Verifier, and Scribe stamps that Verifier's signed UID.
///
/// The SYSTEM principal has no root Card, so its signed scope is the sole
/// authority for row correlation: a row naming another Verifier is a
/// forgery and refuses the frame before admission.
///
/// # Panics
///
/// Panics when the signed Verifier is refused or stamps a UID other than
/// its signed one, or when a different Verifier's UID is admitted.
#[test]
fn system_writer_correlates_only_its_signed_verifier() {
    let verifier = resolved_card("Verifier/drift@1.0.0");
    let principal = Principal::new(
        PrincipalId::new(Uuid::now_v7()),
        PrincipalKind::System,
        crate::test_support::tenant(),
        PermissionSet::new(),
    )
    .with_card_access(
        wyrd_spec::auth::CardAccess::Scoped {
            cards: member_uids(&[&verifier]),
        },
        None,
    );
    let uid = uid_text(&verifier);

    let stamped = stamp_card_uid(&principal, SuppliedCardUid::Text(&uid))
        .expect("the signed Verifier is admitted");
    assert_eq!(stamped_card_uid(&stamped), Some(uid));

    let forged = uid_text(&resolved_card("Verifier/other@1.0.0"));
    assert!(matches!(
        stamp_card_uid(&principal, SuppliedCardUid::Text(&forged)),
        Err(ScribeError::CardScopeDenied)
    ));
}

/// A column whose storage matches a registered Variant but whose Variant
/// identity does not — the bare storage Struct, or the marker with
/// parameters — is refused as an unsupported type naming the column,
/// while the canonical Variant conforms unchanged.
///
/// # Panics
///
/// Panics when a mismatched identity conforms or is refused with another
/// error, or the canonical Variant is refused.
#[test]
fn a_variant_identity_mismatch_is_an_unsupported_type() {
    let variant = wyrd_types::variant::variant_field("payload", true);
    let registered =
        iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&Schema::new(vec![
            variant.clone(),
        ]))
        .expect("a Variant registers");
    let storage =
        arrow::array::StructArray::new_null(wyrd_types::variant::variant_storage_fields(), 1);
    let send = |field: Field| {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![field])),
            vec![Arc::new(storage.clone()) as ArrayRef],
        )
        .expect("batch builds")
    };
    let mut parameters = variant.metadata().clone();
    parameters.insert(
        arrow_schema::extension::EXTENSION_TYPE_METADATA_KEY.to_owned(),
        "{\"shredded\":true}".to_owned(),
    );

    conform_to_registered(&send(variant.clone()), &registered)
        .expect("the canonical Variant conforms");
    for sent in [
        Field::new("payload", variant.data_type().clone(), true),
        variant.with_metadata(parameters),
    ] {
        assert!(matches!(
            conform_to_registered(&send(sent), &registered),
            Err(ScribeError::ContractViolation(BifrostError::UnsupportedType { ref field, .. }))
                if field == "payload"
        ));
    }
}

/// A registered `(a, b)` table: two optional Long columns.
fn registered_ab() -> iceberg::spec::Schema {
    let long = || iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Long);
    iceberg::spec::Schema::builder()
        .with_fields(vec![
            Arc::new(iceberg::spec::NestedField::optional(1, "a", long())),
            Arc::new(iceberg::spec::NestedField::optional(2, "b", long())),
        ])
        .build()
        .expect("the (a, b) schema builds")
}

/// Columns are matched to the registered schema by name: a batch sent as
/// `(card_uid, b, a)` comes back as `(a, b, card_uid)` with each column's
/// values intact; the unregistered `card_uid` input keeps its place after
/// the registered columns for the later checks to judge.
///
/// # Panics
///
/// Panics when the batch is refused, the order differs, or a value moves.
#[test]
fn columns_are_put_in_declared_order_by_name() {
    let rows = RecordBatch::try_from_iter([
        (
            SUBJECT_CARD_UID,
            Arc::new(StringArray::from(vec![None::<&str>])) as ArrayRef,
        ),
        ("b", Arc::new(Int64Array::from(vec![2])) as ArrayRef),
        ("a", Arc::new(Int64Array::from(vec![1])) as ArrayRef),
    ])
    .expect("batch builds");

    let ordered = conform_to_registered(&rows, &registered_ab()).expect("names all match");

    let names = ordered
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect::<Vec<_>>();
    assert_eq!(names, ["a", "b", SUBJECT_CARD_UID]);
    assert_eq!(
        ordered.column(0).as_ref(),
        &Int64Array::from(vec![1]) as &dyn Array
    );
}
