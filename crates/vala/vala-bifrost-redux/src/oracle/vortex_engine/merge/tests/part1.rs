use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array as _, Float64Array, Int64Array};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};

use super::*;
use crate::oracle::memory::OwnerRegionShare;
use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
use crate::oracle::vortex_engine::top_k::{TopKSortCol, TopKSpec};

/// Consuming one output returns its lists and column layout immediately,
/// leaving space for the next output while outer slots stay live.
#[test]
fn successive_outputs_release_partition_backing() {
    use super::super::agg_state::TypedScatterCol;
    let limit = 1 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    {
        let aggs = [AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        }];
        let scatter = ScatterSpec::build(&aggs);
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
        ]));
        let mut parts = Vec::new();
        let mut backing = Vec::new();
        for key in [1_u64, 2, 0] {
            let mut input = PartitionInput {
                flushed: Vec::with_capacity(4),
                scattered: Vec::with_capacity(4),
                spills: Vec::new(),
                null_acc: None,
            };
            let mut bytes =
                4 * (size_of::<FlushedPart<u64>>() + size_of::<PartitionScatter<u64>>());
            if key != 0 {
                let mut block = PartitionScatter::new(&scatter);
                block.keys.push(key);
                let TypedScatterCol::I64(values) = &mut block.cols[0] else {
                    unreachable!()
                };
                values.push_opt(Some(9));
                bytes += block.allocated_bytes() + size_of_val(block.cols.as_slice());
                input.scattered.push(block);
            }
            backing.push(bytes);
            parts.push(Mutex::new(Some(input)));
        }
        let parts = parts.into_boxed_slice();
        let mut ingest = IngestReservationPool::with_capacity(&pool, 1).expect("credits");
        let slots = size_of_val(parts.as_ref());
        let mut charge = TrackedReservation::new("assembled", &pool);
        charge
            .sync_exact(slots + backing.iter().sum::<usize>())
            .expect("input");
        ingest.push_worker(charge);
        let grant = Arc::new(
            MergePhaseGrant::acquire(&pool, "merge", 1, 0, Some(16384)).expect("grant"),
        );
        let base = slots + size_of::<TrackedReservation>() + grant.admitted_bytes();
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &StrStore::new(&[], &[]),
            hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            output_schema: &schema,
            ingest_res: &ingest,
        };
        let mut output = MemoryConsumer::new("output").register(&pool);
        let mut pressure = TrackedReservation::new("sibling", &pool);
        for p in 0..3 {
            if p == 1 {
                // Two one-row Int64 arrays, including validity and headers.
                pressure
                    .sync_exact(limit - base - backing[1] - backing[2] - 2 * (8 + 1 + 256))
                    .expect("sibling");
            }
            let rows = usize::from(p < 2);
            let batches = run_merge_parts(
                &parts,
                MergePartSlice {
                    batches: &[(
                        u32::try_from(p).expect("p fits u32"),
                        u32::try_from(p + 1).expect("p+1 fits u32"),
                    )],
                    out_part: 0,
                    num_out_parts: 1,
                    grant: &grant,
                    plan: PartitionPlan::with_bits(3),
                    selector_rows: rows,
                },
                &ctx,
                &mut output,
                None,
                |_, _| BorrowedSortVal::I64(None),
                |keys| {
                    Ok(vec![Arc::new(Int64Array::from_iter(
                        keys.iter().map(|k| k.map(u64::cast_signed)),
                    ))])
                },
            )
            .expect("output fits");
            assert_eq!(batches.len(), rows);
            drop(batches);
            assert_eq!(
                pool.reserved(),
                base + pressure.reserved() + backing[p + 1..].iter().sum::<usize>()
            );
        }
    }
    assert_eq!(pool.reserved(), 0);
}

/// Sizing must not build a layout, even when the owner cannot fit one group.
#[test]
fn packed_layout_admission() {
    use crate::oracle::fused::test_support::count_thread_allocations;
    let avg = |proj_col| AggKind::Avg {
        proj_col,
        input_type: DataType::Int32,
        input_nullable: false,
    };
    for aggs in [
        vec![avg(0), avg(1)],
        vec![avg(0), AggKind::CountStar, avg(1)],
    ] {
        let (fit, allocations) =
            count_thread_allocations(|| owner_region_max_groups::<u64>(&aggs, 1, None));
        assert_eq!(fit, None);
        assert_eq!(allocations, 0);
        let rows = 64;
        let layout = aggs.len() * (size_of::<usize>() + size_of::<Option<usize>>());
        let table_bytes = crate::oracle::memory::estimate_flat_tag_table_bytes(rows)
            + rows * (size_of::<u64>() + 3 * size_of::<u64>())
            + layout;
        assert_eq!(
            MergeTable::<u64>::estimate_capacity_bytes(rows, &aggs),
            table_bytes
        );
        let row = aggs.len() * size_of::<AccSlot>();
        let base = row + rows * (size_of::<Option<u64>>() + row);
        let total = base + table_bytes;
        assert_eq!(working_bytes::<u64>(rows, &aggs, None), total);
        for limit in [total - 1, total] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut tracked = TrackedReservation::new("table", &pool);
            let result = MergeTable::<u64>::try_with_capacity(rows, &aggs, &mut tracked, base);
            if limit == total {
                let table = result.expect("exact fit");
                assert_eq!(table.allocated_bytes(), table_bytes);
                assert_eq!(pool.reserved(), total);
            } else {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            drop(tracked);
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Every consumer shares the charge, including a slice held past EOF.
#[test]
fn sliced_output_retains_one_backing_charge() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(3 << 20));
    let output = MemoryConsumer::new("sliced output").register(&pool);
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("c", DataType::Int64, false),
    ]));
    let rows = 131_072;
    let aggs = [AggKind::CountStar];
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &ScatterSpec::build(&aggs),
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &StrStore::new(&[], &[]),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        output_schema: &schema,
        ingest_res: &IngestReservationPool::default(),
    };
    let slots = vec![AccSlot::init(&AggKind::CountStar); rows];
    let mut slices = emit_admitted(Some(&output), &ctx, rows, [], &slots, || {
        let keys = Arc::new(Int64Array::from(vec![1; rows]));
        build_output_batches(
            &schema,
            vec![keys],
            &aggs,
            ctx.mode,
            &slots,
            rows,
            ctx.store,
        )
    })
    .expect("output");
    assert_eq!(slices.len(), 16);
    let bytes = slices[0].get_array_memory_size();
    assert_eq!(pool.reserved(), bytes);
    let last = slices.remove(3);
    drop(slices);
    assert_eq!(pool.reserved(), bytes);
    drop(last);
    assert_eq!(pool.reserved(), 0);
}

/// Reuses one [`MergeScratch`] and one [`MergeTable`] across `partitions`
/// using the single bounded source-run fold merge engine.
fn execute_merge_partitions_for_test<K: GroupKey>(
    partitions: Vec<PartitionInput<K>>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    max_groups: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    tracked.sync_exact(scratch.allocated_bytes())?;
    let mut out = Vec::new();
    for inp in partitions {
        let mut batches = execute_merge_partition_inner(
            inp,
            ctx,
            tracked,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch,
                reusable_table: &mut reusable_table,
                max_groups,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (key_sort_val, decode_keys),
        )?;
        out.append(&mut batches);
    }
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0)?;
    Ok(out)
}

/// Verifies that the bounded source-run fold merge engine reuses one
/// [`MergeTable`] and [`MergeScratch`] across multiple `u128` inline-payload
/// partitions under forced 8-way subdivision, matches unsplit aggregate and
/// Top-K results identically, and releases all pool reservations on normal
/// drop and on OOM.
#[test]
fn source_fold_u128_reuse_aggregate_and_topk_parity() {
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let ingest_res = IngestReservationPool::default();
    let key_field = Arc::new(Field::new("k", DataType::Int64, false));
    let key_cols = vec![(0usize, Arc::clone(&key_field))];
    let mut layout = KeyLayout::FixedU64(
        FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
            .expect("FixedU64 schema"),
    );
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int32,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int32,
            input_nullable: false,
        },
    ];
    let scatter_spec = ScatterSpec::build_with_inline(
        &aggs,
        &[None, Some((-100, 100)), Some((0, 4096))],
        &key_cols,
        &mut layout,
    );
    let inline = scatter_spec
        .inline_payload
        .as_ref()
        .expect("inline payload active");
    let sum_shift = inline.cols[0].fixed_col.bit_offset;
    let avg_shift = inline.cols[1].fixed_col.bit_offset;

    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("cnt", DataType::Int64, false),
        Field::new("s", DataType::Int64, true),
        Field::new("a", DataType::Float64, true),
    ]));
    let KeyLayout::FixedU128(fixed_schema) = &layout else {
        panic!("expected promoted FixedU128 layout");
    };
    let key_sort = |k_opt: Option<u128>, ci: usize| {
        fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
    };
    let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_keys_opt(ks));

    let make_partition = |seed: usize, rows: usize| -> PartitionInput<u128> {
        let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
        for i in 0..rows {
            let key = i64::try_from((seed * 10_000 + i) % 409).expect("key fits i64");
            let s_val = i8::try_from((i + seed) % 21).expect("s_val fits i8") - 10;
            let a_val = u16::try_from(((i * 19) + seed * 7) % 1920).expect("a_val fits u16");
            let packed = u128::from(key.cast_unsigned())
                | (u128::from(s_val.cast_unsigned()) << sum_shift)
                | (u128::from(a_val) << avg_shift);
            sp.keys.push(packed);
        }
        PartitionInput {
            flushed: Vec::new(),
            scattered: vec![sp],
            spills: Vec::new(),
            null_acc: None,
        }
    };

    let collect_map = |batches: &[RecordBatch]| -> BTreeMap<i64, (i64, i64, u64)> {
        let mut map = BTreeMap::new();
        for b in batches {
            let ks = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("k");
            let cs = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt");
            let ss = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            let av = b
                .column(3)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg");
            for r in 0..b.num_rows() {
                assert!(!ss.is_null(r) && !av.is_null(r));
                let prev = map.insert(
                    ks.value(r),
                    (cs.value(r), ss.value(r), av.value(r).to_bits()),
                );
                assert!(prev.is_none(), "duplicate group key in output");
            }
        }
        map
    };

    // 1. Reuse one `MergeTable` and one `MergeScratch` across 3 partitions
    //    with tight `max_groups = 64` forcing 8-way subdivision, verifying
    //    exact parity against unsplit folding.
    let ctx_full = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &output_schema,
        ingest_res: &ingest_res,
    };
    let mut scratch = MergeScratch::new(aggs.len());
    let mut reusable_table = MergeTable::<u128>::new(&aggs);
    let mut tracked = TrackedReservation::new("reuse_subsplit", &pool);
    tracked.sync_exact(scratch.allocated_bytes()).expect("sync");

    let mut table_bytes_after_p0 = 0usize;
    for (p_idx, &(seed, rows)) in [(0usize, 4096usize), (1, 3072), (2, 2048)]
        .iter()
        .enumerate()
    {
        let got = execute_merge_partition_inner(
            make_partition(seed, rows),
            &ctx_full,
            &mut tracked,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch,
                reusable_table: &mut reusable_table,
                max_groups: 64,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("subsplit merge");
        if p_idx == 0 {
            table_bytes_after_p0 = reusable_table.allocated_bytes();
            assert!(table_bytes_after_p0 > 0);
        } else {
            assert!(
                reusable_table.allocated_bytes() >= table_bytes_after_p0,
                "reusable_table must retain allocation across partitions"
            );
        }

        let mut tracked_ref = TrackedReservation::new("unsplit_ref", &pool);
        let expected = execute_merge_partition_with_max_groups(
            make_partition(seed, rows),
            &ctx_full,
            &mut tracked_ref,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit ref");
        drop(tracked_ref);
        assert_eq!(
            collect_map(&got),
            collect_map(&expected),
            "partition {p_idx} aggregate parity mismatch"
        );
    }
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0).expect("sync zero");
    drop(tracked);
    assert_eq!(pool.reserved(), 0);

    // 2. Top-K parity under forced 8-way subdivision.
    let top_k = TopKSpec {
        limit: 10,
        sort_cols: Arc::from([
            TopKSortCol {
                output_col: 1,
                descending: true,
                nulls_first: false,
            },
            TopKSortCol {
                output_col: 0,
                descending: false,
                nulls_first: false,
            },
        ]),
    };
    let ctx_topk = MergeContext {
        top_k: Some(&top_k),
        ..ctx_full
    };
    let mut tracked_tk_unsplit = TrackedReservation::new("tk_unsplit", &pool);
    let tk_unsplit = execute_merge_partition_with_max_groups(
        make_partition(7, 4096),
        &ctx_topk,
        &mut tracked_tk_unsplit,
        usize::MAX,
        &key_sort,
        &decode_keys,
    )
    .expect("unsplit topk");
    drop(tracked_tk_unsplit);

    let mut tracked_tk_split = TrackedReservation::new("tk_split", &pool);
    let tk_split = execute_merge_partition_with_max_groups(
        make_partition(7, 4096),
        &ctx_topk,
        &mut tracked_tk_split,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("subsplit topk");
    drop(tracked_tk_split);
    assert_eq!(collect_map(&tk_split), collect_map(&tk_unsplit));
    assert_eq!(pool.reserved(), 0);

    let huge = TopKSpec {
        limit: 1_000_000,
        sort_cols: top_k.sort_cols.clone(),
    };
    let small_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut single = TrackedReservation::new("one winner", &small_pool);
    let one = execute_merge_partition_with_max_groups(
        make_partition(0, 1),
        &MergeContext {
            top_k: Some(&huge),
            ..ctx_full
        },
        &mut single,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("a single row fits regardless of LIMIT");
    assert_eq!(collect_map(&one).len(), 1);
    drop(single);
    assert_eq!(small_pool.reserved(), 0);

    // More winners than a leaf can hold, with a single selector across all leaves.
    let large = TopKSpec {
        limit: 1025,
        sort_cols: top_k.sort_cols.clone(),
    };
    let bytes = super::working_bytes::<u128>(64, &aggs, Some(&large));
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
    let mut charge = TrackedReservation::new("recursive winners", &tight);
    let mut input = make_partition(0, 4096);
    for (id, key) in input.scattered[0].keys.iter_mut().enumerate() {
        *key = (*key & !u128::from(u64::MAX)) | id as u128;
    }
    let winners = execute_merge_partition_with_max_groups(
        input,
        &MergeContext {
            top_k: Some(&large),
            ..ctx_full
        },
        &mut charge,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("the fitted table and 1025 winners fit");
    assert_eq!(
        collect_map(&winners).into_keys().collect::<Vec<_>>(),
        (0..1025).collect::<Vec<_>>()
    );
    drop(charge);
    assert_eq!(tight.reserved(), 0);

    // 3. Tight MemoryPool OOM during bounded fold must return
    //    ResourcesExhausted and leave `tight_pool.reserved() == 0`.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut tracked_oom = TrackedReservation::new("oom_subsplit", &tight_pool);
    let err = execute_merge_partition_with_max_groups(
        make_partition(3, 4096),
        &ctx_full,
        &mut tracked_oom,
        64,
        &key_sort,
        &decode_keys,
    );
    assert!(
        matches!(err, Err(DataFusionError::ResourcesExhausted(_))),
        "expected ResourcesExhausted on tight pool, got {err:?}"
    );
    drop(tracked_oom);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies bounded source-run fold parity across multiple subdivision caps
/// and multi-partition [`MergeTable`] reuse for `u128` inline-payload
/// (`COUNT`, `SUM`, `AVG`) riders (including mixed flushed + scattered
/// chunks), asserting exact parity and `pool.reserved() == 0`.
#[test]
fn source_fold_u128_riders_parity_and_pool_release() {
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let ingest_res = IngestReservationPool::default();
    let key_field = Arc::new(Field::new("k", DataType::Int64, false));
    let key_cols = vec![(0usize, Arc::clone(&key_field))];
    let mut layout = KeyLayout::FixedU64(
        FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
            .expect("FixedU64 schema"),
    );
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int32,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int32,
            input_nullable: false,
        },
    ];
    let scatter_spec = ScatterSpec::build_with_inline(
        &aggs,
        &[None, Some((-100, 100)), Some((0, 4096))],
        &key_cols,
        &mut layout,
    );
    let inline = scatter_spec
        .inline_payload
        .as_ref()
        .expect("inline payload active");
    let sum_shift = inline.cols[0].fixed_col.bit_offset;
    let avg_shift = inline.cols[1].fixed_col.bit_offset;

    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("cnt", DataType::Int64, false),
        Field::new("s", DataType::Int64, true),
        Field::new("a", DataType::Float64, true),
    ]));
    let KeyLayout::FixedU128(fixed_schema) = &layout else {
        panic!("expected promoted FixedU128 layout");
    };
    let key_sort = |k_opt: Option<u128>, ci: usize| {
        fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
    };
    let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_keys_opt(ks));

    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &output_schema,
        ingest_res: &ingest_res,
    };

    let make_mixed_input = |rows: usize, seed: usize| -> PartitionInput<u128> {
        let mut sp1 = PartitionScatter::<u128>::new(&scatter_spec);
        let mut sp2 = PartitionScatter::<u128>::new(&scatter_spec);
        for i in 0..rows {
            let key = i64::try_from((i * 13 + seed * 17) % 1021).expect("fits i64");
            let s_val = i8::try_from((i + seed) % 19).expect("fits i8") - 9;
            let a_val = u16::try_from((i * 23 + seed * 5) % 2048).expect("fits u16");
            let packed = u128::from(key.cast_unsigned())
                | (u128::from(s_val.cast_unsigned()) << sum_shift)
                | (u128::from(a_val) << avg_shift);
            if i % 2 == 0 {
                sp1.keys.push(packed);
            } else {
                sp2.keys.push(packed);
            }
        }
        let mut fl = FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
            depot: None,
        };
        for g in 0_i64..64 {
            fl.keys.push(u128::from(g.cast_unsigned()));
            fl.accs.push(AccSlot { lo: 3, hi: 0 });
            fl.accs.push(AccSlot {
                lo: (g - 20).cast_unsigned(),
                hi: 1,
            });
            fl.accs.push(AccSlot {
                lo: ((g as f64) * 3.0).to_bits(),
                hi: 3,
            });
        }
        PartitionInput {
            flushed: vec![fl],
            scattered: vec![sp1, sp2],
            spills: Vec::new(),
            null_acc: None,
        }
    };

    let collect_map = |batches: &[RecordBatch]| -> BTreeMap<i64, (i64, i64, u64)> {
        let mut map = BTreeMap::new();
        for b in batches {
            let ks = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("k");
            let cs = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt");
            let ss = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            let av = b
                .column(3)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg");
            for r in 0..b.num_rows() {
                let prev = map.insert(
                    ks.value(r),
                    (cs.value(r), ss.value(r), av.value(r).to_bits()),
                );
                assert!(prev.is_none(), "duplicate group key in output");
            }
        }
        map
    };

    let mut tracked_unsplit = TrackedReservation::new("unsplit", &pool);
    let unsplit = execute_merge_partition_with_max_groups(
        make_mixed_input(3000, 1),
        &ctx,
        &mut tracked_unsplit,
        usize::MAX,
        &key_sort,
        &decode_keys,
    )
    .expect("unsplit");
    drop(tracked_unsplit);
    let expected = collect_map(&unsplit);

    for (label, max_groups) in [("subsplit_64", 64usize), ("subsplit_256", 256)] {
        let mut tracked = TrackedReservation::new(label, &pool);
        let out = execute_merge_partition_with_max_groups(
            make_mixed_input(3000, 1),
            &ctx,
            &mut tracked,
            max_groups,
            &key_sort,
            &decode_keys,
        )
        .expect(label);
        drop(tracked);
        assert_eq!(collect_map(&out), expected, "{label} parity mismatch");
    }

    // Reuse one MergeTable + MergeScratch across two partitions where the
    // second partition grows past the first.
    let mut scratch = MergeScratch::new(aggs.len());
    let mut table = MergeTable::<u128>::new(&aggs);
    let mut tracked_reuse = TrackedReservation::new("reuse_grow", &pool);
    let p1 = execute_merge_partition_inner(
        make_mixed_input(1000, 2),
        &ctx,
        &mut tracked_reuse,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch,
            reusable_table: &mut table,
            max_groups: 128,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: None,
        },
        (&key_sort, &decode_keys),
    )
    .expect("p1");
    let p2 = execute_merge_partition_inner(
        make_mixed_input(3000, 1),
        &ctx,
        &mut tracked_reuse,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch,
            reusable_table: &mut table,
            max_groups: 128,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: None,
        },
        (&key_sort, &decode_keys),
    )
    .expect("p2");
    assert_eq!(collect_map(&p2), expected);
    assert!(!p1.is_empty());
    drop(table);
    drop(scratch);
    drop(tracked_reuse);
    assert_eq!(pool.reserved(), 0);
}

/// Synthetic non-cheap [`GroupKey`] (`CHEAP_REHASH == false`) verifying
/// [`MergeTable`] carries hashes when rehash is expensive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NonCheapKey(u64);

impl GroupKey for NonCheapKey {
    const STORES_HASH: bool = true;
    const CHEAP_REHASH: bool = false;
    const ZERO: Self = Self(0);

    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        crate::oracle::vortex_engine::german_str::mix_u64(self.0)
    }

    fn try_eq_key(
        self,
        other: Self,
        _store: &StrStore<'_>,
        _scratch: &mut crate::oracle::vortex_engine::german_str::StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        Ok(self.0 == other.0)
    }

    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }

    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.0.to_le_bytes())
    }

    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 8];
        inp.read_exact(&mut buf)?;
        Ok(Self(u64::from_le_bytes(buf)))
    }
}

/// Verifies that `MergeTable<u128>` keeps `hashes.capacity() == 0` under
/// bounded source-run folding while `MergeTable<NonCheapKey>`
/// (`CHEAP_REHASH == false`) carries exact hashes across flushed + scattered
/// source-run folds and releases all memory reservations.
#[test]
fn cheap_rehash_skips_hash_buffers_while_non_cheap_carries_hashes() {
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let ingest_res = IngestReservationPool::default();
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("cnt", DataType::Int64, false),
    ]));
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &output_schema,
        ingest_res: &ingest_res,
    };

    // 1. Cheap-rehash `u128`: zero hash allocations in `MergeTable`.
    let mut sp_u128 = PartitionScatter::<u128>::new(&scatter_spec);
    for i in 0..1500usize {
        sp_u128.keys.push((i as u128) % 257);
    }
    let mut fl_u128 = FlushedPart {
        keys: Vec::new(),
        accs: Vec::new(),
        depot: None,
    };
    for g in 0u128..64 {
        fl_u128.keys.push(g);
        fl_u128.accs.push(AccSlot { lo: 2, hi: 0 });
    }
    let mut scratch_u128 = MergeScratch::new(aggs.len());
    let mut table_u128 = MergeTable::<u128>::new(&aggs);
    let mut tracked_u128 = TrackedReservation::new("cheap_u128", &pool);
    let batches_u128 = execute_merge_partition_inner(
        PartitionInput {
            flushed: vec![fl_u128],
            scattered: vec![sp_u128],
            spills: Vec::new(),
            null_acc: None,
        },
        &ctx,
        &mut tracked_u128,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch_u128,
            reusable_table: &mut table_u128,
            max_groups: 512,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: None,
        },
        (
            &|k_opt: Option<u128>, _| {
                BorrowedSortVal::I64(k_opt.map(|v| i64::try_from(v).expect("fits")))
            },
            &|ks: &[Option<u128>]| {
                let arr = Int64Array::from_iter_values(
                    ks.iter()
                        .map(|v| i64::try_from(v.expect("non-null")).expect("fits")),
                );
                Ok(vec![Arc::new(arr) as ArrayRef])
            },
        ),
    )
    .expect("u128 source-run fold");
    assert_eq!(table_u128.hashes.capacity(), 0);
    assert_eq!(table_u128.keys.len(), 257);
    assert_eq!(
        batches_u128
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        257
    );
    drop(table_u128);
    drop(scratch_u128);
    drop(tracked_u128);
    assert_eq!(pool.reserved(), 0);

    // 2. Non-cheap key (`CHEAP_REHASH == false`): carries exact hashes in `MergeTable`.
    let mut sp_nc = PartitionScatter::<NonCheapKey>::new(&scatter_spec);
    for i in 0u64..1500 {
        sp_nc.keys.push(NonCheapKey(i % 257));
    }
    let mut fl_nc = FlushedPart {
        keys: Vec::new(),
        accs: Vec::new(),
        depot: None,
    };
    for g in 0u64..64 {
        fl_nc.keys.push(NonCheapKey(g));
        fl_nc.accs.push(AccSlot { lo: 2, hi: 0 });
    }
    let mut scratch_nc = MergeScratch::new(aggs.len());
    let mut table_nc = MergeTable::<NonCheapKey>::new(&aggs);
    let mut tracked_nc = TrackedReservation::new("non_cheap", &pool);
    let batches_nc = execute_merge_partition_inner(
        PartitionInput {
            flushed: vec![fl_nc],
            scattered: vec![sp_nc],
            spills: Vec::new(),
            null_acc: None,
        },
        &ctx,
        &mut tracked_nc,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch_nc,
            reusable_table: &mut table_nc,
            max_groups: 512,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: None,
        },
        (
            &|k_opt: Option<NonCheapKey>, _| {
                BorrowedSortVal::I64(k_opt.map(|v| i64::try_from(v.0).expect("fits")))
            },
            &|ks: &[Option<NonCheapKey>]| {
                let arr = Int64Array::from_iter_values(
                    ks.iter()
                        .map(|v| i64::try_from(v.expect("non-null").0).expect("fits")),
                );
                Ok(vec![Arc::new(arr) as ArrayRef])
            },
        ),
    )
    .expect("non-cheap source-run fold");
    assert_eq!(table_nc.keys.len(), 257);
    assert_eq!(table_nc.hashes.len(), 257);
    for (&k, &h) in table_nc.keys.iter().zip(table_nc.hashes.iter()) {
        assert_eq!(h, k.hash_key(&store, &hasher));
    }
    assert_eq!(
        batches_nc.iter().map(RecordBatch::num_rows).sum::<usize>(),
        257
    );
    drop(table_nc);
    drop(scratch_nc);
    drop(tracked_nc);
    assert_eq!(pool.reserved(), 0);
}

/// Wave R2 realistic-scale regression test for carried-hash
/// [`CompactFixed64StrKey`] and single-engine source-run merge:
/// - verifies `size_of::<CompactFixed64StrKey>() <= 32` and `CHEAP_REHASH == true`;
/// - exercises both flat (`VarBinViewArray`) and front-coded
///   (`RetainedFlatDict`) dictionary ingest-to-merge paths with raw non-RLE
///   out-of-line strings;
/// - verifies `merge_string_bytes_hashed == 0`, `source_hash_scratch_bytes == 0`,
///   exact histogram/copy/output record visit counts, `destination_key_and_hash_bytes <= 32 * N`,
///   and `0` warm scratch alloc/realloc calls and bytes across ascending,
///   descending, and alternating partition sizes;
/// - verifies exact byte-level collision equality under forced 64-bit hash collisions.
#[test]
fn test_wave_r2_compact_fixed64_carried_hash_zero_rehash_budget() {
    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::german_str::{
        BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
        StrStore,
    };
    use crate::oracle::vortex_engine::ingest::{
        FixedPlusStrLane, SegmentScratchBufs, WorkerState,
    };
    use crate::oracle::vortex_engine::key_layout::{
        CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
    };
    use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
    use crate::oracle::vortex_engine::partitions::{
        PartitionInput, PartitionScatter, merge_scatter_metrics_snapshot,
        reset_merge_scatter_metrics,
    };
    use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
    use crate::oracle::vortex_engine::vector::{
        DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
    };
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
        RetainedFlatDict, varbin_array_from_retained_flat_dict,
    };
    use wyrd_spec::DataTenantId;

    // 1. Key layout & carried-hash invariants.
    const { assert!(size_of::<CompactFixed64StrKey>() <= 32) };
    const { assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>()) };
    assert_eq!(size_of::<CompactFixed64StrKey>(), 32);
    const {
        assert!(
            <CompactFixed64StrKey as GroupKey>::CHEAP_REHASH,
            "CompactFixed64StrKey must advertise CHEAP_REHASH == true"
        );
    };
    const {
        assert!(
            !<CompactFixed64StrKey as GroupKey>::STORES_HASH,
            "CompactFixed64StrKey carries its hash inline and must set STORES_HASH == false"
        );
    };

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    // Build 256 long (>12 B) distinct dictionary strings so every non-empty
    // string is an out-of-line dictionary reference rather than inline.
    let dict_strings: Vec<String> = (0..256usize)
        .map(|i| format!("wyrd_carried_hash_search_phrase_entry_{i:04}"))
        .collect();

    // 2. Full ingest -> source-run merge for BOTH flat (`VarBinViewArray`)
    //    and front-coded (`RetainedFlatDict`) dictionary representations.
    let key_cols = vec![
        (
            0usize,
            Arc::new(Field::new("user_id", DataType::Int64, false)),
        ),
        (
            1usize,
            Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
        ),
    ];
    let layout = KeyLayout::choose(&key_cols);
    let KeyLayout::FixedPlusStr(fps_schema) = &layout else {
        panic!("expected FixedPlusStr layout");
    };
    assert!(fps_schema.is_narrow_fixed());

    let flat_varbin_dict =
        VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();

    let mut flat_bytes = Vec::new();
    let mut flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
    flat_offsets.push(0u32);
    for s in &dict_strings {
        flat_bytes.extend_from_slice(s.as_bytes());
        flat_offsets.push(u32::try_from(flat_bytes.len()).expect("offsets fit u32"));
    }
    let flat_dict = FlatDict {
        offsets: Buffer::from(flat_offsets),
        bytes: flat_bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let flat_dict_key = FlatDictKey {
        tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
        object: ObjectIdentity::from_path("test/wave_r2_front_coded.vortex", None),
        col_id: 1,
        dict_slice_id: 0,
    };
    let CacheOutcome::Cached(cached_flat) = file_cache
        .get_or_insert_flat_dict(flat_dict_key, flat_dict.retained_bytes(), || {
            Ok::<_, ()>(flat_dict)
        })
        .expect("cache admits flat dict")
    else {
        panic!("expected cached FlatDict");
    };
    let front_coded_retained_dict = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(cached_flat),
        DType::Utf8(Nullability::NonNullable),
    );

    for (dict_label, dict_values) in [
        ("flat_varbinview", flat_varbin_dict),
        ("front_coded_retained", front_coded_retained_dict),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
        let mut ws =
            WorkerState::new_with_pool(&layout, &aggs, &scatter_spec, None, Some(&pool));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut local_dicts = Vec::new();
        let mut arena = StrArena::new();
        let mut dict_cache = DictValuesCache::default();
        let mut vx_ctx =
            vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let mut bufs = SegmentScratchBufs::default();

        let seg_len = 16_384usize;
        let num_segs = 4usize;
        let total_ingest_rows = seg_len * num_segs;
        {
            let mut scratch = WorkerScratch {
                shared_dicts: &shared_dicts,
                local_dicts: &mut local_dicts,
                arena: &mut arena,
                hasher: &hasher,
                dict_cache: &mut dict_cache,
                shared_eval: None,
                ctx: &mut vx_ctx,
            };
            for seg_idx in 0..num_segs {
                let mut uids = Vec::with_capacity(seg_len);
                let mut codes = Vec::with_capacity(seg_len);
                for r in 0..seg_len {
                    let g = seg_idx * seg_len + r;
                    // Distinct adjacent keys -> raw non-RLE stream.
                    uids.push(i64::try_from(g).expect("fits i64"));
                    codes.push(u32::try_from((g * 37) % dict_strings.len()).expect("fits u32"));
                }
                let seg = DecodedSegment {
                    columns: vec![
                        VortexColumn::Primitive {
                            array: PrimitiveArray::new(
                                Buffer::from(uids),
                                Validity::NonNullable,
                            ),
                            validity: Mask::new_true(seg_len),
                            offset: 0,
                            len: seg_len,
                        },
                        VortexColumn::Dict {
                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                Buffer::from(codes),
                                Validity::NonNullable,
                            )),
                            codes_validity: Mask::new_true(seg_len),
                            values: dict_values.clone(),
                            compacted: None,
                            offset: 0,
                            len: seg_len,
                        },
                    ],
                    len: seg_len,
                };
                ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("ingest segment");
            }
        }

        let mut finished = match ws {
            WorkerState::FixedPlusStr(fps) => match fps.lane {
                FixedPlusStrLane::U64 { main, .. } => main.finish(0, &aggs).expect("finish"),
                FixedPlusStrLane::U128 { .. } => panic!("expected compact U64 lane"),
            },
            _ => panic!("expected FixedPlusStr worker state"),
        };
        let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
        let worker_arenas = vec![arena.into_vec()];
        let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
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
        let num_parts = finished.flushed.len();
        let part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..num_parts)
            .map(|p| PartitionInput {
                flushed: std::mem::take(&mut finished.flushed[p]),
                scattered: std::mem::take(&mut finished.scattered[p]),
                ..Default::default()
            })
            .collect();

        reset_merge_scatter_metrics();
        let mut tracked = TrackedReservation::new("wave_r2_dict_merge", &pool);
        let batches = execute_merge_partitions_for_test(
            part_inputs,
            &ctx,
            &mut tracked,
            owner_region_max_groups::<CompactFixed64StrKey>(
                ctx.aggs,
                OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                None,
            )
            .expect("pool fits"),
            &|k_opt, ci| {
                let k = k_opt.expect("non-null");
                match fps_schema.output_order[ci] {
                    FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                        .fixed_schema
                        .borrowed_sort_val(u128::from(k.fixed), fi),
                    FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                }
            },
            &|ks| {
                let fk: Vec<u128> = ks
                    .iter()
                    .map(|k| u128::from(k.expect("non-null").fixed))
                    .collect();
                let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                fps_schema.decode_keys(&fk, &sk, &store)
            },
        )
        .expect("source-run fold merge");
        let snap = merge_scatter_metrics_snapshot();
        assert_eq!(
            snap.merge_string_bytes_hashed, 0,
            "{dict_label}: merge must hash 0 string bytes"
        );
        assert!(
            snap.direct_source_fold_passes > 0,
            "{dict_label}: must exercise bounded source-run fold"
        );

        let merged_rows: i64 = batches
            .iter()
            .map(|b| {
                b.column(2)
                    .as_any()
                    .downcast_ref::<arrow::array::Int64Array>()
                    .expect("count col")
                    .values()
                    .iter()
                    .sum::<i64>()
            })
            .sum();
        assert_eq!(
            usize::try_from(merged_rows).expect("non-negative"),
            total_ingest_rows,
            "{dict_label}: exact row conservation"
        );
        drop(tracked);
        drop(finished);
        drop(local_dicts);
        drop(frozen_dicts);
        assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
    }

    // 4. Forced 64-bit hash collision equality preservation.
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let mut arena = StrArena::new();
        let gs_a = GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
        let gs_b = GermanStr::from_bytes_in_arena(b"collision_string_bravo_67890", &mut arena);
        let gs_a_dup =
            GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
        let worker_arenas = vec![arena.into_vec()];
        let store = StrStore::new(&[], &worker_arenas);

        let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
        let k_a = CompactFixed64StrKey::new(42, gs_a, forced_hash);
        let k_b = CompactFixed64StrKey::new(42, gs_b, forced_hash);
        let k_a_dup = CompactFixed64StrKey::new(42, gs_a_dup, forced_hash);
        let k_diff_hash = CompactFixed64StrKey::new(42, gs_a, forced_hash ^ 1);

        assert_eq!(
            k_a.hash_key(&store, &hasher),
            k_b.hash_key(&store, &hasher),
            "forced collision keys must produce identical 64-bit hash_key"
        );
        let mut cmp_scratch =
            crate::oracle::vortex_engine::german_str::StrComparisonScratch::default();
        assert!(
            !k_a.try_eq_key(k_b, &store, &mut cmp_scratch).expect("eq"),
            "exact byte-level equality must distinguish colliding strings"
        );
        assert!(
            k_a.try_eq_key(k_a_dup, &store, &mut cmp_scratch)
                .expect("eq"),
            "identical strings at distinct arena offsets with same hash must compare equal"
        );
        assert!(
            !k_a.try_eq_key(k_diff_hash, &store, &mut cmp_scratch)
                .expect("eq"),
            "cached-hash fast-reject must reject differing str_hash"
        );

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
        let mut sp = PartitionScatter::<CompactFixed64StrKey>::new(&scatter_spec);
        sp.keys.extend_from_slice(&[k_a, k_b, k_a_dup, k_b, k_a]);
        let mut tracked = TrackedReservation::new("wave_r2_collision", &pool);

        reset_merge_scatter_metrics();
        let batches = execute_merge_partition_with_max_groups(
            PartitionInput {
                flushed: Vec::new(),
                scattered: vec![sp],
                spills: Vec::new(),
                null_acc: None,
            },
            &ctx,
            &mut tracked,
            64,
            &|k_opt, ci| {
                let k = k_opt.expect("non-null");
                match fps_schema.output_order[ci] {
                    FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                        .fixed_schema
                        .borrowed_sort_val(u128::from(k.fixed), fi),
                    FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                }
            },
            &|ks| {
                let fk: Vec<u128> = ks
                    .iter()
                    .map(|k| u128::from(k.expect("non-null").fixed))
                    .collect();
                let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                fps_schema.decode_keys(&fk, &sk, &store)
            },
        )
        .expect("collision source-run fold");
        let mut counts: Vec<u64> = Vec::new();
        for b in &batches {
            let c_col = b
                .column(2)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("count col");
            for r in 0..b.num_rows() {
                counts.push(u64::try_from(c_col.value(r)).expect("non-negative"));
            }
        }
        let distinct_groups = counts.len();
        counts.sort_unstable();
        assert_eq!(
            distinct_groups, 2,
            "forced hash collision must keep k_a and k_b as 2 distinct groups"
        );
        assert_eq!(
            counts,
            vec![2, 3],
            "k_b must have count 2 and k_a + k_a_dup must merge to count 3"
        );
        let snap = merge_scatter_metrics_snapshot();
        assert_eq!(snap.merge_string_bytes_hashed, 0);

        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }

    // 6. Full N = 1,048,576 raw non-RLE Composite matrix covering:
    //    - real dictionary ingest (`WorkerState::ingest_segment`) for BOTH
    //      flat (`VarBinViewArray`) and front-coded (`RetainedFlatDict`) dicts,
    //    - both fixed widths (`u64` 32B carried-hash flat-slab lane and
    //      `u128` 48B wide radix-scatter lane, never bypassing scatter),
    //    - worker counts `{1, 4}` across real threads.
    {
        const MATRIX_N: usize = 1_048_576;
        const SEG_LEN: usize = 16_384;

        let wide_key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, true)),
            ),
            (
                1usize,
                Arc::new(Field::new("region_id", DataType::Int32, false)),
            ),
            (
                2usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let wide_layout = KeyLayout::choose(&wide_key_cols);
        let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
            panic!("expected wide FixedPlusStr layout");
        };
        assert!(
            !wide_fps_schema.is_narrow_fixed(),
            "nullable Int64 + Int32 + Utf8 (>64 bits) must select wide u128 FixedPlusStr lane"
        );
        let wide_output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, true),
            Field::new("region_id", DataType::Int32, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));

        let matrix_flat_dict =
            VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str))
                .into_array();
        let mut m_flat_bytes = Vec::new();
        let mut m_flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
        m_flat_offsets.push(0u32);
        for s in &dict_strings {
            m_flat_bytes.extend_from_slice(s.as_bytes());
            m_flat_offsets.push(u32::try_from(m_flat_bytes.len()).expect("offsets fit u32"));
        }
        let m_flat = FlatDict {
            offsets: Buffer::from(m_flat_offsets),
            bytes: m_flat_bytes,
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        };
        let m_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
        let m_key = FlatDictKey {
            tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
            object: ObjectIdentity::from_path("test/wave_r2_matrix_front_coded.vortex", None),
            col_id: 2,
            dict_slice_id: 0,
        };
        let CacheOutcome::Cached(m_cached) = m_cache
            .get_or_insert_flat_dict(m_key, m_flat.retained_bytes(), || Ok::<_, ()>(m_flat))
            .expect("cache admits matrix flat dict")
        else {
            panic!("expected cached FlatDict");
        };
        let matrix_front_coded_dict = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(m_cached),
            DType::Utf8(Nullability::NonNullable),
        );

        // 6a. Narrow `u64` (`CompactFixed64StrKey`) 1,048,576-row dictionary
        //     ingest -> source-run merge across flat & front-coded dicts
        //     and workers `{1, 4}`.
        for (dict_label, dict_values, workers) in [
            ("u64_flat_w1", matrix_flat_dict.clone(), 1usize),
            ("u64_flat_w4", matrix_flat_dict.clone(), 4usize),
            (
                "u64_front_coded_w1",
                matrix_front_coded_dict.clone(),
                1usize,
            ),
            (
                "u64_front_coded_w4",
                matrix_front_coded_dict.clone(),
                4usize,
            ),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let total_segs = MATRIX_N / SEG_LEN;
            let segs_per_worker = total_segs / workers;

            let worker_results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let shared_dicts_ref = &shared_dicts;
                    let layout_ref = &layout;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let dict_vals = dict_values.clone();
                    let dict_len = dict_strings.len();
                    handles.push(scope.spawn(move || {
                        let mut ws = WorkerState::new_with_pool(
                            layout_ref,
                            aggs_ref,
                            scatter_spec_ref,
                            None,
                            Some(&pool),
                        );
                        let mut local_dicts = Vec::new();
                        let mut arena = StrArena::new();
                        let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let mut dict_cache = DictValuesCache::default();
                        let mut vx_ctx = vortex::array::ExecutionCtx::new(
                            vortex::session::VortexSession::empty(),
                        );
                        let mut bufs = SegmentScratchBufs::default();
                        {
                            let mut scratch = WorkerScratch {
                                shared_dicts: shared_dicts_ref,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &worker_hasher,
                                dict_cache: &mut dict_cache,
                                shared_eval: None,
                                ctx: &mut vx_ctx,
                            };
                            for ls in 0..segs_per_worker {
                                let seg_idx = w * segs_per_worker + ls;
                                let base_row = seg_idx * SEG_LEN;
                                let mut uids = Vec::with_capacity(SEG_LEN);
                                let mut codes = Vec::with_capacity(SEG_LEN);
                                for r in 0..SEG_LEN {
                                    let g = base_row + r;
                                    uids.push(i64::try_from(g).expect("fits i64"));
                                    codes
                                        .push(u32::try_from((g * 37) % dict_len).expect("u32"));
                                }
                                let seg = DecodedSegment {
                                    columns: vec![
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(uids),
                                                Validity::NonNullable,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Dict {
                                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                                Buffer::from(codes),
                                                Validity::NonNullable,
                                            )),
                                            codes_validity: Mask::new_true(SEG_LEN),
                                            values: dict_vals.clone(),
                                            compacted: None,
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                    ],
                                    len: SEG_LEN,
                                };
                                ws.ingest_segment(
                                    &seg,
                                    aggs_ref,
                                    scatter_spec_ref,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .expect("u64 1M dict ingest");
                            }
                        }
                        ws.flush_l2();
                        let finished = match ws {
                            WorkerState::FixedPlusStr(fps) => match fps.lane {
                                FixedPlusStrLane::U64 { main, .. } => main
                                    .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                    .expect("finish"),
                                FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                            },
                            _ => panic!("expected FixedPlusStr"),
                        };
                        (finished, arena.into_vec())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("u64 ingest worker join"))
                    .collect()
            });

            let num_parts = worker_results[0].0.flushed.len();
            let mut part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> =
                (0..num_parts).map(|_| PartitionInput::default()).collect();
            let mut worker_arenas = Vec::with_capacity(workers);
            for (mut finished, arena_vec) in worker_results {
                worker_arenas.push(arena_vec);
                for (p, inp) in part_inputs.iter_mut().enumerate() {
                    inp.flushed.append(&mut finished.flushed[p]);
                    inp.scattered.append(&mut finished.scattered[p]);
                }
            }
            let frozen_dicts = shared_dicts.freeze().expect("freeze u64 dicts");
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::default();
            let part_slots: Vec<Mutex<Option<PartitionInput<CompactFixed64StrKey>>>> =
                part_inputs
                    .into_iter()
                    .map(|p| Mutex::new(Some(p)))
                    .collect();
            let parts_per_worker = num_parts / workers;

            reset_merge_scatter_metrics();
            let merged_rows: i64 = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let store_ref = &store;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let output_schema_ref = &output_schema;
                    let ingest_res_ref = &ingest_res;
                    let part_slots_ref = &part_slots;
                    handles.push(scope.spawn(move || {
                        let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let ctx = MergeContext {
                            aggs: aggs_ref,
                            scatter_spec: scatter_spec_ref,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            num_key_cols: 2,
                            arrow_rows: false,
                            store: store_ref,
                            hasher: &merge_hasher,
                            output_schema: output_schema_ref,
                            ingest_res: ingest_res_ref,
                        };
                        let mut scratch = MergeScratch::new(aggs_ref.len());
                        let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                        let mut tracked = TrackedReservation::new(
                            format!("wave_r2_{dict_label}_m{w}"),
                            &pool,
                        );
                        let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                            ctx.aggs,
                            OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                            None,
                        )
                        .expect("pool fits");
                        let mut local_rows = 0i64;
                        for lp in 0..parts_per_worker {
                            let p = w * parts_per_worker + lp;
                            let inp = part_slots_ref[p]
                                .lock()
                                .expect("slot lock")
                                .take()
                                .expect("partition present");
                            let batches = execute_merge_partition_inner(
                                inp,
                                &ctx,
                                &mut tracked,
                                MergeWorkerState {
                                    output: None,
                                    scratch: &mut scratch,
                                    reusable_table: &mut table,
                                    max_groups,
                                    radix_shift: PartitionPlan::default_plan().radix_shift(),
                                    cancel: None,
                                },
                                (
                                    &|k_opt, ci| {
                                        let k = k_opt.expect("non-null");
                                        match fps_schema.output_order[ci] {
                                            FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                                                .fixed_schema
                                                .borrowed_sort_val(u128::from(k.fixed), fi),
                                            FixedPlusStrOutputSlot::Str => {
                                                BorrowedSortVal::German(k.str)
                                            }
                                        }
                                    },
                                    &|ks| {
                                        let fk: Vec<u128> = ks
                                            .iter()
                                            .map(|k| u128::from(k.expect("non-null").fixed))
                                            .collect();
                                        let sk: Vec<GermanStr> = ks
                                            .iter()
                                            .map(|k| k.expect("non-null").str)
                                            .collect();
                                        fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                ),
                            )
                            .expect("u64 1M source-run fold merge");
                            assert_eq!(table.hashes.capacity(), 0);
                            for b in &batches {
                                local_rows += b
                                    .column(2)
                                    .as_any()
                                    .downcast_ref::<arrow::array::Int64Array>()
                                    .expect("count col")
                                    .values()
                                    .iter()
                                    .sum::<i64>();
                            }
                        }
                        drop(table);
                        drop(scratch);
                        drop(tracked);
                        local_rows
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("u64 merge worker join"))
                    .sum()
            });

            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                usize::try_from(merged_rows).expect("fits"),
                MATRIX_N,
                "{dict_label}: exact 1,048,576 row conservation"
            );
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{dict_label}: merge_string_bytes_hashed must be 0 at N=1,048,576"
            );
            assert!(
                snap.direct_source_fold_passes > 0,
                "{dict_label}: must complete direct source-run fold passes"
            );
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
        }

        // 6b. Wide `u128` (`(u128, HashedGermanStr)`) 1,048,576-row dictionary
        //     ingest -> radix scatter merge (`direct = 0`, exercising real
        //     64-way radix scatter) across flat & front-coded dicts and
        //     workers `{1, 4}`.
        for (dict_label, dict_values, workers) in [
            ("u128_flat_w1", matrix_flat_dict.clone(), 1usize),
            ("u128_flat_w4", matrix_flat_dict, 4usize),
            (
                "u128_front_coded_w1",
                matrix_front_coded_dict.clone(),
                1usize,
            ),
            ("u128_front_coded_w4", matrix_front_coded_dict, 4usize),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let total_segs = MATRIX_N / SEG_LEN;
            let segs_per_worker = total_segs / workers;

            let worker_results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let shared_dicts_ref = &shared_dicts;
                    let layout_ref = &wide_layout;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let dict_vals = dict_values.clone();
                    let dict_len = dict_strings.len();
                    handles.push(scope.spawn(move || {
                        let mut ws = WorkerState::new_with_pool(
                            layout_ref,
                            aggs_ref,
                            scatter_spec_ref,
                            None,
                            Some(&pool),
                        );
                        let mut local_dicts = Vec::new();
                        let mut arena = StrArena::new();
                        let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let mut dict_cache = DictValuesCache::default();
                        let mut vx_ctx = vortex::array::ExecutionCtx::new(
                            vortex::session::VortexSession::empty(),
                        );
                        let mut bufs = SegmentScratchBufs::default();
                        {
                            let mut scratch = WorkerScratch {
                                shared_dicts: shared_dicts_ref,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &worker_hasher,
                                dict_cache: &mut dict_cache,
                                shared_eval: None,
                                ctx: &mut vx_ctx,
                            };
                            for ls in 0..segs_per_worker {
                                let seg_idx = w * segs_per_worker + ls;
                                let base_row = seg_idx * SEG_LEN;
                                let mut uids = Vec::with_capacity(SEG_LEN);
                                let mut regions = Vec::with_capacity(SEG_LEN);
                                let mut codes = Vec::with_capacity(SEG_LEN);
                                for r in 0..SEG_LEN {
                                    let g = base_row + r;
                                    uids.push(i64::try_from(g).expect("fits i64"));
                                    regions.push(i32::try_from(g % 1024).expect("fits i32"));
                                    codes
                                        .push(u32::try_from((g * 37) % dict_len).expect("u32"));
                                }
                                let seg = DecodedSegment {
                                    columns: vec![
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(uids),
                                                Validity::AllValid,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(regions),
                                                Validity::NonNullable,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Dict {
                                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                                Buffer::from(codes),
                                                Validity::NonNullable,
                                            )),
                                            codes_validity: Mask::new_true(SEG_LEN),
                                            values: dict_vals.clone(),
                                            compacted: None,
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                    ],
                                    len: SEG_LEN,
                                };
                                ws.ingest_segment(
                                    &seg,
                                    aggs_ref,
                                    scatter_spec_ref,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .expect("u128 1M dict ingest");
                            }
                        }
                        ws.flush_l2();
                        let finished = match ws {
                            WorkerState::FixedPlusStr(fps) => match fps.lane {
                                FixedPlusStrLane::U128 { main, .. } => main
                                    .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                    .expect("finish"),
                                FixedPlusStrLane::U64 { .. } => panic!("expected U128 lane"),
                            },
                            _ => panic!("expected FixedPlusStr"),
                        };
                        (finished, arena.into_vec())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("u128 ingest worker join"))
                    .collect()
            });

            let num_parts = worker_results[0].0.flushed.len();
            let mut part_inputs: Vec<PartitionInput<(u128, HashedGermanStr)>> =
                (0..num_parts).map(|_| PartitionInput::default()).collect();
            let mut worker_arenas = Vec::with_capacity(workers);
            for (mut finished, arena_vec) in worker_results {
                worker_arenas.push(arena_vec);
                for (p, inp) in part_inputs.iter_mut().enumerate() {
                    inp.flushed.append(&mut finished.flushed[p]);
                    inp.scattered.append(&mut finished.scattered[p]);
                }
            }
            let frozen_dicts = shared_dicts.freeze().expect("freeze u128 dicts");
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::default();
            let part_slots: Vec<PartitionSlot<(u128, HashedGermanStr)>> = part_inputs
                .into_iter()
                .map(|p| Mutex::new(Some(p)))
                .collect();
            let parts_per_worker = num_parts / workers;

            reset_merge_scatter_metrics();
            let merged_rows: i64 = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let store_ref = &store;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let output_schema_ref = &wide_output_schema;
                    let ingest_res_ref = &ingest_res;
                    let part_slots_ref = &part_slots;
                    handles.push(scope.spawn(move || {
                        let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let ctx = MergeContext {
                            aggs: aggs_ref,
                            scatter_spec: scatter_spec_ref,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            num_key_cols: 3,
                            arrow_rows: false,
                            store: store_ref,
                            hasher: &merge_hasher,
                            output_schema: output_schema_ref,
                            ingest_res: ingest_res_ref,
                        };
                        let mut scratch = MergeScratch::new(aggs_ref.len());
                        let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                        let mut tracked = TrackedReservation::new(
                            format!("wave_r2_{dict_label}_m{w}"),
                            &pool,
                        );
                        let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                            ctx.aggs,
                            OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                            None,
                        )
                        .expect("pool fits");
                        let mut local_rows = 0i64;
                        for lp in 0..parts_per_worker {
                            let p = w * parts_per_worker + lp;
                            let inp = part_slots_ref[p]
                                .lock()
                                .expect("slot lock")
                                .take()
                                .expect("partition present");
                            let batches = execute_merge_partition_inner(
                                inp,
                                &ctx,
                                &mut tracked,
                                MergeWorkerState {
                                    output: None,
                                    scratch: &mut scratch,
                                    reusable_table: &mut table,
                                    max_groups,
                                    radix_shift: PartitionPlan::default_plan().radix_shift(),
                                    cancel: None,
                                },
                                (
                                    &|k_opt, ci| {
                                        let (fixed, hgs) = k_opt.expect("non-null");
                                        match wide_fps_schema.output_order[ci] {
                                            FixedPlusStrOutputSlot::Fixed(fi) => {
                                                wide_fps_schema
                                                    .fixed_schema
                                                    .borrowed_sort_val(fixed, fi)
                                            }
                                            FixedPlusStrOutputSlot::Str => {
                                                BorrowedSortVal::German(hgs.str)
                                            }
                                        }
                                    },
                                    &|ks| {
                                        let fk: Vec<u128> =
                                            ks.iter().map(|k| k.expect("non-null").0).collect();
                                        let sk: Vec<GermanStr> = ks
                                            .iter()
                                            .map(|k| k.expect("non-null").1.str)
                                            .collect();
                                        wide_fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                ),
                            )
                            .expect("u128 1M source-run fold merge");
                            assert_eq!(table.hashes.capacity(), 0);
                            for b in &batches {
                                local_rows += b
                                    .column(3)
                                    .as_any()
                                    .downcast_ref::<arrow::array::Int64Array>()
                                    .expect("count col")
                                    .values()
                                    .iter()
                                    .sum::<i64>();
                            }
                        }
                        drop(table);
                        drop(scratch);
                        drop(tracked);
                        local_rows
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("u128 merge worker join"))
                    .sum()
            });

            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                usize::try_from(merged_rows).expect("fits"),
                MATRIX_N,
                "{dict_label}: exact 1,048,576 row conservation"
            );
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{dict_label}: merge_string_bytes_hashed must be 0 at N=1,048,576"
            );
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
        }
    }
}

