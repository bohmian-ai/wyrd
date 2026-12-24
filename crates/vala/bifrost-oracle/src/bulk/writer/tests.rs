use std::sync::atomic::AtomicBool;

use arrow::datatypes::{DataType, Field, Schema};
use wyrd_spec::vala::api::{
    NullOrderWire, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
    SortDirectionWire, SortKeyWire,
};
use wyrd_spec::vala::ids::TableVersion;
use wyrd_spec::vala::{WYRD_INGESTED_AT, WYRD_REQUEST_ID};

use crate::bulk::sealer::{SortPartOutcome, relativize_uri};
use crate::catalog::PartitionScheme;
use crate::catalog::layout::PhysicalLayout;

use super::*;

/// `roll_target_bytes` computes `target * 7 / 8` without overflow and
/// produces `~1.75 GiB` on Forge's `2 GiB` default.
#[test]
fn roll_target_bytes_computes_seven_eighths() {
    let two_gib: u64 = 2 * 1024 * 1024 * 1024;
    assert_eq!(roll_target_bytes(two_gib), 1_879_048_192);
    assert_eq!(roll_target_bytes(800), 700);
    assert_eq!(roll_target_bytes(1), 1);
    assert_eq!(roll_target_bytes(0), 1);
}

/// Custom `sort_keys` and the default `wyrd_ingested_at` layout both pass
/// bulk-load policy validation when every referenced column exists.
#[test]
fn custom_sort_keys_accepted() {
    let iceberg_schema = Arc::new(
        iceberg::spec::Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                iceberg::spec::NestedField::required(
                    1,
                    WYRD_INGESTED_AT,
                    iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Timestamptz),
                )
                .into(),
                iceberg::spec::NestedField::required(
                    2,
                    "user_id",
                    iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Long),
                )
                .into(),
            ])
            .build()
            .expect("iceberg schema builds"),
    );
    let arrow_schema =
        iceberg::arrow::schema_to_arrow_schema(&iceberg_schema).expect("arrow schema");
    let make_def = |sort_keys: Vec<SortKeyWire>| {
        let wire = PhysicalLayoutWire {
            time_column: None,
            partition_by: vec![PartitionFieldWire {
                column: WYRD_INGESTED_AT.to_owned(),
                transform: PartitionTransformWire::Day,
                buckets: None,
                width: None,
            }],
            sort_keys,
            bloom_columns: Vec::new(),
        };
        let layout = PhysicalLayout::resolve("bifrost.datasets.events", &arrow_schema, Some(&wire))
            .expect("layout builds");
        let partition_scheme = PartitionScheme::of_wire(&wire, 0).expect("scheme builds");
        TableDefinition {
            table_version: TableVersion::INITIAL,
            spec_id: 0,
            sort_order_id: 1,
            schema: Arc::clone(&iceberg_schema),
            layout,
            partition_scheme,
        }
    };

    let default_unsorted = make_def(Vec::new());
    assert!(validate_bulk_table_policy("bifrost.datasets.events", &default_unsorted).is_ok());

    let sorted = make_def(vec![SortKeyWire {
        column: "user_id".to_owned(),
        direction: SortDirectionWire::Asc,
        null_order: NullOrderWire::Last,
    }]);
    assert!(validate_bulk_table_policy("bifrost.datasets.events", &sorted).is_ok());
}

/// Caller-supplied `wyrd_*` or managed columns are rejected with
/// `ReservedColumn`, and duplicate columns are rejected with `InvalidStream`.
#[test]
fn reserved_and_duplicate_columns_rejected() {
    let ok_schema = Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("value", DataType::Utf8, true),
    ]);
    assert!(reject_caller_reserved_columns(&ok_schema).is_ok());

    for reserved in [
        WYRD_INGESTED_AT,
        WYRD_REQUEST_ID,
        "wyrd_custom_col",
        "run_id",
    ] {
        let bad = Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new(reserved, DataType::Utf8, true),
        ]);
        let err =
            reject_caller_reserved_columns(&bad).expect_err("reserved column must be rejected");
        assert!(
            matches!(err, BulkIngestError::ReservedColumn { ref column } if column == reserved),
            "expected ReservedColumn({reserved}), got {err:?}"
        );
    }

    let dup = Schema::new(vec![
        Field::new("value", DataType::Utf8, true),
        Field::new("value", DataType::Utf8, true),
    ]);
    let err = reject_caller_reserved_columns(&dup).expect_err("duplicate must be rejected");
    assert!(matches!(err, BulkIngestError::InvalidStream { .. }));
}

/// When one concurrent unsorted-part worker returns an error,
/// [`SortWorkerGuard`] signals cancellation to every sibling worker and
/// joins all of them before returning the error.
#[test]
fn sort_worker_guard_cancels_and_joins_all_siblings_on_error() {
    let parent_cancel = CancellationToken::new();
    let mut guard = SortWorkerGuard::new(parent_cancel.clone());
    let cancel_flag = guard.cancel_flag();

    let failing = std::thread::spawn(|| -> SortPartOutcome {
        Err(BulkIngestError::Internal {
            detail: "simulated sort worker failure".to_owned(),
        })
    });
    guard.push(failing);

    let mut sibling_exited = Vec::new();
    for _ in 0..3 {
        let flag = Arc::clone(&cancel_flag);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_clone = Arc::clone(&exited);
        let handle = std::thread::spawn(move || -> SortPartOutcome {
            while !flag.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
            exited_clone.store(true, Ordering::Release);
            Err(BulkIngestError::ShuttingDown)
        });
        guard.push(handle);
        sibling_exited.push(exited);
    }

    let err = guard
        .join_oldest()
        .expect_err("failing worker error must propagate");
    assert!(matches!(err, BulkIngestError::Internal { .. }));
    assert!(cancel_flag.load(Ordering::Acquire));
    assert!(parent_cancel.is_cancelled());
    assert_eq!(guard.len(), 0);
    for (idx, exited) in sibling_exited.iter().enumerate() {
        assert!(
            exited.load(Ordering::Acquire),
            "sibling worker {idx} must be joined before join_oldest() returns"
        );
    }
}

/// Builds a test [`TableDefinition`] with `(group_key: Int64, payload: Utf8)`
/// plus managed columns and `sort_keys = [group_key ASC]`.
fn sorted_test_table_definition() -> Arc<TableDefinition> {
    let wire = PhysicalLayoutWire {
        time_column: None,
        partition_by: vec![PartitionFieldWire {
            column: WYRD_INGESTED_AT.to_owned(),
            transform: PartitionTransformWire::Day,
            buckets: None,
            width: None,
        }],
        sort_keys: vec![SortKeyWire {
            column: "group_key".to_owned(),
            direction: SortDirectionWire::Asc,
            null_order: NullOrderWire::Last,
        }],
        bloom_columns: Vec::new(),
    };
    let iceberg_schema = Arc::new(
        crate::tables::iceberg_schema_for(&Schema::new(
            crate::tables::managed_columns::ensure_managed_columns(vec![
                Field::new("group_key", DataType::Int64, false),
                Field::new("payload", DataType::Utf8, false),
            ]),
        ))
        .expect("build iceberg schema"),
    );
    let arrow_schema =
        iceberg::arrow::schema_to_arrow_schema(&iceberg_schema).expect("arrow schema");
    let layout =
        PhysicalLayout::resolve("bifrost.datasets.sorted_parts", &arrow_schema, Some(&wire))
            .expect("resolve layout");
    let partition_scheme = PartitionScheme::of_wire(&wire, 0).expect("partition scheme");
    Arc::new(TableDefinition {
        table_version: TableVersion::INITIAL,
        spec_id: 0,
        sort_order_id: 1,
        schema: iceberg_schema,
        layout,
        partition_scheme,
    })
}

/// Reads every Vortex part in `output.data_files`, asserts each file is
/// non-empty, internally non-decreasing in `group_key`, and stamped with
/// `expected_sort_order_id`, returning all decoded keys across all parts.
fn decode_and_verify_sorted_parts(
    warehouse_root: &std::path::Path,
    output: &BulkWriteOutput,
    expected_sort_order_id: i32,
) -> Vec<i64> {
    let warehouse = format!("file://{}", warehouse_root.display());
    let mut all_keys = Vec::new();
    for df in &output.data_files {
        assert_eq!(
            df.sort_order_id(),
            Some(expected_sort_order_id),
            "every committed DataFile must stamp sort_order_id"
        );
        let rel = relativize_uri(&warehouse, df.file_path()).expect("relativize");
        let full_path = warehouse_root.join(rel);
        let run =
            crate::vortex::SealedRun::open_recovered(&full_path).expect("open written vortex part");
        let mut file_keys = Vec::new();
        for batch in run.into_batches(None, 1024).expect("plan vortex scan") {
            let batch = batch.expect("decode vortex batch");
            let idx = batch
                .schema()
                .index_of("group_key")
                .expect("group_key column");
            let col = batch
                .column(idx)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("Int64Array");
            for i in 0..col.len() {
                file_keys.push(col.value(i));
            }
        }
        assert!(!file_keys.is_empty(), "written part must be non-empty");
        for w in file_keys.windows(2) {
            assert!(
                w[0] <= w[1],
                "physical rows inside part must be non-decreasing: {} > {}",
                w[0],
                w[1]
            );
        }
        all_keys.extend(file_keys);
    }
    all_keys
}

/// Option A (a): Monotonic multi-part load streams directly to
/// independently sorted Vortex parts with zero `/tmp` spills, stamps
/// `sort_order_id`, preserves all rows, and returns `pool.reserved() == 0`.
#[test]
fn monotonic_multi_part_load_streams_directly_to_sorted_vortex_parts() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
    );
    let pool = crate::resources::bounded_memory_pool(64 << 20);
    let definition = sorted_test_table_definition();
    let warehouse = format!("file://{}", dir.path().display());

    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/monotonic_parts"),
        warehouse_prefix: warehouse,
        definition,
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 1,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: CancellationToken::new(),
        effective_cpu: 4,
    };

    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let (tx, rx) = mpsc::channel(4);
    let mut expected_keys = Vec::new();
    let writer_handle = std::thread::spawn(move || run_bulk_writer(rx, params));
    // Stream more batches than `SEALER_CHANNEL_CAPACITY` (16) so channel
    // backpressure guarantees the background sealer encodes early batches and
    // updates `estimated_bytes` past `roll_target_bytes: 1` before EOF.
    for batch_idx in 0..20_i64 {
        let keys: Vec<i64> = (0..256_i64).map(|i| batch_idx * 256 + i).collect();
        expected_keys.extend_from_slice(&keys);
        let payloads: Vec<String> = keys
            .iter()
            .map(|k| format!("mono-{k:05}-{}", "x".repeat(32)))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(keys)),
                Arc::new(arrow::array::StringArray::from(payloads)),
            ],
        )
        .expect("build batch");
        let reserved = ReservedBatch::try_new(batch, &pool, "test-mono").expect("reserve");
        if tx.blocking_send(reserved).is_err() {
            break;
        }
    }
    drop(tx);

    let output = writer_handle
        .join()
        .expect("bulk writer thread")
        .expect("monotonic bulk load succeeds");
    assert_eq!(output.rows_loaded, 256 * 20);
    assert!(
        output.data_files.len() >= 2,
        "expected multiple rolled sorted parts, got {}",
        output.data_files.len()
    );
    assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

    let mut decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
    decoded.sort_unstable();
    assert_eq!(decoded, expected_keys);
}

/// Option A (b): Both intra-batch `SingleWraparound` and cross-batch
/// wraparound split cleanly into independently sorted Vortex parts with
/// zero `/tmp` spill, stamped `sort_order_id`, exact row preservation, and
/// `pool.reserved() == 0`.
#[test]
fn wraparound_load_splits_cleanly_into_independently_sorted_parts() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
    );
    let pool = crate::resources::bounded_memory_pool(64 << 20);
    let definition = sorted_test_table_definition();
    let warehouse = format!("file://{}", dir.path().display());

    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/wraparound_parts"),
        warehouse_prefix: warehouse,
        definition,
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        // Large roll target so parts roll ONLY due to wraparound splits.
        roll_target_bytes: 512 << 20,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: CancellationToken::new(),
        effective_cpu: 4,
    };

    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let make_batch = |keys: &[i64]| -> ReservedBatch {
        let payloads: Vec<String> = keys.iter().map(|k| format!("wrap-{k}")).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                Arc::new(arrow::array::StringArray::from(payloads)),
            ],
        )
        .expect("build batch");
        ReservedBatch::try_new(batch, &pool, "test-wrap").expect("reserve")
    };

    // Batch 0: monotonic [100..200)
    // Batch 1: intra-batch SingleWraparound [200..250, 10..60)
    // Batch 2: cross-batch wraparound [5..25) (5 < 59)
    let k0: Vec<i64> = (100..200).collect();
    let k1: Vec<i64> = (200..250).chain(10..60).collect();
    let k2: Vec<i64> = (5..25).collect();
    let mut expected: Vec<i64> = Vec::new();
    expected.extend_from_slice(&k0);
    expected.extend_from_slice(&k1);
    expected.extend_from_slice(&k2);
    expected.sort_unstable();

    let (tx, rx) = mpsc::channel(8);
    tx.blocking_send(make_batch(&k0)).expect("send k0");
    tx.blocking_send(make_batch(&k1)).expect("send k1");
    tx.blocking_send(make_batch(&k2)).expect("send k2");
    drop(tx);

    let output = run_bulk_writer(rx, params).expect("wraparound bulk load succeeds");
    assert_eq!(output.rows_loaded, expected.len() as u64);
    assert_eq!(
        output.data_files.len(),
        3,
        "expected 3 independently sorted parts (head+k0, wrap tail, cross-batch wrap)"
    );
    assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

    let mut decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
    decoded.sort_unstable();
    assert_eq!(decoded, expected);
}

/// A cold-start `SingleWraparound` batch (such as a 2-row `[40, 30]`
/// partition with no open streaming sealer) routes into the in-memory
/// unsorted buffer and emits ONE sorted Vortex file rather than splitting
/// into 1-row stub parts.
#[test]
fn cold_start_single_wraparound_routes_to_unsorted_buffer_for_single_part() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
    );
    let pool = crate::resources::bounded_memory_pool(64 << 20);
    let definition = sorted_test_table_definition();
    let warehouse = format!("file://{}", dir.path().display());

    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/cold_wraparound"),
        warehouse_prefix: warehouse,
        definition,
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 512 << 20,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: CancellationToken::new(),
        effective_cpu: 4,
    };

    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        user_schema,
        vec![
            Arc::new(arrow::array::Int64Array::from(vec![40, 30])),
            Arc::new(arrow::array::StringArray::from(vec!["row-40", "row-30"])),
        ],
    )
    .expect("build 2-row wraparound batch");
    let reserved = ReservedBatch::try_new(batch, &pool, "test-cold-wrap").expect("reserve");

    let (tx, rx) = mpsc::channel(2);
    tx.blocking_send(reserved).expect("send");
    drop(tx);

    let output = run_bulk_writer(rx, params).expect("cold-start wraparound load succeeds");
    assert_eq!(output.rows_loaded, 2);
    assert_eq!(
        output.data_files.len(),
        1,
        "cold-start SingleWraparound must sort into one Vortex file instead of two 1-row stubs"
    );
    assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

    let decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
    assert_eq!(decoded, vec![30, 40]);
}

/// Batches whose Arrow buffers retain far more memory than their rows encode
/// to, as empty string columns sliced from a decoded IPC frame do, stay in one
/// part: only the estimated encoded size rolls a part.
#[test]
fn memory_retained_by_queued_batches_never_rolls_a_part() {
    const RETAINED_BYTES: usize = 2 << 20;
    const ROWS: usize = 64;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
    );
    let pool = crate::resources::bounded_memory_pool(64 << 20);
    let warehouse = format!("file://{}", dir.path().display());
    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/retained_memory"),
        warehouse_prefix: warehouse,
        definition: sorted_test_table_definition(),
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 1 << 20,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: CancellationToken::new(),
        effective_cpu: 4,
    };
    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));

    let (tx, rx) = mpsc::channel(8);
    for first_key in [0_i64, 1_000, 2_000, 3_000] {
        let keys = arrow::array::Int64Array::from_iter_values((first_key..).take(ROWS));
        let empty_strings = arrow::array::StringArray::new(
            arrow::buffer::OffsetBuffer::new_zeroed(ROWS),
            arrow::buffer::Buffer::from(vec![0_u8; RETAINED_BYTES]).slice_with_length(0, 0),
            None,
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&user_schema),
            vec![Arc::new(keys), Arc::new(empty_strings)],
        )
        .expect("build batch");
        assert!(batch.get_array_memory_size() > RETAINED_BYTES);
        let reserved = ReservedBatch::try_new(batch, &pool, "test-retained").expect("reserve");
        tx.blocking_send(reserved).expect("send");
    }
    drop(tx);

    let output = run_bulk_writer(rx, params).expect("sorted bulk load succeeds");
    assert_eq!(output.rows_loaded, 4 * ROWS as u64);
    assert_eq!(output.data_files.len(), 1);
}

/// Option A (c): Unsorted load sorts admitted chunks in memory into
/// independently sorted Vortex parts with stamped `sort_order_id`, exact
/// row preservation, multi-part rolling, and `pool.reserved() == 0` on
/// success.
#[test]
fn unsorted_load_sorts_in_memory_chunks_into_sorted_parts() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
    );
    let definition = sorted_test_table_definition();
    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));

    let pool = crate::resources::bounded_memory_pool(64 << 20);
    let warehouse = format!("file://{}", dir.path().display());
    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/unsorted_parts"),
        warehouse_prefix: warehouse.clone(),
        definition: Arc::clone(&definition),
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 16 * 1024,
        max_open_partitions: 8,
        objects: Arc::clone(&store),
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: CancellationToken::new(),
        effective_cpu: 4,
    };

    let mut expected = Vec::new();
    let (tx, rx) = mpsc::channel(8);
    for batch_idx in 0..3_i64 {
        let keys: Vec<i64> = (0..3_000_i64)
            .map(|i| ((i * 37 + batch_idx * 13) % 500) - 250)
            .collect();
        expected.extend_from_slice(&keys);
        let payloads: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("unsorted-{batch_idx}-{i}-{k}-{}", "p".repeat(32)))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(keys)),
                Arc::new(arrow::array::StringArray::from(payloads)),
            ],
        )
        .expect("build unsorted batch");
        let reserved = ReservedBatch::try_new(batch, &pool, "test-unsorted").expect("reserve");
        tx.blocking_send(reserved).expect("send");
    }
    drop(tx);
    expected.sort_unstable();

    let output = run_bulk_writer(rx, params).expect("unsorted bulk load succeeds");
    assert_eq!(output.rows_loaded, 9_000);
    assert!(
        output.data_files.len() >= 2,
        "expected multiple sorted parts from unsorted load, got {}",
        output.data_files.len()
    );
    assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

    let mut decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
    decoded.sort_unstable();
    assert_eq!(decoded, expected);
}

/// Option A (c): Unsorted load on a tight pool refuses pre-allocation with
/// `CapacityExceeded` and unwinds all reservations to
/// `pool.reserved() == 0`.
#[test]
fn unsorted_load_refuses_tight_pool_cleanly() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
    );
    let definition = sorted_test_table_definition();
    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let warehouse = format!("file://{}", dir.path().display());
    let tight_pool = crate::resources::bounded_memory_pool(128 * 1024);
    let tight_params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/unsorted_tight"),
        warehouse_prefix: warehouse,
        definition,
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 1 << 20,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&tight_pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: CancellationToken::new(),
        effective_cpu: 4,
    };
    let keys: Vec<i64> = (0..1_024_i64).map(|i| (i * 17) % 100).collect();
    let payloads: Vec<String> = vec!["z".repeat(48); 1_024];
    let tight_batch = RecordBatch::try_new(
        user_schema,
        vec![
            Arc::new(arrow::array::Int64Array::from(keys)),
            Arc::new(arrow::array::StringArray::from(payloads)),
        ],
    )
    .expect("tight batch");
    let reserved_tight =
        ReservedBatch::try_new(tight_batch, &tight_pool, "test-tight").expect("fits input");
    let (tx_tight, rx_tight) = mpsc::channel(4);
    tx_tight.blocking_send(reserved_tight).expect("send tight");
    drop(tx_tight);

    let err = run_bulk_writer(rx_tight, tight_params)
        .expect_err("tight pool must refuse unsorted bulk load");
    assert!(
        matches!(err, BulkIngestError::CapacityExceeded { .. }),
        "expected CapacityExceeded, got {err:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool must return to 0 after CapacityExceeded"
    );
}

/// Mid-stream cancellation of `run_bulk_writer` releases all held
/// [`MemoryReservation`]s back to `pool.reserved() == 0`.
#[test]
fn writer_releases_memory_reservations_on_cancel_abort() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path())
            .expect("local object store"),
    );
    let pool = crate::resources::bounded_memory_pool(64 << 20);
    let definition = sorted_test_table_definition();
    let cancel = CancellationToken::new();
    let warehouse = format!("file://{}", dir.path().display());

    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/cancel_abort"),
        warehouse_prefix: warehouse,
        definition,
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 1 << 20,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: cancel.clone(),
        effective_cpu: 4,
    };

    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        user_schema,
        vec![
            Arc::new(arrow::array::Int64Array::from(vec![3, 1, 2])),
            Arc::new(arrow::array::StringArray::from(vec!["a", "b", "c"])),
        ],
    )
    .expect("build batch");
    let reserved = ReservedBatch::try_new(batch, &pool, "test-abort").expect("reserve");

    let (tx, rx) = mpsc::channel(4);
    tx.blocking_send(reserved).expect("send");
    cancel.cancel();
    drop(tx);

    let err = run_bulk_writer(rx, params).expect_err("cancelled writer must fail");
    assert!(matches!(err, BulkIngestError::ShuttingDown));
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after cancel/abort"
    );
}

/// Actual in-flight cancellation while the writer holds live reservations
/// settles all background workers before returning `ShuttingDown` and
/// releases all memory reservations back to zero.
#[test]
fn in_flight_cancellation_settles_sealer_and_releases_reservations() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn ObjectStore> = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(dir.path())
            .expect("local object store"),
    );
    let pool = crate::resources::bounded_memory_pool(128 << 20);
    let definition = sorted_test_table_definition();
    let cancel = CancellationToken::new();
    let warehouse = format!("file://{}", dir.path().display());

    let params = BulkWriterParams {
        tenant: DataTenantId::new_v7(),
        table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
        table_location: format!("{warehouse}/tables/in_flight_cancel"),
        warehouse_prefix: warehouse,
        definition,
        bulk_op_id: Uuid::now_v7(),
        attribution: Attribution::unresolved(),
        workload: None,
        request_id: RequestId::now_v7(),
        receipt_micros: 1_700_000_000_000_000,
        roll_target_bytes: 64 << 20,
        max_open_partitions: 8,
        objects: store,
        runtime: rt.handle().clone(),
        memory_pool: Arc::clone(&pool),
        uploaded_keys: Arc::new(Mutex::new(Vec::new())),
        cancel: cancel.clone(),
        effective_cpu: 4,
    };

    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let (tx, rx) = mpsc::channel(4);
    let pool_for_sender = Arc::clone(&pool);
    let cancel_for_sender = cancel.clone();
    let writer_handle = std::thread::spawn(move || run_bulk_writer(rx, params));

    let batch1 = RecordBatch::try_new(
        Arc::clone(&user_schema),
        vec![
            Arc::new(arrow::array::Int64Array::from(vec![1_i64; 512])),
            Arc::new(arrow::array::StringArray::from(vec![
                "in-flight".to_owned();
                512
            ])),
        ],
    )
    .expect("build batch 1");
    let reserved1 =
        ReservedBatch::try_new(batch1, &pool_for_sender, "test-in-flight-1").expect("reserve");
    tx.blocking_send(reserved1).expect("send batch 1");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while tx.capacity() < 4 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        pool.reserved() > 0,
        "in-flight writer must retain live memory charges before cancellation"
    );
    cancel_for_sender.cancel();
    drop(tx);

    let err = writer_handle
        .join()
        .expect("writer thread joins without panic")
        .expect_err("in-flight cancelled writer must fail");
    assert!(matches!(err, BulkIngestError::ShuttingDown));
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after in-flight cancellation settles"
    );
}

/// Pauses real streaming sealer and concurrent unsorted-part workers after
/// they accept work, and verifies success, cancellation, worker error, and
/// worker panic controls: live charges stay observable while paused,
/// descendant workers settle completely before uncommitted object cleanup
/// starts, and `pool.reserved()` returns to `0`.
#[test]
fn r3_bulk_workers_settle_before_cleanup() {
    use gated::WorkerAction;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let mut failures: Vec<String> = Vec::new();
    let definition = sorted_test_table_definition();
    let user_schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));

    // Part 1: StreamingSealer controls (success, cancellation, error, panic).
    for (name, action, expect_ok) in [
        ("sealer-success", WorkerAction::Succeed, true),
        ("sealer-cancel", WorkerAction::WaitForCancel, false),
        ("sealer-error", WorkerAction::Fail, false),
        ("sealer-panic", WorkerAction::Panic, false),
    ] {
        failures.extend(gated::sealer_control_failures(
            &rt,
            &definition,
            &user_schema,
            name,
            action,
            expect_ok,
        ));
    }

    // Part 2: Concurrent unsorted-part worker siblings (`SortWorkerGuard` +
    // `spawn_unsorted_part_worker`). Sibling 0 finishes an upload before
    // Sibling 2 cancels, fails, or panics while Sibling 1 is paused in
    // `complete()`. All active worker guards must settle before downstream
    // cleanup deletes Sibling 0's already-uploaded object.
    for (name, sibling_action, trigger_cancel) in [
        ("sort-sibling-cancel", WorkerAction::WaitForCancel, true),
        ("sort-sibling-error", WorkerAction::Fail, false),
        ("sort-sibling-panic", WorkerAction::Panic, false),
    ] {
        failures.extend(gated::sort_sibling_failures(
            &rt,
            &definition,
            &user_schema,
            name,
            sibling_action,
            trigger_cancel,
        ));
    }

    assert!(
        failures.is_empty(),
        "r3_bulk_workers_settle_before_cleanup failures:\n{}",
        failures.join("\n")
    );
}

/// Gated object-store fakes and scenario drivers for
/// [`r3_bulk_workers_settle_before_cleanup`].
mod gated {
    use std::fmt;
    use std::ops::Range;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures_util::StreamExt as _;
    use futures_util::stream::BoxStream;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
        ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
        path::Path as ObjPath,
    };
    use tokio::runtime::Runtime;
    use tokio::sync::watch;

    use super::*;

    /// Fault-injection behavior applied to one multipart upload ordinal in
    /// [`GatedStore`].
    #[derive(Clone, Copy)]
    pub(super) enum WorkerAction {
        /// Complete immediately without waiting on the test gate so a
        /// sibling actually lands a durable object before another fails.
        SucceedImmediately,
        /// Pause until the test gate opens, then complete normally.
        Succeed,
        /// Pause until cancellation is signalled, then return an upload error.
        WaitForCancel,
        /// Pause until the test gate opens, then return an upload error.
        Fail,
        /// Pause until the test gate opens, then panic inside the worker.
        Panic,
    }

    /// Shared synchronization and observation state for [`GatedStore`].
    struct GatedState {
        /// Underlying local object store backing real multipart uploads and
        /// downstream deletions.
        inner: Arc<dyn ObjectStore>,
        /// Ordinal substring to fault-injection action mapping.
        action_by_ordinal: Mutex<Vec<(String, WorkerAction)>>,
        /// Gate released by the test after workers enter `complete()`.
        gate: CancellationToken,
        /// Count of workers that have entered `MultipartUpload::complete()`.
        entered: watch::Sender<usize>,
        /// Count of workers whose multipart upload has finished `Ok`.
        completed: watch::Sender<usize>,
        /// Object keys whose multipart upload actually finished `Ok`.
        completed_keys: Mutex<Vec<String>>,
        /// Number of multipart upload guards currently open.
        active_uploads: AtomicUsize,
        /// Number of active uploads observed when `delete_stream` ran.
        cleanup_saw_active: AtomicUsize,
        /// Total `delete_stream` invocations observed by cleanup.
        cleanup_calls: AtomicUsize,
        /// Object keys observed by `delete_stream` during cleanup.
        deleted_keys: Mutex<Vec<String>>,
        /// Shared bulk-load cancellation token.
        cancel: CancellationToken,
    }

    /// Test [`ObjectStore`] wrapper that pauses multipart uploads, tracks
    /// live upload guards, and records downstream cleanup deletions.
    struct GatedStore {
        /// Shared observation and fault-injection state.
        state: Arc<GatedState>,
    }

    impl fmt::Debug for GatedStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("GatedStore").finish()
        }
    }

    impl fmt::Display for GatedStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("GatedStore")
        }
    }

    /// Guarded multipart upload handle that decrements
    /// [`GatedState::active_uploads`] on drop.
    struct GatedUpload {
        /// Inner local-store multipart upload.
        inner: Box<dyn MultipartUpload>,
        /// Shared store state.
        state: Arc<GatedState>,
        /// Relative object key for this upload.
        location: String,
        /// Fault-injection action assigned to this upload ordinal.
        action: WorkerAction,
        /// Whether `active_uploads` was incremented for this handle.
        counted_active: bool,
    }

    impl fmt::Debug for GatedUpload {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("GatedUpload").finish()
        }
    }

    impl Drop for GatedUpload {
        fn drop(&mut self) {
            if self.counted_active {
                self.state.active_uploads.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    #[async_trait]
    impl MultipartUpload for GatedUpload {
        fn put_part(&mut self, data: PutPayload) -> UploadPart {
            self.inner.put_part(data)
        }

        async fn complete(&mut self) -> object_store::Result<PutResult> {
            self.state.entered.send_modify(|count| *count += 1);
            match self.action {
                WorkerAction::SucceedImmediately => {
                    let res = self.inner.complete().await;
                    if res.is_ok() {
                        self.state
                            .completed_keys
                            .lock()
                            .expect("completed_keys lock")
                            .push(self.location.clone());
                        self.state.completed.send_modify(|count| *count += 1);
                    }
                    res
                }
                WorkerAction::Succeed => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.state.gate.cancelled(),
                    )
                    .await;
                    let res = self.inner.complete().await;
                    if res.is_ok() {
                        self.state
                            .completed_keys
                            .lock()
                            .expect("completed_keys lock")
                            .push(self.location.clone());
                        self.state.completed.send_modify(|count| *count += 1);
                    }
                    res
                }
                WorkerAction::WaitForCancel => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.state.cancel.cancelled(),
                    )
                    .await;
                    Err(object_store::Error::Generic {
                        store: "gated",
                        source: "cancelled during multipart complete".into(),
                    })
                }
                WorkerAction::Fail => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.state.gate.cancelled(),
                    )
                    .await;
                    Err(object_store::Error::Generic {
                        store: "gated",
                        source: "injected worker upload error".into(),
                    })
                }
                WorkerAction::Panic => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.state.gate.cancelled(),
                    )
                    .await;
                    panic!("injected worker panic during multipart complete");
                }
            }
        }

        async fn abort(&mut self) -> object_store::Result<()> {
            self.inner.abort().await
        }
    }

    #[async_trait]
    impl ObjectStore for GatedStore {
        async fn put_opts(
            &self,
            location: &ObjPath,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.state.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjPath,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            let inner = self.state.inner.put_multipart_opts(location, opts).await?;
            let loc = location.to_string();
            let action = {
                let rules = self.state.action_by_ordinal.lock().expect("action lock");
                rules
                    .iter()
                    .find(|(needle, _)| loc.contains(needle))
                    .map_or(WorkerAction::Succeed, |(_, act)| *act)
            };
            self.state.active_uploads.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(GatedUpload {
                inner,
                state: Arc::clone(&self.state),
                location: loc,
                action,
                counted_active: true,
            }))
        }

        async fn get_opts(
            &self,
            location: &ObjPath,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            self.state.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjPath>> {
            let active = self.state.active_uploads.load(Ordering::Acquire);
            if active > 0 {
                self.state
                    .cleanup_saw_active
                    .fetch_add(active, Ordering::AcqRel);
            }
            self.state.cleanup_calls.fetch_add(1, Ordering::AcqRel);
            let state = Arc::clone(&self.state);
            let tracked = locations
                .inspect(move |item| {
                    if let Ok(path) = item {
                        state
                            .deleted_keys
                            .lock()
                            .expect("deleted_keys lock")
                            .push(path.to_string());
                    }
                })
                .boxed();
            self.state.inner.delete_stream(tracked)
        }

        fn list(
            &self,
            prefix: Option<&ObjPath>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.state.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjPath>,
        ) -> object_store::Result<ListResult> {
            self.state.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjPath,
            to: &ObjPath,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.state.inner.copy_opts(from, to, options).await
        }

        async fn get_ranges(
            &self,
            location: &ObjPath,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            self.state.inner.get_ranges(location, ranges).await
        }
    }

    /// One gated bulk-load scenario: a temporary local store wrapped in
    /// [`GatedStore`], the pool it charges, its cancellation token, and
    /// the uploaded-key ledger cleanup consumes.
    struct GatedFixture {
        /// Temporary warehouse directory; deleted when the fixture drops.
        dir: tempfile::TempDir,
        /// Ungated local store used to observe durable objects directly.
        base_store: Arc<dyn ObjectStore>,
        /// [`GatedStore`] over `base_store` handed to the writer.
        gated_store: Arc<dyn ObjectStore>,
        /// Shared observation and fault-injection state.
        state: Arc<GatedState>,
        /// Pool every reservation in the scenario charges.
        pool: Arc<dyn MemoryPool>,
        /// Shared bulk-load cancellation token.
        cancel: CancellationToken,
        /// Object keys the writer recorded for uncommitted cleanup.
        uploaded_keys: Arc<Mutex<Vec<String>>>,
    }

    impl GatedFixture {
        /// Builds a fresh scenario whose multipart uploads take the action
        /// of the first ordinal substring their key contains.
        ///
        /// # Panics
        ///
        /// Panics when the temporary directory or local store cannot be
        /// created.
        fn new(actions: Vec<(String, WorkerAction)>) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let base_store: Arc<dyn ObjectStore> = Arc::new(
                object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                    .expect("local store"),
            );
            let pool = crate::resources::bounded_memory_pool(128 << 20);
            let cancel = CancellationToken::new();
            let state = Arc::new(GatedState {
                inner: Arc::clone(&base_store),
                action_by_ordinal: Mutex::new(actions),
                gate: CancellationToken::new(),
                entered: watch::channel(0).0,
                completed: watch::channel(0).0,
                completed_keys: Mutex::new(Vec::new()),
                active_uploads: AtomicUsize::new(0),
                cleanup_saw_active: AtomicUsize::new(0),
                cleanup_calls: AtomicUsize::new(0),
                deleted_keys: Mutex::new(Vec::new()),
                cancel: cancel.clone(),
            });
            let gated_store: Arc<dyn ObjectStore> = Arc::new(GatedStore {
                state: Arc::clone(&state),
            });
            Self {
                dir,
                base_store,
                gated_store,
                state,
                pool,
                cancel,
                uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// Bulk-writer parameters for table `name` that upload through the
        /// gated store, charge this fixture's pool, and record keys into
        /// its cleanup ledger.
        fn params(
            &self,
            rt: &Runtime,
            definition: &Arc<TableDefinition>,
            name: &str,
            roll_target_bytes: u64,
        ) -> BulkWriterParams {
            let warehouse = format!("file://{}", self.dir.path().display());
            BulkWriterParams {
                tenant: DataTenantId::new_v7(),
                table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
                table_location: format!("{warehouse}/tables/{name}"),
                warehouse_prefix: warehouse,
                definition: Arc::clone(definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::unresolved(),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_700_000_000_000_000,
                roll_target_bytes,
                max_open_partitions: 8,
                objects: Arc::clone(&self.gated_store),
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(&self.pool),
                uploaded_keys: Arc::clone(&self.uploaded_keys),
                cancel: self.cancel.clone(),
                effective_cpu: 4,
            }
        }

        /// Number of multipart upload guards currently open.
        fn active_uploads(&self) -> usize {
            self.state.active_uploads.load(Ordering::Acquire)
        }

        /// Drains the writer's uploaded-key ledger.
        ///
        /// # Panics
        ///
        /// Panics when the ledger mutex is poisoned.
        fn take_uploaded_keys(&self) -> Vec<String> {
            std::mem::take(&mut *self.uploaded_keys.lock().expect("keys"))
        }

        /// Runs the real downstream cleanup over `keys` and records a
        /// failure unless it ran at least once with no worker upload still
        /// active.
        fn cleanup(&self, rt: &Runtime, name: &str, keys: Vec<String>, failures: &mut Vec<String>) {
            rt.block_on(cleanup_uncommitted_objects(
                Arc::clone(&self.gated_store),
                keys,
            ));
            if self.state.cleanup_calls.load(Ordering::Acquire) == 0 {
                failures.push(format!("{name}: expected at least one cleanup call"));
            }
            let saw_active = self.state.cleanup_saw_active.load(Ordering::Acquire);
            if saw_active != 0 {
                failures.push(format!(
                    "{name}: cleanup observed {saw_active} still-active worker upload(s)"
                ));
            }
        }

        /// Records a failure unless every scenario charge returned to the
        /// pool.
        fn check_released(&self, name: &str, failures: &mut Vec<String>) {
            if self.pool.reserved() != 0 {
                failures.push(format!(
                    "{name}: pool.reserved() = {} after settlement/cleanup",
                    self.pool.reserved()
                ));
            }
        }
    }

    /// Waits up to five seconds for `counter` to reach `at_least`.
    fn wait_for(rt: &Runtime, counter: &watch::Sender<usize>, at_least: usize) {
        let mut rx = counter.subscribe();
        rt.block_on(async {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                rx.wait_for(|&count| count >= at_least),
            )
            .await;
        });
    }

    /// Drives one real streaming-sealer load whose single upload pauses in
    /// `complete()` under `action`, releases it, and returns every violated
    /// settlement invariant: live charges while paused, the expected
    /// writer outcome, no upload outliving the writer, cleanup only after
    /// settlement, and a fully released pool.
    ///
    /// # Panics
    ///
    /// Panics when fixture setup fails or the writer thread panics.
    pub(super) fn sealer_control_failures(
        rt: &Runtime,
        definition: &Arc<TableDefinition>,
        user_schema: &Arc<Schema>,
        name: &str,
        action: WorkerAction,
        expect_ok: bool,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let fixture = GatedFixture::new(vec![("/00000-".to_owned(), action)]);
        let params = fixture.params(rt, definition, name, 1 << 20);

        let batch = RecordBatch::try_new(
            Arc::clone(user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(vec![1_i64; 256])),
                Arc::new(arrow::array::StringArray::from(vec![
                    "worker-check"
                        .to_owned();
                    256
                ])),
            ],
        )
        .expect("build batch");
        let reserved =
            ReservedBatch::try_new(batch, &fixture.pool, "r3-worker-test").expect("reserve");
        let (tx, rx) = mpsc::channel(4);
        tx.blocking_send(reserved).expect("send batch");
        drop(tx);

        let writer_handle = std::thread::spawn(move || run_bulk_writer(rx, params));
        wait_for(rt, &fixture.state.entered, 1);

        if *fixture.state.entered.borrow() == 0 {
            failures.push(format!("{name}: worker never entered paused complete()"));
        }
        if fixture.pool.reserved() == 0 {
            failures.push(format!(
                "{name}: pool.reserved() was 0 while sealer worker was live"
            ));
        }
        if fixture.active_uploads() == 0 {
            failures.push(format!(
                "{name}: active_uploads was 0 while sealer worker was paused"
            ));
        }

        match action {
            WorkerAction::WaitForCancel => fixture.cancel.cancel(),
            WorkerAction::SucceedImmediately
            | WorkerAction::Succeed
            | WorkerAction::Fail
            | WorkerAction::Panic => {
                fixture.state.gate.cancel();
            }
        }

        let writer_result = writer_handle.join().expect("writer thread joins cleanly");
        if expect_ok && writer_result.is_err() {
            failures.push(format!("{name}: expected Ok, got {writer_result:?}"));
        } else if !expect_ok && writer_result.is_ok() {
            failures.push(format!("{name}: expected Err, got Ok"));
        }

        if fixture.active_uploads() != 0 {
            failures.push(format!(
                "{name}: active_uploads = {} after run_bulk_writer returned",
                fixture.active_uploads()
            ));
        }
        if !expect_ok {
            let keys = fixture.take_uploaded_keys();
            if keys.is_empty() {
                failures.push(format!(
                    "{name}: expected non-empty uploaded_keys for cleanup"
                ));
            }
            fixture.cleanup(rt, name, keys, &mut failures);
        }
        fixture.check_released(name, &mut failures);
        failures
    }

    /// Stamps `keys` into a conformed, correlation-stamped batch carrying
    /// the registered field ids of `params.definition`.
    ///
    /// # Panics
    ///
    /// Panics when conforming or stamping the fixture batch fails.
    fn stamped_batch(
        params: &BulkWriterParams,
        user_schema: &Arc<Schema>,
        keys: &[i64],
    ) -> RecordBatch {
        let definition = &params.definition;
        let user_batch = RecordBatch::try_new(
            Arc::clone(user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                Arc::new(arrow::array::StringArray::from(vec![
                    "part-payload"
                        .to_owned();
                    keys.len()
                ])),
            ],
        )
        .expect("user batch");
        let conform =
            ConformPlan::build(user_batch.schema().as_ref(), &definition.schema).expect("conform");
        let conformed = conform.apply(&user_batch).expect("apply");
        let decode_ctx = DecodeContext {
            attribution: StampedAttribution::Frame(Attribution::unresolved()),
            workload: None,
            card_scope: None,
            dimensions: None,
            expected_schema_fingerprint: None,
            request_id: &params.request_id,
            receipt_micros: params.receipt_micros,
            definition: None,
            registered_schema: Some(&definition.schema),
            conform: None,
        };
        let stamped = stamp_correlation_columns(&conformed, &decode_ctx).expect("stamp");
        crate::tables::stamp_registered_field_ids(&stamped, &definition.schema).expect("field ids")
    }

    /// Spawns three real unsorted-part workers (ordinals `0..3`) under one
    /// [`SortWorkerGuard`], each sorting one reserved chunk into the same
    /// partition.
    ///
    /// # Panics
    ///
    /// Panics when the sort spec, partition, reservation, or worker spawn
    /// fails.
    fn spawn_sort_siblings(
        fixture: &GatedFixture,
        rt: &Runtime,
        params: &Arc<BulkWriterParams>,
        user_schema: &Arc<Schema>,
    ) -> SortWorkerGuard {
        let definition = &params.definition;
        let stamped_schema = Arc::new(
            iceberg::arrow::schema_to_arrow_schema(&definition.schema).expect("stamped schema"),
        );
        let spec = SortKeySpec::try_new(
            &params.table_fqn,
            &stamped_schema,
            definition.layout.sort_keys(),
        )
        .expect("sort spec");
        let sample = stamped_batch(params, user_schema, &[1]);
        let partition = definition
            .partition_scheme
            .rows(&sample)
            .expect("partition rows")
            .partition(0)
            .expect("partition 0");

        let mut guard = SortWorkerGuard::with_runtime(fixture.cancel.clone(), rt.handle());
        for ord in 0..3_u32 {
            let unsorted_keys: Vec<i64> = (0..128_i64)
                .map(|i| (i * 19 + i64::from(ord)) % 50)
                .collect();
            let chunk = ReservedBatch::try_new(
                stamped_batch(params, user_schema, &unsorted_keys),
                &fixture.pool,
                "r3-sort-chunk",
            )
            .expect("reserve chunk");
            let handle = spawn_unsorted_part_worker(UnsortedPartWorkerArgs {
                params: Arc::clone(params),
                partition: partition.clone(),
                ordinal_counter: Arc::new(AtomicU32::new(ord)),
                schema: Arc::clone(&stamped_schema),
                spec: spec.clone_for_worker().expect("clone spec"),
                chunks: vec![chunk],
                roll_target_bytes: 16 << 20,
                worker_cancel: guard.cancel_flag(),
            })
            .expect("spawn sort worker");
            guard.push(handle);
        }
        guard
    }

    /// Checks the paused sibling state: Sibling 0 landed a durable object,
    /// all three workers are inside `complete()`, and charges are live.
    /// Returns Sibling 0's object key when one was recorded.
    ///
    /// # Panics
    ///
    /// Panics when the completed-key mutex is poisoned.
    fn paused_sibling_failures(
        fixture: &GatedFixture,
        rt: &Runtime,
        name: &str,
        failures: &mut Vec<String>,
    ) -> Option<String> {
        if *fixture.state.completed.borrow() < 1 {
            failures.push(format!(
                "{name}: expected Sibling 0 to finish upload before sibling failure"
            ));
        }
        if *fixture.state.entered.borrow() < 3 {
            failures.push(format!(
                "{name}: expected 3 sort workers in complete(), saw {}",
                *fixture.state.entered.borrow()
            ));
        }
        let finished_key = fixture
            .state
            .completed_keys
            .lock()
            .expect("completed_keys lock")
            .first()
            .cloned();
        if let Some(ref key) = finished_key {
            let head_ok = rt
                .block_on(fixture.base_store.head(&ObjPath::from(key.as_str())))
                .is_ok();
            if !head_ok {
                failures.push(format!(
                    "{name}: completed sibling key {key} did not exist in object store before cleanup"
                ));
            }
        } else {
            failures.push(format!("{name}: no completed sibling key recorded"));
        }
        if fixture.pool.reserved() == 0 {
            failures.push(format!(
                "{name}: pool.reserved() == 0 while sort workers paused"
            ));
        }
        finished_key
    }

    /// Records a failure unless cleanup both observed and actually deleted
    /// Sibling 0's already-uploaded object `key`.
    ///
    /// # Panics
    ///
    /// Panics when the deleted-key mutex is poisoned.
    fn cleaned_key_failures(
        fixture: &GatedFixture,
        rt: &Runtime,
        name: &str,
        key: &str,
        failures: &mut Vec<String>,
    ) {
        let saw_finished_key = fixture
            .state
            .deleted_keys
            .lock()
            .expect("deleted_keys lock")
            .iter()
            .any(|deleted| deleted == key);
        if !saw_finished_key {
            failures.push(format!(
                "{name}: downstream cleanup hook did not observe completed sibling key {key}"
            ));
        }
        let post_cleanup_head = rt.block_on(fixture.base_store.head(&ObjPath::from(key)));
        if !matches!(post_cleanup_head, Err(object_store::Error::NotFound { .. })) {
            failures.push(format!(
                "{name}: completed sibling key {key} still present after cleanup: {post_cleanup_head:?}"
            ));
        }
    }

    /// Drives three concurrent unsorted-part workers where Sibling 0
    /// finishes an upload, Sibling 1 pauses in `complete()`, and Sibling 2
    /// takes `sibling_action`; then triggers failure (via cancellation when
    /// `trigger_cancel`) and returns every violated settlement invariant:
    /// prompt guard settlement, no upload outliving the guard, cleanup only
    /// after settlement that deletes Sibling 0's object, and a fully
    /// released pool.
    ///
    /// # Panics
    ///
    /// Panics when fixture setup or worker spawning fails.
    pub(super) fn sort_sibling_failures(
        rt: &Runtime,
        definition: &Arc<TableDefinition>,
        user_schema: &Arc<Schema>,
        name: &str,
        sibling_action: WorkerAction,
        trigger_cancel: bool,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let fixture = GatedFixture::new(vec![
            ("/00000-".to_owned(), WorkerAction::SucceedImmediately),
            ("/00001-".to_owned(), WorkerAction::WaitForCancel),
            ("/00002-".to_owned(), sibling_action),
        ]);
        let params = Arc::new(fixture.params(rt, definition, name, 16 << 20));
        let mut guard = spawn_sort_siblings(&fixture, rt, &params, user_schema);

        wait_for(rt, &fixture.state.completed, 1);
        wait_for(rt, &fixture.state.entered, 3);
        let finished_key = paused_sibling_failures(&fixture, rt, name, &mut failures);

        if trigger_cancel {
            fixture.cancel.cancel();
        } else {
            fixture.state.gate.cancel();
        }

        let start = std::time::Instant::now();
        let mut join_err = None;
        while guard.len() > 0 {
            if let Err(err) = guard.join_oldest() {
                join_err = Some(err);
                break;
            }
        }
        drop(guard);
        let elapsed = start.elapsed();
        if join_err.is_none() {
            failures.push(format!("{name}: expected sort worker cancel/error/panic"));
        }
        if elapsed >= Duration::from_millis(1500) {
            failures.push(format!(
                "{name}: sibling failure took {elapsed:?} to settle Sibling 1"
            ));
        }
        if fixture.active_uploads() != 0 {
            failures.push(format!(
                "{name}: active_uploads = {} after guard settled",
                fixture.active_uploads()
            ));
        }
        let keys = fixture.take_uploaded_keys();
        fixture.cleanup(rt, name, keys, &mut failures);
        if let Some(key) = finished_key {
            cleaned_key_failures(&fixture, rt, name, &key, &mut failures);
        }
        fixture.check_released(name, &mut failures);
        failures
    }
}
