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

/// Builds three `FixedU64` partition inputs with `Sum(Int64)` scatter columns
/// and returns the boxed partition slots plus per-partition backing byte counts.
fn build_successive_output_partitions(
    scatter: &ScatterSpec,
) -> (Box<[PartitionSlot<u64>]>, Vec<usize>) {
    use super::super::agg_state::TypedScatterCol;

    let mut parts = Vec::new();
    let mut backing = Vec::new();
    for key in [1_u64, 2, 0] {
        let mut input = PartitionInput {
            flushed: Vec::with_capacity(4),
            scattered: Vec::with_capacity(4),
            spills: Vec::new(),
            null_acc: None,
        };
        let mut bytes = 4 * (size_of::<FlushedPart<u64>>() + size_of::<PartitionScatter<u64>>());
        if key != 0 {
            let mut block = PartitionScatter::new(scatter);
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
    (parts.into_boxed_slice(), backing)
}

/// Consuming one output returns its lists and column layout immediately,
/// leaving space for the next output while outer slots stay live.
#[test]
fn successive_outputs_release_partition_backing() {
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
        let (parts, backing) = build_successive_output_partitions(&scatter);
        let mut ingest = IngestReservationPool::with_capacity(&pool, 1).expect("credits");
        let slots = size_of_val(parts.as_ref());
        let mut charge = TrackedReservation::new("assembled", &pool);
        charge
            .sync_exact(slots + backing.iter().sum::<usize>())
            .expect("input");
        ingest.push_worker(charge);
        let grant =
            Arc::new(MergePhaseGrant::acquire(&pool, "merge", 1, 0, Some(16384)).expect("grant"));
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

/// Shared inline-payload `FixedU128` (`COUNT`, `SUM`, `AVG`) test fixture.
struct InlineU128Fixture {
    aggs: Vec<AggKind>,
    scatter_spec: ScatterSpec,
    fixed_schema: FixedKeySchema,
    output_schema: Arc<Schema>,
    sum_shift: u8,
    avg_shift: u8,
}

impl InlineU128Fixture {
    /// Builds the promoted `FixedU128` layout with inline `SUM` and `AVG` riders.
    ///
    /// # Panics
    ///
    /// Panics if inline payload promotion fails.
    fn new() -> Self {
        let key_field = Arc::new(Field::new("k", DataType::Int64, false));
        let key_cols = vec![(0usize, key_field)];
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
        let KeyLayout::FixedU128(fixed_schema) = layout else {
            panic!("expected promoted FixedU128 layout");
        };
        Self {
            aggs,
            scatter_spec,
            fixed_schema,
            output_schema,
            sum_shift,
            avg_shift,
        }
    }

    /// Packs `rows` scattered `u128` inline-payload rows for `seed`.
    fn make_partition(&self, seed: usize, rows: usize) -> PartitionInput<u128> {
        let mut sp = PartitionScatter::<u128>::new(&self.scatter_spec);
        for i in 0..rows {
            let key = i64::try_from((seed * 10_000 + i) % 409).expect("key fits i64");
            let s_val = i8::try_from((i + seed) % 21).expect("s_val fits i8") - 10;
            let a_val = u16::try_from(((i * 19) + seed * 7) % 1920).expect("a_val fits u16");
            let packed = u128::from(key.cast_unsigned())
                | (u128::from(s_val.cast_unsigned()) << self.sum_shift)
                | (u128::from(a_val) << self.avg_shift);
            sp.keys.push(packed);
        }
        PartitionInput {
            flushed: Vec::new(),
            scattered: vec![sp],
            spills: Vec::new(),
            null_acc: None,
        }
    }

    /// Builds a mixed flushed + two-chunk scattered `PartitionInput<u128>`.
    fn make_mixed_input(&self, rows: usize, seed: usize) -> PartitionInput<u128> {
        let mut sp1 = PartitionScatter::<u128>::new(&self.scatter_spec);
        let mut sp2 = PartitionScatter::<u128>::new(&self.scatter_spec);
        for i in 0..rows {
            let key = i64::try_from((i * 13 + seed * 17) % 1021).expect("fits i64");
            let s_val = i8::try_from((i + seed) % 19).expect("fits i8") - 9;
            let a_val = u16::try_from((i * 23 + seed * 5) % 2048).expect("fits u16");
            let packed = u128::from(key.cast_unsigned())
                | (u128::from(s_val.cast_unsigned()) << self.sum_shift)
                | (u128::from(a_val) << self.avg_shift);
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
    }
}

/// Collects `(k -> (cnt, sum, avg_bits))` rows from inline-`u128` output batches.
///
/// # Panics
///
/// Panics on unexpected column types, null aggregates when `assert_non_null`,
/// or duplicate group keys.
fn collect_inline_u128_map(
    batches: &[RecordBatch],
    assert_non_null: bool,
) -> BTreeMap<i64, (i64, i64, u64)> {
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
            if assert_non_null {
                assert!(!ss.is_null(r) && !av.is_null(r));
            }
            let prev = map.insert(
                ks.value(r),
                (cs.value(r), ss.value(r), av.value(r).to_bits()),
            );
            assert!(prev.is_none(), "duplicate group key in output");
        }
    }
    map
}

/// Verifies Top-K parity under forced 8-way subdivision, huge-LIMIT single-row
/// admission, recursive multi-leaf winner selection, and tight-pool OOM cleanup.
///
/// # Panics
///
/// Panics if Top-K parity, OOM rejection, or zero-settlement fails.
fn assert_u128_topk_and_oom_cases(
    fx: &InlineU128Fixture,
    ctx_full: &MergeContext<'_>,
    pool: &Arc<dyn MemoryPool>,
) {
    let key_sort = |k_opt: Option<u128>, ci: usize| {
        fx.fixed_schema
            .borrowed_sort_val(k_opt.expect("non-null key"), ci)
    };
    let decode_keys = |ks: &[Option<u128>]| Ok(fx.fixed_schema.decode_keys_opt(ks));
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
        ..*ctx_full
    };
    let mut tracked_tk_unsplit = TrackedReservation::new("tk_unsplit", pool);
    let tk_unsplit = execute_merge_partition_with_max_groups(
        fx.make_partition(7, 4096),
        &ctx_topk,
        &mut tracked_tk_unsplit,
        usize::MAX,
        &key_sort,
        &decode_keys,
    )
    .expect("unsplit topk");
    drop(tracked_tk_unsplit);

    let mut tracked_tk_split = TrackedReservation::new("tk_split", pool);
    let tk_split = execute_merge_partition_with_max_groups(
        fx.make_partition(7, 4096),
        &ctx_topk,
        &mut tracked_tk_split,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("subsplit topk");
    drop(tracked_tk_split);
    assert_eq!(
        collect_inline_u128_map(&tk_split, true),
        collect_inline_u128_map(&tk_unsplit, true)
    );
    assert_eq!(pool.reserved(), 0);

    let huge = TopKSpec {
        limit: 1_000_000,
        sort_cols: top_k.sort_cols.clone(),
    };
    let small_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut single = TrackedReservation::new("one winner", &small_pool);
    let one = execute_merge_partition_with_max_groups(
        fx.make_partition(0, 1),
        &MergeContext {
            top_k: Some(&huge),
            ..*ctx_full
        },
        &mut single,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("a single row fits regardless of LIMIT");
    assert_eq!(collect_inline_u128_map(&one, true).len(), 1);
    drop(single);
    assert_eq!(small_pool.reserved(), 0);
    assert_u128_large_topk_and_oom(fx, ctx_full, top_k.sort_cols);
}

/// Verifies recursive multi-leaf Top-K with 1,025 winners and tight-pool OOM
/// cleanup for inline-payload `u128` partitions.
///
/// # Panics
///
/// Panics if winners mismatch, OOM is not returned, or pool reservations leak.
fn assert_u128_large_topk_and_oom(
    fx: &InlineU128Fixture,
    ctx_full: &MergeContext<'_>,
    sort_cols: Arc<[TopKSortCol]>,
) {
    let key_sort = |k_opt: Option<u128>, ci: usize| {
        fx.fixed_schema
            .borrowed_sort_val(k_opt.expect("non-null key"), ci)
    };
    let decode_keys = |ks: &[Option<u128>]| Ok(fx.fixed_schema.decode_keys_opt(ks));
    let large = TopKSpec {
        limit: 1025,
        sort_cols,
    };
    let bytes = super::working_bytes::<u128>(64, &fx.aggs, Some(&large));
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
    let mut charge = TrackedReservation::new("recursive winners", &tight);
    let mut input = fx.make_partition(0, 4096);
    for (id, key) in input.scattered[0].keys.iter_mut().enumerate() {
        *key = (*key & !u128::from(u64::MAX)) | id as u128;
    }
    let winners = execute_merge_partition_with_max_groups(
        input,
        &MergeContext {
            top_k: Some(&large),
            ..*ctx_full
        },
        &mut charge,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("the fitted table and 1025 winners fit");
    assert_eq!(
        collect_inline_u128_map(&winners, true)
            .into_keys()
            .collect::<Vec<_>>(),
        (0..1025).collect::<Vec<_>>()
    );
    drop(charge);
    assert_eq!(tight.reserved(), 0);

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut tracked_oom = TrackedReservation::new("oom_subsplit", &tight_pool);
    let err = execute_merge_partition_with_max_groups(
        fx.make_partition(3, 4096),
        ctx_full,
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

/// Verifies that the bounded source-run fold merge engine reuses one
/// [`MergeTable`] and [`MergeScratch`] across multiple `u128` inline-payload
/// partitions under forced 8-way subdivision, matches unsplit aggregate and
/// Top-K results identically, and releases all pool reservations on normal
/// drop and on OOM.
#[test]
fn source_fold_u128_reuse_aggregate_and_topk_parity() {
    let fx = InlineU128Fixture::new();
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let ingest_res = IngestReservationPool::default();
    let key_sort = |k_opt: Option<u128>, ci: usize| {
        fx.fixed_schema
            .borrowed_sort_val(k_opt.expect("non-null key"), ci)
    };
    let decode_keys = |ks: &[Option<u128>]| Ok(fx.fixed_schema.decode_keys_opt(ks));
    let ctx_full = MergeContext {
        aggs: &fx.aggs,
        scatter_spec: &fx.scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &fx.output_schema,
        ingest_res: &ingest_res,
    };

    let mut scratch = MergeScratch::new(fx.aggs.len());
    let mut reusable_table = MergeTable::<u128>::new(&fx.aggs);
    let mut tracked = TrackedReservation::new("reuse_subsplit", &pool);
    tracked.sync_exact(scratch.allocated_bytes()).expect("sync");
    let mut table_bytes_after_p0 = 0usize;
    for (p_idx, &(seed, rows)) in [(0usize, 4096usize), (1, 3072), (2, 2048)]
        .iter()
        .enumerate()
    {
        let got = execute_merge_partition_inner(
            fx.make_partition(seed, rows),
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
            fx.make_partition(seed, rows),
            &ctx_full,
            &mut tracked_ref,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit ref");
        drop(tracked_ref);
        assert_eq!(
            collect_inline_u128_map(&got, true),
            collect_inline_u128_map(&expected, true),
            "partition {p_idx} aggregate parity mismatch"
        );
    }
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0).expect("sync zero");
    drop(tracked);
    assert_eq!(pool.reserved(), 0);

    assert_u128_topk_and_oom_cases(&fx, &ctx_full, &pool);
}

/// Verifies bounded source-run fold parity across multiple subdivision caps
/// and multi-partition [`MergeTable`] reuse for `u128` inline-payload
/// (`COUNT`, `SUM`, `AVG`) riders (including mixed flushed + scattered
/// chunks), asserting exact parity and `pool.reserved() == 0`.
#[test]
fn source_fold_u128_riders_parity_and_pool_release() {
    let fx = InlineU128Fixture::new();
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let ingest_res = IngestReservationPool::default();
    let key_sort = |k_opt: Option<u128>, ci: usize| {
        fx.fixed_schema
            .borrowed_sort_val(k_opt.expect("non-null key"), ci)
    };
    let decode_keys = |ks: &[Option<u128>]| Ok(fx.fixed_schema.decode_keys_opt(ks));
    let ctx = MergeContext {
        aggs: &fx.aggs,
        scatter_spec: &fx.scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &fx.output_schema,
        ingest_res: &ingest_res,
    };

    let mut tracked_unsplit = TrackedReservation::new("unsplit", &pool);
    let unsplit = execute_merge_partition_with_max_groups(
        fx.make_mixed_input(3000, 1),
        &ctx,
        &mut tracked_unsplit,
        usize::MAX,
        &key_sort,
        &decode_keys,
    )
    .expect("unsplit");
    drop(tracked_unsplit);
    let expected = collect_inline_u128_map(&unsplit, false);

    for (label, max_groups) in [("subsplit_64", 64usize), ("subsplit_256", 256)] {
        let mut tracked = TrackedReservation::new(label, &pool);
        let out = execute_merge_partition_with_max_groups(
            fx.make_mixed_input(3000, 1),
            &ctx,
            &mut tracked,
            max_groups,
            &key_sort,
            &decode_keys,
        )
        .expect(label);
        drop(tracked);
        assert_eq!(
            collect_inline_u128_map(&out, false),
            expected,
            "{label} parity mismatch"
        );
    }

    let mut scratch = MergeScratch::new(fx.aggs.len());
    let mut table = MergeTable::<u128>::new(&fx.aggs);
    let mut tracked_reuse = TrackedReservation::new("reuse_grow", &pool);
    let p1 = execute_merge_partition_inner(
        fx.make_mixed_input(1000, 2),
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
        fx.make_mixed_input(3000, 1),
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
    assert_eq!(collect_inline_u128_map(&p2, false), expected);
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

/// Runs a 257-key flushed + scattered source-run fold for `K`, verifying row
/// conservation, zero-settlement, and whether `MergeTable::hashes` is populated.
///
/// # Panics
///
/// Panics if hash-buffer retention, row count, or pool drain assertions fail.
fn assert_rehash_hash_buffer_behavior<K: GroupKey>(
    label: &str,
    ctx: &MergeContext<'_>,
    pool: &Arc<dyn MemoryPool>,
    make_key: impl Fn(u64) -> K,
    key_to_i64: impl Fn(K) -> i64,
    expect_hashes: bool,
) {
    let mut sp = PartitionScatter::<K>::new(ctx.scatter_spec);
    for i in 0u64..1500 {
        sp.keys.push(make_key(i % 257));
    }
    let mut fl = FlushedPart {
        keys: Vec::new(),
        accs: Vec::new(),
        depot: None,
    };
    for g in 0u64..64 {
        fl.keys.push(make_key(g));
        fl.accs.push(AccSlot { lo: 2, hi: 0 });
    }
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut table = MergeTable::<K>::new(ctx.aggs);
    let mut tracked = TrackedReservation::new(label, pool);
    let batches = execute_merge_partition_inner(
        PartitionInput {
            flushed: vec![fl],
            scattered: vec![sp],
            spills: Vec::new(),
            null_acc: None,
        },
        ctx,
        &mut tracked,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch,
            reusable_table: &mut table,
            max_groups: 512,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: None,
        },
        (
            &|k_opt: Option<K>, _| BorrowedSortVal::I64(k_opt.map(&key_to_i64)),
            &|ks: &[Option<K>]| {
                let arr = Int64Array::from_iter_values(
                    ks.iter().map(|v| key_to_i64(v.expect("non-null"))),
                );
                Ok(vec![Arc::new(arr) as ArrayRef])
            },
        ),
    )
    .expect("source-run fold");
    assert_eq!(table.keys.len(), 257);
    if expect_hashes {
        assert_eq!(table.hashes.len(), 257);
        for (&k, &h) in table.keys.iter().zip(table.hashes.iter()) {
            assert_eq!(h, k.hash_key(ctx.store, ctx.hasher));
        }
    } else {
        assert_eq!(table.hashes.capacity(), 0);
    }
    assert_eq!(
        batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        257
    );
    drop(table);
    drop(scratch);
    drop(tracked);
    assert_eq!(pool.reserved(), 0);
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

    assert_rehash_hash_buffer_behavior(
        "cheap_u128",
        &ctx,
        &pool,
        u128::from,
        |v| i64::try_from(v).expect("fits"),
        false,
    );
    assert_rehash_hash_buffer_behavior(
        "non_cheap",
        &ctx,
        &pool,
        NonCheapKey,
        |v| i64::try_from(v.0).expect("fits"),
        true,
    );
}

/// Builds a cached `RetainedFlatDict`-backed Vortex dictionary array for `dict_strings`.
///
/// # Panics
///
/// Panics if offset encoding or file-cache insertion fails.
fn build_wave_r2_cached_flat_dict(
    dict_strings: &[String],
    path: &str,
    col_id: u32,
) -> vortex::array::ArrayRef {
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };
    use vortex::array::dtype::{DType, Nullability};
    use vortex::buffer::Buffer;
    use wyrd_spec::DataTenantId;

    let mut flat_bytes = Vec::new();
    let mut flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
    flat_offsets.push(0u32);
    for s in dict_strings {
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
    let key = FlatDictKey {
        tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
        object: ObjectIdentity::from_path(path, None),
        col_id,
        dict_slice_id: 0,
    };
    let CacheOutcome::Cached(cached) = file_cache
        .get_or_insert_flat_dict(key, flat_dict.retained_bytes(), || Ok::<_, ()>(flat_dict))
        .expect("cache admits flat dict")
    else {
        panic!("expected cached FlatDict");
    };
    varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(cached),
        DType::Utf8(Nullability::NonNullable),
    )
}

/// Builds one narrow `(Int64, Dict<Utf8>)` non-RLE segment starting at `base_row`.
fn build_wave_r2_u64_segment(
    base_row: usize,
    seg_len: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
) -> crate::oracle::vortex_engine::vector::DecodedSegment {
    use crate::oracle::vortex_engine::vector::{DecodedSegment, DictCodes, VortexColumn};
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let mut uids = Vec::with_capacity(seg_len);
    let mut codes = Vec::with_capacity(seg_len);
    for r in 0..seg_len {
        let g = base_row + r;
        uids.push(i64::try_from(g).expect("fits i64"));
        codes.push(u32::try_from((g * 37) % dict_len).expect("u32"));
    }
    DecodedSegment {
        columns: vec![
            VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(uids), Validity::NonNullable),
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
    }
}

/// Builds one wide `(nullable Int64, Int32, Dict<Utf8>)` non-RLE segment starting at `base_row`.
fn build_wave_r2_u128_segment(
    base_row: usize,
    seg_len: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
) -> crate::oracle::vortex_engine::vector::DecodedSegment {
    use crate::oracle::vortex_engine::vector::{DecodedSegment, DictCodes, VortexColumn};
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let mut uids = Vec::with_capacity(seg_len);
    let mut regions = Vec::with_capacity(seg_len);
    let mut codes = Vec::with_capacity(seg_len);
    for r in 0..seg_len {
        let g = base_row + r;
        uids.push(i64::try_from(g).expect("fits i64"));
        regions.push(i32::try_from(g % 1024).expect("fits i32"));
        codes.push(u32::try_from((g * 37) % dict_len).expect("u32"));
    }
    DecodedSegment {
        columns: vec![
            VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(uids), Validity::AllValid),
                validity: Mask::new_true(seg_len),
                offset: 0,
                len: seg_len,
            },
            VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(regions), Validity::NonNullable),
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
    }
}

/// Extracts a [`BorrowedSortVal`] for a `CompactFixed64StrKey` output column.
fn compact_fps_sort_val(
    fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    k_opt: Option<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>,
    ci: usize,
) -> BorrowedSortVal<'static> {
    use crate::oracle::vortex_engine::key_layout::FixedPlusStrOutputSlot;
    let k = k_opt.expect("non-null");
    match fps_schema.output_order[ci] {
        FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
            .fixed_schema
            .borrowed_sort_val(u128::from(k.fixed), fi),
        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
    }
}

/// Decodes a slice of `CompactFixed64StrKey` values into Arrow key columns.
///
/// # Errors
///
/// Propagates any decoding error from `FixedPlusStrKeySchema::decode_keys`.
fn compact_fps_decode_keys(
    fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    ks: &[Option<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>],
    store: &StrStore<'_>,
) -> DataFusionResult<Vec<ArrayRef>> {
    let fk: Vec<u128> = ks
        .iter()
        .map(|k| u128::from(k.expect("non-null").fixed))
        .collect();
    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
    fps_schema.decode_keys(&fk, &sk, store)
}

/// Extracts a [`BorrowedSortVal`] for a wide `(u128, HashedGermanStr)` column.
fn wide_fps_sort_val(
    wide_fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    k_opt: Option<(
        u128,
        crate::oracle::vortex_engine::german_str::HashedGermanStr,
    )>,
    ci: usize,
) -> BorrowedSortVal<'static> {
    use crate::oracle::vortex_engine::key_layout::FixedPlusStrOutputSlot;
    let (fixed, hgs) = k_opt.expect("non-null");
    match wide_fps_schema.output_order[ci] {
        FixedPlusStrOutputSlot::Fixed(fi) => {
            wide_fps_schema.fixed_schema.borrowed_sort_val(fixed, fi)
        }
        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(hgs.str),
    }
}

/// Decodes a slice of wide `(u128, HashedGermanStr)` keys into Arrow key columns.
///
/// # Errors
///
/// Propagates any decoding error from `FixedPlusStrKeySchema::decode_keys`.
fn wide_fps_decode_keys(
    wide_fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    ks: &[Option<(
        u128,
        crate::oracle::vortex_engine::german_str::HashedGermanStr,
    )>],
    store: &StrStore<'_>,
) -> DataFusionResult<Vec<ArrayRef>> {
    let fk: Vec<u128> = ks.iter().map(|k| k.expect("non-null").0).collect();
    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").1.str).collect();
    wide_fps_schema.decode_keys(&fk, &sk, store)
}

/// Sums an `Int64Array` count column across `batches`.
fn sum_i64_col(batches: &[RecordBatch], col_idx: usize) -> i64 {
    batches
        .iter()
        .map(|b| {
            b.column(col_idx)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count col")
                .values()
                .iter()
                .sum::<i64>()
        })
        .sum()
}

/// Ingests `num_segs` narrow `u64` segments on one worker and returns its
/// finished partitions along with its owned string arena bytes.
fn ingest_wave_r2_single_worker(
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    seg_len: usize,
    num_segs: usize,
    layout: &KeyLayout,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
) -> (
    Vec<PartitionInput<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>>,
    Vec<u8>,
) {
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::vector::{DictValuesCache, WorkerScratch};

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut ws = WorkerState::new_with_pool(layout, &aggs, &scatter_spec, None, Some(pool));
    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
        Vec::new(),
        StrArena::new(),
        DictValuesCache::default(),
        SegmentScratchBufs::default(),
    );
    let mut vx_ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    {
        let mut scratch = WorkerScratch {
            shared_dicts,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            dict_cache: &mut dict_cache,
            shared_eval: None,
            ctx: &mut vx_ctx,
        };
        for seg_idx in 0..num_segs {
            let seg = build_wave_r2_u64_segment(seg_idx * seg_len, seg_len, dict_values, dict_len);
            ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("ingest segment");
        }
    }
    let WorkerState::FixedPlusStr(fps) = ws else {
        panic!("expected FixedPlusStr worker state");
    };
    let FixedPlusStrLane::U64 { main, .. } = fps.lane else {
        panic!("expected compact U64 lane");
    };
    let mut finished = main.finish(0, &aggs).expect("finish");
    let part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..finished.flushed.len())
        .map(|p| PartitionInput {
            flushed: std::mem::take(&mut finished.flushed[p]),
            scattered: std::mem::take(&mut finished.scattered[p]),
            ..Default::default()
        })
        .collect();
    (part_inputs, arena.into_vec())
}

/// Verifies single-worker `CompactFixed64StrKey` dictionary ingest-to-merge
/// with zero string bytes rehashed and exact row conservation.
///
/// # Panics
///
/// Panics if ingest, source-run fold, row count, or pool drain fails.
fn assert_wave_r2_single_dict_roundtrip(
    dict_label: &str,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    layout: &KeyLayout,
    output_schema: &Arc<Schema>,
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    let KeyLayout::FixedPlusStr(fps_schema) = layout else {
        panic!("expected FixedPlusStr layout");
    };
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let (seg_len, num_segs) = (16_384usize, 4usize);
    let (part_inputs, arena_vec) = ingest_wave_r2_single_worker(
        dict_values,
        dict_len,
        seg_len,
        num_segs,
        layout,
        &shared_dicts,
        &pool,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
    let worker_arenas = vec![arena_vec];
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
        output_schema,
        ingest_res: &ingest_res,
    };
    reset_merge_scatter_metrics();
    let mut tracked = TrackedReservation::new("wave_r2_dict_merge", &pool);
    let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
        ctx.aggs,
        OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
        None,
    )
    .expect("pool fits");
    let batches = execute_merge_partitions_for_test(
        part_inputs,
        &ctx,
        &mut tracked,
        max_groups,
        &|k_opt, ci| compact_fps_sort_val(fps_schema, k_opt, ci),
        &|ks| compact_fps_decode_keys(fps_schema, ks, &store),
    )
    .expect("source-run fold merge");
    let snap = merge_scatter_metrics_snapshot();
    assert_eq!(snap.merge_string_bytes_hashed, 0, "{dict_label}: 0 hash");
    assert!(snap.direct_source_fold_passes > 0, "{dict_label}: passes");
    assert_eq!(
        usize::try_from(sum_i64_col(&batches, 2)).expect("fits"),
        seg_len * num_segs
    );
    drop((tracked, frozen_dicts));
    assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
}

/// Verifies exact byte-level collision equality under forced 64-bit hash collisions.
///
/// # Panics
///
/// Panics if colliding strings merge together, duplicate keys fail to merge,
/// or pool reservations leak.
fn assert_wave_r2_forced_hash_collision(layout: &KeyLayout, output_schema: &Arc<Schema>) {
    use crate::oracle::vortex_engine::german_str::{StrArena, StrComparisonScratch};
    use crate::oracle::vortex_engine::key_layout::{CompactFixed64StrKey, GroupKey};
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    let KeyLayout::FixedPlusStr(fps_schema) = layout else {
        panic!("expected FixedPlusStr layout");
    };
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut arena = StrArena::new();
    let gs_a = GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
    let gs_b = GermanStr::from_bytes_in_arena(b"collision_string_bravo_67890", &mut arena);
    let gs_a_dup = GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
    let worker_arenas = vec![arena.into_vec()];
    let store = StrStore::new(&[], &worker_arenas);

    let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
    let k_a = CompactFixed64StrKey::new(42, gs_a, forced_hash);
    let k_b = CompactFixed64StrKey::new(42, gs_b, forced_hash);
    let k_a_dup = CompactFixed64StrKey::new(42, gs_a_dup, forced_hash);
    let k_diff_hash = CompactFixed64StrKey::new(42, gs_a, forced_hash ^ 1);
    assert_eq!(k_a.hash_key(&store, &hasher), k_b.hash_key(&store, &hasher));
    let mut cmp_scratch = StrComparisonScratch::default();
    assert!(!k_a.try_eq_key(k_b, &store, &mut cmp_scratch).expect("eq"));
    assert!(
        k_a.try_eq_key(k_a_dup, &store, &mut cmp_scratch)
            .expect("eq")
    );
    assert!(
        !k_a.try_eq_key(k_diff_hash, &store, &mut cmp_scratch)
            .expect("eq")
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
        output_schema,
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
        &|k_opt, ci| compact_fps_sort_val(fps_schema, k_opt, ci),
        &|ks| compact_fps_decode_keys(fps_schema, ks, &store),
    )
    .expect("collision source-run fold");
    let mut counts: Vec<u64> = batches
        .iter()
        .flat_map(|b| {
            b.column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count col")
                .values()
                .iter()
                .map(|&v| u64::try_from(v).expect("non-negative"))
                .collect::<Vec<_>>()
        })
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, vec![2, 3]);
    assert_eq!(
        merge_scatter_metrics_snapshot().merge_string_bytes_hashed,
        0
    );
    drop(tracked);
    assert_eq!(pool.reserved(), 0);
}

/// Runs multi-worker source-run merge over `part_slots` for the narrow `u64`
/// 1M-row Wave R2 matrix case and returns the total merged row count.
///
/// # Panics
///
/// Panics if merge execution fails or `MergeTable::hashes` allocates.
fn run_wave_r2_u64_merge_workers(
    dict_label: &str,
    workers: usize,
    fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    part_slots: &[PartitionSlot<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>],
    store: &StrStore<'_>,
    output_schema: &Arc<Schema>,
    pool: &Arc<dyn MemoryPool>,
) -> i64 {
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let ingest_res = IngestReservationPool::default();
    let parts_per_worker = part_slots.len() / workers;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref, ingest_ref) = (&aggs, &scatter_spec, &ingest_res);
                scope.spawn(move || {
                    let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let ctx = MergeContext {
                        aggs: aggs_ref,
                        scatter_spec: scatter_ref,
                        mode: AggregateOutputMode::Final,
                        having: &[],
                        top_k: None,
                        num_key_cols: 2,
                        arrow_rows: false,
                        store,
                        hasher: &merge_hasher,
                        output_schema,
                        ingest_res: ingest_ref,
                    };
                    let mut scratch = MergeScratch::new(aggs_ref.len());
                    let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                    let mut tracked =
                        TrackedReservation::new(format!("wave_r2_{dict_label}_m{w}"), &pool);
                    let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                        ctx.aggs,
                        OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                        None,
                    )
                    .expect("pool fits");
                    let mut local_rows = 0i64;
                    for lp in 0..parts_per_worker {
                        let inp = part_slots[w * parts_per_worker + lp]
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
                                &|k_opt, ci| compact_fps_sort_val(fps_schema, k_opt, ci),
                                &|ks| compact_fps_decode_keys(fps_schema, ks, store),
                            ),
                        )
                        .expect("u64 1M source-run fold merge");
                        assert_eq!(table.hashes.capacity(), 0);
                        local_rows += sum_i64_col(&batches, 2);
                    }
                    drop((table, scratch, tracked));
                    local_rows
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("join")).sum()
    })
}

/// Merges per-worker finished partition vectors into boxed `PartitionSlot`s and arenas.
fn collect_worker_partitions<K: GroupKey>(
    worker_results: Vec<(
        crate::oracle::vortex_engine::ingest::FinishedWorkerParts<K>,
        Vec<u8>,
    )>,
) -> (Vec<PartitionSlot<K>>, Vec<Vec<u8>>) {
    let num_parts = worker_results[0].0.flushed.len();
    let mut part_inputs: Vec<PartitionInput<K>> =
        (0..num_parts).map(|_| PartitionInput::default()).collect();
    let mut worker_arenas = Vec::with_capacity(worker_results.len());
    for (mut finished, arena_vec) in worker_results {
        worker_arenas.push(arena_vec);
        for (p, inp) in part_inputs.iter_mut().enumerate() {
            inp.flushed.append(&mut finished.flushed[p]);
            inp.scattered.append(&mut finished.scattered[p]);
        }
    }
    (
        part_inputs
            .into_iter()
            .map(|p| Mutex::new(Some(p)))
            .collect(),
        worker_arenas,
    )
}

/// Runs multi-worker narrow `u64` dictionary ingest and returns partition slots
/// plus worker arenas.
fn run_wave_r2_u64_ingest_workers(
    workers: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    layout: &KeyLayout,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
) -> (
    Vec<PartitionSlot<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>>,
    Vec<Vec<u8>>,
) {
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::vector::{DictValuesCache, WorkerScratch};

    const SEG_LEN: usize = 16_384;
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let segs_per_worker = (1_048_576 / SEG_LEN) / workers;
    let worker_results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref) = (&aggs, &scatter_spec);
                let dict_vals = dict_values.clone();
                scope.spawn(move || {
                    let mut ws = WorkerState::new_with_pool(
                        layout,
                        aggs_ref,
                        scatter_ref,
                        None,
                        Some(&pool),
                    );
                    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
                        Vec::new(),
                        StrArena::new(),
                        DictValuesCache::default(),
                        SegmentScratchBufs::default(),
                    );
                    let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let mut vx_ctx =
                        vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                    {
                        let mut scratch = WorkerScratch {
                            shared_dicts,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &worker_hasher,
                            dict_cache: &mut dict_cache,
                            shared_eval: None,
                            ctx: &mut vx_ctx,
                        };
                        for ls in 0..segs_per_worker {
                            let base_row = (w * segs_per_worker + ls) * SEG_LEN;
                            let seg =
                                build_wave_r2_u64_segment(base_row, SEG_LEN, &dict_vals, dict_len);
                            ws.ingest_segment(&seg, aggs_ref, scatter_ref, &mut scratch, &mut bufs)
                                .expect("u64 1M dict ingest");
                        }
                    }
                    ws.flush_l2();
                    let WorkerState::FixedPlusStr(fps) = ws else {
                        panic!("expected FixedPlusStr");
                    };
                    let FixedPlusStrLane::U64 { main, .. } = fps.lane else {
                        panic!("expected U64 lane");
                    };
                    let finished = main
                        .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                        .expect("finish");
                    (finished, arena.into_vec())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    collect_worker_partitions::<CompactFixed64StrKey>(worker_results)
}

/// Runs one narrow `u64` 1,048,576-row Wave R2 dictionary ingest -> merge case.
///
/// # Panics
///
/// Panics if ingest, row conservation, zero-rehash metrics, or pool drain fails.
fn assert_wave_r2_u64_matrix_case(
    dict_label: &str,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    workers: usize,
    layout: &KeyLayout,
    output_schema: &Arc<Schema>,
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    let KeyLayout::FixedPlusStr(fps_schema) = layout else {
        panic!("expected FixedPlusStr layout");
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let (part_slots, worker_arenas) = run_wave_r2_u64_ingest_workers(
        workers,
        dict_values,
        dict_len,
        layout,
        &shared_dicts,
        &pool,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze u64 dicts");
    let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
    reset_merge_scatter_metrics();
    let merged_rows = run_wave_r2_u64_merge_workers(
        dict_label,
        workers,
        fps_schema,
        &part_slots,
        &store,
        output_schema,
        &pool,
    );
    let snap = merge_scatter_metrics_snapshot();
    assert_eq!(
        usize::try_from(merged_rows).expect("fits"),
        1_048_576,
        "{dict_label}"
    );
    assert_eq!(snap.merge_string_bytes_hashed, 0, "{dict_label}");
    assert!(snap.direct_source_fold_passes > 0, "{dict_label}");
    drop(frozen_dicts);
    assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
}

/// Runs multi-worker source-run merge over `part_slots` for the wide `u128`
/// 1M-row Wave R2 matrix case and returns the total merged row count.
///
/// # Panics
///
/// Panics if merge execution fails or `MergeTable::hashes` allocates.
fn run_wave_r2_u128_merge_workers(
    dict_label: &str,
    workers: usize,
    wide_fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    part_slots: &[PartitionSlot<(
        u128,
        crate::oracle::vortex_engine::german_str::HashedGermanStr,
    )>],
    store: &StrStore<'_>,
    wide_output_schema: &Arc<Schema>,
    pool: &Arc<dyn MemoryPool>,
) -> i64 {
    use crate::oracle::vortex_engine::german_str::HashedGermanStr;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let ingest_res = IngestReservationPool::default();
    let parts_per_worker = part_slots.len() / workers;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref, ingest_ref) = (&aggs, &scatter_spec, &ingest_res);
                scope.spawn(move || {
                    let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let ctx = MergeContext {
                        aggs: aggs_ref,
                        scatter_spec: scatter_ref,
                        mode: AggregateOutputMode::Final,
                        having: &[],
                        top_k: None,
                        num_key_cols: 3,
                        arrow_rows: false,
                        store,
                        hasher: &merge_hasher,
                        output_schema: wide_output_schema,
                        ingest_res: ingest_ref,
                    };
                    let mut scratch = MergeScratch::new(aggs_ref.len());
                    let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                    let mut tracked =
                        TrackedReservation::new(format!("wave_r2_{dict_label}_m{w}"), &pool);
                    let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                        ctx.aggs,
                        OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                        None,
                    )
                    .expect("pool fits");
                    let mut local_rows = 0i64;
                    for lp in 0..parts_per_worker {
                        let inp = part_slots[w * parts_per_worker + lp]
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
                                &|k_opt, ci| wide_fps_sort_val(wide_fps_schema, k_opt, ci),
                                &|ks| wide_fps_decode_keys(wide_fps_schema, ks, store),
                            ),
                        )
                        .expect("u128 1M source-run fold merge");
                        assert_eq!(table.hashes.capacity(), 0);
                        local_rows += sum_i64_col(&batches, 3);
                    }
                    drop((table, scratch, tracked));
                    local_rows
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("join")).sum()
    })
}

/// Partition slots and worker string arenas produced by wide `u128` +
/// `HashedGermanStr` ingest tests.
type WideU128StrIngestOutput = (
    Vec<
        PartitionSlot<(
            u128,
            crate::oracle::vortex_engine::german_str::HashedGermanStr,
        )>,
    >,
    Vec<Vec<u8>>,
);

/// Runs multi-worker wide `u128` dictionary ingest and returns partition slots
/// plus worker arenas.
fn run_wave_r2_u128_ingest_workers(
    workers: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    wide_layout: &KeyLayout,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
) -> WideU128StrIngestOutput {
    use crate::oracle::vortex_engine::german_str::{HashedGermanStr, StrArena};
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::vector::{DictValuesCache, WorkerScratch};

    const SEG_LEN: usize = 16_384;
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let segs_per_worker = (1_048_576 / SEG_LEN) / workers;
    let worker_results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref) = (&aggs, &scatter_spec);
                let dict_vals = dict_values.clone();
                scope.spawn(move || {
                    let mut ws = WorkerState::new_with_pool(
                        wide_layout,
                        aggs_ref,
                        scatter_ref,
                        None,
                        Some(&pool),
                    );
                    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
                        Vec::new(),
                        StrArena::new(),
                        DictValuesCache::default(),
                        SegmentScratchBufs::default(),
                    );
                    let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let mut vx_ctx =
                        vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                    {
                        let mut scratch = WorkerScratch {
                            shared_dicts,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &worker_hasher,
                            dict_cache: &mut dict_cache,
                            shared_eval: None,
                            ctx: &mut vx_ctx,
                        };
                        for ls in 0..segs_per_worker {
                            let base_row = (w * segs_per_worker + ls) * SEG_LEN;
                            let seg =
                                build_wave_r2_u128_segment(base_row, SEG_LEN, &dict_vals, dict_len);
                            ws.ingest_segment(&seg, aggs_ref, scatter_ref, &mut scratch, &mut bufs)
                                .expect("u128 1M dict ingest");
                        }
                    }
                    ws.flush_l2();
                    let WorkerState::FixedPlusStr(fps) = ws else {
                        panic!("expected FixedPlusStr");
                    };
                    let FixedPlusStrLane::U128 { main, .. } = fps.lane else {
                        panic!("expected U128 lane");
                    };
                    let finished = main
                        .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                        .expect("finish");
                    (finished, arena.into_vec())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    collect_worker_partitions::<(u128, HashedGermanStr)>(worker_results)
}

/// Runs one wide `u128` 1,048,576-row Wave R2 dictionary ingest -> merge case.
///
/// # Panics
///
/// Panics if ingest, row conservation, zero-rehash metrics, or pool drain fails.
fn assert_wave_r2_u128_matrix_case(
    dict_label: &str,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    workers: usize,
    wide_layout: &KeyLayout,
    wide_output_schema: &Arc<Schema>,
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    let KeyLayout::FixedPlusStr(wide_fps_schema) = wide_layout else {
        panic!("expected wide FixedPlusStr layout");
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let (part_slots, worker_arenas) = run_wave_r2_u128_ingest_workers(
        workers,
        dict_values,
        dict_len,
        wide_layout,
        &shared_dicts,
        &pool,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze u128 dicts");
    let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
    reset_merge_scatter_metrics();
    let merged_rows = run_wave_r2_u128_merge_workers(
        dict_label,
        workers,
        wide_fps_schema,
        &part_slots,
        &store,
        wide_output_schema,
        &pool,
    );
    let snap = merge_scatter_metrics_snapshot();
    assert_eq!(
        usize::try_from(merged_rows).expect("fits"),
        1_048_576,
        "{dict_label}"
    );
    assert_eq!(snap.merge_string_bytes_hashed, 0, "{dict_label}");
    drop(frozen_dicts);
    assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
}

/// Runs the 1,048,576-row narrow `u64` and wide `u128` Wave R2 matrix cases.
///
/// # Panics
///
/// Panics if any matrix case fails layout, row-count, or zero-rehash checks.
fn assert_wave_r2_matrix_suite(
    dict_strings: &[String],
    flat_varbin_dict: &vortex::array::ArrayRef,
    layout: &KeyLayout,
    output_schema: &Arc<Schema>,
) {
    let wide_layout = KeyLayout::choose(&[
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
    ]);
    let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
        panic!("expected wide FixedPlusStr layout");
    };
    assert!(!wide_fps_schema.is_narrow_fixed());
    let wide_output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("region_id", DataType::Int32, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let matrix_front_coded_dict =
        build_wave_r2_cached_flat_dict(dict_strings, "test/wave_r2_matrix_front_coded.vortex", 2);

    for (label, dict, workers) in [
        ("u64_flat_w1", flat_varbin_dict, 1usize),
        ("u64_flat_w4", flat_varbin_dict, 4usize),
        ("u64_front_coded_w1", &matrix_front_coded_dict, 1usize),
        ("u64_front_coded_w4", &matrix_front_coded_dict, 4usize),
    ] {
        assert_wave_r2_u64_matrix_case(
            label,
            dict,
            dict_strings.len(),
            workers,
            layout,
            output_schema,
        );
    }
    for (label, dict, workers) in [
        ("u128_flat_w1", flat_varbin_dict, 1usize),
        ("u128_flat_w4", flat_varbin_dict, 4usize),
        ("u128_front_coded_w1", &matrix_front_coded_dict, 1usize),
        ("u128_front_coded_w4", &matrix_front_coded_dict, 4usize),
    ] {
        assert_wave_r2_u128_matrix_case(
            label,
            dict,
            dict_strings.len(),
            workers,
            &wide_layout,
            &wide_output_schema,
        );
    }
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
    use crate::oracle::vortex_engine::german_str::HashedGermanStr;
    use crate::oracle::vortex_engine::key_layout::{CompactFixed64StrKey, GroupKey};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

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

    let output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let dict_strings: Vec<String> = (0..256usize)
        .map(|i| format!("wyrd_carried_hash_search_phrase_entry_{i:04}"))
        .collect();
    let layout = KeyLayout::choose(&[
        (
            0usize,
            Arc::new(Field::new("user_id", DataType::Int64, false)),
        ),
        (
            1usize,
            Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
        ),
    ]);
    let KeyLayout::FixedPlusStr(fps_schema) = &layout else {
        panic!("expected FixedPlusStr layout");
    };
    assert!(fps_schema.is_narrow_fixed());

    let flat_varbin_dict =
        VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();
    let front_coded_retained_dict =
        build_wave_r2_cached_flat_dict(&dict_strings, "test/wave_r2_front_coded.vortex", 1);

    for (label, dict) in [
        ("flat_varbinview", &flat_varbin_dict),
        ("front_coded_retained", &front_coded_retained_dict),
    ] {
        assert_wave_r2_single_dict_roundtrip(
            label,
            dict,
            dict_strings.len(),
            &layout,
            &output_schema,
        );
    }

    assert_wave_r2_forced_hash_collision(&layout, &output_schema);
    assert_wave_r2_matrix_suite(&dict_strings, &flat_varbin_dict, &layout, &output_schema);
}
