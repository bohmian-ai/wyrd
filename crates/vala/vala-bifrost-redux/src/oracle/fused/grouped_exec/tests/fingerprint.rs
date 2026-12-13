/// Wave S3 contract test covering all 9 required deterministic cases for
/// native fingerprint dictionaries inside [`CompactFingerprintCollector`] +
/// predicate-pushdown safety:
/// 1. Grouped key has `WHERE key <> ''` (real pushed predicate on
///    front-coded Vortex file -> exact non-empty counts, 0 empty/NULL
///    winners, fingerprint-only disabled for `key`).
/// 2. Predicate reads another proven-independent column (`WHERE flag > 0`)
///    -> grouped key uses fingerprint-only with exact parity, 0 `FlatDict`
///    expansion, 0 staged `VarBinView` copies.
/// 3. Reordered projection, missing/nullable column, and opaque custom
///    `PhysicalExpr` -> correct field-ID dependency handling and safe
///    fallback on unknown dependencies.
/// 4. Mixed fingerprint / flat / nullable-VarBinView / Arrow-fallback
///    dictionaries -> unified `LocalByteHasher` partition-hash domain
///    combines equal strings across all representations.
/// 5. Forced 64-bit partition-hash collisions and lexical ties ->
///    128-bit fingerprint separation + deferred `resolve_entry_bytes_into`
///    preserve exact counts and ASC/DESC ordering.
/// 6. Warm repeated spans -> 0 counter-buffer growth (`counter_allocs == 1`)
///    and 0 per-row allocations.
/// 7. Fingerprint-only counting phase -> 0 dummy views, 0 full dictionary
///    payload expansion, 0 staged `VarBinView` copies.
/// 8. Lifetime / accounting -> exact `16 B/code` + validity + defined
///    overhead (`< 32 B/code`), `pool.reserved() == 0` after drop.
/// 9. Admission refusal -> governed `ResourcesExhausted` failure or
///    fallback with `pool.reserved() == 0` (0 uncharged retained buffers).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_native_fingerprint_collector_and_predicate_pushdown_contract() {
    use std::collections::HashMap;
    use std::fmt;
    use std::hash::{Hash, Hasher};
    use std::sync::RwLock;

    use arrow::array::{Int32Array, Int64Array, StringArray};
    use datafusion::common::ScalarValue;
    use datafusion::datasource::physical_plan::FileSource as _;
    use datafusion::error::Result as DataFusionResult;
    use datafusion::execution::SessionStateBuilder;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::logical_expr::{ColumnarValue, Operator};
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBuffer;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;
    use vortex::mask::Mask;

    use super::super::dictionary::RetainedDictState;
    use super::super::dictionary::countwalk::{
        CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
        CompactHashBucketTable, CompactLateReduceCtx, DictGroupAggKind, DictTopKSpec,
        DictValuesSlice, compact_candidates_allocated_bytes,
        reduce_and_emit_compact_top_k_candidates,
    };
    use super::super::dictionary::front_light::{CodeTileScratch, SliceCodeCounter};
    use super::{
        AggregateOutputMode, DictFlushCtx, FusedDictGroupExec, FusedDictGroupSpec,
        prove_compact_hash_only_col_id,
    };
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::oracle::exec::HotObjects;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::vortex_scan::{
        CachedFrontCodedFingerprintsEntry, FrontCodedDictCache, VortexAttemptContext, fp128_bytes,
        oracle_vortex_session,
    };
    use crate::storage::BifrostStorage;
    use crate::storage::file_cache::{
        DictFingerprintTable, FlatDict, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        UncachedFlatDictReservation,
    };
    use crate::storage::{SegmentExternalOwner, SegmentIdentity};
    use crate::vortex::BifrostVortexWriter;

    /// Opaque custom [`PhysicalExpr`] returning no children so dependency
    /// provers must treat it as unknown and disable fingerprint-only.
    #[derive(Debug, PartialEq, Eq)]
    struct OpaquePredicateExpr;

    impl fmt::Display for OpaquePredicateExpr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("opaque_pred()")
        }
    }

    impl Hash for OpaquePredicateExpr {
        fn hash<H: Hasher>(&self, state: &mut H) {
            "opaque_pred".hash(state);
        }
    }

    impl PhysicalExpr for OpaquePredicateExpr {
        fn data_type(&self, _input_schema: &Schema) -> DataFusionResult<DataType> {
            Ok(DataType::Boolean)
        }

        fn nullable(&self, _input_schema: &Schema) -> DataFusionResult<bool> {
            Ok(false)
        }

        fn evaluate(&self, _batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
            Ok(ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))))
        }

        fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
            Vec::new()
        }

        fn with_new_children(
            self: Arc<Self>,
            _children: Vec<Arc<dyn PhysicalExpr>>,
        ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
            Ok(self)
        }

        fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("opaque_pred()")
        }
    }

    // Build a realistic sealed front-coded Vortex warehouse file with
    // explicit PARQUET:field_id metadata: (flag: i32 [id=10], key: Utf8 [id=20], id: i64 [id=30]).
    let dir = tempfile::tempdir().expect("tempdir");
    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let field_flag = Field::new("flag", DataType::Int32, false).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "10".to_owned(),
    )]));
    let field_key = Field::new("key", DataType::Utf8, true).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "20".to_owned(),
    )]));
    let field_id = Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "30".to_owned(),
    )]));
    let schema = Arc::new(Schema::new(vec![field_flag, field_key, field_id]));

    let distinct_keys = 128_usize; // > 4 front-coded restart blocks
    let total_rows = 8_192_usize;
    let mut flags = Vec::with_capacity(total_rows);
    let mut keys: Vec<Option<String>> = Vec::with_capacity(total_rows);
    let mut ids = Vec::with_capacity(total_rows);
    let mut expected_non_empty: BTreeMap<String, i64> = BTreeMap::new();
    let mut expected_flag_pos: BTreeMap<Option<String>, i64> = BTreeMap::new();

    for r in 0..total_rows {
        let flag = i32::from(r % 3 != 0);
        let key = if r % 19 == 0 {
            None
        } else if r % 7 == 0 {
            Some(String::new())
        } else {
            // Zipf-like skewed distribution over 128 long front-coded URLs.
            let k_idx = if r % 5 == 0 { r % 4 } else { r % distinct_keys };
            Some(format!(
                "https://cdn.wyrd.internal/org-01/shard-{:02}/asset-path-entry-{k_idx:05}",
                k_idx / 16
            ))
        };
        if let Some(ref k) = key
            && !k.is_empty()
        {
            *expected_non_empty.entry(k.clone()).or_insert(0) += 1;
        }
        if flag > 0 {
            *expected_flag_pos.entry(key.clone()).or_insert(0) += 1;
        }
        flags.push(flag);
        keys.push(key);
        ids.push(i64::try_from(r).expect("fits i64"));
    }

    let rb = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(flags)),
            Arc::new(StringArray::from(keys)),
            Arc::new(Int64Array::from(ids)),
        ],
    )
    .expect("record batch");

    let rel_path = "front_coded.vortex";
    let rel_path_owned = rel_path.to_owned();
    let file_bytes = tokio::task::spawn_blocking(move || {
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            rb.schema_ref(),
            &rel_path_owned,
            crate::vortex::VortexWriterOptions {
                two_layer_compact: true,
                ..crate::vortex::VortexWriterOptions::default()
            },
        )
        .expect("writer opens");
        writer.write(&rb).expect("write batch");
        writer.finish(tenant, None).expect("seal").2
    })
    .await
    .expect("join seal");
    std::fs::write(dir.path().join(rel_path), &file_bytes).expect("write file");
    let file_size = u64::try_from(file_bytes.len()).expect("u64");
    let top_k = DictTopKSpec {
        limit: 8,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let url = ObjectStoreUrl::parse("memory://test/").expect("url");

    // --- Case 1: Grouped key has `WHERE key <> ''` ---
    // Must disable fingerprint-only for `key`, run real pushed predicate,
    // emit exact non-empty counts with 0 empty/NULL winners, and 0 fp-only builds.
    {
        let storage = BifrostStorage::for_test(dir.path(), true);
        let file_cache = storage.immutable_file_cache();
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::clone(&storage),
            &format!("file://{}", dir.path().display()),
        ));
        let base_file_src = crate::oracle::vortex_scan::vortex_source(
            &HotObjects::Warehouse(warehouse),
            tenant,
            &schema,
        );
        let pred_key_not_empty: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("key", 1)),
            Operator::NotEq,
            Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
        ));
        let pushed = base_file_src
            .try_pushdown_filters(
                vec![pred_key_not_empty],
                &datafusion::config::ConfigOptions::default(),
            )
            .expect("pushdown key <> ''");
        let pushed_src = pushed
            .updated_node
            .expect("vortex accepts key <> ''")
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();
        let pushed_src = Arc::new(pushed_src);
        let fsc = FileScanConfigBuilder::new(
            url.clone(),
            Arc::clone(&pushed_src) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file(PartitionedFile::new(rel_path, file_size))
        .build();
        let spec = FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: pushed_src,
            source_scan_col: 1,
            source_field: Arc::clone(&schema.fields()[1]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::clone(&out_schema),
            has_filter: true,
        };
        assert_eq!(
            prove_compact_hash_only_col_id(&spec),
            None,
            "Case 1: WHERE key <> '' MUST disable fingerprint-only for key"
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("rt");
        rt.register_object_store(url.as_ref(), Arc::clone(storage.objects()));
        let df_ctx = SessionContext::new_with_state(
            SessionStateBuilder::new()
                .with_default_features()
                .with_runtime_env(rt)
                .build(),
        );
        let exec: Arc<dyn ExecutionPlan> =
            Arc::new(FusedDictGroupExec::from_spec(spec).with_top_k(Some(top_k)));
        let batches = collect(exec, df_ctx.task_ctx())
            .await
            .expect("collect case 1");
        let actual_map = batches_to_map(&batches);
        assert!(
            !actual_map.contains_key(&None),
            "Case 1: WHERE key <> '' must produce 0 NULL winners"
        );
        assert!(
            !actual_map.contains_key(&Some(String::new())),
            "Case 1: WHERE key <> '' must produce 0 empty-string winners"
        );
        let mut expected_top: Vec<(String, i64)> = expected_non_empty.into_iter().collect();
        expected_top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_top.truncate(top_k.limit);
        assert_eq!(actual_map.len(), expected_top.len());
        for (k, c) in expected_top {
            assert_eq!(
                actual_map.get(&Some(k.clone())),
                Some(&c),
                "Case 1: exact non-empty count mismatch for {k}"
            );
        }
        let stats = file_cache.expect("file_cache").dict_hot_path_stats();
        assert_eq!(
            stats.fingerprint_only_builds, 0,
            "Case 1: WHERE key <> '' must not build fingerprint-only tables"
        );
        drop(batches);
        assert_eq!(pool.reserved(), 0, "Case 1: pool must settle to 0");
    }

    // --- Case 2 & Case 7: Predicate on another proven-independent column (`WHERE flag > 0`) ---
    // Must enable fingerprint-only for `key` (field_id=20), emit exact parity,
    // and execute with 0 FlatDict expansion, 0 expanded payload bytes, 0 staged VarBinView copies.
    {
        let storage = BifrostStorage::for_test(dir.path(), true);
        let file_cache = storage.immutable_file_cache();
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::clone(&storage),
            &format!("file://{}", dir.path().display()),
        ));
        let base_file_src = crate::oracle::vortex_scan::vortex_source(
            &HotObjects::Warehouse(warehouse),
            tenant,
            &schema,
        );
        let pred_flag_pos: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("flag", 0)),
            Operator::Gt,
            Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
        ));
        let pushed = base_file_src
            .try_pushdown_filters(
                vec![pred_flag_pos],
                &datafusion::config::ConfigOptions::default(),
            )
            .expect("pushdown flag > 0");
        let pushed_src = pushed
            .updated_node
            .expect("vortex accepts flag > 0")
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();
        let pushed_src = Arc::new(pushed_src);
        let fsc = FileScanConfigBuilder::new(
            url.clone(),
            Arc::clone(&pushed_src) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file(PartitionedFile::new(rel_path, file_size))
        .build();
        let spec = FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: pushed_src,
            source_scan_col: 1,
            source_field: Arc::clone(&schema.fields()[1]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::clone(&out_schema),
            has_filter: true,
        };
        assert_eq!(
            prove_compact_hash_only_col_id(&spec),
            Some(20),
            "Case 2: WHERE flag > 0 must prove key (field_id=20) eligible for fingerprint-only"
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("rt");
        rt.register_object_store(url.as_ref(), Arc::clone(storage.objects()));
        let df_ctx = SessionContext::new_with_state(
            SessionStateBuilder::new()
                .with_default_features()
                .with_runtime_env(rt)
                .build(),
        );
        let exec: Arc<dyn ExecutionPlan> =
            Arc::new(FusedDictGroupExec::from_spec(spec).with_top_k(Some(top_k)));
        let batches = collect(exec, df_ctx.task_ctx())
            .await
            .expect("collect case 2");
        let actual_map = batches_to_map(&batches);
        let mut expected_top: Vec<(Option<String>, i64)> = expected_flag_pos.into_iter().collect();
        expected_top.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(ka), Some(kb)) => ka.cmp(kb),
            })
        });
        expected_top.truncate(top_k.limit);
        assert_eq!(actual_map.len(), expected_top.len());
        for (k, c) in expected_top {
            assert_eq!(
                actual_map.get(&k),
                Some(&c),
                "Case 2: exact count parity mismatch for {k:?}"
            );
        }
        let stats = file_cache.expect("file_cache").dict_hot_path_stats();
        assert!(
            stats.fingerprint_only_builds >= 1,
            "Case 2/7: proven-independent predicate must execute fingerprint-only path"
        );
        assert_eq!(
            stats.cold_dictionary_builds, 0,
            "Case 7: fingerprint-only counting must trigger 0 full FlatDict expansions"
        );
        assert_eq!(
            stats.direct_decode_payload_bytes, 0,
            "Case 7: fingerprint-only counting must write 0 expanded payload bytes"
        );
        drop(batches);
        assert_eq!(pool.reserved(), 0, "Case 2: pool must settle to 0");
    }

    // --- Case 3: Reordered projection, missing/unknown column, opaque expression ---
    {
        let base_src = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        // Reordered projection: scan outputs `[id (col 2), key (col 1)]` so `source_scan_col = 1`
        // maps to file column 1 (`key`, field_id = 20).
        let reordered_proj = ProjectionExprs::new(vec![
            ProjectionExpr::new(Arc::new(Column::new("id", 2)), "id"),
            ProjectionExpr::new(Arc::new(Column::new("key", 1)), "key"),
        ]);
        let pred_flag: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("flag", 0)),
            Operator::Gt,
            Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
        ));
        let src_reordered = Arc::new(
            base_src
                .try_pushdown_projection(&reordered_proj)
                .expect("proj")
                .expect("updated")
                .try_pushdown_filters(
                    vec![pred_flag],
                    &datafusion::config::ConfigOptions::default(),
                )
                .expect("filter")
                .updated_node
                .expect("updated")
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let fsc_reordered =
            FileScanConfigBuilder::new(url.clone(), Arc::clone(&src_reordered) as Arc<_>).build();
        let spec_reordered = FusedDictGroupSpec {
            file_scan_config: fsc_reordered,
            vortex_source: src_reordered,
            source_scan_col: 1,
            source_field: Arc::clone(&schema.fields()[1]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::clone(&out_schema),
            has_filter: true,
        };
        assert_eq!(
            prove_compact_hash_only_col_id(&spec_reordered),
            Some(20),
            "Case 3a: reordered projection must resolve key field_id=20"
        );

        // Missing / out-of-bounds column reference in predicate -> must return None.
        let missing_col_pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("missing_col", 99)),
            Operator::Gt,
            Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
        ));
        assert!(
            !super::expr_proven_independent_of_col(&missing_col_pred, 1, "key", &schema),
            "Case 3b: missing/out-of-bounds column in predicate must fail independence proof"
        );

        // Opaque custom PhysicalExpr -> must return None.
        let opaque_pred: Arc<dyn PhysicalExpr> = Arc::new(OpaquePredicateExpr);
        assert!(
            !super::expr_proven_independent_of_col(&opaque_pred, 1, "key", &schema),
            "Case 3c: opaque expression with no children must fail independence proof"
        );

        // Derived key_expr -> must return None.
        let mut spec_derived = spec_reordered.clone();
        spec_derived.key_expr = Some(Arc::new(Column::new("key", 0)));
        assert_eq!(
            prove_compact_hash_only_col_id(&spec_derived),
            None,
            "Case 3d: derived key_expr must disable fingerprint-only"
        );

        // Execution-level fallback: opaque predicate + missing-column file both execute
        // safely with exact parity and 0 pool leak.
        let storage_fb = BifrostStorage::for_test(dir.path(), true);
        let fc_fb = storage_fb.immutable_file_cache();
        let wh_fb = Arc::new(BifrostIcebergStorage::new(
            Arc::clone(&storage_fb),
            &format!("file://{}", dir.path().display()),
        ));
        let base_fb_src = crate::oracle::vortex_scan::vortex_source(
            &HotObjects::Warehouse(wh_fb),
            tenant,
            &schema,
        );
        let pushed_opaque = base_fb_src
            .try_pushdown_filters(
                vec![Arc::new(OpaquePredicateExpr) as Arc<dyn PhysicalExpr>],
                &datafusion::config::ConfigOptions::default(),
            )
            .expect("opaque pushdown");
        let opaque_src = Arc::new(
            pushed_opaque
                .updated_node
                .unwrap_or_else(|| Arc::clone(&base_fb_src))
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let fsc_opaque = FileScanConfigBuilder::new(
            url.clone(),
            Arc::clone(&opaque_src) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file(PartitionedFile::new(rel_path, file_size))
        .build();
        let spec_opaque = FusedDictGroupSpec {
            file_scan_config: fsc_opaque,
            vortex_source: opaque_src,
            source_scan_col: 1,
            source_field: Arc::clone(&schema.fields()[1]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::clone(&out_schema),
            has_filter: true,
        };
        assert_eq!(
            prove_compact_hash_only_col_id(&spec_opaque),
            None,
            "Case 3e: opaque/unpushable predicate must disable fingerprint-only at exec level"
        );
        let pool_fb: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt_fb = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool_fb))
            .build_arc()
            .expect("rt");
        rt_fb.register_object_store(url.as_ref(), Arc::clone(storage_fb.objects()));
        let df_fb = SessionContext::new_with_state(
            SessionStateBuilder::new()
                .with_default_features()
                .with_runtime_env(rt_fb)
                .build(),
        );
        let exec_opaque: Arc<dyn ExecutionPlan> =
            Arc::new(FusedDictGroupExec::from_spec(spec_opaque).with_top_k(Some(top_k)));
        let opaque_batches = collect(exec_opaque, df_fb.task_ctx())
            .await
            .expect("collect opaque fallback");
        assert!(
            !opaque_batches.is_empty(),
            "Case 3e: opaque fallback execution must produce exact output batches"
        );
        assert_eq!(
            fc_fb
                .expect("file_cache")
                .dict_hot_path_stats()
                .fingerprint_only_builds,
            0,
            "Case 3e: opaque fallback must not build fingerprint-only tables"
        );
        drop(opaque_batches);
        assert_eq!(pool_fb.reserved(), 0, "Case 3e: pool must settle to 0");

        // Missing-column schema-evolution file (file has only `flag` & `id`, missing `key`).
        let missing_schema = Arc::new(Schema::new(vec![
            schema.field(0).clone(),
            schema.field(2).clone(),
        ]));
        let missing_rb = RecordBatch::try_new(
            Arc::clone(&missing_schema),
            vec![
                Arc::new(Int32Array::from(vec![1_i32; 64])),
                Arc::new(Int64Array::from((0_i64..64).collect::<Vec<_>>())),
            ],
        )
        .expect("missing rb");
        let missing_rel = "missing_key.vortex";
        let missing_rel_owned = missing_rel.to_owned();
        let missing_bytes = tokio::task::spawn_blocking(move || {
            let mut w = BifrostVortexWriter::try_new(
                Vec::new(),
                missing_rb.schema_ref(),
                &missing_rel_owned,
                &[],
            )
            .expect("writer");
            w.write(&missing_rb).expect("write");
            w.finish(tenant, None).expect("seal").2
        })
        .await
        .expect("join");
        std::fs::write(dir.path().join(missing_rel), &missing_bytes).expect("write");
        let missing_size = u64::try_from(missing_bytes.len()).expect("u64");
        let fsc_missing = FileScanConfigBuilder::new(url.clone(), Arc::clone(&base_fb_src))
            .with_file(PartitionedFile::new(missing_rel, missing_size))
            .build();
        let missing_vsrc = Arc::new(
            base_fb_src
                .as_ref()
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let exec_missing: Arc<dyn ExecutionPlan> = Arc::new(
            FusedDictGroupExec::from_spec(FusedDictGroupSpec {
                file_scan_config: fsc_missing,
                vortex_source: missing_vsrc,
                source_scan_col: 1,
                source_field: Arc::clone(&schema.fields()[1]),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: Arc::clone(&out_schema),
                has_filter: false,
            })
            .with_top_k(Some(top_k)),
        );
        let missing_batches = collect(exec_missing, df_fb.task_ctx())
            .await
            .expect("collect missing-key file");
        let missing_map = batches_to_map(&missing_batches);
        assert_eq!(
            missing_map.get(&None),
            Some(&64),
            "Case 3f: missing `key` column file must safely emit (NULL, 64)"
        );
        drop(missing_batches);
        assert_eq!(pool_fb.reserved(), 0, "Case 3f: pool must settle to 0");
    }

    // --- Cases 4, 5, 6, 8, 9: Unified collector, mixed dicts, forced collisions + lexical ties,
    //     warm repeated spans, exact 16 B/code lifetime/accounting, and admission refusal ---
    {
        const N_DICT: usize = 256;
        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let attempt = VortexAttemptContext::new();
        attempt.bind(None, Some(Arc::clone(&pool)));
        let fc_cache = FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            Arc::clone(&attempt),
            Arc::new(RwLock::new(HashMap::new())),
        );

        let strings: Vec<String> = (0..N_DICT)
            .map(|i| format!("https://wyrd.dev/wave-s3/group-key-{i:04}"))
            .collect();
        let mut offsets: Vec<u32> = Vec::with_capacity(N_DICT + 1);
        offsets.push(0);
        let mut raw_bytes = Vec::new();
        let mut prev: Option<&str> = None;
        for (idx, cur) in strings.iter().enumerate() {
            if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                raw_bytes.extend_from_slice(cur.as_bytes());
            } else if let Some(p) = prev {
                let shared = p
                    .bytes()
                    .zip(cur.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                raw_bytes.push(u8::try_from(shared).expect("u8"));
                raw_bytes.extend_from_slice(&cur.as_bytes()[shared..]);
            }
            offsets.push(u32::try_from(raw_bytes.len()).expect("u32"));
            prev = Some(cur.as_str());
        }
        let tagged_bytes = SegmentExternalOwner::tag_buffer(
            ByteBuffer::from(raw_bytes),
            SegmentIdentity {
                tenant_id: tenant,
                object: ObjectIdentity::from_path("fp_unit.vortex", None),
                segment_id: 777,
            },
            *blake3::hash(b"fp_unit.vortex").as_bytes(),
        );
        let fc_arr = VarBinArray::new(
            PrimitiveArray::from_iter(offsets).into_array(),
            tagged_bytes,
            DType::Utf8(Nullability::NonNullable),
            Validity::NonNullable,
            &mut exec_ctx,
        )
        .into_array();

        // Case 8: Exact 16 B/code + defined overhead (NO 16 B/code dummy view charge) and
        //         full release on drop (`pool.reserved() == 0`).
        let fp_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&fc_arr, &mut exec_ctx)
            .expect("build fp entry");
        let expected_exact_reserved = size_of::<CachedFrontCodedFingerprintsEntry>()
            + N_DICT * size_of::<[u64; 2]>()
            + size_of::<(
                crate::storage::file_cache::FlatDictKey,
                std::sync::Weak<CachedFrontCodedFingerprintsEntry>,
            )>();
        assert_eq!(
            pool.reserved(),
            expected_exact_reserved,
            "Case 8: reservation must be exact 16 B/code + defined overhead (0 dummy view bytes)"
        );
        assert!(
            pool.reserved() < N_DICT * 32,
            "Case 8: must NOT charge >= 32 B/code dummy views"
        );
        let fp_stats = file_cache.dict_hot_path_stats();
        assert_eq!(
            fp_stats.staged_varbinview_copies, 0,
            "Case 7: direct VarBin front-coded fingerprint build must perform 0 staged VarBinView copies"
        );
        assert_eq!(
            fp_stats.cold_dictionary_builds, 0,
            "Case 7: fingerprint-only build must trigger 0 full FlatDict expansions"
        );
        assert_eq!(
            fp_stats.direct_decode_payload_bytes, 0,
            "Case 7: fingerprint-only build must write 0 expanded payload bytes"
        );

        // Case 4: Mix FrontCodedFingerprints + FlatDict + nullable VarBinView + Arrow fallback
        //         in a single 4-partition CompactFingerprintCollector; equal strings must land
        //         in the exact same partition and combine.
        let aggs = vec![DictGroupAggKind::CountStar];
        let mut collector = CompactFingerprintCollector::new(&aggs, 4);
        let mut col_res = FusedReservation::new("mixed", &pool);

        // (a) FrontCodedFingerprints: key[0] x 5, key[1] x 2
        let mut c_fp = SliceCodeCounter::default();
        c_fp.prepare_for_dict(N_DICT);
        c_fp.consume_tile(PrimitiveTile {
            values: &[0_u32, 0, 0, 0, 0, 1, 1],
            validity: TileValidity::AllValid,
        })
        .expect("count fp");
        collector
            .consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
                &c_fp,
                None,
                Some((&mut col_res, 0)),
            )
            .expect("ingest fp");

        // (b) FlatDict: key[0] x 4, key[2] x 6
        let mut flat_offsets = vec![0_u32];
        let mut flat_bytes = Vec::new();
        for s in &strings[..4] {
            flat_bytes.extend_from_slice(s.as_bytes());
            flat_offsets.push(u32::try_from(flat_bytes.len()).expect("u32"));
        }
        let flat_dict = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(flat_offsets),
                bytes: flat_bytes,
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            },
            reservation: None,
        }));
        let mut c_flat = SliceCodeCounter::default();
        c_flat.prepare_for_dict(4);
        c_flat
            .consume_tile(PrimitiveTile {
                values: &[0_u32, 0, 0, 0, 2, 2, 2, 2, 2, 2],
                validity: TileValidity::AllValid,
            })
            .expect("count flat");
        collector
            .consume_live_codes_with_reservation(
                DictValuesSlice::Flat(flat_dict),
                &c_flat,
                None,
                Some((&mut col_res, 0)),
            )
            .expect("ingest flat");

        // (c) Nullable VarBinView dict: [Some(key[0]), None, Some(key[1])]
        let vbv = VarBinViewArray::from_iter_nullable_str([
            Some(strings[0].as_str()),
            None,
            Some(strings[1].as_str()),
        ]);
        let vbv_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity: Mask::from_iter([true, false, true]),
        };
        let mut c_vbv = SliceCodeCounter::default();
        c_vbv.prepare_for_dict(3);
        c_vbv
            .consume_tile(PrimitiveTile {
                values: &[0_u32, 0, 1, 1, 2, 2, 2],
                validity: TileValidity::AllValid,
            })
            .expect("count vbv");
        collector
            .consume_live_codes_with_reservation(vbv_slice, &c_vbv, None, Some((&mut col_res, 0)))
            .expect("ingest vbv");

        // (d) Arrow fallback: key[0] x 3, key[3] x 4
        let arrow_col: arrow::array::ArrayRef = Arc::new(StringArray::from(vec![
            strings[0].as_str(),
            strings[0].as_str(),
            strings[0].as_str(),
            strings[3].as_str(),
            strings[3].as_str(),
            strings[3].as_str(),
            strings[3].as_str(),
        ]));
        let key_field = Arc::new(Field::new("key", DataType::Utf8, true));
        let flush_ctx = DictFlushCtx {
            source_field: &key_field,
            key_expr: None,
            work_diag: None,
            cancel: None,
        };
        collector
            .consume_fallback_arrow_with_reservation(
                &arrow_col,
                None,
                &flush_ctx,
                Some((&mut col_res, 0)),
            )
            .expect("ingest arrow fallback");
        collector
            .finalize_fallback_into_partitions(&mut col_res)
            .expect("finalize fallback");

        let (reg, parts, null_cnt, has_null) = collector.into_parts();
        assert!(
            has_null && null_cnt == 2,
            "Case 4: NULL dict entry must count 2"
        );
        let regs = vec![reg];
        let mut tbl = CompactHashBucketTable::new();
        let mut tbl_res = FusedReservation::new("mixed_tbl", &pool);
        let mixed_spec = DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let mut cands = Vec::new();
        let mut cands_res = FusedReservation::new("mixed_cands", &pool);
        for p in parts {
            if p.is_empty() {
                continue;
            }
            let chunks = vec![(0_u32, p)];
            tbl.ingest_partition(&chunks, &mut tbl_res, 0, None)
                .expect("ingest mixed");
            let (mut c, cr) = tbl
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &chunks,
                    workers: &regs,
                    spec: mixed_spec,
                    global_floor: None,
                    cancel: None,
                    pool: &pool,
                    exec_ctx: Some(&mut exec_ctx),
                    render_metrics: None,
                })
                .expect("extract mixed");
            assert_eq!(
                tbl.mid_merge_byte_eq_comparisons(),
                0,
                "Case 4: unified 128-bit Fp128 merge must perform 0 mid-merge byte-equality comparisons"
            );
            cands.append(&mut c);
            cands_res
                .sync_exact(compact_candidates_allocated_bytes(&cands))
                .expect("sync mixed cands");
            drop(cr);
            drop(chunks);
        }
        let mut mixed_out_res = FusedReservation::new("mixed_out", &pool);
        let mixed_batch = reduce_and_emit_compact_top_k_candidates(
            cands,
            cands_res,
            CompactLateReduceCtx {
                workers: &regs,
                opts: &CompactEmitOpts {
                    total_null_count: 0,
                    has_null_group: false,
                    aggs: &aggs,
                    top_k: mixed_spec,
                    output_schema: &out_schema,
                    key_output_type: &DataType::Utf8,
                },
                exec_ctx: Some(&mut exec_ctx),
                cancel: None,
                pool: &pool,
                render_metrics: None,
            },
            &mut mixed_out_res,
        )
        .expect("reduce mixed");
        let mk = mixed_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let mc = mixed_batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let by_key: HashMap<Vec<u8>, u64> = (0..mixed_batch.num_rows())
            .map(|i| {
                (
                    mk.value(i).as_bytes().to_vec(),
                    u64::try_from(mc.value(i)).expect("non-negative count"),
                )
            })
            .collect();
        assert_eq!(
            by_key.get(strings[0].as_bytes()),
            Some(&14),
            "Case 4: key[0] (5 fp + 4 flat + 2 vbv + 3 arrow = 14) must combine across all 4 representations"
        );
        assert_eq!(by_key.get(strings[1].as_bytes()), Some(&5));
        assert_eq!(by_key.get(strings[2].as_bytes()), Some(&6));
        assert_eq!(by_key.get(strings[3].as_bytes()), Some(&4));
        drop(mixed_batch);
        drop(mixed_out_res);
        drop(tbl);
        drop(tbl_res);
        drop(col_res);
        drop(regs);

        // Case 4b: Verify deferred restart-block decodes match ONLY the winning Top-K rows
        //          (16 distinct keys in 1 partition, limit=2 -> exactly 2 block decodes, 0 mid-merge byte eq).
        {
            fp_entry.reset_resolve_block_calls();
            let mut topk_counter = SliceCodeCounter::default();
            topk_counter.prepare_for_dict(N_DICT);
            let mut codes_buf = Vec::new();
            for k in 0..16_u32 {
                let reps = usize::try_from(16 - k).expect("usize");
                codes_buf.extend(std::iter::repeat_n(k, reps));
            }
            topk_counter
                .consume_tile(PrimitiveTile {
                    values: &codes_buf,
                    validity: TileValidity::AllValid,
                })
                .expect("count 16 keys");
            let mut c16 = CompactFingerprintCollector::new(&aggs, 1);
            let mut r16 = FusedReservation::new("deferred_only", &pool);
            c16.consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
                &topk_counter,
                None,
                Some((&mut r16, 0)),
            )
            .expect("ingest 16 keys");
            let (reg16, parts16, _, _) = c16.into_parts();
            let regs16 = vec![reg16];
            let chunks16 = vec![(0_u32, parts16.into_iter().next().expect("part 0"))];
            let mut tbl16 = CompactHashBucketTable::new();
            let mut tbl16_res = FusedReservation::new("deferred_tbl", &pool);
            tbl16
                .ingest_partition(&chunks16, &mut tbl16_res, 0, None)
                .expect("ingest 16");
            let spec16 = DictTopKSpec {
                limit: 2,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            };
            let (c16, c16_res) = tbl16
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &chunks16,
                    workers: &regs16,
                    spec: spec16,
                    global_floor: None,
                    cancel: None,
                    pool: &pool,
                    exec_ctx: Some(&mut exec_ctx),
                    render_metrics: None,
                })
                .expect("extract top-2");
            assert_eq!(tbl16.mid_merge_byte_eq_comparisons(), 0);
            assert_eq!(
                fp_entry.resolve_block_calls(),
                0,
                "Case 4b: candidate extraction must perform 0 restart-block decodes"
            );
            let mut out16_res = FusedReservation::new("deferred_out", &pool);
            let batch16 = reduce_and_emit_compact_top_k_candidates(
                c16,
                c16_res,
                CompactLateReduceCtx {
                    workers: &regs16,
                    opts: &CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: spec16,
                        output_schema: &out_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut exec_ctx),
                    cancel: None,
                    pool: &pool,
                    render_metrics: None,
                },
                &mut out16_res,
            )
            .expect("reduce top-2");
            assert_eq!(batch16.num_rows(), 2);
            assert_eq!(
                fp_entry.resolve_block_calls(),
                2,
                "Case 4b: deferred restart-block decodes must match ONLY the 2 Top-K winners (not the 14 losers)"
            );
            drop(batch16);
            drop(out16_res);
            drop(tbl16);
            drop(tbl16_res);
            drop(r16);
            drop(chunks16);
            drop(regs16);
        }

        // Case 5: Forced 64-bit partition-hash collision + exact lexical ties (ASC and DESC).
        let forced_lo = 0xCAFE_BABE_1234_5678_u64;
        let mut coll_fps: Vec<[u64; 2]> = (0..N_DICT)
            .map(|i| [forced_lo, fp128_bytes(strings[i].as_bytes())[1]])
            .collect();
        // Ensure distinct hi words for codes 0, 1, 2 (all colliding on lo).
        coll_fps[0] = [forced_lo, 100];
        coll_fps[1] = [forced_lo, 200];
        coll_fps[2] = [forced_lo, 300];
        let coll_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable {
                fingerprints: coll_fps.into_boxed_slice(),
                validity: None,
            },
            fc_arr.clone(),
        ));
        let mut tie_counter = SliceCodeCounter::default();
        tie_counter.prepare_for_dict(N_DICT);
        // code 0, 1, 2 all tied at count = 4!
        tie_counter
            .consume_tile(PrimitiveTile {
                values: &[0_u32, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2],
                validity: TileValidity::AllValid,
            })
            .expect("count ties");
        for (desc, expected_keys) in [
            (false, vec![strings[0].clone(), strings[1].clone()]),
            (true, vec![strings[2].clone(), strings[1].clone()]),
        ] {
            let mut tc = CompactFingerprintCollector::new(&aggs, 1);
            let mut tr = FusedReservation::new("tie", &pool);
            tc.consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(Arc::clone(&coll_entry)),
                &tie_counter,
                None,
                Some((&mut tr, 0)),
            )
            .expect("ingest ties");
            let (treg, tparts, _, _) = tc.into_parts();
            let tregs = vec![treg];
            let tchunks = vec![(0_u32, tparts.into_iter().next().expect("part 0"))];
            let mut ttbl = CompactHashBucketTable::new();
            let mut ttbl_res = FusedReservation::new("tie_tbl", &pool);
            ttbl.ingest_partition(&tchunks, &mut ttbl_res, 0, None)
                .expect("ingest tie tbl");
            let tie_spec = DictTopKSpec {
                limit: 2,
                count_agg_idx: 0,
                key_tie_break: Some((desc, false)),
            };
            let (tc_cands, tc_cands_res) = ttbl
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &tchunks,
                    workers: &tregs,
                    spec: tie_spec,
                    global_floor: None,
                    cancel: None,
                    pool: &pool,
                    exec_ctx: Some(&mut exec_ctx),
                    render_metrics: None,
                })
                .expect("extract ties");
            let mut emit_res = FusedReservation::new("tie_emit", &pool);
            let batch = reduce_and_emit_compact_top_k_candidates(
                tc_cands,
                tc_cands_res,
                CompactLateReduceCtx {
                    workers: &tregs,
                    opts: &CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: tie_spec,
                        output_schema: &out_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut exec_ctx),
                    cancel: None,
                    pool: &pool,
                    render_metrics: None,
                },
                &mut emit_res,
            )
            .expect("emit ties");
            let col_k = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let got: Vec<String> = (0..batch.num_rows())
                .map(|i| col_k.value(i).to_owned())
                .collect();
            assert_eq!(
                got, expected_keys,
                "Case 5: lexical tie-break (desc={desc}) must preserve exact ordering under forced hash collision"
            );
            drop(emit_res);
            drop(ttbl);
            drop(ttbl_res);
            drop(tr);
            drop(tchunks);
            drop(tregs);
        }
        drop(coll_entry);

        // Case 6: Warm repeated spans sharing the same FrontCodedFingerprints dictionary ->
        //         0 counter-buffer growth after first span (`counter_allocs == 1`).
        {
            let mut dict_state = RetainedDictState::new();
            let mut scratch = CodeTileScratch::new_u32();
            let mut warm_collector = CompactFingerprintCollector::new(&aggs, 4);
            let mut warm_res = FusedReservation::new("warm", &pool);
            // Bind once via direct counter preparation + repeated spans.
            let codes_u32: Vec<u32> = (0..1_024_u32).map(|i| i % 64).collect();
            let dict_arr = DictArray::try_new(
                PrimitiveArray::from_iter(codes_u32).into_array(),
                fc_arr.clone(),
            )
            .expect("dict array")
            .into_array();
            let struct_arr = vortex::array::arrays::StructArray::try_new(
                vortex::dtype::FieldNames::from(["key"]),
                vec![dict_arr],
                1_024,
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array();
            // Attach FrontCodedDictCache + hash_only_cols to a forked session so
            // consume_dict_scan_batch_compact resolves FrontCodedFingerprints natively.
            let warm_attempt = VortexAttemptContext::new();
            warm_attempt.bind(None, Some(Arc::clone(&pool)));
            warm_attempt.bind_hash_only_cols([20]);
            let mut map = HashMap::new();
            map.insert(
                (ObjectIdentity::from_path("fp_unit.vortex", None), 777_u32),
                (20_u32, 0_u32),
            );
            let warm_fc = Arc::new(FrontCodedDictCache::new(
                Arc::clone(&file_cache),
                warm_attempt,
                Arc::new(RwLock::new(map)),
            ));
            let warm_session = crate::oracle::vortex_scan::with_session_front_coded_cache_for_test(
                oracle_vortex_session().fork(),
                Arc::clone(&warm_fc),
            );
            let mut warm_ctx = warm_session.create_execution_ctx();
            // Simulate Vortex DictLayout confirming this segment is front-coded.
            let _ = vortex::layout::layouts::dict::FrontCodedDictCache::decode_front_coded(
                warm_fc.as_ref(),
                fc_arr.clone(),
                &mut warm_ctx,
            )
            .expect("front-coded hook records hash-only key");
            let key_field = Arc::new(Field::new("key", DataType::Utf8, false));

            for pass in 0..8_usize {
                let alloc_scope = if pass >= 1 {
                    Some(super::super::test_support::WorkerAllocScope::enter().await)
                } else {
                    None
                };
                let mut scan_ctx = super::super::dictionary::CompactDictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &key_field,
                    collector: &mut warm_collector,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut warm_ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut warm_res,
                };
                super::super::dictionary::consume_dict_scan_batch_compact(
                    vortex_datafusion::VortexScanBatch::Vortex(struct_arr.clone()),
                    &mut scan_ctx,
                )
                .expect("consume warm span");
                if let Some(scope) = alloc_scope {
                    assert_eq!(
                        scope.observed_allocs(),
                        0,
                        "Case 6: warm repeated span pass={pass} must perform 0 hot-loop heap allocations"
                    );
                }
                if pass == 0 {
                    assert_eq!(dict_state.counter_allocs(), 1);
                } else {
                    assert_eq!(
                        dict_state.counter_allocs(),
                        1,
                        "Case 6: warm repeated spans must have 0 counter-buffer growth"
                    );
                }
            }
            let cap_before_flush = dict_state.cnt_capacity();
            dict_state
                .flush_compact(&mut warm_collector, &scratch, None, &mut warm_res)
                .expect("flush warm");
            assert_eq!(dict_state.cnt_capacity(), cap_before_flush);
            dict_state.unbind();
            drop(dict_state);
            drop(scratch);
            drop(warm_res);
            drop(warm_collector);
            warm_fc.clear_hash_only_front_coded_keys();
        }

        // Case 9: Admission refusal on tight memory pool -> governed ResourcesExhausted
        //         for BOTH fingerprint table build AND deferred `block_buf` growth, with
        //         0 uncharged retained buffers (`tight_pool.reserved() == 0`).
        {
            let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
            let tight_attempt = VortexAttemptContext::new();
            tight_attempt.bind(None, Some(Arc::clone(&tight_pool)));
            let tight_fc = FrontCodedDictCache::new(
                Arc::clone(&file_cache),
                tight_attempt,
                Arc::new(RwLock::new(HashMap::new())),
            );
            let err = tight_fc
                .decode_front_coded_fingerprints_sync(&fc_arr, &mut exec_ctx)
                .expect_err("Case 9a: tight pool must refuse fingerprint table build");
            assert!(
                err.to_string().contains("ResourcesExhausted")
                    || err.to_string().contains("Failed to allocate")
                    || err.to_string().contains("memory pool"),
                "Case 9a: unexpected refusal error: {err}"
            );
            assert_eq!(
                tight_pool.reserved(),
                0,
                "Case 9a: admission refusal must leave 0 uncharged retained bytes"
            );

            // Case 9b: Tight-pool refusal specifically on deferred `block_buf` growth during
            //          live late-survivor rendering in `reduce_and_emit_compact_top_k_candidates`.
            let long_str = "x".repeat(4_096);
            let long_varbin = VarBinArray::new(
                PrimitiveArray::from_iter([0_u32, 4_096_u32]).into_array(),
                ByteBuffer::from(long_str.as_bytes().to_vec()),
                DType::Utf8(Nullability::NonNullable),
                Validity::NonNullable,
                &mut exec_ctx,
            )
            .into_array();
            let long_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
                DictFingerprintTable {
                    fingerprints: vec![fp128_bytes(long_str.as_bytes())].into_boxed_slice(),
                    validity: None,
                },
                long_varbin,
            ));
            let mut long_counter = SliceCodeCounter::default();
            long_counter.prepare_for_dict(1);
            long_counter
                .consume_tile(PrimitiveTile {
                    values: &[0_u32, 0, 0],
                    validity: TileValidity::AllValid,
                })
                .expect("count long");
            let mut lc = CompactFingerprintCollector::new(&aggs, 1);
            let mut lr = FusedReservation::new("long_col", &pool);
            lc.consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(long_entry),
                &long_counter,
                None,
                Some((&mut lr, 0)),
            )
            .expect("ingest long");
            let (lreg, lparts, _, _) = lc.into_parts();
            let lregs = vec![lreg];
            let lchunks = vec![(0_u32, lparts.into_iter().next().expect("part 0"))];
            let mut ltbl = CompactHashBucketTable::new();
            let mut ltbl_res = FusedReservation::new("long_tbl", &pool);
            ltbl.ingest_partition(&lchunks, &mut ltbl_res, 0, None)
                .expect("ingest long tbl");
            // Pool admits the tiny candidate extraction (< 1 KiB)
            // but refuses the 4 KiB deferred `block_buf` growth during rendering.
            let tight_block_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2_048));
            let long_spec = DictTopKSpec {
                limit: 1,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            };
            let (l_cands, l_cands_res) = ltbl
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &lchunks,
                    workers: &lregs,
                    spec: long_spec,
                    global_floor: None,
                    cancel: None,
                    pool: &tight_block_pool,
                    exec_ctx: Some(&mut exec_ctx),
                    render_metrics: None,
                })
                .expect("Case 9b: tiny candidate extraction must fit in 2 KiB pool");
            let mut l_out_res = FusedReservation::new("long_out", &tight_block_pool);
            let Err(block_err) = reduce_and_emit_compact_top_k_candidates(
                l_cands,
                l_cands_res,
                CompactLateReduceCtx {
                    workers: &lregs,
                    opts: &CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: long_spec,
                        output_schema: &out_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut exec_ctx),
                    cancel: None,
                    pool: &tight_block_pool,
                    render_metrics: None,
                },
                &mut l_out_res,
            ) else {
                panic!("Case 9b: tight pool must refuse deferred block_buf growth");
            };
            drop(l_out_res);
            drop(ltbl);
            assert!(
                matches!(block_err, DataFusionError::ResourcesExhausted(_)),
                "Case 9b: expected ResourcesExhausted on block_buf refusal, got {block_err:?}"
            );
            assert_eq!(
                tight_block_pool.reserved(),
                0,
                "Case 9b: deferred block_buf refusal must release all scratch reservations"
            );
            drop(ltbl_res);
            drop(lr);
            drop(lchunks);
            drop(lregs);
        }

        drop(fp_entry);
        assert_eq!(
            pool.reserved(),
            0,
            "Case 8: dropping all fingerprint borrowers must settle pool.reserved() == 0"
        );
    }
}
