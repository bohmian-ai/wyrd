/// Builds one `20_000`-row Vortex struct array for Q30/Q31/Q16/Q18 tests,
/// returning `(struct_array, non_empty_search_phrase_rows)`.
///
/// # Errors
/// Returns Vortex array construction errors.
fn q30_part_struct(part: usize) -> DataFusionResult<(vortex::array::ArrayRef, usize)> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray as P, StructArray, VarBinViewArray};
    let ext = |e: Box<dyn std::error::Error + Send + Sync>| DataFusionError::External(e);
    let rows_per_file = 20_000_usize;
    let mut non_empty = 0_usize;
    let (mut se, mut se16, mut cip, mut cip_nn) = (vec![], vec![], vec![], vec![]);
    let (mut watch, mut uid, mut et, mut is_ref, mut res_w, mut sp) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    for r in 0..rows_per_file {
        let g = if (1_018..1_030).contains(&r) {
            777_usize
        } else if r >= rows_per_file - 12 || (part == 1 && r < 12) {
            888_usize
        } else if r < 60 {
            10 + (r / 20)
        } else {
            (r / 4) + (part * 100)
        };
        let code = if r < 60 {
            Some(1_u32)
        } else if r % 5 == 0 {
            Some(0)
        } else if r % 19 == 0 {
            None
        } else {
            Some(u32::try_from(1 + (g % 3)).expect("dict code"))
        };
        non_empty += usize::from(matches!(code, Some(c) if c != 0));
        let (g32, g16) = (
            i32::try_from(g).expect("i32"),
            i16::try_from(g % 100).expect("i16"),
        );
        se.push((r != 61 && r != 63).then_some(g32 % 17));
        se16.push(g16 % 17);
        cip.push((r != 62 && r != 63).then_some(g32));
        cip_nn.push(g32);
        watch.push(Some(i64::from(g32) * 10 + i64::from(g32 % 3)));
        uid.push(Some(1_000_000 + i64::from(g32)));
        et.push(Some(
            1_372_636_800_i64 + i64::from(g32) * 60 + i64::try_from(r % 60).expect("60"),
        ));
        let ref_null = g == 10 || g == 12 || (r % 3 == 0 && g >= 60);
        let res_null = g == 11 || g == 12 || (r % 4 == 0 && g >= 60);
        is_ref.push((!ref_null).then_some(i32::from(r % 2 == 0)));
        res_w.push((!res_null).then_some(800 + (g32 % 5) * 160 + i32::try_from(r % 7).expect("7")));
        sp.push(code);
    }
    let dict = DictArray::try_new(
        P::from_option_iter(sp).into_array(),
        VarBinViewArray::from_iter_str(["", "alpha", "beta", "gamma"]).into_array(),
    )
    .map_err(|e| ext(e.into()))?
    .into_array();
    let cols = vec![
        P::from_option_iter(se).into_array(),
        P::from_iter(se16).into_array(),
        P::from_option_iter(cip).into_array(),
        P::from_iter(cip_nn).into_array(),
        P::from_option_iter(watch).into_array(),
        P::from_option_iter(uid).into_array(),
        P::from_option_iter(et).into_array(),
        P::from_option_iter(is_ref).into_array(),
        P::from_option_iter(res_w).into_array(),
        dict,
    ];
    let names = [
        "SearchEngineID",
        "SearchEngineID16",
        "ClientIP",
        "ClientIP_nn",
        "WatchID",
        "UserID",
        "EventTime",
        "IsRefresh",
        "ResolutionWidth",
        "SearchPhrase",
    ];
    let v = vortex::array::validity::Validity::NonNullable;
    let st = StructArray::try_new(names.into(), cols, rows_per_file, v)
        .map_err(|e| ext(e.into()))?
        .into_array();
    Ok((st, non_empty))
}

/// Writes two `20_000`-row multi-tile Vortex files containing ClickBench
/// Q30/Q31/Q16/Q18 columns with `""`/`NULL` `SearchPhrase` rows, `NULL`-only
/// aggregate groups, `EventTime`, and cross-file/cross-tile runs.
///
/// # Errors
/// Returns Vortex encoding, object-store, or DataFusion registration errors.
async fn q30_vortex_ctx() -> DataFusionResult<(datafusion::prelude::SessionContext, usize)> {
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    let (store, session) = (
        Arc::new(object_store::memory::InMemory::new()),
        crate::vortex_scan::oracle_vortex_session(),
    );
    let ext = |e: Box<dyn std::error::Error + Send + Sync>| DataFusionError::External(e);
    let mut non_empty_rows = 0_usize;
    for part in 0..2_usize {
        let (st, n) = q30_part_struct(part)?;
        non_empty_rows += n;
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, st.to_array_stream())
            .await
            .map_err(|e| ext(e.into()))?;
        let path = object_store::path::Path::from(format!("q30/p{part}.vortex"));
        store.put(&path, bytes::Bytes::from(buf).into()).await?;
    }
    let rt = datafusion::execution::runtime_env::RuntimeEnvBuilder::new().build_arc()?;
    let url = url::Url::parse("memory://q30/").map_err(|e| ext(e.into()))?;
    rt.register_object_store(&url, store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
    let f = |name: &str, dt, n| Field::new(name, dt, n);
    let schema = Arc::new(Schema::new(vec![
        f("SearchEngineID", DataType::Int32, true),
        f("SearchEngineID16", DataType::Int16, false),
        f("ClientIP", DataType::Int32, true),
        f("ClientIP_nn", DataType::Int32, false),
        f("WatchID", DataType::Int64, true),
        f("UserID", DataType::Int64, true),
        f("EventTime", DataType::Int64, true),
        f("IsRefresh", DataType::Int32, true),
        f("ResolutionWidth", DataType::Int32, true),
        f("SearchPhrase", DataType::Utf8, true),
    ]));
    let opts = ListingOptions::new(Arc::new(vortex_datafusion::VortexFormat::new(session)))
        .with_file_extension(".vortex");
    ctx.register_table(
        "hits",
        Arc::new(ListingTable::try_new(
            ListingTableConfig::new(ListingTableUrl::parse("memory://q30/q30/")?)
                .with_listing_options(opts)
                .with_schema(schema),
        )?),
    )?;
    Ok((ctx, non_empty_rows))
}

/// Canonical `(k0, k1, count, sum, avg_bits)` row for Q30 parity comparisons.
type Q30Row = (Option<i64>, Option<i64>, i64, Option<i64>, Option<u64>);

/// Formats sorted grouped [`Q30Row`]s from `batches` before top-k truncation.
///
/// # Panics
/// Panics if column types do not match `(Int16|Int32|Int64, Int32, Int64, Int64, Float64)`.
fn collect_q30_rows(batches: &[arrow::record_batch::RecordBatch]) -> Vec<Q30Row> {
    use arrow::array::{Array, Float64Array, Int16Array, Int32Array, Int64Array};
    let read_int = |col: &dyn Array, r: usize| -> Option<i64> {
        if col.is_null(r) {
            return None;
        }
        let a = col.as_any();
        a.downcast_ref::<Int64Array>()
            .map(|x| x.value(r))
            .or_else(|| {
                a.downcast_ref::<Int32Array>()
                    .map(|x| i64::from(x.value(r)))
            })
            .or_else(|| {
                a.downcast_ref::<Int16Array>()
                    .map(|x| i64::from(x.value(r)))
            })
    };
    let mut rows = Vec::new();
    for b in batches {
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count");
        let s = b
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let a = b
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg");
        for r in 0..b.num_rows() {
            rows.push((
                read_int(b.column(0).as_ref(), r),
                read_int(b.column(1).as_ref(), r),
                c.value(r),
                (!s.is_null(r)).then(|| s.value(r)),
                (!a.is_null(r)).then(|| a.value(r).to_bits()),
            ));
        }
    }
    rows.sort_unstable();
    rows
}

/// Collects sorted exact `(key_strs, count)` rows for pre-limit Q16/Q18 parity.
///
/// # Panics
/// Panics if formatting a key cell fails or the trailing column is not `Int64Array`.
fn collect_exact_key_counts(
    batches: &[arrow::record_batch::RecordBatch],
) -> Vec<(Vec<Option<String>>, i64)> {
    use arrow::util::display::array_value_to_string;
    let mut rows = Vec::new();
    for b in batches {
        let nk = b.num_columns() - 1;
        let cnt = b
            .column(nk)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("cnt");
        for r in 0..b.num_rows() {
            let keys = (0..nk)
                .map(|i| {
                    let c = b.column(i);
                    (!c.is_null(r)).then(|| array_value_to_string(c, r).expect("fmt"))
                })
                .collect();
            rows.push((keys, cnt.value(r)));
        }
    }
    rows.sort_unstable();
    rows
}

/// Executes `sql` through both fused `VortexAggregateExec` and DataFusion
/// reference execution, asserting fusion occurred and returning `(got, want)`.
///
/// # Errors
/// Returns planning or execution errors.
///
/// # Panics
/// Panics if the fused plan does not contain `VortexAggregateExec`.
async fn run_fused_and_ref(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
) -> DataFusionResult<(
    Vec<arrow::record_batch::RecordBatch>,
    Vec<arrow::record_batch::RecordBatch>,
)> {
    use datafusion::physical_plan::{collect, displayable};
    let fused = crate::fused::fuse_vortex_plans(ctx.sql(sql).await?.create_physical_plan().await?);
    assert!(
        displayable(fused.as_ref())
            .indent(true)
            .to_string()
            .contains("VortexAggregateExec"),
        "{sql}"
    );
    let got = collect(fused, ctx.task_ctx()).await?;
    let ref_plan = ctx.sql(sql).await?.create_physical_plan().await?;
    Ok((got, collect(ref_plan, ctx.task_ctx()).await?))
}

/// Real `40_000`-row encoded-Vortex verification of Q30 (`KW=2, RW=7`), narrow
/// Q30 (`KW=1, RW=6`), Q31/Q32 (`KW=2, RW=7`), Q16, and Q18 (with minute
/// grouping) before top-k truncation: confirms owner-fold kernel activation,
/// exact admitted/rejected tile counts, and zero `fold_op_range` calls.
///
/// # Errors
/// Returns fixture, planning, or execution errors.
///
/// # Panics
/// Panics if owner-fold kernels do not activate, `fold_op_range` runs on an
/// admitted tile, or any pre-limit grouped result diverges from DataFusion.
#[tokio::test]
async fn grouped_owner_q16_q18_q30_100m() -> DataFusionResult<()> {
    use crate::aggregate_exec::tile_ingest::csa::{csa_counters_for_test, reset_csa_counters_for_test};
    use crate::engine::probe::{HitLayout, fused_kernel_blocks};
    let (ctx, non_empty) = q30_vortex_ctx().await?;
    let csa_queries = [
        (
            r#"SELECT "SearchEngineID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchEngineID", "ClientIP""#,
            2,
            non_empty,
        ),
        (
            r#"SELECT "SearchEngineID16", "ClientIP_nn", COUNT(*) AS c, SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchEngineID16", "ClientIP_nn""#,
            1,
            non_empty,
        ),
        (
            r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits WHERE "SearchPhrase" <> '' GROUP BY "WatchID", "ClientIP""#,
            2,
            non_empty,
        ),
        (
            r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits GROUP BY "WatchID", "ClientIP""#,
            2,
            40_000,
        ),
    ];
    for (sql, kw, want_rows) in csa_queries {
        let before = fused_kernel_blocks(HitLayout::CountSumAvg, kw, kw + 5);
        reset_csa_counters_for_test();
        let (got_b, want_b) = run_fused_and_ref(&ctx, sql).await?;
        let (cnt, got) = (csa_counters_for_test(), collect_q30_rows(&got_b));
        assert_eq!(got, collect_q30_rows(&want_b), "{sql}");
        assert!(
            cnt.admitted_tiles > 0 && cnt.admitted_rows == want_rows,
            "{cnt:?}"
        );
        assert_eq!(
            (cnt.rejected_tiles, cnt.fold_op_range_calls),
            (0, 0),
            "{cnt:?}"
        );
        assert!(
            fused_kernel_blocks(HitLayout::CountSumAvg, kw, kw + 5) > before,
            "{sql}"
        );
        assert_eq!(
            got.iter().map(|r| r.2).sum::<i64>(),
            i64::try_from(want_rows).expect("i64")
        );
    }
    for (sql, kw, rw) in [
        (
            r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase""#,
            4,
            6,
        ),
        (
            r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", m, "SearchPhrase""#,
            4,
            6,
        ),
    ] {
        let before = fused_kernel_blocks(HitLayout::CountRep, kw, rw);
        let (got, want) = run_fused_and_ref(&ctx, sql).await?;
        assert_eq!(
            collect_exact_key_counts(&got),
            collect_exact_key_counts(&want),
            "{sql}"
        );
        assert!(
            fused_kernel_blocks(HitLayout::CountRep, kw, rw) > before,
            "{sql}"
        );
    }
    Ok(())
}

/// Builds a `CountSumAvg` test plan (`KW=1, RW=6` or `KW=2, RW=7`).
///
/// # Panics
/// Panics if the descriptor is rejected or does not classify as `HitLayout::CountSumAvg`.
fn build_csa_plan(
    cols: &[(usize, DataType, bool)],
    total_bits: u16,
) -> (EngineAggPlan, Vec<AggKind>) {
    use crate::engine::probe::HitLayout;
    use crate::storage::dictionary::key::FingerprintKeys;
    use crate::aggregate_exec::key_layout::FixedKeySchema;
    let schema = FixedKeySchema::try_new(cols, total_bits, false).expect("schema");
    let (layout, kw) = if total_bits <= 64 {
        (KeyLayout::FixedU64(schema), 1)
    } else {
        (KeyLayout::FixedU128(schema), 2)
    };
    let slots = [SlotKind::Count, SlotKind::SumI64, SlotKind::AvgF64];
    let plan = EngineAggPlan {
        layout,
        fp_keys: FingerprintKeys::process(),
        fixed_words: kw,
        packed_str_null_bit: None,
        str_proj_col: None,
        str_rep_slot_idx: None,
        composite_rep_slots: Vec::new(),
        agg_slot_indices: vec![0, 1, 2],
        record: RecordDesc::try_new(kw, kw, &slots, Some(0), true).expect("desc"),
    };
    assert_eq!(HitLayout::of(&plan.record), Some(HitLayout::CountSumAvg));
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: cols.len(),
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col: cols.len() + 1,
            input_type: DataType::Int32,
            input_nullable: true,
        },
    ];
    (plan, aggs)
}

/// Binds an integer Arrow array as a `TileCol::Primitive` for `CountSumAvg` tests.
///
/// # Panics
/// Panics if the array cannot be bound as a primitive integer tile.
fn bind_int_tile_col<'a>(
    arr: &'a dyn arrow::array::Array,
    len: usize,
    anc: &'a [bool],
    buf: &'a mut Option<DenseTileBuf>,
) -> TileCol<'a> {
    TileCol::Primitive(bind_arrow_int_tile(arr, 0..len, anc, buf).expect("bind"))
}

/// Asserts exact record layout, validity bits, wrapping sum, and avg denominator
/// for the three groups produced by [`assert_csa_edge_case`].
///
/// # Panics
/// Panics if any group count, validity bit, sum, or average diverges.
fn assert_csa_records(plan: &EngineAggPlan, recs: &[Vec<u64>]) {
    use crate::engine::record_valid;
    let kw = plan.record.key_words;
    assert_eq!((recs.len(), recs[0][kw]), (3, 2));
    assert!(record_valid(&plan.record, &recs[0], 0));
    assert!(!record_valid(&plan.record, &recs[0], 1) && !record_valid(&plan.record, &recs[0], 2));
    assert_eq!(
        (recs[1][kw], recs[1][kw + 1]),
        (5, i64::MIN.cast_unsigned())
    );
    assert_eq!(
        (f64::from_bits(recs[1][kw + 2]), recs[1][kw + 3]),
        (300.0, 2)
    );
    assert_eq!(
        (
            recs[2][kw],
            recs[2][kw + 1],
            f64::from_bits(recs[2][kw + 2]),
            recs[2][kw + 3]
        ),
        (3, 12, 60.0, 3)
    );
}

/// Runs one `CountSumAvg` edge-case check (both admitted fast path and Arrow
/// fallback rejection) for `cols_spec` at `bits` (`64` or `128`).
/// Verifies word-for-word partition-by-partition and carry parity between the
/// admitted CSA producer and the all-generic fallback under declared bypass.
///
/// # Panics
/// Panics if counters, direct-slot usage, partition records, or carries diverge.
fn assert_csa_bypass_differential(
    plan: &EngineAggPlan,
    aggs: &[AggKind],
    admitted_tiles: &[(Vec<TileCol<'_>>, usize)],
    generic_tiles: &[(Vec<TileCol<'_>>, usize)],
    pool: &Arc<dyn MemoryPool>,
) {
    use crate::aggregate_exec::tile_ingest::csa::{csa_counters_for_test, reset_csa_counters_for_test};
    reset_csa_counters_for_test();
    let csa_bypass = super::t1_phase_tests::ingest_tiles_partitioned(
        (plan, aggs),
        admitted_tiles,
        (None, true),
        pool,
    );
    let csa_cnt = csa_counters_for_test();
    assert_eq!(
        (
            csa_cnt.admitted_tiles,
            csa_cnt.rejected_tiles,
            csa_cnt.fold_op_range_calls,
            csa_cnt.closed_runs,
        ),
        (2, 0, 0, 2),
        "{csa_cnt:?}"
    );
    assert_eq!(
        csa_bypass.direct_slot_bypass_calls, 2,
        "admitted CSA closed runs must emit via direct-slot bypass"
    );
    assert_eq!(csa_bypass.fixed_push_calls, 0);

    reset_csa_counters_for_test();
    let gen_bypass = super::t1_phase_tests::ingest_tiles_partitioned(
        (plan, aggs),
        generic_tiles,
        (None, true),
        pool,
    );
    let gen_cnt = csa_counters_for_test();
    assert_eq!(
        (
            gen_cnt.admitted_tiles,
            gen_cnt.rejected_tiles,
            gen_cnt.closed_runs,
        ),
        (0, 2, 0),
        "{gen_cnt:?}"
    );
    assert!(gen_cnt.fold_op_range_calls > 0, "{gen_cnt:?}");
    assert_eq!(gen_bypass.direct_slot_bypass_calls, 0);
    assert_eq!(
        csa_bypass.parts, gen_bypass.parts,
        "CSA bypass partition parity"
    );
    assert_eq!(
        csa_bypass.carries, gen_bypass.carries,
        "CSA bypass carry parity"
    );
    assert_eq!(csa_bypass.hashes, gen_bypass.hashes);
}

/// Runs one `CountSumAvg` edge-case check (admitted fast path, mixed rejection,
/// and full all-tile generic bypass differential) for `cols_spec` at `bits`.
///
/// # Panics
/// Panics if any counter, validity bit, sum, average, or group boundary diverges.
fn assert_csa_edge_case(
    cols_spec: &[(usize, DataType, bool)],
    bits: u16,
    pool: &Arc<dyn MemoryPool>,
) {
    use crate::aggregate_exec::tile_ingest::csa::{csa_counters_for_test, reset_csa_counters_for_test};
    use arrow::array::{Int32Array, Int64Array};
    const S0: [Option<i64>; 8] = [
        None,
        None,
        Some(i64::MAX),
        Some(1),
        None,
        Some(0),
        None,
        Some(5),
    ];
    const A0: [Option<i32>; 8] = [None, None, Some(100), None, Some(200), None, None, Some(10)];
    let (plan, aggs) = build_csa_plan(cols_spec, bits);
    let two_keys = cols_spec.len() == 2;
    let k0 = Int32Array::from(vec![1, 1, 2, 2, 2, 2, 2, 3]);
    let k1 = Int64Array::from(vec![10, 10, 20, 20, 20, 20, 20, 30]);
    let (s0, a0) = (Int64Array::from_iter(S0), Int32Array::from_iter(A0));
    let (k0_1, k1_1) = (Int32Array::from(vec![3, 3]), Int64Array::from(vec![30, 30]));
    let (s1, a1) = (
        Int64Array::from(vec![Some(7), None]),
        Int32Array::from(vec![Some(20), Some(30)]),
    );
    let (anc8, anc2) = ([true; 8], [true; 2]);
    let mut bufs: [Option<DenseTileBuf>; 8] = Default::default();
    let [b0, b1, b2, b3, b4, b5, b6, b7] = &mut bufs;
    let mut t0 = vec![bind_int_tile_col(&k0, 8, &anc8, b0)];
    let mut t1 = vec![bind_int_tile_col(&k0_1, 2, &anc2, b1)];
    if two_keys {
        t0.push(bind_int_tile_col(&k1, 8, &anc8, b2));
        t1.push(bind_int_tile_col(&k1_1, 2, &anc2, b3));
    }
    t0.extend([
        bind_int_tile_col(&s0, 8, &anc8, b4),
        bind_int_tile_col(&a0, 8, &anc8, b5),
    ]);
    t1.extend([
        bind_int_tile_col(&s1, 2, &anc2, b6),
        bind_int_tile_col(&a1, 2, &anc2, b7),
    ]);
    reset_csa_counters_for_test();
    let (recs, ..) = ingest_tiles_sorted(
        (&plan, &aggs),
        &[(t0.clone(), 8), (t1.clone(), 2)],
        (None, false),
        pool,
    );
    let cnt = csa_counters_for_test();
    assert_eq!(
        (cnt.admitted_tiles, cnt.admitted_rows, cnt.rejected_tiles),
        (2, 10, 0),
        "{cnt:?}"
    );
    assert_eq!(
        (cnt.fold_op_range_calls, cnt.closed_runs),
        (0, 2),
        "{cnt:?}"
    );
    assert_csa_records(&plan, &recs);
    let sum_idx = if two_keys { 2 } else { 1 };
    let mut t0_fb = t0.clone();
    let mut t1_fb = t1.clone();
    t0_fb[sum_idx] = TileCol::Arrow {
        arr: &s0,
        offset: 0,
        ancestor_valid: &anc8,
    };
    reset_csa_counters_for_test();
    let (fb, ..) = ingest_tiles_sorted(
        (&plan, &aggs),
        &[(t0_fb.clone(), 8), (t1.clone(), 2)],
        (None, false),
        pool,
    );
    let fcnt = csa_counters_for_test();
    assert!(
        fcnt.rejected_tiles == 1
            && fcnt.admitted_tiles == 1
            && fcnt.fold_op_range_calls > 0
            && fb == recs,
        "{fcnt:?}"
    );

    t1_fb[sum_idx] = TileCol::Arrow {
        arr: &s1,
        offset: 0,
        ancestor_valid: &anc2,
    };
    assert_csa_bypass_differential(
        &plan,
        &aggs,
        &[(t0, 8), (t1, 2)],
        &[(t0_fb, 8), (t1_fb, 2)],
        pool,
    );
}

/// Focused direct-tile test verifying `CountSumAvgCarry` admission/rejection
/// gating, validity-bit merging (all-NULL `SUM`, all-NULL `AVG`, mixed NULLs),
/// exact `AVG` denominator, wrapping `SumI64` overflow, and run-boundary
/// closure across tile boundaries (both `KW=1, RW=6` and `KW=2, RW=7`).
///
/// # Panics
/// Panics if any counter, validity bit, sum, average, or group boundary diverges.
#[test]
fn count_sum_avg_carry_edge_cases_and_rejection() {
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    assert_csa_edge_case(&[(0, DataType::Int32, false)], 64, &pool);
    assert_csa_edge_case(
        &[(0, DataType::Int32, false), (1, DataType::Int64, false)],
        128,
        &pool,
    );
}

/// A constant-key `CountSumAvg` window spanning two tiles (`KW=1, RW=6` and
/// `KW=2, RW=7`) closes its single open carry through `push_lifted` ->
/// `push_fixed` (`fixed_push_calls() == 1`, `closed_runs == 0`,
/// `fold_op_range_calls == 0`).
///
/// # Panics
/// Panics if fixture setup fails or any carry/push counter diverges.
#[test]
fn constant_key_count_sum_avg_window_closes_via_push_fixed() {
    use crate::aggregate_exec::tile_ingest::csa::{csa_counters_for_test, reset_csa_counters_for_test};
    use crate::engine::t1::T1BypassPolicy;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    let rows = TILE_ROWS + 16;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let k1_spec = [(0, DataType::Int32, false)];
    let k2_spec = [(0, DataType::Int32, false), (1, DataType::Int64, false)];
    for (cols, bits, kw) in [(&k1_spec[..], 64_u16, 1), (&k2_spec[..], 128, 2)] {
        let cancel = CancellationToken::new();
        let (mut w, _) = super::source_window_close_tests::test_worker(&pool, &cancel);
        let mut ctx = w.vx_session.create_execution_ctx();
        let (plan, aggs) = build_csa_plan(cols, bits);
        let rec = plan.record.clone();
        let mut sp = (*w.spec).clone();
        (sp.layout, sp.aggs) = (plan.layout.clone(), aggs);
        w.spec = Arc::new(sp);
        w.plan = Arc::new(plan);
        w.bufs.carry_rec = vec![0_u64; rec.words()];
        w.col_storages = (0..cols.len() + 2).map(|_| None).collect();
        w.dense_bufs = (0..cols.len() + 2).map(|_| None).collect();
        let mut buf = vec![0_u64; (64 << 10) / 8];
        let policy = T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        };
        let t1_plan = T1Plan {
            pinned_partition_bits: Some(3),
            policy,
            ..T1Plan::default()
        };
        let mut t1 = T1::try_open(&mut buf, &rec, t1_plan).expect("t1");
        let res = crate::resources::memory::TrackedReservation::new("win", &pool);
        let mut store =
            crate::engine::block_store::BlockStore::new(8, rec.words(), res).expect("store");
        let open_prim = |a: VortexArrayRef, c: &mut _| {
            SpanCol::Primitive(
                PreparedPrimitiveAny::try_open(a, &[], c)
                    .expect("open")
                    .expect("prim"),
            )
        };
        w.span_cols.push(open_prim(
            PrimitiveArray::from_iter(vec![7_i32; rows]).into_array(),
            &mut ctx,
        ));
        if kw == 2 {
            w.span_cols.push(open_prim(
                PrimitiveArray::from_iter(vec![42_i64; rows]).into_array(),
                &mut ctx,
            ));
        }
        w.span_cols.push(open_prim(
            PrimitiveArray::from_iter(vec![1_i64; rows]).into_array(),
            &mut ctx,
        ));
        w.span_cols.push(open_prim(
            PrimitiveArray::from_iter(vec![10_i32; rows]).into_array(),
            &mut ctx,
        ));
        reset_csa_counters_for_test();
        w.ingest_retained_span(rows, None, &mut ctx, &mut t1, &mut store)
            .expect("ingest constant-key window");
        let cnt = csa_counters_for_test();
        assert!(!w.bufs.carry_open && w.bufs.hashes == 1, "bits={bits}");
        assert_eq!(
            (cnt.admitted_tiles, cnt.admitted_rows, cnt.rejected_tiles),
            (2, rows, 0)
        );
        assert_eq!(
            (
                cnt.closed_runs,
                cnt.fold_op_range_calls,
                t1.fixed_push_calls()
            ),
            (0, 0, 1)
        );
    }
}

/// Builds one `rows_per_file`-row Vortex struct array covering Q14/Q16/Q18 and
/// `WideSeparate`, returning `(struct_array, non_empty_search_phrase_rows)`.
///
/// # Errors
///
/// Returns Vortex array construction errors.
fn mixed_count_part_struct(
    part: usize,
    rows_per_file: usize,
) -> DataFusionResult<(vortex::array::ArrayRef, usize)> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray as P, StructArray, VarBinViewArray};
    let ext = |e: Box<dyn std::error::Error + Send + Sync>| DataFusionError::External(e);
    let mut non_empty = 0_usize;
    let (mut se, mut uid_nn, mut uid_null, mut wid_nn, mut et, mut sp) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    // Emit 12 heavy-hitter groups split across both files with strictly distinct
    // total counts (66, 63, ..., 33) and disjoint key ranges from background rows
    // so exact ClickBench `ORDER BY c DESC LIMIT 10` queries have zero boundary ties.
    for k in 0..12_usize {
        let reps = if part == 0 {
            20 + 2 * (12 - k)
        } else {
            10 + (12 - k)
        };
        let se_val = i16::try_from(500 + k).expect("se");
        let uid_val = 9_000_000_i64 + i64::try_from(k).expect("k");
        let wid_val = 8_000_000_i64 + i64::try_from(k).expect("k");
        let et_val = 1_372_636_800_i64 + i64::try_from(k).expect("k") * 60;
        let code = u32::try_from(1 + (k % 3)).expect("c");
        for _ in 0..reps {
            se.push(Some(se_val));
            uid_nn.push(uid_val);
            uid_null.push(Some(uid_val));
            wid_nn.push(wid_val);
            et.push(et_val);
            sp.push(Some(code));
            non_empty += 1;
        }
    }
    let bg_rows = rows_per_file - se.len();
    for r in 0..bg_rows {
        let g = if (1_018..1_030).contains(&r) {
            77_i64
        } else {
            i64::try_from((r / 3) + part * 2_000).expect("g")
        };
        let code = if r % 7 == 0 {
            Some(0_u32)
        } else if r % 17 == 0 {
            None
        } else {
            Some(u32::try_from(1 + (g.unsigned_abs() % 4)).expect("c"))
        };
        non_empty += usize::from(matches!(code, Some(c) if c != 0));
        let bg_se = i16::try_from((g % 400) - 200).expect("se");
        se.push((r % 23 != 0).then_some(bg_se));
        let u = if r % 29 == 0 {
            i64::MIN + (g % 5)
        } else {
            1_000_000 - g * 13
        };
        uid_nn.push(u);
        uid_null.push((r % 31 != 0).then_some(u));
        wid_nn.push(g * 101 - 777);
        et.push(1_372_636_800_i64 + g * 60 + i64::try_from(r % 60).expect("sec"));
        sp.push(code);
    }
    let dict = DictArray::try_new(
        P::from_option_iter(sp).into_array(),
        VarBinViewArray::from_iter_str(["", "alpha", "beta", "gamma", "alpha"]).into_array(),
    )
    .map_err(|e| ext(e.into()))?
    .into_array();
    let st = StructArray::try_new(
        [
            "SearchEngineID",
            "UserID",
            "UserIDNullable",
            "WatchID",
            "EventTime",
            "SearchPhrase",
        ]
        .into(),
        vec![
            P::from_option_iter(se).into_array(),
            P::from_iter(uid_nn).into_array(),
            P::from_option_iter(uid_null).into_array(),
            P::from_iter(wid_nn).into_array(),
            P::from_iter(et).into_array(),
            dict,
        ],
        rows_per_file,
        vortex::array::validity::Validity::NonNullable,
    )
    .map_err(|e| ext(e.into()))?
    .into_array();
    Ok((st, non_empty))
}

/// Builds a two-file encoded Vortex table context covering all four
/// mixed-key `COUNT(*)` layouts (`NarrowPacked`, `NarrowSeparate`,
/// `WidePacked`, `WideSeparate`), returning `(ctx, total_rows, non_empty_rows)`.
///
/// # Errors
///
/// Returns Vortex encoding, object-store, or DataFusion registration errors.
async fn build_mixed_count_vortex_ctx()
-> DataFusionResult<(datafusion::prelude::SessionContext, usize, usize)> {
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let (store, session) = (
        Arc::new(object_store::memory::InMemory::new()),
        crate::vortex_scan::oracle_vortex_session(),
    );
    let ext = |e: Box<dyn std::error::Error + Send + Sync>| DataFusionError::External(e);
    let rows_per_file = 4_096_usize;
    let mut non_empty_total = 0_usize;
    for part in 0..2_usize {
        let (st, n) = mixed_count_part_struct(part, rows_per_file)?;
        non_empty_total += n;
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, st.to_array_stream())
            .await
            .map_err(|e| ext(e.into()))?;
        let path = object_store::path::Path::from(format!("mk/p{part}.vortex"));
        store.put(&path, bytes::Bytes::from(buf).into()).await?;
    }
    let rt = datafusion::execution::runtime_env::RuntimeEnvBuilder::new().build_arc()?;
    let url = url::Url::parse("memory://mk/").map_err(|e| ext(e.into()))?;
    rt.register_object_store(&url, store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
    let f = |name: &str, dt, n| Field::new(name, dt, n);
    let schema = Arc::new(Schema::new(vec![
        f("SearchEngineID", DataType::Int16, true),
        f("UserID", DataType::Int64, false),
        f("UserIDNullable", DataType::Int64, true),
        f("WatchID", DataType::Int64, false),
        f("EventTime", DataType::Int64, false),
        f("SearchPhrase", DataType::Utf8, true),
    ]));
    let opts = ListingOptions::new(Arc::new(vortex_datafusion::VortexFormat::new(session)))
        .with_file_extension(".vortex");
    ctx.register_table(
        "hits",
        Arc::new(ListingTable::try_new(
            ListingTableConfig::new(ListingTableUrl::parse("memory://mk/mk/")?)
                .with_listing_options(opts)
                .with_schema(schema),
        )?),
    )?;
    Ok((ctx, rows_per_file * 2, non_empty_total))
}

/// Real encoded-Vortex end-to-end verification of the exact ClickBench Q14,
/// Q16 (non-null `NarrowSeparate` and nullable `WidePacked`), Q18
/// (`WidePacked`), and `WideSeparate` (`Int64 + Int64 + SearchPhrase`) SQL
/// shapes: checks complete pre-top-K grouped differential parity against
/// DataFusion, original top-K statements, and positive per-layout dispatch
/// activation across all four specialized layouts.
/// Executes one mixed-key SQL statement through fused and reference paths,
/// asserting exact key/count parity and positive layout dispatch.
///
/// # Errors
///
/// Returns planning or execution errors.
async fn assert_mixed_count_sql(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
    label: &str,
    expected_layout: &str,
    min_rows: usize,
) -> DataFusionResult<()> {
    use crate::aggregate_exec::tile_ingest::dict_count::mixed_count_counters_for_test;

    let before = mixed_count_counters_for_test();
    let (got, want) = run_fused_and_ref(ctx, sql).await?;
    assert_eq!(
        collect_exact_key_counts(&got),
        collect_exact_key_counts(&want),
        "{label}"
    );
    let delta = mixed_count_counters_for_test().delta_since(before);
    let layout_tiles = match expected_layout {
        "narrow_packed" => delta.narrow_packed_tiles,
        "narrow_separate" => delta.narrow_separate_tiles,
        "wide_packed" => delta.wide_packed_tiles,
        "wide_separate" => delta.wide_separate_tiles,
        other => panic!("unknown layout {other}"),
    };
    assert!(
        layout_tiles > 0 && delta.admitted_rows >= min_rows,
        "{label}: {delta:?}"
    );
    Ok(())
}

/// Executes real encoded-Vortex `Q14` (`NarrowPacked`), `Q16` non-null
/// (`NarrowSeparate`), `Q16` nullable (`WidePacked`), `Q18` (`WidePacked`),
/// and `WideSeparate` queries end to end against DataFusion, proving positive
/// dispatch into each specialized layout.
///
/// # Errors
///
/// Returns an error if fixture setup or query execution fails.
///
/// # Panics
///
/// Panics if any specialized layout fails to activate or any query result
/// diverges from DataFusion.
#[tokio::test]
async fn mixed_count_q14_q16_q18_end_to_end_dispatch_and_parity() -> DataFusionResult<()> {
    let (ctx, total_rows, non_empty_total) = build_mixed_count_vortex_ctx().await?;

    // 1. Q14 (NarrowPacked, filtered): pre-top-K + exact ClickBench top-K SQL.
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "SearchEngineID", "SearchPhrase", COUNT(*) AS c FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchEngineID", "SearchPhrase""#,
        "Q14",
        "narrow_packed",
        non_empty_total,
    )
    .await?;
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "SearchEngineID", "SearchPhrase", COUNT(*) AS c FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchEngineID", "SearchPhrase" ORDER BY c DESC LIMIT 10"#,
        "Q14 topk",
        "narrow_packed",
        non_empty_total,
    )
    .await?;

    // 2. Q16 non-null (NarrowSeparate): pre-top-K + exact ClickBench top-K SQL.
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "UserID", "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", "SearchPhrase""#,
        "Q16",
        "narrow_separate",
        total_rows,
    )
    .await?;
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "UserID", "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", "SearchPhrase" ORDER BY COUNT(*) DESC LIMIT 10"#,
        "Q16 topk",
        "narrow_separate",
        total_rows,
    )
    .await?;

    // 3. Q16 nullable (WidePacked 1-col straddling bit 64).
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "UserIDNullable", "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserIDNullable", "SearchPhrase""#,
        "Q16 nullable",
        "wide_packed",
        total_rows,
    )
    .await?;

    // 4. Q18 (WidePacked 2-col: UserID + extract(minute) + SearchPhrase).
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", m, "SearchPhrase""#,
        "Q18",
        "wide_packed",
        total_rows,
    )
    .await?;
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", m, "SearchPhrase" ORDER BY COUNT(*) DESC LIMIT 10"#,
        "Q18 topk",
        "wide_packed",
        total_rows,
    )
    .await?;

    // 5. WideSeparate (Int64 + Int64 + SearchPhrase).
    assert_mixed_count_sql(
        &ctx,
        r#"SELECT "UserID", "WatchID", "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", "WatchID", "SearchPhrase""#,
        "WideSeparate",
        "wide_separate",
        total_rows,
    )
    .await?;
    Ok(())
}
