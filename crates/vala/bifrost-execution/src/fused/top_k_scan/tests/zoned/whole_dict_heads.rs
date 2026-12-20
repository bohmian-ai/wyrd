/// Checks missing handles (0 opens), restored-handle sliced refusal, eligible dict under nullable ancestor, and mid-emission cancel.
///
/// # Panics
///
/// Panics if any refusal, open-count, cancellation, or settlement assertion fails.
async fn assert_q25_refusals(fx: &Q25Fix, big_ctx: &datafusion::prelude::SessionContext) {
    use datafusion::datasource::{listing::FileRange, physical_plan::FileGroup};
    let p_all = Q25Fix::fuse(big_ctx, r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 100"#).await;
    let exec = find_top_k_exec(&p_all).expect("exec");
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(&exec.spec, &fx.store, &fx.pool, 1, &rm, &cancel)
        .await
        .expect("s")
        .expect("ne");
    let saved = sc.opened_files[0].take();
    let opens_before = rm.substrate.files_opened.value();
    assert!(
        whole_dict_heads::try_execute_whole_dict_heads(
            &exec.spec,
            &mut sc,
            (&fx.pool, 1, &cancel),
            &rm
        )
        .await
        .expect("ok")
        .is_none()
    );
    assert_eq!(
        rm.substrate.files_opened.value(),
        opens_before,
        "no extra open on missing handle"
    );
    sc.opened_files[0] = saved;
    let mut sl = (*exec.spec).clone();
    let mut pf = sl.file_scan_config.file_groups[0].files()[0].clone();
    pf.range = Some(FileRange { start: 0, end: 10 });
    sl.file_scan_config.file_groups = vec![FileGroup::new(vec![pf])];
    assert!(
        whole_dict_heads::try_execute_whole_dict_heads(
            &Arc::new(sl),
            &mut sc,
            (&fx.pool, 1, &cancel),
            &rm
        )
        .await
        .expect("ok")
        .is_none()
    );
    drop(sc);
    assert_q25_nullable_ancestor(fx).await;
    assert_q25_emit_cancel(fx, &exec.spec, &rm).await;
}

/// Checks an otherwise eligible dict beneath a nullable struct ancestor declines.
///
/// # Panics
///
/// Panics if fixture creation or assertion fails.
async fn assert_q25_nullable_ancestor(fx: &Q25Fix) {
    use vortex::array::{
        IntoArray as _,
        arrays::{ConstantArray, StructArray},
        validity::Validity,
    };
    use vortex::layout::layouts::{
        flat::writer::FlatLayoutStrategy as Fl,
        struct_::writer::StructStrategy as Ss,
        zoned::writer::{ZonedLayoutOptions as Zo, ZonedStrategy as Zs},
    };
    let narr = StructArray::try_new(
        ["SearchPhrase"].into(),
        vec![ConstantArray::new("x", 4).into_array()],
        4,
        Validity::AllValid,
    )
    .expect("ns")
    .into_array();
    let ds = whole_dict_heads::ExplicitDictStrategy {
        values: vec!["a".to_owned()],
        codes: None,
        constant: Some((0, 4)),
        all_values_referenced: true,
    };
    let z = Zs::new(
        ds,
        Fl::default(),
        Zo {
            block_size: std::num::NonZeroUsize::new(4).expect("nz"),
            ..Default::default()
        },
    );
    fx.put_arr(
        "nr/p.vortex",
        narr,
        Some(Arc::new(Ss::new(Arc::new(Fl::default()), Arc::new(z)))),
    )
    .await;
    assert!(!fx.all_ref("nr/p.vortex").await);
    let nm = object_store::ObjectStoreExt::head(
        &fx.store,
        &object_store::path::Path::from("nr/p.vortex"),
    )
    .await
    .expect("h");
    let nr_vxf = crate::vortex_scan::open_session_vortex_file(
        &fx.s,
        &fx.store,
        &datafusion::datasource::listing::PartitionedFile::new("nr/p.vortex", nm.size),
    )
    .await
    .expect("op");
    let nr_root = nr_vxf.footer().layout();
    let idx = nr_root
        .dtype()
        .as_struct_fields_opt()
        .expect("st")
        .find("SearchPhrase")
        .expect("f");
    let nr_col = nr_root.slot(idx + 1).expect("ch").expect("col");
    let nr_data = nr_col
        .children()
        .expect("zc")
        .into_iter()
        .next()
        .expect("d");
    assert!(
        nr_root.dtype().is_nullable()
            && nr_data
                .as_opt::<vortex::layout::layouts::dict::Dict>()
                .expect("dict")
                .has_all_values_referenced()
    );
}

/// Cancels during `whole_dict_emit` growth and asserts prompt error plus `0 B` release.
///
/// # Panics
///
/// Panics if emission is not cancelled, does not fail, or leaves bytes reserved.
async fn assert_q25_emit_cancel(fx: &Q25Fix, spec: &Arc<TopKScanSpec>, rm: &TopKRunMetrics) {
    let pc = CancellationToken::new();
    let cp = Arc::new(whole_dict_heads::CancelOnEmitPool {
        inner: Arc::clone(&fx.pool),
        token: pc.clone(),
        fired: AtomicBool::new(false),
    });
    let cpool: Arc<dyn MemoryPool> = Arc::clone(&cp) as _;
    let mut sc2 = build_top_k_schedule(spec, &fx.store, &cpool, 1, rm, &CancellationToken::new())
        .await
        .expect("s")
        .expect("ne");
    let err = whole_dict_heads::try_execute_whole_dict_heads(spec, &mut sc2, (&cpool, 1, &pc), rm)
        .await
        .expect_err("emit cancel");
    assert!(
        cp.fired.load(AtomicOrdering::Acquire) && err.to_string().contains("cancelled"),
        "{err}"
    );
    drop(sc2);
    assert_eq!(fx.pool.reserved(), 0);
}

/// Verifies one worker processes multiple selected parts under constrained memory and settles to `0 B`.
///
/// # Panics
///
/// Panics if multi-part tallying fails, visits the wrong number of parts, or leaks memory.
async fn assert_q25_single_worker_multipart(fx: &Q25Fix, sql_asc: &str) {
    let mp_peak = Arc::new(crate::fused::test_support::PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(4 << 20),
    )));
    let mp_pool: Arc<dyn MemoryPool> = Arc::clone(&mp_peak) as _;
    let mp_exec =
        find_top_k_exec(&Q25Fix::fuse(&fx.ctx("mp", "q25", Arc::clone(&mp_pool)), sql_asc).await)
            .expect("e")
            .spec
            .clone();
    let (mp_m, mp_c) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let mp_rm = TopKRunMetrics::new(&mp_m);
    let mut mp_sc = build_top_k_schedule(&mp_exec, &fx.store, &mp_pool, 1, &mp_rm, &mp_c)
        .await
        .expect("s")
        .expect("ne");
    let ret = whole_dict_heads::try_execute_whole_dict_heads(
        &mp_exec,
        &mut mp_sc,
        (&mp_pool, 1, &mp_c),
        &mp_rm,
    )
    .await
    .expect("mp");
    assert!(ret.is_some());
    drop((ret, mp_sc));
    let ws = mp_exec.head_work.whole_snapshot();
    assert!(
        ws.tallied_parts == 2 && ws.duplicate_part_claims == 0 && ws.unselected_part_visits == 0
    );
    assert!(mp_peak.peak_reserved() > 0 && mp_peak.reserved() == 0);
}

/// Test layout strategy that emits an eligible `Zoned(DictLayout)` for 4-row
/// chunks and an ineligible `Zoned(DictLayout)` (`all_values_referenced = false`)
/// for 5-row chunks, keeping chunk ordering deterministic even under concurrent
/// writes.
struct PartialRefusalChunkStrategy;

#[async_trait::async_trait]
impl vortex::layout::LayoutStrategy for PartialRefusalChunkStrategy {
    async fn write_stream(
        &self,
        ctx: vortex::layout::LayoutWriterContext,
        sink: vortex::layout::segments::SegmentSinkRef,
        mut stream: vortex::layout::sequence::SendableSequentialStream,
        eof: vortex::layout::sequence::SequencePointer,
        session: &vortex::session::VortexSession,
    ) -> vortex::error::VortexResult<vortex::layout::LayoutRef> {
        use futures_util::StreamExt as _;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
        let dtype = stream.dtype().clone();
        let mut items = Vec::new();
        let mut rows = 0_usize;
        while let Some(item) = stream.next().await {
            let pair = item?;
            rows += pair.1.len();
            items.push(Ok(pair));
        }
        let replay = vortex::layout::sequence::SequentialStreamAdapter::new(
            dtype,
            futures_util::stream::iter(items),
        );
        let dict = whole_dict_heads::ExplicitDictStrategy {
            values: vec!["a".to_owned()],
            codes: None,
            constant: Some((0, rows)),
            all_values_referenced: rows == 4,
        };
        ZonedStrategy::new(
            dict,
            FlatLayoutStrategy::default(),
            ZonedLayoutOptions {
                block_size: std::num::NonZeroUsize::new(rows.max(1)).expect("nonzero"),
                ..Default::default()
            },
        )
        .write_stream(ctx, sink, Box::pin(replay), eof, session)
        .await
    }
}

/// Writes a two-chunk `Struct(Chunked([Zoned(Dict(true)), Zoned(Dict(false))]))`
/// file under `path` and asserts the footer appends child 0 before refusing
/// child 1.
///
/// # Panics
///
/// Panics if writing, opening, or footer verification fails.
async fn write_partial_refusal_file(fx: &Q25Fix, path: &str) {
    use object_store::ObjectStoreExt as _;
    use vortex::array::arrays::{ConstantArray, StructArray};
    use vortex::array::{IntoArray as _, validity::Validity::NonNullable};
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;

    let make_chunk = |len| {
        StructArray::try_new(
            ["SearchPhrase"].into(),
            vec![ConstantArray::new("x", len).into_array()],
            len,
            NonNullable,
        )
        .expect("struct chunk")
        .into_array()
    };
    let c0 = make_chunk(4);
    let dtype = c0.dtype().clone();
    let stream = vortex::array::stream::ArrayStreamAdapter::new(
        dtype,
        futures_util::stream::iter([Ok(c0), Ok(make_chunk(5))]),
    );
    let chunked = Arc::new(ChunkedLayoutStrategy::new(PartialRefusalChunkStrategy));
    let strategy = StructStrategy::new(Arc::new(FlatLayoutStrategy::default()), chunked);
    let obj_path = object_store::path::Path::from(path);
    let mut writer =
        vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&fx.store), &obj_path)
            .await
            .expect("open writer");
    fx.s.write_options()
        .with_strategy(Arc::new(strategy))
        .write(&mut writer, stream)
        .await
        .expect("write partial refusal file");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown writer");

    let meta = fx.store.head(&obj_path).await.expect("head");
    let vxf = crate::vortex_scan::open_session_vortex_file(
        &fx.s,
        &fx.store,
        &datafusion::datasource::listing::PartitionedFile::new(path, meta.size),
    )
    .await
    .expect("open");
    // Confirm the fixture really appends child 0 before refusing child 1.
    let mut probe_slices = Vec::new();
    let admitted = crate::fused::distinct_exec::collect_column_full_dict_slices(
        vxf.footer().layout(),
        "SearchPhrase",
        &mut probe_slices,
        None,
    )
    .expect("probe ok");
    assert!(!admitted && probe_slices.len() == 1);
}

/// Verifies that `collect_column_full_dict_slices` reserves `scratch_slices`
/// capacity BEFORE pushing an eligible child slice when a later sibling chunk
/// triggers refusal, rejecting under a tiny pool before pushing and settling to
/// `0 B` under both refusal and exhaustion paths.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q25_whole_dict_scratch_preadmits_before_push_on_partial_refusal() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        true,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let base_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let fx = Q25Fix::new(&s, &schema, &base_pool);
    write_partial_refusal_file(&fx, "pr/p.vortex").await;

    let sql = r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 5"#;
    let ample_peak = Arc::new(crate::fused::test_support::PeakTrackingPool::new(Arc::new(
        GreedyMemoryPool::new(4 << 20),
    )));
    let ample_pool: Arc<dyn MemoryPool> = Arc::clone(&ample_peak) as _;
    let ample_spec =
        find_top_k_exec(&Q25Fix::fuse(&fx.ctx("pr_ok", "pr", Arc::clone(&ample_pool)), sql).await)
            .expect("exec")
            .spec
            .clone();
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(&ample_spec, &fx.store, &base_pool, 1, &rm, &cancel)
        .await
        .expect("schedule")
        .expect("nonempty");
    assert!(sc.opened_files[0].is_some());
    assert!(
        whole_dict_heads::try_execute_whole_dict_heads(
            &ample_spec,
            &mut sc,
            (&ample_pool, 1, &cancel),
            &rm
        )
        .await
        .expect("refusal ok")
        .is_none()
    );
    drop(sc);
    assert!(ample_peak.peak_reserved() > 0 && ample_peak.reserved() == 0);
    assert_eq!(base_pool.reserved(), 0);

    let tiny_peak = Arc::new(crate::fused::test_support::PeakTrackingPool::new(Arc::new(
        GreedyMemoryPool::new(16),
    )));
    let tiny_pool: Arc<dyn MemoryPool> = Arc::clone(&tiny_peak) as _;
    let tiny_spec =
        find_top_k_exec(&Q25Fix::fuse(&fx.ctx("pr_oom", "pr", Arc::clone(&tiny_pool)), sql).await)
            .expect("exec")
            .spec
            .clone();
    let (tm, tc) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let trm = TopKRunMetrics::new(&tm);
    let mut tsc = build_top_k_schedule(&tiny_spec, &fx.store, &base_pool, 1, &trm, &tc)
        .await
        .expect("schedule")
        .expect("nonempty");
    assert!(tsc.opened_files[0].is_some());
    let err = whole_dict_heads::try_execute_whole_dict_heads(
        &tiny_spec,
        &mut tsc,
        (&tiny_pool, 1, &tc),
        &trm,
    )
    .await
    .expect_err("scratch pre-admission must reject before push");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err:?}"
    );
    drop(tsc);
    assert_eq!(tiny_peak.reserved(), 0);
    assert_eq!(base_pool.reserved(), 0);
}

/// Executes the same `Arc<dyn ExecutionPlan>` twice (and after `reset_state`)
/// and asserts every run reports exact single-execution whole-dictionary counts
/// rather than accumulating tally visits across runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q25_whole_dict_repeated_execution_reports_single_run_counts() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        true,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let strat = q25_dict_write_strategy(&s, true);
    let rep = |gs: &[(&'static str, usize)]| {
        gs.iter()
            .flat_map(|&(v, n)| std::iter::repeat_n(v, n))
            .collect::<Vec<_>>()
    };
    let fx = Q25Fix::new(&s, &schema, &pool);
    for (p, rows) in [
        (
            "q25r/p0.vortex",
            rep(&[("", 18_000), ("z-u-a", 1_000), ("z-u-b", 1_000)]),
        ),
        (
            "q25r/p1.vortex",
            rep(&[
                ("", 2_000),
                ("alpha-001", 4),
                ("alpha-003", 3),
                ("alpha-005", 2),
                ("alpha-007", 2),
                ("alpha-009", 1_503),
            ]),
        ),
        (
            "q25r/p2.vortex",
            rep(&[
                ("", 1_500),
                ("alpha-001", 2),
                ("alpha-002", 5),
                ("alpha-004", 2),
                ("alpha-006", 2),
                ("alpha-008", 1_501),
            ]),
        ),
        (
            "q25r/p3.vortex",
            rep(&[("", 18_000), ("m-u-a", 1_000), ("m-u-b", 1_000)]),
        ),
    ] {
        fx.put_rows(p, rows, Some(Arc::clone(&strat))).await;
        assert!(fx.all_ref(p).await);
    }
    let ctx = fx.ctx("q25r", "q25r", Arc::clone(&pool));
    let sql = r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 7 OFFSET 3"#;
    let plan = Q25Fix::fuse(&ctx, sql).await;
    let exec = find_top_k_exec(&plan).expect("top-k exec");

    let run1 = concat_batches(
        &schema,
        &collect(Arc::clone(&plan), ctx.task_ctx())
            .await
            .expect("run 1"),
    )
    .expect("concat 1");
    assert_q25_work(exec.spec.head_work.whole_snapshot(), (4, 2, 2, 6_526, 7));

    let run2 = concat_batches(
        &schema,
        &collect(Arc::clone(&plan), ctx.task_ctx())
            .await
            .expect("run 2"),
    )
    .expect("concat 2");
    assert_eq!(run2, run1);
    assert_q25_work(exec.spec.head_work.whole_snapshot(), (4, 2, 2, 6_526, 7));

    let reset_plan = Arc::clone(&plan).reset_state().expect("reset_state");
    let reset_exec = find_top_k_exec(&reset_plan).expect("reset exec");
    let run3 = concat_batches(
        &schema,
        &collect(Arc::clone(&reset_plan), ctx.task_ctx())
            .await
            .expect("run 3"),
    )
    .expect("concat 3");
    assert_eq!(run3, run1);
    assert_q25_work(
        reset_exec.spec.head_work.whole_snapshot(),
        (4, 2, 2, 6_526, 7),
    );
    assert_eq!(pool.reserved(), 0);
}
