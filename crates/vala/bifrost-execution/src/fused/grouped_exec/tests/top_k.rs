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
/// Panics if Arrow batch creation, Vortex writing, or in-memory object-store puts fail.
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
        let vx_arr = session.arrow().from_arrow_record_batch(rb, &schema).expect("from arrow");
        let mut buf = Vec::new();
        session.write_options().write(&mut buf, vx_arr.to_array_stream()).await.expect("write vortex");
        let len = u64::try_from(buf.len()).expect("len");
        let path = ObjectPath::from(format!("compact_q34_q13_{file_idx}.vortex"));
        store.put(&path, buf.into()).await.expect("put");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(path.as_ref(), len)]));
    }
    (store, file_groups, schema, session, expected_all, expected_non_empty)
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
        let ones = b.column(0).as_any().downcast_ref::<Int32Array>().expect("i32");
        let urls = b.column(1).as_any().downcast_ref::<StringArray>().expect("utf8");
        let cnts = b.column(2).as_any().downcast_ref::<Int64Array>().expect("i64");
        for i in 0..b.num_rows() {
            q34_actual.push((ones.value(i), (!urls.is_null(i)).then(|| urls.value(i).to_owned()), cnts.value(i)));
        }
    }
    q34_actual
}

/// Verifies the Q34 query shape (`ProjectionExec(1, url, c)` -> `SortExec(c DESC, url ASC,
/// fetch=5)`) over `FusedDictGroupExec` with `DictTopKSpec(limit=5)`.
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

    let top_k = DictTopKSpec { limit: 5, count_agg_idx: 0, key_tie_break: Some((false, false)) };
    let q34_dict_exec: Arc<dyn ExecutionPlan> = Arc::new(make_exec(schema, file_groups, session, AggregateOutputMode::Single, Some(top_k)));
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
    let q34_batches = collect(q34_sort, ctx.task_ctx()).await.expect("collect q34");
    let q34_actual = extract_q34_actual_rows(&q34_batches);
    let mut q34_expected: Vec<(i32, Option<String>, i64)> = expected_all.into_iter().map(|(k, c)| (1_i32, k, c)).collect();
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

    let top_k = DictTopKSpec { limit: 5, count_agg_idx: 0, key_tie_break: Some((false, false)) };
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
    let q13_batches = collect(q13_exec, ctx.task_ctx()).await.expect("collect q13");
    let mut q13_actual: Vec<(String, i64)> = Vec::new();
    for b in &q13_batches {
        let urls = b.column(0).as_any().downcast_ref::<StringArray>().expect("utf8");
        let cnts = b.column(1).as_any().downcast_ref::<Int64Array>().expect("i64");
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

/// End-to-end verification of the compact fingerprint-count Top-K fast path on Q34 (`SELECT 1, url,
/// COUNT(*) AS c ... GROUP BY 1, url ORDER BY c DESC LIMIT 5`) and Q13 (`SELECT url, COUNT(*) AS c
/// ... WHERE url <> '' GROUP BY url ORDER BY c DESC LIMIT 5`) shapes across multiple Vortex files
/// with duplicate dictionary strings, empty strings, and NULLs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_fingerprint_top_k_q34_constant_projection_and_q13_not_empty_filter() {
    let (store, file_groups, schema, session, expected_all, expected_non_empty) =
        build_q34_q13_vortex_fixture().await;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime = RuntimeEnvBuilder::new().with_memory_pool(Arc::clone(&pool)).build_arc().expect("runtime");
    runtime.register_object_store(ObjectStoreUrl::parse("memory://test/").expect("url").as_ref(), Arc::clone(&store));
    let ctx = SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), runtime);
    verify_q34_constant_projection_top_k(&schema, file_groups.clone(), &session, &ctx, expected_all).await;
    verify_q13_not_empty_filter_top_k(&schema, file_groups, &session, &ctx, expected_non_empty).await;
    assert_eq!(pool.reserved(), 0);
}

/// Builds 4 Vortex files and corresponding in-memory batches over diverse
/// referer strings (empty, HTTP/HTTPS with and without `www.`, UTF-8, plain
/// text, embedded newline, and `NULL`) for the Q28 SQL parity test.
///
/// # Panics
///
/// Panics if Arrow batch construction, Vortex encoding, or object-store writes fail.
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

/// Builds the Q28 [`FusedDictGroupExec`] with pushed `referer <> ''` and native `REGEXP_REPLACE`
/// host extraction plus `AVG(LENGTH(referer))`, `COUNT(*)`, and `MIN(referer)`.
///
/// # Panics
///
/// Panics if filter pushdown fails or the updated source is not a [`VortexSource`].
fn build_q28_fused_plan(
    schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    vx_session: &VortexSession,
) -> FusedDictGroupExec {
    use datafusion::functions::regex::regexp_replace;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    use crate::fused::dictionary::countwalk::LengthMetric;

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
    FusedDictGroupExec::from_spec(FusedDictGroupSpec {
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
    })
}

fn build_q28_fused_exec(
    schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    vx_session: &VortexSession,
) -> Arc<dyn ExecutionPlan> {
    Arc::new(build_q28_fused_plan(schema, file_groups, vx_session))
}

/// Collects Q28 `(host -> (avg_len, count, min_referer))` rows from Arrow
/// batches supporting either `Utf8` or `Utf8View` string columns.
///
/// # Panics
///
/// Panics if column types do not match `(Utf8/Utf8View, Float64, Int64, Utf8/Utf8View)`.
fn collect_q28_result_map(batches: &[RecordBatch]) -> HashMap<String, (f64, i64, String)> {
    use arrow::array::Float64Array;

    let text = |col: &arrow::array::ArrayRef| arrow::compute::cast(col, &DataType::Utf8).expect("utf8");
    let mut out = HashMap::new();
    for b in batches {
        let (k, mn) = (text(b.column(0)), text(b.column(3)));
        let (k, mn) = (k.as_any().downcast_ref::<StringArray>().expect("k"), mn.as_any().downcast_ref::<StringArray>().expect("mn"));
        let l = b.column(1).as_any().downcast_ref::<Float64Array>().expect("f64");
        let c = b.column(2).as_any().downcast_ref::<Int64Array>().expect("i64");
        for i in 0..b.num_rows() {
            out.insert(k.value(i).to_owned(), (l.value(i), c.value(i), mn.value(i).to_owned()));
        }
    }
    out
}

/// Opens a session charging `pool` with `store` registered at `memory://q28/`.
fn q28_session(store: &Arc<InMemory>, pool: &Arc<dyn MemoryPool>, partitions: usize) -> SessionContext {
    let runtime = RuntimeEnvBuilder::new().with_memory_pool(Arc::clone(pool)).build_arc().expect("rt");
    let url = ObjectStoreUrl::parse("memory://q28/").expect("url");
    runtime.register_object_store(url.as_ref(), Arc::clone(store) as Arc<dyn ObjectStore>);
    SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(partitions), runtime)
}

/// Runs the Q28 shape through vanilla DataFusion SQL over `batches` registered as `hits`.
async fn q28_datafusion_reference(ctx: &SessionContext, schema: &SchemaRef, batches: Vec<RecordBatch>) -> HashMap<String, (f64, i64, String)> {
    use datafusion::datasource::memory::MemTable;

    let mem = MemTable::try_new(Arc::clone(schema), vec![batches]).expect("mem");
    ctx.register_table("hits", Arc::new(mem)).expect("register");
    let sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
               AVG(LENGTH(referer)) AS l, COUNT(*) AS c, MIN(referer) AS mn FROM hits WHERE referer <> '' GROUP BY 1";
    collect_q28_result_map(&ctx.sql(sql).await.expect("sql").collect().await.expect("collect sql"))
}

/// Asserts `actual` matches DataFusion's `expected` groups: exact counts and `MIN`, `AVG` within `1e-9`.
fn assert_q28_parity(actual: &HashMap<String, (f64, i64, String)>, expected: &HashMap<String, (f64, i64, String)>) {
    assert_eq!(actual.len(), expected.len(), "group sets differ");
    for (k, (el, ec, emn)) in expected {
        let (al, ac, amn) = actual.get(k).unwrap_or_else(|| panic!("missing key {k:?}"));
        assert_eq!((ac, amn), (ec, emn), "count/min mismatch for {k:?}");
        assert!((al - el).abs() < 1e-9, "avg length mismatch for {k:?}: {al} vs {el}");
    }
}

/// End-to-end SQL parity test for the Q28 query shape (`REGEXP_REPLACE(referer,
/// '^https?://(?:www\.)?([^/]+)/.*$', '\1')` + `AVG(LENGTH(referer))` + `COUNT(*)` + `MIN(referer)`
/// with `WHERE referer <> ''`) over multi-file dictionary-encoded Vortex files, verifying exact
/// parity against vanilla DataFusion SQL and `pool.reserved() == 0`.
#[tokio::test]
async fn q28_native_regexp_replace_host_and_avg_length_sql_parity() {
    let (store, file_groups, all_batches, schema, vx_session) = build_q28_vortex_fixture().await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = q28_session(&store, &pool, 4);
    let expected = q28_datafusion_reference(&ctx, &schema, all_batches).await;
    let exec = build_q28_fused_exec(&schema, file_groups, &vx_session);
    let fused_batches = collect(exec, ctx.task_ctx()).await.expect("collect fused");
    assert_q28_parity(&collect_q28_result_map(&fused_batches), &expected);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a front-coded `VarBinArray` tagged with a deterministic `SegmentExternalOwner` identity
/// for `dict_idx`, returning `(array, expected_strings, expected_payload_bytes)`.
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
/// Panics if any fingerprint, hash, or deferred byte-resolution assertion fails.
fn assert_fc_budget_fp_entry_parity(
    dict_idx: usize,
    fp: &crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry,
    expected_strs: &[String],
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use crate::storage::dictionary::key::fp128_bytes;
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
/// Panics if fingerprint decoding, deferred resolution, stats, or reservation settlement fails.
fn verify_fc_budget_fingerprint_only_route(
    fc_cache: &crate::vortex_scan::FrontCodedDictCache,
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
/// Panics if front-coded decoding, byte parity, or hot-path stat assertions fail.
fn verify_fc_budget_cold_decode(
    fc_cache: &crate::vortex_scan::FrontCodedDictCache,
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
    fc_cache: &crate::vortex_scan::FrontCodedDictCache,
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

/// Triggers genuine CLOCK eviction of `first_arr` and verifies that rebuilding a previously cached
/// dictionary identity increments `warm_dictionary_builds` to `1`.
///
/// # Panics
///
/// Panics if extra decodes fail or `warm_dictionary_builds` does not equal `1`.
fn verify_fc_budget_clock_eviction(
    fc_cache: &crate::vortex_scan::FrontCodedDictCache,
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

/// Verifies Part 3: per-file per-pass scan reuse (`scans_built == F * P`) across `W in [1..=4]` on
/// split byte-range files, returning `(schema, session)` for downstream scan-pool checks.
///
/// # Panics
///
/// Panics if execution fails, `scans_built` diverges from `F * P`, output
/// parity fails across widths, or memory pools leak.
async fn verify_fc_budget_split_range_scan_reuse() -> (SchemaRef, VortexSession) {
    use super::grouped_exec_scans_built_count;
    use crate::diagnostics::SCANS_BUILT_METRIC;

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
    use crate::vortex_scan::oracle_vortex_session;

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
/// Panics if worker saturation, scan counts, Top-10 parity, or pool settlement fails.
async fn verify_fc_budget_intra_file_saturation() {
    use crate::diagnostics::SCANS_BUILT_METRIC;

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
                Some(DictTopKSpec { limit: 10, count_agg_idx: 0, key_tie_break: Some((false, false)) }),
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
            assert_eq!(*count, expected_per_key, "exact count parity for {file_count}/{target_w}");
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
    f_cross_0.range = Some(FileRange { start: 0, end: 2_000 });
    let mut f_cross_1 = PartitionedFile::new("cross_group.vortex", 4_000);
    f_cross_1.range = Some(FileRange { start: 2_000, end: 4_000 });
    let mut f_disc_0 = PartitionedFile::new("disconnected.vortex", 4_000);
    f_disc_0.range = Some(FileRange { start: 0, end: 1_000 });
    let mut f_disc_1 = PartitionedFile::new("disconnected.vortex", 4_000);
    f_disc_1.range = Some(FileRange { start: 2_000, end: 4_000 });
    let range_cfg = FileScanConfigBuilder::new(
        url,
        Arc::new(VortexSource::new(
            Arc::clone(schema).into(),
            scan_session.clone(),
        )) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![f_cross_0, f_disc_0]), FileGroup::new(vec![f_cross_1, f_disc_1])])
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

/// Runs `OwnerFold` across `num_parts` partitions of `store` and emits Top-K
/// via `reduce_and_emit_engine_top_k`.
fn fold_and_emit_engine_top_k_for_test(
    store: &crate::engine::block_store::BlockStore,
    parts: Vec<Option<super::RetainedPartSource>>,
    layout: Arc<super::EngineCountLayout>,
    num_parts: usize,
    top_k: DictTopKSpec,
    pool: &Arc<dyn MemoryPool>,
) -> RecordBatch {
    use std::sync::atomic::AtomicUsize;

    use crate::engine::FoldDesc;
    use crate::engine::key::CodeRepresentative;
    use crate::engine::owner::{OwnerFold, PartitionInput as _};
    use crate::engine::region::{
        GroupKeyKind, OwnerPlan, OwnerRegion, RUN_OFF, ResultForm,
    };

    let dummy_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Utf8, true)]));
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&dummy_schema)),
        VortexSession::empty(),
    ));
    let spec = Arc::new(FusedDictGroupSpec {
        file_scan_config: datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
            Arc::clone(&source) as Arc<_>,
        )
        .build(),
        vortex_source: source,
        source_scan_col: 0,
        source_field: Arc::new(Field::new("k", DataType::Utf8, true)),
        key_expr: None,
        key_output_type: DataType::Utf8,
        output_mode: AggregateOutputMode::Single,
        aggs: vec![DictGroupAggKind::CountStar],
        output_schema: Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("cnt", DataType::Int64, false),
        ])),
        has_filter: false,
    });
    let mut candidates = Vec::new();
    let count_off = layout.desc.slots[layout.count_slot].offset;
    let rep_off = layout.desc.slots[layout.rep_slot].offset;
    let rw = layout.desc.words;
    let cancel = tokio_util::sync::CancellationToken::new();
    let pbits = u8::try_from(num_parts.trailing_zeros()).expect("pbits");

    for part in 0..num_parts {
        let p32 = u32::try_from(part).expect("u32");
        let est = store.estimated_records(p32);
        if est == 0 {
            continue;
        }
        let plan = OwnerPlan {
            fold: FoldDesc::ordinary(layout.desc.clone()),
            group_key: GroupKeyKind::Bytes,
            groups: est.max(64),
            rows: None,
            pbits,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: Some(crate::engine::topk::KeyTieCmp::uniform(
                crate::engine::topk::KeyWordOrder::Fingerprint128,
                Some(2),
            )),
        };
        let bytes = plan.min_bytes().expect("min bytes").max(64 << 10);
        let region_res = FusedReservation::new("fc_test_owner", pool);
        let region = OwnerRegion::try_open(region_res, bytes, &plan).expect("open region");
        let mut fold = OwnerFold::try_open(plan, region, cancel.clone()).expect("open fold");
        fold.fold_partition(p32, store).expect("fold partition");
        let owned = fold.finish().expect("finish fold");
        let words = owned.words();
        let total_bytes = usize::try_from(words[3]).expect("usize");
        if total_bytes > 0 {
            for rec in words[RUN_OFF / 8..(RUN_OFF + total_bytes) / 8].chunks_exact(rw) {
                candidates.push(super::EngineCandidateRow {
                    is_null: rec[2] != 0,
                    count_star: rec[count_off],
                    count_nonnull: rec[count_off],
                    sort_cnt: rec[count_off],
                    rep: CodeRepresentative::from_word(rec[rep_off]),
                    resolved_bytes: None,
                });
            }
        }
    }

    let merge_shared = super::EngineMergeShared {
        stores: Vec::new(),
        parts_by_id: parts,
        layout,
        spec,
        pbits: super::FRONT_LIGHT_PBITS,
        top_k: Some(top_k),
        global_floor: None,
        next_part: AtomicUsize::new(0),
        cancel: cancel.clone(),
        cancel_flag: crate::engine::topk::CancelFlag::new(cancel),
        pool: Arc::clone(pool),
        work_diag: None,
        render_metrics: None,
    };
    let retained = super::reduce_and_emit_engine_top_k(candidates, &merge_shared, top_k, pool)
        .expect("emit engine top-k");
    retained.into_batches().into_iter().next().expect("batch")
}

/// Builds a single-string [`EngineCountLayout`] for `FrontCoded` Top-K unit tests.
fn dummy_front_coded_layout(top_k: DictTopKSpec) -> Arc<super::EngineCountLayout> {
    let dummy_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Utf8, true)]));
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&dummy_schema)),
        VortexSession::empty(),
    ));
    let dummy_spec = FusedDictGroupSpec {
        file_scan_config: datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
            Arc::clone(&source) as Arc<_>,
        )
        .build(),
        vortex_source: source,
        source_scan_col: 0,
        source_field: Arc::new(Field::new("k", DataType::Utf8, true)),
        key_expr: None,
        key_output_type: DataType::Utf8,
        output_mode: AggregateOutputMode::Single,
        aggs: vec![DictGroupAggKind::CountStar],
        output_schema: Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("cnt", DataType::Int64, false),
        ])),
        has_filter: false,
    };
    Arc::new(super::EngineCountLayout::try_new(&dummy_spec, Some(top_k), None).expect("layout"))
}

/// Builds a synthetic colliding-64-bit-hash fingerprint dictionary (`code 0` x 7,
/// `code 1` x 5) and feeds it through [`FrontLight`] + `T1` + `BlockStore`.
fn verify_fc_budget_forced_fp_collision(
    fixture_arr: &vortex::array::ArrayRef,
    fixture_strs: &[String],
    pool: &Arc<dyn MemoryPool>,
    _exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::encodings::fastlanes::TileValidity;

    use crate::engine::block_store::BlockStore;
    use crate::engine::front_light::{
        CodeFingerprints, CodeKeyWindow, CodeWindow, DictEntryValidity, FrontDecision, FrontLight,
    };
    use crate::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
    use crate::storage::file_cache::DictFingerprintTable;

    let forced_lo = 0xDEAD_BEEF_CAFE_BABE_u64;
    let mut colliding_fps: Vec<[u64; 2]> = (0..FC_BUDGET_ENTRIES_PER_DICT)
        .map(|i| [forced_lo, 0x0123_4567_89AB_0000_u64 ^ (i as u64)])
        .collect();
    colliding_fps[0] = [forced_lo, 0x1111_2222_3333_4444_u64];
    colliding_fps[1] = [forced_lo, 0x5555_6666_7777_8888_u64];
    let fps_arc: Arc<[[u64; 2]]> = Arc::from(colliding_fps.clone());
    let colliding_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
        DictFingerprintTable { fingerprints: colliding_fps.into_boxed_slice(), validity: None },
        fixture_arr.clone(),
    ));
    let tk = DictTopKSpec { limit: 10, count_agg_idx: 0, key_tie_break: Some((false, false)) };
    let layout = dummy_front_coded_layout(tk);

    let codes = [0_u32, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1];
    let kw = CodeKeyWindow {
        codes: &codes,
        validity: TileValidity::AllValid,
        dict_len: FC_BUDGET_ENTRIES_PER_DICT,
        dict_id: 1,
        dict_validity: DictEntryValidity::AllValid,
        fingerprints: CodeFingerprints::ArcSlice(Arc::clone(&fps_arc)),
    };
    let t1_plan = T1Plan { machine: MachineFacts::reference(), pinned_partition_bits: Some(3), ..T1Plan::default() };
    let mut t1_buf = vec![0_u64; 8_192];
    let mut front_buf = vec![0_u64; FC_BUDGET_ENTRIES_PER_DICT.max(4_096) * 2];

    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    {
        let tiny_res = FusedReservation::new("fp_tight", &tiny_pool);
        let mut tiny_store = BlockStore::new(8, layout.desc.words, tiny_res).expect("tiny store");
        let mut tiny_t1 = T1::try_open(&mut t1_buf, &layout.desc, t1_plan).expect("t1");
        let mut fl = FrontLight::try_open(&mut front_buf, layout.front_plan.clone()).expect("fl");
        let win = CodeWindow {
            part_id: 0,
            claim_rows: 12,
            window_rows: 12,
            bounds: 0..12,
            selection: None,
            keys: std::slice::from_ref(&kw),
        };
        assert_eq!(fl.consume(win, &mut tiny_t1, &mut tiny_store).expect("declined"), FrontDecision::Declined);
    }
    assert_eq!(tiny_pool.reserved(), 0);

    let mut store = BlockStore::new(8, layout.desc.words, FusedReservation::new("fp_coll", pool))
        .expect("store");
    let mut t1 = T1::try_open(&mut t1_buf, &layout.desc, t1_plan).expect("t1");
    let mut fl = FrontLight::try_open(&mut front_buf, layout.front_plan.clone()).expect("fl");
    let win = CodeWindow {
        part_id: 0,
        claim_rows: FC_BUDGET_ENTRIES_PER_DICT as u64,
        window_rows: 12,
        bounds: 0..12,
        selection: None,
        keys: std::slice::from_ref(&kw),
    };
    assert_eq!(fl.consume(win, &mut t1, &mut store).expect("consume"), FrontDecision::Consumed);
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");

    let parts = vec![Some(super::RetainedPartSource::Dict(
        DictValuesSlice::FrontCodedFingerprints(colliding_entry),
    ))];
    let coll_batch = fold_and_emit_engine_top_k_for_test(&store, parts, layout, 8, tk, pool);
    let coll_map = batches_to_map(&[coll_batch]);
    assert_eq!(coll_map.len(), 2);
    assert_eq!(coll_map.get(&Some(fixture_strs[0].clone())), Some(&7));
    assert_eq!(coll_map.get(&Some(fixture_strs[1].clone())), Some(&5));
}

/// Verifies Part 5c: unified mixed-route Top-K combining Arrow fallback and
/// `FrontCodedFingerprints` across 4 radix partitions via [`FrontLight`] + `T1` + [`OwnerFold`].
fn verify_fc_budget_unified_mixed_route_top_k(
    fc_cache: &crate::vortex_scan::FrontCodedDictCache,
    fixture_arr: &vortex::array::ArrayRef,
    fixture_strs: &[String],
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::encodings::fastlanes::TileValidity;

    use crate::engine::block_store::BlockStore;
    use crate::engine::front_light::{
        CodeFingerprints, CodeKeyWindow, CodeWindow, DictEntryValidity, FrontDecision, FrontLight,
    };
    use crate::storage::dictionary::key::fp128_bytes;
    use crate::engine::key::{CodeRepresentative, write_str_image};
    use crate::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::engine::{open_record_keys, set_record_valid};

    let coll_entry = fc_cache
        .decode_front_coded_fingerprints_sync(fixture_arr, exec_ctx)
        .expect("fp entry for mixed test");
    let fps_arc: Arc<[[u64; 2]]> = Arc::from(coll_entry.table.fingerprints.to_vec());
    let mut gen_strs: Vec<&str> = Vec::with_capacity(20);
    gen_strs.extend(std::iter::repeat_n(fixture_strs[0].as_str(), 9));
    gen_strs.extend(std::iter::repeat_n(fixture_strs[1].as_str(), 8));
    gen_strs.extend(std::iter::repeat_n(fixture_strs[2].as_str(), 3));
    let gen_col: arrow::array::ArrayRef = Arc::new(StringArray::from(gen_strs));
    let mixed_top_k = DictTopKSpec { limit: 2, count_agg_idx: 0, key_tie_break: Some((false, false)) };
    let layout = dummy_front_coded_layout(mixed_top_k);
    let mut store =
        BlockStore::new(8, layout.desc.words, FusedReservation::new("mixed", pool)).expect("store");
    let mut t1_buf = vec![0_u64; 16_384];
    let t1_plan = T1Plan { machine: MachineFacts::reference(), pinned_partition_bits: Some(3), ..T1Plan::default() };
    let mut t1 = T1::try_open(&mut t1_buf, &layout.desc, t1_plan).expect("t1");
    let mut rec = vec![0_u64; layout.desc.words];
    let mut keys = [0_u64; 3];
    let arrow_arr = gen_col
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8");
    for row in 0..arrow_arr.len() {
        let fp = fp128_bytes(arrow_arr.value(row).as_bytes());
        write_str_image(fp, false, true, &mut keys).expect("img");
        open_record_keys(&layout.desc, &mut rec, &keys);
        rec[layout.desc.slots[0].offset] = 1;
        set_record_valid(&layout.desc, &mut rec, 0);
        rec[layout.desc.slots[1].offset] =
            CodeRepresentative::new(0, u32::try_from(row).expect("u32")).word();
        set_record_valid(&layout.desc, &mut rec, 1);
        t1.push(&rec, &mut store).expect("push arrow");
    }
    let mut front_buf = vec![0_u64; 4_096];
    let mut fl = FrontLight::try_open(&mut front_buf, layout.front_plan.clone()).expect("fl");
    let codes = [2_u32; 10];
    let kw = CodeKeyWindow {
        codes: &codes,
        validity: TileValidity::AllValid,
        dict_len: FC_BUDGET_ENTRIES_PER_DICT,
        dict_id: 2,
        dict_validity: DictEntryValidity::AllValid,
        fingerprints: CodeFingerprints::ArcSlice(fps_arc),
    };
    assert_eq!(
        fl.consume(
            CodeWindow {
                part_id: 1,
                claim_rows: FC_BUDGET_ENTRIES_PER_DICT as u64,
                window_rows: 10,
                bounds: 0..10,
                selection: None,
                keys: std::slice::from_ref(&kw),
            },
            &mut t1,
            &mut store,
        )
        .expect("consume"),
        FrontDecision::Consumed
    );
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");

    let parts = vec![
        Some(super::RetainedPartSource::Arrow(gen_col)),
        Some(super::RetainedPartSource::Dict(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&coll_entry)),
        )),
    ];
    let mixed_batch =
        fold_and_emit_engine_top_k_for_test(&store, parts, layout, 8, mixed_top_k, pool);
    let mixed_map = batches_to_map(&[mixed_batch]);
    assert_eq!(mixed_map.len(), 2, "Top-2 must emit exactly 2 winners");
    assert_eq!(
        mixed_map.get(&Some(fixture_strs[2].clone())),
        Some(&13),
        "k2 (3 arrow fallback + 10 fp-only = 13) must combine in the same partition and win #1"
    );
    assert_eq!(mixed_map.get(&Some(fixture_strs[0].clone())), Some(&9), "k0 (9 arrow fallback) must place #2");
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

    use crate::vortex_scan::{FrontCodedDictCache, VortexAttemptContext, oracle_vortex_session};
    use crate::storage::file_cache::ImmutableFileCache;
    use wyrd_spec::DataTenantId;

    let tenant_id = DataTenantId::new_v7();
    let session = oracle_vortex_session();
    let mut exec_ctx = session.create_execution_ctx();
    let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool)));
    let fc_cache = FrontCodedDictCache::new(Arc::clone(&file_cache), Arc::clone(&attempt), Arc::new(RwLock::new(HashMap::new())));

    let mut fixtures = Vec::with_capacity(FC_BUDGET_NUM_DICTS);
    let mut expected_total_payload_bytes = 0_u64;
    for d in 0..FC_BUDGET_NUM_DICTS {
        let (arr, strs, payload_bytes) = build_fc_budget_tagged_varbin(tenant_id, d, &mut exec_ctx);
        expected_total_payload_bytes += u64::try_from(payload_bytes).expect("u64");
        fixtures.push((arr, strs));
    }

    verify_fc_budget_fingerprint_only_route(&fc_cache, &file_cache, &fixtures, &pool, &mut exec_ctx);
    verify_fc_budget_cold_decode(&fc_cache, &file_cache, &fixtures, expected_total_payload_bytes, &mut exec_ctx);
    verify_fc_budget_warm_decode(&fc_cache, &file_cache, &fixtures, expected_total_payload_bytes, &mut exec_ctx);
    verify_fc_budget_clock_eviction(&fc_cache, &file_cache, tenant_id, &fixtures[0].0, expected_total_payload_bytes, &mut exec_ctx);

    let (schema, scan_session) = verify_fc_budget_split_range_scan_reuse().await;
    verify_fc_budget_intra_file_saturation().await;
    verify_fc_budget_shared_scan_pool_coalescing(&schema, &scan_session, &pool);
    verify_fc_budget_forced_fp_collision(&fixtures[0].0, &fixtures[0].1, &pool, &mut exec_ctx);
    verify_fc_budget_unified_mixed_route_top_k(&fc_cache, &fixtures[0].0, &fixtures[0].1, &pool, &mut exec_ctx);

    assert_eq!(pool.reserved(), 0);
}

/// Builds 2 multi-dict Vortex files (> 16,384 distinct codes in file 0 and a distinct dictionary in
/// file 1) with NULL URLs, empty strings, repeated derived hosts, and unsorted raw referer strings.
async fn build_q28_chunked_multi_dict_fixture() -> (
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
    let schema = Arc::new(Schema::new(vec![Field::new("referer", DataType::Utf8View, true)]));
    let mut batches = Vec::new();
    let mut groups = Vec::new();

    for file_idx in 0..2_usize {
        let mut vals: Vec<Option<String>> = Vec::with_capacity(22_000);
        for row in 0..22_000_usize {
            let v = if row == 21_990 {
                Some(format!("http://alpha.example/000_min_{file_idx}"))
            } else {
                match row % 12 {
                    0 => None,
                    1 => Some(String::new()),
                    2..=5 => Some(format!("https://www.alpha.example/z{row:05}_{file_idx}")),
                    6..=7 => Some(format!("http://alpha.example/a{row:05}_{file_idx}")),
                    8..=9 => Some(format!("https://beta.test/p{row:05}_{file_idx}")),
                    _ => Some(format!("http://host-{:05}.example/item/{row}", row + file_idx * 50_000)),
                }
            };
            vals.push(v);
        }
        let arr = Arc::new(StringViewArray::from_iter(vals.iter().map(Option::as_deref)));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
        batches.push(rb.clone());
        let vx_arr = vx_session.arrow().from_arrow_record_batch(rb, &schema).expect("vx");
        let mut buf = Vec::new();
        vx_session.write_options().write(&mut buf, vx_arr.to_array_stream()).await.expect("write");
        let path = ObjectPath::from(format!("q28_chunked_{file_idx}.vortex"));
        let len = buf.len() as u64;
        store.put(&path, buf.into()).await.expect("put");
        groups.push(FileGroup::new(vec![PartitionedFile::new(path.to_string(), len)]));
    }
    (store, groups, batches, schema, vx_session)
}

/// Verifies Q28 streaming across dictionary switches, `COUNTWALK_SPARSE_FLUSH_CODES`
/// chunk boundaries, NULL URLs, repeated host names, and unsorted MIN parity.
#[tokio::test]
async fn q28_streaming_dict_switch_nulls_unsorted_min_and_chunk_boundaries() {
    let (store, file_groups, batches, schema, vx_session) =
        build_q28_chunked_multi_dict_fixture().await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = q28_session(&store, &pool, 1);
    let expected = q28_datafusion_reference(&ctx, &schema, batches).await;
    let exec = build_q28_fused_exec(&schema, file_groups, &vx_session);
    let fused_batches = collect(exec, ctx.task_ctx()).await.expect("collect fused");
    assert_q28_parity(&collect_q28_result_map(&fused_batches), &expected);
    assert_eq!(pool.reserved(), 0);
}

/// Builds 2 Vortex files where `"below.example"` has 100,000 rows and
/// `"above.example"` has 100,001 rows with unsorted raw referers.
async fn build_q28_having_boundary_fixture() -> (Arc<InMemory>, Vec<FileGroup>, SchemaRef, VortexSession) {
    use arrow::array::StringViewArray;
    use vortex::VortexSessionDefault as _;

    let store = Arc::new(InMemory::new());
    let vx_session = VortexSession::default();
    let schema = Arc::new(Schema::new(vec![Field::new("referer", DataType::Utf8View, true)]));
    let mut groups = Vec::new();
    let specs = [(50_000_usize, 50_000_usize), (50_000_usize, 50_001_usize)];
    for (file_idx, (n_below, n_above)) in specs.into_iter().enumerate() {
        let mut vals = Vec::with_capacity(n_below + n_above);
        for i in 0..n_below {
            let s = if i % 2 == 0 { "https://www.below.example/z" } else { "http://below.example/a" };
            vals.push(Some(s));
        }
        for i in 0..n_above {
            let s = if i == 0 {
                "https://www.above.example/z"
            } else if i == n_above - 1 {
                "http://above.example/a"
            } else {
                "https://above.example/m"
            };
            vals.push(Some(s));
        }
        let arr = Arc::new(StringViewArray::from(vals));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
        let vx_arr = vx_session.arrow().from_arrow_record_batch(rb, &schema).expect("vx");
        let mut buf = Vec::new();
        vx_session.write_options().write(&mut buf, vx_arr.to_array_stream()).await.expect("write");
        let path = ObjectPath::from(format!("q28_having_{file_idx}.vortex"));
        let len = buf.len() as u64;
        store.put(&path, buf.into()).await.expect("put");
        groups.push(FileGroup::new(vec![PartitionedFile::new(path.to_string(), len)]));
    }
    (store, groups, schema, vx_session)
}

/// Verifies Q28 `HAVING COUNT(*) >= 100001` excludes 100,000 while keeping
/// 100,001 with exact unsorted `MIN(referer)` and `AVG(LENGTH(referer))`.
#[tokio::test]
async fn q28_having_100000_versus_100001_boundary_with_unsorted_min() {
    use crate::fused::dictionary::countwalk::DictHavingCountFloor;

    let (store, file_groups, schema, vx_session) = build_q28_having_boundary_fixture().await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = q28_session(&store, &pool, 2);
    let fused = build_q28_fused_plan(&schema, file_groups, &vx_session).with_having_count_floor(
        Some(DictHavingCountFloor { count_agg_idx: 1, min_count: 100_001 }),
    );
    let batches = collect(Arc::new(fused), ctx.task_ctx()).await.expect("collect");
    let map = collect_q28_result_map(&batches);
    assert_eq!(map.len(), 1);
    let (avg_l, cnt, min_ref) = map.get("above.example").expect("above surviving");
    assert_eq!(*cnt, 100_001);
    assert_eq!(min_ref, "http://above.example/a");
    let expected_sum = 2.0 * 27.0 + 2.0 * 22.0 + 99_997.0 * 23.0;
    assert!((*avg_l - expected_sum / 100_001.0).abs() < 1e-9);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Q28 streaming aborts cleanly on cancellation and frees all memory.
#[tokio::test]
async fn q28_streaming_cancellation_aborts_and_releases_pool() {
    let (store, file_groups, _batches, schema, vx_session) =
        build_q28_chunked_multi_dict_fixture().await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = q28_session(&store, &pool, 2);
    let cancel = CancellationToken::new();
    let barrier = Arc::new(Barrier::new(3));
    let exec = Arc::new(
        build_q28_fused_plan(&schema, file_groups, &vx_session).with_test_hooks(
            DictExecTestHooks {
                worker_barrier: Some(Arc::clone(&barrier)),
                cancel_override: Some(cancel.clone()),
                ..DictExecTestHooks::default()
            },
        ),
    );
    let task_ctx = ctx.task_ctx();
    let handle = tokio::spawn(async move { collect(exec, task_ctx).await });
    barrier.wait().await;
    cancel.cancel();
    let err = handle
        .await
        .expect("join")
        .expect_err("cancelled execution must return Err");
    assert!(err.to_string().contains("query cancelled"));
    assert_eq!(pool.reserved(), 0);
}

/// Builds Q28 (`referer <> ''`, host prefix, optional HAVING floor) worker shared state and buffers.
fn make_q28_cw_worker_parts(
    pool: &Arc<dyn MemoryPool>,
    having: Option<crate::fused::dictionary::countwalk::DictHavingCountFloor>,
) -> (Arc<super::CountWalkScanShared>, Vec<u64>, Vec<u64>) {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::scalar::ScalarValue;
    use vortex::VortexSessionDefault as _;

    let schema = Arc::new(Schema::new(vec![Field::new("referer", DataType::Utf8View, true)]));
    let session = VortexSession::default();
    let base = build_q28_fused_plan(&schema, Vec::new(), &session);
    let mut spec = (*base.spec).clone();
    let empty = Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new()))));
    let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(Arc::new(Column::new("referer", 0)), Operator::NotEq, empty));
    let opts = datafusion::config::ConfigOptions::default();
    let source = spec.vortex_source.as_ref();
    let pushed = datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(source, vec![pred], &opts).expect("pushdown");
    spec.vortex_source = Arc::new(pushed.updated_node.expect("node").downcast_ref::<VortexSource>().expect("vx").clone());
    let spec = Arc::new(spec);
    let cancel = CancellationToken::new();
    let mut lay = super::EngineCountWalkLayout::try_new(&spec, having, cancel.clone()).expect("lay");
    lay.native_prefix_pattern = Some(crate::storage::dictionary::derive::PrefixDelimPattern { strip_www: true });
    let cw_words = crate::engine::countwalk::countwalk_storage_words(lay.desc.words).expect("cw");
    let count = datafusion::physical_plan::metrics::Count::new;
    let shared = Arc::new(super::CountWalkScanShared {
        scheduler: Arc::new(crate::vortex_engine::morsel::MorselScheduler::new(&spec.file_scan_config, 1)),
        scan_pool: Arc::new(super::SharedFileScanPool::empty()),
        parallel_row_range: false,
        spec,
        layout: Arc::new(lay),
        object_store: Arc::new(InMemory::new()),
        cancel: Some(cancel),
        work_diag: None,
        substrate: super::DictGroupSubstrateMetrics {
            files_opened: count(), scans_built: count(), segments_scanned: count(), bytes_read: count(), input_rows: count(),
        },
        pool: Arc::clone(pool),
        next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(1)),
        worker_count: 1,
        t1_words: 65_536,
        cw_words,
        worker_barrier: None,
        active_workers: None,
    });
    let (t1_buf, cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
    (shared, t1_buf, cw_buf)
}

/// Opens one CountWalk worker over `shared`, charging every reservation to `pool`.
///
/// # Panics
///
/// Panics if `T1`, CountWalk, or the block store cannot open.
pub(super) fn open_cw_test_worker<'a>(
    shared: &'a super::CountWalkScanShared,
    t1_buf: &'a mut [u64],
    cw_buf: &'a mut [u64],
    pool: &Arc<dyn MemoryPool>,
) -> super::CountWalkWorkerState<'a> {
    use crate::engine::t1::{T1, T1Plan};
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use vortex::array::VortexSessionExecute as _;
    let (cw_plan, words) = (shared.layout.cw_plan.clone(), shared.layout.desc.words);
    super::CountWalkWorkerState {
        shared,
        t1: T1::try_open(t1_buf, &shared.layout.desc, T1Plan::default()).expect("t1"),
        cw: crate::engine::countwalk::CountWalk::try_open(cw_buf, cw_plan).expect("cw"),
        store: crate::engine::block_store::BlockStore::new(super::COUNTWALK_PARTS, words, FusedReservation::new("b", pool)).expect("bs"),
        lane: PreparedLaneStorage::new(Some(FusedReservation::new("l", pool))),
        ctx: shared.spec.vortex_source.vortex_session().create_execution_ctx(),
        derived_res: FusedReservation::new("d", pool),
        derived_caches: super::DerivedDictCodeCache::new(pool),
        seen_dicts: HashMap::new(), code_counter: super::LocalCodeCounter::new(), active_cw_dict_key: super::DictIdentity::UNBOUND,
        decline_counts: crate::engine::countwalk::CountWalkDeclineCounts::default(), local_parts: Vec::new(), part_charge: super::RetainedPartCharge::new(pool),
        null_group: super::NullGroupState::with_pool("n", pool),
        scan_counts: super::WorkerScanCounts::default(),
        segments_scanned: 0, input_rows: 0, fc_scratch: None, live_scratch: Vec::new(),
        chunk_scratch: super::CountWalkChunkScratch::new(pool), active_borrowed: None, miss_buf: Vec::new(),
    }
}

fn open_q28_test_worker<'a>(
    shared: &'a super::CountWalkScanShared,
    t1_buf: &'a mut [u64],
    cw_buf: &'a mut [u64],
    pool: &Arc<dyn MemoryPool>,
    id_key: super::DictCacheKey,
    entry: super::RetainedCountWalkDict,
) -> super::CountWalkWorkerState<'a> {
    let mut w = open_cw_test_worker(shared, t1_buf, cw_buf, pool);
    w.seen_dicts.insert(id_key, entry.clone());
    w.local_parts.push((0, super::RetainedPartSource::Dict(entry.dict_slice)));
    w.active_cw_dict_key = id_key;
    w
}

fn merge_q28_worker_batches(
    w: super::CountWalkWorkerState<'_>,
    shared: &Arc<super::CountWalkScanShared>,
    pool: &Arc<dyn MemoryPool>,
) -> HashMap<String, (f64, i64, String)> {
    let (mut t1, cw, mut store, local_parts, lane, null_group) =
        (w.t1, w.cw, w.store, w.local_parts, w.lane, w.null_group);
    cw.finish(&mut t1, &mut store).expect("cw_fin");
    t1.finish(&mut store).expect("t1_fin");
    let max_pid = local_parts.iter().map(|(id, _)| *id as usize + 1).max().unwrap_or(0);
    let mut parts_by_id: Vec<Option<super::RetainedPartSource>> = (0..max_pid).map(|_| None).collect();
    for (id, src) in local_parts {
        parts_by_id[id as usize] = Some(src);
    }
    let merge_shared = Arc::new(super::CountWalkMergeShared {
        stores: vec![store],
        parts_by_id,
        layout: Arc::clone(&shared.layout),
        spec: Arc::clone(&shared.spec),
        top_k: None,
        global_floor: None,
        next_part: std::sync::atomic::AtomicUsize::new(0),
        cancel: CancellationToken::new(),
        cancel_flag: crate::engine::topk::CancelFlag::new(CancellationToken::new()),
        pool: Arc::clone(pool),
        work_diag: None,
    });
    let out = super::run_countwalk_merge_worker(0, Arc::clone(&merge_shared)).expect("merge");
    let map = collect_q28_result_map(&out.batches);
    drop((out, merge_shared, lane, null_group));
    map
}

/// Builds an all-valid VarBinView dictionary slice over `vals`.
fn q28_vbv_slice(vals: &[&str]) -> DictValuesSlice {
    let values = vortex::array::arrays::VarBinViewArray::from_iter_str(vals.iter().copied());
    DictValuesSlice::VarBinView { values, validity: vortex::mask::Mask::AllTrue(vals.len()) }
}

/// Retains `dict_slice` as a first-flush worker dictionary keyed by its identity.
fn q28_entry(dict_slice: DictValuesSlice, is_sorted: bool, has_newline: bool) -> (super::DictCacheKey, super::RetainedCountWalkDict) {
    use vortex::array::{IntoArray as _, arrays::VarBinViewArray};
    let k = dict_slice.identity_key();
    let (source, dict_len) = (VarBinViewArray::from_iter_str(["x"]).into_array(), dict_slice.len());
    let entry = super::RetainedCountWalkDict { _source: source, dict_len, dict_slice, is_sorted, has_newline, base_part_id: 0, flushes_done: 0, drains_done: 0 };
    (k, entry)
}

/// Builds a front-coded fingerprint dictionary over `raw` whose block resolutions are counted.
fn q28_fc_entry(raw: &[&str]) -> Arc<crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry> {
    use crate::storage::dictionary::key::fp128_bytes;
    use vortex::array::{IntoArray as _, arrays::VarBinViewArray};
    let fps: Vec<[u64; 2]> = raw.iter().map(|s| fp128_bytes(s.as_bytes())).collect();
    let enc: Vec<Vec<u8>> = raw.iter().map(|s| [&[0_u8][..], s.as_bytes()].concat()).collect();
    let vals = VarBinViewArray::from_iter_bin(enc.iter().map(Vec::as_slice)).into_array();
    let table = crate::storage::file_cache::DictFingerprintTable { fingerprints: fps.into_boxed_slice(), validity: None };
    Arc::new(crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry::new_for_test(table, vals))
}

/// A dictionary's first drain bypasses the sparse derived cache and its second populates it; the
/// third hits it for every code without revisiting the original bytes, and the pool settles.
///
/// # Panics
/// Panics if worker setup or a flush fails, a pass resolves unexpected blocks, or the pool leaks.
#[test]
fn q28_sparse_cache_hit_skips_original_bytes_and_reuses_entries() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
    let fp_entry = q28_fc_entry(&["", "https://www.alpha.example/z", "https://beta.example/b", "https://gamma.example/c"]);
    let (id_key, mut entry) = q28_entry(DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)), false, false);
    let mut w = open_q28_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool, id_key, entry.clone());
    let pred = shared.spec.vortex_source.predicate();
    fp_entry.reset_resolve_block_calls();
    w.flush_borrowed_live_code_chunk(id_key, &entry, &[(0, 1), (1, 1), (2, 1)], pred, true).expect("c0");
    assert_eq!(fp_entry.resolve_block_calls(), 3);
    assert!(w.derived_caches.get(id_key, 0).is_none(), "first pass must bypass sparse cache");
    w.flush_active_borrowed().expect("flush0");
    entry.drains_done = 1;
    fp_entry.reset_resolve_block_calls();
    w.flush_borrowed_live_code_chunk(id_key, &entry, &[(0, 2), (1, 3), (2, 4)], pred, true).expect("c1");
    assert_eq!(fp_entry.resolve_block_calls(), 3);
    w.flush_active_borrowed().expect("flush1");
    fp_entry.reset_resolve_block_calls();
    w.flush_borrowed_live_code_chunk(id_key, &entry, &[(0, 1), (1, 2), (2, 5)], pred, true).expect("c2");
    assert_eq!(fp_entry.resolve_block_calls(), 0, "cache hits must not revisit original dict bytes");
    w.flush_active_borrowed().expect("flush2");
    w.clear_segment_derived_state();
    drop(w);
    drop((shared, fp_entry));
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn q28_sparse_cache_budget_ceiling_falls_back_to_streaming() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let mut cache = super::DerivedDictCodeCache::new(&pool);
    let id_key = super::DictIdentity::backing(1, 0x1234, 2_000_000);
    assert!(cache.activate_dict(id_key, 2_000_000).is_some());
    for code in 0..550_000_u32 {
        let valid = super::DerivedCodeCacheEntry::STATE_VALID;
        cache.insert(id_key, super::DerivedCodeCacheEntry { fp: [u64::from(code), 1], orig_len_u32: 32, rep_code: code, predicate_pass: valid });
        assert!(cache.budget.res.reserved() <= (16 << 20), "cache exceeded 16 MiB ceiling");
    }
    assert!(cache.get(id_key, 0).is_some(), "cached prefix entries remain hit-accessible");
    assert!(cache.get(id_key, 540_000).is_none(), "post-ceiling codes fall back to streaming");
    drop(cache);
    assert_eq!(pool.reserved(), 0, "drop must release cache reservation without clear()");
}

/// A consistent 8-entry dictionary caches its first chunk's codes; once the pool's half headroom
/// is taken, the full sparse map's refused growth freezes it: cached codes still hit, later codes
/// stream uncached, and every group matches the unrefused run exactly.
/// # Panics
/// Panics if worker setup or a flush fails, the freeze or hits differ, or a group differs.
#[test]
fn q28_frozen_cache_streaming_preserves_exact_row_counts() {
    let vals = ["https://www.alpha.example/z", "http://alpha.example/a", "https://beta.example/b", "https://beta.example/c", "http://alpha.example/d", "https://gamma.example/e", "https://beta.example/f", "http://gamma.example/g"];
    let run = |hold: bool| {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
        let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
        let (id_key, mut entry) = q28_entry(q28_vbv_slice(&vals), false, false);
        entry.drains_done = 1;
        let mut w = open_q28_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool, id_key, entry.clone());
        w.flush_borrowed_live_code_chunk(id_key, &entry, &[(0, 4), (1, 5), (2, 3)], None, true).expect("c1");
        let mut held = FusedReservation::new("hold", &pool);
        held.try_grow(if hold { (16_usize << 20).checked_sub(pool.reserved()).expect("under half") } else { 0 }).expect("hold");
        w.flush_borrowed_live_code_chunk(id_key, &entry, &[(0, 1), (3, 2), (4, 6), (5, 1), (6, 2), (7, 3)], None, true).expect("c2");
        let (frozen, cached) = (w.derived_caches.active.as_ref().is_some_and(|a| a.1.frozen), (0..8).filter(|&c| w.derived_caches.get(id_key, c).is_some()).count());
        w.flush_active_borrowed().expect("flush");
        let map = merge_q28_worker_batches(w, &shared, &pool);
        drop((shared, held));
        assert_eq!(pool.reserved(), 0);
        (map, frozen, cached)
    };
    let ((roomy, roomy_frozen, roomy_cached), (tight, frozen, cached)) = (run(false), run(true));
    assert_eq!([(roomy_frozen, roomy_cached), (frozen, cached)], [(false, 8), (true, 3)], "only the refused growth freezes");
    assert_eq!(roomy, tight);
    let groups = ["alpha.example", "beta.example", "gamma.example"].map(|h| tight.get(h).map(|g| (g.1, g.2.clone())).expect("host"));
    assert_eq!(groups, [(16, "http://alpha.example/a"), (7, "https://beta.example/b"), (4, "http://gamma.example/g")].map(|(n, m)| (n, m.to_owned())));
}

#[test]
fn q28_cross_chunk_uninterrupted_run_and_unsorted_min() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
    let vals: Vec<String> = (0..16_400_usize)
        .map(|i| match i {
            16_399 => "http://alpha.example/a_min".to_owned(),
            16_380.. => format!("https://www.alpha.example/z{i:05}"),
            _ => format!("https://beta.example/p{i:05}"),
        })
        .collect();
    let (id_key, entry) = q28_entry(q28_vbv_slice(&vals.iter().map(String::as_str).collect::<Vec<_>>()), false, false);
    let mut w = open_q28_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool, id_key, entry.clone());
    let c1: Vec<(u32, u64)> = (0..16_384_u32).map(|c| (c, 1)).collect();
    let c2: Vec<(u32, u64)> = (16_384..16_400_u32).map(|c| (c, 1)).collect();
    w.flush_borrowed_live_code_chunk(id_key, &entry, &c1, None, true).expect("c1");
    assert!(w.chunk_scratch.carried.active, "run must stay carried across chunk boundary");
    assert_eq!(w.store.total_records(), 0);
    w.flush_borrowed_live_code_chunk(id_key, &entry, &c2, None, true).expect("c2");
    assert_eq!(w.chunk_scratch.carried.count, 20);
    assert_eq!(w.chunk_scratch.carried.min_code, 16_399);
    w.flush_active_borrowed().expect("flush");
    w.clear_segment_derived_state();
    drop(w);
    drop(shared);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn q28_forced_fp128_collision_confirmation_keeps_buckets_separate() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let (shared, _, _) = make_q28_cw_worker_parts(&pool, None);
    let dict_slice = q28_vbv_slice(&["https://www.alpha.example/p0", "https://beta.example/p1", "http://alpha.example/a2"]);
    let mut scratch = super::CountWalkChunkScratch::new(&pool);
    scratch.prepare_for_borrowed_chunk(3).expect("prep");
    let mut fc_scratch = None;
    let mut ctx = super::BorrowedDerivedCtx {
        dict_slice: &dict_slice,
        fc_scratch: &mut fc_scratch,
        pattern: shared.layout.native_prefix_pattern,
        check_tail_newline: false,
    };
    let forced_fp = [0xDEAD_BEEF_1234_5678, 0xCAFE_BABE_8765_4321];
    let shape = (shared.layout.as_ref(), false, true);
    scratch.fold_or_carry_cached(shape, (0, 3, 28), (forced_fp, 0), &mut ctx).expect("c0");
    scratch.fold_or_carry_cached(shape, (1, 5, 23), (forced_fp, 1), &mut ctx).expect("c1");
    scratch.fold_or_carry_cached(shape, (2, 7, 23), (forced_fp, 2), &mut ctx).expect("c2");
    scratch.flush_carried_derived_with_ctx(shape, Some(&mut ctx)).expect("flush");
    assert_eq!(scratch.table.buckets.len(), 2);
    assert_eq!(scratch.table.buckets[0].count, 10);
    assert_eq!(scratch.table.buckets[0].min_code, 2);
    assert_eq!(scratch.table.buckets[1].count, 5);
    assert_eq!(scratch.table.buckets[1].min_code, 1);
    scratch.prepare_for_borrowed_chunk(3).expect("prep sorted");
    let sorted = (shared.layout.as_ref(), true, true);
    for (code, count, class) in [(0, 3, 0), (2, 7, 0), (1, 5, 1)] {
        scratch.fold_or_carry_cached(sorted, (code, count, 23), (forced_fp, class), &mut ctx).expect("class fold");
    }
    scratch.flush_carried_derived_with_ctx(sorted, Some(&mut ctx)).expect("flush sorted");
    let got: Vec<(u64, u32)> = scratch.table.buckets.iter().map(|b| (b.count, b.min_code)).collect();
    assert_eq!(got, vec![(10, 0), (5, 1)], "same class folds; distinct classes sharing a fingerprint stay separate");
    scratch.release_all();
    drop(shared);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn q28_multi_flush_unsorted_min_separate_parts_and_having_floor() {
    use crate::fused::dictionary::countwalk::DictHavingCountFloor;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let having = Some(DictHavingCountFloor { count_agg_idx: 1, min_count: 100_001 });
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, having);
    let vals: Vec<String> = (0..16_502_usize)
        .map(|i| match i {
            0 => "https://www.shared.example/zzz".to_owned(),
            16_400 => "http://shared.example/aaa".to_owned(),
            16_401 => "https://below.example/x".to_owned(),
            _ => format!("https://h{i:05}.example/p"),
        })
        .collect();
    let (id_key, entry) = q28_entry(q28_vbv_slice(&vals.iter().map(String::as_str).collect::<Vec<_>>()), false, false);
    let mut w = open_q28_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool, id_key, entry.clone());
    let c1: Vec<(u32, u64)> = (0..16_384_u32).map(|c| (c, if c == 0 { 60_000 } else { 1 })).collect();
    let c2: Vec<(u32, u64)> = (16_384..16_502_u32)
        .map(|c| (c, if c == 16_400 { 40_001 } else if c == 16_401 { 100_000 } else { 1 }))
        .collect();
    w.flush_borrowed_live_code_chunk(id_key, &entry, &c1, None, true).expect("c1");
    w.flush_borrowed_live_code_chunk(id_key, &entry, &c2, None, true).expect("c2");
    w.flush_active_borrowed().expect("flush");
    w.clear_segment_derived_state();
    assert!(w.seen_dicts.is_empty());
    let mut part_ids: Vec<u32> = w.local_parts.iter().map(|(id, _)| *id).collect();
    part_ids.sort_unstable();
    part_ids.dedup();
    assert!(part_ids.len() >= 2 && part_ids.len() == w.local_parts.len(), "distinct part_ids required");
    let map = merge_q28_worker_batches(w, &shared, &pool);
    assert_eq!(map.len(), 1);
    assert_eq!(map.get("shared.example").expect("shared").1, 100_001);
    assert_eq!(map.get("shared.example").expect("shared").2, "http://shared.example/aaa");
    drop(shared);
    assert_eq!(pool.reserved(), 0);
}

/// Inline string predicates follow SQL three-valued logic: `NOT (c = '')` and `c <> ''` reject
/// NULL, `NOT (c IS NULL)` keeps `''`, and `c = '' OR c IS NULL` keeps NULL.
///
/// # Panics
/// Panics when any case evaluates to the wrong verdict or falls off the inline path.
#[test]
fn q28_inline_not_eq_empty_rejects_null_sql_three_valued() {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, IsNullExpr, Literal, NotExpr};
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::scalar::ScalarValue;

    let col: Arc<dyn PhysicalExpr> = Arc::new(Column::new("referer", 0));
    let bin = |l: Arc<dyn PhysicalExpr>, op, r: Arc<dyn PhysicalExpr>| -> Arc<dyn PhysicalExpr> { Arc::new(BinaryExpr::new(l, op, r)) };
    let empty = || -> Arc<dyn PhysicalExpr> { Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))) };
    let eq_empty = bin(Arc::clone(&col), Operator::Eq, empty());
    let not_eq_empty: Arc<dyn PhysicalExpr> = Arc::new(NotExpr::new(Arc::clone(&eq_empty)));
    let not_is_null: Arc<dyn PhysicalExpr> = Arc::new(NotExpr::new(Arc::new(IsNullExpr::new(Arc::clone(&col)))));
    let eq_or_null = bin(eq_empty, Operator::Or, Arc::new(IsNullExpr::new(Arc::clone(&col))));
    let and_not_null = bin(bin(Arc::clone(&col), Operator::NotEq, empty()), Operator::And, Arc::clone(&not_is_null));
    let url: Option<&[u8]> = Some(b"https://a.example/x");
    let cases = [
        (&not_eq_empty, None, false), (&not_eq_empty, Some(&b""[..]), false), (&not_eq_empty, url, true),
        (&not_is_null, None, false), (&not_is_null, Some(&b""[..]), true), (&eq_or_null, None, true),
        (&eq_or_null, url, false), (&and_not_null, None, false), (&and_not_null, url, true),
    ];
    for (i, (pred, value, expected)) in cases.into_iter().enumerate() {
        assert_eq!(super::eval_inline_str_pred_value(pred, "referer", value), Some(expected), "case {i}");
    }
}

#[test]
fn q28_varbin_view_distinct_validity_does_not_alias_cache() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
    let base = VarBinViewArray::from_iter_str(["https://alpha.example/a", "https://beta.example/b"]);
    let nullable_dt = base.dtype().as_nullable();
    let v_all = VarBinViewArray::new_handle(
        base.views_handle().clone(), base.data_buffers().to_vec().into(), nullable_dt.clone(), Validity::AllValid,
    ).into_array();
    let v_null0 = VarBinViewArray::new_handle(
        base.views_handle().clone(), base.data_buffers().to_vec().into(), nullable_dt, Validity::from_iter([false, true]),
    ).into_array();
    let mut w = open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
    let (k1, _) = w.retain_dict_entry(&v_all).expect("r1").expect("k1");
    let (k2, _) = w.retain_dict_entry(&v_null0).expect("r2").expect("k2");
    assert_ne!(k1, k2, "VarBinView views sharing buffer with distinct validity must not alias");
    let c_all = PrimitiveArray::from_iter([0_u32]).into_array();
    let c_null0 = PrimitiveArray::from_iter([0_u32, 1_u32]).into_array();
    assert!(w.try_consume_local_code_countwalk(&v_all, c_all, &[]).expect("c1"));
    w.flush_pending_counter().expect("f1");
    assert!(w.try_consume_local_code_countwalk(&v_null0, c_null0, &[]).expect("c2"));
    w.flush_pending_counter().expect("f2");
    w.flush_active_borrowed().expect("flush");
    w.clear_segment_derived_state();
    let map = merge_q28_worker_batches(w, &shared, &pool);
    assert_eq!(map.values().map(|v| v.1).sum::<i64>(), 2, "NULL code 0 in second array must not alias v_all");
    assert_eq!(map.get("alpha.example").expect("alpha").1, 1);
    assert_eq!(map.get("beta.example").expect("beta").1, 1);
    drop(shared);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn q28_prefix_run_fuses_sorted_and_unsorted_without_first_pass_cache() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
    let unsorted = ["https://www.alpha.example/z", "http://alpha.example/a", "http://alpha.example/b"];
    let sorted = ["http://alpha.example/a", "http://alpha.example/b", "https://www.alpha.example/z"];
    for (is_sorted, urls, exp_min) in [(false, unsorted, 1_u32), (true, sorted, 0_u32)] {
        let (id_key, entry) = q28_entry(q28_vbv_slice(&urls), is_sorted, false);
        let mut w = open_q28_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool, id_key, entry.clone());
        let pred = shared.spec.vortex_source.predicate();
        w.flush_borrowed_live_code_chunk(id_key, &entry, &[(0, 2), (1, 3), (2, 4)], pred, true).expect("c");
        assert_eq!((w.chunk_scratch.carried.count, w.chunk_scratch.carried.min_code), (9, exp_min));
        assert_eq!(w.derived_caches.budget.res.reserved(), 0, "first pass must allocate 0 cache bytes");
        w.flush_active_borrowed().expect("flush");
        let map = merge_q28_worker_batches(w, &shared, &pool);
        assert_eq!((map.get("alpha.example").expect("a").1, map.get("alpha.example").expect("a").2.as_str()), (9, "http://alpha.example/a"));
    }
    drop(shared);
    assert_eq!(pool.reserved(), 0);
}

/// Pool grant that refuses part of the derived cache's growth beside the worker's scratch.
const Q28_TIGHT_POOL_BYTES: usize = 1 << 20;

/// Rounds of `(dictionary index, live (code, count) chunk)` drained by [`q28_flush_rounds`].
type Q28Rounds = [(usize, Vec<(u32, u64)>)];

/// Runs each round as one borrowed flush of its dictionary under a `pool_bytes` pool, calling
/// `before(i, pool)` ahead of round `i` and of the merge (`i == rounds.len()`); `cached` lets a
/// round see its dictionary's earlier flushes (else a dictionary within the dense counter domain
/// never caches, as the exact reference). Returns the merged groups and the derived cache's final
/// pool reservation, asserting every reservation is released.
///
/// # Panics
///
/// Panics if registration, a round's flush, or the merge fails, or a reservation outlives the run.
fn q28_flush_rounds(pool_bytes: usize, dicts: Vec<(DictValuesSlice, bool, bool)>, rounds: &Q28Rounds, cached: bool, before: &dyn Fn(usize, &Arc<dyn MemoryPool>)) -> (HashMap<String, (f64, i64, String)>, usize) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_bytes));
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
    let mut w = open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
    let mut entries = Vec::new();
    for (slice, is_sorted, has_newline) in dicts {
        let (id_key, mut entry) = q28_entry(slice, is_sorted, has_newline);
        entry.base_part_id = w.register_part(super::RetainedPartSource::Dict(entry.dict_slice.clone()), 0).expect("part");
        w.seen_dicts.insert(id_key, entry.clone());
        entries.push((id_key, entry));
    }
    let pred = shared.spec.vortex_source.predicate();
    for (i, (d, live)) in rounds.iter().enumerate() {
        before(i, &pool);
        let (id_key, entry) = &mut entries[*d];
        w.flush_borrowed_live_code_chunk(*id_key, entry, live, pred, true).expect("round");
        w.flush_active_borrowed().expect("flush");
        entry.drains_done += usize::from(cached);
    }
    let cache_bytes = w.derived_caches.budget.res.reserved();
    w.clear_segment_derived_state();
    before(rounds.len(), &pool);
    let map = merge_q28_worker_batches(w, &shared, &pool);
    drop(shared);
    assert_eq!(pool.reserved(), 0, "derived cache and scratch must release every reservation");
    (map, cache_bytes)
}

/// Builds a VarBinView dictionary slice over nullable `vals`.
fn q28_vbv_nullable(vals: &[Option<String>]) -> DictValuesSlice {
    let values = vortex::array::arrays::VarBinViewArray::from_iter_nullable_str(vals.iter().map(Option::as_deref));
    DictValuesSlice::VarBinView { values, validity: vortex::mask::Mask::from_iter(vals.iter().map(Option::is_some)) }
}

/// Expands `rounds` over `dicts` into `referer` rows and returns DataFusion's Q28 groups.
async fn q28_rounds_reference(dicts: &[Vec<Option<String>>], rounds: &Q28Rounds) -> HashMap<String, (f64, i64, String)> {
    use arrow::array::StringViewArray;

    let rows = rounds.iter().flat_map(|(d, live)| {
        live.iter().flat_map(move |&(c, n)| std::iter::repeat_n(dicts[*d][c as usize].as_deref(), usize::try_from(n).expect("n")))
    });
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("referer", DataType::Utf8View, true)]));
    let rb = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringViewArray::from_iter(rows))]).expect("rb");
    q28_datafusion_reference(&SessionContext::new(), &schema, vec![rb]).await
}

/// Hits of a promoted dense mapping fold same-class codes by their stored class: once
/// rounds repeat, no round re-derives a code or touches its original bytes.
#[test]
fn q28_promoted_cache_folds_same_class_codes_without_rederivation() {
    let raw = ["", "http://alpha.example/a", "http://alpha.example/b", "http://www.alpha.example/z", "https://beta.example/b"];
    let fp_entry = q28_fc_entry(&raw);
    let rounds = vec![(0, vec![(1, 1), (2, 2), (3, 3), (4, 4)]); 4];
    let hit_rounds_resolves = std::cell::Cell::new(usize::MAX);
    let before = |i: usize, _: &Arc<dyn MemoryPool>| match i {
        2 => fp_entry.reset_resolve_block_calls(),
        4 => hit_rounds_resolves.set(fp_entry.resolve_block_calls()),
        _ => {}
    };
    let dict = (DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)), true, false);
    let (map, _) = q28_flush_rounds(16 << 20, vec![dict], &rounds, true, &before);
    assert_eq!(hit_rounds_resolves.get(), 0, "hits must fold by stored class, never re-derive");
    assert_eq!(map.get("alpha.example").map(|g| (g.1, g.2.as_str())), Some((24, "http://alpha.example/a")));
    assert_eq!(map.get("beta.example").map(|g| g.1), Some(16));
}

/// A dictionary past the dense counter domain prepares each live code on its first flush:
/// later rounds derive only their one new code, split runs merge by prepared class, and the
/// mapping stays far below a dense table.
#[test]
fn q28_large_dictionary_prepares_live_codes_once_from_first_flush() {
    let head = ["", "http://alpha.example/a1", "http://alpha.example/a2", "http://beta.example/b", "https://alpha.example/c", "https://www.alpha.example/d"];
    let raw: Vec<String> = head.iter().map(|s| (*s).to_owned()).chain((head.len()..131_100).map(|i| format!("https://z{i:06}.example/p"))).collect();
    let fp_entry = q28_fc_entry(&raw.iter().map(String::as_str).collect::<Vec<_>>());
    let rounds: Vec<_> = (0..4_u32).map(|r| (0, vec![(1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (100 + r, 1)])).collect();
    let reuse_resolves = std::cell::Cell::new(usize::MAX);
    let before = |i: usize, _: &Arc<dyn MemoryPool>| match i {
        1 => fp_entry.reset_resolve_block_calls(),
        4 => reuse_resolves.set(fp_entry.resolve_block_calls()),
        _ => {}
    };
    let dict = (DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)), true, false);
    let (map, cache_bytes) = q28_flush_rounds(16 << 20, vec![dict], &rounds, false, &before);
    assert_eq!(reuse_resolves.get(), 3, "later rounds derive only their new code; split alpha runs merge by prepared class");
    assert!(cache_bytes > 0 && cache_bytes < raw.len() * size_of::<super::DerivedCodeCacheEntry>(), "first flush prepares without a dense table");
    assert_eq!(map.get("alpha.example").map(|g| (g.1, g.2.as_str())), Some((48, "http://alpha.example/a1")));
    assert_eq!(map.get("beta.example").map(|g| g.1), Some(12));
    assert_eq!(map.len(), 6, "alpha, beta, and one new host per round");
}

/// One-touch codes of a 200,000-code dictionary stop growing the sparse mapping at its cap,
/// keeping the cache under a quarter of the dense table, with exact per-host results.
#[test]
fn q28_adversarial_sparse_dictionary_prepares_touched_codes_without_dense_table() {
    let vals: Vec<String> = (0..200_000).map(|i| format!("https://h{i:06}.example/p")).collect();
    let dict = (q28_vbv_slice(&vals.iter().map(String::as_str).collect::<Vec<_>>()), false, false);
    let rounds: Vec<_> = (0..4_u32).map(|r| (0, (r * 8_000..(r + 1) * 8_000).map(|c| (c, 1)).collect())).collect();
    let (map, cache_bytes) = q28_flush_rounds(64 << 20, vec![dict], &rounds, false, &|_, _| ());
    assert!(cache_bytes < vals.len() * size_of::<super::DerivedCodeCacheEntry>() / 4, "one-touch codes must not pay for every code");
    assert_eq!(map.len(), 32_000);
    for (c, s) in vals.iter().enumerate().take(32_000) {
        assert_eq!(map.get(&format!("h{c:06}.example")), Some(&(s.chars().count() as f64, 1, s.clone())));
    }
}

/// A small recurring subset (1,000 of 200,000 codes) hit for 30 rounds proves reuse but
/// not coverage, so it stays in the compact sparse mapping instead of a dense table.
#[test]
fn q28_repeated_small_subset_of_large_dictionary_stays_sparse() {
    let vals: Vec<String> = (0..200_000).map(|i| format!("https://h{i:06}.example/p")).collect();
    let dict = (q28_vbv_slice(&vals.iter().map(String::as_str).collect::<Vec<_>>()), false, false);
    let rounds = vec![(0, (0..1_000_u32).map(|c| (c * 200, 1)).collect::<Vec<_>>()); 30];
    let (map, cache_bytes) = q28_flush_rounds(64 << 20, vec![dict], &rounds, false, &|_, _| ());
    assert!(cache_bytes > 0 && cache_bytes < vals.len() * size_of::<super::DerivedCodeCacheEntry>() / 16, "no dense promotion");
    assert_eq!(map.len(), 1_000);
    assert_eq!(map.get("h199800.example").map(|g| (g.1, g.2.as_str())), Some((30, "https://h199800.example/p")));
}

/// Cached hits keep byte-order `MIN` over an unsorted dictionary, empty-string filtering,
/// and trailing-newline handling identical to the uncached reference.
#[test]
fn q28_unsorted_min_empty_and_newline_match_uncached_reference() {
    let vals = ["https://www.alpha.example/z", "", "http://alpha.example/m", "http://alpha.example/a", "https://alpha.example/x\n", "https://beta.example/q"];
    let dict = || vec![(q28_vbv_slice(&vals), false, true)];
    let rounds: Vec<_> = (1..=4_u64).map(|r| (0, (0..6_u32).map(|c| (c, r + u64::from(c))).collect())).collect();
    let (cached, _) = q28_flush_rounds(16 << 20, dict(), &rounds, true, &|_, _| ());
    assert_eq!(cached, q28_flush_rounds(16 << 20, dict(), &rounds, false, &|_, _| ()).0);
    assert_eq!(cached.get("alpha.example").map(|g| g.2.as_str()), Some("http://alpha.example/a"), "byte order, not code order");
    assert!(!cached.contains_key(""), "empty strings stay filtered on cache hits");
}

/// Reused, well-covered codes promote to a dense table under a roomy pool; a 2 MiB pool
/// refuses that admission (half-pool headroom), keeps identical sparse output, and
/// freezes the mapping lookup-only so an unseen code and class stay uncached.
#[test]
fn q28_promotion_admission_refusal_keeps_identical_sparse_output() {
    let vals: Vec<String> = (0..80_000).map(|i| format!("https://h{}.example/p{i:05}", i % 4)).collect();
    let dict = || vec![(q28_vbv_slice(&vals.iter().map(String::as_str).collect::<Vec<_>>()), false, false)];
    let rounds = vec![(0, (0..7_000_u32).map(|c| (c, 1)).collect::<Vec<_>>()); 5];
    let every_code = vals.len() * size_of::<super::DerivedCodeCacheEntry>();
    let (roomy, roomy_bytes) = q28_flush_rounds(64 << 20, dict(), &rounds, true, &|_, _| ());
    let (tight, tight_bytes) = q28_flush_rounds(2 << 20, dict(), &rounds, true, &|_, _| ());
    assert!(roomy_bytes >= every_code && tight_bytes < every_code, "a refused admission keeps the bounded footprint");
    assert_eq!(roomy, tight);
    assert_eq!(tight.get("h0.example").map(|g| (g.1, g.2.as_str())), Some((8_750, "https://h0.example/p00000")));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let (mut cache, key) = (super::DerivedDictCodeCache::new(&pool), super::DictIdentity::backing(1, 1, 80_000));
    let valid = super::DerivedCodeCacheEntry::STATE_VALID;
    let entry = |c: u32| super::DerivedCodeCacheEntry { fp: [u64::from(c), 1], orig_len_u32: 8, rep_code: c, predicate_pass: valid };
    assert!(cache.activate_dict(key, 80_000).is_some());
    (0..7_000).for_each(|c| cache.insert(key, entry(c)));
    cache.active.as_mut().expect("active").1.hits = 80_000;
    let h = cache.activate_dict(key, 80_000).expect("active");
    assert!(h.table.frozen && h.table.dense.is_empty(), "a refused promotion freezes the sparse mapping");
    h.table.insert_class([9, 9], 9, h.budget, h.inactive);
    assert!(!h.table.classes.contains_key(&super::Fp128Key([9, 9])), "an unseen class stays uncached");
    cache.insert(key, entry(7_500));
    assert!(cache.get(key, 7_500).is_none() && cache.get(key, 0).is_some(), "an unseen code stays uncached");
    drop(cache);
    assert_eq!(pool.reserved(), 0);
}

/// Pool whose first armed `try_grow` runs a rival worker's whole cache admission between
/// the caller's half-pool check and its own growth, as two racing workers would.
struct RacingPool {
    /// Pool every reservation call delegates to.
    inner: GreedyMemoryPool,
    /// Set until the first `try_grow`, which then runs the rival admission once.
    armed: std::sync::atomic::AtomicBool,
    /// Rival worker cache whose admission lands between check and growth.
    rival: std::sync::Mutex<Option<super::DerivedDictCodeCache>>,
}

impl std::fmt::Debug for RacingPool {
    /// Formats the pool by name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("RacingPool") }
}

impl std::fmt::Display for RacingPool {
    /// Formats the pool by name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("RacingPool") }
}

impl MemoryPool for RacingPool {
    /// Names the racing pool.
    fn name(&self) -> &'static str { "RacingPool" }
    /// Grows the inner pool.
    fn grow(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) { self.inner.grow(r, n); }
    /// Shrinks the inner pool.
    fn shrink(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) { self.inner.shrink(r, n); }
    /// Reports the inner pool's reserved bytes.
    fn reserved(&self) -> usize { self.inner.reserved() }
    /// Reports the inner pool's finite limit, which the half-pool check reads.
    fn memory_limit(&self) -> super::MemoryLimit { self.inner.memory_limit() }
    /// Runs the armed rival admission once, then tries the inner pool.
    ///
    /// # Errors
    ///
    /// Returns the inner pool's error when it cannot reserve `n` bytes.
    fn try_grow(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) -> datafusion::error::Result<()> {
        if self.armed.swap(false, Ordering::SeqCst) {
            let mut rival = self.rival.lock().expect("rival");
            assert!(rival.as_mut().expect("rival cache").budget.try_admit(3 << 20), "the rival admits first");
        }
        self.inner.try_grow(r, n)
    }
}

/// Two workers race 3 MiB cache admissions on one 8 MiB pool: both pass the half-pool
/// check, the rival grows first, and the later grower rolls back without leaking.
#[test]
fn q28_concurrent_cache_admissions_never_exceed_half_pool() {
    let racing = Arc::new(RacingPool { inner: GreedyMemoryPool::new(8 << 20), armed: false.into(), rival: None.into() });
    let pool: Arc<dyn MemoryPool> = Arc::clone(&racing) as _;
    *racing.rival.lock().expect("rival") = Some(super::DerivedDictCodeCache::new(&pool));
    let mut cache = super::DerivedDictCodeCache::new(&pool);
    racing.armed.store(true, Ordering::SeqCst);
    assert!(!cache.budget.try_admit(3 << 20), "the later admission must not push the pool past half");
    assert_eq!((cache.budget.res.reserved(), pool.reserved()), (0, 3 << 20));
    drop((cache, racing.rival.lock().expect("rival").take()));
    assert_eq!(pool.reserved(), 0, "rolled-back and rival reservations leave nothing behind");
}

/// Weighted `AVG(LENGTH)`, `COUNT`, and `MIN` over two alternating large nullable
/// dictionaries (non-URL, empty, newline, and multibyte rows) match DataFusion under a
/// roomy pool and under a tight grant that refuses part of the cache.
#[tokio::test]
async fn q28_weighted_avg_matches_datafusion_across_overlapping_dictionaries_and_tight_grants() {
    let heads: [&[Option<&str>]; 2] = [
        &[Some("https://www.caf\u{e9}.example/\u{fc}ber"), None, Some(""), Some("plain-non-url"), Some("https://alpha.example/x\n"), Some("http://alpha.example/a"), Some("ftp://alpha.example/f")],
        &[Some("http://alpha.example/b"), Some("https://caf\u{e9}.example/z"), Some("https://beta.example/q"), None, Some("http://alpha.example/\u{4e16}\u{754c}"), Some(""), Some("https://beta.example/a")],
    ];
    let vals: Vec<Vec<Option<String>>> = heads.iter().enumerate().map(|(d, head)| {
        let fill = (head.len()..131_100).map(|i| Some(format!("https://d{d}.example/p{i:06}")));
        head.iter().map(|s| s.map(str::to_owned)).chain(fill).collect()
    }).collect();
    let rounds: Vec<_> = (0..6_u32).map(|r| ((r % 2) as usize, (0..7).map(|c| (c, u64::from(r + c + 1))).chain((200..6_200).map(|c| (c + r / 2, 1))).collect())).collect();
    let expected = q28_rounds_reference(&vals, &rounds).await;
    let cache_bytes = [64 << 20, Q28_TIGHT_POOL_BYTES].map(|pool_bytes| {
        let dicts = vals.iter().map(|v| (q28_vbv_nullable(v), false, true)).collect();
        let (actual, cache_bytes) = q28_flush_rounds(pool_bytes, dicts, &rounds, false, &|_, _| ());
        assert_q28_parity(&actual, &expected);
        cache_bytes
    });
    assert!(cache_bytes[1] < cache_bytes[0], "the tight grant must refuse part of the cache");
    assert!(expected.contains_key("https://alpha.example/x\n") && expected.contains_key("plain-non-url"), "unmatched rows keep their bytes");
    assert_eq!(expected.get("alpha.example").map(|g| g.1), Some(60));
}

/// A peer consumer takes every unreserved byte of a tight shared pool mid-scan, leaving
/// only memory the optional derived cache holds (all a streaming worker would need): the
/// next high-cardinality rounds spill `T1` and grow the BlockStore by reclaiming the
/// cache, matching the roomy result with every reservation released.
#[test]
fn q28_tight_pool_reclaims_derived_cache_for_block_store_growth() {
    let vals: Vec<String> = (0..140_000).map(|i| format!("https://h{i:06}.example/p")).collect();
    let dict = || vec![(q28_vbv_slice(&vals.iter().map(String::as_str).collect::<Vec<_>>()), false, false)];
    let rounds: Vec<_> = [0, 10_000, 20_000, 25_000, 30_000].windows(2).map(|b| (0, (b[0]..b[1]).map(|c| (c, 1)).collect())).collect();
    let peer = std::cell::RefCell::new(None);
    let squeeze = |i: usize, pool: &Arc<dyn MemoryPool>| match i {
        2 => {
            let mut res = FusedReservation::new("peer", pool);
            res.try_grow((8 << 20) - pool.reserved()).expect("peer takes the rest");
            *peer.borrow_mut() = Some(res);
        }
        4 => drop(peer.borrow_mut().take()),
        _ => {}
    };
    let (roomy, roomy_cache) = q28_flush_rounds(64 << 20, dict(), &rounds, false, &|_, _| ());
    let (tight, tight_cache) = q28_flush_rounds(8 << 20, dict(), &rounds, false, &squeeze);
    assert!(roomy_cache > 0 && tight_cache == 0, "mandatory BlockStore growth must reclaim the optional cache");
    assert_eq!(tight, roomy);
    assert_eq!(tight.len(), 30_000);
}

/// An alpha run spanning two chunks of one drain aggregates into one group with its byte-order
/// `MIN`, and once codes are prepared (sparse, then promoted dense) no round reads source bytes.
///
/// # Panics
/// Panics when a chunk boundary flushes the carried alpha run, a prepared round reads source
/// bytes, the mapping never promotes, or the merged groups differ.
#[test]
fn q28_dense_walk_carries_run_across_chunks_without_source_reads() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (shared, mut t1_buf, mut cw_buf) = make_q28_cw_worker_parts(&pool, None);
    let fp_entry = q28_fc_entry(&["", "http://alpha.example/a", "http://alpha.example/b", "http://www.alpha.example/z", "https://beta.example/b"]);
    let (id_key, mut entry) = q28_entry(DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)), true, false);
    entry.drains_done = 1;
    let mut w = open_q28_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool, id_key, entry.clone());
    let (pred, chunks) = (shared.spec.vortex_source.predicate(), [vec![(1, 1), (2, 2)], vec![(3, 3)], vec![(4, 4)]]);
    for round in 0_u64..3 {
        fp_entry.reset_resolve_block_calls();
        // Carried run after each chunk: alpha 3, alpha 6 (no boundary flush), then beta 4.
        for (i, (chunk, carried)) in chunks.iter().zip([3, 6, 4]).enumerate() {
            w.flush_borrowed_live_code_chunk(id_key, &entry, chunk, pred, true).expect("chunk");
            let s = &w.chunk_scratch;
            let mut buckets: Vec<u64> = s.table.buckets.iter().map(|b| b.count).collect();
            let mut want: Vec<u64> = [6 * (round + u64::from(i == 2)), 4 * round].into_iter().filter(|&c| c > 0).collect();
            buckets.sort_unstable();
            want.sort_unstable();
            assert_eq!((s.carried.active, s.carried.count, buckets), (true, carried, want), "round {round} chunk {i}");
        }
        assert!(round == 0 || fp_entry.resolve_block_calls() == 0, "round {round}: prepared codes must not read source bytes");
    }
    assert!(!w.derived_caches.active.as_ref().expect("active").1.dense.is_empty(), "precondition: reuse promoted the mapping");
    w.flush_active_borrowed().expect("flush");
    let map = merge_q28_worker_batches(w, &shared, &pool);
    assert_eq!(map.get("alpha.example").map(|g| (g.1, g.2.as_str())), Some((18, "http://alpha.example/a")));
    assert_eq!((map.get("beta.example").map(|g| g.1), map.len()), (Some(12), 2));
    drop(shared);
    assert_eq!(pool.reserved(), 0);
}

/// A dictionary whose every entry the predicate rejects (empty or NULL) yields no group on
/// the uncached, sparse, and dense walks alike.
///
/// # Panics
/// Panics when any walk emits a group for a rejected entry.
#[test]
fn q28_all_rejected_predicate_yields_no_groups_on_every_walk() {
    let dict = || vec![(q28_vbv_nullable(&[Some(String::new()), None, Some(String::new())]), false, true)];
    let rounds = vec![(0, vec![(0, 3), (1, 2), (2, 1)]); 5];
    for cached in [false, true] {
        assert!(q28_flush_rounds(16 << 20, dict(), &rounds, cached, &|_, _| ()).0.is_empty(), "cached={cached}");
    }
}

/// A sparse mapping stopped at its cap promotes once its prepared codes are reused (each hit
/// again, `dict_len / 8` hits in all), however many cap-excluded codes missed; the dense
/// array then prepares those codes too.
///
/// # Panics
/// Panics when the cap does not bound the sparse mapping, reuse does not promote it, the dense
/// array rejects a cap-excluded code, or the cache leaks pool reservation.
#[test]
fn q28_capped_sparse_mapping_promotes_on_reuse_of_prepared_codes() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (mut cache, key) = (super::DerivedDictCodeCache::new(&pool), super::DictIdentity::backing(1, 1, 80_000));
    let entry = |c: u32| super::DerivedCodeCacheEntry { fp: [u64::from(c), 1], orig_len_u32: 8, rep_code: c, predicate_pass: super::DerivedCodeCacheEntry::STATE_VALID };
    assert!(cache.activate_dict(key, 80_000).is_some());
    (0..80_000).for_each(|c| cache.insert(key, entry(c)));
    let table = &mut cache.active.as_mut().expect("active").1;
    assert!(table.sparse.len() < 40_000 && !table.frozen, "the sparse cap keeps most codes unprepared");
    table.hits = 10_000;
    let h = cache.activate_dict(key, 80_000).expect("active");
    assert_eq!(h.table.dense.len(), 80_000, "reuse of a covered mapping promotes it");
    cache.insert(key, entry(79_999));
    assert!(cache.get(key, 79_999).is_some(), "a cap-excluded code is prepared once dense");
    drop(cache);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies 2x4 dispatch, `front_light_summary`, mode isolation, concurrent spans, parity, and `COUNT(url)` exclusion.
///
/// # Panics
///
/// Panics if mode isolation, dispatch attribution, span correlation, or parity fails.
#[test]
fn compact_route_diagnostics_and_mode_isolation() {
    use crate::engine::owner::recovery_tests::{WorkDiagEvent, capture_work_diag};
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    let (store, fgs, schema, session, exp, _) = rt.block_on(build_q34_q13_vortex_fixture());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let env = RuntimeEnvBuilder::new().with_memory_pool(Arc::clone(&pool)).build_arc().expect("env");
    env.register_object_store(ObjectStoreUrl::parse("memory://test/").expect("url").as_ref(), store);
    let ctx = SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), env);
    let off = crate::diagnostics::lock_work_diagnostics_off_for_test();
    assert!(capture_work_diag(|| rt.block_on(verify_q34_constant_projection_top_k(&schema, fgs.clone(), &session, &ctx, exp.clone()))).1.is_empty());
    drop(off);
    let _on = rt.block_on(crate::diagnostics::enable_work_diagnostics_for_test());
    let c2x4 = |ev: &[WorkDiagEvent], req: Option<u64>| (ev.iter().filter(|(n, _, _)| n == "compact_kernel_dispatch").count(), ev.iter().filter(|(n, _, f)| n == "owner_work_summary" && req.is_none_or(|id| f.get("span_req") == Some(&id)) && f.get("compact_kernel_2x4_blocks").copied().unwrap_or(0) > 0 && f.get("compact_kernel_2x4_records").copied().unwrap_or(0) > 0).count());
    let ((p1, p2), evs) = capture_work_diag(|| rt.block_on(async {
        use tracing::Instrument as _;
        let run = |id| collect(Arc::new(make_exec(&schema, fgs.clone(), &session, AggregateOutputMode::Single, None)), ctx.task_ctx()).instrument(tracing::info_span!("req", req = id));
        tokio::join!(run(42_u64), run(43_u64))
    }));
    assert_eq!((batches_to_map(&p1.expect("p1")), batches_to_map(&p2.expect("p2"))), (exp.clone(), exp.clone()));
    for id in [42_u64, 43_u64] {
        let fl: Vec<_> = evs.iter().filter(|(n, _, f)| n == "front_light_summary" && f.get("span_req") == Some(&id)).collect();
        assert_eq!((fl.len(), fl[0].2["fallback_calls"], fl[0].2["fallback_ns"], c2x4(&evs, Some(id)).1 > 0), (1, 0, 0, true));
    }
    assert!(c2x4(&evs, None).0 == 0 && c2x4(&evs, None).1 >= 2 && evs.iter().filter(|(n, _, _)| n == "owner_work_summary").count() >= 2);
    let q34_ev = capture_work_diag(|| rt.block_on(verify_q34_constant_projection_top_k(&schema, fgs.clone(), &session, &ctx, exp))).1;
    let mut cn_spec = make_spec(&schema, fgs, &session, AggregateOutputMode::Single);
    cn_spec.aggs = vec![DictGroupAggKind::CountSameCol];
    let cn_ev = capture_work_diag(|| rt.block_on(collect(Arc::new(FusedDictGroupExec::from_spec(cn_spec)), ctx.task_ctx())).expect("cn")).1;
    assert_eq!((c2x4(&q34_ev, None).0, c2x4(&q34_ev, None).1 > 0, q34_ev.iter().any(|(n, _, _)| n == "front_light_summary"), c2x4(&cn_ev, None), pool.reserved()), (0, true, true, (0, 0), 0));
}
