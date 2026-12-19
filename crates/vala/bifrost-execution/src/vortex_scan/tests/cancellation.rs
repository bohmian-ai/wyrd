/// Verifies zero-copy `as_ptr()` identity on both payload bytes and `Buffer<u32>`
/// offsets when wrapping a resident cached `FlatDict` as a Vortex `VarBinArray`.
///
/// # Panics
///
/// Panics if the expected `FlatDict` is not resident or pointer identity fails.
fn r3_assert_flat_dict_zero_copy(file_cache: &ImmutableFileCache, path: &Path, nullable: bool) {
    use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
    use vortex::array::arrays::{Primitive, VarBin};
    use vortex::array::dtype::{DType, Nullability};

    let cached_entry = file_cache
        .get_flat_dict(&FlatDictKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            col_id: 501,
            dict_slice_id: 0,
        })
        .expect("col 501 slice 0 FlatDict must be resident");
    let expected_bytes_ptr = cached_entry.value().bytes.as_ptr();
    let expected_offsets_ptr = cached_entry.value().offsets.as_ptr();
    let dtype = DType::Utf8(if nullable {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    });
    let vx_arr =
        varbin_array_from_retained_flat_dict(RetainedFlatDict::Cached(cached_entry), dtype);
    let vb = vx_arr.as_opt::<VarBin>().expect("VarBinArray");
    assert_eq!(
        vb.bytes().as_ptr(),
        expected_bytes_ptr,
        "nullable={nullable}: VarBin payload must share FlatDict::bytes zero-copy"
    );
    let offsets_prim = vb
        .offsets()
        .as_opt::<Primitive>()
        .expect("Primitive offsets");
    assert_eq!(
        offsets_prim.as_slice::<u32>().as_ptr(),
        expected_offsets_ptr,
        "nullable={nullable}: VarBin offsets must share FlatDict::offsets Buffer<u32> zero-copy"
    );
}

/// Asserts warm-read hot-path counters (`0` builds, `0` legacy fallbacks, `0`
/// prefix scans, `> 0` hits, and `0` cache byte delta) for one `nullable` case.
///
/// # Panics
///
/// Panics if any warm-read hot-path invariant fails.
fn r3_assert_warm_read_invariants(
    after_cold: crate::storage::file_cache::DictHotPathStatsSnapshot,
    after_warm: crate::storage::file_cache::DictHotPathStatsSnapshot,
    bytes_before_warm: usize,
    bytes_after_warm: usize,
    nullable: bool,
) {
    assert_eq!(
        after_warm.flat_dict_builds - after_cold.flat_dict_builds,
        0,
        "nullable={nullable}: warm read must execute 0 FlatDict builds"
    );
    assert_eq!(
        after_warm.legacy_dict_fallbacks - after_cold.legacy_dict_fallbacks,
        0,
        "nullable={nullable}: warm read must execute 0 legacy fallbacks"
    );
    assert_eq!(
        after_warm.prefix_scans - after_cold.prefix_scans,
        0,
        "nullable={nullable}: warm read must execute 0 prefix scans"
    );
    assert!(
        after_warm.flat_dict_hits > after_cold.flat_dict_hits,
        "nullable={nullable}: warm read must hit flat_dicts"
    );
    assert_eq!(
        bytes_after_warm, bytes_before_warm,
        "nullable={nullable}: warm read must have 0 cache byte delta"
    );
}

/// Runs cold and warm front-coded dictionary queries for one `nullable` mode
/// and asserts hot-path invariants plus zero-copy `VarBin` sharing.
///
/// # Panics
///
/// Panics if fixture setup, query execution, hot-path counter invariants, or
/// zero-copy pointer checks fail.
async fn r3_verify_warm_read_case(nullable: bool) {
    let (schema, file_bytes) = build_front_coded_test_file(nullable).await;
    let file_len = file_bytes.len();
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let path = Path::from(if nullable {
        "tenant/r3_matrix_nullable.vortex"
    } else {
        "tenant/r3_matrix_non_nullable.vortex"
    });
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.into())
        .await
        .expect("put file");

    let sql = "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
               WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
        .to_owned();

    // Cold read: builds FlatDicts with prefix scans, zero legacy fallbacks.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let before_cold = file_cache.dict_hot_path_stats();
    let q1 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_len,
        sql.clone(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(extract_front_coded_group_rows(&q1).len(), 2);
    let after_cold = file_cache.dict_hot_path_stats();
    assert!(
        after_cold.flat_dict_builds > before_cold.flat_dict_builds,
        "nullable={nullable}: cold query must build FlatDicts"
    );
    assert!(
        after_cold.prefix_scans > before_cold.prefix_scans,
        "nullable={nullable}: cold query must run 1 prefix scan per cold front-coded dict"
    );
    assert_eq!(
        after_cold.legacy_dict_fallbacks - before_cold.legacy_dict_fallbacks,
        0,
        "nullable={nullable}: all-valid front-coded dicts must not fall back"
    );

    // Warm read: clear RangeCache, keep ImmutableFileCache warm.
    let (bytes_before_warm, _) = file_cache.flat_dicts_accounted_bytes();
    assert!(bytes_before_warm > 0);
    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear();
    let q2 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_len,
        sql,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(extract_front_coded_group_rows(&q2).len(), 2);
    let after_warm = file_cache.dict_hot_path_stats();
    let (bytes_after_warm, _) = file_cache.flat_dicts_accounted_bytes();
    r3_assert_warm_read_invariants(
        after_cold,
        after_warm,
        bytes_before_warm,
        bytes_after_warm,
        nullable,
    );
    r3_assert_flat_dict_zero_copy(file_cache, &path, nullable);
}

/// Verifies Case (e): Layer-1 unwrapped-segment cache refusal (`cap = 0`) with
/// a bound query `MemoryPool` still preserves `SegmentIdentity` via
/// `SegmentExternalOwner::tag_buffer` so `flat_dicts` caches and hits on warm
/// repeats.
///
/// # Panics
///
/// Panics if fixture setup, Layer-1 refusal, or warm-hit invariants fail.
async fn r3_verify_layer1_refusal_case() {
    let (schema, file_bytes) = build_front_coded_test_file(false).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let path = Path::from("tenant/r3_layer1_refusal_preserves_identity.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.clone().into())
        .await
        .expect("put file");

    file_cache.set_unwrapped_segments_cap_for_test(Some(0));
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let sql = "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
               WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
        .to_owned();
    let l1_before = file_cache.stats()[0];
    let dict_before = file_cache.dict_hot_path_stats();
    let q1 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_bytes.len(),
        sql.clone(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(extract_front_coded_group_rows(&q1).len(), 2);
    let l1_after = file_cache.stats()[0];
    let dict_after_q1 = file_cache.dict_hot_path_stats();
    let (flat_bytes_after_q1, _) = file_cache.flat_dicts_accounted_bytes();
    assert!(
        l1_after.refusals > l1_before.refusals,
        "Layer-1 unwrapped_segments cap=0 must trigger refusals ({l1_after:?})"
    );
    assert!(
        dict_after_q1.flat_dict_builds > dict_before.flat_dict_builds && flat_bytes_after_q1 > 0,
        "Layer-1 refusal must preserve SegmentIdentity into flat_dicts ({dict_after_q1:?})"
    );
    assert_eq!(
        dict_after_q1.legacy_dict_fallbacks - dict_before.legacy_dict_fallbacks,
        0,
        "Layer-1 refusal must not silently bypass FlatDict caching"
    );

    let q2 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_bytes.len(),
        sql,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    file_cache.set_unwrapped_segments_cap_for_test(None);
    assert_eq!(extract_front_coded_group_rows(&q2).len(), 2);
    let dict_after_q2 = file_cache.dict_hot_path_stats();
    let (flat_bytes_after_q2, _) = file_cache.flat_dicts_accounted_bytes();
    assert_eq!(
        dict_after_q2.flat_dict_builds,
        dict_after_q1.flat_dict_builds
    );
    assert_eq!(dict_after_q2.prefix_scans, dict_after_q1.prefix_scans);
    assert_eq!(
        dict_after_q2.legacy_dict_fallbacks,
        dict_after_q1.legacy_dict_fallbacks
    );
    assert!(dict_after_q2.flat_dict_hits > dict_after_q1.flat_dict_hits);
    assert_eq!(flat_bytes_after_q2, flat_bytes_after_q1);
}

/// Deterministic hot-path invariant and Layer-1 refusal regression matrix
/// for `FrontCodedDictCache` + `ImmutableFileCache`:
/// - Parameterized over (a) non-nullable `Utf8` and (b) nullable `Utf8`
///   all-valid: warm reads assert `flat_dict_builds == 0`,
///   `legacy_dict_fallbacks == 0`, `prefix_scans == 0`, `flat_dict_hits > 0`,
///   and warm `flat_dicts` byte delta `== 0`, plus zero-copy `as_ptr()`
///   identity on Vortex `VarBinArray` payload bytes and `Buffer<u32>` offsets.
/// - Case (e): Layer-1 unwrapped-segment cache refusal (`cap = 0`) with a
///   bound query `MemoryPool` preserves `SegmentIdentity` via
///   `SegmentExternalOwner::tag_buffer`, so `FrontCodedDictCache` still
///   admits into `flat_dicts` with `legacy_dict_fallbacks == 0` and hits on
///   the warm repeat query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_warm_read_invariants_and_layer1_refusal_matrix() {
    for nullable in [false, true] {
        r3_verify_warm_read_case(nullable).await;
    }
    r3_verify_layer1_refusal_case().await;
}

/// Verifies `bind_source_attempt_context` does not clobber an already-bound
/// `CancellationToken` when a caller passes `cancel = None`.
#[test]
fn bind_source_attempt_context_none_preserves_existing_cancellation() {
    use vortex::session::SessionExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Utf8, false)]));
    let file_source = vortex_source_with_options(
        &HotObjects::Warehouse(warehouse),
        *FIXTURE_TENANT,
        &schema,
        true,
        None,
    );
    let source = (file_source.as_ref() as &dyn std::any::Any)
        .downcast_ref::<VortexSource>()
        .expect("VortexSource");
    let cancel = tokio_util::sync::CancellationToken::new();
    bind_source_attempt_context(source, Some(cancel.clone()), None);
    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        RecordingMemoryPool::new(1024 * 1024);
    bind_source_attempt_context(source, None, Some(pool));
    let attempt = source
        .vortex_session()
        .get_opt::<VortexAttemptSession>()
        .expect("VortexAttemptSession");
    assert!(!attempt.0.cancellation_token().is_cancelled());
    cancel.cancel();
    assert!(
        attempt.0.cancellation_token().is_cancelled(),
        "cancel = None must preserve the previously bound CancellationToken"
    );
}
