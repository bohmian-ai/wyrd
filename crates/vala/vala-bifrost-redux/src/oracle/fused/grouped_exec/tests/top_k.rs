/// Number of synthetic front-coded dictionaries tested in the Wave R1 decode
/// and scan-reuse budget test.
const FC_BUDGET_NUM_DICTS: usize = 4;

/// Number of dictionary entries per synthetic front-coded dictionary in the
/// Wave R1 decode and scan-reuse budget test.
const FC_BUDGET_ENTRIES_PER_DICT: usize = 2_048;

/// Builds 4 Vortex files containing empty strings, `NULL`s, hot URLs, and
/// regular URLs for the Q34 and Q13 compact Top-K verification test.
///
/// # Panics
///
/// Panics if Arrow batch creation, Vortex writing, or in-memory object-store
/// puts fail.
async fn build_q34_q13_vortex_fixture() -> (
    Arc<dyn ObjectStore>,
    Vec<FileGroup>,
    SchemaRef,
    VortexSession,
    BTreeMap<Option<String>, i64>,
    BTreeMap<String, i64>,
) {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    let mut expected_all: BTreeMap<Option<String>, i64> = BTreeMap::new();
    let mut expected_non_empty: BTreeMap<String, i64> = BTreeMap::new();
    let mut file_groups = Vec::new();

    for file_idx in 0..4_usize {
        let mut vals: Vec<Option<String>> = Vec::with_capacity(600);
        for r in 0..600_usize {
            let v = if r % 10 == 0 {
                // Empty string is the single most frequent key overall (60/file = 240 total),
                // so Q13 `WHERE url <> ''` must exclude it while Q34 keeps it at rank #1.
                Some(String::new())
            } else if r % 25 == 0 {
                None
            } else if r % 7 == 0 {
                let hot = r % 3;
                Some(format!("https://example.com/hot/{hot}"))
            } else {
                let id = (file_idx * 17 + r) % 40;
                Some(format!("https://example.com/page/{id:03}"))
            };
            *expected_all.entry(v.clone()).or_insert(0) += 1;
            if let Some(ref s) = v
                && !s.is_empty()
            {
                *expected_non_empty.entry(s.clone()).or_insert(0) += 1;
            }
            vals.push(v);
        }
        let arr = Arc::new(StringArray::from(vals));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(rb, &schema)
            .expect("from arrow");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let len = u64::try_from(buf.len()).expect("len");
        let path = ObjectPath::from(format!("compact_q34_q13_{file_idx}.vortex"));
        store.put(&path, buf.into()).await.expect("put");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(
            path.as_ref(),
            len,
        )]));
    }

    (
        store,
        file_groups,
        schema,
        session,
        expected_all,
        expected_non_empty,
    )
}

/// Extracts `(const_one, url, count)` rows from collected Q34 result batches.
///
/// # Panics
///
/// Panics if column types do not match `(Int32, Utf8, Int64)`.
fn extract_q34_actual_rows(batches: &[RecordBatch]) -> Vec<(i32, Option<String>, i64)> {
    use arrow::array::Int32Array;

    let mut q34_actual: Vec<(i32, Option<String>, i64)> = Vec::new();
    for b in batches {
        let ones = b
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("i32");
        let urls = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let cnts = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for i in 0..b.num_rows() {
            q34_actual.push((
                ones.value(i),
                (!urls.is_null(i)).then(|| urls.value(i).to_owned()),
                cnts.value(i),
            ));
        }
    }
    q34_actual
}

/// Verifies the Q34 query shape (`ProjectionExec(1, url, c)` ->
/// `SortExec(c DESC, url ASC, fetch=5)`) over `FusedDictGroupExec` with
/// `DictTopKSpec(limit=5)`.
///
/// # Panics
///
/// Panics if plan construction, execution, or Top-5 parity fails.
async fn verify_q34_constant_projection_top_k(
    schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    session: &VortexSession,
    ctx: &SessionContext,
    expected_all: BTreeMap<Option<String>, i64>,
) {
    use datafusion::physical_expr::PhysicalSortExpr;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_plan::projection::ProjectionExec;
    use datafusion::physical_plan::sorts::sort::SortExec;
    use datafusion::scalar::ScalarValue;

    let top_k = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let q34_dict_exec: Arc<dyn ExecutionPlan> = Arc::new(make_exec(
        schema,
        file_groups,
        session,
        AggregateOutputMode::Single,
        Some(top_k),
    ));
    let q34_proj: Arc<dyn ExecutionPlan> = Arc::new(
        ProjectionExec::try_new(
            vec![
                (
                    Arc::new(Literal::new(ScalarValue::Int32(Some(1))))
                        as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                    "const_one".to_owned(),
                ),
                (
                    Arc::new(Column::new("url", 0))
                        as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                    "url".to_owned(),
                ),
                (
                    Arc::new(Column::new("c", 1))
                        as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                    "c".to_owned(),
                ),
            ],
            q34_dict_exec,
        )
        .expect("proj"),
    );
    let q34_sort: Arc<dyn ExecutionPlan> = Arc::new(
        SortExec::new(
            [
                PhysicalSortExpr::new_default(Arc::new(Column::new("c", 2))).desc(),
                PhysicalSortExpr::new_default(Arc::new(Column::new("url", 1))).asc(),
            ]
            .into(),
            q34_proj,
        )
        .with_fetch(Some(5)),
    );
    let q34_batches = collect(q34_sort, ctx.task_ctx())
        .await
        .expect("collect q34");
    let q34_actual = extract_q34_actual_rows(&q34_batches);
    let mut q34_expected: Vec<(i32, Option<String>, i64)> = expected_all
        .into_iter()
        .map(|(k, c)| (1_i32, k, c))
        .collect();
    q34_expected.sort_by(|a, b| {
        b.2.cmp(&a.2).then_with(|| match (&a.1, &b.1) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(ka), Some(kb)) => ka.cmp(kb),
        })
    });
    q34_expected.truncate(5);
    assert_eq!(q34_actual, q34_expected);
    assert_eq!(q34_actual[0].1.as_deref(), Some(""));
}

/// Verifies the Q13 query shape (`WHERE url <> ''` pushed into `VortexSource`
/// with `DictTopKSpec(limit=5)`).
///
/// # Panics
///
/// Panics if filter pushdown, execution, or non-empty Top-5 parity fails.
async fn verify_q13_not_empty_filter_top_k(
    schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    session: &VortexSession,
    ctx: &SessionContext,
    expected_non_empty: BTreeMap<String, i64>,
) {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::scalar::ScalarValue;

    let top_k = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let not_empty_pred: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
        Arc::new(BinaryExpr::new(
            Arc::new(Column::new("url", 0)),
            Operator::NotEq,
            Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
        ));
    let base_source = VortexSource::new(Arc::clone(schema).into(), session.clone());
    let pushed = datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
        &base_source,
        vec![not_empty_pred],
        &datafusion::config::ConfigOptions::default(),
    )
    .expect("pushdown url <> ''");
    let pushed_file_source = pushed
        .updated_node
        .expect("vortex accepts url <> '' pushdown");
    let vortex_source = Arc::new(
        pushed_file_source
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://test/").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(file_groups)
    .build();
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let q13_exec: Arc<dyn ExecutionPlan> = Arc::new(
        FusedDictGroupExec::from_spec(FusedDictGroupSpec {
            file_scan_config,
            vortex_source,
            source_scan_col: 0,
            source_field: Arc::new(schema.field(0).clone()),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: out_schema,
            has_filter: true,
        })
        .with_top_k(Some(top_k)),
    );
    let q13_batches = collect(q13_exec, ctx.task_ctx())
        .await
        .expect("collect q13");
    let mut q13_actual: Vec<(String, i64)> = Vec::new();
    for b in &q13_batches {
        let urls = b
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let cnts = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for i in 0..b.num_rows() {
            assert!(!urls.is_null(i), "url <> '' must filter out NULLs");
            assert!(!urls.value(i).is_empty(), "url <> '' must filter out ''");
            q13_actual.push((urls.value(i).to_owned(), cnts.value(i)));
        }
    }
    let mut q13_expected: Vec<(String, i64)> = expected_non_empty.into_iter().collect();
    q13_expected.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    q13_expected.truncate(5);
    assert_eq!(q13_actual, q13_expected);
}

/// End-to-end verification of the compact fingerprint-count Top-K fast path
/// on Q34 (`SELECT 1, url, COUNT(*) AS c ... GROUP BY 1, url ORDER BY c DESC LIMIT 5`)
/// and Q13 (`SELECT url, COUNT(*) AS c ... WHERE url <> '' GROUP BY url ORDER BY c DESC LIMIT 5`)
/// shapes across multiple Vortex files with duplicate dictionary strings,
/// empty strings, and NULLs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_fingerprint_top_k_q34_constant_projection_and_q13_not_empty_filter() {
    let (store, file_groups, schema, session, expected_all, expected_non_empty) =
        build_q34_q13_vortex_fixture().await;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(
        ObjectStoreUrl::parse("memory://test/")
            .expect("url")
            .as_ref(),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), runtime);

    verify_q34_constant_projection_top_k(
        &schema,
        file_groups.clone(),
        &session,
        &ctx,
        expected_all,
    )
    .await;
    verify_q13_not_empty_filter_top_k(&schema, file_groups, &session, &ctx, expected_non_empty)
        .await;
    assert_eq!(pool.reserved(), 0);
}

/// Builds 4 Vortex files and corresponding in-memory batches over diverse
/// referer strings (empty, HTTP/HTTPS with and without `www.`, UTF-8, plain
/// text, embedded newline, and `NULL`) for the Q28 SQL parity test.
///
/// # Panics
///
/// Panics if Arrow batch construction, Vortex encoding, or object-store writes
/// fail.
async fn build_q28_vortex_fixture() -> (
    Arc<InMemory>,
    Vec<FileGroup>,
    Vec<RecordBatch>,
    SchemaRef,
    VortexSession,
) {
    use arrow::array::StringViewArray;
    use vortex::VortexSessionDefault as _;

    let store = Arc::new(InMemory::new());
    let vx_session = VortexSession::default();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));

    let referer_samples: &[Option<&str>] = &[
        Some(""),
        Some("http://www.alpha.example/p/1"),
        Some("https://alpha.example/p/22"),
        Some("https://www.beta.test/caf\u{00e9}/item"),
        Some("http://beta.test/x"),
        Some("http://www./edge"),
        Some("https://gamma.io/a/b/c"),
        Some("plain-non-url"),
        Some("http://newline.org/a\nb"),
        None,
    ];

    let mut all_batches: Vec<RecordBatch> = Vec::new();
    let mut file_groups: Vec<FileGroup> = Vec::new();
    for file_idx in 0..4_usize {
        let mut vals: Vec<Option<&str>> = Vec::with_capacity(2_000);
        for row in 0..2_000_usize {
            vals.push(referer_samples[(row * 7 + file_idx * 3) % referer_samples.len()]);
        }
        let arr = Arc::new(StringViewArray::from(vals));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
        all_batches.push(rb.clone());

        let vx_arr = vx_session
            .arrow()
            .from_arrow_record_batch(rb, &schema)
            .expect("from_arrow");
        let mut buf = Vec::new();
        vx_session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let path = ObjectPath::from(format!("q28_part_{file_idx}.vortex"));
        let len = buf.len() as u64;
        store.put(&path, buf.into()).await.expect("put");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(
            path.to_string(),
            len,
        )]));
    }

    (store, file_groups, all_batches, schema, vx_session)
}

/// Builds the Q28 [`FusedDictGroupExec`] with pushed `referer <> ''` and
/// native `REGEXP_REPLACE` host extraction plus `AVG(LENGTH(referer))`,
/// `COUNT(*)`, and `MIN(referer)`.
///
/// # Panics
///
/// Panics if filter pushdown fails or the updated source is not a
/// [`VortexSource`].
fn build_q28_fused_exec(
    schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    vx_session: &VortexSession,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::functions::regex::regexp_replace;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    use crate::oracle::fused::dictionary::countwalk::LengthMetric;

    let not_empty_pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("referer", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
    ));
    let base_source = VortexSource::new(Arc::clone(schema).into(), vx_session.clone());
    let pushed = datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
        &base_source,
        vec![not_empty_pred],
        &datafusion::config::ConfigOptions::default(),
    )
    .expect("pushdown");
    let vortex_source = Arc::new(
        pushed
            .updated_node
            .expect("pushed node")
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://q28/").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(file_groups)
    .build();

    let source_field = Arc::new(schema.field(0).clone());
    let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("k", DataType::Utf8View, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("l", DataType::Float64, true),
        Field::new("c", DataType::Int64, false),
        Field::new("mn", DataType::Utf8, true),
    ]));
    Arc::new(FusedDictGroupExec::from_spec(FusedDictGroupSpec {
        file_scan_config,
        vortex_source,
        source_scan_col: 0,
        source_field,
        key_expr: Some(regex_expr),
        key_output_type: DataType::Utf8,
        aggs: vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::CountStar,
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
        ],
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: true,
    }))
}

/// Collects Q28 `(host -> (avg_len, count, min_referer))` rows from Arrow
/// batches supporting either `Utf8` or `Utf8View` string columns.
///
/// # Panics
///
/// Panics if column types do not match `(Utf8/Utf8View, Float64, Int64, Utf8/Utf8View)`.
fn collect_q28_result_map(batches: &[RecordBatch]) -> HashMap<String, (f64, i64, String)> {
    use arrow::array::{Float64Array, StringViewArray};

    let mut out: HashMap<String, (f64, i64, String)> = HashMap::new();
    for b in batches {
        let k_col = b.column(0);
        let l_col = b
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64");
        let c_col = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let mn_col = b.column(3);
        for i in 0..b.num_rows() {
            let k = if let Some(s) = k_col.as_any().downcast_ref::<StringArray>() {
                s.value(i).to_owned()
            } else {
                k_col
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("str view")
                    .value(i)
                    .to_owned()
            };
            let mn = if let Some(s) = mn_col.as_any().downcast_ref::<StringArray>() {
                s.value(i).to_owned()
            } else {
                mn_col
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("mn view")
                    .value(i)
                    .to_owned()
            };
            out.insert(k, (l_col.value(i), c_col.value(i), mn));
        }
    }
    out
}

/// End-to-end SQL parity test for the Q28 query shape
/// (`REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1')` +
/// `AVG(LENGTH(referer))` + `COUNT(*)` + `MIN(referer)` with `WHERE referer <> ''`)
/// over multi-file dictionary-encoded Vortex files, verifying exact parity
/// against vanilla DataFusion SQL and `pool.reserved() == 0`.
#[tokio::test]
async fn q28_native_regexp_replace_host_and_avg_length_sql_parity() {
    use datafusion::datasource::memory::MemTable;

    let (store, file_groups, all_batches, schema, vx_session) = build_q28_vortex_fixture().await;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(
        ObjectStoreUrl::parse("memory://q28/")
            .expect("url")
            .as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), runtime);

    // Baseline via vanilla DataFusion SQL.
    let mem_table = MemTable::try_new(Arc::clone(&schema), vec![all_batches]).expect("mem");
    ctx.register_table("hits", Arc::new(mem_table))
        .expect("register");
    let df_batches = ctx
        .sql(
            "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                    AVG(LENGTH(referer)) AS l, \
                    COUNT(*) AS c, \
                    MIN(referer) AS mn \
             FROM hits \
             WHERE referer <> '' \
             GROUP BY 1",
        )
        .await
        .expect("sql")
        .collect()
        .await
        .expect("collect sql");

    let exec = build_q28_fused_exec(&schema, file_groups, &vx_session);
    let fused_batches = collect(exec, ctx.task_ctx()).await.expect("collect fused");

    let expected = collect_q28_result_map(&df_batches);
    let actual = collect_q28_result_map(&fused_batches);
    assert_eq!(actual.len(), expected.len());
    for (k, (exp_l, exp_c, exp_mn)) in &expected {
        let (act_l, act_c, act_mn) = actual
            .get(k)
            .unwrap_or_else(|| panic!("missing key {k:?} in fused output"));
        assert_eq!(act_c, exp_c, "count mismatch for key {k:?}");
        assert_eq!(act_mn, exp_mn, "min mismatch for key {k:?}");
        assert!(
            (act_l - exp_l).abs() < 1e-12,
            "avg length mismatch for key {k:?}: actual={act_l} expected={exp_l}"
        );
    }
    assert_eq!(pool.reserved(), 0);
}

/// Builds a front-coded `VarBinArray` tagged with a deterministic
/// `SegmentExternalOwner` identity for `dict_idx`, returning
/// `(array, expected_strings, expected_payload_bytes)`.
///
/// # Panics
///
/// Panics if shared prefix lengths or byte offsets exceed their integer widths.
fn build_fc_budget_tagged_varbin(
    tenant_id: wyrd_spec::DataTenantId,
    dict_idx: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> (vortex::array::ArrayRef, Vec<String>, usize) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinArray};
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBuffer;

    use crate::storage::file_cache::ObjectIdentity;
    use crate::storage::{SegmentExternalOwner, SegmentIdentity};

    let strings: Vec<String> = (0..FC_BUDGET_ENTRIES_PER_DICT)
        .map(|i| {
            format!(
                "https://analytics.wyrd.internal/tenant-{dict_idx:02}/shard-{:02}/url-entry-{i:06}",
                i / 64
            )
        })
        .collect();
    let expected_payload_bytes: usize = strings.iter().map(String::len).sum();
    let mut offsets: Vec<u32> = Vec::with_capacity(FC_BUDGET_ENTRIES_PER_DICT + 1);
    offsets.push(0);
    let mut raw_bytes: Vec<u8> = Vec::new();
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
            assert!(shared < 127, "fixture prefix fits single-byte header");
            raw_bytes.push(u8::try_from(shared).expect("u8"));
            raw_bytes.extend_from_slice(&cur.as_bytes()[shared..]);
        }
        offsets.push(u32::try_from(raw_bytes.len()).expect("u32 offset"));
        prev = Some(cur.as_str());
    }
    let path = format!("tenant/dict_{dict_idx}.vortex");
    let tagged_bytes = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(raw_bytes),
        SegmentIdentity {
            tenant_id,
            object: ObjectIdentity::from_path(&path, None),
            segment_id: u32::try_from(100 + dict_idx).expect("u32"),
        },
        *blake3::hash(path.as_bytes()).as_bytes(),
    );
    let offsets_arr = PrimitiveArray::from_iter(offsets).into_array();
    let varbin = VarBinArray::new(
        offsets_arr,
        tagged_bytes,
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
        ctx,
    )
    .into_array();
    (varbin, strings, expected_payload_bytes)
}

/// Asserts exact 16 B/code sizing, 128-bit fingerprint parity, and deferred
/// single-block exact-byte resolution for one cached fingerprint dictionary.
///
/// # Panics
///
/// Panics if any fingerprint, hash, or deferred byte-resolution assertion
/// fails.
fn assert_fc_budget_fp_entry_parity(
    dict_idx: usize,
    fp: &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
    expected_strs: &[String],
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use crate::oracle::vortex_scan::fp128_bytes;
    use crate::storage::file_cache::DictFingerprintTable;

    assert_eq!(fp.table.len(), FC_BUDGET_ENTRIES_PER_DICT);
    assert_eq!(
        fp.table.retained_bytes(),
        size_of::<DictFingerprintTable>() + FC_BUDGET_ENTRIES_PER_DICT * 16,
        "DictFingerprintTable must store exactly 16 B/code"
    );
    for (code, expected) in expected_strs.iter().enumerate() {
        let code_u32 = u32::try_from(code).expect("u32");
        let expected_fp = fp128_bytes(expected.as_bytes());
        assert_eq!(
            fp.table.fp128(code_u32),
            Some(expected_fp),
            "128-bit fingerprint mismatch at dict={dict_idx} code={code}"
        );
        assert_eq!(fp.table.hash64(code_u32), Some(expected_fp[0]));
    }
    for sample_code in [0_u32, 31, 32, 1_023, 2_047] {
        let resolved = fp
            .resolve_entry_bytes(sample_code, exec_ctx)
            .expect("deferred resolve")
            .expect("valid entry");
        assert_eq!(
            resolved,
            expected_strs[sample_code as usize].as_bytes(),
            "deferred single-block decode mismatch at dict={dict_idx} code={sample_code}"
        );
    }
}

/// Verifies the 16 B/code fingerprint-only decode route (cold build, exact
/// 128-bit fingerprint parity, deferred single-block byte resolution, weak
/// cache warm hits, zero full expansions, and pool settlement on drop).
///
/// # Panics
///
/// Panics if fingerprint decoding, deferred resolution, stats, or reservation
/// settlement fails.
fn verify_fc_budget_fingerprint_only_route(
    fc_cache: &crate::oracle::vortex_scan::FrontCodedDictCache,
    file_cache: &crate::storage::file_cache::ImmutableFileCache,
    fixtures: &[(vortex::array::ArrayRef, Vec<String>)],
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    let mut fp_entries = Vec::with_capacity(FC_BUDGET_NUM_DICTS);
    for (dict_idx, (arr, expected_strs)) in fixtures.iter().enumerate() {
        let fp = fc_cache
            .decode_front_coded_fingerprints_sync(arr, exec_ctx)
            .expect("direct fingerprint table build");
        assert_fc_budget_fp_entry_parity(dict_idx, &fp, expected_strs, exec_ctx);
        fp_entries.push(fp);
    }
    assert!(
        pool.reserved() >= FC_BUDGET_NUM_DICTS * FC_BUDGET_ENTRIES_PER_DICT * 16,
        "retained DictFingerprintTable entries must hold governed execution pool charge"
    );
    for (idx, (arr, _)) in fixtures.iter().enumerate() {
        let fp_warm = fc_cache
            .decode_front_coded_fingerprints_sync(arr, exec_ctx)
            .expect("warm fingerprint lookup");
        assert!(Arc::ptr_eq(&fp_entries[idx], &fp_warm));
    }
    let after_fp = file_cache.dict_hot_path_stats();
    assert_eq!(
        after_fp.fingerprint_only_builds, FC_BUDGET_NUM_DICTS as u64,
        "fingerprint-only route must build exactly D tables across cold + warm lookups"
    );
    assert_eq!(
        after_fp.cold_dictionary_builds, 0,
        "fingerprint-only route must not trigger full FlatDict expansion"
    );
    assert_eq!(
        after_fp.direct_decode_payload_bytes, 0,
        "fingerprint-only route must write zero expanded string payload bytes"
    );
    assert_eq!(
        after_fp.staged_varbinview_copies, 0,
        "direct VarBin front-coded fingerprint decode must not stage a VarBinViewArray copy"
    );
    drop(fp_entries);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping retained DictFingerprintTable entries must release all pool reservations"
    );
}

/// Verifies cold direct single-pass front-coded decode byte parity, exact
/// payload/offset byte accounting, and zero staged `VarBinView` copies.
///
/// # Panics
///
/// Panics if front-coded decoding, byte parity, or hot-path stat assertions
/// fail.
fn verify_fc_budget_cold_decode(
    fc_cache: &crate::oracle::vortex_scan::FrontCodedDictCache,
    file_cache: &crate::storage::file_cache::ImmutableFileCache,
    fixtures: &[(vortex::array::ArrayRef, Vec<String>)],
    expected_total_payload_bytes: u64,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    use crate::storage::file_cache::extract_retained_flat_dict_any;

    let expected_total_offset_bytes =
        (FC_BUDGET_NUM_DICTS * (FC_BUDGET_ENTRIES_PER_DICT + 1) * size_of::<u32>()) as u64;

    for (idx, (arr, expected_strs)) in fixtures.iter().enumerate() {
        let decoded = fc_cache
            .decode_front_coded(arr.clone(), exec_ctx)
            .expect("cold direct front-coded decode");
        let retained = extract_retained_flat_dict_any(&decoded)
            .expect("decoded front-coded dict must be backed by cached FlatDict");
        assert_eq!(retained.flat().len(), FC_BUDGET_ENTRIES_PER_DICT);
        for (code, expected) in expected_strs.iter().enumerate() {
            assert_eq!(
                retained.flat().get_bytes(u32::try_from(code).expect("u32")),
                Some(expected.as_bytes()),
                "direct single-pass decode mismatch at dict={idx} code={code}"
            );
        }
    }

    let after_cold = file_cache.dict_hot_path_stats();
    assert_eq!(
        after_cold.cold_dictionary_builds, FC_BUDGET_NUM_DICTS as u64,
        "cold pass over D immutable dictionary identities must build exactly D times"
    );
    assert_eq!(
        after_cold.warm_dictionary_builds, 0,
        "cold pass must record 0 warm dictionary builds"
    );
    assert_eq!(
        after_cold.staged_varbinview_copies, 0,
        "direct VarBin front-coded decode must perform zero staged VarBinViewArray copies"
    );
    assert_eq!(
        after_cold.direct_decode_payload_bytes, expected_total_payload_bytes,
        "direct decode payload bytes must equal exact expanded payload bytes across D dicts"
    );
    assert_eq!(
        after_cold.direct_decode_offset_bytes, expected_total_offset_bytes,
        "direct decode offset bytes must equal sum((entries + 1) * 4)"
    );
}

/// Verifies warm front-coded decode cache hits (2x each) trigger zero
/// additional builds and zero additional payload bytes under a fitting cache.
///
/// # Panics
///
/// Panics if warm decoding fails or cache hit/build stats diverge.
fn verify_fc_budget_warm_decode(
    fc_cache: &crate::oracle::vortex_scan::FrontCodedDictCache,
    file_cache: &crate::storage::file_cache::ImmutableFileCache,
    fixtures: &[(vortex::array::ArrayRef, Vec<String>)],
    expected_total_payload_bytes: u64,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    for _ in 0..2 {
        for (arr, _) in fixtures {
            let decoded = fc_cache
                .decode_front_coded(arr.clone(), exec_ctx)
                .expect("warm cached front-coded decode");
            assert_eq!(decoded.len(), FC_BUDGET_ENTRIES_PER_DICT);
        }
    }
    let after_warm = file_cache.dict_hot_path_stats();
    assert_eq!(
        after_warm.cold_dictionary_builds, FC_BUDGET_NUM_DICTS as u64,
        "warm pass must not trigger additional cold builds"
    );
    assert_eq!(
        after_warm.warm_dictionary_builds, 0,
        "warm pass under fitting cache must record 0 warm dictionary builds"
    );
    assert_eq!(
        after_warm.direct_decode_payload_bytes, expected_total_payload_bytes,
        "warm hits must write 0 additional payload bytes"
    );
    assert!(
        after_warm.flat_dict_hits >= (FC_BUDGET_NUM_DICTS * 2) as u64,
        "warm passes must hit ImmutableFileCache"
    );
}

/// Triggers genuine CLOCK eviction of `first_arr` and verifies that rebuilding
/// a previously cached dictionary identity increments `warm_dictionary_builds`
/// to `1`.
///
/// # Panics
///
/// Panics if extra decodes fail or `warm_dictionary_builds` does not equal `1`.
fn verify_fc_budget_clock_eviction(
    fc_cache: &crate::oracle::vortex_scan::FrontCodedDictCache,
    file_cache: &crate::storage::file_cache::ImmutableFileCache,
    tenant_id: wyrd_spec::DataTenantId,
    first_arr: &vortex::array::ArrayRef,
    expected_total_payload_bytes: u64,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let one_dict_est = usize::try_from(expected_total_payload_bytes / FC_BUDGET_NUM_DICTS as u64)
        .expect("usize")
        .saturating_add((FC_BUDGET_ENTRIES_PER_DICT + 1) * size_of::<u32>())
        .saturating_add(4096);
    file_cache.set_flat_dicts_cap_for_test(Some(one_dict_est.saturating_mul(2)));
    for extra_d in FC_BUDGET_NUM_DICTS..(FC_BUDGET_NUM_DICTS + 4) {
        let (extra_arr, _, _) = build_fc_budget_tagged_varbin(tenant_id, extra_d, exec_ctx);
        let _ = fc_cache
            .decode_front_coded(extra_arr, exec_ctx)
            .expect("decode extra dict to drive eviction");
    }
    file_cache.set_flat_dicts_cap_for_test(None);
    let _rebuilt = fc_cache
        .decode_front_coded(first_arr.clone(), exec_ctx)
        .expect("rebuild after eviction");
    assert_eq!(
        file_cache.dict_hot_path_stats().warm_dictionary_builds,
        1,
        "rebuilding a previously built identity after eviction must increment warm_dictionary_builds"
    );
}

/// Splits each [`PartitionedFile`] in `base_file_groups` into 3 contiguous
/// byte-range slices to test per-file scan coalescing.
///
/// # Panics
///
/// Panics if a file size does not fit in `i64`.
fn split_file_groups_into_thirds(base_file_groups: &[FileGroup]) -> Vec<FileGroup> {
    use datafusion::datasource::listing::FileRange;

    base_file_groups
        .iter()
        .map(|fg| {
            let mut split_files = Vec::new();
            for file in fg.files() {
                let sz = i64::try_from(file.object_meta.size).expect("i64 size");
                let cut1 = sz / 3;
                let cut2 = (sz * 2) / 3;
                for (start, end) in [(0, cut1), (cut1, cut2), (cut2, sz)] {
                    let mut slice = file.clone();
                    slice.range = Some(FileRange { start, end });
                    split_files.push(slice);
                }
            }
            FileGroup::new(split_files)
        })
        .collect()
}

/// Verifies Part 3: per-file per-pass scan reuse (`scans_built == F * P`)
/// across `W in [1..=4]` on split byte-range files, returning `(schema, session)`
/// for downstream scan-pool checks.
///
/// # Panics
///
/// Panics if execution fails, `scans_built` diverges from `F * P`, output
/// parity fails across widths, or memory pools leak.
async fn verify_fc_budget_split_range_scan_reuse() -> (SchemaRef, VortexSession) {
    use super::grouped_exec_scans_built_count;
    use crate::oracle::profile::SCANS_BUILT_METRIC;

    let num_files: usize = 4;
    let num_passes: usize = 2;
    let (store, base_file_groups, schema, scan_session) =
        build_multi_file_vortex_fixture(num_files, 2_000, 64).await;
    let split_file_groups = split_file_groups_into_thirds(&base_file_groups);
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let mut baseline_map: Option<BTreeMap<Option<String>, i64>> = None;

    for width in [1_usize, 2, 3, 4] {
        let mut total_plan_scans_built = 0_usize;
        let atomic_before = grouped_exec_scans_built_count();

        for _pass in 0..num_passes {
            let run_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let rt = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&run_pool))
                .build_arc()
                .expect("runtime");
            rt.register_object_store(url.as_ref(), Arc::clone(&store));
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(width),
                rt,
            );
            let exec = Arc::new(make_exec(
                &schema,
                split_file_groups.clone(),
                &scan_session,
                AggregateOutputMode::Single,
                None,
            ));
            let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
                .await
                .expect("collect split-range per-file scan");
            assert_eq!(run_pool.reserved(), 0, "pool must settle to 0");

            let metrics = exec.metrics().expect("metrics");
            let pass_scans = metrics
                .sum_by_name(SCANS_BUILT_METRIC)
                .map_or(0, |v| v.as_usize());
            assert_eq!(
                pass_scans, num_files,
                "each pass with W={width} must build exactly F={num_files} scans, got {pass_scans}"
            );
            total_plan_scans_built += pass_scans;

            let map = batches_to_map(&batches);
            assert_eq!(
                map.values().sum::<i64>(),
                i64::try_from(num_files * 2_000).expect("i64")
            );
            if let Some(ref expected) = baseline_map {
                assert_eq!(&map, expected, "output parity across W={width}");
            } else {
                baseline_map = Some(map);
            }
        }

        let atomic_delta = grouped_exec_scans_built_count() - atomic_before;
        assert_eq!(
            total_plan_scans_built,
            num_files * num_passes,
            "plan scans_built must equal F * P across W={width}"
        );
        assert!(
            atomic_delta >= (num_files * num_passes) as u64,
            "atomic grouped_exec_scans_built_count must track at least F * P scans"
        );
    }

    (schema, scan_session)
}

/// Writes one `>= 32 MiB` Vortex file once and shares its bytes zero-copy
/// across 18 object-store paths for intra-file parallelism saturation tests.
///
/// # Panics
///
/// Panics if Vortex encoding fails, the encoded file is smaller than 32 MiB,
/// or object-store writes fail.
async fn build_fc_budget_saturation_store()
-> (Arc<dyn ObjectStore>, SchemaRef, VortexSession, u64, usize) {
    use crate::oracle::vortex_scan::oracle_vortex_session;

    let sat_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("pad", DataType::Binary, false),
    ]));
    let sat_rows = 4_096_usize;
    let sat_k: Vec<Option<String>> = (0..sat_rows)
        .map(|r| Some(format!("sat-key-{:03}", r % 32)))
        .collect();
    let mut rng_state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut pad_backing = vec![0_u8; sat_rows * 8_400];
    for chunk in pad_backing.as_chunks_mut::<8>().0 {
        rng_state ^= rng_state << 13;
        rng_state ^= rng_state >> 7;
        rng_state ^= rng_state << 17;
        *chunk = rng_state.to_le_bytes();
    }
    let sat_pad: Vec<&[u8]> = pad_backing
        .as_chunks::<8_400>()
        .0
        .iter()
        .map(<[u8; 8_400]>::as_slice)
        .collect();
    let sat_batch = RecordBatch::try_new(
        Arc::clone(&sat_schema),
        vec![
            Arc::new(StringArray::from(sat_k)) as arrow::array::ArrayRef,
            Arc::new(arrow::array::BinaryArray::from(sat_pad)) as arrow::array::ArrayRef,
        ],
    )
    .expect("sat batch");
    let sat_session = oracle_vortex_session();
    let sat_vx_arr = sat_session
        .arrow()
        .from_arrow_record_batch(sat_batch, &sat_schema)
        .expect("sat vortex array");
    let mut sat_buf = Vec::new();
    sat_session
        .write_options()
        .write(&mut sat_buf, sat_vx_arr.to_array_stream())
        .await
        .expect("write >= 32 MiB saturation vortex file");
    assert!(
        sat_buf.len() >= 32 * 1024 * 1024,
        "saturation fixture must be >= 32 MiB so tail splitting produces 8 slices per tail file (got {} B)",
        sat_buf.len()
    );
    let sat_bytes = bytes::Bytes::from(sat_buf);
    let file_len = sat_bytes.len() as u64;
    let sat_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    for f in 0..18_usize {
        let p = ObjectPath::from(format!("sat_part_{f:02}.vortex"));
        sat_store
            .put(&p, sat_bytes.clone().into())
            .await
            .expect("put sat file");
    }
    (sat_store, sat_schema, sat_session, file_len, sat_rows)
}

/// Verifies Part 4: 18-file/16-core and 4-file/16-core intra-file parallelism
/// saturation with strictly `F` scans built and exact Top-10 count parity.
///
/// # Panics
///
/// Panics if worker saturation, scan counts, Top-10 parity, or pool settlement
/// fails.
async fn verify_fc_budget_intra_file_saturation() {
    use crate::oracle::profile::SCANS_BUILT_METRIC;

    let (sat_store, sat_schema, sat_session, sat_file_len, sat_rows) =
        build_fc_budget_saturation_store().await;
    let url = ObjectStoreUrl::parse("memory://test").expect("url");

    for (file_count, target_w) in [(18_usize, 16_usize), (4_usize, 16_usize)] {
        let fgs: Vec<FileGroup> = (0..file_count)
            .map(|f| {
                FileGroup::new(vec![PartitionedFile::new(
                    format!("sat_part_{f:02}.vortex"),
                    sat_file_len,
                )])
            })
            .collect();
        let sat_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&sat_pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), Arc::clone(&sat_store));
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(target_w),
            rt,
        );
        let hooks = DictExecTestHooks::default();
        let exec = Arc::new(
            make_exec(
                &sat_schema,
                fgs,
                &sat_session,
                AggregateOutputMode::Single,
                Some(DictTopKSpec {
                    limit: 10,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                }),
            )
            .with_test_hooks(hooks.clone()),
        );
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect saturation run");
        assert_eq!(
            hooks.spawned_workers.load(Ordering::Relaxed),
            target_w,
            "{file_count} files / {target_w} cores must saturate all {target_w} workers"
        );
        assert!(
            hooks.active_workers.load(Ordering::Relaxed) >= file_count.min(target_w),
            "{file_count} files / {target_w} cores must have multiple workers actively processing batches (active={})",
            hooks.active_workers.load(Ordering::Relaxed)
        );
        let metrics = exec.metrics().expect("metrics");
        let scans = metrics
            .sum_by_name(SCANS_BUILT_METRIC)
            .map_or(0, |v| v.as_usize());
        assert_eq!(
            scans, file_count,
            "{file_count} files / {target_w} cores must build strictly F={file_count} scans, got {scans}"
        );
        let map = batches_to_map(&batches);
        assert_eq!(map.len(), 10, "Top-10 must return 10 groups");
        let expected_per_key = i64::try_from(file_count * (sat_rows / 32)).expect("i64");
        for count in map.values() {
            assert_eq!(
                *count, expected_per_key,
                "exact count parity for {file_count}/{target_w}"
            );
        }
        assert_eq!(sat_pool.reserved(), 0, "pool must settle to 0");
    }
}

/// Verifies Part 5a: cross-group contiguous slices coalesce into 1 slot,
/// disconnected byte ranges remain 2 separate slots, and a tiny pool refuses
/// `SharedFileScanPool::try_new_reserved` pre-admission cleanly.
///
/// # Panics
///
/// Panics if pre-admission refusal, slot coalescing, or pool settlement fails.
fn verify_fc_budget_shared_scan_pool_coalescing(
    schema: &SchemaRef,
    scan_session: &VortexSession,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::datasource::listing::FileRange;

    use super::SharedFileScanPool;

    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let mut f_cross_0 = PartitionedFile::new("cross_group.vortex", 4_000);
    f_cross_0.range = Some(FileRange {
        start: 0,
        end: 2_000,
    });
    let mut f_cross_1 = PartitionedFile::new("cross_group.vortex", 4_000);
    f_cross_1.range = Some(FileRange {
        start: 2_000,
        end: 4_000,
    });
    let mut f_disc_0 = PartitionedFile::new("disconnected.vortex", 4_000);
    f_disc_0.range = Some(FileRange {
        start: 0,
        end: 1_000,
    });
    let mut f_disc_1 = PartitionedFile::new("disconnected.vortex", 4_000);
    f_disc_1.range = Some(FileRange {
        start: 2_000,
        end: 4_000,
    });
    let range_cfg = FileScanConfigBuilder::new(
        url,
        Arc::new(VortexSource::new(
            Arc::clone(schema).into(),
            scan_session.clone(),
        )) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![
        FileGroup::new(vec![f_cross_0, f_disc_0]),
        FileGroup::new(vec![f_cross_1, f_disc_1]),
    ])
    .build();
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut tiny_res = FusedReservation::new("SharedFileScanPool[tiny]", &tiny_pool);
    assert!(
        matches!(
            SharedFileScanPool::try_new_reserved(&range_cfg, &mut tiny_res),
            Err(DataFusionError::ResourcesExhausted(_))
        ),
        "tight pool must refuse SharedFileScanPool pre-admission"
    );
    drop(tiny_res);
    assert_eq!(tiny_pool.reserved(), 0);

    let mut pool_res = FusedReservation::new("SharedFileScanPool[test]", pool);
    let scan_pool = SharedFileScanPool::try_new_reserved(&range_cfg, &mut pool_res)
        .expect("reserve shared scan pool");
    assert_eq!(
        scan_pool.slot_count(),
        3,
        "1 cross-group coalesced slot + 2 disconnected slots must equal 3 total slots"
    );
    drop(scan_pool);
    drop(pool_res);
}

/// Runs partition ingestion, candidate extraction, and late survivor reduction
/// over a single worker's `CompactFingerprintCollector` partitions, returning
/// `(emitted_batch, output_reservation)`.
///
/// # Panics
///
/// Panics if partition ingestion, candidate extraction, reservation syncing,
/// or reduction fails.
fn reduce_fc_budget_collector_parts(
    parts: Vec<super::super::dictionary::countwalk::CompactPartitionBlocks>,
    regs: &[CompactWorkerRegistry],
    top_k: DictTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> (RecordBatch, FusedReservation) {
    use super::super::dictionary::countwalk::{CompactCandidateExtractCtx, CompactHashBucketTable};

    let aggs = vec![DictGroupAggKind::CountStar];
    let mut bucket_table = CompactHashBucketTable::new();
    let mut tbl_res = FusedReservation::new("fc_budget_tbl", pool);
    let mut combined_cands = Vec::new();
    let mut combined_cands_res = FusedReservation::new("fc_budget_cands", pool);
    for part_blocks in parts {
        if part_blocks.is_empty() {
            continue;
        }
        let chunks = vec![(0_u32, part_blocks)];
        bucket_table
            .ingest_partition(&chunks, &mut tbl_res, 0, None)
            .expect("ingest compact partition");
        let (mut c, c_res) = bucket_table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: regs,
                spec: top_k,
                global_floor: None,
                cancel: None,
                pool,
                exec_ctx: Some(exec_ctx),
                render_metrics: None,
            })
            .expect("extract compact partition");
        combined_cands.append(&mut c);
        combined_cands_res
            .sync_exact(compact_candidates_allocated_bytes(&combined_cands))
            .expect("sync compact cands");
        drop(c_res);
        drop(chunks);
    }
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
    ]));
    let mut emit_res = FusedReservation::new("fc_budget_out", pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        combined_cands,
        combined_cands_res,
        CompactLateReduceCtx {
            workers: regs,
            opts: &CompactEmitOpts {
                total_null_count: 0,
                has_null_group: false,
                aggs: &aggs,
                top_k,
                output_schema: &out_schema,
                key_output_type: &DataType::Utf8,
            },
            exec_ctx: Some(exec_ctx),
            cancel: None,
            pool,
            render_metrics: None,
        },
        &mut emit_res,
    )
    .expect("reduce compact top-k batch");
    drop(bucket_table);
    drop(tbl_res);
    (batch, emit_res)
}

/// Builds a synthetic fingerprint dictionary with deliberate 64-bit hash
/// collisions and distinct 128-bit fingerprints plus a matching code counter
/// (`code 0` x 7, `code 1` x 5).
///
/// # Panics
///
/// Panics if tile counting fails.
fn build_fc_budget_colliding_entry_and_counter(
    fixture_arr: &vortex::array::ArrayRef,
) -> (
    Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
    super::super::dictionary::front_light::SliceCodeCounter,
) {
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    use super::super::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
    use crate::storage::file_cache::DictFingerprintTable;

    let forced_lo = 0xDEAD_BEEF_CAFE_BABE_u64;
    let mut colliding_fps: Vec<[u64; 2]> = (0..FC_BUDGET_ENTRIES_PER_DICT)
        .map(|i| [forced_lo, 0x0123_4567_89AB_0000_u64 ^ (i as u64)])
        .collect();
    colliding_fps[0] = [forced_lo, 0x1111_2222_3333_4444_u64];
    colliding_fps[1] = [forced_lo, 0x5555_6666_7777_8888_u64];
    let colliding_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
        DictFingerprintTable {
            fingerprints: colliding_fps.into_boxed_slice(),
            validity: None,
        },
        fixture_arr.clone(),
    ));
    let mut coll_counter = SliceCodeCounter::default();
    coll_counter.prepare_for_dict(FC_BUDGET_ENTRIES_PER_DICT);
    coll_counter
        .consume_tile(PrimitiveTile {
            values: &[0_u32, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1],
            validity: TileValidity::AllValid,
        })
        .expect("count colliding codes");
    (colliding_entry, coll_counter)
}

/// Verifies Part 5b: deliberate 64-bit partition-hash collisions are separated
/// by 128-bit fingerprint identity and a tight pool refuses
/// `CompactFingerprintCollector` partition block allocation cleanly.
///
/// # Panics
///
/// Panics if tight-pool refusal fails or distinct colliding keys do not keep
/// exact separate counts.
fn verify_fc_budget_forced_fp_collision(
    fixture_arr: &vortex::array::ArrayRef,
    fixture_strs: &[String],
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use super::super::dictionary::countwalk::CompactFingerprintCollector;

    let aggs = vec![DictGroupAggKind::CountStar];
    let (colliding_entry, coll_counter) = build_fc_budget_colliding_entry_and_counter(fixture_arr);
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut tiny_collector = CompactFingerprintCollector::new(&aggs, 1);
    let mut tiny_col_res = FusedReservation::new("fp_tight", &tiny_pool);
    assert!(
        matches!(
            tiny_collector.consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(Arc::clone(&colliding_entry)),
                &coll_counter,
                None,
                Some((&mut tiny_col_res, 0)),
            ),
            Err(DataFusionError::ResourcesExhausted(_))
        ),
        "tight pool must refuse CompactFingerprintCollector partition block allocation"
    );
    drop(tiny_col_res);
    drop(tiny_collector);
    assert_eq!(tiny_pool.reserved(), 0);

    let mut coll_collector = CompactFingerprintCollector::new(&aggs, 1);
    let mut coll_col_res = FusedReservation::new("fp_coll_test", pool);
    coll_collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&colliding_entry)),
            &coll_counter,
            None,
            Some((&mut coll_col_res, 0)),
        )
        .expect("consume colliding fingerprint codes");
    let (coll_reg, coll_parts, _, _) = coll_collector.into_parts();
    let coll_regs = vec![coll_reg];
    let coll_spec = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let (coll_batch, coll_out_res) =
        reduce_fc_budget_collector_parts(coll_parts, &coll_regs, coll_spec, pool, exec_ctx);
    assert_eq!(
        coll_batch.num_rows(),
        2,
        "deliberate 128-bit fingerprint collision must keep distinct keys strictly separate"
    );
    let coll_k = coll_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8");
    let coll_c = coll_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64");
    let coll_map: HashMap<Vec<u8>, u64> = (0..coll_batch.num_rows())
        .map(|i| {
            (
                coll_k.value(i).as_bytes().to_vec(),
                u64::try_from(coll_c.value(i)).expect("non-negative count"),
            )
        })
        .collect();
    assert_eq!(coll_map.get(fixture_strs[0].as_bytes()), Some(&7));
    assert_eq!(coll_map.get(fixture_strs[1].as_bytes()), Some(&5));
    drop(coll_batch);
    drop(coll_out_res);
    drop(coll_col_res);
    drop(coll_regs);
    drop(colliding_entry);
}

/// Verifies Part 5c: unified mixed-route Top-K combining Arrow fallback and
/// `FrontCodedFingerprints` across 4 radix partitions so equal strings land in
/// the same partition and combine seamlessly.
///
/// # Panics
///
/// Panics if ingestion, fallback finalization, reduction, or Top-2 parity
/// fails.
fn verify_fc_budget_unified_mixed_route_top_k(
    fc_cache: &crate::oracle::vortex_scan::FrontCodedDictCache,
    fixture_arr: &vortex::array::ArrayRef,
    fixture_strs: &[String],
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    use super::super::dictionary::countwalk::CompactFingerprintCollector;
    use super::super::dictionary::front_light::SliceCodeCounter;

    let aggs = vec![DictGroupAggKind::CountStar];
    let coll_entry = fc_cache
        .decode_front_coded_fingerprints_sync(fixture_arr, exec_ctx)
        .expect("fp entry for mixed test");
    let mut gen_strs: Vec<&str> = Vec::with_capacity(20);
    gen_strs.extend(std::iter::repeat_n(fixture_strs[0].as_str(), 9));
    gen_strs.extend(std::iter::repeat_n(fixture_strs[1].as_str(), 8));
    gen_strs.extend(std::iter::repeat_n(fixture_strs[2].as_str(), 3));
    let gen_col: arrow::array::ArrayRef = Arc::new(StringArray::from(gen_strs));
    let mut mixed_collector = CompactFingerprintCollector::new(&aggs, 4);
    let mut mixed_res = FusedReservation::new("gen_mixed_test", pool);
    let key_field = Arc::new(Field::new("k", DataType::Utf8, true));
    let flush_ctx = super::DictFlushCtx {
        source_field: &key_field,
        key_expr: None,
        work_diag: None,
        cancel: None,
    };
    mixed_collector
        .consume_fallback_arrow_with_reservation(
            &gen_col,
            None,
            &flush_ctx,
            Some((&mut mixed_res, 0)),
        )
        .expect("ingest generic arrow counts");
    let mut fp_counter = SliceCodeCounter::default();
    fp_counter.prepare_for_dict(FC_BUDGET_ENTRIES_PER_DICT);
    fp_counter
        .consume_tile(PrimitiveTile {
            values: &[2_u32; 10],
            validity: TileValidity::AllValid,
        })
        .expect("count fp k2");
    mixed_collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&coll_entry)),
            &fp_counter,
            None,
            Some((&mut mixed_res, 0)),
        )
        .expect("ingest fp k2 counts");
    mixed_collector
        .finalize_fallback_into_partitions(&mut mixed_res)
        .expect("finalize mixed partitions");
    let (mixed_reg, mixed_parts, _, _) = mixed_collector.into_parts();
    let mixed_regs = vec![mixed_reg];
    let mixed_top_k = DictTopKSpec {
        limit: 2,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let (mixed_batch, emit_res) =
        reduce_fc_budget_collector_parts(mixed_parts, &mixed_regs, mixed_top_k, pool, exec_ctx);
    let mixed_map = batches_to_map(&[mixed_batch]);
    assert_eq!(mixed_map.len(), 2, "Top-2 must emit exactly 2 winners");
    assert_eq!(
        mixed_map.get(&Some(fixture_strs[2].clone())),
        Some(&13),
        "k2 (3 arrow fallback + 10 fp-only = 13) must combine in the same partition and win #1"
    );
    assert_eq!(
        mixed_map.get(&Some(fixture_strs[0].clone())),
        Some(&9),
        "k0 (9 arrow fallback) must place #2"
    );
    drop(emit_res);
    drop(mixed_res);
    drop(mixed_regs);
    drop(coll_entry);
}

/// Wave R1 realistic-scale acceptance test covering:
/// 1. `D` immutable front-coded `VarBin` dictionary identities under a
///    fitting [`ImmutableFileCache`]: `cold_dictionary_builds == D`,
///    `warm_dictionary_builds == 0` (plus an eviction sub-check proving
///    `warm_dictionary_builds == 1` on rebuild), and zero `VarBinViewArray`
///    staging copies (`staged_varbinview_copies == 0`).
/// 2. Direct single-pass front-coded decode writes exact expanded payload
///    bytes (`direct_decode_payload_bytes`) and `(entries + 1) * 4` offset
///    bytes (`direct_decode_offset_bytes`) with exact byte parity, while
///    the separated 16 B/code fingerprint-only route builds exact 128-bit
///    fingerprints with governed `MemoryReservation` retention, deferred
///    single-block byte resolution, and zero full string expansion.
/// 3. Per-file per-pass scan reuse in [`FusedDictGroupExec`] with full
///    intra-file parallelism: `scans_built == F * P` across `W in [1..=4]`
///    on split byte-range files, plus 18-file/16-core (`spawned_workers ==
///    16`, `scans_built == 18`) and 4-file/16-core (`spawned_workers == 16`,
///    `scans_built == 4`) saturation proofs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_front_coded_direct_decode_and_scan_reuse_budget() {
    use std::sync::RwLock;

    use vortex::array::VortexSessionExecute as _;

    use crate::oracle::vortex_scan::{
        FrontCodedDictCache, VortexAttemptContext, oracle_vortex_session,
    };
    use crate::storage::file_cache::ImmutableFileCache;
    use wyrd_spec::DataTenantId;

    let tenant_id = DataTenantId::new_v7();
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

    let mut fixtures = Vec::with_capacity(FC_BUDGET_NUM_DICTS);
    let mut expected_total_payload_bytes = 0_u64;
    for d in 0..FC_BUDGET_NUM_DICTS {
        let (arr, strs, payload_bytes) = build_fc_budget_tagged_varbin(tenant_id, d, &mut exec_ctx);
        expected_total_payload_bytes += u64::try_from(payload_bytes).expect("u64");
        fixtures.push((arr, strs));
    }

    verify_fc_budget_fingerprint_only_route(
        &fc_cache,
        &file_cache,
        &fixtures,
        &pool,
        &mut exec_ctx,
    );
    verify_fc_budget_cold_decode(
        &fc_cache,
        &file_cache,
        &fixtures,
        expected_total_payload_bytes,
        &mut exec_ctx,
    );
    verify_fc_budget_warm_decode(
        &fc_cache,
        &file_cache,
        &fixtures,
        expected_total_payload_bytes,
        &mut exec_ctx,
    );
    verify_fc_budget_clock_eviction(
        &fc_cache,
        &file_cache,
        tenant_id,
        &fixtures[0].0,
        expected_total_payload_bytes,
        &mut exec_ctx,
    );

    let (schema, scan_session) = verify_fc_budget_split_range_scan_reuse().await;
    verify_fc_budget_intra_file_saturation().await;
    verify_fc_budget_shared_scan_pool_coalescing(&schema, &scan_session, &pool);
    verify_fc_budget_forced_fp_collision(&fixtures[0].0, &fixtures[0].1, &pool, &mut exec_ctx);
    verify_fc_budget_unified_mixed_route_top_k(
        &fc_cache,
        &fixtures[0].0,
        &fixtures[0].1,
        &pool,
        &mut exec_ctx,
    );

    assert_eq!(pool.reserved(), 0);
}
