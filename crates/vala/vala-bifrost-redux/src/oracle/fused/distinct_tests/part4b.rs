/// Work-budget and exactness contract for immutable cached dictionary-owner
/// runs (global `COUNT(DISTINCT bytes)`) and integrated owner folding
/// (grouped `COUNT(DISTINCT)` + riders):
///
/// 1. Single-dictionary warm reuse: `owner_run_builds == 1` across 2 executions.
/// 2. 100 million logical rows across 18 files with overlapping dictionaries,
///    SQL `NULL` exclusion, empty-string `""` inclusion, warm execution with
///    zero rebuilds (`owner_run_builds == 18`), zero duplicate admission across
///    duplicate slices/workers, and `Partial` mode parity.
/// 3. Filtered/partial scan fallback excludes unreferenced dictionary entries.
/// 4. Forced hash collisions verify exact byte equality via `DictRegistry`
///    (never fingerprint-only equality).
/// 5. Bounded cache eviction, explicit invalidation/clear restart equivalence,
///    and tenant isolation under `OracleMetadataResources`.
/// 6. Grouped DISTINCT + riders (low/high cardinality + skew, widths 1 and 16)
///    for both `Int64GroupKey` (`post_dedup_group_reprobes == 0`) and
///    `GroupedDict` integrated owner folding.
/// 7. `pool.reserved() == 0` on both success and tight-pool OOM.
#[tokio::test]
async fn distinct_owner_runs_100m_rows_exact_once_per_dictionary_and_group() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::{Int64Array, StringArray, UInt32Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::buffer::BitBuffer;
    use wyrd_spec::DataTenantId;

    use crate::oracle::fused::merge::owner_runs::{DictOwnerRunCache, DictOwnerRuns};
    use crate::oracle::fused::merge::{
        BYTE_HASHER_SEED, ByteArena, Int64GroupKey, MergeGroupKey, PartitionMergeContext,
        RiderChunk, RiderKind, RiderState, TrackedReservation, merge_partition,
        merge_partition_with_thresholds, mix_u64,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::resources::OracleResources;
    use crate::storage::file_cache::{
        FlatDict, FlatDictKey, ImmutableFileCache, NullableFlatDict, ObjectIdentity,
        RetainedFlatDict,
    };

    use super::{
        DedupContext, DictCodeRef, DictRegistry, DistinctColSpec, DistinctPartitionChunks,
        DistinctSwwcStage, DistinctValKind, DistinctWorkerStream, FusedDistinctAggregator,
        FusedDistinctSpec, GlobalDictDedupScratch, GlobalDictEntry, IngestBudget, RiderColSpec,
        dedup_global_dict_with_owner_runs, merge_workers_parallel,
    };

    let build_cached_flat = |file_cache: &ImmutableFileCache,
                             tenant: DataTenantId,
                             file_idx: u32,
                             entries: &[Option<&str>]|
     -> RetainedFlatDict {
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        let mut valid_bits = Vec::with_capacity(entries.len());
        let mut has_null = false;
        let mut empty_code = None;
        offsets.push(0u32);
        for (idx, opt) in entries.iter().enumerate() {
            if let Some(s) = opt {
                if s.is_empty() && empty_code.is_none() {
                    empty_code = u32::try_from(idx).ok();
                }
                bytes.extend_from_slice(s.as_bytes());
                valid_bits.push(true);
            } else {
                has_null = true;
                valid_bits.push(false);
            }
            offsets.push(u32::try_from(bytes.len()).expect("bytes fit in u32"));
        }
        let flat = FlatDict {
            offsets: offsets.into(),
            bytes,
            is_sorted: false,
            empty_code,
            is_binary: false,
        };
        let key = FlatDictKey {
            tenant_id: tenant,
            object: ObjectIdentity::from_path(&format!("hits/part-{file_idx:02}.vortex"), None),
            col_id: 7,
            dict_slice_id: file_idx,
        };
        if has_null {
            let nullable = NullableFlatDict {
                flat,
                validity: Some(BitBuffer::from_iter(valid_bits)),
            };
            let est = nullable.retained_bytes();
            let entry = file_cache
                .get_or_insert_nullable_flat_dict_cancellable(key, est, None, || {
                    Ok::<_, &str>(nullable)
                })
                .expect("cache insert nullable flat dict");
            match entry {
                crate::storage::file_cache::CacheOutcome::Cached(c) => {
                    RetainedFlatDict::CachedNullable(c)
                }
                crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                    panic!("expected CachedNullable entry in generous file cache")
                }
            }
        } else {
            let est = flat.retained_bytes();
            let entry = file_cache
                .get_or_insert_flat_dict(key, est, || Ok::<_, &str>(flat))
                .expect("cache insert flat dict");
            match entry {
                crate::storage::file_cache::CacheOutcome::Cached(c) => RetainedFlatDict::Cached(c),
                crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                    panic!("expected Cached entry in generous file cache")
                }
            }
        }
    };

    let global_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let oracle_res = OracleResources::for_test();
    let meta_res = oracle_res.metadata();
    let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, Some(meta_res.clone()));
    let tenant_a = DataTenantId::new_v7();
    let tenant_b = DataTenantId::new_v7();

    // 1. Single-dictionary 2-execution warm check: build_count == 1 across 2 executions.
    let single_cache = Arc::new(DictOwnerRunCache::new(
        16 * 1024 * 1024,
        Some(meta_res.clone()),
    ));
    let single_dict = build_cached_flat(
        &file_cache,
        tenant_a,
        900,
        &[Some(""), None, Some("alpha"), Some("beta"), Some("gamma")],
    );
    for _exec in 0..2 {
        let mut agg = FusedDistinctAggregator::new_for_worker(
            global_spec.clone(),
            Arc::clone(&pool),
            None,
            0,
        );
        agg.set_owner_run_cache(Arc::clone(&single_cache));
        agg.ingest_global_full_dict(0, &single_dict, 5_000_000)
            .expect("ingest single dict");
        // Re-admitting the same dictionary on the same worker must not duplicate the owner run.
        agg.ingest_global_full_dict(0, &single_dict, 1)
            .expect("duplicate slice ingest on same worker");
        assert_eq!(
            agg.owner_run_count(0),
            1,
            "duplicate slices of the same dictionary must admit exactly 1 owner run"
        );
        let (batch, res) = merge_workers_parallel(
            global_spec.clone(),
            vec![agg],
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            2,
            None,
            None,
        )
        .await
        .expect("single dict merge");
        let cnt = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0);
        // Empty string "" is included; NULL is excluded => 4 unique non-null values.
        assert_eq!(cnt, 4);
        drop(batch);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }
    assert_eq!(
        single_cache.owner_run_builds(),
        1,
        "warm execution must reuse prepared owner run with build_count == 1 across 2 executions"
    );
    assert!(single_cache.used_bytes() > 0);
    let cached_run = single_cache
        .get_or_build_flat(&single_dict)
        .expect("warm run hit");
    assert_eq!(cached_run.len(), 4);
    drop(cached_run);

    // 2. 100,000,000 logical rows across 18 files with overlapping dictionaries,
    //    NULL exclusion, empty-string inclusion, warm reuse, and zero duplicate
    //    admission across slices/workers.
    let run_cache = Arc::new(DictOwnerRunCache::new(
        32 * 1024 * 1024,
        Some(meta_res.clone()),
    ));
    let mut file_dicts = Vec::with_capacity(18);
    let mut expected_global: HashSet<String> = HashSet::new();
    for file_idx in 0..18u32 {
        let mut owned_strings: Vec<Option<String>> = Vec::with_capacity(140);
        // Empty string included, NULL excluded.
        owned_strings.push(Some(String::new()));
        owned_strings.push(None);
        // Shared cross-file terms (high overlap across all 18 files).
        for s in 0..40u32 {
            owned_strings.push(Some(format!("shared-phrase-{s:03}")));
        }
        // Adjacent-file overlapping terms.
        for s in 0..25u32 {
            owned_strings.push(Some(format!("ring-{:02}-{s:02}", (file_idx + s) % 18)));
        }
        // File-unique terms.
        for s in 0..64u32 {
            owned_strings.push(Some(format!("file-{file_idx:02}-uniq-{s:03}")));
        }
        for s in owned_strings.iter().flatten() {
            expected_global.insert(s.clone());
        }
        let borrowed: Vec<Option<&str>> = owned_strings.iter().map(|o| o.as_deref()).collect();
        file_dicts.push(build_cached_flat(
            &file_cache,
            tenant_a,
            file_idx,
            &borrowed,
        ));
    }

    let run_100m_global =
        |cache: &Arc<DictOwnerRunCache>, mode: AggregateOutputMode, duplicate_slices: bool| {
            let spec = global_spec.clone();
            let pool = Arc::clone(&pool);
            let dicts = file_dicts.clone();
            let cache = Arc::clone(cache);
            async move {
                let mut workers: Vec<FusedDistinctAggregator> = (0..4u32)
                    .map(|wid| {
                        let mut w = FusedDistinctAggregator::new_for_worker(
                            spec.clone(),
                            Arc::clone(&pool),
                            None,
                            wid,
                        );
                        w.set_owner_run_cache(Arc::clone(&cache));
                        w
                    })
                    .collect();
                let base_rows_per_file = 100_000_000usize / 18;
                let remainder = 100_000_000usize % 18;
                let mut total_logical_rows = 0usize;
                for (idx, d) in dicts.iter().enumerate() {
                    let rows = base_rows_per_file + usize::from(idx < remainder);
                    total_logical_rows += rows;
                    let w_idx = idx % workers.len();
                    workers[w_idx]
                        .ingest_global_full_dict(0, d, rows)
                        .expect("ingest file dict");
                    if duplicate_slices {
                        // Re-admit the same dictionary on another worker to verify
                        // cross-worker pointer deduplication (zero duplicate admission).
                        let peer = (w_idx + 1) % workers.len();
                        workers[peer]
                            .ingest_global_full_dict(0, d, 1)
                            .expect("duplicate slice ingest");
                    }
                }
                assert_eq!(total_logical_rows, 100_000_000);
                let (batch, res) =
                    merge_workers_parallel(spec, workers, mode, Arc::clone(&pool), 4, None, None)
                        .await
                        .expect("100M global merge");
                (batch, res)
            }
        };

    // Cold execution: builds exactly 18 runs (one per dictionary).
    let (batch_cold, res_cold) =
        run_100m_global(&run_cache, AggregateOutputMode::Single, false).await;
    let cold_count = batch_cold
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(
        usize::try_from(cold_count).expect("non-negative"),
        expected_global.len()
    );
    assert_eq!(run_cache.owner_run_builds(), 18);
    drop(batch_cold);
    drop(res_cold);
    assert_eq!(pool.reserved(), 0);

    // Warm execution with duplicate slices across workers: 0 rebuilds!
    let (batch_warm, res_warm) =
        run_100m_global(&run_cache, AggregateOutputMode::Single, true).await;
    let warm_count = batch_warm
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(warm_count, cold_count);
    assert_eq!(
        run_cache.owner_run_builds(),
        18,
        "warm 100M-row execution must reuse all 18 prepared runs with 0 rebuilds"
    );
    drop(batch_warm);
    drop(res_warm);
    assert_eq!(pool.reserved(), 0);

    // Partial mode parity with owner runs.
    let (batch_partial, res_partial) =
        run_100m_global(&run_cache, AggregateOutputMode::Partial, false).await;
    let partial_list = batch_partial
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::ListArray>()
        .expect("partial list array");
    assert_eq!(partial_list.value(0).len(), expected_global.len());
    drop(batch_partial);
    drop(res_partial);
    assert_eq!(pool.reserved(), 0);

    // 3. Unused dictionary entries excluded on filtered/partial scans (non-full-dict fallback).
    {
        let mut agg = FusedDistinctAggregator::new_for_worker(
            global_spec.clone(),
            Arc::clone(&pool),
            None,
            0,
        );
        agg.set_owner_run_cache(Arc::clone(&run_cache));
        // Dictionary has 4 values, but only codes 0 ("") and 2 ("used") are referenced.
        let dict_vals = Arc::new(StringArray::from(vec!["", "unused-1", "used", "unused-2"]));
        let keys = UInt32Array::from(vec![Some(0), None, Some(2), Some(0), Some(2)]);
        let dict_arr = Arc::new(
            arrow::array::DictionaryArray::<arrow::datatypes::UInt32Type>::try_new(keys, dict_vals)
                .expect("dict array"),
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "phrase",
            DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)),
            true,
        )]));
        let rb = RecordBatch::try_new(schema, vec![dict_arr]).expect("record batch");
        agg.ingest_batch(&rb).expect("filtered/partial dict batch");
        let (batch, res) = merge_workers_parallel(
            global_spec.clone(),
            vec![agg],
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            2,
            None,
            None,
        )
        .await
        .expect("partial-ref merge");
        let cnt = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0);
        assert_eq!(
            cnt, 2,
            "unreferenced dictionary entries and NULLs must be excluded on non-full-dict scans"
        );
        drop(batch);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    // 4. Forced hash collisions: exact byte equality via DictRegistry BOTH in
    //    GlobalDictDedupScratch AND directly through dedup_global_dict_with_owner_runs.
    {
        let mut reg = DictRegistry::for_worker(0);
        let mut res = TrackedReservation::new("collision_reg", &pool);
        let mut budget = IngestBudget::new(&mut res, 0);
        let col_dict = build_cached_flat(
            &file_cache,
            tenant_a,
            901,
            &[Some("collide-a"), Some("collide-b"), Some("collide-a")],
        );
        let did = reg
            .register_flat(&col_dict, &mut budget)
            .expect("register collision dict");
        let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
        let forced_part = usize::try_from(forced_hash & 31).expect("part fits");
        let forced_run = Arc::new(DictOwnerRuns::from_forced_hashes_for_test(
            &col_dict,
            &[(forced_hash, 0), (forced_hash, 1), (forced_hash, 2)],
        ));
        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let dedup_ctx = DedupContext {
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            partition_plan: PartitionPlan::with_bits(5),
            owner_share: test_owner_share(&pool, 1),
            phase_grant: None,
            workers_probe: None,
        };
        let owner_run_unique = dedup_global_dict_with_owner_runs(
            forced_part,
            &[(did, forced_run)],
            Vec::new(),
            &reg,
            &dedup_ctx,
            &mut super::PairScratch::new(2, dedup_ctx.owner_share.bytes()),
            None,
        )
        .expect("forced collision owner-run dedup");
        assert_eq!(
            owner_run_unique, 2,
            "owner-run dedup must verify exact bytes on forced hash collision (never fingerprint-only)"
        );

        let mut scratch = GlobalDictDedupScratch::with_capacity(8);
        let mut scratch_res = TrackedReservation::new("collision_scratch", &pool);
        assert!(
            scratch
                .try_insert(
                    GlobalDictEntry {
                        val_hash: forced_hash,
                        code_ref: DictCodeRef::new(did, 0),
                    },
                    &reg,
                    &mut scratch_res,
                    0,
                )
                .expect("insert collide-a")
        );
        assert!(
            scratch
                .try_insert(
                    GlobalDictEntry {
                        val_hash: forced_hash,
                        code_ref: DictCodeRef::new(did, 1),
                    },
                    &reg,
                    &mut scratch_res,
                    0,
                )
                .expect("insert collide-b despite identical hash"),
            "distinct bytes with forced identical hash must NOT be falsely deduplicated"
        );
        assert!(
            !scratch
                .try_insert(
                    GlobalDictEntry {
                        val_hash: forced_hash,
                        code_ref: DictCodeRef::new(did, 2),
                    },
                    &reg,
                    &mut scratch_res,
                    0,
                )
                .expect("duplicate collide-a"),
            "equal bytes with same hash must deduplicate"
        );
        drop(scratch);
        drop(scratch_res);
        drop(reg);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    // 5. Eviction, explicit invalidation/clear equivalence, and tenant isolation.
    {
        // Tight run cache ceiling (~2 runs fit) forces LRU eviction across 18 dicts.
        let tight_run_cache = Arc::new(DictOwnerRunCache::new(24 * 1024, Some(meta_res.clone())));
        let (batch_evict, res_evict) =
            run_100m_global(&tight_run_cache, AggregateOutputMode::Single, false).await;
        let evict_count = batch_evict
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0);
        assert_eq!(evict_count, cold_count);
        assert!(
            tight_run_cache.owner_run_evictions() > 0,
            "tight run cache ceiling must trigger LRU evictions"
        );
        assert!(
            tight_run_cache.map_reserved_bytes() > 0
                && tight_run_cache.map_reserved_bytes() <= tight_run_cache.used_bytes(),
            "retained LRU map backing must remain charged against OracleMetadataResources until clear()"
        );
        drop(batch_evict);
        drop(res_evict);
        tight_run_cache.clear();
        assert_eq!(tight_run_cache.used_bytes(), 0);
        assert_eq!(
            tight_run_cache.map_reserved_bytes(),
            0,
            "clear() must release retained LRU map metadata reservation"
        );

        // Invalidate one dictionary and verify exact restart equivalence.
        run_cache.invalidate_flat(&file_dicts[0]);
        let (batch_after_inv, res_after_inv) =
            run_100m_global(&run_cache, AggregateOutputMode::Single, false).await;
        assert_eq!(
            batch_after_inv
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64 count")
                .value(0),
            cold_count
        );
        assert_eq!(run_cache.owner_run_builds(), 19);
        drop(batch_after_inv);
        drop(res_after_inv);

        // Tenant isolation: same file path/col/slice under tenant_b gets its own run.
        let dict_tenant_b = build_cached_flat(
            &file_cache,
            tenant_b,
            0,
            &[Some("tenant-b-only-1"), Some("tenant-b-only-2")],
        );
        let builds_before = run_cache.owner_run_builds();
        let run_b = run_cache
            .get_or_build_flat(&dict_tenant_b)
            .expect("tenant_b run");
        assert_eq!(run_b.len(), 2);
        assert_eq!(run_cache.owner_run_builds(), builds_before + 1);
        drop(run_b);
        run_cache.clear();
        single_cache.clear();
        assert_eq!(pool.reserved(), 0);
    }

    // 6. Grouped DISTINCT + riders (low/high cardinality + skew, widths 1 and 16):
    //    verify integrated owner folding eliminates post-dedup group re-probing.
    {
        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let plan = PartitionPlan::with_bits(5);
        let mut d0_stream: DistinctWorkerStream<Int64GroupKey, i64> =
            DistinctWorkerStream::new(plan, false);
        let mut d1_stream: DistinctWorkerStream<Int64GroupKey, i32> =
            DistinctWorkerStream::new(plan, false);
        let mut d0_stage = DistinctSwwcStage::new(plan);
        let mut d1_stage = DistinctSwwcStage::new(plan);
        let rider_kinds = vec![
            RiderKind::CountStar,
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
            RiderKind::Avg {
                input_type: DataType::Int64,
            },
        ];
        let mut rider_chunk = RiderChunk::<Int64GroupKey>::with_capacity(2_048, rider_kinds.len());
        let mut rider_chunk_par =
            RiderChunk::<Int64GroupKey>::with_capacity(2_048, rider_kinds.len());

        let mut exp_d0: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
        let mut exp_d1: HashMap<Option<i64>, HashSet<i32>> = HashMap::new();
        let mut exp_cnt: HashMap<Option<i64>, i64> = HashMap::new();
        let mut exp_sum: HashMap<Option<i64>, i64> = HashMap::new();

        // Collect 128 groups (including skewed hot group + NULL group) routed to partition 0.
        let mut p0_groups: Vec<Option<i64>> = Vec::new();
        let mut cand = 0i64;
        while p0_groups.len() < 128 {
            let gk = Int64GroupKey(Some(cand));
            if gk.hash_key(&arena, &hasher).trailing_zeros() >= 5 {
                p0_groups.push(Some(cand));
            }
            cand += 1;
        }
        for (i, &g) in p0_groups.iter().enumerate() {
            let gk = Int64GroupKey(g);
            let gh = gk.hash_key(&arena, &hasher);
            // Skew: group 0 gets 400 rows, others get 16 rows.
            let rows = if i == 0 { 400 } else { 16 };
            for r in 0..rows {
                let v0 = i64::from((r * 7) % 53);
                let v1: i32 = (r * 3) % 19;
                let rider_val = i64::from(r + 1);
                let r_count = RiderState::Count(1);
                let r_sum = RiderState::SumI64 {
                    sum: rider_val,
                    has_value: true,
                };
                let r_avg = RiderState::Avg {
                    sum: f64::from(i32::try_from(rider_val).expect("fits in i32")),
                    count: 1,
                };
                rider_chunk.push_row(gk, &[r_count.clone(), r_sum.clone(), r_avg.clone()]);
                rider_chunk_par.push_row(gk, &[r_count, r_sum, r_avg]);
                *exp_cnt.entry(g).or_default() += 1;
                *exp_sum.entry(g).or_default() += rider_val;

                d0_stage.push(
                    gk,
                    gh,
                    v0,
                    mix_u64(v0.cast_unsigned()),
                    &arena,
                    &mut d0_stream,
                );
                d1_stage.push(
                    gk,
                    gh,
                    v1,
                    mix_u64(u64::from(v1.cast_unsigned())),
                    &arena,
                    &mut d1_stream,
                );
                exp_d0.entry(g).or_default().insert(v0);
                exp_d1.entry(g).or_default().insert(v1);
            }
        }
        d0_stage.flush(&mut d0_stream);
        d1_stage.flush(&mut d1_stream);
        let mut d0_parts = d0_stream.finish();
        let mut d1_parts = d1_stream.finish();
        let p0_d0 = std::mem::take(&mut d0_parts[0]);
        let p0_d1 = std::mem::take(&mut d1_parts[0]);

        let ctx = PartitionMergeContext {
            rider_kinds: &rider_kinds,
            num_distincts: 2,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
            partition_plan: plan,
            owner_share: test_owner_share(&pool, 1),
            phase_grant: None,
        };
        let columns = vec![
            (0, DistinctPartitionChunks::I64(p0_d0.clone())),
            (1, DistinctPartitionChunks::I32(p0_d1.clone())),
        ];
        let mut scratch = super::GroupFoldScratch::new(&columns, ctx.owner_share);
        let merged = merge_partition(&mut scratch, vec![rider_chunk], columns, &ctx)
            .expect("integrated owner-fold merge");
        drop(scratch);
        assert_eq!(
            merged.split_diagnostics().post_dedup_group_reprobes,
            0,
            "integrated owner folding must eliminate post-dedup group re-probing"
        );
        let (groups, reservations) = merged.into_parts();
        assert_eq!(groups.len(), p0_groups.len());
        for g in &groups {
            let key = g.key.0;
            assert_eq!(
                g.distinct_counts[0],
                u64::try_from(exp_d0[&key].len()).expect("fits")
            );
            assert_eq!(
                g.distinct_counts[1],
                u64::try_from(exp_d1[&key].len()).expect("fits")
            );
            assert!(matches!(g.riders[0], RiderState::Count(c) if c == exp_cnt[&key]));
            assert!(
                matches!(g.riders[1], RiderState::SumI64 { sum, has_value: true } if sum == exp_sum[&key])
            );
        }
        drop(reservations);
        assert_eq!(pool.reserved(), 0);

        // Parallel grouped folding (`max_dedup_threads > 1`) also preserves
        // `post_dedup_group_reprobes == 0` and exact parity.
        let par_ctx = PartitionMergeContext {
            max_dedup_threads: 4,
            ..ctx
        };
        let par_merged = merge_partition_with_thresholds(
            vec![rider_chunk_par],
            vec![
                (0, DistinctPartitionChunks::I64(p0_d0)),
                (1, DistinctPartitionChunks::I32(p0_d1)),
            ],
            &par_ctx,
            64,
            64,
        )
        .expect("parallel integrated owner-fold merge");
        assert_eq!(
            par_merged.split_diagnostics().post_dedup_group_reprobes,
            0,
            "parallel grouped folding must eliminate post-dedup group re-probing"
        );
        let (par_groups, par_res) = par_merged.into_parts();
        assert_eq!(par_groups.len(), p0_groups.len());
        for g in &par_groups {
            let key = g.key.0;
            assert_eq!(
                g.distinct_counts[0],
                u64::try_from(exp_d0[&key].len()).expect("fits")
            );
            assert_eq!(
                g.distinct_counts[1],
                u64::try_from(exp_d1[&key].len()).expect("fits")
            );
            assert!(matches!(g.riders[0], RiderState::Count(c) if c == exp_cnt[&key]));
            assert!(
                matches!(g.riders[1], RiderState::SumI64 { sum, has_value: true } if sum == exp_sum[&key])
            );
        }
        drop(par_res);
        assert_eq!(pool.reserved(), 0);

        // Directly exercise parallel bounded owner-region folding (rider-populated
        // `MergeTable` + `> DISTINCT_DIRECT_THRESHOLD` pairs + `max_dedup_threads = 4`
        // + `workers_probe`) and assert parallel workers ran with 0 re-probes.
        {
            use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

            use crate::oracle::fused::merge::table::MergeTable;

            // Fit fewer than the 128 × 129 distinct pairs so these fixtures
            // exercise parallel refinement after actual root exhaustion.
            let par_ctx = PartitionMergeContext {
                owner_share: super::bounded_test_share(&pool, 1800 * 1024),
                ..par_ctx
            };
            let mut par_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &rider_kinds, 1, false);
            let mut par_tracked = TrackedReservation::new("test_parallel_owner_fold", &pool);
            par_tracked
                .sync_exact(par_table.allocated_bytes())
                .expect("init par_table res");
            let mut par_stream: DistinctWorkerStream<Int64GroupKey, i64> =
                DistinctWorkerStream::new(plan, false);
            let mut par_stage = DistinctSwwcStage::new(plan);
            let mut par_expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            // 128 groups * 280 pairs = 35,840 pairs (> DISTINCT_DIRECT_THRESHOLD = 32,768).
            for &g in &p0_groups {
                let gk = Int64GroupKey(g);
                let gh = gk.hash_key(&arena, &hasher);
                let _ = par_table
                    .try_probe_or_insert(gk, gh, &rider_kinds, &arena, &hasher, &mut par_tracked, 0)
                    .expect("seed rider group");
                for r in 0..280i64 {
                    let v = (r * 13) % 129;
                    par_stage.push(
                        gk,
                        gh,
                        v,
                        mix_u64(v.cast_unsigned()),
                        &arena,
                        &mut par_stream,
                    );
                    par_expected.entry(g).or_default().insert(v);
                }
            }
            par_stage.flush(&mut par_stream);
            let mut par_parts = par_stream.finish();
            let par_p0 = std::mem::take(&mut par_parts[0]);
            let workers_probe = AtomicUsize::new(0);
            DistinctPartitionChunks::I64(par_p0)
                .fold_into_merge_table_with_threshold(
                    0,
                    &mut par_table,
                    &par_ctx,
                    (&mut par_tracked, 0),
                    64,
                    Some(&workers_probe),
                )
                .expect("parallel owner-region fold must succeed");
            assert!(
                workers_probe.load(AtomicOrdering::SeqCst) > 0,
                "parallel owner-region workers must execute"
            );
            assert_eq!(
                par_table.post_dedup_group_reprobes(),
                0,
                "parallel owner-region fold must fold into direct-indexed slots with 0 MergeTable re-probes"
            );
            let drained = par_table
                .try_drain_groups(&mut par_tracked, 0, None)
                .expect("drain parallel owner-region fold groups");
            assert_eq!(drained.len(), p0_groups.len());
            for g in &drained {
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(par_expected[&g.key.0].len()).expect("fits")
                );
            }
            drop(drained);
            drop(par_table);
            drop(par_tracked);
            assert_eq!(pool.reserved(), 0);

            // Empty-table parallel folding with shared groups across 4
            // overlapping input chunks: group-hash sub-bucketing guarantees
            // each group belongs to strictly 1 worker (`post_dedup_group_reprobes == 0`).
            let mut empty_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &[], 1, false);
            let mut empty_tracked =
                TrackedReservation::new("test_empty_parallel_group_fold", &pool);
            empty_tracked
                .sync_exact(empty_table.allocated_bytes())
                .expect("init empty_table res");
            let mut overlapping_chunks = Vec::new();
            let mut empty_expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            for chunk_idx in 0..4i64 {
                let mut s: DistinctWorkerStream<Int64GroupKey, i64> =
                    DistinctWorkerStream::new(plan, false);
                let mut st = DistinctSwwcStage::new(plan);
                for &g in &p0_groups {
                    let gk = Int64GroupKey(g);
                    let gh = gk.hash_key(&arena, &hasher);
                    for r in 0..70i64 {
                        let v = (r * 13 + chunk_idx * 17) % 129;
                        st.push(gk, gh, v, mix_u64(v.cast_unsigned()), &arena, &mut s);
                        empty_expected.entry(g).or_default().insert(v);
                    }
                }
                st.flush(&mut s);
                let mut parts = s.finish();
                overlapping_chunks.extend(std::mem::take(&mut parts[0]));
            }
            let empty_ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 4,
                cancel: None,
                top_k: None,
                partition_plan: plan,
                owner_share: par_ctx.owner_share,
                phase_grant: None,
            };
            let empty_workers_probe = AtomicUsize::new(0);
            DistinctPartitionChunks::I64(overlapping_chunks.clone())
                .fold_into_merge_table_with_threshold(
                    0,
                    &mut empty_table,
                    &empty_ctx,
                    (&mut empty_tracked, 0),
                    64,
                    Some(&empty_workers_probe),
                )
                .expect("empty-table parallel group-hash fold must succeed");
            assert!(
                empty_workers_probe.load(AtomicOrdering::SeqCst) > 1,
                "empty-table parallel group-hash fold must fan out across multiple workers"
            );
            assert_eq!(
                empty_table.post_dedup_group_reprobes(),
                0,
                "group-hash sub-bucketing must insert every group once with 0 cross-worker re-probes"
            );
            let empty_drained = empty_table
                .try_drain_groups(&mut empty_tracked, 0, None)
                .expect("drain empty-table parallel groups");
            assert_eq!(empty_drained.len(), p0_groups.len());
            for g in &empty_drained {
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(empty_expected[&g.key.0].len()).expect("fits")
                );
            }
            drop(empty_drained);
            drop(empty_table);
            drop(empty_tracked);
            assert_eq!(pool.reserved(), 0);

            // Empty-table `Partial` parallel folding over the same 128 shared
            // groups across 4 overlapping chunks: `LocalGroupValues` groups
            // interleaved survivors per key so `MergeTable` sees 0 re-probes.
            let mut partial_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &[], 1, true);
            let mut partial_tracked =
                TrackedReservation::new("test_empty_parallel_partial_fold", &pool);
            partial_tracked
                .sync_exact(partial_table.allocated_bytes())
                .expect("init partial_table res");
            let partial_ctx = PartitionMergeContext {
                mode: AggregateOutputMode::Partial,
                owner_share: super::bounded_test_share(&pool, 3840 * 1024),
                ..empty_ctx
            };
            let partial_workers_probe = AtomicUsize::new(0);
            DistinctPartitionChunks::I64(overlapping_chunks)
                .fold_into_merge_table_with_threshold(
                    0,
                    &mut partial_table,
                    &partial_ctx,
                    (&mut partial_tracked, 0),
                    64,
                    Some(&partial_workers_probe),
                )
                .expect("empty-table Partial parallel fold must succeed");
            assert!(
                partial_workers_probe.load(AtomicOrdering::SeqCst) > 1,
                "empty-table Partial parallel fold must fan out across multiple workers"
            );
            assert_eq!(
                partial_table.post_dedup_group_reprobes(),
                0,
                "empty-table Partial parallel fold must insert every group once with 0 re-probes"
            );
            let partial_drained = partial_table
                .try_drain_groups(&mut partial_tracked, 0, None)
                .expect("drain empty-table Partial parallel groups");
            assert_eq!(partial_drained.len(), p0_groups.len());
            for g in &partial_drained {
                assert_eq!(g.distinct_values[0].len(), empty_expected[&g.key.0].len());
            }
            drop(partial_drained);
            drop(partial_table);
            drop(partial_tracked);
            assert_eq!(pool.reserved(), 0);
        }
    }

    // 7. GroupedDict (Q13 shape) integrated owner folding + tight-pool OOM settlement.
    {
        let grouped_dict_spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Utf8)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                val_kind: DistinctValKind::I64,
                data_type: DataType::Int64,
            }],
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Single,
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "phrase",
                DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("user_id", DataType::Int64, true),
        ]));
        let make_dict_batch = |dict_vals: &[&str], rows: &[(Option<u32>, Option<i64>)]| {
            let vals = Arc::new(StringArray::from(dict_vals.to_vec()));
            let keys = UInt32Array::from(rows.iter().map(|(k, _)| *k).collect::<Vec<_>>());
            let dict_arr = Arc::new(
                arrow::array::DictionaryArray::<arrow::datatypes::UInt32Type>::try_new(keys, vals)
                    .expect("dict array"),
            );
            let uids = Arc::new(Int64Array::from(
                rows.iter().map(|(_, u)| *u).collect::<Vec<_>>(),
            ));
            RecordBatch::try_new(Arc::clone(&schema), vec![dict_arr, uids]).expect("batch")
        };

        let b0 = make_dict_batch(
            &["", "hot", "cold"],
            &[
                (Some(0), Some(10)),
                (Some(0), Some(10)),
                (Some(1), Some(1)),
                (Some(1), Some(2)),
                (Some(1), None),
                (None, Some(99)),
            ],
        );
        let b1 = make_dict_batch(
            &["hot", "extra", ""],
            &[
                (Some(0), Some(2)),
                (Some(0), Some(3)),
                (Some(1), Some(7)),
                (Some(2), Some(11)),
            ],
        );

        let mut w0 = FusedDistinctAggregator::new_for_worker(
            grouped_dict_spec.clone(),
            Arc::clone(&pool),
            None,
            0,
        );
        let mut w1 = FusedDistinctAggregator::new_for_worker(
            grouped_dict_spec.clone(),
            Arc::clone(&pool),
            None,
            1,
        );
        w0.ingest_batch(&b0).expect("w0 grouped dict");
        w1.ingest_batch(&b1).expect("w1 grouped dict");
        let (batch, res) = merge_workers_parallel(
            grouped_dict_spec.clone(),
            vec![w0, w1],
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            2,
            None,
            None,
        )
        .await
        .expect("grouped dict merge");
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("group utf8");
        let d_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("distinct i64");
        let c_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count i64");
        let mut got: HashMap<Option<String>, (i64, i64)> = HashMap::new();
        for r in 0..batch.num_rows() {
            let k = (!g_col.is_null(r)).then(|| g_col.value(r).to_owned());
            got.insert(k, (d_col.value(r), c_col.value(r)));
        }
        assert_eq!(got.get(&Some(String::new())), Some(&(2, 3)));
        assert_eq!(got.get(&Some("hot".to_owned())), Some(&(3, 5)));
        assert_eq!(got.get(&Some("extra".to_owned())), Some(&(1, 1)));
        assert_eq!(got.get(&None), Some(&(1, 1)));
        drop(batch);
        drop(res);
        assert_eq!(pool.reserved(), 0);

        // Tight-pool OOM that PASSES ingest completely and fails cleanly in
        // `merge_workers_parallel` (Partial mode forces materialization against
        // the tight query pool), settling `pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
        let tight_cache = Arc::new(DictOwnerRunCache::new(
            16 * 1024 * 1024,
            Some(meta_res.clone()),
        ));
        let mut agg = FusedDistinctAggregator::new_for_worker(
            global_spec.clone(),
            Arc::clone(&tight_pool),
            None,
            0,
        );
        agg.set_owner_run_cache(Arc::clone(&tight_cache));
        for d in &file_dicts {
            agg.ingest_global_full_dict(0, d, 100_000)
                .expect("ingest must succeed under 8 KiB pool so merge stage is tested");
        }
        assert_eq!(agg.owner_run_count(0), 18);
        let Err(err) = merge_workers_parallel(
            global_spec,
            vec![agg],
            AggregateOutputMode::Partial,
            Arc::clone(&tight_pool),
            2,
            None,
            None,
        )
        .await
        else {
            panic!("tight pool must refuse global owner-run merge stage");
        };
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        tight_cache.clear();
        assert_eq!(
            tight_pool.reserved(),
            0,
            "merge-stage tight-pool OOM must settle pool.reserved() == 0"
        );
    }
}

/// End-to-end real persisted compressed Vortex file test proving that
/// global `COUNT(DISTINCT s)` reaches `DictOwnerRunCache` through the real
/// SQL/DataFusion planner (`fuse_vortex_plans` + production
/// `BifrostStorage` / `ImmutableFileCache` / `DecodedOnPairCache` /
/// `FrontCodedDictSession`) with zero row-code visits and zero query-arena
/// byte copies on both cold and warm runs, while filtered, partial, and
/// unreferenced queries retain exact counted fallback and zero-leak OOM
/// settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_compressed_vortex_global_distinct_reaches_owner_runs_with_zero_row_visits() {
    use std::any::Any;
    use std::collections::HashSet;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
    use arrow::record_batch::RecordBatch;
    use datafusion::catalog::Session;
    use datafusion::datasource::{TableProvider, TableType};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex_datafusion::VortexAccessPlan;
    use wyrd_spec::DataTenantId;

    use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
    use crate::oracle::BifrostIcebergStorage;
    use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
    use crate::oracle::fused::distinct_exec::{
        ARENA_COPIED_BYTES_METRIC, FALLBACK_HITS_METRIC, FULL_DICT_OWNER_RUN_HITS_METRIC,
        FusedDistinctRidersExec, ROW_CODE_VISITS_METRIC,
    };
    use crate::oracle::fused::planner::fuse_vortex_plans;
    use crate::oracle::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
    use crate::resources::{OracleResources, OracleSessionShape};
    use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    /// Recursively sums `metric_name` across every [`FusedDistinctRidersExec`]
    /// node in `plan`.
    fn sum_distinct_metric(plan: &Arc<dyn ExecutionPlan>, metric_name: &str) -> usize {
        let mut total = 0usize;
        if (plan.as_ref() as &dyn Any).is::<FusedDistinctRidersExec>()
            && let Some(metrics) = plan.metrics()
        {
            total =
                total.saturating_add(metrics.sum_by_name(metric_name).map_or(0, |v| v.as_usize()));
        }
        for child in plan.children() {
            total = total.saturating_add(sum_distinct_metric(child, metric_name));
        }
        total
    }

    /// Returns `true` if `plan` or any descendant is a
    /// [`FusedDistinctRidersExec`].
    fn has_fused_distinct_exec(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if (plan.as_ref() as &dyn Any).is::<FusedDistinctRidersExec>() {
            return true;
        }
        plan.children().iter().any(|c| has_fused_distinct_exec(c))
    }

    /// Minimal [`TableProvider`] serving persisted warehouse Vortex files
    /// through the production [`vortex_source_with_options`] and
    /// [`hot_file_scan`] seam.
    #[derive(Debug)]
    struct PersistedWarehouseTable {
        /// Logical Arrow schema of the persisted files.
        schema: SchemaRef,
        /// Production warehouse owning the object store and caches.
        warehouse: Arc<BifrostIcebergStorage>,
        /// Tenant identity used for cache keying and seal validation.
        tenant: DataTenantId,
        /// Ordered `(location, size_bytes)` descriptors of persisted files.
        files: Vec<(String, usize)>,
    }

    #[async_trait::async_trait]
    impl TableProvider for PersistedWarehouseTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        /// Reports inexact filter pushdown so DataFusion retains an exact
        /// post-scan filter while forwarding predicates to the Vortex source.
        ///
        /// # Errors
        ///
        /// Never returns an error.
        fn supports_filters_pushdown(
            &self,
            filters: &[&Expr],
        ) -> datafusion::error::Result<Vec<TableProviderFilterPushDown>> {
            Ok(vec![TableProviderFilterPushDown::Inexact; filters.len()])
        }

        /// Builds a production [`hot_file_scan`] plan (wrapped in a projection
        /// when `projection` is `Some`) over [`Self::files`].
        ///
        /// # Errors
        ///
        /// Returns a DataFusion error if constructing the file scan or
        /// projection plan fails.
        async fn scan(
            &self,
            _state: &dyn Session,
            projection: Option<&[usize]>,
            _filters: &[Expr],
            _limit: Option<usize>,
        ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
                self.tenant,
                &self.schema,
                true,
                None,
            );
            let hot_files = self
                .files
                .iter()
                .map(|(location, size_bytes)| HotFileSource {
                    location: location.clone(),
                    size_bytes: *size_bytes,
                    row_count: None,
                    event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
                })
                .collect();
            let plan = hot_file_scan(
                source,
                hot_files,
                &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
                &self.schema,
                None,
                &Arc::new(OracleSessionShape::for_test().config_options()),
                Some(2),
            )?;
            if let Some(indices) = projection {
                let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> =
                    indices
                        .iter()
                        .map(|&idx| {
                            let field = self.schema.field(idx);
                            (
                                Arc::new(datafusion::physical_expr::expressions::Column::new(
                                    field.name(),
                                    idx,
                                ))
                                    as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                                field.name().clone(),
                            )
                        })
                        .collect();
                return Ok(Arc::new(
                    datafusion::physical_plan::projection::ProjectionExec::try_new(exprs, plan)?,
                ));
            }
            Ok(plan)
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = OracleResources::for_test();
    let managed_bytes = oracle
        .snapshot()
        .expect("oracle resource snapshot")
        .plan
        .managed_memory_bytes as u64;
    let policy =
        BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
            .expect("resolve storage policy");
    let storage = BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: dir.path().to_path_buf(),
        },
        policy,
    )
    .expect("create local BifrostStorage")
    .with_oracle_caches(&oracle.metadata())
    .expect("wire oracle caches");
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", dir.path().display()),
    ));
    let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id");
    let store = Arc::clone(warehouse.storage().objects());
    let onpair_cache = warehouse
        .storage()
        .decoded_onpair_cache()
        .expect("decoded_onpair_cache must be enabled")
        .clone();
    let owner_run_cache = Arc::clone(onpair_cache.owner_run_cache());

    let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)]));

    // Write 2 real compressed two-layer Vortex files using the production
    // `BifrostVortexWriter` (`two_layer_compact: true`) of 80,000 rows each
    // (160,000 total rows > 65,536-row scan split boundary) with repeated
    // codes, empty strings "", NULLs, and overlapping vocabularies.
    let mut expected_all: HashSet<String> = HashSet::new();
    let mut expected_non_empty: HashSet<String> = HashSet::new();
    let mut persisted_files: Vec<(String, usize)> = Vec::new();
    let vocab_a: Vec<String> = std::iter::once(String::new())
        .chain((0..250).map(|i| format!("search-phrase-shared-{i:04}")))
        .chain((0..250).map(|i| format!("search-phrase-file0-only-{i:04}")))
        .collect();
    let vocab_b: Vec<String> = std::iter::once(String::new())
        .chain((0..250).map(|i| format!("search-phrase-shared-{i:04}")))
        .chain((0..250).map(|i| format!("search-phrase-file1-only-{i:04}")))
        .collect();

    for (file_idx, vocab) in [&vocab_a, &vocab_b].into_iter().enumerate() {
        let n = 80_000usize;
        let mut vals: Vec<Option<&str>> = Vec::with_capacity(n);
        for i in 0..n {
            if i % 17 == 0 {
                vals.push(None);
            } else {
                // First 5 rows in file 0 reference only vocab[1] so a
                // partial VortexAccessPlan 0..5 omits 500 unreferenced entries.
                let s = if file_idx == 0 && i < 5 {
                    vocab[1].as_str()
                } else {
                    vocab[i % vocab.len()].as_str()
                };
                expected_all.insert(s.to_owned());
                if !s.is_empty() {
                    expected_non_empty.insert(s.to_owned());
                }
                vals.push(Some(s));
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vals)) as ArrayRef],
        )
        .expect("record batch");
        let loc = format!("{tenant}/hits_distinct_part_{file_idx}.vortex");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            &loc,
            VortexWriterOptions {
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open two-layer BifrostVortexWriter");
        writer.write(&batch).expect("write batch");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex file");
        let size_bytes = raw_bytes.len();
        let obj_path = ObjPath::from(loc.clone());
        store
            .put(&obj_path, bytes::Bytes::from(raw_bytes).into())
            .await
            .expect("put compressed vortex");
        persisted_files.push((loc, size_bytes));
    }

    let run_sql = |sql: &str, pool_bytes: usize, fuse: bool| {
        let warehouse = Arc::clone(&warehouse);
        let schema = Arc::clone(&schema);
        let files = persisted_files.clone();
        let sql = sql.to_owned();
        async move {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_bytes));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                runtime,
            );
            ctx.register_table(
                "t",
                Arc::new(PersistedWarehouseTable {
                    schema,
                    warehouse,
                    tenant,
                    files,
                }),
            )
            .expect("register table");
            let raw_plan = ctx
                .sql(&sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("physical plan");
            let plan = if fuse {
                fuse_vortex_plans(raw_plan)
            } else {
                raw_plan
            };
            bind_plan_attempt_context(plan.as_ref(), None, Some(Arc::clone(&pool)));
            let res = collect(Arc::clone(&plan), ctx.task_ctx()).await;
            (plan, res, pool)
        }
    };

    // Reference un-fused DataFusion COUNT(DISTINCT s) for exact parity.
    let (_, df_all_res, df_pool) =
        run_sql("SELECT COUNT(DISTINCT s) FROM t", 128 << 20, false).await;
    let df_all = df_all_res.expect("df unfiltered")[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(df_all, i64::try_from(expected_all.len()).expect("fits"));
    assert_eq!(df_pool.reserved(), 0);

    // 1. Cold execution through fuse_vortex_plans + shared DecodedOnPairCache.
    let builds_before_cold = owner_run_cache.owner_run_builds();
    let (cold_plan, cold_res, cold_pool) =
        run_sql("SELECT COUNT(DISTINCT s) FROM t", 128 << 20, true).await;
    assert!(
        has_fused_distinct_exec(&cold_plan),
        "query must fuse into FusedDistinctRidersExec"
    );
    let cold_batches = cold_res.expect("cold fused execution");
    let cold_cnt = cold_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        cold_cnt, df_all,
        "cold COUNT(DISTINCT) parity vs DataFusion"
    );
    let cold_owner_hits = sum_distinct_metric(&cold_plan, FULL_DICT_OWNER_RUN_HITS_METRIC);
    let cold_row_visits = sum_distinct_metric(&cold_plan, ROW_CODE_VISITS_METRIC);
    let cold_arena_bytes = sum_distinct_metric(&cold_plan, ARENA_COPIED_BYTES_METRIC);
    let cold_fallbacks = sum_distinct_metric(&cold_plan, FALLBACK_HITS_METRIC);
    assert!(
        cold_owner_hits > 0,
        "cold real compressed Vortex scan must admit full-dict owner runs \
             (hits={cold_owner_hits}, row_visits={cold_row_visits}, arena_bytes={cold_arena_bytes}, \
             fallbacks={cold_fallbacks}, builds={}, onpair_stats={:?}, file_cache_stats={:?})",
        owner_run_cache.owner_run_builds(),
        onpair_cache.stats(),
        warehouse
            .storage()
            .immutable_file_cache()
            .map(|c| c.dict_hot_path_stats()),
    );
    assert_eq!(
        cold_row_visits, 0,
        "cold proven full-dict owner-run scan must visit zero row codes"
    );
    assert_eq!(
        cold_arena_bytes, 0,
        "cold proven full-dict owner-run scan must copy zero bytes into query arena"
    );
    assert_eq!(
        cold_fallbacks, 0,
        "cold proven full-dict scan must have zero fallbacks"
    );
    assert!(
        owner_run_cache.owner_run_builds() > builds_before_cold,
        "cold execution must build cached owner runs"
    );
    drop(cold_batches);
    assert_eq!(cold_pool.reserved(), 0);

    // 2. Second warm execution: owner_run_builds delta == 0, evictions delta == 0,
    //    row_code_visits == 0, arena_copied_bytes == 0.
    let builds_before_warm = owner_run_cache.owner_run_builds();
    let evictions_before_warm = owner_run_cache.owner_run_evictions();
    let (warm_plan, warm_res, warm_pool) =
        run_sql("SELECT COUNT(DISTINCT s) FROM t", 128 << 20, true).await;
    let warm_batches = warm_res.expect("warm fused execution");
    let warm_cnt = warm_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        warm_cnt, df_all,
        "warm COUNT(DISTINCT) parity vs DataFusion"
    );
    assert_eq!(
        owner_run_cache.owner_run_builds() - builds_before_warm,
        0,
        "warm execution must reuse cached owner runs with zero rebuilds"
    );
    assert_eq!(
        owner_run_cache.owner_run_evictions() - evictions_before_warm,
        0,
        "warm execution within capacity must incur zero evictions"
    );
    assert!(
        sum_distinct_metric(&warm_plan, FULL_DICT_OWNER_RUN_HITS_METRIC) > 0,
        "warm execution must hit full-dict owner runs"
    );
    assert_eq!(
        sum_distinct_metric(&warm_plan, ROW_CODE_VISITS_METRIC),
        0,
        "warm execution must visit zero row codes"
    );
    assert_eq!(
        sum_distinct_metric(&warm_plan, ARENA_COPIED_BYTES_METRIC),
        0,
        "warm execution must copy zero bytes into query arena"
    );
    assert_eq!(
        sum_distinct_metric(&warm_plan, FALLBACK_HITS_METRIC),
        0,
        "warm execution must have zero fallbacks"
    );
    drop(warm_batches);
    assert_eq!(warm_pool.reserved(), 0);

    // 3. Filtered query: must take exact counted fallback with exact parity.
    let (_, df_filt_res, df_filt_pool) = run_sql(
        "SELECT COUNT(DISTINCT s) FROM t WHERE s <> ''",
        128 << 20,
        false,
    )
    .await;
    let df_filt = df_filt_res.expect("df filtered")[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        df_filt,
        i64::try_from(expected_non_empty.len()).expect("fits")
    );
    assert_eq!(df_filt_pool.reserved(), 0);

    let (filt_plan, filt_res, filt_pool) = run_sql(
        "SELECT COUNT(DISTINCT s) FROM t WHERE s <> ''",
        128 << 20,
        true,
    )
    .await;
    let filt_batches = filt_res.expect("fused filtered execution");
    let filt_cnt = filt_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(filt_cnt, df_filt, "filtered COUNT(DISTINCT) parity");
    assert!(
        sum_distinct_metric(&filt_plan, FALLBACK_HITS_METRIC) > 0,
        "filtered query must take counted fallback"
    );
    assert!(
        sum_distinct_metric(&filt_plan, ROW_CODE_VISITS_METRIC) > 0,
        "filtered query must visit row codes on fallback"
    );
    assert_eq!(
        sum_distinct_metric(&filt_plan, FULL_DICT_OWNER_RUN_HITS_METRIC),
        0,
        "filtered query must not attach unfiltered full-dict owner runs"
    );
    drop(filt_batches);
    assert_eq!(filt_pool.reserved(), 0);

    // 4. Partial VortexAccessPlan (rows 0..5 of file 0) must deny full-dict
    //    admission, take counted fallback, and count only the 1 referenced
    //    non-null value (never the 500 unreferenced dictionary entries).
    {
        use datafusion::common::tree_node::{Transformed, TreeNode as _};
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::physical_plan::FileGroup;

        let partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&partial_pool))
            .build_arc()
            .expect("runtime");
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        ctx.register_table(
            "t",
            Arc::new(PersistedWarehouseTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&warehouse),
                tenant,
                files: vec![persisted_files[0].clone()],
            }),
        )
        .expect("register");
        let raw_plan = ctx
            .sql("SELECT COUNT(DISTINCT s) FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(raw_plan);
        let meta0 = store
            .head(&ObjPath::from(persisted_files[0].0.clone()))
            .await
            .expect("head file 0");
        let mut pf_partial = PartitionedFile::from(meta0);
        pf_partial
            .extensions
            .insert(VortexAccessPlan::default().with_row_range(0..5));
        let partial_plan = fused
            .transform_down(|node| {
                if let Some(exec) =
                    (node.as_ref() as &dyn Any).downcast_ref::<FusedDistinctRidersExec>()
                {
                    let mut spec = (**exec.spec()).clone();
                    spec.file_scan_config.file_groups =
                        vec![FileGroup::new(vec![pf_partial.clone()])];
                    let rebuilt = FusedDistinctRidersExec::from_spec(spec);
                    return Ok(Transformed::yes(Arc::new(rebuilt)));
                }
                Ok(Transformed::no(node))
            })
            .expect("rewrite partial plan")
            .data;
        bind_plan_attempt_context(partial_plan.as_ref(), None, Some(Arc::clone(&partial_pool)));
        let partial_batches = collect(Arc::clone(&partial_plan), ctx.task_ctx())
            .await
            .expect("execute partial access plan");
        let partial_cnt = partial_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            partial_cnt, 1,
            "partial VortexAccessPlan 0..5 must count only referenced entry, never unreferenced dict entries"
        );
        assert!(
            sum_distinct_metric(&partial_plan, FALLBACK_HITS_METRIC) > 0,
            "partial VortexAccessPlan must take counted fallback"
        );
        assert_eq!(
            sum_distinct_metric(&partial_plan, FULL_DICT_OWNER_RUN_HITS_METRIC),
            0,
            "partial VortexAccessPlan must never admit full-dict owner runs"
        );
        drop(partial_batches);
        assert_eq!(partial_pool.reserved(), 0);
    }

    // 5. Explicit persisted Vortex denial cases:
    //    (a) all-NULL codes over a non-empty dictionary value table,
    //    (b) non-null dictionary value referenced only by invalid/NULL codes,
    //    (c) dictionary with `all_values_referenced == false` (unreferenced value).
    //    Each must decline full-dict owner runs, take counted fallback, match
    //    exact SQL COUNT(DISTINCT), and settle `pool.reserved() == 0`.
    {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use url::Url;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::dict::{DictArrayExt as _, DictArraySlotsExt as _};
        use vortex::array::arrays::{
            Dict, DictArray, PrimitiveArray, StructArray as VortexStructArray, VarBinArray,
        };
        use vortex::array::dtype::{DType, FieldNames, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex_datafusion::VortexFormat;

        let deny_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let deny_session = crate::oracle::vortex_scan::with_session_decoded_onpair_cache(
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
            Arc::clone(&onpair_cache),
        );
        // Use `FlatLayoutStrategy::default()` directly (no `ConstantStrategy` or
        // `DictStrategy` re-encoding) so all-NULL codes, null-only-referenced
        // values, and `all_values_referenced == false` `DictArray`s persist
        // verbatim on disk.
        let flat_strategy: Arc<dyn vortex::layout::LayoutStrategy> =
            Arc::new(FlatLayoutStrategy::default());

        let write_dict_vortex =
            |prefix: &'static str, dict_arr: vortex::array::ArrayRef, len: usize| {
                let store = Arc::clone(&deny_store);
                let session = deny_session.clone();
                let strategy = Arc::clone(&flat_strategy);
                async move {
                    let struct_arr = VortexStructArray::try_new(
                        FieldNames::from(["s"]),
                        vec![dict_arr],
                        len,
                        Validity::NonNullable,
                    )
                    .expect("struct")
                    .into_array();
                    let path = ObjPath::from(format!("{prefix}/part-0.vortex"));
                    let mut writer = ObjectStoreWrite::new(store, &path)
                        .await
                        .expect("open deny writer");
                    session
                        .write_options()
                        .with_strategy(strategy)
                        .write(&mut writer, struct_arr.to_array_stream())
                        .await
                        .expect("write deny vortex");
                    vortex::io::VortexWrite::shutdown(&mut writer)
                        .await
                        .expect("shutdown deny writer");
                }
            };

        let n_rows = 256usize;
        // (a) All-NULL codes over a non-empty dictionary value table.
        {
            let values = VarBinArray::from_iter(
                [Some("phantom_a"), Some("phantom_b")],
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let codes =
                PrimitiveArray::new(Buffer::from_iter(vec![0u32; n_rows]), Validity::AllInvalid)
                    .into_array();
            let dict = DictArray::try_new(codes, values)
                .expect("all-null dict")
                .into_array();
            write_dict_vortex("deny_all_null", dict, n_rows).await;
        }
        // (b) Non-null dictionary value referenced ONLY by invalid/NULL codes.
        {
            let values = VarBinArray::from_iter(
                [Some("valid_alpha"), Some("phantom_null_only")],
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let raw_codes: Vec<u32> = (0..n_rows)
                .map(|i| u32::try_from(i % 2).expect("u32"))
                .collect();
            let validity = Validity::from_iter((0..n_rows).map(|i| i % 2 == 0));
            let codes = PrimitiveArray::new(Buffer::from_iter(raw_codes), validity).into_array();
            let dict = DictArray::try_new(codes, values)
                .expect("null-only-ref dict")
                .into_array();
            write_dict_vortex("deny_null_only_ref", dict, n_rows).await;
        }
        // (c) Dictionary with `all_values_referenced == false` (unreferenced entry).
        {
            let values = VarBinArray::from_iter(
                [Some("alpha"), Some("beta"), Some("unreferenced_gamma")],
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let raw_codes: Vec<u32> = (0..n_rows)
                .map(|i| u32::try_from(i % 2).expect("u32"))
                .collect();
            let codes =
                PrimitiveArray::new(Buffer::from_iter(raw_codes), Validity::AllValid).into_array();
            let dict = DictArray::try_new(codes, values)
                .expect("unreferenced dict")
                .into_array();
            write_dict_vortex("deny_unreferenced", dict, n_rows).await;
        }

        for (prefix, expected_count, expected_validity_kind) in [
            ("deny_all_null", 0i64, "all_invalid"),
            ("deny_null_only_ref", 1i64, "array"),
            ("deny_unreferenced", 2i64, "all_valid"),
        ] {
            // Reopen the persisted Vortex file and explicitly verify the
            // on-disk `DictArray` kept its non-empty values, expected codes
            // validity, and `has_all_values_referenced() == false`.
            {
                use datafusion::datasource::listing::PartitionedFile;
                use futures_util::TryStreamExt as _;
                use vortex::array::arrays::Struct as VortexStruct;
                use vortex::array::arrays::struct_::StructArrayExt as _;

                let obj_path = ObjPath::from(format!("{prefix}/part-0.vortex"));
                let meta = deny_store.head(&obj_path).await.expect("head deny file");
                let pf = PartitionedFile::from(meta);
                let opened = crate::oracle::vortex_scan::open_session_vortex_file(
                    &deny_session,
                    &deny_store,
                    &pf,
                )
                .await
                .expect("reopen deny vortex file");
                let chunks: Vec<vortex::array::ArrayRef> = opened
                    .scan()
                    .expect("scan builder")
                    .into_array_stream()
                    .expect("array stream")
                    .try_collect()
                    .await
                    .expect("collect deny chunks");
                assert_eq!(chunks.len(), 1, "{prefix}: expected 1 persisted chunk");
                let struct_arr = chunks[0]
                    .as_opt::<VortexStruct>()
                    .expect("persisted chunk must be StructArray");
                let dict = struct_arr
                    .unmasked_field(0)
                    .as_opt::<Dict>()
                    .unwrap_or_else(|| {
                        panic!(
                            "{prefix}: persisted column must remain DictArray, got {}",
                            struct_arr.unmasked_field(0).encoding_id()
                        )
                    });
                assert!(
                    !dict.values().is_empty(),
                    "{prefix}: persisted dict must have non-empty values"
                );
                assert!(
                    !dict.has_all_values_referenced(),
                    "{prefix}: persisted dict must keep has_all_values_referenced() == false"
                );
                let codes_validity = dict.codes().validity().expect("codes validity");
                match expected_validity_kind {
                    "all_invalid" => assert!(
                        matches!(codes_validity, Validity::AllInvalid),
                        "{prefix}: expected Validity::AllInvalid, got {codes_validity:?}"
                    ),
                    "array" => assert!(
                        matches!(codes_validity, Validity::Array(_)),
                        "{prefix}: expected Validity::Array(_), got {codes_validity:?}"
                    ),
                    "all_valid" => assert!(
                        matches!(codes_validity, Validity::NonNullable | Validity::AllValid),
                        "{prefix}: expected NonNullable/AllValid, got {codes_validity:?}"
                    ),
                    other => panic!("unexpected validity kind {other}"),
                }
            }
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("deny runtime");
            runtime.register_object_store(
                &Url::parse("memory://deny-dict/").expect("url"),
                Arc::clone(&deny_store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(deny_session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url =
                ListingTableUrl::parse(format!("memory://deny-dict/{prefix}/")).expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("deny listing table"),
            );
            ctx.register_table("t", table).expect("register deny table");
            let plan = fuse_vortex_plans(
                ctx.sql("SELECT COUNT(DISTINCT s) FROM t")
                    .await
                    .expect("deny sql")
                    .create_physical_plan()
                    .await
                    .expect("deny plan"),
            );
            assert!(has_fused_distinct_exec(&plan), "{prefix}: must fuse");
            let batches = collect(Arc::clone(&plan), ctx.task_ctx())
                .await
                .expect("execute deny plan");
            let got = batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64")
                .value(0);
            assert_eq!(
                got, expected_count,
                "{prefix}: exact COUNT(DISTINCT) parity"
            );
            assert!(
                sum_distinct_metric(&plan, FALLBACK_HITS_METRIC) > 0,
                "{prefix}: must take counted fallback"
            );
            assert_eq!(
                sum_distinct_metric(&plan, FULL_DICT_OWNER_RUN_HITS_METRIC),
                0,
                "{prefix}: must not admit full-dict owner runs"
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "{prefix}: pool must settle to 0");
        }
    }

    // 6. Tight-pool OOM on filtered fallback above the 4 KiB worker-init floor
    //    so worker initialization succeeds and OOM triggers during ingestion /
    //    merge, returning `ResourcesExhausted` and settling `pool.reserved() == 0`.
    let (_, oom_res, oom_pool) = run_sql(
        "SELECT COUNT(DISTINCT s) FROM t WHERE s <> ''",
        48 * 1024,
        true,
    )
    .await;
    let err = oom_res.expect_err("48 KiB pool must refuse filtered distinct during ingest/merge");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted under tight pool, got {err:?}"
    );
    assert_eq!(
        oom_pool.reserved(),
        0,
        "tight-pool OOM must settle pool.reserved() == 0"
    );
}

