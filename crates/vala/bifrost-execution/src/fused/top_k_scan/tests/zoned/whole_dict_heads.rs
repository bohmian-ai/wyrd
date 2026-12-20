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

/// Test [`object_store::ObjectStore`] wrapper recording per-path payload read
/// calls and byte counts across `get_opts` (non-`head`) and `get_ranges`.
#[derive(Debug)]
struct RecordingReadStore {
    inner: Arc<dyn object_store::ObjectStore>,
    reads: std::sync::Mutex<std::collections::HashMap<String, (usize, usize)>>,
}

impl RecordingReadStore {
    /// Wraps `inner` with empty per-path read counters.
    fn new(inner: Arc<dyn object_store::ObjectStore>) -> Self {
        Self {
            inner,
            reads: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Clears all accumulated per-path read counters.
    fn reset(&self) {
        self.reads.lock().expect("reads lock").clear();
    }

    /// Returns `(call_count, byte_count)` recorded for `path`.
    fn reads_for(&self, path: &str) -> (usize, usize) {
        self.reads
            .lock()
            .expect("reads lock")
            .get(path)
            .copied()
            .unwrap_or((0, 0))
    }

    /// Records `bytes` read by one call targeting `location`.
    fn record(&self, location: &object_store::path::Path, bytes: u64) {
        let mut map = self.reads.lock().expect("reads lock");
        let entry = map.entry(location.as_ref().to_owned()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry
            .1
            .saturating_add(usize::try_from(bytes).unwrap_or(usize::MAX));
    }
}

impl std::fmt::Display for RecordingReadStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordingReadStore")
    }
}

#[async_trait::async_trait]
impl object_store::ObjectStore for RecordingReadStore {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        let is_head = options.head;
        let res = self.inner.get_opts(location, options).await?;
        if !is_head {
            self.record(location, res.range.end.saturating_sub(res.range.start));
        }
        Ok(res)
    }

    async fn get_ranges(
        &self,
        location: &object_store::path::Path,
        ranges: &[std::ops::Range<u64>],
    ) -> object_store::Result<Vec<bytes::Bytes>> {
        let out = self.inner.get_ranges(location, ranges).await?;
        let bytes = ranges.iter().fold(0_u64, |acc, r| {
            acc.saturating_add(r.end.saturating_sub(r.start))
        });
        self.record(location, bytes);
        Ok(out)
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
    {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&object_store::path::Path>,
        offset: &object_store::path::Path,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Runs one cold-store `whole_dict_heads` query over two disjoint zoned
/// dictionary files, asserting the pruned file incurs zero dictionary-value
/// object-store reads after schedule construction while the surviving file
/// serves the exact winners from cold storage.
///
/// # Panics
///
/// Panics if zone pruning, handle retention, admission, read counts, winners,
/// or memory settlement fail.
async fn assert_pruned_file_cold_run(
    inner: &Arc<dyn object_store::ObjectStore>,
    schema: &SchemaRef,
    pool: &Arc<dyn MemoryPool>,
    sql: &str,
    (winner_path, pruned_path): (&str, &str),
    want_winners: &[&str],
) {
    let cold_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let recorder = Arc::new(RecordingReadStore::new(Arc::clone(inner)));
    let store: Arc<dyn object_store::ObjectStore> = Arc::clone(&recorder) as _;
    let ctx = register_zoned_vortex_table_ctx(
        cold_session,
        Arc::clone(&store),
        Arc::clone(schema),
        "memory://cold/",
        "memory://cold/pruned/",
        Some(Arc::clone(pool)),
    );
    let plan = Q25Fix::fuse(&ctx, sql).await;
    let exec = find_top_k_exec(&plan).expect("top-k exec");
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(&exec.spec, &store, pool, 1, &rm, &cancel)
        .await
        .expect("schedule")
        .expect("nonempty schedule");
    assert_eq!(sc.unique_files.len(), 2);
    assert!(
        sc.opened_files.iter().all(Option::is_some),
        "both file handles must be retained to exercise the pruned-handle bug"
    );
    assert!(!sc.scheduled_morsels.is_empty());
    for morsel in &sc.scheduled_morsels {
        let loc = sc.unique_files[morsel.file_idx as usize]
            .object_meta
            .location
            .as_ref();
        assert_eq!(
            loc, winner_path,
            "pruned file must have 0 surviving morsels for {sql}"
        );
    }

    recorder.reset();
    let retained = whole_dict_heads::try_execute_whole_dict_heads(
        &exec.spec,
        &mut sc,
        (pool, 1, &cancel),
        &rm,
    )
    .await
    .expect("whole_dict ok")
    .expect("whole_dict admitted");
    let batch = concat_batches(schema, &retained.into_batches()).expect("concat");
    let got: Vec<&str> = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 output")
        .iter()
        .map(|opt| opt.expect("non-null winner"))
        .collect();
    assert_eq!(got, want_winners, "{sql}");
    assert_eq!(
        recorder.reads_for(pruned_path),
        (0, 0),
        "fully zone-pruned file {pruned_path} must incur 0 cold reads for {sql}"
    );
    let (winner_calls, winner_bytes) = recorder.reads_for(winner_path);
    assert!(
        winner_calls > 0 && winner_bytes > 0,
        "surviving file {winner_path} must serve cold reads for {sql}"
    );
    assert_q25_work(
        exec.spec.head_work.whole_snapshot(),
        (1, 1, 1, 20, want_winners.len()),
    );
    drop((batch, sc));
    assert_eq!(pool.reserved(), 0);
}

/// Writes one `Zoned(DictLayout)` file with exact `Max`/`Min`/`NullCount` zone
/// stats and `all_values_referenced = true` so `ZonedMorselExpander` can
/// genuinely zone-prune disjoint string files in both `ASC` and `DESC` orders.
///
/// # Panics
///
/// Panics if writing or verifying the dictionary file fails.
async fn write_prunable_dict_file(fx: &Q25Fix, path: &str, values: &[&str], codes: Vec<u32>) {
    use vortex::array::aggregate_fn::fns::{max::Max, min::Min, null_count::NullCount};
    use vortex::array::aggregate_fn::{
        AggregateFnRef, AggregateFnVTableExt as _, EmptyOptions, NumericalAggregateOpts,
    };
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let rows: Vec<&str> = codes.iter().map(|&c| values[c as usize]).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&fx.schema),
        vec![Arc::new(StringArray::from(rows))],
    )
    .expect("batch");
    let row_count = batch.num_rows();
    let agg_fns: Arc<[AggregateFnRef]> = Arc::from([
        Max.bind(NumericalAggregateOpts::skip_nans()),
        Min.bind(NumericalAggregateOpts::skip_nans()),
        NullCount.bind(EmptyOptions),
    ]);
    let dict = whole_dict_heads::ExplicitDictStrategy {
        values: values.iter().map(|&s| s.to_owned()).collect(),
        codes: Some(codes),
        constant: None,
        all_values_referenced: true,
    };
    let zoned = ZonedStrategy::new(
        dict,
        FlatLayoutStrategy::default(),
        ZonedLayoutOptions {
            block_size: std::num::NonZeroUsize::new(row_count).expect("nonzero"),
            aggregate_fns: Some(agg_fns),
            ..Default::default()
        },
    );
    let strategy = Arc::new(StructStrategy::new(
        Arc::new(FlatLayoutStrategy::default()),
        Arc::new(zoned),
    ));
    write_zoned_vortex_batch(&fx.s, &fx.store, path, &batch, Some(strategy)).await;
    assert!(fx.all_ref(path).await);
}

/// Regression for `FIND-CONTROL-S1-1`: verifies `whole_dict_heads` skips fully
/// zone-pruned files so cold dictionary values are never fetched from the
/// losing file on `ASC LIMIT 3`, with `DESC LIMIT 3` as the positive control.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q25_whole_dict_skips_fully_pruned_files_without_cold_value_reads() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        true,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let fx = Q25Fix::new(&s, &schema, &pool);
    // Make each file's dictionary values segment exceed Vortex's initial
    // footer suffix read (MAX_POSTSCRIPT_SIZE + EOF_SIZE) so dictionary values
    // remain genuinely cold after `build_top_k_schedule`.
    let pad = "x".repeat(20_000);
    let low_owned: Vec<String> = ["aaa", "aab", "aba", "abb", "bbb"]
        .into_iter()
        .map(|p| format!("{p}-{pad}"))
        .collect();
    let low_vals: Vec<&str> = low_owned.iter().map(String::as_str).collect();
    let mut low_codes = vec![0_u32, 1, 2, 3];
    low_codes.extend(std::iter::repeat_n(4_u32, 16));
    let high_owned: Vec<String> = ["yyy", "yyz", "yzy", "yzz", "zzz"]
        .into_iter()
        .map(|p| format!("{p}-{pad}"))
        .collect();
    let high_vals: Vec<&str> = high_owned.iter().map(String::as_str).collect();
    let mut high_codes = vec![0_u32; 16];
    high_codes.extend([1_u32, 2, 3, 4]);
    write_prunable_dict_file(&fx, "pruned/p0.vortex", &low_vals, low_codes).await;
    write_prunable_dict_file(&fx, "pruned/p1.vortex", &high_vals, high_codes).await;

    assert_pruned_file_cold_run(
        &fx.store,
        &schema,
        &pool,
        r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" ASC LIMIT 3"#,
        ("pruned/p0.vortex", "pruned/p1.vortex"),
        &low_vals[..3],
    )
    .await;
    let desc_want = [high_vals[4], high_vals[3], high_vals[2]];
    assert_pruned_file_cold_run(
        &fx.store,
        &schema,
        &pool,
        r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" DESC LIMIT 3"#,
        ("pruned/p1.vortex", "pruned/p0.vortex"),
        &desc_want,
    )
    .await;
}
