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
    sc.opened_files[0] = saved.clone();
    let mut sl = (*exec.spec).clone();
    let mut pf = sl.file_scan_config.file_groups[0].files()[0].clone();
    pf.range = Some(FileRange { start: 0, end: 10 });
    sl.file_scan_config.file_groups = vec![FileGroup::new(vec![pf])];
    let sl_spec = Arc::new(sl);
    let mut sc_sl = build_top_k_schedule(&sl_spec, &fx.store, &fx.pool, 1, &rm, &cancel)
        .await
        .expect("s")
        .expect("ne");
    assert!(
        !sc_sl.coalesced_whole_files,
        "partial byte range must not prove whole-file coverage"
    );
    sc_sl.opened_files[0] = saved;
    assert!(
        whole_dict_heads::try_execute_whole_dict_heads(
            &sl_spec,
            &mut sc_sl,
            (&fx.pool, 1, &cancel),
            &rm
        )
        .await
        .expect("ok")
        .is_none()
    );
    drop((sc_sl, sc));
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

/// Memory pool wrapper cancelling `token` on the first `whole_dict_emit` grow.
#[derive(Debug)]
struct CancelOnEmitPool {
    inner: Arc<dyn MemoryPool>,
    token: CancellationToken,
    fired: AtomicBool,
}

impl std::fmt::Display for CancelOnEmitPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CancelOnEmitPool")
    }
}

impl MemoryPool for CancelOnEmitPool {
    fn name(&self) -> &'static str {
        "CancelOnEmitPool"
    }
    fn grow(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) {
        self.cancel_on_emit(r);
        self.inner.grow(r, n);
    }
    fn shrink(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) {
        self.inner.shrink(r, n);
    }
    fn try_grow(
        &self,
        r: &datafusion::execution::memory_pool::MemoryReservation,
        n: usize,
    ) -> DataFusionResult<()> {
        self.cancel_on_emit(r);
        self.inner.try_grow(r, n)
    }
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
}

impl CancelOnEmitPool {
    fn cancel_on_emit(&self, r: &datafusion::execution::memory_pool::MemoryReservation) {
        if r.consumer().name() == "VortexTopKScanExec[whole_dict_emit]"
            && !self.fired.swap(true, AtomicOrdering::AcqRel)
        {
            self.token.cancel();
        }
    }
}

/// Cancels during `whole_dict_emit` growth and asserts prompt error plus `0 B` release.
///
/// # Panics
///
/// Panics if emission is not cancelled, does not fail, or leaves bytes reserved.
async fn assert_q25_emit_cancel(fx: &Q25Fix, spec: &Arc<TopKScanSpec>, rm: &TopKRunMetrics) {
    let pc = CancellationToken::new();
    let cp = Arc::new(CancelOnEmitPool {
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

/// Splits `pf` into two contiguous byte ranges covering `0..file_size`.
fn split_contiguous_pair(
    pf: &datafusion::datasource::listing::PartitionedFile,
) -> Vec<datafusion::datasource::listing::PartitionedFile> {
    use datafusion::datasource::listing::FileRange;
    let size = i64::try_from(pf.object_meta.size).expect("fits i64");
    let mid = size / 2;
    assert!(mid > 0 && mid < size, "file size must allow split: {size}");
    let mut a = pf.clone();
    a.range = Some(FileRange { start: 0, end: mid });
    let mut b = pf.clone();
    b.range = Some(FileRange {
        start: mid,
        end: size,
    });
    vec![a, b]
}

/// Verifies production-style contiguous complete byte ranges admit
/// `whole_dict_heads` while partial and overlapping ranges refuse even with an
/// opened handle present.
///
/// # Panics
///
/// Panics if admission, winners, refusal, or pool settlement fail.
async fn assert_coalesced_range_admission(
    fx: &Q25Fix,
    schema: &SchemaRef,
    pool: &Arc<dyn MemoryPool>,
    want_winners: &[&str],
) {
    use datafusion::datasource::physical_plan::FileGroup;
    let ctx = register_zoned_vortex_table_ctx(
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
        Arc::clone(&fx.store),
        Arc::clone(schema),
        "memory://coal/",
        "memory://coal/pruned/",
        Some(Arc::clone(pool)),
    );
    let plan = Q25Fix::fuse(
        &ctx,
        r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 3"#,
    )
    .await;
    let exec = find_top_k_exec(&plan).expect("top-k exec");
    let orig_files: Vec<_> = exec
        .spec
        .file_scan_config
        .file_groups
        .iter()
        .flat_map(FileGroup::iter)
        .cloned()
        .collect();
    assert_eq!(orig_files.len(), 2);

    // 1. Repartition each file into 2 contiguous byte ranges covering 0..size.
    let mut ranged_spec = (*exec.spec).clone();
    ranged_spec.file_scan_config.file_groups = orig_files
        .iter()
        .flat_map(|pf| {
            split_contiguous_pair(pf)
                .into_iter()
                .map(|p| FileGroup::new(vec![p]))
        })
        .collect();
    let ranged_spec = Arc::new(ranged_spec);
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(&ranged_spec, &fx.store, pool, 2, &rm, &cancel)
        .await
        .expect("schedule")
        .expect("nonempty schedule");
    assert!(
        sc.coalesced_whole_files,
        "contiguous complete byte ranges must prove whole-file coverage"
    );
    let retained = whole_dict_heads::try_execute_whole_dict_heads(
        &ranged_spec,
        &mut sc,
        (pool, 2, &cancel),
        &rm,
    )
    .await
    .expect("whole_dict ok")
    .expect("whole_dict admitted for coalesced contiguous ranges");
    let batch = concat_batches(schema, &retained.into_batches()).expect("concat");
    let got: Vec<&str> = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8")
        .iter()
        .map(|o| o.expect("non-null"))
        .collect();
    assert_eq!(got, want_winners);
    assert!(ranged_spec.head_work.whole_snapshot().admitted);
    let saved_handles = sc.opened_files.clone();
    drop((batch, sc));
    assert_overlapping_ranges_refuse(fx, exec.spec.as_ref(), &orig_files, saved_handles, pool)
        .await;
    assert_eq!(pool.reserved(), 0);
}

/// Verifies overlapping byte ranges do not prove whole-file coverage, even
/// with the `handles` of an earlier covered run present.
///
/// # Panics
///
/// Panics if the overlapping schedule is admitted or cannot be built.
async fn assert_overlapping_ranges_refuse(
    fx: &Q25Fix,
    spec: &TopKScanSpec,
    orig_files: &[datafusion::datasource::listing::PartitionedFile],
    handles: Vec<Option<Arc<vortex::file::VortexFile>>>,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::datasource::{listing::FileRange, physical_plan::FileGroup};
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut overlap_spec = spec.clone();
    let size0 = i64::try_from(orig_files[0].object_meta.size).expect("fits i64");
    let mid0 = size0 / 2;
    let mut o0 = orig_files[0].clone();
    o0.range = Some(FileRange {
        start: 0,
        end: mid0 + 1,
    });
    let mut o1 = orig_files[0].clone();
    o1.range = Some(FileRange {
        start: mid0,
        end: size0,
    });
    overlap_spec.file_scan_config.file_groups = vec![
        FileGroup::new(vec![o0, o1]),
        FileGroup::new(vec![orig_files[1].clone()]),
    ];
    let overlap_spec = Arc::new(overlap_spec);
    let mut sc_ov = build_top_k_schedule(&overlap_spec, &fx.store, pool, 2, &rm, &cancel)
        .await
        .expect("overlap schedule")
        .expect("nonempty overlap schedule");
    assert!(
        !sc_ov.coalesced_whole_files,
        "overlapping ranges must refuse"
    );
    sc_ov.opened_files = handles;
    assert!(
        whole_dict_heads::try_execute_whole_dict_heads(
            &overlap_spec,
            &mut sc_ov,
            (pool, 2, &cancel),
            &rm,
        )
        .await
        .expect("ok")
        .is_none()
    );
}

/// Writes one sealed `Zoned(DictLayout)` warehouse file with exact Iceberg
/// field ID metadata for `SearchPhrase`.
///
/// # Panics
///
/// Panics if encoding, sealing, or writing fails.
async fn write_sealed_zoned_dict_to_warehouse(
    warehouse: &Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    rel_path: &str,
    values: &[&str],
    codes: Vec<u32>,
    tenant: wyrd_spec::DataTenantId,
) -> (SchemaRef, u64) {
    use arrow::datatypes::Field;
    use std::collections::HashMap;
    use vortex::array::aggregate_fn::fns::{max::Max, min::Min, null_count::NullCount};
    use vortex::array::aggregate_fn::{
        AggregateFnRef, AggregateFnVTableExt as _, EmptyOptions, NumericalAggregateOpts,
    };
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let mut meta = HashMap::new();
    meta.insert("PARQUET:field_id".to_owned(), "7".to_owned());
    let schema = Arc::new(Schema::new(vec![
        Field::new("SearchPhrase", DataType::Utf8, false).with_metadata(meta),
    ]));
    let rows: Vec<&str> = codes.iter().map(|&c| values[c as usize]).collect();
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(rows))])
        .expect("batch");
    let row_count = batch.num_rows();
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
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
    let vx_arr = session
        .arrow()
        .from_arrow_record_batch(batch, &schema)
        .expect("arrow to vortex");
    let dtype = vx_arr.dtype().clone();
    let mut sink = Vec::new();
    let mut writer = session
        .write_options()
        .with_strategy(strategy)
        .writer(&mut sink, dtype);
    writer.push(vx_arr).await.expect("push");
    let _ = writer
        .finish_with_metadata(crate::test_fixtures::seal_segments(
            &schema, rel_path, tenant,
        ))
        .await
        .expect("finish");
    let size = u64::try_from(sink.len()).expect("fits u64");
    object_store::ObjectStoreExt::put(
        warehouse.storage().objects(),
        &object_store::path::Path::from(rel_path),
        bytes::Bytes::from(sink).into(),
    )
    .await
    .expect("put");
    (schema, size)
}

/// Wraps a `SegmentSource` and fails strictly on the specified `miss_ids`
/// (simulating selective eviction of winning code segments while dictionary
/// values remain warm in cache).
struct SelectiveMissSource {
    /// Underlying warm segment source.
    inner: Arc<dyn vortex::layout::segments::SegmentSource>,
    /// Segment IDs that return a simulated cache-miss error.
    miss_ids: std::collections::HashSet<vortex::layout::segments::SegmentId>,
}

impl vortex::layout::segments::SegmentSource for SelectiveMissSource {
    fn request(
        &self,
        id: vortex::layout::segments::SegmentId,
    ) -> vortex::layout::segments::SegmentFuture {
        use futures_util::FutureExt as _;
        if self.miss_ids.contains(&id) {
            return std::future::ready(Err(vortex::error::vortex_err!(
                "simulated evicted code segment {id}"
            )))
            .boxed();
        }
        self.inner.request(id)
    }
}

/// Collects all segment IDs backing `layout`'s subtree.
fn collect_layout_segment_ids(
    layout: &vortex::layout::LayoutRef,
    out: &mut std::collections::HashSet<vortex::layout::segments::SegmentId>,
) {
    out.extend(layout.segment_ids());
    if let Ok(children) = layout.children() {
        for child in children {
            collect_layout_segment_ids(&child, out);
        }
    }
}

/// Warms `OpenedVortexFileCache`, `RangeCache`, and `PreparedFileIndex` for one
/// sealed warehouse file and builds a coalesced Option-A `TopKScanSpec` with
/// the Q25 `SearchPhrase <> ''` predicate pushed down.
///
/// # Panics
///
/// Panics if writing, warming, or constructing the Option-A spec fails.
async fn warm_prepared_index_spec(
    tpl_fx: &Q25Fix,
    pool: &Arc<dyn MemoryPool>,
) -> (
    tempfile::TempDir,
    Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    Arc<crate::vortex::tests::ReadLog>,
    u64,
    SchemaRef,
    Arc<TopKScanSpec>,
) {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(crate::vortex::tests::ReadLog::default());
    let warehouse = crate::test_fixtures::logged_warehouse(dir.path(), &log);
    let tenant = *crate::test_fixtures::FIXTURE_TENANT;
    let vals = ["", "alpha", "beta", "gamma", "zeta"];
    let mut codes = vec![0_u32, 1, 2, 3];
    codes.extend(std::iter::repeat_n(4_u32, 12));
    let (schema, size) =
        write_sealed_zoned_dict_to_warehouse(&warehouse, "q25/part0.vortex", &vals, codes, tenant)
            .await;
    let objects = crate::hot_files::HotObjects::Warehouse(Arc::clone(&warehouse));
    let source =
        crate::vortex_scan::vortex_source_with_options(&objects, tenant, &schema, true, Some(1));
    let real_source = source
        .downcast_ref::<VortexSource>()
        .expect("VortexSource")
        .clone();
    let warm_fsc = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
        .with_file_group(FileGroup::new(vec![
            datafusion::datasource::listing::PartitionedFile::new("q25/part0.vortex", size),
        ]))
        .build();
    let base_scan =
        datafusion::datasource::source::DataSourceExec::from_data_source(warm_fsc.clone());
    let warm_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(pool))
                .build()
                .expect("rt"),
        ),
    );
    let warmed = datafusion::physical_plan::collect(base_scan, warm_ctx.task_ctx())
        .await
        .expect("warm scan");
    assert_eq!(warmed.iter().map(RecordBatch::num_rows).sum::<usize>(), 16);
    let meta_cache = warehouse.storage().metadata_cache().expect("meta cache");
    let prepared = crate::vortex_scan::try_get_cached_vortex_file(
        meta_cache,
        "q25/part0.vortex",
        tenant,
        size,
    )
    .expect("opened file cache warmed")
    .prepared_index()
    .expect("prepared index published")
    .clone();
    let ev = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 7,
            descending: false,
            nulls_first: true,
        }],
        prepared_index: Some(SharedPreparedFileIndex::from_charged(prepared)),
    };
    let mut fsc = warm_fsc;
    let mut pf = fsc.file_groups[0].files()[0].clone();
    pf.extensions.insert(ev);
    fsc.file_groups = split_contiguous_pair(&pf)
        .into_iter()
        .map(|p| FileGroup::new(vec![p]))
        .collect();
    let tpl_ctx = tpl_fx.ctx("tpl", "pruned", Arc::clone(pool));
    let fused = Q25Fix::fuse(
        &tpl_ctx,
        r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 3"#,
    )
    .await;
    let mut spec = (*find_top_k_exec(&fused).expect("top-k template").spec).clone();
    let pred = spec
        .phase1_source
        .predicate()
        .expect("template Q25 predicate")
        .clone();
    let predicated_source =
        datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
            &real_source,
            vec![pred],
            &datafusion::config::ConfigOptions::default(),
        )
        .expect("push predicate")
        .updated_node
        .expect("updated VortexSource")
        .downcast_ref::<VortexSource>()
        .expect("VortexSource")
        .clone();
    assert!(
        predicated_source.predicate().is_some(),
        "prepared-index test must preserve Q25 SearchPhrase <> '' predicate"
    );
    spec.file_scan_config = fsc;
    spec.phase1_source = predicated_source.clone();
    spec.phase2_source = predicated_source;
    spec.leading_field_id = Some(7);
    (dir, warehouse, log, size, schema, Arc::new(spec))
}

/// Asserts that selectively evicting winning `codes` segments while dictionary
/// `values` remain warm causes `whole_dict_heads` to decline without cancelling
/// the caller's token, and that fallback `execute_phase1_scan` still produces
/// the exact Q25 winners.
///
/// # Panics
///
/// Panics if cache eviction, fallback execution, token state, winners, or pool
/// settlement fail.
async fn assert_selective_code_eviction_fallback(
    spec: &Arc<TopKScanSpec>,
    warehouse: &Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    schema: &SchemaRef,
    pool: &Arc<dyn MemoryPool>,
) {
    let store = warehouse.storage().objects();
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(spec, store, pool, 1, &rm, &cancel)
        .await
        .expect("evict schedule")
        .expect("nonempty evict schedule");
    let cached_vxf = sc.cached_opened_files[0]
        .take()
        .expect("cached handle present for selective eviction test");
    let mut slices = Vec::new();
    let ok = crate::fused::distinct_exec::collect_column_full_dict_slices(
        cached_vxf.footer().layout(),
        "SearchPhrase",
        &mut slices,
        None,
    )
    .expect("collect slices");
    assert!(ok && !slices.is_empty(), "expected full dict slices");
    let mut miss_ids = std::collections::HashSet::new();
    for slice in &slices {
        collect_layout_segment_ids(&slice.codes_layout, &mut miss_ids);
    }
    assert!(!miss_ids.is_empty(), "expected codes segment IDs");
    let wrapped_src: Arc<dyn vortex::layout::segments::SegmentSource> =
        Arc::new(SelectiveMissSource {
            inner: cached_vxf.segment_source(),
            miss_ids,
        });
    let session = spec.phase1_source.vortex_session().clone();
    sc.cached_opened_files[0] = Some(Arc::new(vortex::file::VortexFile::new(
        cached_vxf.footer().clone(),
        wrapped_src,
        session,
    )));
    drop(cached_vxf);

    let declined =
        whole_dict_heads::try_execute_whole_dict_heads(spec, &mut sc, (pool, 1, &cancel), &rm)
            .await
            .expect("selective code-segment miss must decline cleanly, not error");
    assert!(declined.is_none());
    assert!(
        !cancel.is_cancelled(),
        "tally cache-miss abort must not cancel the caller's worker_cancel token"
    );
    let (winners, global_res) =
        execute_phase1_scan(spec, &mut sc, (store, pool, 1, None, cancel.clone()), &rm)
            .await
            .expect("Phase 1 fallback must succeed after selective code eviction");
    let direct_map = spec.direct_emit_map.as_ref().expect("direct_emit_map");
    let retained = emit_direct_winners_in_batches(&winners, direct_map, schema, pool)
        .expect("emit fallback winners");
    let batch = concat_batches(schema, &retained.into_batches()).expect("concat");
    let got: Vec<&str> = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8")
        .iter()
        .map(|o| o.expect("non-null"))
        .collect();
    assert_eq!(got, vec!["alpha", "beta", "gamma"]);
    drop((batch, winners, global_res, sc));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies warmed Option-A prepared-index scheduling populates
/// `cached_opened_files` with zero object-store reads, admits
/// `whole_dict_heads` when segments are warm, declines cleanly on cold caches,
/// and falls back cleanly on selective code-segment eviction.
///
/// # Panics
///
/// Panics if cache warming, Option-A scheduling, read counts, admission, cold
/// or selective-eviction fallback, or memory settlement fail.
async fn assert_prepared_index_cached_handle_admission(
    tpl_fx: &Q25Fix,
    pool: &Arc<dyn MemoryPool>,
) {
    let (_dir, warehouse, log, size, schema, spec) = warm_prepared_index_spec(tpl_fx, pool).await;
    let store = warehouse.storage().objects();
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    // The warming scan reads no zone maps; the first schedule acquires them.
    drop(
        build_top_k_schedule(&spec, store, pool, 1, &rm, &cancel)
            .await
            .expect("first schedule"),
    );
    let cold_reads = log.ranges(size).len();
    assert!(
        cold_reads > 0,
        "positive control: warming must log real object-store reads"
    );
    let heads_before = log.head_count();
    let mut sc = build_top_k_schedule(&spec, store, pool, 1, &rm, &cancel)
        .await
        .expect("option-a schedule")
        .expect("nonempty option-a schedule");
    assert!(sc.coalesced_whole_files, "coalesced ranges proved");
    assert!(
        sc.opened_files.iter().all(Option::is_none),
        "Option-A prepared-index branch must not open live footers"
    );
    assert!(
        sc.cached_opened_files.iter().any(Option::is_some),
        "Option-A branch must reuse tenant-validated cached opened-file handle"
    );

    // Warm RangeCache: whole_dict_heads activates with exact winners and 0 real reads/heads.
    let retained =
        whole_dict_heads::try_execute_whole_dict_heads(&spec, &mut sc, (pool, 1, &cancel), &rm)
            .await
            .expect("warm whole_dict ok")
            .expect("warm prepared-index schedule must admit whole_dict_heads");
    assert_eq!(
        log.ranges(size).len(),
        cold_reads,
        "zero object-store reads on warm hit"
    );
    assert_eq!(
        log.head_count(),
        heads_before,
        "zero object-store HEADs on warm hit"
    );
    let batch = concat_batches(&schema, &retained.into_batches()).expect("concat");
    let got: Vec<&str> = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8")
        .iter()
        .map(|o| o.expect("non-null"))
        .collect();
    assert_eq!(got, vec!["alpha", "beta", "gamma"]);
    assert!(spec.head_work.whole_snapshot().admitted);
    drop((batch, sc));

    // Selective winning code-segment eviction: declines without poisoning cancel; fallback succeeds.
    assert_selective_code_eviction_fallback(&spec, &warehouse, &schema, pool).await;

    // Cold RangeCache / ImmutableFileCache negative control: decline cleanly with Ok(None).
    warehouse.storage().clear_data_cache_for_test();
    if let Some(ifc) = warehouse.storage().immutable_file_cache() {
        ifc.clear();
    }
    let reads_before_cold = log.ranges(size).len();
    let mut sc_cold = build_top_k_schedule(&spec, store, pool, 1, &rm, &cancel)
        .await
        .expect("cold option-a schedule")
        .expect("nonempty cold option-a schedule");
    let declined = whole_dict_heads::try_execute_whole_dict_heads(
        &spec,
        &mut sc_cold,
        (pool, 1, &cancel),
        &rm,
    )
    .await
    .expect("cold cache miss must decline cleanly, not error");
    assert!(declined.is_none());
    assert!(!cancel.is_cancelled());
    assert_eq!(
        log.ranges(size).len(),
        reads_before_cold,
        "zero object-store reads on cold decline"
    );
    drop(sc_cold);
    assert_eq!(pool.reserved(), 0);
}

/// Wraps a `SegmentSource` so the specified `miss_ids` wait at `barrier` and
/// return a configurable error, optionally waiting for the coordinator to
/// record the sibling's [`CacheOnlySegmentMiss`] via `wait_ack` so error
/// arrival order is strictly deterministic without sleeping.
struct BarrierErrorSource {
    /// Underlying warm segment source.
    inner: Arc<dyn vortex::layout::segments::SegmentSource>,
    /// Segment IDs that synchronize on `barrier` and fail.
    miss_ids: std::collections::HashSet<vortex::layout::segments::SegmentId>,
    /// Synchronization barrier joined by both concurrent workers.
    barrier: Arc<tokio::sync::Barrier>,
    /// Error message emitted on `miss_ids`.
    message: &'static str,
    /// If `Some`, waited on after `barrier` until the coordinator records the
    /// peer's `CacheOnlySegmentMiss`.
    wait_ack: Option<tokio::sync::watch::Receiver<bool>>,
}

impl vortex::layout::segments::SegmentSource for BarrierErrorSource {
    fn request(
        &self,
        id: vortex::layout::segments::SegmentId,
    ) -> vortex::layout::segments::SegmentFuture {
        use futures_util::FutureExt as _;
        if !self.miss_ids.contains(&id) {
            return self.inner.request(id);
        }
        let barrier = Arc::clone(&self.barrier);
        let msg = self.message;
        let wait_ack = self.wait_ack.clone();
        async move {
            let _ = barrier.wait().await;
            if let Some(mut rx) = wait_ack {
                let _ = rx.wait_for(|&recorded| recorded).await;
            }
            Err(vortex::error::vortex_err!("{msg}"))
        }
        .boxed()
    }
}

/// Collects `codes_layout` segment IDs for the `SearchPhrase` column of `vxf`.
fn codes_segment_ids(
    vxf: &vortex::file::VortexFile,
) -> std::collections::HashSet<vortex::layout::segments::SegmentId> {
    let mut slices = Vec::new();
    let ok = crate::fused::distinct_exec::collect_column_full_dict_slices(
        vxf.footer().layout(),
        "SearchPhrase",
        &mut slices,
        None,
    )
    .expect("collect slices");
    assert!(ok && !slices.is_empty(), "expected full dict slices");
    let mut ids = std::collections::HashSet::new();
    for slice in &slices {
        collect_layout_segment_ids(&slice.codes_layout, &mut ids);
    }
    assert!(!ids.is_empty(), "expected codes segment IDs");
    ids
}

/// Deterministic two-worker regression: Worker B (cache-only handle) fails
/// FIRST with `CacheOnlySegmentMiss`, while Worker A (live handle) fails
/// SECOND with a genuine decode error. Asserts `try_execute_whole_dict_heads`
/// propagates Worker A's genuine error instead of falling back to `Ok(None)`.
///
/// # Panics
///
/// Panics if setup, error precedence, caller token preservation, or pool
/// settlement fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q25_whole_dict_two_worker_genuine_error_beats_cache_miss() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        false,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let fx = Q25Fix::new(&s, &schema, &pool);
    write_prunable_dict_file(&fx, "race/p0.vortex", &["a", "b", "z"], vec![0, 1, 2, 2]).await;
    write_prunable_dict_file(&fx, "race/p1.vortex", &["c", "d", "y"], vec![0, 1, 2, 2]).await;
    let ctx = fx.ctx("race", "race", Arc::clone(&pool));
    let plan = Q25Fix::fuse(
        &ctx,
        r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" ASC LIMIT 4"#,
    )
    .await;
    let exec = find_top_k_exec(&plan).expect("top-k exec");
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(&exec.spec, &fx.store, &pool, 2, &rm, &cancel)
        .await
        .expect("schedule")
        .expect("nonempty schedule");
    assert_eq!(sc.unique_files.len(), 2);

    let vxf_a = sc.opened_files[0].take().expect("live handle for part 0");
    let vxf_b = sc.opened_files[1].take().expect("live handle for part 1");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let (ack_tx, ack_rx) = tokio::sync::watch::channel(false);
    whole_dict_heads::set_cache_miss_recorded_ack(Some(ack_tx));
    let sess = exec.spec.phase1_source.vortex_session().clone();

    // Part 0 (live handle): waits until coordinator records B's miss, then fails.
    let src_a: Arc<dyn vortex::layout::segments::SegmentSource> = Arc::new(BarrierErrorSource {
        inner: vxf_a.segment_source(),
        miss_ids: codes_segment_ids(&vxf_a),
        barrier: Arc::clone(&barrier),
        message: "genuine decode failure on part A",
        wait_ack: Some(ack_rx),
    });
    sc.opened_files[0] = Some(Arc::new(vortex::file::VortexFile::new(
        vxf_a.footer().clone(),
        src_a,
        sess.clone(),
    )));

    // Part 1 (cache-only handle): CacheOnlySegmentMiss recorded FIRST.
    let src_b: Arc<dyn vortex::layout::segments::SegmentSource> = Arc::new(BarrierErrorSource {
        inner: vxf_b.segment_source(),
        miss_ids: codes_segment_ids(&vxf_b),
        barrier,
        message: "simulated evicted code segment on part B",
        wait_ack: None,
    });
    sc.cached_opened_files = vec![
        None,
        Some(Arc::new(vortex::file::VortexFile::new(
            vxf_b.footer().clone(),
            src_b,
            sess,
        ))),
    ];
    drop((vxf_a, vxf_b));

    let res = whole_dict_heads::try_execute_whole_dict_heads(
        &exec.spec,
        &mut sc,
        (&pool, 2, &cancel),
        &rm,
    )
    .await;
    whole_dict_heads::set_cache_miss_recorded_ack(None);
    let err = res.expect_err(
        "genuine decode error must propagate instead of falling back on sibling cache miss",
    );
    assert!(
        err.to_string().contains("genuine decode failure on part A"),
        "expected genuine error from part A, got: {err}"
    );
    assert!(
        !cancel.is_cancelled(),
        "tally failure must not cancel the caller's token"
    );
    drop(sc);
    assert_eq!(pool.reserved(), 0);
}

/// Regression for Stage-1 Q25 whole-dictionary admission: verifies coalesced
/// complete contiguous byte ranges and warmed Option-A prepared-index schedules
/// activate `whole_dict_heads` with zero extra opens, while partial/overlapping
/// ranges refuse and cold cache-only segments decline cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q25_whole_dict_admits_coalesced_ranges_and_prepared_index_schedule() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        false,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let fx = Q25Fix::new(&s, &schema, &pool);
    let pad = "p".repeat(16_384);
    let vals_owned: Vec<String> = ["", "aaa", "aab", "aba", "bbb"]
        .into_iter()
        .map(|p| {
            if p.is_empty() {
                String::new()
            } else {
                format!("{p}-{pad}")
            }
        })
        .collect();
    let vals: Vec<&str> = vals_owned.iter().map(String::as_str).collect();
    let mut codes = vec![0_u32, 1, 2, 3];
    codes.extend(std::iter::repeat_n(4_u32, 16));
    let other_owned: Vec<String> = ["ccc", "ddd", "eee"]
        .into_iter()
        .map(|p| format!("{p}-{pad}"))
        .collect();
    let other_vals: Vec<&str> = other_owned.iter().map(String::as_str).collect();
    let mut other_codes = vec![0_u32, 1];
    other_codes.extend(std::iter::repeat_n(2_u32, 18));
    write_prunable_dict_file(&fx, "pruned/c0.vortex", &vals, codes).await;
    write_prunable_dict_file(&fx, "pruned/c1.vortex", &other_vals, other_codes).await;

    assert_coalesced_range_admission(&fx, &schema, &pool, &vals[1..4]).await;
    assert_prepared_index_cached_handle_admission(&fx, &pool).await;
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

/// Verifies `path`'s footer proves a single full-dictionary slice with the
/// expected `(is_sorted, is_front_coded, values_len)`.
///
/// # Panics
///
/// Panics if opening, slice collection, or any expected flag differs.
async fn assert_part_dict_flags(fx: &Q25Fix, path: &str, want: (bool, bool, usize)) {
    use object_store::ObjectStoreExt as _;
    let meta = fx
        .store
        .head(&object_store::path::Path::from(path))
        .await
        .expect("head");
    let vxf = crate::vortex_scan::open_session_vortex_file(
        &fx.s,
        &fx.store,
        &datafusion::datasource::listing::PartitionedFile::new(path, meta.size),
    )
    .await
    .expect("open");
    let mut slices = Vec::new();
    let admitted = crate::fused::distinct_exec::collect_column_full_dict_slices(
        vxf.footer().layout(),
        "SearchPhrase",
        &mut slices,
        None,
    )
    .expect("collect slices");
    assert!(
        admitted && slices.len() == 1,
        "{path}: admitted={admitted}, len={}",
        slices.len()
    );
    let s = &slices[0];
    assert_eq!(
        (s.is_sorted, s.is_front_coded, s.values_len),
        want,
        "{path}: unexpected dict flags"
    );
}

/// Runs `sql` through both DataFusion baseline and fused `VortexTopKScanExec`,
/// asserting identical output, `whole_dict_heads` admission, zero ranking code
/// visits, zero duplicate claims, zero leaked memory, and returning
/// `(snapshot, values_decoded, ranking_workers_used, max_slice_ranked)`.
///
/// # Panics
///
/// Panics on parity mismatch, missing Top-K exec, admission/work violations, or
/// leaked memory.
async fn run_parallel_rank_parity(
    ctx: &datafusion::prelude::SessionContext,
    pool: &Arc<dyn MemoryPool>,
    sql: &str,
) -> (WholeDictWorkSnapshot, usize, usize, usize) {
    let (base, fused, plan) = collect_zoned_baseline_and_fused_topk(ctx, sql).await;
    assert_eq!(fused, base, "{sql}");
    let w = find_top_k_exec(&plan)
        .expect("top-k exec")
        .spec
        .head_work
        .whole_snapshot();
    let (values_decoded, workers_used, max_slice_ranked) = whole_dict_heads::last_rank_test_stats();
    assert!(
        w.admitted
            && w.ranking_code_visits == 0
            && w.unselected_part_visits == 0
            && w.duplicate_part_claims == 0,
        "{sql}: {w:?}"
    );
    assert_eq!(pool.reserved(), 0, "{sql}: pool must settle to 0 B");
    (w, values_decoded, workers_used, max_slice_ranked)
}

/// Test `SegmentSource` synchronizing two ranking workers on `barrier` before
/// forwarding `inner.request(id)`. Deadlocks (fails via timeout) if ranking
/// executes sequentially.
struct BarrierPassSource {
    /// Underlying segment source.
    inner: Arc<dyn vortex::layout::segments::SegmentSource>,
    /// Segment IDs synchronized across concurrent ranking workers.
    sync_ids: std::collections::HashSet<vortex::layout::segments::SegmentId>,
    /// Barrier requiring both ranking workers simultaneously.
    barrier: Arc<tokio::sync::Barrier>,
}

impl vortex::layout::segments::SegmentSource for BarrierPassSource {
    fn request(
        &self,
        id: vortex::layout::segments::SegmentId,
    ) -> vortex::layout::segments::SegmentFuture {
        use futures_util::FutureExt as _;
        if !self.sync_ids.contains(&id) {
            return self.inner.request(id);
        }
        let inner = Arc::clone(&self.inner);
        let barrier = Arc::clone(&self.barrier);
        async move {
            let _ = barrier.wait().await;
            inner.request(id).await
        }
        .boxed()
    }
}

/// Collects `values_layout` segment IDs for the `SearchPhrase` column of `vxf`.
///
/// # Panics
///
/// Panics if full-dictionary slices or their segment IDs cannot be collected.
fn values_segment_ids(
    vxf: &vortex::file::VortexFile,
) -> std::collections::HashSet<vortex::layout::segments::SegmentId> {
    let mut slices = Vec::new();
    let ok = crate::fused::distinct_exec::collect_column_full_dict_slices(
        vxf.footer().layout(),
        "SearchPhrase",
        &mut slices,
        None,
    )
    .expect("collect slices");
    assert!(ok && !slices.is_empty(), "expected full dict slices");
    let mut ids = std::collections::HashSet::new();
    for slice in &slices {
        collect_layout_segment_ids(&slice.values_layout, &mut ids);
    }
    assert!(!ids.is_empty(), "expected values segment IDs");
    ids
}

/// Proves ranking runs concurrently across `>= 2` workers via a two-part
/// `Barrier(2)` gated on `values_layout` segment reads (times out if
/// sequential).
///
/// # Panics
///
/// Panics on timeout, worker count `< 2`, wrong winners, or leaked memory.
async fn assert_parallel_ranking_barrier_proof(fx: &Q25Fix, pool: &Arc<dyn MemoryPool>) {
    let ctx = fx.ctx("prbar", "srank", Arc::clone(pool));
    let plan = Q25Fix::fuse(
        &ctx,
        r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 10"#,
    )
    .await;
    let exec = find_top_k_exec(&plan).expect("top-k exec");
    let (metrics, cancel) = (ExecutionPlanMetricsSet::new(), CancellationToken::new());
    let rm = TopKRunMetrics::new(&metrics);
    let mut sc = build_top_k_schedule(&exec.spec, &fx.store, pool, 2, &rm, &cancel)
        .await
        .expect("schedule")
        .expect("nonempty schedule");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let sess = exec.spec.phase1_source.vortex_session().clone();
    // Keep only the first two files active with barrier-gated value reads.
    for slot in sc.opened_files.iter_mut().take(2) {
        let vxf = slot.take().expect("opened file");
        let src: Arc<dyn vortex::layout::segments::SegmentSource> = Arc::new(BarrierPassSource {
            inner: vxf.segment_source(),
            sync_ids: values_segment_ids(&vxf),
            barrier: Arc::clone(&barrier),
        });
        *slot = Some(Arc::new(vortex::file::VortexFile::new(
            vxf.footer().clone(),
            src,
            sess.clone(),
        )));
    }
    let retained = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        whole_dict_heads::try_execute_whole_dict_heads(
            &exec.spec,
            &mut sc,
            (pool, 2, &cancel),
            &rm,
        ),
    )
    .await
    .expect("parallel ranking barrier timed out (ranking must not be sequential)")
    .expect("whole_dict ok")
    .expect("whole_dict admitted");
    let (_values_decoded, workers_used, _max_slice_ranked) =
        whole_dict_heads::last_rank_test_stats();
    assert!(
        workers_used >= 2,
        "expected >= 2 ranking workers, got {workers_used}"
    );
    drop((retained, sc));
    assert_eq!(pool.reserved(), 0);
}

/// Test `LayoutStrategy` writing a sorted front-coded `DictLayout` with a
/// trailing `NULL` entry in `values` and non-null `codes` (matching Vortex's
/// `sort_slice_values_and_remap_codes` null-last order).
struct TrailingNullFrontCodedDictStrategy {
    /// Non-null sorted values followed by a trailing `None`.
    values: Vec<Option<String>>,
    /// Non-null dictionary codes covering every entry in `values`.
    codes: Vec<u32>,
}

#[async_trait::async_trait]
impl vortex::layout::LayoutStrategy for TrailingNullFrontCodedDictStrategy {
    /// Writes a sorted, front-coded `DictLayout` with nullable `values` and
    /// non-nullable `codes`.
    ///
    /// # Errors
    ///
    /// Returns Vortex errors if layout writing or deserialization fails.
    ///
    /// # Panics
    ///
    /// Panics if row count overflows `u64`.
    async fn write_stream(
        &self,
        ctx: vortex::layout::LayoutWriterContext,
        sink: vortex::layout::segments::SegmentSinkRef,
        mut stream: vortex::layout::sequence::SendableSequentialStream,
        mut eof: vortex::layout::sequence::SequencePointer,
        session: &vortex::session::VortexSession,
    ) -> vortex::error::VortexResult<vortex::layout::LayoutRef> {
        use futures_util::StreamExt as _;
        use vortex::array::{
            DeserializeMetadata as _, IntoArray as _, ProstMetadata,
            arrays::{PrimitiveArray, VarBinViewArray},
            validity::Validity,
        };
        use vortex::dtype::{
            DType,
            Nullability::{NonNullable, Nullable},
            PType,
        };
        use vortex::layout::{
            LayoutDeserializeArgs, LayoutParts, VTable as _,
            layouts::{
                dict::{Dict, DictLayoutMetadata, FRONT_CODE_BLOCK_SIZE},
                flat::writer::FlatLayoutStrategy,
            },
            sequence::SequentialStreamAdapter,
        };
        let dtype = stream.dtype().clone();
        while stream.next().await.is_some() {}
        let encoded: Vec<Option<Vec<u8>>> = self
            .values
            .iter()
            .enumerate()
            .map(|(i, opt)| {
                opt.as_ref().map(|s| {
                    if i % FRONT_CODE_BLOCK_SIZE == 0 {
                        s.as_bytes().to_vec()
                    } else {
                        let mut v = Vec::with_capacity(1 + s.len());
                        v.push(0_u8);
                        v.extend_from_slice(s.as_bytes());
                        v
                    }
                })
            })
            .collect();
        let va =
            VarBinViewArray::from_iter(encoded.iter().map(|o| o.as_deref()), DType::Utf8(Nullable))
                .into_array();
        let flat = FlatLayoutStrategy::default();
        let mut ve = eof.split_off();
        let vs = ve.advance();
        let vstr = Box::pin(SequentialStreamAdapter::new(
            DType::Utf8(Nullable),
            futures_util::stream::once(async move { Ok((vs, va)) }),
        ));
        let vl = flat
            .write_stream(ctx.clone(), Arc::clone(&sink), vstr, ve, session)
            .await?;
        let rc = u64::try_from(self.codes.len()).expect("rc");
        let ca = PrimitiveArray::new(
            vortex::buffer::Buffer::from(self.codes.clone()),
            Validity::NonNullable,
        )
        .into_array();
        let cs = eof.advance();
        let cstr = Box::pin(SequentialStreamAdapter::new(
            DType::Primitive(PType::U32, NonNullable),
            futures_util::stream::once(async move { Ok((cs, ca)) }),
        ));
        let cl = flat.write_stream(ctx, sink, cstr, eof, session).await?;
        let kids: Arc<dyn vortex::layout::LayoutChildren> =
            Arc::new(whole_dict_heads::TwoLayoutChildren([vl, cl]));
        let rctx = vortex::session::registry::ReadContext::new(Vec::new());
        let mb = [
            0x08_u8,
            PType::U32 as u8,
            0x10,
            0x00,
            0x18,
            0x01,
            0x20,
            0x01,
            0x28,
            0x01,
        ];
        let meta = ProstMetadata::<DictLayoutMetadata>::deserialize(&mb)?;
        let args = LayoutDeserializeArgs {
            session,
            array_read_ctx: &rctx,
            dtype: &dtype,
            row_count: rc,
            segment_ids: Vec::new(),
            children: kids.as_ref(),
        };
        let data = Dict.deserialize(&args, &meta)?;
        Ok(LayoutParts::new(Dict, dtype, rc, Vec::new(), kids, data).into_layout())
    }
}

/// Verifies a sorted front-coded dictionary with a trailing `NULL` value
/// (non-null codes) produces exact DataFusion parity on `ASC NULLS FIRST`,
/// `DESC NULLS LAST`, `DESC NULLS FIRST`, and `<> ''`.
///
/// # Panics
///
/// Panics if flags, parity, null ordering, or pool settlement fail.
async fn assert_trailing_null_sorted_dict_parity(
    s: &vortex::session::VortexSession,
    pool: &Arc<dyn MemoryPool>,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::StructArray;
    use vortex::array::validity::Validity::NonNullable;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    const NON_NULLS: usize = 64;
    let null_schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        true,
    )]));
    let nfx = Q25Fix::new(s, &null_schema, pool);
    let mut values: Vec<Option<String>> =
        (0..NON_NULLS).map(|i| Some(format!("a-{i:03}"))).collect();
    values.push(None);
    let codes: Vec<u32> = (0..=u32::try_from(NON_NULLS).expect("fits u32")).collect();
    let len = codes.len();
    let arr = StructArray::try_new(
        ["SearchPhrase"].into(),
        vec![
            vortex::array::arrays::VarBinViewArray::from_iter(
                std::iter::repeat_n(Some("x"), len),
                vortex::dtype::DType::Utf8(vortex::dtype::Nullability::Nullable),
            )
            .into_array(),
        ],
        len,
        NonNullable,
    )
    .expect("struct")
    .into_array();
    let zoned = ZonedStrategy::new(
        TrailingNullFrontCodedDictStrategy {
            values: values.clone(),
            codes,
        },
        FlatLayoutStrategy::default(),
        ZonedLayoutOptions {
            block_size: std::num::NonZeroUsize::new(len).expect("nonzero"),
            ..Default::default()
        },
    );
    nfx.put_arr(
        "nnull/p00.vortex",
        arr,
        Some(Arc::new(StructStrategy::new(
            Arc::new(FlatLayoutStrategy::default()),
            Arc::new(zoned),
        ))),
    )
    .await;
    assert_part_dict_flags(&nfx, "nnull/p00.vortex", (true, true, NON_NULLS + 1)).await;
    let nctx = nfx.ctx("nnull", "nnull", Arc::clone(pool));
    for (sql, want_first_null) in [
        (
            r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" ASC NULLS FIRST LIMIT 5"#,
            true,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" DESC NULLS LAST LIMIT 5"#,
            false,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" DESC NULLS FIRST LIMIT 5"#,
            true,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC NULLS FIRST LIMIT 5"#,
            false,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" DESC NULLS LAST LIMIT 5"#,
            false,
        ),
    ] {
        let (nw, _decoded, _workers, _max_slice) = run_parallel_rank_parity(&nctx, pool, sql).await;
        assert_eq!(nw.emitted_rows, 5, "{sql}");
        let fused = concat_batches(
            &null_schema,
            &collect(Q25Fix::fuse(&nctx, sql).await, nctx.task_ctx())
                .await
                .expect("collect"),
        )
        .expect("concat");
        let col = fused
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        assert_eq!(col.is_null(0), want_first_null, "{sql}: got {col:?}");
    }
}

/// Negative controls for unsorted dictionaries (full rank) and nullable sorted
/// front-coded dictionaries (exact parity without misordering nulls).
///
/// # Panics
///
/// Panics if dictionary flags, parity, full-rank counts, or pool settlement fail.
async fn assert_unsorted_and_nullable_controls(
    fx: &Q25Fix,
    s: &vortex::session::VortexSession,
    pool: &Arc<dyn MemoryPool>,
    entries_per_part: usize,
) {
    const UNSORTED_PARTS: usize = 2;
    let unsorted_strat = q25_dict_write_strategy(s, false);
    for p in 0..UNSORTED_PARTS {
        let mut unique = Vec::with_capacity(entries_per_part);
        for i in (0..entries_per_part).rev() {
            unique.push(format!("u{p:02}-term-{i:04}"));
        }
        let mut rows = Vec::with_capacity(entries_per_part * 2);
        for v in &unique {
            rows.push(v.as_str());
            rows.push(v.as_str());
        }
        let path = format!("urank/p{p:02}.vortex");
        fx.put_rows(&path, rows, Some(Arc::clone(&unsorted_strat)))
            .await;
        assert_part_dict_flags(fx, &path, (false, false, entries_per_part)).await;
    }
    let uctx = fx.ctx("urank", "urank", Arc::clone(pool));
    let (uw, u_decoded, _u_workers, _u_max_slice) = run_parallel_rank_parity(
        &uctx,
        pool,
        r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" ASC LIMIT 10"#,
    )
    .await;
    assert_eq!(uw.slices_total, UNSORTED_PARTS);
    assert_eq!(uw.entries_ranked, UNSORTED_PARTS * entries_per_part);
    assert_eq!(u_decoded, UNSORTED_PARTS * entries_per_part);

    assert_trailing_null_sorted_dict_parity(s, pool).await;
}

/// Verifies parallel multi-part ranking and sorted front-coded early stop
/// (prefix-only `ASC` / anchor-aligned tail `DESC`) through real
/// `VortexTopKScanExec`, plus unsorted full-rank and trailing-NULL fallback
/// negative controls.
///
/// # Panics
///
/// Panics if dictionary flags, parity, work-budget bounds, parallel worker
/// proof, or pool settlement fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q25_whole_dict_parallel_ranking_and_sorted_early_stop() {
    const PARTS: usize = 8;
    const ENTRIES_PER_PART: usize = 4_096;
    const LIMIT: usize = 10;

    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        false,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let fx = Q25Fix::new(&s, &schema, &pool);
    let sorted_strat = q25_dict_write_strategy(&s, true);
    for p in 0..PARTS {
        let mut unique = Vec::with_capacity(ENTRIES_PER_PART);
        unique.push(String::new());
        for i in 1..ENTRIES_PER_PART {
            unique.push(format!("p{p:02}-term-{i:04}-query-prefix"));
        }
        // Repeat every entry twice so ndv_ratio == 0.5 <= 0.95.
        let mut rows = Vec::with_capacity(ENTRIES_PER_PART * 2);
        for v in &unique {
            rows.push(v.as_str());
            rows.push(v.as_str());
        }
        let path = format!("srank/p{p:02}.vortex");
        fx.put_rows(&path, rows, Some(Arc::clone(&sorted_strat)))
            .await;
        assert_part_dict_flags(&fx, &path, (true, true, ENTRIES_PER_PART)).await;
    }

    let ctx = fx.ctx("srank", "srank", Arc::clone(&pool));
    let max_budget = PARTS * (LIMIT + 2);
    let desc_decode_budget = PARTS * vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;
    for (sql, want_rows, decode_budget) in [
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 10"#,
            LIMIT,
            max_budget,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" DESC LIMIT 10"#,
            LIMIT,
            desc_decode_budget,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t ORDER BY "SearchPhrase" ASC LIMIT 10"#,
            LIMIT,
            max_budget,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" = '' ORDER BY "SearchPhrase" ASC LIMIT 10"#,
            LIMIT,
            max_budget,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" = '' ORDER BY "SearchPhrase" DESC LIMIT 10"#,
            LIMIT,
            max_budget,
        ),
    ] {
        let (w, values_decoded, workers_used, max_slice_ranked) =
            run_parallel_rank_parity(&ctx, &pool, sql).await;
        assert_eq!(w.slices_total, PARTS, "{sql}");
        assert_eq!(w.emitted_rows, want_rows, "{sql}");
        assert!(
            w.entries_ranked > 0 && w.entries_ranked <= max_budget,
            "{sql}: expected sorted early stop 0 < entries_ranked <= {max_budget}, got {}",
            w.entries_ranked
        );
        assert!(
            max_slice_ranked > 0 && max_slice_ranked <= LIMIT + 2,
            "{sql}: expected per-slice bound 0 < max_slice_ranked <= {}, got {max_slice_ranked}",
            LIMIT + 2
        );
        assert!(
            values_decoded > 0 && values_decoded <= decode_budget,
            "{sql}: expected sub-slice decode 0 < values_decoded <= {decode_budget}, got {values_decoded}"
        );
        assert!(
            workers_used >= 2,
            "{sql}: expected multi-worker ranking (>= 2), got {workers_used}"
        );
    }

    assert_parallel_ranking_barrier_proof(&fx, &pool).await;
    assert_unsorted_and_nullable_controls(&fx, &s, &pool, ENTRIES_PER_PART).await;
}
