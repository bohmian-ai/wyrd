use std::sync::Arc;

use crate::catalog::{TableRef, TenantTableBinding};
use crate::contracts::{
    IngressPayload, Scribe, ScribeError, ScribeIngressFrame, projected_source_schema_fingerprint,
};
use crate::namespaces::BifrostNamespace;
use crate::scribe::ScribeImpl;
use crate::scribe::geometry::DEFAULT_SHARD_COUNT;
use crate::scribe::tail_rpc::FetchLiveTailRequest;
use crate::scribe::wal::{WalConfig, WalWriter};
use crate::stream_identity::{NodeId, StreamIdentity, WriterEpoch};
use arrow::array::{Array, ArrayRef, AsArray, Int64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use tempfile::TempDir;
use uuid::Uuid;
use wyrd_runtime::{PermissionSet, Principal, PrincipalKind};
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::request_id::RequestId;

/// The fixed instant, in nanoseconds, every projected metric point carries.
///
/// `metrics.points` partitions hourly on `time_unix_nano`, so pinning the
/// point time pins the one partition the tail request selects.
const FIXTURE_POINT_TIME_NANOS: u64 = 1_784_016_000_000_000_000;

/// Returns the hourly `metrics.points` partition the fixture points land in.
///
/// # Panics
/// Panics when the fixed instant is not representable.
fn fixture_point_hour() -> crate::catalog::layout::TimePartition {
    let instant = chrono::DateTime::from_timestamp_nanos(
        i64::try_from(FIXTURE_POINT_TIME_NANOS).expect("the fixed instant fits i64"),
    );
    crate::catalog::TimeGranularity::Hour
        .bucket(instant)
        .expect("a fixed instant buckets into an hour")
}

/// Returns the hourly receipt partitions between `since` and now.
///
/// These fixtures write unregistered tables without a catalog owner, so each
/// row partitions on its hourly `wyrd_ingested_at` receipt. Bracketing the
/// append with `since` and the read-time clock selects that receipt hour even
/// when the append crosses an hour boundary.
///
/// # Panics
/// Panics when either instant cannot be bucketed into an hour.
fn receipt_hours(
    since: chrono::DateTime<chrono::Utc>,
    shift: chrono::Duration,
) -> (
    crate::catalog::layout::TimePartition,
    crate::catalog::layout::TimePartition,
) {
    let hour = |at| {
        crate::catalog::TimeGranularity::Hour
            .bucket(at)
            .expect("a receipt instant buckets into an hour")
    };
    (hour(since + shift), hour(chrono::Utc::now() + shift))
}

/// Build the one-row `value` batch for Scribe path tests.
///
/// # Panics
/// Panics when the Arrow fixture cannot be built.
fn batch(value: i64) -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )])),
        vec![Arc::new(Int64Array::from(vec![value]))],
    )
    .expect("scribe persistence batch")
}

/// Build the tenant principal used by public-shaped append cases.
fn principal(tenant: DataTenantId) -> Principal {
    Principal::new(
        PrincipalId::new(Uuid::now_v7()),
        PrincipalKind::User,
        tenant,
        PermissionSet::new(),
    )
}

/// Build the projected metric batch this fixture drives.
///
/// The rows come from the owning `OTLP` metrics projector, so the fixture
/// carries exactly the nested, metadata-bearing, correlation-column shape a
/// real signal write produces rather than a hand-built imitation. Every point
/// carries a `time_unix_nano` in the hour [`fixture_point_hour`] names, so
/// every row lands in one deterministic partition the tail request selects.
///
/// # Panics
///
/// Panics when the projection rejects a point.
fn projected_metric_batch() -> RecordBatch {
    projected_metric_batch_at(FIXTURE_POINT_TIME_NANOS)
}

/// Build the [`projected_metric_batch`] points of one series from `base`.
///
/// The four points are `base` plus 0 to 3 nanoseconds, so a `base` on an hour
/// boundary keeps them all in that hour.
///
/// # Panics
///
/// Panics when the projection rejects a point.
fn projected_metric_batch_at(base: u64) -> RecordBatch {
    use wyrd_tonic::otlp::metrics::v1::{
        Metric, ResourceMetrics, ScopeMetrics, Summary, SummaryDataPoint, metric,
        summary_data_point::ValueAtQuantile,
    };

    let point = |index: u64| SummaryDataPoint {
        attributes: Vec::new(),
        start_time_unix_nano: 0,
        time_unix_nano: base + index,
        count: index + 1,
        sum: 1.5,
        quantile_values: vec![
            ValueAtQuantile {
                quantile: 0.5,
                value: 1.0,
            },
            ValueAtQuantile {
                quantile: 0.9,
                value: 2.0,
            },
        ],
        flags: 0,
    };
    let request = vec![ResourceMetrics {
        resource: None,
        scope_metrics: vec![ScopeMetrics {
            scope: None,
            metrics: vec![Metric {
                name: "latency".to_owned(),
                description: String::new(),
                unit: String::new(),
                metadata: Vec::new(),
                data: Some(metric::Data::Summary(Summary {
                    data_points: (0..4).map(point).collect(),
                })),
            }],
            schema_url: String::new(),
        }],
        schema_url: String::new(),
    }];
    let (projected, outcome) =
        crate::tables::metrics::project_resource_metrics(&request, None, usize::MAX)
            .expect("the owning metrics projector accepts the fixture");
    assert_eq!(outcome.accepted_points, 4);
    projected
}

/// Encode the supplied batches as one Arrow IPC stream.
///
/// # Panics
///
/// Panics when the batches cannot be written or the stream cannot be finished.
fn ipc_stream(batches: &[RecordBatch]) -> Vec<u8> {
    let schema = batches.first().expect("at least one batch").schema();
    let mut bytes = Vec::new();
    let mut writer =
        arrow::ipc::writer::StreamWriter::try_new(&mut bytes, schema.as_ref()).expect("IPC writer");
    for batch in batches {
        writer.write(batch).expect("IPC batch");
    }
    writer.finish().expect("IPC terminal");
    bytes
}

/// Read every stamped row of one frame, keyed by its request id.
///
/// Rows are returned as `(metric_name, rendered quantile_values)` sorted by
/// value: the layout sort interleaves the two frames' rows, and a stored row
/// carries no position within its batch, so the comparison is between the
/// frames' row multisets.
///
/// # Panics
///
/// Panics when a managed column is absent, carries the wrong Arrow type, or a
/// quantile value cannot be rendered.
fn stamped_rows(batches: &[RecordBatch], request_id: &RequestId) -> Vec<(String, String)> {
    use arrow::array::{Array, StringArray};
    use arrow::util::display::array_value_to_string;

    let mut rows = Vec::new();
    for batch in batches {
        let ids = batch
            .column_by_name("wyrd_request_id")
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("wyrd_request_id is Utf8");
        let names = batch
            .column_by_name("metric_name")
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("metric_name is Utf8");
        let quantiles = batch
            .column_by_name("quantile_values")
            .expect("the nested canonical column survives the managed WAL path");
        for row in 0..ids.len() {
            if ids.value(row) != request_id.as_str() {
                continue;
            }
            rows.push((
                names.value(row).to_owned(),
                array_value_to_string(quantiles, row).expect("quantile value renders"),
            ));
        }
    }
    rows.sort();
    rows
}

/// Assert both payload modes stored every row and the same rows.
///
/// # Panics
///
/// Panics when either frame did not store exactly `total_rows` rows, or when
/// the two frames do not read back identical user columns.
fn assert_payload_modes_agree(
    stored: &[RecordBatch],
    canonical_request_id: &RequestId,
    arrow_request_id: &RequestId,
    total_rows: usize,
) {
    let canonical_rows = stamped_rows(stored, canonical_request_id);
    let arrow_rows = stamped_rows(stored, arrow_request_id);
    assert_eq!(
        canonical_rows.len(),
        total_rows,
        "one canonical batch stores every row"
    );
    assert_eq!(
        arrow_rows.len(),
        total_rows,
        "one Arrow IPC stream stores every row across every record batch"
    );
    assert_eq!(
        canonical_rows, arrow_rows,
        "both payload modes read back identical user columns"
    );
}

/// The managed envelope every canonical signal table owns, in schema order.
const MANAGED_COLUMNS: &[&str] = &[
    "workload_card_uid",
    "subject_card_uid",
    "run_id",
    "sub_principal_id",
    "act_principal_id",
    "wyrd_request_id",
    "wyrd_ingested_at",
    "wyrd_row_id",
];

/// Assert every stored managed column is the table's own `Field` and value.
///
/// The canonical path constructs only the managed arrays and clones every
/// managed `Field` — metadata, type, and nullability —
/// from `(definition.schema)()`, so a locally reconstructed envelope would
/// differ here even when the values happen to agree.
///
/// # Panics
///
/// Panics when a managed column is absent from the stored projection, when its
/// stored `Field` differs from the table-owned physical field, or when a
/// per-row tenant column reappears.
fn assert_managed_columns_are_table_owned(stored: &[RecordBatch]) {
    let definition =
        crate::tables::builtin_table("metrics", "points").expect("the points built-in resolves");
    let physical = (definition.schema)();
    for batch in stored {
        for name in MANAGED_COLUMNS {
            let stored_index = batch
                .schema()
                .index_of(name)
                .unwrap_or_else(|_| panic!("the stored projection retains {name}"));
            let owned_index = physical
                .index_of(name)
                .unwrap_or_else(|_| panic!("the points table declares {name}"));
            assert_eq!(
                batch.schema().field(stored_index),
                physical.field(owned_index),
                "{name} is stored as the table-owned physical field"
            );
        }
        assert!(
            batch.schema().index_of("data_tenant_id").is_err(),
            "tenant ownership is proved by the file footer, never a row column"
        );
    }
}

/// Canonical nested batches take the one managed WAL path (S2).
///
/// The nested, metadata-bearing shape the owning `OTLP` metrics projector
/// produces is admitted, managed-stamped, and durably appended through exactly
/// the path a flat public canonical write takes, in both payload modes. The
/// same rows are submitted once as one canonical batch and once split across
/// two record batches of one Arrow IPC stream, and the stream must behave as
/// one request: one batch id, and one disjoint contiguous ordinal range over
/// the whole stream rather than a range that restarts per record batch. The
/// dense row-attributed audit rows the server's Scribe outbox delivers in
/// process take the same path as their peer-plane stream, which is still
/// validated in full.
///
/// # Panics
///
/// Panics when either frame is refused, when the two payload modes do not read
/// back identical user columns in input order, or when the Arrow stream does
/// not carry one batch id and the contiguous ordinals `0..total_rows`.
#[tokio::test]
async fn canonical_nested_batches_share_one_managed_wal_path() {
    let tenant = DataTenantId::new_v7();
    // The real canonical built-in, so the write travels the registry-dispatched
    // canonical path and its managed columns must come from the table's own
    // physical schema rather than from locally reconstructed fields.
    let table = TableRef::new(BifrostNamespace::Metrics, "points");
    let day = fixture_point_hour();
    let rows = projected_metric_batch();
    let total_rows = rows.num_rows();
    let canonical_request_id = RequestId::now_v7();
    let arrow_request_id = RequestId::now_v7();
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let scribe = embedded_scribe(temp_dir.path());

    let fingerprint = projected_source_schema_fingerprint(rows.schema().as_ref());
    let frame = |request_id: &RequestId, payload: IngressPayload| {
        let principal = principal(tenant);
        ScribeIngressFrame {
            attributed_cards: None,
            dimensions: None,
            workload: principal.workload_uid.clone(),
            attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
            authenticated_tenant: tenant,
            principal,
            table: table.clone(),
            expected_schema_fingerprint: Some(fingerprint),
            table_version: None,
            request_id: request_id.clone(),
            batch_id: Uuid::now_v7(),
            measured_wire_bytes: 0,
            payload,
        }
    };

    let canonical = Scribe::ingest_frame(
        &scribe,
        frame(
            &canonical_request_id,
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ])),
        ),
    )
    .await
    .expect("nested canonical batches reach the managed WAL path");
    assert_eq!(
        canonical.rows_accepted,
        u64::try_from(total_rows).expect("row count")
    );

    let split = [rows.slice(0, 2), rows.slice(2, total_rows - 2)];
    assert!(split.iter().all(|batch| batch.num_rows() > 0));
    let arrow = Scribe::ingest_frame(
        &scribe,
        frame(
            &arrow_request_id,
            IngressPayload::ArrowIpc(bytes::Bytes::from(ipc_stream(&split))),
        ),
    )
    .await
    .expect("one Arrow IPC stream reaches the same managed WAL path");
    assert_eq!(
        arrow.rows_accepted,
        u64::try_from(total_rows).expect("row count")
    );

    let binding = TenantTableBinding::resolve((tenant, table)).expect("binding");
    let stored = live_rows(
        &scribe,
        &FetchLiveTailRequest {
            pruning: None,
            requirements: None,
            memory: crate::scribe::memtable::tests::unbounded_pool(),
            binding,
            target_stream: StreamIdentity::new(NodeId::new(Uuid::nil()), WriterEpoch::new(1)),
            start_partition: day,
            end_partition: day,
            required_fields: crate::scribe::tail_rpc::fixtures::named_fields(
                MANAGED_COLUMNS
                    .iter()
                    .copied()
                    .chain(["metric_name", "quantile_values"]),
            ),
            query_id: Uuid::new_v4(),
            capture_id: Uuid::nil(),
        },
        "hot snapshot",
    )
    .await;

    assert_payload_modes_agree(
        &stored,
        &canonical_request_id,
        &arrow_request_id,
        total_rows,
    );
    assert_managed_columns_are_table_owned(&stored);
    assert_producer_rows_share_the_wal_path(&scribe, tenant).await;

    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// Three dense row-attributed audit decisions, staged at `decided_at` the way
/// the server's Scribe outbox stages them: one with a typed detail, one with a
/// non-ASCII operation, and one with an empty operation.
///
/// # Panics
///
/// Panics when a decision does not stage or the rows do not build.
fn dense_audit_decisions(decided_at: chrono::DateTime<chrono::Utc>) -> RecordBatch {
    let decision = |operation: &str, detail| {
        let mut event = wyrd_spec::vala::api::AuditEvent::new(
            RequestId::now_v7(),
            None,
            operation.to_owned(),
            "cards".to_owned(),
            None,
            wyrd_spec::auth::Attribution::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalId::new(Uuid::now_v7()),
            ),
            wyrd_spec::auth::PrincipalKindTag::User,
            "cards:read".to_owned(),
            wyrd_spec::vala::api::AuditOutcome::Allowed,
        );
        event.detail = detail;
        crate::tables::audit::projection::stage_audit_event(event, decided_at)
            .expect("the decision stages")
    };
    crate::tables::staged::StagedRow::project(&[
        decision(
            "cards.read",
            Some(wyrd_spec::vala::AuditDetail::OracleAdmissionRecovery {
                expired_lease_count: 1,
                active_lease_count: 2,
                interactive_slots: 3,
                analytical_slots: 4,
                total_slots: 7,
            }),
        ),
        decision("cartes.lire \u{e9}", None),
        decision("", None),
    ])
    .expect("the decisions build densely")
}

/// Returns `rows` with every `detail` Variant replaced by invalid bytes, which
/// receiver-side validation must refuse.
///
/// # Panics
///
/// Panics when `rows` has no `detail` column or the batch does not assemble.
fn corrupt_audit_detail(rows: &RecordBatch) -> RecordBatch {
    use arrow::array::{BinaryArray, StructArray};

    let detail = rows.schema().index_of("detail").expect("detail column");
    RecordBatch::try_new(
        rows.schema(),
        rows.columns()
            .iter()
            .enumerate()
            .map(|(index, column)| {
                if index != detail {
                    return Arc::clone(column);
                }
                let invalid = || {
                    Arc::new(BinaryArray::from_iter_values(std::iter::repeat_n(
                        [0xff_u8].as_slice(),
                        rows.num_rows(),
                    ))) as ArrayRef
                };
                let DataType::Struct(children) = wyrd_types::variant::variant_storage_type() else {
                    panic!("Variant storage is a struct");
                };
                Arc::new(StructArray::new(children, vec![invalid(), invalid()], None)) as ArrayRef
            })
            .collect(),
    )
    .expect("the corrupt batch assembles")
}

/// Assert the dense row-attributed audit rows the server's Scribe outbox
/// builds take the same managed WAL path in both payload modes: one dense
/// canonical batch and the same rows as a two-batch Arrow IPC stream are each
/// accepted whole and read back as identical decisions, while an IPC stream
/// whose Variant detail bytes are corrupt is still refused by the full
/// receiver-side validation.
///
/// # Panics
///
/// Panics when a frame's admission differs, a decision is not stored once
/// per payload mode, or the corrupt stream is accepted.
async fn assert_producer_rows_share_the_wal_path(scribe: &ScribeImpl, tenant: DataTenantId) {
    use arrow::util::display::array_value_to_string;

    let definition =
        crate::tables::builtin_table("system", "audit_log").expect("audit_log is built in");
    let table = TableRef::new(BifrostNamespace::Audit, "audit_log");
    let decided_at = chrono::Utc::now();
    let rows = dense_audit_decisions(decided_at);
    let fingerprint =
        crate::schema::fingerprint::SchemaFingerprint((definition.schema_fingerprint)());
    let frame = |payload: IngressPayload, wire: usize| ScribeIngressFrame {
        attributed_cards: None,
        dimensions: None,
        workload: None,
        attribution: crate::contracts::StampedAttribution::Rows,
        authenticated_tenant: tenant,
        principal: principal(tenant),
        table: table.clone(),
        expected_schema_fingerprint: Some(fingerprint),
        table_version: None,
        request_id: RequestId::now_v7(),
        batch_id: Uuid::now_v7(),
        measured_wire_bytes: wire,
        payload,
    };

    let stream = ipc_stream(&[rows.slice(0, 1), rows.slice(1, rows.num_rows() - 1)]);
    for payload in [
        IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
            rows.clone(),
        ])),
        IngressPayload::ArrowIpc(bytes::Bytes::from(stream.clone())),
    ] {
        let admission = Scribe::ingest_frame(scribe, frame(payload, stream.len()))
            .await
            .expect("the producer rows reach the managed WAL path");
        assert_eq!(
            admission.rows_accepted,
            u64::try_from(rows.num_rows()).expect("row count")
        );
    }

    let corrupt = ipc_stream(&[corrupt_audit_detail(&rows)]);
    let refused = Scribe::ingest_frame(
        scribe,
        frame(
            IngressPayload::ArrowIpc(bytes::Bytes::from(corrupt.clone())),
            corrupt.len(),
        ),
    )
    .await
    .expect_err("a peer stream with corrupt Variant bytes is refused");
    assert!(
        !matches!(refused, ScribeError::IngestBusy { .. }),
        "the refusal is a validation failure: {refused:?}"
    );

    let day = crate::catalog::TimeGranularity::Day
        .bucket(decided_at)
        .expect("the decision instant buckets into a day");
    let fields = ["operation", "detail", "wyrd_request_id", "sub_principal_id"];
    let stored = live_rows(
        scribe,
        &FetchLiveTailRequest {
            pruning: None,
            requirements: None,
            memory: crate::scribe::memtable::tests::unbounded_pool(),
            binding: TenantTableBinding::resolve((tenant, table)).expect("binding"),
            target_stream: StreamIdentity::new(NodeId::new(Uuid::nil()), WriterEpoch::new(1)),
            start_partition: day,
            end_partition: day,
            required_fields: crate::scribe::tail_rpc::fixtures::named_fields(fields),
            query_id: Uuid::new_v4(),
            capture_id: Uuid::nil(),
        },
        "audit snapshot",
    )
    .await;
    let render = |batch: &RecordBatch, row: usize| {
        fields
            .iter()
            .map(|name| {
                let column = batch.column_by_name(name).expect("the column is stored");
                array_value_to_string(column, row).expect("the value renders")
            })
            .collect::<Vec<_>>()
    };
    let mut read = stored
        .iter()
        .flat_map(|batch| (0..batch.num_rows()).map(move |row| render(batch, row)))
        .collect::<Vec<_>>();
    read.sort();
    let mut expected = (0..rows.num_rows())
        .flat_map(|row| [render(&rows, row), render(&rows, row)])
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(
        read, expected,
        "each payload mode stores every decision once"
    );
}

#[tokio::test]
/// Production shards expose exact projections and WAL bounds to tail readers.
///
/// # Panics
///
/// Panics when the WAL writer or append fails, the admission names another
/// batch or row count, shard tasks, channels, or memory accounting disagree,
/// or the hot tail does not return one batch projected to `value` alone.
async fn production_shard_snapshot_serves_exact_projection_and_lsn_range() {
    let tenant = DataTenantId::new_v7();
    let table = TableRef::new(BifrostNamespace::Bifrost, "scribe_tail");
    let rows = batch(42);
    let batch_id = Uuid::now_v7();
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let operator = Arc::new(object_store::memory::InMemory::new());
    let wal = Arc::new(
        WalWriter::new(
            temp_dir.path(),
            *Uuid::nil().as_bytes(),
            1,
            WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let scribe = ScribeImpl::new_for_embedded_with_deps(operator, wal, &Uuid::nil().to_string(), 1);

    let principal = principal(tenant);
    let request_id = RequestId::now_v7();
    let since = chrono::Utc::now();
    let admission = Scribe::ingest_frame(
        &scribe,
        ScribeIngressFrame {
            attributed_cards: None,
            dimensions: None,
            workload: principal.workload_uid.clone(),
            attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
            authenticated_tenant: tenant,
            principal,
            table: table.clone(),
            expected_schema_fingerprint: Some(projected_source_schema_fingerprint(
                rows.schema().as_ref(),
            )),
            table_version: None,
            request_id,
            batch_id,
            measured_wire_bytes: 0,
            payload: IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(
                vec![rows],
            )),
        },
    )
    .await
    .expect("durable append");
    assert_eq!(admission.batch_id, batch_id);
    assert_eq!(admission.rows_accepted, 1);
    let inspection = scribe
        .inspection_snapshot()
        .expect("exact ownership inspection");
    assert_eq!(inspection.shard_task_count, DEFAULT_SHARD_COUNT);
    assert_eq!(inspection.shard_channel_count, DEFAULT_SHARD_COUNT);
    assert!(
        inspection.encoder_memory > 0,
        "the ingress worker keeps its encoder context"
    );
    assert_eq!(
        inspection.memory_by_shard.iter().sum::<usize>() + inspection.encoder_memory,
        inspection.total_accounted_memory
    );
    assert_eq!(
        inspection
            .memory_by_bucket
            .iter()
            .map(|bucket| bucket.writable_bytes + bucket.immutable_bytes)
            .sum::<usize>(),
        inspection.memory_by_category[4] + inspection.memory_by_category[5]
    );

    let binding = TenantTableBinding::resolve((tenant, table.clone())).expect("binding");
    let stream = StreamIdentity::new(NodeId::new(Uuid::nil()), WriterEpoch::new(1));
    let (start_partition, end_partition) = receipt_hours(since, chrono::Duration::zero());
    let request = FetchLiveTailRequest {
        pruning: None,
        requirements: None,
        memory: crate::scribe::memtable::tests::unbounded_pool(),
        binding,
        target_stream: stream,
        start_partition,
        end_partition,
        required_fields: crate::scribe::tail_rpc::fixtures::named_fields(["value"]),
        query_id: Uuid::new_v4(),
        capture_id: Uuid::nil(),
    };
    let hot = live_rows(&scribe, &request, "hot snapshot").await;
    assert_eq!(hot.len(), 1);
    assert_eq!(hot[0].schema().fields().len(), 1);
    assert_eq!(hot[0].schema().field(0).name(), "value");

    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

#[tokio::test]
/// Oracle hot snapshots retain Arrow identity and isolate receipt partitions.
///
/// Both tables are unregistered, so each row partitions on its hourly
/// `wyrd_ingested_at` receipt. Shifting the receipt clock two days between the
/// isolation appends places them in disjoint partitions.
async fn oracle_hot_snapshot_preserves_pointer_identity_and_partition_isolation() {
    let tenant = DataTenantId::new_v7();
    let pointer_table = TableRef::new(BifrostNamespace::Bifrost, "scribe_pointer_identity");
    let isolation_table = TableRef::new(BifrostNamespace::Bifrost, "scribe_partition_isolation");
    let source = batch(42);
    let source_value = source.column(0).clone();
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let operator = Arc::new(object_store::memory::InMemory::new());
    let wal = Arc::new(
        WalWriter::new(
            temp_dir.path(),
            *Uuid::nil().as_bytes(),
            1,
            WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let scribe = ScribeImpl::new_for_embedded_with_deps(operator, wal, &Uuid::nil().to_string(), 1);
    let since = chrono::Utc::now();
    let shift = chrono::Duration::days(2);
    append_one(&scribe, tenant, &pointer_table, source).await;
    append_one(&scribe, tenant, &isolation_table, batch(101)).await;
    scribe.shift_receipt_clock_for_test(shift.to_std().expect("a positive shift"));
    append_one(&scribe, tenant, &isolation_table, batch(202)).await;

    let stream = StreamIdentity::new(NodeId::new(Uuid::nil()), WriterEpoch::new(1));
    let current = receipt_hours(since, chrono::Duration::zero());
    let shifted = receipt_hours(since, shift);
    assert_pointer_identity(
        &scribe,
        tenant,
        &pointer_table,
        current,
        &source_value,
        stream,
    )
    .await;
    let read = |hours| hot_values(&scribe, tenant, &isolation_table, hours, stream);
    assert_eq!(read(current).await, vec![101]);
    assert_eq!(read(shifted).await, vec![202]);
    assert_other_tenant_isolated(&scribe, &pointer_table, current, stream).await;
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// Durably appends one single-row `batch` to `table` for `tenant`.
///
/// # Panics
/// Panics when Scribe refuses the append or accepts other than one row.
async fn append_one(
    scribe: &ScribeImpl,
    tenant: DataTenantId,
    table: &TableRef,
    rows: RecordBatch,
) {
    let principal = principal(tenant);
    let admission = Scribe::ingest_frame(
        scribe,
        ScribeIngressFrame {
            attributed_cards: None,
            dimensions: None,
            workload: principal.workload_uid.clone(),
            attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
            authenticated_tenant: tenant,
            principal,
            table: table.clone(),
            expected_schema_fingerprint: Some(projected_source_schema_fingerprint(
                rows.schema().as_ref(),
            )),
            table_version: None,
            request_id: RequestId::now_v7(),
            batch_id: Uuid::now_v7(),
            measured_wire_bytes: 0,
            payload: IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(
                vec![rows],
            )),
        },
    )
    .await
    .expect("durable append");
    assert_eq!(admission.rows_accepted, 1);
}

/// Builds the `value` tail read of `table` over the inclusive partition range.
///
/// # Panics
/// Panics when the tenant table binding cannot be resolved.
fn value_read(
    tenant: DataTenantId,
    table: &TableRef,
    (start_partition, end_partition): (
        crate::catalog::layout::TimePartition,
        crate::catalog::layout::TimePartition,
    ),
    stream: StreamIdentity,
) -> FetchLiveTailRequest {
    FetchLiveTailRequest {
        pruning: None,
        requirements: None,
        memory: crate::scribe::memtable::tests::unbounded_pool(),
        binding: TenantTableBinding::resolve((tenant, table.clone())).expect("tail binding"),
        target_stream: stream,
        start_partition,
        end_partition,
        required_fields: crate::scribe::tail_rpc::fixtures::named_fields(["value"]),
        query_id: Uuid::new_v4(),
        capture_id: Uuid::nil(),
    }
}

/// Assert a returned hot batch shares the expected Arrow allocation.
///
/// # Panics
/// Panics when the read does not return exactly the source allocation.
async fn assert_pointer_identity(
    scribe: &ScribeImpl,
    tenant: DataTenantId,
    table: &TableRef,
    hours: (
        crate::catalog::layout::TimePartition,
        crate::catalog::layout::TimePartition,
    ),
    source_value: &ArrayRef,
    stream: StreamIdentity,
) {
    let hot = live_rows(
        scribe,
        &value_read(tenant, table, hours, stream),
        "pointer hot snapshot",
    )
    .await;
    assert_eq!(hot.len(), 1);
    assert!(Arc::ptr_eq(source_value, hot[0].column(0)));
}

/// Reads every hot `value` of `table` in the partition range, in row order.
///
/// # Panics
/// Panics when the read cannot open or a value column is not `Int64`.
async fn hot_values(
    scribe: &ScribeImpl,
    tenant: DataTenantId,
    table: &TableRef,
    hours: (
        crate::catalog::layout::TimePartition,
        crate::catalog::layout::TimePartition,
    ),
    stream: StreamIdentity,
) -> Vec<i64> {
    live_rows(
        scribe,
        &value_read(tenant, table, hours, stream),
        "isolation snapshot",
    )
    .await
    .iter()
    .flat_map(|rows| {
        rows.column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("hot values")
            .values()
            .to_vec()
    })
    .collect()
}

/// Captures and opens one live read on `scribe` and returns its memtable rows.
///
/// These fixtures never stage a generation, so the memtable cut is the whole
/// read.
///
/// # Panics
/// Panics with `context` when the read cannot open or names a staged run.
async fn live_rows(
    scribe: &ScribeImpl,
    request: &FetchLiveTailRequest,
    context: &str,
) -> Vec<RecordBatch> {
    let service = scribe.tail_service().expect("tail service");
    let request = crate::scribe::tail_rpc::fixtures::captured(&service, request).await;
    let (rows, _charges, runs, _lease) =
        service.open_capture(&request).expect(context).into_parts();
    assert!(runs.is_empty(), "{context}: the fixture staged no run");
    rows.into_iter()
        .filter_map(|batch| batch.evaluate().expect(context))
        .collect()
}

/// Assert a distinct tenant cannot observe the retained hot batch.
///
/// # Panics
/// Panics when another tenant's read returns any row.
async fn assert_other_tenant_isolated(
    scribe: &ScribeImpl,
    table: &TableRef,
    hours: (
        crate::catalog::layout::TimePartition,
        crate::catalog::layout::TimePartition,
    ),
    stream: StreamIdentity,
) {
    let other = live_rows(
        scribe,
        &value_read(DataTenantId::new_v7(), table, hours, stream),
        "other tenant snapshot",
    )
    .await;
    assert!(other.is_empty(), "hot snapshots must be tenant isolated");
}

#[tokio::test]
/// A shard WAL failure reaches the caller's durable completion boundary.
///
/// # Panics
///
/// Panics when the WAL writer cannot be built, the append succeeds despite the
/// tripped sync failure, or it fails with anything but `ScribeError::Internal`.
async fn shard_wal_failure_reaches_the_durable_completion() {
    let tenant = DataTenantId::new_v7();
    let table = TableRef::new(BifrostNamespace::Bifrost, "scribe_wal_failure");
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let operator = Arc::new(object_store::memory::InMemory::new());
    let wal = Arc::new(
        WalWriter::new(
            temp_dir.path(),
            *Uuid::nil().as_bytes(),
            1,
            WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    wal.trip_sync_failure_for_test();
    let scribe = ScribeImpl::new_for_embedded_with_deps(
        operator,
        Arc::clone(&wal),
        &Uuid::nil().to_string(),
        1,
    );
    let rows = batch(42);
    let principal = principal(tenant);
    let request_id = RequestId::now_v7();
    let error = Scribe::ingest_frame(
        &scribe,
        ScribeIngressFrame {
            attributed_cards: None,
            dimensions: None,
            workload: principal.workload_uid.clone(),
            attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
            authenticated_tenant: tenant,
            principal,
            table,
            expected_schema_fingerprint: Some(projected_source_schema_fingerprint(
                rows.schema().as_ref(),
            )),
            table_version: None,
            request_id,
            batch_id: Uuid::now_v7(),
            measured_wire_bytes: 0,
            payload: IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(
                vec![rows],
            )),
        },
    )
    .await
    .expect_err("WAL failure must fail the durable completion");
    assert!(matches!(error, ScribeError::Internal { .. }), "{error:?}");
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

mod pg_tests {
    use super::*;
    use secrecy::ExposeSecret;
    use wyrd_spec::vala::error::BifrostError;
    use wyrd_spec::vala::ids::TableVersion;

    /// A native frame naming a table version that is not current is refused
    /// as a typed table-version conflict naming the current version, before
    /// any durable work.
    ///
    /// The same batch id then commits at the current version as a first
    /// commit, so the refused frame left no fence behind.
    ///
    /// # Panics
    ///
    /// Panics when the fixture or registration fails, the stale frame is
    /// admitted or refused with any other error, or the retry at the current
    /// version is refused or is not a first commit.
    #[tokio::test]
    async fn stale_table_version_is_refused_without_residue() {
        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("postgres fixture starts");
        let warehouse = TempDir::new().expect("warehouse directory");
        let catalog = Arc::new(
            crate::catalog::BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                bifrost_storage::storage::BifrostStorage::for_test(warehouse.path(), false),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture"),
        );
        let tenant = fixture.data_tenant_id();
        let table = TableRef::new(BifrostNamespace::Datasets, "stale_version");
        let registered = catalog
            .register_dataset(
                tenant,
                wyrd_spec::auth::Attribution::unresolved(),
                table.clone(),
                vec![Field::new("value", DataType::Int64, false)],
                None,
                crate::catalog::CompactionRegistration::default(),
            )
            .await
            .expect("dataset registers");
        assert_eq!(registered.table_version, TableVersion::INITIAL);
        let temp_dir = TempDir::new().expect("WAL temp dir");
        let wal = Arc::new(
            WalWriter::new(
                temp_dir.path(),
                *Uuid::nil().as_bytes(),
                1,
                WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let scribe = ScribeImpl::new_for_embedded_with_deps_and_catalog(
            Arc::new(object_store::memory::InMemory::new()),
            wal,
            &Uuid::nil().to_string(),
            1,
            catalog,
        );
        let batch_id = Uuid::now_v7();
        let frame = |table_version| {
            let principal = principal(tenant);
            ScribeIngressFrame {
                attributed_cards: None,
                dimensions: None,
                workload: principal.workload_uid.clone(),
                attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
                authenticated_tenant: tenant,
                principal,
                table: table.clone(),
                expected_schema_fingerprint: None,
                table_version: Some(table_version),
                request_id: RequestId::now_v7(),
                batch_id,
                measured_wire_bytes: 0,
                payload: IngressPayload::ArrowIpc(bytes::Bytes::from(ipc_stream(&[batch(7)]))),
            }
        };

        let refused = Scribe::ingest_frame(
            &scribe,
            frame(TableVersion::new(2).expect("positive version")),
        )
        .await
        .expect_err("a non-current table version is refused");
        assert!(
            matches!(
                &refused,
                ScribeError::ContractViolation(BifrostError::TableVersionConflict {
                    table_version,
                    ..
                }) if *table_version == TableVersion::INITIAL
            ),
            "{refused:?}"
        );
        let admitted = Scribe::ingest_frame(&scribe, frame(TableVersion::INITIAL))
            .await
            .expect("the current table version is admitted");
        assert!(admitted.first_commit, "the refused frame left no fence");
        assert_eq!(admitted.rows_accepted, 1);

        scribe
            .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .await;
    }
}

/// One hour in nanoseconds, the `bifrost.metrics.series` partition width.
const HOUR_NANOS: u64 = 3_600_000_000_000;

/// One embedded Scribe whose WAL lives under `wal_dir`.
///
/// # Panics
///
/// Panics when the WAL writer cannot be built.
fn embedded_scribe(wal_dir: &std::path::Path) -> ScribeImpl {
    let wal = Arc::new(
        WalWriter::new(wal_dir, *Uuid::nil().as_bytes(), 1, WalConfig::default())
            .expect("WAL writer"),
    );
    let operator = Arc::new(object_store::memory::InMemory::new());
    ScribeImpl::new_for_embedded_with_deps(operator, wal, &Uuid::nil().to_string(), 1)
}

/// The `bifrost.metrics.points` frame carrying `rows` in `payload` form,
/// written by one principal per tenant, as one writer's batches are.
fn points_frame(
    tenant: DataTenantId,
    batch_id: Uuid,
    rows: &RecordBatch,
    native: bool,
) -> ScribeIngressFrame {
    let principal = Principal::new(
        PrincipalId::new(tenant.as_uuid()),
        PrincipalKind::User,
        tenant,
        PermissionSet::new(),
    );
    ScribeIngressFrame {
        attributed_cards: None,
        dimensions: None,
        workload: principal.workload_uid.clone(),
        attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
        authenticated_tenant: tenant,
        principal,
        table: TableRef::new(BifrostNamespace::Metrics, "points"),
        expected_schema_fingerprint: Some(projected_source_schema_fingerprint(
            rows.schema().as_ref(),
        )),
        table_version: None,
        request_id: RequestId::now_v7(),
        batch_id,
        measured_wire_bytes: 0,
        payload: if native {
            IngressPayload::ArrowIpc(bytes::Bytes::from(ipc_stream(std::slice::from_ref(rows))))
        } else {
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ]))
        },
    }
}

/// Read `tenant`'s hot rows of one metrics table over the hours from
/// `first_hour_nanos` through `last_hour_nanos`, as `(hour, series_id)`
/// sorted, where `hour` is the row's `time_column` truncated to its hour.
///
/// # Panics
///
/// Panics when the read fails or a column is absent or mistyped.
async fn series_keys(
    scribe: &ScribeImpl,
    tenant: DataTenantId,
    table: &str,
    time_column: &str,
    (first_hour_nanos, last_hour_nanos): (u64, u64),
) -> Vec<(i64, Vec<u8>)> {
    let hour = |nanos: u64| {
        crate::catalog::TimeGranularity::Hour
            .bucket(chrono::DateTime::from_timestamp_nanos(
                i64::try_from(nanos).expect("the fixed instant fits i64"),
            ))
            .expect("a fixed instant buckets into an hour")
    };
    let stored = live_rows(
        scribe,
        &FetchLiveTailRequest {
            pruning: None,
            requirements: None,
            memory: crate::scribe::memtable::tests::unbounded_pool(),
            binding: TenantTableBinding::resolve((
                tenant,
                TableRef::new(BifrostNamespace::Metrics, table),
            ))
            .expect("binding"),
            target_stream: StreamIdentity::new(NodeId::new(Uuid::nil()), WriterEpoch::new(1)),
            start_partition: hour(first_hour_nanos),
            end_partition: hour(last_hour_nanos),
            required_fields: crate::scribe::tail_rpc::fixtures::named_fields([
                "series_id",
                time_column,
            ]),
            query_id: Uuid::new_v4(),
            capture_id: Uuid::nil(),
        },
        "series snapshot",
    )
    .await;
    let mut keys = Vec::new();
    for batch in &stored {
        let ids = batch
            .column_by_name("series_id")
            .and_then(|column| column.as_fixed_size_binary_opt())
            .expect("series_id is FixedSizeBinary");
        let times = batch
            .column_by_name(time_column)
            .and_then(|column| {
                column.as_primitive_opt::<arrow::datatypes::TimestampNanosecondType>()
            })
            .expect("the time column is a nanosecond timestamp");
        for row in 0..batch.num_rows() {
            let nanos = times.value(row);
            keys.push((
                nanos - nanos.rem_euclid(i64::try_from(HOUR_NANOS).expect("hour fits i64")),
                ids.value(row).to_vec(),
            ));
        }
    }
    keys.sort();
    keys
}

/// The one `series_id` every point of `rows` carries.
///
/// # Panics
///
/// Panics when `rows` has no `series_id` or its points span several series.
fn single_series_id(rows: &RecordBatch) -> Vec<u8> {
    let ids = rows
        .column_by_name("series_id")
        .and_then(|column| column.as_fixed_size_binary_opt())
        .expect("projected points carry series_id");
    let first = ids.value(0).to_vec();
    assert!(
        (0..ids.len()).all(|row| ids.value(row) == first.as_slice()),
        "the fixture is one series"
    );
    first
}

/// One series ingested in two batches in one hour, then in the next hour,
/// has one series row per hour, and the second batch of the first hour,
/// whose series this process already made durable, writes no series row.
///
/// # Panics
///
/// Panics when a points batch is refused, or the series rows are not exactly
/// one per hour carrying the points' own `series_id`.
#[tokio::test]
async fn a_series_has_one_row_per_hour_and_repeats_are_suppressed() {
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let scribe = embedded_scribe(temp_dir.path());
    let tenant = DataTenantId::new_v7();
    let first = FIXTURE_POINT_TIME_NANOS;
    let next = first + HOUR_NANOS;
    let batches = [
        projected_metric_batch_at(first),
        projected_metric_batch_at(first + 100),
        projected_metric_batch_at(next),
    ];
    for rows in &batches {
        Scribe::ingest_frame(&scribe, points_frame(tenant, Uuid::now_v7(), rows, false))
            .await
            .expect("the points batch and its series rows are durable");
    }

    let id = single_series_id(&batches[0]);
    let hour = |nanos: u64| i64::try_from(nanos).expect("hour fits i64");
    assert_eq!(
        series_keys(&scribe, tenant, "series", "hour_unix_nano", (first, next)).await,
        vec![(hour(first), id.clone()), (hour(next), id.clone())],
        "one series row per hour, none for the repeat in the first hour"
    );
    assert_eq!(
        series_keys(&scribe, tenant, "points", "time_unix_nano", (first, next))
            .await
            .len(),
        12,
        "every point is durable"
    );
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// `rows` with its `run_id` correlation column set to `runs`, one per row.
///
/// # Panics
///
/// Panics when `rows` has no `run_id` column or `runs` is not one per row.
fn with_runs(rows: &RecordBatch, runs: &[&str]) -> RecordBatch {
    let at = rows
        .schema()
        .index_of("run_id")
        .expect("projected points carry run_id");
    let mut columns = rows.columns().to_vec();
    columns[at] = Arc::new(arrow::array::StringArray::from(runs.to_vec()));
    RecordBatch::try_new(rows.schema(), columns).expect("the runs are one per row")
}

/// `tenant`'s rows of metrics `table` over the hours `first_hour_nanos`
/// through `last_hour_nanos`, read from writer `epoch`'s stream, each as its hex `series_id` then its `run_id`,
/// `deployment_environment`, `service_name` and `workload_card_uid`, sorted.
///
/// # Panics
///
/// Panics when the read fails or a column is absent or not UTF-8.
async fn series_contexts(
    scribe: &ScribeImpl,
    tenant: DataTenantId,
    table: &str,
    (first_hour_nanos, last_hour_nanos): (u64, u64),
    epoch: i64,
) -> Vec<(String, [Option<String>; 4])> {
    /// The accepted-context columns a series row is indexed under: a point
    /// matches its row only when every one of them agrees.
    const CONTEXT: [&str; 4] = [
        "run_id",
        "deployment_environment",
        "service_name",
        "workload_card_uid",
    ];
    let hour = |nanos: u64| {
        crate::catalog::TimeGranularity::Hour
            .bucket(chrono::DateTime::from_timestamp_nanos(
                i64::try_from(nanos).expect("the fixed instant fits i64"),
            ))
            .expect("a fixed instant buckets into an hour")
    };
    let stored = live_rows(
        scribe,
        &FetchLiveTailRequest {
            pruning: None,
            requirements: None,
            memory: crate::scribe::memtable::tests::unbounded_pool(),
            binding: TenantTableBinding::resolve((
                tenant,
                TableRef::new(BifrostNamespace::Metrics, table),
            ))
            .expect("binding"),
            target_stream: StreamIdentity::new(NodeId::new(Uuid::nil()), WriterEpoch::new(epoch)),
            start_partition: hour(first_hour_nanos),
            end_partition: hour(last_hour_nanos),
            required_fields: crate::scribe::tail_rpc::fixtures::named_fields(
                std::iter::once("series_id").chain(CONTEXT),
            ),
            query_id: Uuid::new_v4(),
            capture_id: Uuid::nil(),
        },
        "series context snapshot",
    )
    .await;
    let mut rows = Vec::new();
    for batch in &stored {
        let ids = batch
            .column_by_name("series_id")
            .and_then(|column| column.as_fixed_size_binary_opt())
            .expect("series_id is FixedSizeBinary");
        let texts = CONTEXT.map(|name| {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_string_opt::<i32>())
                .expect("the context column is UTF-8")
        });
        for row in 0..batch.num_rows() {
            rows.push((
                hex::encode(ids.value(row)),
                texts.map(|text| text.is_valid(row).then(|| text.value(row).to_owned())),
            ));
        }
    }
    rows.sort();
    rows
}

/// One series in one hour has a series row for each accepted context its
/// points carry: each native run, within one batch and across batches, and
/// each accepted environment and workload Service across batches. A batch
/// repeating a context already durable writes no row, and every row keeps the
/// points' own `series_id`.
///
/// # Panics
///
/// Panics when a points batch is refused, a context has no series row, a
/// repeated context writes another, a row carries another `series_id`, or a
/// durable point's context differs from the series rows'.
#[tokio::test]
async fn a_series_has_one_row_per_accepted_context_in_an_hour() {
    use crate::tables::{CardDescriptor, FrameDimensions};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardUid;

    let temp_dir = TempDir::new().expect("WAL temp dir");
    let scribe = embedded_scribe(temp_dir.path());
    let tenant = DataTenantId::new_v7();
    let at = FIXTURE_POINT_TIME_NANOS;
    let rows = projected_metric_batch_at(at);
    let id = hex::encode(single_series_id(&rows));
    let ingest = |frame: ScribeIngressFrame| {
        let scribe = &scribe;
        async move {
            Scribe::ingest_frame(scribe, frame)
                .await
                .expect("the points batch and its series rows are durable");
        }
    };
    // Two runs in one native batch, a third in the next, then the first again.
    ingest(points_frame(
        tenant,
        Uuid::now_v7(),
        &with_runs(&rows, &["run-a", "run-a", "run-b", "run-b"]),
        true,
    ))
    .await;
    ingest(points_frame(
        tenant,
        Uuid::now_v7(),
        &with_runs(&rows, &["run-c"; 4]),
        true,
    ))
    .await;
    ingest(points_frame(
        tenant,
        Uuid::now_v7(),
        &with_runs(&rows, &["run-a"; 4]),
        true,
    ))
    .await;
    // Two accepted environments, then two workloads whose Services Gate described.
    let accepted = |environment: Option<&str>, workload: Option<(&CardUid, &str)>| {
        let mut frame = points_frame(tenant, Uuid::now_v7(), &rows, false);
        frame.workload = workload.map(|(uid, _)| uid.clone());
        frame.dimensions = Some(FrameDimensions {
            environment: environment.map(str::to_owned),
            cards: workload
                .map(|(uid, service)| {
                    (
                        uid.clone(),
                        CardDescriptor {
                            kind: CardKind::Service,
                            name: service.to_owned(),
                            version: "1.0.0".to_owned(),
                        },
                    )
                })
                .into_iter()
                .collect(),
        });
        frame
    };
    ingest(accepted(Some("dev"), None)).await;
    ingest(accepted(Some("prod"), None)).await;
    ingest(accepted(Some("prod"), None)).await;
    let (checkout, billing) = (
        CardUid::new(Uuid::now_v7().to_string()).expect("card uid"),
        CardUid::new(Uuid::now_v7().to_string()).expect("card uid"),
    );
    ingest(accepted(None, Some((&checkout, "checkout")))).await;
    ingest(accepted(None, Some((&billing, "billing")))).await;

    let text = |value: &str| Some(value.to_owned());
    let mut expected = vec![
        (id.clone(), [text("run-a"), None, None, None]),
        (id.clone(), [text("run-b"), None, None, None]),
        (id.clone(), [text("run-c"), None, None, None]),
        (id.clone(), [None, text("dev"), None, None]),
        (id.clone(), [None, text("prod"), None, None]),
        (
            id.clone(),
            [None, None, text("checkout"), text(checkout.as_str())],
        ),
        (
            id.clone(),
            [None, None, text("billing"), text(billing.as_str())],
        ),
    ];
    expected.sort();
    assert_eq!(
        series_contexts(&scribe, tenant, "series", (at, at), 1).await,
        expected,
        "one series row per context, none for a repeated context"
    );
    let mut points = series_contexts(&scribe, tenant, "points", (at, at), 1).await;
    points.dedup();
    assert_eq!(
        points, expected,
        "every durable point keeps its context, and each has its series row"
    );
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// A series admission that fails fails its points admission: no point is
/// durable without its series row, and the writer's retry of the same batch
/// writes both.
///
/// The series rows go through the canonical ingress path, so a decoded-request
/// ceiling below their size refuses them while the native points batch, which
/// that ceiling does not bind, is otherwise admissible.
///
/// # Panics
///
/// Panics when the points are admitted while their series admission fails,
/// a point is durable after that failure, or the retry does not store both.
#[tokio::test]
async fn a_failed_series_admission_fails_the_points_admission() {
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let scribe = embedded_scribe(temp_dir.path());
    let tenant = DataTenantId::new_v7();
    let rows = projected_metric_batch();
    let hours = (FIXTURE_POINT_TIME_NANOS, FIXTURE_POINT_TIME_NANOS);
    let batch_id = Uuid::now_v7();

    scribe.set_decoded_request_limit_for_test(1);
    let error = Scribe::ingest_frame(&scribe, points_frame(tenant, batch_id, &rows, true))
        .await
        .expect_err("a refused series admission refuses its points");
    assert!(
        matches!(error, ScribeError::DecodedPayloadTooLarge { .. }),
        "the series refusal is the points refusal: {error:?}"
    );
    assert!(
        series_keys(&scribe, tenant, "points", "time_unix_nano", hours)
            .await
            .is_empty(),
        "no point is durable without its series row"
    );

    scribe.set_decoded_request_limit_for_test(usize::MAX);
    Scribe::ingest_frame(&scribe, points_frame(tenant, batch_id, &rows, true))
        .await
        .expect("the retried batch is admitted with its series rows");
    let hour = i64::try_from(FIXTURE_POINT_TIME_NANOS).expect("hour fits i64");
    assert_eq!(
        series_keys(&scribe, tenant, "series", "hour_unix_nano", hours).await,
        vec![(hour, single_series_id(&rows))]
    );
    assert_eq!(
        series_keys(&scribe, tenant, "points", "time_unix_nano", hours)
            .await
            .len(),
        4
    );
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// Drives `ingest` until the WAL's post-sync fault holds a group with a slice
/// `target` matches, retained after its completed sync, then drops `ingest`
/// unanswered and stops `scribe` as a crash would, returning once its owners
/// and WAL IO have finished.
///
/// # Panics
///
/// Panics when `ingest` answers first or the fault's watch closes.
async fn crash_once_held(
    scribe: &ScribeImpl,
    wal: &WalWriter,
    target: impl Fn(&crate::scribe::preprocess::AppendSliceId) -> bool,
    ingest: impl std::future::Future<Output = Result<crate::contracts::FrameAdmission, ScribeError>>,
) {
    let mut held = wal.post_sync_held_for_test();
    let mut ingest = Box::pin(ingest);
    tokio::select! {
        biased;
        result = &mut ingest => panic!("the held admission answered: {result:?}"),
        held = held.wait_for(|slices| slices.iter().any(&target)) => {
            drop(held.expect("the WAL's faults outlive its Scribe"));
        }
    }
    drop(ingest);
    scribe.abort_and_settle_for_test().await;
}

/// One embedded Scribe at writer `epoch` over the WAL under `wal_dir`, after
/// ordinary WAL replay; a restart is the next epoch over the same directory.
///
/// # Panics
///
/// Panics when the WAL writer cannot be built or replay fails.
async fn restarted_scribe(wal_dir: &std::path::Path, epoch: i64) -> (Arc<WalWriter>, ScribeImpl) {
    let wal = Arc::new(
        WalWriter::new(
            wal_dir,
            *Uuid::nil().as_bytes(),
            epoch,
            WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let operator = Arc::new(object_store::memory::InMemory::new());
    let scribe = ScribeImpl::new_for_embedded_with_deps(
        operator,
        Arc::clone(&wal),
        &Uuid::nil().to_string(),
        epoch,
    );
    scribe
        .replay_wal_async()
        .await
        .expect("ordinary WAL replay");
    (wal, scribe)
}

/// A process that stops after a points batch's series rows are durable,
/// before its points are dispatched, recovers the series row and no point
/// through ordinary WAL replay, and the writer's retry of that batch is
/// admitted with every point indexed by its series row.
///
/// The WAL's post-sync fault holds the series admission retained after its
/// completed sync, unanswered; the process is then aborted without graceful
/// flush, and its owners and WAL IO finish before the next writer opens.
///
/// # Panics
///
/// Panics when the held admission answers, replay fails, a point is
/// recovered, the series row is not, or the retry is refused or leaves a
/// point without its series row for its hour and context.
#[tokio::test]
async fn a_stop_after_durable_series_rows_recovers_them_and_admits_the_retry() {
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let tenant = DataTenantId::new_v7();
    let at = FIXTURE_POINT_TIME_NANOS;
    let rows = with_runs(&projected_metric_batch_at(at), &["run-a"; 4]);
    let batch_id = Uuid::now_v7();

    let (wal, scribe) = restarted_scribe(temp_dir.path(), 1).await;
    wal.trip_post_sync_failure_for_test();
    crash_once_held(
        &scribe,
        &wal,
        |slice| slice.seal_key.table.name == "series",
        Scribe::ingest_frame(&scribe, points_frame(tenant, batch_id, &rows, true)),
    )
    .await;
    drop((scribe, wal));

    let (_wal, scribe) = restarted_scribe(temp_dir.path(), 2).await;
    let series = series_contexts(&scribe, tenant, "series", (at, at), 2).await;
    assert_eq!(series.len(), 1, "the durable series row is recovered");
    assert!(
        series_contexts(&scribe, tenant, "points", (at, at), 2)
            .await
            .is_empty(),
        "no point was dispatched"
    );
    Scribe::ingest_frame(&scribe, points_frame(tenant, batch_id, &rows, true))
        .await
        .expect("the writer's retry of the interrupted batch is admitted");
    let points = series_contexts(&scribe, tenant, "points", (at, at), 2).await;
    assert_eq!(points.len(), 4, "the retried points are durable");
    assert!(
        points.iter().all(|point| series.contains(point)),
        "every point has its series row for its hour and context"
    );
    assert_eq!(
        series_contexts(&scribe, tenant, "series", (at, at), 2).await,
        series,
        "the retry adds no second series row"
    );
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// A process that stops after points are durable but before they are
/// answered recovers them through ordinary WAL replay, each with its series
/// row for its hour and context.
///
/// The first batch is answered with its series row; the WAL's post-sync
/// fault then holds a later batch of the same series retained after its
/// completed sync, unanswered; the process is then aborted without graceful
/// flush, and its owners and WAL IO finish before the next writer opens.
///
/// # Panics
///
/// Panics when the held admission answers, replay fails, the unanswered
/// points are not recovered, or a recovered point lacks its series row.
#[tokio::test]
async fn a_stop_after_durable_unanswered_points_recovers_every_point_indexed() {
    let temp_dir = TempDir::new().expect("WAL temp dir");
    let tenant = DataTenantId::new_v7();
    let at = FIXTURE_POINT_TIME_NANOS;
    let (rows, later) = (
        with_runs(&projected_metric_batch_at(at), &["run-a"; 4]),
        with_runs(&projected_metric_batch_at(at + 100), &["run-a"; 4]),
    );
    let unanswered = Uuid::now_v7();

    let (wal, scribe) = restarted_scribe(temp_dir.path(), 1).await;
    Scribe::ingest_frame(&scribe, points_frame(tenant, Uuid::now_v7(), &rows, true))
        .await
        .expect("the first batch and its series row are durable");
    wal.trip_post_sync_failure_for_test();
    crash_once_held(
        &scribe,
        &wal,
        |slice| slice.batch_id == unanswered,
        Scribe::ingest_frame(&scribe, points_frame(tenant, unanswered, &later, true)),
    )
    .await;
    drop((scribe, wal));

    let (_wal, scribe) = restarted_scribe(temp_dir.path(), 2).await;
    let series = series_contexts(&scribe, tenant, "series", (at, at), 2).await;
    let points = series_contexts(&scribe, tenant, "points", (at, at), 2).await;
    assert_eq!(series.len(), 1, "the series row is recovered");
    assert_eq!(
        points.len(),
        8,
        "the answered and the unanswered points are recovered"
    );
    assert!(
        points.iter().all(|point| series.contains(point)),
        "every recovered point has its series row for its hour and context"
    );
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}
