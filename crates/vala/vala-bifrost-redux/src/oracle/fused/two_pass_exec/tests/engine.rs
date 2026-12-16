// ============================================================================
// Engine Pass-2 (`T1` + `BlockStore` + `OwnerFold`) unit & SQL parity tests
// ============================================================================

/// Verifies Q18 `(Int64, Int64, Utf8, COUNT(*))` compiles into the 7-word
/// non-validity [`EnginePass2Layout`], riders enable validity, and multi-string
/// shapes decline engine Pass 2 cleanly for [`CompositeGroupTable`] fallback.
#[tokio::test]
async fn engine_pass2_q18_layout_and_multi_string_fallback_contract() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(false);
    let files = write_q18_test_files(&fixture, tenant, &schema, false).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(2),
    }
    .register(&ctx, "hits");

    let q18_sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
                   phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
                   ORDER BY c DESC, user_id ASC LIMIT 10";
    let q18_plan = fuse_vortex_plans(attach_q18_test_scan_stats(
        plan_sql(&ctx, q18_sql).await,
        Some(19_800),
        false,
    ));
    let q18_exec = q18_plan
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("Q18 plans as FusedTwoPassTopKExec");
    assert!(supports_engine_pass2(&q18_exec.spec));
    let layout = EnginePass2Layout::try_from_spec(&q18_exec.spec)
        .expect("layout")
        .expect("eligible");
    assert_eq!(layout.record_desc.words, 7);
    assert!(layout.record_desc.validity.is_none());
    assert!(layout.use_native_count_topk(10, q18_exec.spec.admission_spec.secondary_order()));

    let rider_sql = "SELECT user_id, phrase, COUNT(*) AS c, SUM(ip) AS s, AVG(ip) AS a \
                     FROM hits GROUP BY user_id, phrase ORDER BY c DESC LIMIT 5";
    let rider_plan = fuse_vortex_plans(plan_sql(&ctx, rider_sql).await);
    let rider_exec = rider_plan
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("rider shape plans as FusedTwoPassTopKExec");
    let rider_layout = EnginePass2Layout::try_from_spec(&rider_exec.spec)
        .expect("rider layout")
        .expect("rider eligible");
    assert!(rider_layout.record_desc.validity.is_some());

    let multi_str_sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                         FROM hits GROUP BY user_id, url, phrase ORDER BY c DESC LIMIT 5";
    let multi_plan = fuse_vortex_plans(plan_sql(&ctx, multi_str_sql).await);
    let multi_exec = multi_plan
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("multi-str plans as FusedTwoPassTopKExec");
    assert!(!supports_engine_pass2(&multi_exec.spec));
}

/// Verifies Q18 executes end-to-end through Engine Pass 2 with exact SQL parity
/// across `W = 1` and `W = 4`, zero full-string fallback rows on Vortex Dict
/// columns, and full memory pool release (`reserved() == 0`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_pass2_q18_zero_string_fallback_and_parity_across_workers() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(false);
    let files = write_q18_test_files(&fixture, tenant, &schema, false).await;

    for width in [1_usize, 4] {
        let ctx =
            SessionContext::new_with_config(SessionConfig::new().with_target_partitions(width));
        MultiFileTable {
            schema: Arc::clone(&schema),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: files.clone(),
            max_partitions: Some(width),
        }
        .register(&ctx, "hits");
        let sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
                   phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
                   ORDER BY c DESC, user_id ASC LIMIT 10";
        let fused = assert_two_pass_sql_parity_with_stats(
            &ctx,
            sql,
            |p| attach_q18_test_scan_stats(p, Some(19_800), false),
            true,
            false,
        )
        .await;
        assert_eq!(
            plan_metric_sum(fused.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC),
            0,
            "Q18 Dict strings must resolve via PreparedDictBinding at W={width}"
        );
    }
}

/// Verifies Engine Pass 2 handles `DESC NULLS FIRST` + `OFFSET` end-to-end on
/// `ResultForm::Runs` and lexical `Bytes` boundary tie-breaking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_pass2_desc_nulls_first_offset_and_bytes_ties() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(false);
    let files = write_q18_test_files(&fixture, tenant, &schema, false).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(2),
    }
    .register(&ctx, "hits");
    let sql_desc = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
                    phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
                    ORDER BY c DESC, user_id DESC NULLS FIRST LIMIT 5 OFFSET 2";
    let _ = assert_two_pass_sql_parity_with_stats(
        &ctx,
        sql_desc,
        |p| attach_q18_test_scan_stats(p, Some(19_800), false),
        true,
        false,
    )
    .await;

    let mut reg = WorkerTextRegistry::new(0);
    let (rep_a, rep_z) = (
        reg.intern_raw_bytes(b"alpha").expect("a"),
        reg.intern_raw_bytes(b"zeta").expect("z"),
    );
    let parts = vec![reg.into_parts()];
    let desc = RecordDesc::try_new(3, 3, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("desc");
    let cmp = KeyTieCmp::try_composite(
        &[KeyComponent {
            order: KeyWordOrder::Fingerprint128,
            null_bit: Some(0),
        }],
        Some(2),
    )
    .expect("cmp");
    let layout = EnginePass2Layout {
        record_desc: desc,
        key_cmp: cmp,
        flags_word: Some(2),
        cols_by_orig_pos: vec![EngineGroupColInfo {
            orig_pos: 0,
            scan_col: 0,
            kind: EngineGroupKind::Bytes,
            key_word: 0,
            null_bit: 0,
        }],
        fixed_col_positions: Vec::new(),
        str_col_pos: Some(0),
        min_code_slot: Some(1),
        rider_slots: Vec::new(),
        scalar_is_bytes: true,
    };
    let (fa, fz) = (fp128_bytes(b"alpha"), fp128_bytes(b"zeta"));
    let pool_tmp: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut cands = EngineCandidateBuf::new(5, "test_cands", &pool_tmp);
    for row in [
        [fa[0], fa[1], 0, 5, rep_a],
        [fz[0], fz[1], 0, 5, rep_z],
        [0, 0, 1, 5, MINCODE_NONE],
    ] {
        cands.extend_records(&row).expect("cand");
    }
    let out = resolve_final_winners_slice(
        &layout,
        SecondaryScalarOrder::Desc { nulls_first: true },
        2,
        0,
        &parts,
        cands,
        &pool_tmp,
    )
    .expect("resolve");
    let keys: Vec<Option<&[u8]>> = out.entries.iter().map(|(_, b)| b.as_deref()).collect();
    assert_eq!(keys, vec![None, Some(b"zeta".as_slice())]);
}

/// Verifies Engine Pass 2 executes `SUM`, `AVG`, `MIN`, `MAX`, and `COUNT(col)`
/// riders with exact SQL parity including all-NULL rider groups.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_pass2_riders_all_null_and_mixed_values_parity() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("k", DataType::Int64, false),
        Field::new("s", DataType::Utf8, true),
        Field::new("v_i32", DataType::Int32, true),
        Field::new("v_f64", DataType::Float64, true),
    ]));
    let b1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_i64, 2, 3, 4, 5, 6, 7]).with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from(vec![10, 10, 10, 20, 20, 30, 40])),
            Arc::new(StringArray::from(vec![
                Some("a"), Some("a"), Some("a"), Some("b"), Some("b"), None, Some("d"),
            ])),
            Arc::new(Int32Array::from(vec![
                Some(5), None, Some(15), None, None, Some(9), Some(1),
            ])),
            Arc::new(Float64Array::from(vec![
                Some(1.5), Some(2.5), None, None, None, Some(3.0), Some(4.0),
            ])),
        ],
    )
    .expect("b1");
    let f1 = fixture
        .write_vortex_batch(tenant, "riders_engine.vortex", &b1)
        .await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![f1],
        max_partitions: Some(2),
    }
    .register(&ctx, "tbl");

    let sql = "SELECT k, s, COUNT(*) AS c, COUNT(v_i32) AS c_i, SUM(v_i32) AS sum_i, \
               AVG(v_i32) AS avg_i, MIN(v_i32) AS min_i, MAX(v_f64) AS max_f \
               FROM tbl GROUP BY k, s ORDER BY c DESC, k ASC LIMIT 3";
    let _ = assert_two_pass_sql_parity_with_stats(
        &ctx,
        sql,
        |p| attach_q18_test_scan_stats(p, Some(19_800), false),
        true,
        false,
    )
    .await;
}

/// Verifies `resolve_winning_bytes_verified` fails closed with `Internal` if a
/// resolved string representative mismatches the stored 128-bit fingerprint.
#[test]
fn engine_pass2_fingerprint_mismatch_returns_internal_error() {
    let mut reg = WorkerTextRegistry::new(0);
    let rep_word = reg.intern_raw_bytes(b"actual_value").expect("intern");
    let worker_parts = vec![reg.into_parts()];
    let desc = RecordDesc::try_new(3, 3, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("desc");
    let key_cmp = KeyTieCmp::try_composite(
        &[KeyComponent {
            order: KeyWordOrder::Fingerprint128,
            null_bit: Some(0),
        }],
        Some(2),
    )
    .expect("cmp");
    let layout = EnginePass2Layout {
        record_desc: desc,
        key_cmp,
        flags_word: Some(2),
        cols_by_orig_pos: vec![EngineGroupColInfo {
            orig_pos: 0,
            scan_col: 0,
            kind: EngineGroupKind::Bytes,
            key_word: 0,
            null_bit: 0,
        }],
        fixed_col_positions: Vec::new(),
        str_col_pos: Some(0),
        min_code_slot: Some(1),
        rider_slots: Vec::new(),
        scalar_is_bytes: true,
    };
    let rec = vec![0xDEAD_BEEF_u64, 0xCAFE_BABE_u64, 0_u64, 5_u64, rep_word];
    let err = resolve_winning_bytes_verified(&layout, &worker_parts, &rec)
        .expect_err("fingerprint mismatch must error");
    assert!(matches!(err, DataFusionError::Internal(_)));
}

/// Verifies non-null Q18 schemas compact `EnginePass2Layout` to 6 words and
/// `execute_engine_pass2` matches `CompositeGroupTable` (`run_pass2_parallel_topk`)
/// row-for-row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_pass2_nonnull_6_words_and_composite_equivalence() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())), false),
        Field::new("user_id", DataType::Int64, false),
        Field::new("event_time", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, false),
    ]));
    let (mut uids, mut etimes, mut phrases) = (Vec::new(), Vec::new(), Vec::new());
    for g in 0..16_i64 {
        let uid = g / 6;
        let m = i32::try_from((g / 2) % 3).unwrap_or(0) * 60;
        let p = format!("p{}", g % 2);
        for _ in 0..=(g * 3 + 5) {
            uids.push(uid);
            etimes.push(m);
            phrases.push(p.clone());
        }
    }
    let n = uids.len();
    let b = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(vec![1_i64; n]).with_timezone("UTC")),
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int32Array::from(etimes)),
            Arc::new(StringArray::from(phrases)),
        ],
    ).expect("batch");
    let file = fixture.write_vortex_batch(tenant, "q18_nonnull.vortex", &b).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![file],
        max_partitions: Some(4),
    }
    .register(&ctx, "hits");
    let sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
               phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
               ORDER BY c DESC, user_id ASC LIMIT 10";
    let exec = fuse_vortex_plans(attach_q18_test_scan_stats(
        plan_sql(&ctx, sql).await,
        Some(19_800),
        false,
    ));
    let tp = exec.downcast_ref::<FusedTwoPassTopKExec>().expect("tp");
    let layout = EnginePass2Layout::try_from_spec(&tp.spec).expect("l").expect("e");
    assert_eq!(layout.record_desc.words, 6);
    assert!(layout.flags_word.is_none());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let store = ctx.runtime_env().object_store(&tp.spec.file_scan_config.object_store_url).expect("os");
    let admit = Arc::new(run_pass1_parallel(&tp.spec, &store, None, &pool, 4, None, &TwoPassSubstrateMetrics::default()).await.expect("p1"));
    let (eng_batch, eng_res) = execute_engine_pass2(EnginePass2Args {
        spec: Arc::clone(&tp.spec), object_store: Arc::clone(&store), pool: Arc::clone(&pool),
        admission: Arc::clone(&admit), diag_metrics: None, substrate: TwoPassSubstrateMetrics::default(),
        attempt_cancel: None, target_partitions: 4,
    }).await.expect("eng");
    let pass2_cfg = Arc::new(Pass2WorkerConfig {
        rider_kinds: Arc::from([]), spec: Arc::clone(&tp.spec), object_store: store,
        pool: Arc::clone(&pool), admission: admit, diag: None, substrate: TwoPassSubstrateMetrics::default(),
    });
    let comp_wins = run_pass2_parallel_topk(pass2_cfg, None, 4).await.expect("comp");
    let (comp_batch, comp_res) = emit_two_pass_output_batch(&tp.spec, comp_wins, &pool, None).expect("emit");
    assert_eq!(eng_batch.num_rows(), comp_batch.num_rows());
    assert_eq!(format!("{eng_batch:?}"), format!("{comp_batch:?}"));
    drop((eng_batch, eng_res, comp_batch, comp_res));
    assert_eq!(pool.reserved(), 0);
}

fn find_two_pass_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<&FusedTwoPassTopKExec> {
    if let Some(tp) = plan.downcast_ref::<FusedTwoPassTopKExec>() {
        return Some(tp);
    }
    plan.children()
        .into_iter()
        .find_map(find_two_pass_exec)
}

/// Verifies leading unprojected columns do not misalign `flags_word` detection
/// and nullable trailing groups keep `NULL` and `0` separate across 16 owners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_pass2_projected_nullable_tail_separates_null_and_zero_at_16_partitions() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())), false),
        Field::new("pad_unproj", DataType::Int64, false),
        Field::new("user_id", DataType::Int64, false),
        Field::new("event_time", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, false),
        Field::new("tag", DataType::Int32, true),
    ]));
    let (mut uids, mut etimes, mut phrases, mut tags) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for g in 0..24_i64 {
        let uid = g / 2;
        let t = if g % 2 == 0 { None } else { Some(0_i32) };
        for _ in 0..=(g * 2 + 3) {
            uids.push(uid);
            etimes.push(0);
            phrases.push("p0".to_owned());
            tags.push(t);
        }
    }
    let n = uids.len();
    let b = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(vec![1_i64; n]).with_timezone("UTC")),
            Arc::new(Int64Array::from(vec![9_i64; n])),
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int32Array::from(etimes)),
            Arc::new(StringArray::from(phrases)),
            Arc::new(Int32Array::from(tags)),
        ],
    )
    .expect("batch");
    let file = fixture.write_vortex_batch(tenant, "q18_null_zero.vortex", &b).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(16));
    MultiFileTable { schema, warehouse: Arc::clone(&fixture.warehouse), tenant, files: vec![file], max_partitions: Some(16) }
        .register(&ctx, "hits");
    let sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
               phrase, tag, COUNT(*) AS c FROM hits \
               GROUP BY user_id, m, phrase, tag ORDER BY c DESC, user_id ASC LIMIT 12";
    let exec = fuse_vortex_plans(attach_q18_test_scan_stats(
        plan_sql(&ctx, sql).await,
        Some(19_800),
        false,
    ));
    let tp = find_two_pass_exec(&exec).unwrap_or_else(|| {
        panic!("expected FusedTwoPassTopKExec in:\n{}", displayable(exec.as_ref()).indent(true));
    });
    let layout = EnginePass2Layout::try_from_spec(&tp.spec).expect("l").expect("e");
    assert!(layout.flags_word.is_some());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let store = ctx.runtime_env().object_store(&tp.spec.file_scan_config.object_store_url).expect("os");
    let admit = Arc::new(run_pass1_parallel(&tp.spec, &store, None, &pool, 16, None, &TwoPassSubstrateMetrics::default()).await.expect("p1"));
    let (eng_batch, eng_res) = execute_engine_pass2(EnginePass2Args {
        spec: Arc::clone(&tp.spec), object_store: Arc::clone(&store), pool: Arc::clone(&pool),
        admission: Arc::clone(&admit), diag_metrics: None, substrate: TwoPassSubstrateMetrics::default(),
        attempt_cancel: None, target_partitions: 16,
    }).await.expect("eng");
    let pass2_cfg = Arc::new(Pass2WorkerConfig {
        rider_kinds: Arc::from([]), spec: Arc::clone(&tp.spec), object_store: store,
        pool: Arc::clone(&pool), admission: admit, diag: None, substrate: TwoPassSubstrateMetrics::default(),
    });
    let comp_wins = run_pass2_parallel_topk(pass2_cfg, None, 16).await.expect("comp");
    let (comp_batch, comp_res) = emit_two_pass_output_batch(&tp.spec, comp_wins, &pool, None).expect("emit");
    assert_eq!(eng_batch.num_rows(), 12);
    assert_eq!(format!("{eng_batch:?}"), format!("{comp_batch:?}"));
    drop((eng_batch, eng_res, comp_batch, comp_res));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a mixed-admission nullable `i64` admit set containing `0`, `42`, and
/// optionally `NULL`.
fn build_mixed_i64_admit_set(admit_null: bool, pool: &Arc<dyn MemoryPool>) -> CompactAdmitSet {
    let set = FlatU64AdmitSet::try_from_keys(
        vec![0_u64, 42_u64],
        admit_null,
        10,
        FusedReservation::new("test_a1_admit", pool),
        None,
    )
    .expect("build admit set");
    CompactAdmitSet::I64(set)
}

/// Return values from [`run_direct_i64_scalar_probe`].
struct DirectProbeTestResult {
    arrow_arr: Option<arrow::array::ArrayRef>,
    populated: bool,
    rows: Vec<u32>,
    vals: Vec<Option<i64>>,
}

/// Probes `field_arr[base_off..base_off + base_len]` directly into `DecodedFixedCol::I64`.
fn run_direct_i64_scalar_probe(
    field_arr: &vortex::array::ArrayRef,
    base_off: usize,
    base_len: usize,
    ancestor: &vortex::array::validity::Validity,
    admit_set: &CompactAdmitSet,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<DirectProbeTestResult> {
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let mut aux_res = FusedReservation::new("test_a1_aux", pool);
    let mut scratch = ScalarTileScratch::default();
    let mut admitted_rows = Vec::new();
    let mut fixed = DecodedFixedCol::I64 { vals: Vec::new() };
    let mut pctx = Pass2ScalarProbeCtx {
        admission: admit_set,
        aux_reservation: &mut aux_res,
        scratch: &mut scratch,
        admitted_rows: &mut admitted_rows,
        admitted_fixed: Some(&mut fixed),
        extra_fixed_bytes: 0,
        ctx: &mut vx_ctx,
        cancel: None,
    };
    let _ = pre_admit_aux_buffers(&mut pctx, (2, 0), base_len, true)?;
    let (arrow_arr, populated) =
        probe_vortex_scalar_column(field_arr, base_off, base_len, ancestor, &mut pctx)?;
    let DecodedFixedCol::I64 { vals } = fixed else {
        unreachable!("expected I64 DecodedFixedCol");
    };
    let peak_ok = aux_res.reserved() >= vals.capacity().saturating_mul(size_of::<Option<i64>>());
    assert!(peak_ok, "aux_reservation must cover DecodedFixedCol capacity");
    drop(scratch);
    drop(aux_res);
    Ok(DirectProbeTestResult {
        arrow_arr,
        populated,
        rows: admitted_rows,
        vals,
    })
}

/// Verifies Pass-2 prepared scalar probing populates `DecodedFixedCol::I64`
/// directly across nonzero span offsets, partial tiles, `0`, and `NULL`s.
#[test]
fn pass2_prepared_probe_direct_i64_partial_tiles_nulls_zero_and_offset() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let total = 1_200_usize;
    let raw: Vec<Option<i64>> = (0..total)
        .map(|i| match i % 5 {
            0 => Some(0),
            1 => None,
            2 => Some(42),
            3 => Some(-7),
            _ => Some(99),
        })
        .collect();
    let arr = PrimitiveArray::from_option_iter(raw.iter().copied()).into_array();
    let (base_off, base_len) = (17_usize, 1_100_usize);
    for admit_null in [false, true] {
        let admit = build_mixed_i64_admit_set(admit_null, &pool);
        let res = run_direct_i64_scalar_probe(
            &arr,
            base_off,
            base_len,
            &vortex::array::validity::Validity::NonNullable,
            &admit,
            &pool,
        )
        .expect("probe ok");
        assert!(res.arrow_arr.is_none());
        assert!(res.populated, "prepared primitive span must populate DecodedFixedCol");
        let expected: Vec<(u32, Option<i64>)> = raw[base_off..base_off + base_len]
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| {
                let ok = match v {
                    None => admit_null,
                    Some(x) => x == 0 || x == 42,
                };
                ok.then_some((u32::try_from(i).expect("u32"), v))
            })
            .collect();
        let actual: Vec<(u32, Option<i64>)> = res.rows.into_iter().zip(res.vals).collect();
        assert_eq!(actual, expected);
    }
}

/// Verifies `DecodedFixedCol::U64` direct population on partial tiles with
/// nonzero span offset and mixed admission.
#[test]
fn pass2_prepared_probe_direct_u64_partial_tile_and_offset() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let set = FlatU64AdmitSet::try_from_keys(
        vec![0_u64, 77_u64],
        false,
        8,
        FusedReservation::new("test_u64_admit", &pool),
        None,
    )
    .expect("admit");
    let admit = CompactAdmitSet::U64(set);
    let raw: Vec<u64> = (0..1_100_usize)
        .map(|i| match i % 3 {
            0 => 0,
            1 => 77,
            _ => 555,
        })
        .collect();
    let arr = PrimitiveArray::from_iter(raw.iter().copied()).into_array();
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let mut aux_res = FusedReservation::new("test_u64_aux", &pool);
    let mut scratch = ScalarTileScratch::default();
    let (mut rows, mut fixed) = (Vec::new(), DecodedFixedCol::U64 { vals: Vec::new() });
    let mut pctx = Pass2ScalarProbeCtx {
        admission: &admit,
        aux_reservation: &mut aux_res,
        scratch: &mut scratch,
        admitted_rows: &mut rows,
        admitted_fixed: Some(&mut fixed),
        extra_fixed_bytes: 0,
        ctx: &mut vx_ctx,
        cancel: None,
    };
    let _ = pre_admit_aux_buffers(&mut pctx, (1, 0), 1_050, true).expect("pre_admit");
    let (arrow_opt, populated) =
        probe_vortex_scalar_column(&arr, 23, 1_050, &vortex::array::validity::Validity::AllValid, &mut pctx)
            .expect("probe");
    assert!(arrow_opt.is_none() && populated);
    let DecodedFixedCol::U64 { vals } = fixed else {
        unreachable!("expected U64");
    };
    assert_eq!(vals.len(), rows.len());
    for (idx, val) in rows.iter().zip(vals.iter()) {
        assert_eq!(*val, Some(raw[23 + *idx as usize]));
    }
}

/// Verifies mixed chunked spans (Prepared + RunEnd) and unsupported-encoding
/// fallback clear `DecodedFixedCol` cleanly and preserve exact admitted rows.
#[test]
fn pass2_prepared_probe_mixed_chunked_and_fallback_clear_fixed_col() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, ChunkedArray, RunEnd};
    use vortex::array::validity::Validity;
    use vortex::dtype::DType;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let admit = build_mixed_i64_admit_set(true, &pool);
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let prim_chunk = PrimitiveArray::from_option_iter([Some(0_i64), Some(1), None, Some(42)]).into_array();
    let ends = PrimitiveArray::from_iter([2_u32, 4]).into_array();
    let ree_vals = PrimitiveArray::from_option_iter([Some(42_i64), None]).into_array();
    let ree_chunk = RunEnd::try_new_offset_length(ends, ree_vals, 0, 4, &mut vx_ctx).expect("ree").into_array();
    let chunked = ChunkedArray::try_new(vec![prim_chunk.clone(), ree_chunk], DType::Primitive(vortex::dtype::PType::I64, true.into()))
        .expect("chunked")
        .into_array();
    let res = run_direct_i64_scalar_probe(&chunked, 0, 8, &Validity::AllValid, &admit, &pool).expect("probe");
    assert!(res.arrow_arr.is_none() && !res.populated && res.vals.is_empty());
    assert_eq!(res.rows, vec![0, 2, 3, 4, 5, 6, 7]);

    let bool_span = BoolArray::from_iter([true, false]).into_array();
    let mut aux_res = FusedReservation::new("test_fallback_aux", &pool);
    let (mut scratch, mut rows, mut fixed) = (
        ScalarTileScratch::default(),
        Vec::new(),
        DecodedFixedCol::I64 { vals: Vec::new() },
    );
    let mut pctx = Pass2ScalarProbeCtx {
        admission: &admit,
        aux_reservation: &mut aux_res,
        scratch: &mut scratch,
        admitted_rows: &mut rows,
        admitted_fixed: Some(&mut fixed),
        extra_fixed_bytes: 0,
        ctx: &mut vx_ctx,
        cancel: None,
    };
    let spans = vec![(prim_chunk, 0, 4, 0), (bool_span.clone(), 0, 2, 4)];
    let (native_ok, populated) =
        try_probe_vortex_prim_spans(&spans, 6, &Validity::NonNullable, true, &mut pctx)
            .expect("fallback");
    assert!(
        !native_ok
            && !populated
            && pctx.admitted_rows.is_empty()
            && pctx
                .admitted_fixed
                .as_deref()
                .is_some_and(|c| c.len() == 0)
    );

    pctx.admitted_rows.push(99);
    if let Some(DecodedFixedCol::I64 { vals }) = pctx.admitted_fixed.as_deref_mut() {
        vals.push(Some(99));
    }
    let (outer_arrow, outer_pop) =
        probe_vortex_scalar_column(&bool_span, 0, 2, &Validity::NonNullable, &mut pctx)
            .expect("outer arrow fallback");
    assert!(outer_arrow.is_some() && !outer_pop && rows.is_empty() && fixed.len() == 0);
}

/// Verifies `ensure_admitted_vals_cap` fails with `ResourcesExhausted` before
/// allocating when `aux_reservation` refuses capacity growth.
#[test]
fn pass2_prepared_probe_charges_aux_reservation_before_fixed_col_growth() {
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let mut res = FusedReservation::new("tight_fixed_vals", &tight);
    let mut vals: Vec<Option<i64>> = Vec::new();
    let err = ensure_admitted_vals_cap(&mut vals, &mut res, 1_024)
        .expect_err("tight pool must reject growth before alloc");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(vals.capacity(), 0);
}

/// Verifies end-to-end Engine Pass 2 with nullable `user_id` containing `0` and
/// `NULL`, mixed admission, and partial tiles matches composite fallback parity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_pass2_mixed_nullable_zero_and_partial_tile_sql_parity() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())), false),
        Field::new("user_id", DataType::Int64, true),
        Field::new("event_time", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, false),
    ]));
    let total = 2_111_usize;
    let (mut uids, mut etimes, mut phrases) =
        (Vec::with_capacity(total), Vec::with_capacity(total), Vec::with_capacity(total));
    for i in 0..total {
        let (uid, m, p) = match i {
            0..400 => (Some(0_i64), 0, "p0"),
            400..750 => (None, 60, "p1"),
            750..1_050 => (Some(42_i64), 120, "p0"),
            1_050..1_300 => (Some(0_i64), 120, "p1"),
            1_300..1_500 => (Some(7_i64), 0, "p1"),
            _ => (
                Some(100 + i64::try_from(i).expect("i")),
                i32::try_from((i % 3) * 60).expect("m"),
                "r",
            ),
        };
        uids.push(uid);
        etimes.push(m);
        phrases.push(p.to_owned());
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(vec![1_i64; total]).with_timezone("UTC")),
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int32Array::from(etimes)),
            Arc::new(StringArray::from(phrases)),
        ],
    ).expect("batch");
    let file = fixture.write_vortex_batch(tenant, "q18_partial_null_zero.vortex", &batch).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable { schema, warehouse: Arc::clone(&fixture.warehouse), tenant, files: vec![file], max_partitions: Some(2) }
        .register(&ctx, "hits");
    let sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
               phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
               ORDER BY c DESC, user_id ASC NULLS LAST LIMIT 5";
    let _ = assert_two_pass_sql_parity_with_stats(
        &ctx,
        sql,
        |p| attach_q18_test_scan_stats(p, Some(19_800), false),
        true,
        false,
    )
    .await;
}
