use vortex_datafusion::VortexSource;

use super::*;
use arrow::array::{Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{Field, Schema};
use datafusion::datasource::MemTable;
use datafusion::prelude::SessionContext;
use datafusion_distributed::NetworkCoalesceExec;

/// Proves Journey 3.5 `FIND-TASK-003-3`: a leader split-worker distributed
/// grouped Top-K (`SortExec(LIMIT, COUNT(*) DESC) -> AggregateExec(Final)
/// -> NetworkCoalesceExec`) is wrapped in `TwoPassDeclinedMarkerExec` ONLY
/// when `work_diagnostics_enabled()` is `true`.
#[tokio::test]
async fn distributed_split_worker_two_pass_emits_declined_marker_only_when_diagnostics_enabled() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Utf8, false),
        Field::new("k2", DataType::Utf8, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["a", "a", "b"])),
            Arc::new(StringArray::from(vec!["x", "x", "y"])),
            Arc::new(Int64Array::from(vec![1, 2, 3])),
        ],
    )
    .expect("batch");
    let ctx = SessionContext::new();
    let mem = Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("mem"));
    ctx.register_table("t", mem).expect("register");

    let baseline = ctx
        .sql("SELECT k1, k2, COUNT(*) AS c FROM t GROUP BY k1, k2 ORDER BY c DESC, k1 ASC LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");

    // Replace the `Partial` aggregate below `AggregateExec(Final)` with a
    // `NetworkCoalesceExec` to mirror a real PeerCluster leader stage.
    let distributed_leader = baseline
        .transform_up(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && matches!(
                    agg.mode(),
                    AggregateMode::Final | AggregateMode::FinalPartitioned
                )
            {
                let partial_stage = Arc::clone(peel_exchange(agg.input()));
                let net: Arc<dyn ExecutionPlan> =
                    Arc::new(NetworkCoalesceExec::try_new(partial_stage, 2, 1).expect("net"));
                let replaced = node
                    .clone()
                    .replace_children(
                        vec![net],
                        ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
                    )
                    .expect("replace child");
                return Ok(Transformed::yes(replaced));
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;

    // With work diagnostics OFF, leader plan must NOT be wrapped.
    let fused_off = fuse_vortex_plans(Arc::clone(&distributed_leader));
    assert!(
        fused_off
            .downcast_ref::<TwoPassDeclinedMarkerExec>()
            .is_none(),
        "TwoPassDeclinedMarkerExec must not wrap when work diagnostics are disabled"
    );

    // With work diagnostics ON, leader plan MUST be wrapped.
    let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fused_on = fuse_vortex_plans(distributed_leader);
    assert!(
        fused_on
            .downcast_ref::<TwoPassDeclinedMarkerExec>()
            .is_some(),
        "distributed split-worker grouped Top-K must emit TwoPassDeclinedMarkerExec when work diagnostics are enabled"
    );
}

/// Proves that `fuse_vortex_plans` keeps `DistributedExec` at the root,
/// places `TwoPassDeclinedMarkerExec` only on Stage 0 (above any
/// `NetworkBoundary`) when work diagnostics are enabled, and NEVER mutates
/// any remote stage below a `NetworkBoundary`.
#[tokio::test]
async fn distributed_exec_keeps_root_and_never_mutates_remote_stages() {
    fn contains_declined_marker(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if plan.downcast_ref::<TwoPassDeclinedMarkerExec>().is_some() {
            return true;
        }
        plan.children().into_iter().any(contains_declined_marker)
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Utf8, false),
        Field::new("k2", DataType::Utf8, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["a", "a", "b"])),
            Arc::new(StringArray::from(vec!["x", "x", "y"])),
            Arc::new(Int64Array::from(vec![1, 2, 3])),
        ],
    )
    .expect("batch");
    let ctx = SessionContext::new();
    let mem = Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("mem"));
    ctx.register_table("t", mem).expect("register");

    let baseline = ctx
        .sql("SELECT k1, k2, COUNT(*) AS c FROM t GROUP BY k1, k2 ORDER BY c DESC, k1 ASC LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");

    // Build a 3-stage plan:
    //   DistributedExec
    //     -> SortPreservingMergeExec(fetch=2)
    //       -> NetworkCoalesceExec (stage boundary)
    //         -> SortExec(fetch=2) -> AggregateExec(Final) -> NetworkCoalesceExec -> Partial
    let remote_stage2 = baseline
        .transform_up(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && matches!(
                    agg.mode(),
                    AggregateMode::Final | AggregateMode::FinalPartitioned
                )
            {
                let partial_stage = Arc::clone(peel_exchange(agg.input()));
                let net: Arc<dyn ExecutionPlan> =
                    Arc::new(NetworkCoalesceExec::try_new(partial_stage, 2, 1).expect("net"));
                let replaced = node
                    .clone()
                    .replace_children(
                        vec![net],
                        ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
                    )
                    .expect("replace child");
                return Ok(Transformed::yes(replaced));
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;

    let sort_exprs = remote_stage2
        .downcast_ref::<SortExec>()
        .map(|s| s.expr().clone())
        .or_else(|| {
            remote_stage2
                .downcast_ref::<SortPreservingMergeExec>()
                .map(|s| s.expr().clone())
        })
        .expect("root sort");
    let net_stage0: Arc<dyn ExecutionPlan> =
        Arc::new(NetworkCoalesceExec::try_new(remote_stage2, 2, 1).expect("net0"));
    let spm_stage0: Arc<dyn ExecutionPlan> =
        Arc::new(SortPreservingMergeExec::new(sort_exprs, net_stage0).with_fetch(Some(2)));
    let dist_root: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(spm_stage0));

    // Diagnostics OFF: DistributedExec stays at root, no marker anywhere.
    let fused_off = fuse_vortex_plans(Arc::clone(&dist_root));
    assert!(fused_off.downcast_ref::<DistributedExec>().is_some());
    assert!(!contains_declined_marker(&fused_off));

    // Diagnostics ON: DistributedExec stays at root, Stage 0 child is wrapped
    // in TwoPassDeclinedMarkerExec, and remote stage below NetworkBoundary is untouched.
    let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fused_on = fuse_vortex_plans(dist_root);
    let dist = fused_on
        .downcast_ref::<DistributedExec>()
        .expect("DistributedExec must remain at root");
    let stage0 = dist.children()[0];
    let marker = stage0
        .downcast_ref::<TwoPassDeclinedMarkerExec>()
        .expect("Stage 0 must be wrapped in TwoPassDeclinedMarkerExec");
    // Verify nothing inside or below the NetworkBoundary was wrapped.
    let spm = marker.children()[0];
    let net = spm.children()[0];
    assert!(net.is_network_boundary());
    assert!(
        !contains_declined_marker(net),
        "remote stages below NetworkBoundary must never contain TwoPassDeclinedMarkerExec"
    );
}

/// Proves narrow ordered Top-K admission requires proven exact sort-key
/// bounds (not merely `total_files > 1`):
/// - Multi-file Q24/Q26 WITHOUT exact sort-key bounds decline
///   [`VortexTopKScanExec`] and stay on DataFusion's `SortExec`.
/// - Multi-file Q24/Q26 WITH exact per-file sort-key bounds admit
///   [`VortexTopKScanExec`] and match DataFusion baseline.
/// - Multi-file Q25 (`ORDER BY search_phrase LIMIT 2`, leading key `Utf8`)
///   declines [`VortexTopKScanExec`] even when bounds exist.
#[tokio::test]
async fn narrow_numeric_top_k_requires_exact_sort_key_bounds() {
    use arrow::compute::concat_batches;
    use datafusion::common::ScalarValue;
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::common::tree_node::{Transformed, TreeNode};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::SessionConfig;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
            return true;
        }
        plan.children().into_iter().any(contains_top_k)
    }

    fn attach_exact_event_time_bounds(
        plan: Arc<dyn ExecutionPlan>,
        bounds: &[(i64, i64)],
    ) -> Arc<dyn ExecutionPlan> {
        plan.transform_up(|node| {
            let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
                return Ok(Transformed::no(node));
            };
            let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
                return Ok(Transformed::no(node));
            };
            let mut next_cfg = fsc.clone();
            let mut file_i = 0_usize;
            next_cfg.file_groups = next_cfg
                .file_groups
                .into_iter()
                .map(|group| {
                    let files = group
                        .into_inner()
                        .into_iter()
                        .map(|mut file| {
                            let (lo, hi) = bounds[file_i % bounds.len()];
                            file_i += 1;
                            let stats = Statistics {
                                num_rows: Precision::Exact(3),
                                total_byte_size: Precision::Absent,
                                column_statistics: vec![
                                    ColumnStatistics {
                                        null_count: Precision::Exact(0),
                                        min_value: Precision::Exact(ScalarValue::Int64(Some(lo))),
                                        max_value: Precision::Exact(ScalarValue::Int64(Some(hi))),
                                        ..ColumnStatistics::new_unknown()
                                    },
                                    ColumnStatistics::new_unknown(),
                                ],
                            };
                            file.statistics = Some(Arc::new(stats));
                            file
                        })
                        .collect();
                    datafusion::datasource::physical_plan::FileGroup::new(files)
                })
                .collect();
            Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
                next_cfg,
            )))))
        })
        .expect("transform")
        .data
    }

    fn strip_file_statistics(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
        plan.transform_up(|node| {
            let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
                return Ok(Transformed::no(node));
            };
            let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
                return Ok(Transformed::no(node));
            };
            let mut next_cfg = fsc.clone();
            next_cfg.file_groups = next_cfg
                .file_groups
                .into_iter()
                .map(|group| {
                    let files = group
                        .into_inner()
                        .into_iter()
                        .map(|mut file| {
                            file.statistics = None;
                            file
                        })
                        .collect();
                    datafusion::datasource::physical_plan::FileGroup::new(files)
                })
                .collect();
            Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
                next_cfg,
            )))))
        })
        .expect("transform")
        .data
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let batch0 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![30, 10, 20])),
            Arc::new(StringArray::from(vec!["beta", "", "alpha"])),
        ],
    )
    .expect("batch0");
    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![20, 5, 40])),
            Arc::new(StringArray::from(vec!["aardvark", "", "gamma"])),
        ],
    )
    .expect("batch1");

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, batch) in [&batch0, &batch1].into_iter().enumerate() {
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("data/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");
    }

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-planner/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://topk-planner/data/").expect("table url");
    let table_cfg = ListingTableConfig::new(table_url)
        .with_listing_options(opts)
        .with_schema(Arc::clone(&schema));
    let table = Arc::new(ListingTable::try_new(table_cfg).expect("listing table"));
    ctx.register_table("t", table).expect("register");

    // 1. Without exact sort-key bounds (even with `total_files > 1`),
    //    narrow Q24/Q26/Q25 all decline and stay on vectorized SortExec.
    for (label, sql) in [
        (
            "Q24_unbounded",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time LIMIT 2",
        ),
        (
            "Q26_unbounded",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase LIMIT 2",
        ),
        (
            "Q25_unbounded",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 2",
        ),
    ] {
        let plan = strip_file_statistics(
            ctx.sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
        );
        let fused = fuse_vortex_plans(plan);
        assert!(
            !contains_top_k(&fused),
            "{label}: narrow Top-K without exact bounds must NOT admit VortexTopKScanExec"
        );
    }

    // 2. With exact sort-key bounds, Q24 and Q26 admit VortexTopKScanExec
    //    and match baseline; Q25 (narrow Utf8 leading key without deferred
    //    payload) declines and stays on vectorized SortExec.
    let file_bounds = [(10_i64, 30_i64), (5_i64, 40_i64)];
    for (label, sql, expect_admitted) in [
        (
            "Q24",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time LIMIT 2",
            true,
        ),
        (
            "Q26",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase LIMIT 2",
            true,
        ),
        (
            "Q25",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 2",
            false,
        ),
    ] {
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = attach_exact_event_time_bounds(
            ctx.sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
            &file_bounds,
        );
        let fused = fuse_vortex_plans(plan_for_fuse);
        assert_eq!(
            contains_top_k(&fused),
            expect_admitted,
            "{label}: unexpected VortexTopKScanExec admission for `{sql}`"
        );

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        if label == "Q24" {
            let mut base_vals: Vec<&str> = base_cat
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("str")
                .iter()
                .flatten()
                .collect();
            let mut fused_vals: Vec<&str> = fused_cat
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("str")
                .iter()
                .flatten()
                .collect();
            base_vals.sort_unstable();
            fused_vals.sort_unstable();
            assert_eq!(fused_vals, base_vals, "{label}: result parity mismatch");
        } else {
            assert_eq!(
                fused_cat, base_cat,
                "{label}: exact ordered parity mismatch"
            );
        }
    }
}

/// Verifies `has_narrow_numeric_top_k_advantage` recognizes repartitioned
/// multi-file Vortex scans whose contiguous `0..size` byte ranges coalesce
/// back into unsliced files with exact leading sort-key bounds, while
/// declining partial genuine byte-range subsets.
#[test]
fn narrow_numeric_top_k_advantage_recognizes_repartitioned_full_file_ranges() {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::datasource::listing::{FileRange, PartitionedFile};
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use datafusion::scalar::ScalarValue;

    let schema = Arc::new(Schema::new(vec![Field::new(
        "event_time",
        DataType::Int64,
        false,
    )]));
    let session = crate::oracle::vortex_scan::oracle_vortex_session();
    let source = VortexSource::new(Arc::clone(&schema).into(), session);

    let make_stats = |min_v: i64, max_v: i64| {
        Arc::new(Statistics {
            num_rows: Precision::Exact(100),
            total_byte_size: Precision::Absent,
            column_statistics: vec![ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int64(Some(min_v))),
                max_value: Precision::Exact(ScalarValue::Int64(Some(max_v))),
                ..ColumnStatistics::new_unknown()
            }],
        })
    };

    let mut f0_a = PartitionedFile::new("part-0.vortex", 1000).with_statistics(make_stats(0, 99));
    f0_a.range = Some(FileRange { start: 0, end: 500 });
    let mut f0_b = PartitionedFile::new("part-0.vortex", 1000).with_statistics(make_stats(0, 99));
    f0_b.range = Some(FileRange {
        start: 500,
        end: 1000,
    });

    let mut f1_a =
        PartitionedFile::new("part-1.vortex", 1000).with_statistics(make_stats(100, 199));
    f1_a.range = Some(FileRange { start: 0, end: 500 });
    let mut f1_b =
        PartitionedFile::new("part-1.vortex", 1000).with_statistics(make_stats(100, 199));
    f1_b.range = Some(FileRange {
        start: 500,
        end: 1000,
    });

    let sort_expr = PhysicalSortExpr {
        expr: Arc::new(Column::new("event_time", 0)),
        options: arrow::compute::SortOptions {
            descending: false,
            nulls_first: false,
        },
    };

    // Full contiguous 0..1000 across 2 files -> coalesces to 2 unsliced bounded files -> true.
    let full_fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://repart-planner").expect("url"),
        Arc::new(source.clone()) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![
        FileGroup::new(vec![f0_a.clone(), f1_a.clone()]),
        FileGroup::new(vec![f0_b, f1_b]),
    ])
    .build();
    assert!(
        has_narrow_numeric_top_k_advantage(&full_fsc, &schema, &sort_expr),
        "repartitioned contiguous 0..size multi-file scan must have narrow numeric Top-K advantage"
    );

    // Partial genuine subsets (0..500 only) -> must NOT coalesce -> false.
    let partial_fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://repart-planner").expect("url"),
        Arc::new(source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![f0_a, f1_a])])
    .build();
    assert!(
        !has_narrow_numeric_top_k_advantage(&partial_fsc, &schema, &sort_expr),
        "partial byte-range subsets must NOT be treated as unsliced bounded files"
    );
}

/// Recursively collects all `.rs` files under `dir` in deterministic sorted order.
fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read oracle source directory")
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Minimal Rust code token emitted by [`lex_rust_code_tokens`] (all
/// comments, whitespace, and string/byte/char literals stripped with full
/// multi-line lexical state).
#[derive(Debug, PartialEq, Eq)]
enum CodeToken<'a> {
    /// Identifier or keyword (e.g. `open_object_store`, `cfg`, `test`, `fn`).
    Ident(&'a str),
    /// Single punctuation byte (`{`, `}`, `.`, `(`, `)`, `#`, `[`, `]`, `;`, ...).
    Punct(u8),
}

/// Lexes `src` with persistent multi-line Rust lexical state (nested
/// `/* ... */` block comments, `//` line comments, regular `"..."` /
/// `b"..."` / `c"..."` strings, `r#"..."#` / `br#"..."#` / `cr#"..."#` raw
/// strings, and char/byte literals `'a'` / `'\u{...}'` / `b'{'` without
/// consuming lifetimes), returning `(1-based line, CodeToken)` pairs.
fn lex_rust_code_tokens(src: &str) -> Vec<(usize, CodeToken<'_>)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1usize;

    while i < len {
        let b = bytes[i];

        // Whitespace.
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }

        // `//` line comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Nested `/* ... */` block comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literals: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
        let raw_prefix_len = if b == b'r' {
            Some(1)
        } else if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            Some(2)
        } else {
            None
        };
        if let Some(plen) = raw_prefix_len {
            let mut j = i + plen;
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                i = j + 1;
                while i < len {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        let mut closing = 0usize;
                        while closing < hashes && i + closing < len && bytes[i + closing] == b'#' {
                            closing += 1;
                        }
                        if closing == hashes {
                            i += closing;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
        }

        // Regular / byte / C string literals: `"..."`, `b"..."`, `c"..."`.
        let str_start = if b == b'"' {
            Some(i + 1)
        } else if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(start) = str_start {
            i = start;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            continue;
        }

        // Char / byte literals: `'a'`, `'\n'`, `'\x7f'`, `'\u{1234}'`, `b'{'`,
        // while leaving lifetimes (`'a`, `'static`) untouched.
        let char_quote_pos = if b == b'\'' {
            Some(i)
        } else if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(qpos) = char_quote_pos {
            let mut j = qpos + 1;
            let mut matched_end = None;
            if j < len && bytes[j] == b'\\' {
                j += 1;
                if j < len {
                    j += 1;
                    while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        j += 1;
                    }
                    if j < len && bytes[j] == b'\'' {
                        matched_end = Some(j + 1);
                    }
                }
            } else if j < len && bytes[j] != b'\n' && bytes[j] != b'\'' {
                // Advance one UTF-8 scalar and check for immediate closing `'`.
                let ch_len = src[j..].chars().next().map_or(1, char::len_utf8);
                if j + ch_len < len && bytes[j + ch_len] == b'\'' {
                    matched_end = Some(j + ch_len + 1);
                }
            }
            if let Some(end) = matched_end {
                i = end;
                continue;
            }
        }

        // Identifier / keyword.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push((line, CodeToken::Ident(&src[start..i])));
            continue;
        }

        // Punctuation / other single byte.
        tokens.push((line, CodeToken::Punct(b)));
        i += 1;
    }

    tokens
}

/// Scans `src` (relative path `rel`) for production `. open_object_store (`
/// method-call token sequences outside `#[cfg(test)]` blocks and outside
/// `vortex_scan.rs::open_session_vortex_file`.
///
/// Returns `(violations, saw_sanctioned_open)`.
fn scan_open_object_store_calls(rel: &str, src: &str) -> (Vec<String>, bool) {
    let is_vortex_scan = rel == "vortex_scan.rs";
    let tokens = lex_rust_code_tokens(src);
    let lines: Vec<&str> = src.lines().collect();

    let mut violations = Vec::new();
    let mut saw_sanctioned_open = false;

    let mut brace_depth: usize = 0;
    let mut pending_cfg_test = false;
    let mut cfg_test_exit_depth: Option<usize> = None;
    let mut pending_sanctioned_fn = false;
    let mut sanctioned_fn_exit_depth: Option<usize> = None;

    for idx in 0..tokens.len() {
        let (line_no, ref tok) = tokens[idx];

        // Match `#[cfg(test)]` outside existing `#[cfg(test)]` blocks.
        if cfg_test_exit_depth.is_none()
            && idx + 5 < tokens.len()
            && tokens[idx].1 == CodeToken::Punct(b'#')
            && tokens[idx + 1].1 == CodeToken::Punct(b'[')
            && tokens[idx + 2].1 == CodeToken::Ident("cfg")
            && tokens[idx + 3].1 == CodeToken::Punct(b'(')
            && tokens[idx + 4].1 == CodeToken::Ident("test")
            && tokens[idx + 5].1 == CodeToken::Punct(b')')
        {
            pending_cfg_test = true;
        }

        // Match `fn open_session_vortex_file` in `vortex_scan.rs`.
        if cfg_test_exit_depth.is_none()
            && is_vortex_scan
            && idx + 1 < tokens.len()
            && tokens[idx].1 == CodeToken::Ident("fn")
            && tokens[idx + 1].1 == CodeToken::Ident("open_session_vortex_file")
        {
            pending_sanctioned_fn = true;
        }

        let in_cfg_test = cfg_test_exit_depth.is_some();
        let in_sanctioned_fn = sanctioned_fn_exit_depth.is_some();

        // Match `.` `open_object_store` `(` across arbitrary whitespace/newlines/comments.
        if !in_cfg_test
            && idx + 2 < tokens.len()
            && tokens[idx].1 == CodeToken::Punct(b'.')
            && tokens[idx + 1].1 == CodeToken::Ident("open_object_store")
            && tokens[idx + 2].1 == CodeToken::Punct(b'(')
        {
            if in_sanctioned_fn {
                saw_sanctioned_open = true;
            } else {
                let snippet = lines
                    .get(tokens[idx + 1].0.saturating_sub(1))
                    .map_or("", |l| l.trim());
                violations.push(format!("{rel}:{}: {snippet}", tokens[idx + 1].0));
            }
        }

        match tok {
            CodeToken::Punct(b'{') => {
                if pending_cfg_test && cfg_test_exit_depth.is_none() {
                    cfg_test_exit_depth = Some(brace_depth);
                    pending_cfg_test = false;
                }
                if pending_sanctioned_fn && sanctioned_fn_exit_depth.is_none() {
                    sanctioned_fn_exit_depth = Some(brace_depth);
                    pending_sanctioned_fn = false;
                }
                brace_depth += 1;
            }
            CodeToken::Punct(b'}') => {
                brace_depth = brace_depth.saturating_sub(1);
                if cfg_test_exit_depth == Some(brace_depth) {
                    cfg_test_exit_depth = None;
                }
                if sanctioned_fn_exit_depth == Some(brace_depth) {
                    sanctioned_fn_exit_depth = None;
                }
            }
            CodeToken::Punct(b';') if brace_depth == 0 => {
                pending_cfg_test = false;
                pending_sanctioned_fn = false;
            }
            _ => {
                let _ = line_no;
            }
        }
    }

    (violations, saw_sanctioned_open)
}

#[test]
fn forbid_direct_open_object_store_bypasses_in_oracle() {
    // Self-test lexical edge cases: nested block comments, raw strings,
    // char literals, multiline/comment-split method calls, and #[cfg(test)].
    let synthetic = r##"
        /* outer /* inner #[cfg(test)] { .open_object_store( */
           still inside comment .open_object_store( {
        */
        const RAW: &str = r#"not code { #[cfg(test)] .open_object_store("#;
        const CH: char = '{';
        fn bad() {
            session
                . /* split */ open_object_store
                (store, path);
        }
        #[cfg(test)]
        mod tests {
            fn allowed_in_test() {
                let _ = '}';
                session.open_object_store(store, path);
            }
        }
    "##;
    let (syn_violations, syn_sanctioned) = scan_open_object_store_calls("synthetic.rs", synthetic);
    assert!(!syn_sanctioned);
    assert_eq!(
        syn_violations.len(),
        1,
        "expected exactly 1 multiline production bypass, got: {syn_violations:?}"
    );

    let oracle_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/oracle");
    let mut files = Vec::new();
    collect_rs_files(&oracle_root, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust source files under {}",
        oracle_root.display()
    );

    let mut violations = Vec::new();
    let mut saw_sanctioned_open = false;

    for path in files {
        let rel = path
            .strip_prefix(&oracle_root)
            .expect("relative path under src/oracle")
            .to_string_lossy()
            .replace('\\', "/");
        let content = std::fs::read_to_string(&path).expect("read oracle source file");
        let (file_violations, file_sanctioned) = scan_open_object_store_calls(&rel, &content);
        violations.extend(file_violations);
        saw_sanctioned_open |= file_sanctioned;
    }

    assert!(
        saw_sanctioned_open,
        "expected to observe sanctioned `.open_object_store(` inside vortex_scan.rs::open_session_vortex_file"
    );
    assert!(
        violations.is_empty(),
        "direct `.open_object_store(` calls in src/oracle/ production code bypass VortexStoreSession; \
         route through `vortex_scan::open_session_vortex_file` or `open_session_footer` instead:\n{}",
        violations.join("\n")
    );
}

/// Verifies that `extract_same_col_length_metric` requires concrete
/// built-in DataFusion `CharacterLengthFunc` / `OctetLengthFunc` identity
/// (declining custom UDFs that merely share the name `"character_length"`
/// or `"octet_length"`) and declines narrowing string/binary casts such as
/// `LargeUtf8 -> Utf8` while accepting guaranteed-lossless casts such as
/// `Utf8 -> LargeUtf8`.
#[test]
fn length_metric_matcher_rejects_custom_udf_and_narrowing_string_casts() {
    use arrow::datatypes::{Field, Schema};
    use datafusion::common::config::ConfigOptions;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use datafusion::logical_expr::{
        ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
    };
    use datafusion::physical_expr::expressions::CastExpr;
    use vortex::session::VortexSession;
    use vortex_datafusion::VortexSource;

    #[derive(Debug, PartialEq, Eq, Hash)]
    struct CustomNamedLenUdf {
        name: &'static str,
        sig: Signature,
    }

    impl ScalarUDFImpl for CustomNamedLenUdf {
        fn name(&self) -> &str {
            self.name
        }
        fn signature(&self) -> &Signature {
            &self.sig
        }
        fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
            Ok(DataType::Int32)
        }
        fn invoke_with_args(
            &self,
            _args: ScalarFunctionArgs,
        ) -> datafusion::error::Result<ColumnarValue> {
            unreachable!("planner-only test")
        }
    }

    let raw_schema = Arc::new(Schema::new(vec![
        Field::new("s_utf8", DataType::Utf8, true),
        Field::new("s_large", DataType::LargeUtf8, true),
    ]));
    let vortex_source = Arc::new(VortexSource::new(
        Arc::clone(&raw_schema).into(),
        VortexSession::empty(),
    ));
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::local_filesystem(),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .build();
    let leaf = MatchedLeaf {
        file_scan_config,
        vortex_source,
        raw_schema: Arc::clone(&raw_schema),
        scan_stats: None,
        cols: vec![LeafCol::Scan(0), LeafCol::Scan(1)],
        input_schema: Arc::clone(&raw_schema),
    };
    let cfg = Arc::new(ConfigOptions::default());
    let return_i32 = Arc::new(Field::new("len", DataType::Int32, true));

    // 1. Custom UDF named "character_length" MUST be declined.
    let custom_char = Arc::new(ScalarUDF::new_from_impl(CustomNamedLenUdf {
        name: "character_length",
        sig: Signature::exact(vec![DataType::Utf8], Volatility::Immutable),
    }));
    let custom_char_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        custom_char,
        vec![Arc::new(Column::new("s_utf8", 0))],
        Arc::clone(&return_i32),
        Arc::clone(&cfg),
    ));
    assert_eq!(
        extract_same_col_length_metric(&custom_char_expr, &leaf, 0),
        None,
        "custom UDF named character_length must be declined"
    );

    // 2. Custom UDF named "octet_length" MUST be declined.
    let custom_octet = Arc::new(ScalarUDF::new_from_impl(CustomNamedLenUdf {
        name: "octet_length",
        sig: Signature::exact(vec![DataType::Utf8], Volatility::Immutable),
    }));
    let custom_octet_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "octet_length",
        custom_octet,
        vec![Arc::new(Column::new("s_utf8", 0))],
        Arc::clone(&return_i32),
        Arc::clone(&cfg),
    ));
    assert_eq!(
        extract_same_col_length_metric(&custom_octet_expr, &leaf, 0),
        None,
        "custom UDF named octet_length must be declined"
    );

    // 3. Built-in CharacterLengthFunc with guaranteed-lossless Utf8 -> LargeUtf8 is accepted.
    let builtin_char = datafusion::functions::unicode::character_length();
    let widen_arg: Arc<dyn PhysicalExpr> = Arc::new(CastExpr::new(
        Arc::new(Column::new("s_utf8", 0)),
        DataType::LargeUtf8,
        None,
    ));
    let builtin_widen_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        Arc::clone(&builtin_char),
        vec![widen_arg],
        Arc::clone(&return_i32),
        Arc::clone(&cfg),
    ));
    assert_eq!(
        extract_same_col_length_metric(&builtin_widen_expr, &leaf, 0),
        Some(LengthMetric::CharLength),
        "built-in character_length with lossless Utf8 -> LargeUtf8 cast must be accepted"
    );

    // 4. Built-in CharacterLengthFunc with narrowing LargeUtf8 -> Utf8 MUST be declined.
    let narrow_arg: Arc<dyn PhysicalExpr> = Arc::new(CastExpr::new(
        Arc::new(Column::new("s_large", 1)),
        DataType::Utf8,
        None,
    ));
    let builtin_narrow_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        builtin_char,
        vec![narrow_arg],
        return_i32,
        cfg,
    ));
    assert_eq!(
        extract_same_col_length_metric(&builtin_narrow_expr, &leaf, 1),
        None,
        "narrowing LargeUtf8 -> Utf8 cast must not be peeled"
    );
}

/// Verifies that `HAVING COUNT(*) > N` / `>= N` (including reversed
/// literal order and `AND` conjuncts) pushes [`DictHavingCountFloor`] into
/// [`FusedDictGroupExec`] through `fuse_vortex_plans` while preserving the
/// outer `FilterExec`, declines `OR` / negative / overflowing bounds, and
/// matches vanilla DataFusion SQL parity end-to-end.
#[tokio::test]
async fn dict_group_having_count_floor_pushed_from_sql_filter_with_parity() {
    use std::collections::HashMap;

    use arrow::array::{Float64Array, Int64Array, StringViewArray};
    use arrow::datatypes::{Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::datasource::memory::MemTable;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{collect, displayable};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use vortex::VortexSessionDefault as _;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::session::VortexSession;
    use vortex_datafusion::VortexFormat;

    /// Recursively finds the first [`FusedDictGroupExec`] node in `plan`.
    fn find_dict_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<&FusedDictGroupExec> {
        if let Some(d) = plan.downcast_ref::<FusedDictGroupExec>() {
            return Some(d);
        }
        for child in plan.children() {
            if let Some(found) = find_dict_exec(child) {
                return Some(found);
            }
        }
        None
    }

    /// Returns `true` if `plan` contains any [`FilterExec`] node.
    fn has_filter_exec(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if plan.downcast_ref::<FilterExec>().is_some() {
            return true;
        }
        plan.children().into_iter().any(has_filter_exec)
    }

    let store = Arc::new(InMemory::new());
    let vx_session = VortexSession::default();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));

    // Build 3 hot hosts (count = 80 each) + 40 cold hosts (count = 3 each)
    // across 2 Vortex files.
    let mut all_batches: Vec<RecordBatch> = Vec::new();
    for file_idx in 0..2_usize {
        let mut vals: Vec<Option<String>> = Vec::new();
        for h in 0..3_usize {
            for rep in 0..40_usize {
                if rep % 2 == 0 {
                    vals.push(Some(format!(
                        "http://www.hot{h}.example/a/{file_idx}_{rep}"
                    )));
                } else {
                    vals.push(Some(format!(
                        "https://hot{h}.example/z/longer_path_{file_idx}_{rep}"
                    )));
                }
            }
        }
        for c in 0..40_usize {
            vals.push(Some(format!("https://cold{c:02}.test/item/{file_idx}")));
            if file_idx == 0 {
                vals.push(Some(format!("https://cold{c:02}.test/extra/{file_idx}")));
            }
        }
        vals.push(Some(String::new()));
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
        let path = ObjPath::from(format!("hits/part_{file_idx}.vortex"));
        store.put(&path, buf.into()).await.expect("put");
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(
        &url::Url::parse("memory://having/").expect("url"),
        Arc::clone(&store) as Arc<dyn object_store::ObjectStore>,
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);

    let table_url = ListingTableUrl::parse("memory://having/hits/").expect("table url");
    let format = Arc::new(VortexFormat::new(vx_session));
    let listing = ListingTable::try_new(
        ListingTableConfig::new(table_url)
            .with_listing_options(ListingOptions::new(format).with_file_extension(".vortex"))
            .with_schema(Arc::clone(&schema)),
    )
    .expect("listing");
    ctx.register_table("vx_hits", Arc::new(listing))
        .expect("register vx_hits");
    ctx.register_table(
        "mem_hits",
        Arc::new(MemTable::try_new(Arc::clone(&schema), vec![all_batches]).expect("mem")),
    )
    .expect("register mem_hits");

    let sql_vx = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                         AVG(LENGTH(referer)) AS l, \
                         COUNT(*) AS c, \
                         MIN(referer) AS mn \
                  FROM vx_hits \
                  WHERE referer <> '' \
                  GROUP BY 1 \
                  HAVING COUNT(*) > 50 \
                  ORDER BY l DESC \
                  LIMIT 10";
    let sql_mem = sql_vx.replace("vx_hits", "mem_hits");

    let physical = ctx
        .sql(sql_vx)
        .await
        .expect("sql vx")
        .create_physical_plan()
        .await
        .expect("physical plan");
    let fused = fuse_vortex_plans(physical);
    let plan_text = format!("{}", displayable(fused.as_ref()).indent(true));
    let dict_exec = find_dict_exec(&fused)
        .unwrap_or_else(|| panic!("expected FusedDictGroupExec in plan:\n{plan_text}"));
    let floor = dict_exec.having_count_floor().unwrap_or_else(|| {
        panic!("expected having_count_floor on FusedDictGroupExec:\n{plan_text}")
    });
    assert_eq!(
        floor.min_count, 51,
        "COUNT(*) > 50 must encode min_count=51"
    );
    assert!(
        has_filter_exec(&fused),
        "outer FilterExec must remain intact:\n{plan_text}"
    );

    let fused_batches = collect(fused, ctx.task_ctx()).await.expect("collect fused");
    let ref_batches = ctx
        .sql(&sql_mem)
        .await
        .expect("sql mem")
        .collect()
        .await
        .expect("collect mem");

    let collect_map = |batches: &[RecordBatch]| -> HashMap<String, (f64, i64, String)> {
        let mut out = HashMap::new();
        for b in batches {
            let ks = b
                .column(0)
                .as_any()
                .downcast_ref::<StringViewArray>()
                .expect("k");
            let ls = b
                .column(1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("l");
            let cs = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            let mns = b
                .column(3)
                .as_any()
                .downcast_ref::<StringViewArray>()
                .expect("mn");
            for r in 0..b.num_rows() {
                out.insert(
                    ks.value(r).to_owned(),
                    (ls.value(r), cs.value(r), mns.value(r).to_owned()),
                );
            }
        }
        out
    };

    let got = collect_map(&fused_batches);
    let exp = collect_map(&ref_batches);
    assert_eq!(got.len(), 3, "only the 3 hot hosts have count > 50");
    assert_eq!(got.len(), exp.len());
    for (k, (el, ec, emn)) in &exp {
        let (gl, gc, gmn) = got.get(k).expect("matching host");
        assert_eq!(gc, ec);
        assert_eq!(gmn, emn);
        assert!((gl - el).abs() < 1e-9);
    }

    // Unit checks on `extract_having_count_floor` for OR, negative, and reversed bounds.
    let aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::CountStar,
    ];
    let reversed: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Literal::new(ScalarValue::Int64(Some(50)))),
        Operator::LtEq,
        Arc::new(Column::new("c", 2)),
    ));
    assert_eq!(
        extract_having_count_floor(&reversed, &aggs),
        Some(DictHavingCountFloor {
            count_agg_idx: 1,
            min_count: 50,
        })
    );
    let or_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::clone(&reversed),
        Operator::Or,
        Arc::new(BinaryExpr::new(
            Arc::new(Column::new("c", 2)),
            Operator::Gt,
            Arc::new(Literal::new(ScalarValue::Int64(Some(10)))),
        )),
    ));
    assert_eq!(extract_having_count_floor(&or_expr, &aggs), None);
    let neg_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("c", 2)),
        Operator::Gt,
        Arc::new(Literal::new(ScalarValue::Int64(Some(-5)))),
    ));
    assert_eq!(extract_having_count_floor(&neg_expr, &aggs), None);
    assert_eq!(pool.reserved(), 0);
}
