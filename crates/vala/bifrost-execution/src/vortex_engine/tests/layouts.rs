/// Builds three Zipfian URL batches with 32 heavy-hitter URLs repeated across
/// every file, 6,000 distinct per-file URLs (18,000 total > `INGEST_L2_MAX_ENTRIES`),
/// and periodic `NULL`s to exercise scattered mode and heavy-hitter filtering.
///
/// # Panics
///
/// Panics if constructing any Arrow [`RecordBatch`] fails.
fn layouts_build_zipf_url_batches(hot_urls: &[String]) -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let mut file_batches = Vec::with_capacity(3);
    for file_idx in 0..3usize {
        let mut col: Vec<Option<String>> = Vec::with_capacity(7_000);
        // 32 Zipfian heavy-hitter URLs repeated across every file.
        for r in 0..960usize {
            col.push(Some(hot_urls[r % hot_urls.len()].clone()));
        }
        // 6,000 distinct per-file URLs (18,000 total > INGEST_L2_MAX_ENTRIES)
        // plus nulls so scattered_mode + heavy_hitter + NULLs all exercise together.
        for i in 0..6_000usize {
            if i % 500 == 0 {
                col.push(None);
            } else {
                col.push(Some(format!(
                    "https://file-{file_idx}-host-{:03}.example.com/item/{file_idx}/{i:05}",
                    i % 128
                )));
            }
        }
        file_batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(col)) as ArrayRef],
            )
            .expect("batch"),
        );
    }
    file_batches
}

/// Verifies the 4,096-slot direct-mapped L2 heavy-hitter filter on
/// `WorkerKeyState<HashedGermanStr>`:
/// Verifies high-cardinality `HashedGermanStr` count-only scatter:
/// 1. Transitions cleanly from L2 pre-aggregation into direct partitioned scatter
///    after L2 overflow and preserves exact counts across `redecode_compressed`.
/// 2. Matches DataFusion SQL results exactly in both `Final` and `Partial`
///    modes on multi-file Zipfian `GROUP BY url` `COUNT(*)` workloads that
///    overflow L2 and mix multiple `OnPair` dictionaries.
#[tokio::test]
async fn hashed_german_str_scatter_redecode_and_sql_parity() {
    let hot_urls =
        mixed_dictionary_counts(crate::hash_partition::PartitionPlan::default_plan());
    // --- Part 2: End-to-end Final + Partial SQL parity across 3 Vortex files ---
    let file_batches = layouts_build_zipf_url_batches(&hot_urls);

    // Use target_partitions = 1 so the single worker deterministically ingests
    // all 18,000+ distinct URLs (> INGEST_L2_MAX_ENTRIES = 16,384) and exercises
    // scattered mode in both Final and Partial modes.
    let ctx = setup_vortex_table(&file_batches, 1, None).await;
    let sql = "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 50";
    // Final mode parity
    assert_sql_parity(&ctx, sql, "layout=GermanStr").await;
    // Partial mode parity (simulating follower VortexAggregateExec(Partial) -> Final)
    assert_partial_sql_parity(&ctx, sql).await;
}

/// Helper verifying that `sql` fuses its follower `AggregateExec(Partial)` into
/// `VortexAggregateExec(Partial)` and matches DataFusion's baseline output.
///
/// # Panics
///
/// Panics if planning, partial fusion, execution, or result parity fails.
async fn assert_partial_sql_parity(ctx: &SessionContext, sql: &str) {
    let df_base = ctx.sql(sql).await.expect("sql base");
    let base_plan = df_base.create_physical_plan().await.expect("plan base");
    let base_batches = collect(base_plan, ctx.task_ctx())
        .await
        .expect("collect base");

    let df_part = ctx.sql(sql).await.expect("sql part");
    let part_plan = df_part.create_physical_plan().await.expect("plan part");
    let mut saw_partial = false;
    let rewritten = part_plan
        .transform_up(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                let fused = fuse_vortex_plans(Arc::clone(&node));
                if fused.downcast_ref::<VortexAggregateExec>().is_some()
                    || fused.name() == "FusedDictGroupExec"
                {
                    saw_partial = true;
                    return Ok(Transformed::yes(fused));
                }
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    assert!(
        saw_partial,
        "expected Partial VortexAggregateExec fusion for `{sql}`"
    );
    let part_batches = collect(rewritten, ctx.task_ctx())
        .await
        .expect("collect part");
    assert_eq!(
        batches_to_sorted_lines(&base_batches),
        batches_to_sorted_lines(&part_batches),
        "Partial mode parity mismatch for `{sql}`"
    );
}

/// Verifies direct register sign-extension and bit-extraction for every
/// [`super::agg_state::InlineValKind`].
///
/// # Panics
///
/// Panics if any extracted integer or floating-point value mismatches.
fn layouts_assert_inline_val_kind_extraction() {
    use super::agg_state::InlineValKind;

    let w_i8 = u128::from((-42i8).cast_unsigned()) << 96;
    assert_eq!(InlineValKind::I8.extract_i64(w_i8, 96), -42);
    assert!((InlineValKind::I8.extract_f64(w_i8, 96) - (-42.0)).abs() < 1e-9);
    let w_i8_min = u128::from(i8::MIN.cast_unsigned()) << 120;
    assert_eq!(
        InlineValKind::I8.extract_i64(w_i8_min, 120),
        i64::from(i8::MIN)
    );

    let w_i16 = u128::from((-12345i16).cast_unsigned()) << 96;
    assert_eq!(InlineValKind::I16.extract_i64(w_i16, 96), -12345);
    assert!((InlineValKind::I16.extract_f64(w_i16, 96) - (-12345.0)).abs() < 1e-9);
    let w_i16_min = u128::from(i16::MIN.cast_unsigned()) << 112;
    assert_eq!(
        InlineValKind::I16.extract_i64(w_i16_min, 112),
        i64::from(i16::MIN)
    );

    let w_i32 = u128::from((-987_654_321i32).cast_unsigned()) << 96;
    assert_eq!(InlineValKind::I32.extract_i64(w_i32, 96), -987_654_321);
    assert!((InlineValKind::I32.extract_f64(w_i32, 96) - (-987_654_321.0)).abs() < 1e-6);

    let w_i64 = u128::from((-123_456_789_012i64).cast_unsigned()) << 64;
    assert_eq!(InlineValKind::I64.extract_i64(w_i64, 64), -123_456_789_012);

    let w_u16 = u128::from(60_000u16) << 96;
    assert_eq!(InlineValKind::U16.extract_i64(w_u16, 96), 60_000);
    assert_eq!(InlineValKind::U16.extract_u64(w_u16, 96), 60_000);

    let w_u32 = u128::from(3_500_000_000u32) << 96;
    assert_eq!(InlineValKind::U32.extract_i64(w_u32, 96), 3_500_000_000);
    assert_eq!(InlineValKind::U32.extract_u64(w_u32, 96), 3_500_000_000);

    let w_f32 = u128::from((-123.5f32).to_bits()) << 96;
    assert!((InlineValKind::F32.extract_f64(w_f32, 96) - (-123.5)).abs() < 1e-6);

    let w_f64 = u128::from((-456.75f64).to_bits()) << 64;
    assert!((InlineValKind::F64.extract_f64(w_f64, 64) - (-456.75)).abs() < 1e-12);
}

/// Verifies structural [`ScatterSpec::build_with_inline`] admission rules:
/// 128-bit exact fit activates inline packing, while nullable inputs or widths
/// exceeding 128 bits decline it.
///
/// # Panics
///
/// Panics if any structural [`ScatterSpec`] or [`KeyLayout`] assertion fails.
fn layouts_assert_inline_scatter_spec_rules() {
    // (Int64, Int32) = 96 bits + i16 (16 bits) + i16 (16 bits) = 128 bits -> inline active.
    let q32_keys: Vec<(usize, arrow::datatypes::FieldRef)> = vec![
        (0, Arc::new(Field::new("watch_id", DataType::Int64, false))),
        (1, Arc::new(Field::new("client_ip", DataType::Int32, false))),
    ];
    let q32_aggs = vec![
        AggKind::Sum {
            proj_col: 2,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 3,
            input_type: DataType::Int16,
            input_nullable: false,
        },
        AggKind::CountStar,
    ];
    let mut layout = KeyLayout::choose(&q32_keys);
    let spec = ScatterSpec::build_with_inline(&q32_aggs, &[], &q32_keys, &mut layout);
    assert!(matches!(layout, KeyLayout::FixedU128(_)));
    assert!(spec.cols.is_empty());
    let inline = spec.inline_payload.as_ref().expect("inline active for Q32");
    assert_eq!(inline.key_mask, (1u128 << 96) - 1);
    assert_eq!(inline.cols.len(), 2);
    assert_eq!(inline.cols[0].fixed_col.bit_offset, 96);
    assert_eq!(inline.cols[1].fixed_col.bit_offset, 112);

    // Nullable aggregate input must NOT activate inline packing.
    let nullable_aggs = vec![AggKind::Sum {
        proj_col: 2,
        input_type: DataType::Int16,
        output_type: DataType::Int64,
        input_nullable: true,
    }];
    let mut layout_null = KeyLayout::choose(&q32_keys);
    let spec_null =
        ScatterSpec::build_with_inline(&nullable_aggs, &[], &q32_keys, &mut layout_null);
    assert!(spec_null.inline_payload.is_none());
    assert_eq!(spec_null.cols.len(), 1);

    // Exceeding 128 bits (96 + 64 = 160) must NOT activate inline packing.
    let wide_aggs = vec![AggKind::Sum {
        proj_col: 2,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let mut layout_wide = KeyLayout::choose(&q32_keys);
    let spec_wide = ScatterSpec::build_with_inline(&wide_aggs, &[], &q32_keys, &mut layout_wide);
    assert!(spec_wide.inline_payload.is_none());
}

/// Builds a 22,000-row batch with 19,000 distinct `(watch_id, client_ip)` keys
/// (`> INGEST_L2_MAX_ENTRIES`) and non-null columns spanning every inlineable
/// integer and floating-point width.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_inline_all_types_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("watch_id", DataType::Int64, false),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("v_i8", DataType::Int8, false),
        Field::new("v_i16_a", DataType::Int16, false),
        Field::new("v_i16_b", DataType::Int16, false),
        Field::new("v_i32", DataType::Int32, false),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_u16", DataType::UInt16, false),
        Field::new("v_u32", DataType::UInt32, false),
        Field::new("v_f32", DataType::Float32, false),
        Field::new("v_f64", DataType::Float64, false),
    ]));
    let n = 22_000usize;
    let mut watch_id = Vec::with_capacity(n);
    let mut client_ip = Vec::with_capacity(n);
    let mut v_i8 = Vec::with_capacity(n);
    let mut v_i16_a = Vec::with_capacity(n);
    let mut v_i16_b = Vec::with_capacity(n);
    let mut v_i32 = Vec::with_capacity(n);
    let mut v_i64 = Vec::with_capacity(n);
    let mut v_u16 = Vec::with_capacity(n);
    let mut v_u32 = Vec::with_capacity(n);
    let mut v_f32 = Vec::with_capacity(n);
    let mut v_f64 = Vec::with_capacity(n);
    for i in 0..n {
        // 19,000 distinct keys (> INGEST_L2_MAX_ENTRIES = 16,384) with repeats.
        let g = i % 19_000;
        let gi = i64::try_from(g).expect("fits");
        watch_id.push(gi * 1000 - 500_000);
        client_ip.push(i32::try_from((g % 701).cast_signed() - 350).expect("fits"));
        v_i8.push(i8::try_from((i % 200).cast_signed() - 100).expect("fits"));
        v_i16_a.push(i16::try_from((i % 5000).cast_signed() - 2500).expect("fits"));
        v_i16_b.push(i16::try_from((i % 4096).cast_signed() - 2048).expect("fits"));
        v_i32.push(i32::try_from((i % 100_000).cast_signed() - 50_000).expect("fits"));
        v_i64.push(i64::try_from(i).expect("fits") * 17 - 100_000);
        v_u16.push(u16::try_from(i % 60_000).expect("fits"));
        v_u32.push(u32::try_from(i * 1000 + 7).expect("fits"));
        v_f32.push(f32::from(i16::try_from((i % 251).cast_signed() - 125).expect("fits")) * 0.5);
        v_f64.push(f64::from(i16::try_from((i % 503).cast_signed() - 251).expect("fits")) * 0.25);
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(arrow::array::Int8Array::from(v_i8)),
            Arc::new(arrow::array::Int16Array::from(v_i16_a)),
            Arc::new(arrow::array::Int16Array::from(v_i16_b)),
            Arc::new(Int32Array::from(v_i32)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(arrow::array::UInt16Array::from(v_u16)),
            Arc::new(arrow::array::UInt32Array::from(v_u32)),
            Arc::new(arrow::array::Float32Array::from(v_f32)),
            Arc::new(arrow::array::Float64Array::from(v_f64)),
        ],
    )
    .expect("batch")
}

/// Verifies inline-in-`u128`-key payload packing and sign-extending extraction
/// across `i8`, `i16`, `i32`, `i64`, `u16`, `u32`, `f32`, and `f64` (including
/// negative values) in both `Final` and `Partial` modes on high-cardinality
/// (`> INGEST_L2_MAX_ENTRIES`) data so scatter and merge paths both execute.
#[tokio::test]
async fn inline_in_key_packing_all_types_final_and_partial_parity() {
    layouts_assert_inline_val_kind_extraction();
    layouts_assert_inline_scatter_spec_rules();

    let batch = layouts_build_inline_all_types_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Q32-shaped: (i64, i32) + SUM(i16), AVG(i16), COUNT(*) = 128 bits exact.
    let q32_sql = "SELECT watch_id, client_ip, SUM(v_i16_a) AS s, AVG(v_i16_b) AS a, COUNT(*) AS c \
                   FROM t GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC, client_ip ASC LIMIT 40";
    assert_sql_parity(&ctx, q32_sql, "layout=FixedU128").await;
    assert_partial_sql_parity(&ctx, q32_sql).await;

    // FixedU64 promoted to FixedU128 with negative i8 + u16 + i32 + f32/f64 payloads.
    let mixed_sqls = [
        "SELECT watch_id, SUM(v_i8) AS s8, MIN(v_i8) AS mn8, MAX(v_i8) AS mx8, AVG(v_u16) AS au16, SUM(v_i32) AS s32, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_i64) AS s64, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY s64 DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_u32) AS su32, AVG(v_f32) AS af32, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_f64) AS sf64, AVG(v_f64) AS af64, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
    ];
    for sql in mixed_sqls {
        assert_sql_parity(&ctx, sql, "layout=FixedU128").await;
        assert_partial_sql_parity(&ctx, sql).await;
    }
}

/// Verifies structural [`super::agg_state::AccWordLayout`] deduplication of
/// non-null `AVG` and `COUNT(*)` count words, and confirms nullable `AVG`
/// retains its own count word.
///
/// # Panics
///
/// Panics if any stride, offset, or shared-count-offset assertion fails.
fn layouts_assert_shared_avg_word_layouts() {
    use super::agg_state::AccWordLayout;

    let q32_wl = AccWordLayout::new(&[
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int16,
            input_nullable: false,
        },
        AggKind::CountStar,
    ]);
    assert_eq!(
        q32_wl.stride, 4,
        "SUM(2) + shared-AVG(1) + COUNT*(1) = 4 words (32 B)"
    );
    assert_eq!(q32_wl.offsets, vec![0, 2, 3]);
    assert_eq!(q32_wl.shared_count_offsets, vec![None, Some(3), None]);

    let count_then_avg = AccWordLayout::new(&[
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
    ]);
    assert_eq!(count_then_avg.stride, 2);
    assert_eq!(count_then_avg.shared_count_offsets, vec![None, Some(0)]);

    let two_nn_avgs = AccWordLayout::new(&[
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int16,
            input_nullable: false,
        },
    ]);
    assert_eq!(
        two_nn_avgs.stride, 3,
        "first AVG owns (sum,count)=2, second shares count=1"
    );
    assert_eq!(two_nn_avgs.shared_count_offsets, vec![None, Some(1)]);

    let nullable_avg = AccWordLayout::new(&[
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: true,
        },
    ]);
    assert_eq!(
        nullable_avg.stride, 3,
        "nullable AVG must keep its own count word"
    );
    assert_eq!(nullable_avg.shared_count_offsets, vec![None, None]);
}

/// Builds a 20,000-row batch with non-null `Int16` columns and a nullable
/// `Int32` column for shared `AVG` count-word parity tests.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_shared_avg_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("nn_a", DataType::Int16, false),
        Field::new("nn_b", DataType::Int16, false),
        Field::new("opt_c", DataType::Int32, true),
    ]));
    let n = 20_000usize;
    let mut k = Vec::with_capacity(n);
    let mut nn_a = Vec::with_capacity(n);
    let mut nn_b = Vec::with_capacity(n);
    let mut opt_c = Vec::with_capacity(n);
    for i in 0..n {
        k.push(i64::try_from(i % 17_500).expect("fits"));
        nn_a.push(i16::try_from((i % 200).cast_signed() - 100).expect("fits"));
        nn_b.push(i16::try_from((i % 300).cast_signed() - 150).expect("fits"));
        opt_c.push(
            (i % 3 != 0).then(|| i32::try_from((i % 500).cast_signed() - 250).expect("fits")),
        );
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(nn_a)),
            Arc::new(arrow::array::Int16Array::from(nn_b)),
            Arc::new(Int32Array::from(opt_c)),
        ],
    )
    .expect("batch")
}

/// Verifies deduplicated non-null `COUNT(*)` / `AVG` count words in
/// [`AccWordLayout`] and end-to-end `Final` + `Partial` parity, including
/// proving that nullable `AVG` never shares the `COUNT(*)` word.
#[tokio::test]
async fn shared_non_null_avg_count_word_final_and_partial_parity() {
    layouts_assert_shared_avg_word_layouts();

    let batch = layouts_build_shared_avg_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    let sqls = [
        (
            "SELECT k, SUM(nn_a) AS s, AVG(nn_b) AS a, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
            "layout=FixedU128",
        ),
        (
            "SELECT k, AVG(nn_a) AS a1, AVG(nn_b) AS a2 FROM t GROUP BY k ORDER BY a1 DESC, k ASC LIMIT 30",
            "layout=FixedU128",
        ),
        (
            "SELECT k, COUNT(*) AS c, AVG(opt_c) AS a_opt FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
            "layout=FixedU64",
        ),
    ];
    for (sql, layout_str) in sqls {
        assert_sql_parity(&ctx, sql, layout_str).await;
        assert_partial_sql_parity(&ctx, sql).await;
    }
}

/// Reference aggregate map `(sum_a, sum_b, count)` keyed by `(k0, k1)` for
/// source-run fold merge tests.
type LayoutsSourceFoldExpected = std::collections::HashMap<(i64, i32), (i64, f64, i64)>;

/// Builds the Q32-shaped inline-payload `u128` aggregates, [`ScatterSpec`],
/// [`super::key_layout::FixedKeySchema`], and output [`SchemaRef`] for
/// source-run fold merge tests.
///
/// # Panics
///
/// Panics if inline-payload `FixedU128` layout is not selected.
fn layouts_source_fold_q32_setup() -> (
    Vec<AggKind>,
    ScatterSpec,
    super::key_layout::FixedKeySchema,
    SchemaRef,
) {
    let key_cols: Vec<(usize, arrow::datatypes::FieldRef)> = vec![
        (0, Arc::new(Field::new("k0", DataType::Int64, false))),
        (1, Arc::new(Field::new("k1", DataType::Int32, false))),
    ];
    let aggs = vec![
        AggKind::Sum {
            proj_col: 2,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 3,
            input_type: DataType::Int16,
            input_nullable: false,
        },
        AggKind::CountStar,
    ];
    let mut layout = KeyLayout::choose(&key_cols);
    let scatter_spec = ScatterSpec::build_with_inline(&aggs, &[], &key_cols, &mut layout);
    assert!(scatter_spec.cols.is_empty());
    assert!(scatter_spec.inline_payload.is_some());
    let KeyLayout::FixedU128(fixed_schema) = layout else {
        panic!("expected FixedU128");
    };
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k0", DataType::Int64, false),
        Field::new("k1", DataType::Int32, false),
        Field::new("sum_a", DataType::Int64, true),
        Field::new("avg_b", DataType::Float64, true),
        Field::new("cnt", DataType::Int64, false),
    ]));
    (aggs, scatter_spec, fixed_schema, output_schema)
}

/// Builds a mixed flushed + inline-scattered `u128` [`super::partitions::PartitionInput`]
/// alongside its exact reference aggregates.
///
/// # Panics
///
/// Panics if integer conversions fail.
fn layouts_build_source_fold_input(
    scatter_spec: &ScatterSpec,
) -> (
    super::partitions::PartitionInput<u128>,
    LayoutsSourceFoldExpected,
) {
    use super::partitions::{FlushedPart, PartitionInput, PartitionScatter};

    let mut expected: LayoutsSourceFoldExpected = std::collections::HashMap::new();
    let mut flushed = FlushedPart::<u128> {
        keys: Vec::new(),
        accs: Vec::new(),
        depot: None,
    };
    for g in 0i64..200 {
        let k0 = g * 10;
        let k1 = i32::try_from(g % 37).expect("fits");
        let key_u128 = u128::from(k0.cast_unsigned()) | (u128::from(k1.cast_unsigned()) << 64);
        flushed.keys.push(key_u128);
        flushed.accs.push(AccSlot {
            lo: 5i64.cast_unsigned(),
            hi: 1,
        });
        flushed.accs.push(AccSlot {
            lo: (-2.0f64).to_bits(),
            hi: 1,
        });
        flushed.accs.push(AccSlot { lo: 1, hi: 0 });
        let e = expected.entry((k0, k1)).or_insert((0, 0.0, 0));
        e.0 += 5;
        e.1 += -2.0;
        e.2 += 1;
    }
    let mut scattered = PartitionScatter::<u128>::new(scatter_spec);
    for i in 0usize..2_000 {
        let g = i64::try_from(i % 500).expect("fits");
        let k0 = g * 10;
        let k1 = i32::try_from(g % 37).expect("fits");
        let a = i16::try_from((i % 100).cast_signed() - 50).expect("fits");
        let b = i16::try_from((i % 80).cast_signed() - 40).expect("fits");
        let packed = u128::from(k0.cast_unsigned())
            | (u128::from(k1.cast_unsigned()) << 64)
            | (u128::from(a.cast_unsigned()) << 96)
            | (u128::from(b.cast_unsigned()) << 112);
        scattered.keys.push(packed);
        let e = expected.entry((k0, k1)).or_insert((0, 0.0, 0));
        e.0 += i64::from(a);
        e.1 += f64::from(b);
        e.2 += 1;
    }
    (
        PartitionInput {
            flushed: vec![flushed],
            scattered: vec![scattered],
            ..Default::default()
        },
        expected,
    )
}

/// Executes bounded source-run fold merge with `max_groups = 64` using
/// `fixed_schema` sort and decode callbacks.
fn layouts_run_source_fold_merge(
    input: super::partitions::PartitionInput<u128>,
    ctx: &super::merge::MergeContext<'_>,
    tracked: &mut super::memory::TrackedReservation,
    fixed_schema: &super::key_layout::FixedKeySchema,
) -> datafusion::error::Result<Vec<RecordBatch>> {
    use super::merge::execute_merge_partition_with_max_groups;
    use super::top_k::BorrowedSortVal;

    execute_merge_partition_with_max_groups(
        input,
        ctx,
        tracked,
        64,
        &|k_opt, ci| match k_opt {
            Some(k) => fixed_schema.borrowed_sort_val(k, ci),
            None => BorrowedSortVal::I64(None),
        },
        &|ks| Ok(fixed_schema.decode_keys_opt(ks)),
    )
}

/// Verifies merged source-run fold output batches match `expected` exactly for
/// every `(k0, k1)` group.
///
/// # Panics
///
/// Panics if column types or any group's sum, average, or count mismatch.
fn layouts_assert_source_fold_batches(
    batches: &[RecordBatch],
    expected: &LayoutsSourceFoldExpected,
) {
    let mut actual: LayoutsSourceFoldExpected = std::collections::HashMap::new();
    for b in batches {
        let k0s = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k0");
        let k1s = b
            .column(1)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("k1");
        let sums = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let avgs = b
            .column(3)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("avg");
        let cnts = b
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        for r in 0..b.num_rows() {
            actual.insert(
                (k0s.value(r), k1s.value(r)),
                (sums.value(r), avgs.value(r), cnts.value(r)),
            );
        }
    }
    assert_eq!(actual.len(), expected.len());
    for (k, (exp_s, exp_sum_b, exp_c)) in expected {
        let (act_s, act_avg_b, act_c) = actual[k];
        assert_eq!(act_s, *exp_s);
        assert_eq!(act_c, *exp_c);
        let exp_avg = *exp_sum_b / (*exp_c as f64);
        assert!((act_avg_b - exp_avg).abs() < 1e-9);
    }
}

/// Verifies the bounded source-run fold merge engine on inline-payload `u128`
/// partitions with forced 8-way subdivision for both exact parity and memory
/// accounting (`pool.reserved() == 0` on normal drop and on OOM).
#[test]
fn source_fold_inline_payload_parity_and_memory_accounting() {
    use super::agg_state::AggregateOutputMode;
    use super::memory::{IngestReservationPool, TrackedReservation};
    use super::merge::MergeContext;

    let (aggs, scatter_spec, fixed_schema, output_schema) = layouts_source_fold_q32_setup();

    // 1. Parity with forced 8-way subdivision (`max_groups = 64` for 500 keys)
    //    and zero reservation leak on normal drop.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 2,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &output_schema,
        ingest_res: &ingest_res,
    };
    let (inp, expected) = layouts_build_source_fold_input(&scatter_spec);
    let mut tracked = TrackedReservation::new("test_source_fold".to_owned(), &pool);
    let batches = layouts_run_source_fold_merge(inp, &ctx, &mut tracked, &fixed_schema)
        .expect("source-run fold merge succeeds");
    drop(tracked);
    assert_eq!(
        pool.reserved(),
        0,
        "pool reservation must return to 0 after source-run fold merge"
    );
    layouts_assert_source_fold_batches(&batches, &expected);

    // 2. OOM on tiny pool must return Err(ResourcesExhausted) and leave pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let (inp_oom, _) = layouts_build_source_fold_input(&scatter_spec);
    let mut tracked_oom = TrackedReservation::new("test_source_fold_oom".to_owned(), &tiny_pool);
    let err = layouts_run_source_fold_merge(inp_oom, &ctx, &mut tracked_oom, &fixed_schema)
        .expect_err("tiny pool must OOM on source-run fold merge");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tracked_oom);
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "pool reservation must return to 0 after source-run fold OOM"
    );
}

/// Sums per-key run lengths across all RLE-encoded scattered partition blocks.
///
/// # Panics
///
/// Panics if any block's `keys.len()` and `run_lens.len()` differ.
fn layouts_collect_rle_scatter_counts(
    scattered: &[Vec<super::partitions::PartitionScatter<u128>>],
) -> std::collections::HashMap<u128, u64> {
    let mut actual_counts: std::collections::HashMap<u128, u64> = std::collections::HashMap::new();
    for blocks in scattered {
        for sp in blocks {
            assert_eq!(sp.keys.len(), sp.run_lens.len());
            for (&k, &rl) in sp.keys.iter().zip(sp.run_lens.iter()) {
                *actual_counts.entry(k).or_insert(0) += u64::from(rl);
            }
        }
    }
    actual_counts
}

/// Verifies non-RLE [`super::ingest::IngestSwwcStage`] flushes every row across
/// tricky partial-burst totals without allocating `run_lens`.
///
/// # Panics
///
/// Panics if any row is lost, duplicated, or allocates `run_lens`.
fn layouts_assert_non_rle_swwc_flush(
    aggs: &[AggKind],
    spec: &ScatterSpec,
    plan: crate::hash_partition::PartitionPlan,
) {
    use super::german_str::mix_u128;
    use super::ingest::{IngestSwwcStage, WorkerKeyState};

    for total in [1usize, 2, 3, 5, 13, 127, 257] {
        let mut state = WorkerKeyState::<u128>::new_with_plan(aggs, spec, None, plan)
            .expect("test directories fit");
        let mut stage = IngestSwwcStage::<u128>::new(plan);
        let mut expected_keys = Vec::with_capacity(total);
        for i in 0..total {
            let k = u128::try_from(i + 1).expect("fits") * 0x1_0001_0001;
            let h = mix_u128(k);
            stage.push(k, h, &mut state);
            expected_keys.push(k);
        }
        stage.flush(&mut state);
        let finished = state.finish(0, aggs).expect("finish");
        let mut collected = Vec::new();
        for blocks in &finished.scattered {
            for sp in blocks {
                assert!(
                    sp.run_lens.is_empty(),
                    "non-RLE SWWC must not allocate run_lens"
                );
                collected.extend_from_slice(&sp.keys);
            }
        }
        collected.sort_unstable();
        expected_keys.sort_unstable();
        assert_eq!(
            collected, expected_keys,
            "IngestSwwcStage lost or corrupted rows for total={total}"
        );
    }
}

/// Verifies [`super::ingest::IngestRleSwwcStage`] collapses consecutive
/// duplicates and flushes partial bursts accurately, returning the reference
/// per-key counts for downstream stage checks.
///
/// # Panics
///
/// Panics if flushed counts disagree with reference counts.
fn layouts_assert_rle_swwc_flush(
    aggs: &[AggKind],
    spec: &ScatterSpec,
    plan: crate::hash_partition::PartitionPlan,
) -> std::collections::HashMap<u128, u64> {
    use super::german_str::mix_u128;
    use super::ingest::{IngestRleSwwcStage, WorkerKeyState};

    let store = StrStore::new(&[], &[]);
    let mut state = WorkerKeyState::<u128>::new_with_plan(aggs, spec, None, plan)
        .expect("test directories fit");
    let mut rle_stage = IngestRleSwwcStage::<u128>::new(plan);
    let mut expected_counts: std::collections::HashMap<u128, u64> =
        std::collections::HashMap::new();
    for i in 0u128..193 {
        // Emit runs of length 1, 2, 3, 5 across distinct keys to exercise both
        // L1 RLE collapsing and partial-burst flushes.
        let run = (i % 5) + 1;
        let k = (i % 73) + 1000;
        let h = mix_u128(k);
        for _ in 0..run {
            rle_stage.push(k, h, &store, &mut state);
        }
        *expected_counts.entry(k).or_insert(0) += u64::try_from(run).expect("fits");
    }
    rle_stage.flush(&mut state);
    let finished = state.finish(0, aggs).expect("finish");
    let actual_counts = layouts_collect_rle_scatter_counts(&finished.scattered);
    assert_eq!(
        actual_counts, expected_counts,
        "IngestRleSwwcStage counts must match exactly including partial bursts"
    );
    expected_counts
}

/// Verifies pre-collapsed [`super::ingest::IngestSwwcRunStage`] preserves every
/// run and partial burst against `expected_counts`.
///
/// # Panics
///
/// Panics if flushed counts disagree with `expected_counts`.
fn layouts_assert_run_swwc_flush(
    aggs: &[AggKind],
    spec: &ScatterSpec,
    plan: crate::hash_partition::PartitionPlan,
    expected_counts: &std::collections::HashMap<u128, u64>,
) {
    use super::german_str::mix_u128;
    use super::ingest::{IngestSwwcRunStage, WorkerKeyState};

    let mut run_state = WorkerKeyState::<u128>::new_with_plan(aggs, spec, None, plan)
        .expect("test directories fit");
    let mut run_stage = IngestSwwcRunStage::<u128>::new(plan);
    let mut prev_k: Option<(u128, u64)> = None;
    let mut run_len = 0u16;
    for i in 0u128..193 {
        let run = (i % 5) + 1;
        let k = (i % 73) + 1000;
        for _ in 0..run {
            if let Some((pk, _)) = prev_k
                && pk == k
                && run_len < u16::MAX
            {
                run_len += 1;
            } else {
                if let Some((pk, ph)) = prev_k {
                    run_stage.push_run(pk, ph, run_len, &mut run_state);
                }
                prev_k = Some((k, mix_u128(k)));
                run_len = 1;
            }
        }
    }
    if let Some((pk, ph)) = prev_k {
        run_stage.push_run(pk, ph, run_len, &mut run_state);
    }
    run_stage.flush(&mut run_state);
    let run_finished = run_state.finish(0, aggs).expect("finish");
    let run_actual = layouts_collect_rle_scatter_counts(&run_finished.scattered);
    assert_eq!(
        &run_actual, expected_counts,
        "IngestSwwcRunStage counts must match exactly including final run and partial bursts"
    );
}

/// Verifies that [`IngestSwwcStage`], [`IngestRleSwwcStage`], and
/// [`IngestSwwcRunStage`] flush every row — including partial-burst remainders
/// of size 1, 2, and 3 across all 32 partitions — with zero lost rows before
/// handoff.
#[test]
fn ingest_swwc_stage_flush_completeness_with_partial_bursts() {
    let aggs = vec![AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let plan = crate::hash_partition::PartitionPlan::default_plan();

    layouts_assert_non_rle_swwc_flush(&aggs, &spec, plan);
    let expected_counts = layouts_assert_rle_swwc_flush(&aggs, &spec, plan);
    layouts_assert_run_swwc_flush(&aggs, &spec, plan, &expected_counts);
}

/// Builds a 19,000-group batch (`> INGEST_L2_MAX_ENTRIES`) containing `-0.0`,
/// `+0.0`, negative `NaN`, and `-1.5` in both `Float64` and `Float32`.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_float_sign_bits_batch() -> RecordBatch {
    let neg_nan_f64 = f64::from_bits(0xFFF8_0000_0000_0001);
    let neg_nan_f32 = f32::from_bits(0xFFC0_0001);
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("vf64", DataType::Float64, false),
        Field::new("vf32", DataType::Float32, false),
    ]));
    // 19,000 distinct keys (> INGEST_L2_MAX_ENTRIES = 16,384) so tail groups
    // strictly execute through inline-in-key scatter and merge.
    let n = 19_000usize;
    let mut k = Vec::with_capacity(n);
    let mut vf64 = Vec::with_capacity(n);
    let mut vf32 = Vec::with_capacity(n);
    for i in 0..n {
        let gi = i64::try_from(i).expect("fits");
        k.push(gi);
        match i % 4 {
            0 => {
                vf64.push(-0.0f64);
                vf32.push(-0.0f32);
            }
            1 => {
                vf64.push(0.0f64);
                vf32.push(0.0f32);
            }
            2 => {
                vf64.push(neg_nan_f64);
                vf32.push(neg_nan_f32);
            }
            _ => {
                vf64.push(-1.5f64);
                vf32.push(-1.5f32);
            }
        }
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(k)),
            Arc::new(arrow::array::Float64Array::from(vf64)),
            Arc::new(arrow::array::Float32Array::from(vf32)),
        ],
    )
    .expect("batch")
}

/// Runs `sql` in both fused `Final` mode (asserting `layout=FixedU128`) and
/// fused follower `Partial` mode, returning both collected batch sets.
///
/// # Panics
///
/// Panics if planning, fusion, layout assertions, or execution fail.
async fn layouts_collect_final_and_partial_fixed_u128(
    ctx: &SessionContext,
    sql: &str,
) -> (Vec<RecordBatch>, Vec<RecordBatch>) {
    let df = ctx.sql(sql).await.expect("sql");
    let plan = df.create_physical_plan().await.expect("plan");
    let fused = fuse_vortex_plans(plan);
    let plan_str = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        plan_str.contains("layout=FixedU128"),
        "expected FixedU128 inline payload for `{sql}`, got:\n{plan_str}"
    );
    let final_batches = collect(fused, ctx.task_ctx()).await.expect("collect final");

    let df_p = ctx.sql(sql).await.expect("sql part");
    let part_plan = df_p.create_physical_plan().await.expect("plan part");
    let mut saw_partial = false;
    let rewritten = part_plan
        .transform_up(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                let f = fuse_vortex_plans(Arc::clone(&node));
                if f.downcast_ref::<VortexAggregateExec>().is_some() {
                    saw_partial = true;
                    return Ok(Transformed::yes(f));
                }
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    assert!(saw_partial, "expected Partial fusion for `{sql}`");
    let part_batches = collect(rewritten, ctx.task_ctx())
        .await
        .expect("collect part");
    (final_batches, part_batches)
}

/// Asserts that scattered tail groups (`k >= 17_000`) preserve exact `-0.0f64`
/// and negative `NaN` sign bits across `MIN` and `MAX`.
///
/// # Panics
///
/// Panics if any scattered group's sign bit is canonicalized or missing.
fn layouts_assert_scattered_f64_sign_bits(batches: &[RecordBatch]) {
    let mut saw_neg_zero = 0usize;
    let mut saw_neg_nan = 0usize;
    for b in batches {
        let ks = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k");
        let mns = b
            .column(1)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("mn");
        let mxs = b
            .column(2)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("mx");
        for r in 0..b.num_rows() {
            if ks.value(r) < 17_000 {
                continue;
            }
            match ks.value(r) % 4 {
                0 => {
                    assert_eq!(
                        mns.value(r).to_bits(),
                        (-0.0f64).to_bits(),
                        "MIN(-0.0f64) must preserve negative zero sign bit"
                    );
                    assert_eq!(
                        mxs.value(r).to_bits(),
                        (-0.0f64).to_bits(),
                        "MAX(-0.0f64) must preserve negative zero sign bit"
                    );
                    saw_neg_zero += 1;
                }
                2 => {
                    assert!(mns.value(r).is_nan() && mns.value(r).is_sign_negative());
                    assert!(mxs.value(r).is_nan() && mxs.value(r).is_sign_negative());
                    saw_neg_nan += 1;
                }
                _ => {}
            }
        }
    }
    assert!(saw_neg_zero > 0, "expected scattered -0.0 groups");
    assert!(saw_neg_nan > 0, "expected scattered negative NaN groups");
}

/// Asserts that scattered tail groups (`k >= 17_000`) preserve exact `-0.0f32`
/// and negative `NaN` sign bits across `MIN` and `MAX`.
///
/// # Panics
///
/// Panics if any scattered group's sign bit is canonicalized or missing.
fn layouts_assert_scattered_f32_sign_bits(batches: &[RecordBatch]) {
    let mut saw_neg_zero = 0usize;
    let mut saw_neg_nan = 0usize;
    for b in batches {
        let ks = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k");
        let mns = b
            .column(1)
            .as_any()
            .downcast_ref::<arrow::array::Float32Array>()
            .expect("mn");
        let mxs = b
            .column(2)
            .as_any()
            .downcast_ref::<arrow::array::Float32Array>()
            .expect("mx");
        for r in 0..b.num_rows() {
            if ks.value(r) < 17_000 {
                continue;
            }
            match ks.value(r) % 4 {
                0 => {
                    assert_eq!(
                        mns.value(r).to_bits(),
                        (-0.0f32).to_bits(),
                        "MIN(-0.0f32) must preserve negative zero sign bit"
                    );
                    assert_eq!(
                        mxs.value(r).to_bits(),
                        (-0.0f32).to_bits(),
                        "MAX(-0.0f32) must preserve negative zero sign bit"
                    );
                    saw_neg_zero += 1;
                }
                2 => {
                    assert!(mns.value(r).is_nan() && mns.value(r).is_sign_negative());
                    assert!(mxs.value(r).is_nan() && mxs.value(r).is_sign_negative());
                    saw_neg_nan += 1;
                }
                _ => {}
            }
        }
    }
    assert!(saw_neg_zero > 0, "expected scattered -0.0 groups");
    assert!(saw_neg_nan > 0, "expected scattered negative NaN groups");
}

/// Regression test verifying that inline-in-`u128`-key float packing preserves
/// raw IEEE-754 bits (never canonicalizing `-0.0` to `+0.0` or negative `NaN`
/// to positive `NaN`) for `MIN`/`MAX` across the L2→scatter transition in both
/// `Final` and `Partial` modes.
#[tokio::test]
async fn inline_in_key_float_neg_zero_and_neg_nan_minmax_parity() {
    let batch = layouts_build_float_sign_bits_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Run over ALL 19,000 keys (no WHERE filter!) so workers strictly overflow
    // INGEST_L2_MAX_ENTRIES (16,384) into inline-in-key scatter, then inspect
    // the exact IEEE-754 sign bits for scattered tail groups (k >= 17,000) in
    // both Final and Partial modes.
    for (sql, is_f64) in [
        (
            "SELECT k, MIN(vf64) AS mn, MAX(vf64) AS mx FROM t GROUP BY k",
            true,
        ),
        (
            "SELECT k, MIN(vf32) AS mn, MAX(vf32) AS mx FROM t GROUP BY k",
            false,
        ),
    ] {
        let (final_batches, part_batches) =
            layouts_collect_final_and_partial_fixed_u128(&ctx, sql).await;
        for batches in [&final_batches, &part_batches] {
            if is_f64 {
                layouts_assert_scattered_f64_sign_bits(batches);
            } else {
                layouts_assert_scattered_f32_sign_bits(batches);
            }
        }
    }
}

/// Writes `count` identical Vortex file replicas of `batch` into a fresh
/// [`InMemory`] object store and returns `(store, file_entries)`.
///
/// # Panics
///
/// Panics if Vortex serialization or object-store writes fail.
async fn layouts_write_vortex_replicas(
    batch: &RecordBatch,
    prefix: &str,
    count: usize,
    session: &vortex::session::VortexSession,
) -> (Arc<dyn ObjectStore>, Vec<(String, u64)>) {
    let schema = batch.schema();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut file_entries = Vec::with_capacity(count);
    for idx in 0..count {
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &schema)
            .expect("to vortex");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let path = format!("{prefix}-{idx}.vortex");
        let size = buf.len() as u64;
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put");
        file_entries.push((path, size));
    }
    (store, file_entries)
}

/// Builds a two-partition [`SessionContext`] with table `"t"` registered over
/// `file_entries`, attaching `stats` to every [`PartitionedFile`].
///
/// # Panics
///
/// Panics if runtime creation or table registration fails.
fn layouts_register_stats_context(
    schema: SchemaRef,
    url: ObjectStoreUrl,
    store: Arc<dyn ObjectStore>,
    file_entries: &[(String, u64)],
    stats: Arc<datafusion::common::stats::Statistics>,
    session: vortex::session::VortexSession,
) -> SessionContext {
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(FairSpillPool::new(128 * 1024 * 1024)))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(url.as_ref(), store);
    let config = SessionConfig::new().with_target_partitions(2);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let file_groups: Vec<FileGroup> = file_entries
        .iter()
        .map(|(p, sz)| {
            FileGroup::new(vec![
                PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(&stats)),
            ])
        })
        .collect();
    let provider = TestVortexProvider {
        schema,
        object_store_url: url,
        file_groups,
        session,
    };
    ctx.register_table("t", Arc::new(provider))
        .expect("register");
    ctx
}

/// Builds a 400-row Iceberg-style all-nullable batch with a leading unused
/// `pad` column to verify projected column-index mapping.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_iceberg_r3_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("pad", DataType::Int64, true),
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int16, true),
        Field::new("res_width", DataType::Int16, true),
    ]));
    let n = 400usize;
    let pad: Vec<i64> = (0..n).map(|i| i64::try_from(i).expect("fits")).collect();
    let watch_id: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 80) * 100).expect("fits"))
        .collect();
    let client_ip: Vec<i32> = (0..n)
        .map(|i| i32::try_from((i % 20).cast_signed() - 10).expect("fits"))
        .collect();
    let is_refresh: Vec<i16> = (0..n)
        .map(|i| i16::try_from(i % 2).expect("fits"))
        .collect();
    let res_width: Vec<i16> = (0..n)
        .map(|i| i16::try_from(1000 + (i % 500)).expect("fits"))
        .collect();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(pad)),
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(arrow::array::Int16Array::from(is_refresh)),
            Arc::new(arrow::array::Int16Array::from(res_width)),
        ],
    )
    .expect("batch")
}

/// Plans and fuses `sql`, asserting that [`VortexAggregateExec`] has the
/// expected `InlineInKey` activation state and [`super::agg_state::AccWordLayout`]
/// word stride.
///
/// # Panics
///
/// Panics if planning fails, no [`VortexAggregateExec`] is present, or either
/// inline-payload activation or word stride mismatches.
async fn layouts_assert_r3_plan_inline_and_stride(
    ctx: &SessionContext,
    sql: &str,
    expect_inline: bool,
    expect_stride: usize,
) {
    use super::agg_state::AccWordLayout;

    let df = ctx.sql(sql).await.expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let mut found_exec = false;
    plan.apply(|node| {
        if let Some(vx) = node.downcast_ref::<VortexAggregateExec>() {
            found_exec = true;
            assert_eq!(
                vx.spec.scatter_spec.inline_payload.is_some(),
                expect_inline,
                "unexpected InlineInKey activation state"
            );
            if expect_inline {
                assert!(vx.spec.scatter_spec.cols.is_empty());
            }
            assert_eq!(
                AccWordLayout::new(&vx.spec.aggs).stride,
                expect_stride,
                "unexpected AccWordLayout stride"
            );
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    })
    .expect("walk");
    assert!(found_exec, "expected VortexAggregateExec");
}

/// Verifies that Iceberg-style `nullable = true` Arrow schemas with exact
/// `Precision::Exact(0)` per-file column statistics activate both `InlineInKey`
/// and shared `AVG` count words (even under projected scans), while
/// `Precision::Absent` or `Precision::Exact(1)` keeps `input_nullable = true`.
#[tokio::test]
async fn iceberg_nullable_schema_exact_zero_null_stats_activates_r3() {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};

    use super::planner::scan_col_has_exact_zero_nulls;

    let batch = layouts_build_iceberg_r3_batch();
    let schema = batch.schema();
    let n = batch.num_rows();
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, file_entries) =
        layouts_write_vortex_replicas(&batch, "iceberg-part", 2, &vx_session).await;

    let url = ObjectStoreUrl::parse("memory://iceberg_r3").expect("url");
    let make_ctx_with_null_counts = |null_counts: [Precision<usize>; 5]| -> SessionContext {
        let stats = Arc::new(Statistics {
            num_rows: Precision::Exact(n),
            total_byte_size: Precision::Absent,
            column_statistics: null_counts
                .into_iter()
                .map(|nc| ColumnStatistics {
                    null_count: nc,
                    ..Default::default()
                })
                .collect(),
        });
        layouts_register_stats_context(
            Arc::clone(&schema),
            url.clone(),
            Arc::clone(&store),
            &file_entries,
            stats,
            vx_session.clone(),
        )
    };

    let sql = "SELECT watch_id, client_ip, SUM(is_refresh) AS s, AVG(res_width) AS a, COUNT(*) AS c \
               FROM t GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC, client_ip ASC";

    // 1. Exact(0) on all Q32 columns (even with `pad` having Absent!) activates
    //    both InlineInKey (cols.is_empty()) and shared AVG count word (stride == 4).
    let ctx_exact = make_ctx_with_null_counts([
        Precision::Absent,
        Precision::Exact(0),
        Precision::Exact(0),
        Precision::Exact(0),
        Precision::Exact(0),
    ]);
    layouts_assert_r3_plan_inline_and_stride(&ctx_exact, sql, true, 4).await;
    assert_sql_parity(&ctx_exact, sql, "layout=FixedU128").await;
    assert_partial_sql_parity(&ctx_exact, sql).await;

    // 2. Precision::Absent or Precision::Exact(1) must keep input_nullable = true
    //    (no InlineInKey, no shared AVG count word).
    for nc in [Precision::Absent, Precision::Exact(1)] {
        let ctx_null = make_ctx_with_null_counts([
            Precision::Exact(0),
            Precision::Exact(0),
            Precision::Exact(0),
            Precision::Exact(0),
            nc,
        ]);
        layouts_assert_r3_plan_inline_and_stride(&ctx_null, sql, false, 5).await;
    }

    // 3. Empty file_groups must return false for scan_col_has_exact_zero_nulls.
    let empty_source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
        vx_session,
    ));
    let empty_fsc = FileScanConfigBuilder::new(url, empty_source)
        .with_file_groups(Vec::new())
        .build();
    assert!(!scan_col_has_exact_zero_nulls(&empty_fsc, &schema, None, 1));
}

/// Builds a 19,000-group Iceberg-widened `Int32` batch (`> INGEST_L2_MAX_ENTRIES`)
/// whose runtime values fit within narrower `I8`/`I16` bounds.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_iceberg_wide_i32_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int32, true),
        Field::new("res_width", DataType::Int32, true),
        Field::new("signed_delta", DataType::Int32, true),
    ]));
    // 19,000 distinct groups (> INGEST_L2_MAX_ENTRIES = 16,384) to exercise
    // narrowed inline-in-key scatter and sign-extending merge unpacking.
    let n = 19_000usize;
    let mut watch_id = Vec::with_capacity(n);
    let mut client_ip = Vec::with_capacity(n);
    let mut is_refresh = Vec::with_capacity(n);
    let mut res_width = Vec::with_capacity(n);
    let mut signed_delta = Vec::with_capacity(n);
    for i in 0..n {
        watch_id.push(i64::try_from(i).expect("fits") * 100);
        client_ip.push(i32::try_from((i % 500).cast_signed() - 250).expect("fits"));
        is_refresh.push(i32::try_from(i % 2).expect("fits"));
        res_width.push(i32::try_from((i * 17) % 1921).expect("fits"));
        signed_delta.push(i32::try_from((i % 201).cast_signed() - 100).expect("fits"));
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(Int32Array::from(is_refresh)),
            Arc::new(Int32Array::from(res_width)),
            Arc::new(Int32Array::from(signed_delta)),
        ],
    )
    .expect("batch")
}

/// Builds exact per-column zero-null and integer-bounds [`datafusion::common::stats::Statistics`]
/// for the Iceberg-widened `Int32` narrowing test (`[0, 1]`, `[0, 1920]`, `[-100, 100]`).
fn layouts_iceberg_wide_i32_stats(num_rows: usize) -> Arc<datafusion::common::stats::Statistics> {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::scalar::ScalarValue;

    Arc::new(Statistics {
        num_rows: Precision::Exact(num_rows),
        total_byte_size: Precision::Absent,
        column_statistics: vec![
            ColumnStatistics {
                null_count: Precision::Exact(0),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(1))),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(1920))),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(-100))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(100))),
                ..Default::default()
            },
        ],
    })
}

/// Asserts that `plan` contains a [`VortexAggregateExec`] whose narrowed
/// `Int32` payloads packed into `InlineInKey` as `[I8, I16, I8]` with word
/// stride `6`.
///
/// # Panics
///
/// Panics if no [`VortexAggregateExec`] is present or if any narrowed inline
/// payload or stride assertion fails.
fn layouts_assert_wide_i32_inline_plan(plan: &Arc<dyn ExecutionPlan>) {
    use super::agg_state::{AccWordLayout, InlineValKind};

    let mut verified = false;
    plan.apply(|node| {
        if let Some(vx) = node.downcast_ref::<VortexAggregateExec>() {
            verified = true;
            assert!(vx.spec.scatter_spec.cols.is_empty());
            let inline = vx
                .spec
                .scatter_spec
                .inline_payload
                .as_ref()
                .expect("narrowed Int32 payloads must activate InlineInKey");
            assert_eq!(inline.cols.len(), 3);
            assert_eq!(inline.cols[0].val_kind, InlineValKind::I8);
            assert_eq!(inline.cols[1].val_kind, InlineValKind::I16);
            assert_eq!(inline.cols[2].val_kind, InlineValKind::I8);
            assert_eq!(
                AccWordLayout::new(&vx.spec.aggs).stride,
                6,
                "SUM(2) + shared-AVG(1) + SUM(2) + COUNT*(1) = 6 words"
            );
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    })
    .expect("walk");
    assert!(verified, "expected VortexAggregateExec");
}

/// Verifies that a pushed non-column projection expression aliased to a
/// physical column name (`(is_refresh + 1000) AS is_refresh`) never borrows
/// physical zero-null stats or integer bounds.
///
/// # Panics
///
/// Panics if projection pushdown fails or if physical stats leak onto the
/// aliased expression.
fn layouts_assert_pushed_alias_ignores_physical_stats(
    schema: &SchemaRef,
    file_entries: &[(String, u64)],
    stats: &Arc<datafusion::common::stats::Statistics>,
) {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column as PhysColumn, Literal};
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
    use datafusion::scalar::ScalarValue;
    use datafusion_datasource::file::FileSource as _;

    use super::planner::{scan_col_exact_i64_bounds, scan_col_has_exact_zero_nulls};

    let pushed_expr = Arc::new(BinaryExpr::new(
        Arc::new(PhysColumn::new("is_refresh", 2)),
        Operator::Plus,
        Arc::new(Literal::new(ScalarValue::Int32(Some(1000)))),
    ));
    let proj_exprs = ProjectionExprs::new(vec![ProjectionExpr::new(pushed_expr, "is_refresh")]);
    let base_source = VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(schema)),
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
    );
    let projected_source = base_source
        .try_pushdown_projection(&proj_exprs)
        .expect("pushdown ok")
        .unwrap_or_else(|| Arc::new(base_source));
    if projected_source.projection().is_some() {
        let pushed_fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://iceberg_wide_i32").expect("url"),
            projected_source,
        )
        .with_file_groups(
            file_entries
                .iter()
                .map(|(p, sz)| {
                    FileGroup::new(vec![
                        PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(stats)),
                    ])
                })
                .collect(),
        )
        .build();
        let aliased_raw_schema = Arc::new(Schema::new(vec![Field::new(
            "is_refresh",
            DataType::Int32,
            true,
        )]));
        assert!(
            !scan_col_has_exact_zero_nulls(&pushed_fsc, &aliased_raw_schema, None, 0),
            "pushed expression aliased to physical column name must NOT borrow zero-null stats"
        );
        assert_eq!(
            scan_col_exact_i64_bounds(&pushed_fsc, &aliased_raw_schema, None, 0),
            None,
            "pushed expression aliased to physical column name must NOT borrow physical bounds"
        );
    }
}

/// Verifies that Iceberg-widened `Int32` columns with `nullable = true` Arrow
/// schemas, `Precision::Exact(0)` null counts, and `Precision::Exact` integer
/// bounds (`[0, 1]` → `I8`, `[0, 1920]` → `I16`, `[-100, 100]` → `I8`) narrow
/// into `InlineInKey` (`cols.is_empty()`, `inline_payload.is_some()`) and pass
/// exact `Final` and `Partial` parity across L2→scatter overflow.
#[tokio::test]
async fn iceberg_widened_i32_exact_bounds_narrows_into_inline_in_key() {
    let batch = layouts_build_iceberg_wide_i32_batch();
    let schema = batch.schema();
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, file_entries) =
        layouts_write_vortex_replicas(&batch, "iceberg-wide-i32", 2, &vx_session).await;

    let url = ObjectStoreUrl::parse("memory://iceberg_wide_i32").expect("url");
    let stats = layouts_iceberg_wide_i32_stats(batch.num_rows());
    let ctx = layouts_register_stats_context(
        Arc::clone(&schema),
        url,
        store,
        &file_entries,
        Arc::clone(&stats),
        vx_session,
    );

    // 8B(watch_id) + 4B(client_ip) + 1B(is_refresh: I8) + 2B(res_width: I16)
    // + 1B(signed_delta: I8) = 16 B exact in u128!
    let sql = "SELECT watch_id, client_ip, SUM(is_refresh) AS sr, AVG(res_width) AS aw, \
                      SUM(signed_delta) AS sd, COUNT(*) AS c \
               FROM t GROUP BY watch_id, client_ip \
               ORDER BY c DESC, watch_id ASC, client_ip ASC LIMIT 40";
    let df = ctx.sql(sql).await.expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    layouts_assert_wide_i32_inline_plan(&plan);
    assert_sql_parity(&ctx, sql, "layout=FixedU128").await;
    assert_partial_sql_parity(&ctx, sql).await;

    layouts_assert_pushed_alias_ignores_physical_stats(&schema, &file_entries, &stats);
}

/// Constructs one dense-`u32` parity test batch with deterministic numeric,
/// distinct-uid, and dictionary-friendly URL columns.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_make_dense_u32_batch(
    schema: &SchemaRef,
    keys: Vec<i32>,
    k_null: Vec<Option<i32>>,
    k_neg: Vec<i32>,
    base_uid: i64,
) -> RecordBatch {
    let n = keys.len();
    let v_i64: Vec<i64> = (0..n)
        .map(|i| i64::try_from(i % 97).expect("fits") - 40)
        .collect();
    let v_f64: Vec<f64> = (0..n)
        .map(|i| f64::from(u32::try_from(i % 53).expect("fits")) * 0.5)
        .collect();
    let uid: Vec<i64> = (0..n)
        .map(|i| base_uid + i64::try_from(i % 29).expect("fits"))
        .collect();
    let urls = [
        "https://example.com/a",
        "https://example.com/longer/path",
        "https://wyrd.dev",
        "https://example.com/x/y/z",
    ];
    let url: Vec<&str> = (0..n).map(|i| urls[i % urls.len()]).collect();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int32Array::from(keys)),
            Arc::new(Int32Array::from(k_null)),
            Arc::new(Int32Array::from(k_neg)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(Float64Array::from(v_f64)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(StringArray::from(url)),
        ],
    )
    .expect("batch")
}

/// Builds the two-batch workload exercising `DenseU32Table` initial range,
/// dynamic growth (`40_000`), nullable and negative keys, and mid-batch
/// out-of-range fallback (`500_000` / `600_000`).
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn layouts_build_dense_u32_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("k_null", DataType::Int32, true),
        Field::new("k_neg", DataType::Int32, false),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_f64", DataType::Float64, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
    ]));

    // Batch 0: small range [0..200] (initializes DenseU32Table anchored at 0).
    let b0 = layouts_make_dense_u32_batch(
        &schema,
        (0..1_200).map(|i| i % 200).collect(),
        (0..1_200)
            .map(|i| if i % 11 == 0 { None } else { Some(i % 150) })
            .collect(),
        (0..1_200).map(|i| (i % 501) - 250).collect(),
        10_000,
    );
    // Batch 1: triggers DenseU32Table::grow_to (key = 40_000 < DENSE_U32_MAX_RANGE)
    // and then mid-batch out-of-range fallback (key = 500_000 > DENSE_U32_MAX_RANGE).
    let mut b1_keys: Vec<i32> = (0..600)
        .map(|i| if i % 50 == 0 { 40_000 } else { i % 200 })
        .collect();
    b1_keys.extend((0..400).map(|i| {
        if i % 7 == 0 {
            500_000 + (i % 13)
        } else {
            i % 200
        }
    }));
    let b1_null: Vec<Option<i32>> = (0..1_000)
        .map(|i| {
            if i % 9 == 0 {
                None
            } else if i > 700 && i % 5 == 0 {
                Some(600_000 + (i % 7))
            } else {
                Some(i % 150)
            }
        })
        .collect();
    let b1_neg: Vec<i32> = (0..1_000).map(|i| (i % 501) - 250).collect();
    let b1 = layouts_make_dense_u32_batch(&schema, b1_keys, b1_null, b1_neg, 10_010);
    vec![b0, b1]
}

/// Verifies `DenseU32Table` direct-indexed `FixedU32` aggregation across:
/// - `Final` and `Partial` parity on non-null small-range keys with mixed
///   `COUNT(*)`, `SUM`, `AVG`, `MIN`, `MAX`, `AVG(octet_length(url))`, and `COUNT(DISTINCT)`;
/// - nullable `Int32` keys routing `NULL`s through `null_acc` / `null_distinct`;
/// - negative `Int32` keys crossing zero (`-250..=250`);
/// - dynamic growth (`0..200` → `40_000`) and mid-stream `Dense` → `Hash`
///   fallback when an out-of-range key (`500_000`) arrives mid-batch.
#[tokio::test]
async fn dense_u32_direct_indexed_parity_nullable_negative_and_fallback() {
    let batches = layouts_build_dense_u32_batches();
    // Use 1 partition so a single worker observes Batch 0 -> grow -> mid-batch fallback in Batch 1.
    let ctx = setup_vortex_table(&batches, 1, None).await;

    // Mixed aggs + AVG(octet_length(url)) + COUNT(DISTINCT uid) across dense -> grow -> fallback.
    let sql_mixed_distinct = "SELECT k, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS af, \
                                     MIN(v_i64) AS mn, MAX(v_f64) AS mx, \
                                     AVG(octet_length(url)) AS al, COUNT(DISTINCT uid) AS du \
                              FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_mixed_distinct, "layout=FixedU32").await;

    // Mixed non-distinct aggs + AVG(octet_length(url)) in both Final and Partial modes.
    let sql_mixed_partial = "SELECT k, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS af, \
                                    MIN(v_i64) AS mn, MAX(v_f64) AS mx, \
                                    AVG(octet_length(url)) AS al \
                             FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_mixed_partial, "layout=FixedU32").await;
    assert_partial_sql_parity(&ctx, sql_mixed_partial).await;

    // Single-pass COUNT(*)-only specialization across dense -> grow -> fallback.
    let sql_count = "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_count, "layout=FixedU32").await;
    assert_partial_sql_parity(&ctx, sql_count).await;

    // Nullable Int32 key (NULL side accumulator + COUNT(DISTINCT) in Final, plus Partial parity).
    let sql_null_distinct = "SELECT k_null, COUNT(*) AS c, SUM(v_i64) AS s, COUNT(DISTINCT uid) AS du \
                             FROM t GROUP BY k_null ORDER BY k_null ASC NULLS FIRST";
    assert_sql_parity(&ctx, sql_null_distinct, "layout=FixedU32").await;
    let sql_null_partial = "SELECT k_null, COUNT(*) AS c, SUM(v_i64) AS s \
                            FROM t GROUP BY k_null ORDER BY k_null ASC NULLS FIRST";
    assert_partial_sql_parity(&ctx, sql_null_partial).await;

    // Negative Int32 keys crossing zero (-250..=250).
    let sql_neg = "SELECT k_neg, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS a \
                   FROM t GROUP BY k_neg ORDER BY k_neg ASC";
    assert_sql_parity(&ctx, sql_neg, "layout=FixedU32").await;
    assert_partial_sql_parity(&ctx, sql_neg).await;
}

/// Verifies `DenseU32Table` reservation tracking across initialization, growth,
/// flush into [`super::ingest::WorkerKeyState`], and drop back to `0` reserved bytes.
///
/// # Panics
///
/// Panics if reservation accounting deviates from allocated bytes or leaks on drop.
fn layouts_assert_dense_u32_table_drop_accounting() {
    use super::ingest::{DenseU32Table, WorkerKeyState};
    use super::memory::TrackedReservation;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);

    {
        let mut tracked = TrackedReservation::new("dense_u32_test", &pool);
        let keys_small: Vec<u32> = (0..500).collect();
        let mut tbl = DenseU32Table::try_init(&keys_small, &aggs).expect("fits dense");
        let initial_bytes = tbl.allocated_bytes();
        assert!(initial_bytes > 0);
        tracked.sync_exact(initial_bytes).expect("reserve initial");
        assert_eq!(pool.reserved(), initial_bytes);

        // Record observed rows so density eligibility holds, then trigger grow_to
        // via a higher in-range key (20_000 < DENSE_U32_MAX_RANGE).
        let mut slot_indices = Vec::new();
        assert_eq!(
            tbl.prepare_slots(&keys_small, &aggs, &mut slot_indices),
            keys_small.len()
        );
        let consumed = tbl.prepare_slots(&[1, 20_000], &aggs, &mut slot_indices);
        assert_eq!(consumed, 2);
        let grown_bytes = tbl.allocated_bytes();
        assert!(grown_bytes > initial_bytes);
        tracked.sync_exact(grown_bytes).expect("reserve grown");
        assert_eq!(pool.reserved(), grown_bytes);

        // Flush into WorkerKeyState<u32> and verify dense bytes are released.
        let mut wks = WorkerKeyState::<u32>::new(&aggs, &scatter_spec);
        tbl.flush_into_parts(&mut wks);
        tracked
            .sync_exact(wks.allocated_bytes())
            .expect("sync post-flush");
        assert_eq!(pool.reserved(), wks.allocated_bytes());
    }
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 on drop"
    );
}

/// Verifies `DenseU32Table` memory reservation accounting: `pool.reserved() == 0`
/// after flush/drop and on OOM (`ResourcesExhausted`).
#[tokio::test]
async fn dense_u32_memory_accounting_drop_and_oom() {
    layouts_assert_dense_u32_table_drop_accounting();

    // End-to-end OOM check with tiny 4 KiB pool: must return ResourcesExhausted
    // and leave pool.reserved() == 0.
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(
                (0..8_000).map(|i| i % 4_000).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                (0..8_000).map(i64::from).collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, Some(4_096)).await;
    let sql = "SELECT k, COUNT(*) AS c, SUM(v) AS s FROM t GROUP BY k";
    let df = ctx.sql(sql).await.expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let err = datafusion::physical_plan::collect(plan, ctx.task_ctx())
        .await
        .expect_err("tiny pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err:?}"
    );
    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after OOM"
    );
}

/// Builds a 6,000-row batch with nullable `i32`, `i64`, and OnPair-compressible
/// `Utf8` columns for global and grouped `COUNT(DISTINCT)` parity tests.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_distinct_dedup_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("region_id", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, true),
        Field::new("uid_i64", DataType::Int64, true),
        Field::new("code_i32", DataType::Int32, true),
        Field::new("tag_str", DataType::Utf8, true),
    ]));

    let phrases: Vec<String> = (0..40)
        .map(|i| format!("search_phrase_with_common_prefix_for_onpair_compression_{i:03}"))
        .collect();
    let tags: Vec<String> = (0..50)
        .map(|i| format!("distinct_tag_value_with_shared_tokens_onpair_{i:03}"))
        .collect();

    let n = 6_000usize;
    let region_id: Vec<i32> = (0..n)
        .map(|i| i32::try_from(i % 37).expect("fits"))
        .collect();
    let phrase: Vec<Option<&str>> = (0..n)
        .map(|i| {
            if i % 41 == 0 {
                None
            } else if i % 5 == 0 {
                Some("")
            } else {
                Some(phrases[i % phrases.len()].as_str())
            }
        })
        .collect();
    let uid_i64: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 31 == 0 {
                None
            } else {
                Some(1_000_000 + i64::try_from(i % 113).expect("fits"))
            }
        })
        .collect();
    let code_i32: Vec<Option<i32>> = (0..n)
        .map(|i| {
            if i % 29 == 0 {
                None
            } else {
                Some(i32::try_from(i % 89).expect("fits") - 44)
            }
        })
        .collect();
    let tag_str: Vec<Option<&str>> = (0..n)
        .map(|i| {
            if i % 37 == 0 {
                None
            } else {
                Some(tags[i % tags.len()].as_str())
            }
        })
        .collect();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(region_id)),
            Arc::new(StringArray::from(phrase)),
            Arc::new(Int64Array::from(uid_i64)),
            Arc::new(Int32Array::from(code_i32)),
            Arc::new(StringArray::from(tag_str)),
        ],
    )
    .expect("batch")
}

/// Verifies end-to-end `COUNT(DISTINCT)` `Final` parity on `i32`, `i64`, and
/// `Utf8` (`GermanStr`, including compressed `OnPair` dictionaries exercising
/// `redecode_compressed`) for both global and grouped queries, leaving
/// `pool.reserved() == 0`.
#[tokio::test]
async fn distinct_dedup_filter_redecode_compressed_and_final_parity() {
    let batch = layouts_build_distinct_dedup_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Global COUNT(DISTINCT) over i64, i32, and Utf8.
    let sql_global = "SELECT COUNT(DISTINCT uid_i64) AS d64, \
                             COUNT(DISTINCT code_i32) AS d32, \
                             COUNT(DISTINCT tag_str) AS ds \
                      FROM t";
    assert_sql_parity(&ctx, sql_global, "layout=Empty").await;

    // Grouped FixedU32 COUNT(DISTINCT) over i64, i32, and Utf8.
    let sql_grouped_u32 = "SELECT region_id, \
                                  COUNT(DISTINCT uid_i64) AS d64, \
                                  COUNT(DISTINCT code_i32) AS d32, \
                                  COUNT(DISTINCT tag_str) AS ds \
                           FROM t GROUP BY region_id ORDER BY region_id ASC";
    assert_sql_parity(&ctx, sql_grouped_u32, "layout=FixedU32").await;

    // Grouped GermanStr (compressed OnPair dict) COUNT(DISTINCT) over i64 and Utf8.
    let sql_grouped_str = "SELECT phrase, \
                                  COUNT(DISTINCT uid_i64) AS d64, \
                                  COUNT(DISTINCT tag_str) AS ds, \
                                  COUNT(*) AS c \
                           FROM t GROUP BY phrase ORDER BY phrase ASC NULLS FIRST";
    assert_sql_parity(&ctx, sql_grouped_str, "layout=GermanStr").await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after COUNT(DISTINCT) queries"
    );
}

/// Builds four 4,000-row `Utf8View` batches containing ASCII URLs, multi-byte
/// UTF-8 URLs, non-matching referers, empty strings, and `NULL`s (> 256 unique
/// dictionary entries) for Q28 parity tests.
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn layouts_build_q28_referer_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut batches = Vec::with_capacity(4);
    for b in 0..4i32 {
        let mut refs = Vec::with_capacity(4_000);
        for i in 0..4_000i32 {
            let v = match (i + b) % 29 {
                0 => None,
                1 => Some(String::new()),
                2 => Some(format!("direct-ref-{}", (i + b) % 4)),
                3 => Some(format!(
                    "https://пример.рф/путь/{:03}?q=тест{}",
                    (i * 5 + b) % 45,
                    b
                )),
                4 => Some(format!(
                    "http://café.example.org/page/{:03}/résumé",
                    (i * 3 + b) % 45
                )),
                _ => {
                    let dom = (i + b * 3) % 10;
                    let path = (i * 7 + b) % 60;
                    let scheme = if (i + b) % 2 == 0 {
                        "https://www."
                    } else {
                        "http://"
                    };
                    Some(format!("{scheme}host{dom:02}.example.org/item/{path:03}"))
                }
            };
            refs.push(v);
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(arrow::array::StringViewArray::from(refs))],
            )
            .expect("batch"),
        );
    }
    batches
}

/// Verifies distributed `VortexAggregateExec: mode=Partial` → `Final` parity
/// for the Q28-shaped query against DataFusion's baseline plan.
///
/// # Panics
///
/// Panics if planning, partial fusion, execution, or sorted output parity fails.
async fn layouts_assert_q28_distributed_partial_parity(ctx: &SessionContext, sql: &str) {
    let df = ctx.sql(sql).await.expect("sql");
    let baseline_plan = df.create_physical_plan().await.expect("plan");
    let distributed_plan = Arc::clone(&baseline_plan)
        .transform_down(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                return Ok(Transformed::yes(super::planner::fuse_vortex_plans(
                    Arc::clone(&node),
                )));
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    let explain = displayable(distributed_plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        explain.contains("VortexAggregateExec: mode=Partial"),
        "expected VortexAggregateExec: mode=Partial in plan:\n{explain}"
    );
    let baseline_batches = datafusion::physical_plan::collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline collect");
    let distributed_batches = datafusion::physical_plan::collect(distributed_plan, ctx.task_ctx())
        .await
        .expect("distributed collect");
    assert_eq!(
        batches_to_sorted_lines(&baseline_batches),
        batches_to_sorted_lines(&distributed_batches),
        "Q28 distributed Partial -> Final parity mismatch"
    );
}

/// Verifies end-to-end `Q28`-shaped dictionary aggregation:
/// `REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS k`,
/// `AVG(length(referer)) AS l`, `COUNT(*) AS c`, `MIN(referer)`,
/// `WHERE referer <> ''`, `GROUP BY k`, `HAVING COUNT(*) > ...`,
/// `ORDER BY l DESC, k ASC LIMIT 25` over > 256 unique dictionary entries
/// (triggering compacted `FlatDict` host extraction, native UTF-8 `length()`,
/// and sorted-dict `MIN(referer)` folding) with ASCII + multi-byte UTF-8 URLs,
/// non-matching strings, empty strings, and `NULL`s.
#[tokio::test]
async fn q28_regexp_replace_avg_char_length_min_referer_parity() {
    let batches = layouts_build_q28_referer_batches();
    let ctx = setup_vortex_table(&batches, 2, None).await;
    let sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                      AVG(length(referer)) AS l, COUNT(*) AS c, MIN(referer) AS m \
               FROM t \
               WHERE referer <> '' \
               GROUP BY k \
               HAVING COUNT(*) > 50 \
               ORDER BY l DESC, k ASC LIMIT 25";
    assert_sql_parity(&ctx, sql, "layout=GermanStr").await;
    layouts_assert_q28_distributed_partial_parity(&ctx, sql).await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after Q28 query"
    );
}

/// Verifies multi-key `FrontLight` (`RowBytes` composite string keys) maps each
/// logical `proj_col` through `needed_scan_cols` rather than indexing the scan
/// batch directly when the `GROUP BY` order differs from physical column order
/// and skips intermediate columns.
#[tokio::test]
async fn multi_key_front_light_non_identity_projection_preserves_column_order() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("session_id", DataType::Utf8, false),
        Field::new("release", DataType::Utf8, false),
        Field::new("unused_pad", DataType::Utf8, false),
        Field::new("workload_card_uid", DataType::Utf8, false),
        Field::new("subject_card_uid", DataType::Utf8, false),
        Field::new("application_id", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["sess-a", "sess-a", "sess-b"])),
            Arc::new(StringArray::from(vec!["rel-1.0.0", "rel-1.0.0", "rel-2.0.0"])),
            Arc::new(StringArray::from(vec!["pad-0", "pad-1", "pad-2"])),
            Arc::new(StringArray::from(vec!["wkl-alpha", "wkl-alpha", "wkl-beta"])),
            Arc::new(StringArray::from(vec!["sbj-gamma", "sbj-gamma", "sbj-delta"])),
            Arc::new(StringArray::from(vec!["app-one", "app-one", "app-two"])),
        ],
    )
    .expect("batch");

    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let sql_rum_order = "SELECT application_id, workload_card_uid, subject_card_uid, release, \
                                COUNT(*) AS n \
                         FROM t \
                         WHERE session_id = 'sess-a' \
                         GROUP BY application_id, workload_card_uid, subject_card_uid, release";
    assert_sql_parity(&ctx, sql_rum_order, "layout=RowBytes").await;

    let sql_permuted = "SELECT release, subject_card_uid, application_id, workload_card_uid, \
                               COUNT(*) AS n \
                        FROM t \
                        GROUP BY release, subject_card_uid, application_id, workload_card_uid";
    assert_sql_parity(&ctx, sql_permuted, "layout=RowBytes").await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after multi-key projection query"
    );
}
