use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::execution::memory_pool::{MemoryPool, UnboundedMemoryPool};
use vortex::buffer::Buffer;

use super::*;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};

/// Builds an uncached [`RetainedFlatDict`] from UTF-8 dictionary strings
/// for realistic-scale grouped distinct tests.
///
/// # Panics
///
/// Panics if the fixture exceeds the dictionary's 32-bit offset space.
fn make_flat_dictionary(entries: &[String]) -> RetainedFlatDict {
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in entries {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("test dict fits in u32"));
    }
    RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter(offsets),
            bytes,
            is_binary: false,
            is_sorted: false,
            empty_code: entries
                .iter()
                .position(String::is_empty)
                .map(|p| u32::try_from(p).expect("index fits in u32")),
        },
        reservation: None,
    }))
}

/// Collects `count` distinct non-null `i64` group keys that hash into
/// partition 0 of a 5-bit [`PartitionPlan`].
fn collect_p0_int64_groups(
    count: usize,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> Vec<Option<i64>> {
    let mask = PartitionPlan::with_bits(5).mask;
    let mut groups = Vec::with_capacity(count);
    let mut candidate = 0i64;
    while groups.len() < count {
        let gk = Int64GroupKey(Some(candidate));
        if (gk.hash_key(arena, hasher) & mask) == 0 {
            groups.push(Some(candidate));
        }
        candidate += 1;
    }
    groups
}

/// Resolves a [`DictCodeRef`] to its UTF-8 string label or `None` for SQL
/// `NULL`.
///
/// # Panics
///
/// Panics if a non-null dictionary entry is not valid UTF-8.
fn dict_code_label(dict_reg: &DictRegistry, code: DictCodeRef) -> Option<String> {
    if code.is_null() {
        None
    } else {
        Some(String::from_utf8(dict_reg.get_bytes(code).to_vec()).expect("utf8"))
    }
}

/// Builds a [`DictMergeContext`] from a test's [`DedupContext`] and
/// [`DictRegistry`].
fn build_test_dict_merge_ctx<'a>(
    rider_kinds: &'a [RiderKind],
    mode: AggregateOutputMode,
    dict_reg: &'a DictRegistry,
    dedup_ctx: &'a DedupContext<'a>,
) -> DictMergeContext<'a> {
    DictMergeContext {
        rider_kinds,
        num_distincts: 1,
        mode,
        arena: dedup_ctx.arena,
        dicts: dict_reg,
        hasher: dedup_ctx.hasher,
        memory_pool: dedup_ctx.memory_pool,
        ingest_res: dedup_ctx.ingest_res,
        cancel: dedup_ctx.cancel,
        owner_share: dedup_ctx.owner_share,
        phase_grant: dedup_ctx.phase_grant,
        diagnostics: None,
    }
}

/// Builds 4 overlapping worker chunks (`> 512,000` pairs) with uniform and
/// hot-group skew for partition-0 `Int64GroupKey` groups.
///
/// # Panics
///
/// Panics if the generated pair count does not exceed the parallel threshold.
fn build_overlapping_int64_chunks(
    p0_groups: &[Option<i64>],
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> (
    DistinctPairBuckets<Int64GroupKey, i64>,
    HashMap<Option<i64>, HashSet<i64>>,
) {
    let hot_group = p0_groups[0];
    let mut overlapping_chunks: DistinctPairBuckets<Int64GroupKey, i64> = Vec::new();
    let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    let mut total_emitted = 0usize;
    for worker in 0..4i64 {
        let mut chunk = Vec::with_capacity(136_000);
        for (gi, &g) in p0_groups.iter().enumerate() {
            let gk = Int64GroupKey(g);
            let gh = gk.hash_key(arena, hasher);
            for r in 0..500i64 {
                let v = (r * 7 + worker * 13 + i64::try_from(gi).expect("fits")) % 199;
                let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
                chunk.push(DistinctPair::new(gk, v, ph));
                expected.entry(g).or_default().insert(v);
                total_emitted += 1;
            }
        }
        let hot_gk = Int64GroupKey(hot_group);
        let hot_gh = hot_gk.hash_key(arena, hasher);
        for r in 0..8_000i64 {
            let v = 10_000 + ((r * 11 + worker * 5) % 4_000);
            let ph = combine_pair_hash(hot_gh, mix_u64(v.cast_unsigned()));
            chunk.push(DistinctPair::new(hot_gk, v, ph));
            expected.entry(hot_group).or_default().insert(v);
            total_emitted += 1;
        }
        overlapping_chunks.push(chunk);
    }
    assert!(total_emitted > 512_000, "must cross parallel threshold");
    (overlapping_chunks, expected)
}

/// Verifies empty-table parallel `Int64GroupKey` folding across 4 overlapping
/// workers (`> 512,000` pairs) with bounded per-leaf lookup counts.
///
/// # Panics
///
/// Panics if parallel fanout, telemetry, lookup bounds, or counts fail.
fn assert_empty_table_parallel_int64_fold(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    reset_distinct_fold_telemetry();
    let p0_groups = collect_p0_int64_groups(256, arena, hasher);
    let (overlapping_chunks, expected) = build_overlapping_int64_chunks(&p0_groups, arena, hasher);

    let mut empty_table =
        MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &[], 1, false);
    let mut empty_tracked = TrackedReservation::new("grouped_fold::empty_parallel", pool);
    empty_tracked
        .sync_exact(empty_table.allocated_bytes())
        .expect("init empty_table res");
    let empty_ctx = PartitionMergeContext {
        rider_kinds: &[],
        num_distincts: 1,
        mode: AggregateOutputMode::Single,
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: bounded_test_share(pool, 4096 * 1024),
        phase_grant: None,
    };
    let workers_probe = AtomicUsize::new(0);
    let mut scratch = PairScratch::new(
        overlapping_chunks.iter().map(Vec::len).sum(),
        empty_ctx.owner_share.bytes(),
    );
    fold_partition_into_merge_table(
        overlapping_chunks,
        0,
        &mut empty_table,
        &empty_ctx,
        (&mut empty_tracked, 0),
        &mut scratch,
        (512_000, Some(&workers_probe)),
    )
    .expect("empty-table parallel fold must succeed");
    drop(scratch);

    let snap = snapshot_distinct_fold_telemetry();
    assert!(
        workers_probe.load(AtomicOrdering::SeqCst) > 1,
        "parallel empty-table fold must run across multiple workers"
    );
    assert_eq!(
        snap.routed_records, 0,
        "bounded owner-region fold must not allocate or route repartition buckets"
    );
    assert_eq!(
        snap.histogram_group_hash_evals, 0,
        "bounded owner-region fold must perform 0 scatter histogram group-hash evals"
    );
    assert!(
        empty_table.post_dedup_group_reprobes() <= p0_groups.len() * 8,
        "bounded per-leaf owner-region fold must keep group reprobes bounded by leaf count (got {})",
        empty_table.post_dedup_group_reprobes()
    );
    assert!(
        empty_table.group_table_lookups() >= p0_groups.len()
            && empty_table.group_table_lookups() <= p0_groups.len() * 8,
        "empty-table parallel bounded owner-region fold must batch per leaf (got {} lookups for {} groups)",
        empty_table.group_table_lookups(),
        p0_groups.len()
    );

    let drained = empty_table
        .try_drain_groups(&mut empty_tracked, 0, None)
        .expect("drain empty_table");
    assert_eq!(drained.len(), p0_groups.len());
    for g in &drained {
        assert_eq!(
            g.distinct_counts[0],
            u64::try_from(expected[&g.key.0].len()).expect("fits")
        );
    }
    drop(drained);
    drop(empty_table);
    drop(empty_tracked);
    assert_eq!(pool.reserved(), 0);
}

/// Builds 4 worker chunks (`> 512,000` `i32` pairs) touching only `touched_groups`
/// with a hot first group.
///
/// # Panics
///
/// Panics if the generated pair count does not exceed the parallel threshold.
fn build_rider_sparse_int32_chunks(
    touched_groups: &[Option<i64>],
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> (
    DistinctPairBuckets<Int64GroupKey, i32>,
    HashMap<Option<i64>, HashSet<i32>>,
) {
    let mut chunks: DistinctPairBuckets<Int64GroupKey, i32> = Vec::new();
    let mut expected: HashMap<Option<i64>, HashSet<i32>> = HashMap::new();
    let mut total_pairs = 0usize;
    for worker in 0..4i32 {
        let mut chunk = Vec::with_capacity(130_000);
        for (gi, &g) in touched_groups.iter().enumerate() {
            let gk = Int64GroupKey(g);
            let gh = gk.hash_key(arena, hasher);
            for r in 0..250i32 {
                let v = (r * 5 + worker * 17 + i32::try_from(gi).expect("fits")) % 113;
                let ph = combine_pair_hash(gh, mix_u64(i64::from(v).cast_unsigned()));
                chunk.push(DistinctPair::new(gk, v, ph));
                expected.entry(g).or_default().insert(v);
                total_pairs += 1;
            }
        }
        let hot_gk = Int64GroupKey(touched_groups[0]);
        let hot_gh = hot_gk.hash_key(arena, hasher);
        for r in 0..5_000i32 {
            let v = 10_000 + ((r * 3 + worker * 7) % 1_500);
            let ph = combine_pair_hash(hot_gh, mix_u64(i64::from(v).cast_unsigned()));
            chunk.push(DistinctPair::new(hot_gk, v, ph));
            expected.entry(touched_groups[0]).or_default().insert(v);
            total_pairs += 1;
        }
        chunks.push(chunk);
    }
    assert!(total_pairs > 512_000, "must cross parallel threshold");
    (chunks, expected)
}

/// Verifies rider-populated parallel sparse slot-delta folding over 20,000
/// seeded groups when only 500 groups receive distinct pairs.
///
/// # Panics
///
/// Panics if sparse slot-delta invariants, lookup instrumentation, or counts
/// fail.
fn assert_rider_populated_parallel_sparse_fold(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    reset_distinct_fold_telemetry();
    let rider_kinds = [RiderKind::CountStar];
    let existing_groups = 20_000usize;
    let mut rider_table =
        MergeTable::<Int64GroupKey>::with_capacity(existing_groups, &rider_kinds, 1, false);
    let mut rider_tracked = TrackedReservation::new("grouped_fold::rider_parallel", pool);
    rider_tracked
        .sync_exact(rider_table.allocated_bytes())
        .expect("init rider_table res");

    let seed_ctx = PartitionMergeContext::for_table_test(&rider_kinds, arena, hasher, pool);
    let p0_seeded = collect_p0_int64_groups(existing_groups, arena, hasher);
    for &g in &p0_seeded {
        let gk = Int64GroupKey(g);
        let gh = gk.hash_key(arena, hasher);
        let _ = rider_table
            .try_probe_or_insert(gk, gh, &seed_ctx, &mut rider_tracked, 0)
            .expect("seed rider group");
    }
    assert_eq!(rider_table.len(), existing_groups);
    assert_eq!(rider_table.group_table_lookups(), 0);

    let touched_groups = &p0_seeded[..500];
    let (chunks, expected) = build_rider_sparse_int32_chunks(touched_groups, arena, hasher);
    let par_ctx = PartitionMergeContext {
        rider_kinds: &rider_kinds,
        num_distincts: 1,
        mode: AggregateOutputMode::Single,
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: bounded_test_share(pool, 4096 * 1024),
        phase_grant: None,
    };
    let workers_probe = AtomicUsize::new(0);
    let mut scratch = PairScratch::new(
        chunks.iter().map(Vec::len).sum(),
        par_ctx.owner_share.bytes(),
    );
    fold_partition_into_merge_table(
        chunks,
        0,
        &mut rider_table,
        &par_ctx,
        (&mut rider_tracked, 0),
        &mut scratch,
        (512_000, Some(&workers_probe)),
    )
    .expect("rider-populated parallel sparse fold must succeed");
    drop(scratch);

    let snap = snapshot_distinct_fold_telemetry();
    assert!(
        workers_probe.load(AtomicOrdering::SeqCst) > 1,
        "rider-populated parallel fold must run across multiple workers"
    );
    assert_eq!(snap.dense_slot_delta_initialized_bytes, 0);
    assert_eq!(snap.dense_slot_delta_scan_visits, 0);
    assert!(
        snap.sparse_slot_delta_merged_entries > 0
            && snap.sparse_slot_delta_merged_entries <= 4 * touched_groups.len()
            && snap.sparse_slot_delta_merged_entries < existing_groups,
        "sparse slot-delta merge must visit O(touched_slots) ({}) rather than O(workers * existing_groups) ({})",
        snap.sparse_slot_delta_merged_entries,
        4 * existing_groups
    );
    assert!(
        rider_table.group_table_lookups() > 0,
        "find_slot must accurately record real group-table lookups (not 0)"
    );
    assert_eq!(rider_table.post_dedup_group_reprobes(), 0);

    let drained = rider_table
        .try_drain_groups(&mut rider_tracked, 0, None)
        .expect("drain rider_table");
    assert_eq!(drained.len(), existing_groups);
    for g in &drained {
        let exp = expected.get(&g.key.0).map_or(0, HashSet::len);
        assert_eq!(g.distinct_counts[0], u64::try_from(exp).expect("fits"));
    }
    drop(drained);
    drop(rider_table);
    drop(rider_tracked);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies direct (`<= 32,768`) `try_fold_distinct_one` lookup recording and
/// exactness under 100% forced `pair_hash` collisions.
///
/// # Panics
///
/// Panics if lookup counts, distinct counts, or memory release fail.
fn assert_direct_pair_hash_collision_fold(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    let mut direct_table = MergeTable::<Int64GroupKey>::with_capacity(64, &[], 1, false);
    let mut direct_tracked = TrackedReservation::new("grouped_fold::direct_collision", pool);
    direct_tracked
        .sync_exact(direct_table.allocated_bytes())
        .expect("init direct_table res");

    let forced_hash: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut chunk: Vec<DistinctPair<Int64GroupKey, i64>> = Vec::with_capacity(16_000);
    let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    for g in 0..32i64 {
        let gk = Int64GroupKey(Some(g));
        for v in 0..250i64 {
            chunk.push(DistinctPair::new(gk, v, forced_hash));
            chunk.push(DistinctPair::new(gk, v, forced_hash));
            expected.entry(Some(g)).or_default().insert(v);
        }
    }
    let unique_survivors: usize = expected.values().map(HashSet::len).sum();
    let direct_ctx = PartitionMergeContext {
        rider_kinds: &[],
        num_distincts: 1,
        mode: AggregateOutputMode::Single,
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
    };
    let mut scratch = PairScratch::new(chunk.len(), direct_ctx.owner_share.bytes());
    fold_partition_into_merge_table(
        vec![chunk],
        0,
        &mut direct_table,
        &direct_ctx,
        (&mut direct_tracked, 0),
        &mut scratch,
        (512_000, None),
    )
    .expect("direct collision fold must succeed");
    drop(scratch);

    assert_eq!(
        direct_table.group_table_lookups(),
        unique_survivors,
        "try_fold_distinct_one must record every real group-table lookup"
    );
    let drained = direct_table
        .try_drain_groups(&mut direct_tracked, 0, None)
        .expect("drain direct_table");
    assert_eq!(drained.len(), 32);
    for g in &drained {
        assert_eq!(
            g.distinct_counts[0],
            u64::try_from(expected[&g.key.0].len()).expect("fits")
        );
    }
    drop(drained);
    drop(direct_table);
    drop(direct_tracked);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a dictionary and 97 [`DictCodeRef`] keys (96 slot-cache-colliding
/// codes plus SQL `NULL`) for batched [`DictMergeTable`] tests.
///
/// # Panics
///
/// Panics if dictionary registration fails.
fn build_colliding_dict_fixture(
    pool: &Arc<dyn MemoryPool>,
) -> (Arc<DictRegistry>, Vec<DictCodeRef>, TrackedReservation) {
    let dict_len = DICT_LOCAL_SLOT_CACHE_SLOTS * 3 + 64;
    let entries: Vec<String> = (0..dict_len).map(|i| format!("grp_{i:05}")).collect();
    let flat_dict = make_flat_dictionary(&entries);
    let mut dict_reg = DictRegistry::for_worker(0);
    let mut reg_res = TrackedReservation::new("grouped_fold::dict_reg", pool);
    let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
    let dict_id = dict_reg
        .register_flat(&flat_dict, &mut reg_budget)
        .expect("register dict");
    let mut dict_codes: Vec<DictCodeRef> = Vec::with_capacity(97);
    for slot in 0..32u32 {
        for stride in 0..3u32 {
            let code = slot + stride * u32::try_from(DICT_LOCAL_SLOT_CACHE_SLOTS).expect("fits");
            dict_codes.push(DictCodeRef::new(dict_id, code));
        }
    }
    dict_codes.push(DictCodeRef::NULL);
    (Arc::new(dict_reg), dict_codes, reg_res)
}

/// Verifies empty [`DictMergeTable`] batched folding across `> 32,768` pairs
/// with uniform + hot-group skew and deliberate cache-slot collisions.
///
/// # Panics
///
/// Panics if lookup batching or distinct counts fail.
fn assert_dict_empty_batched_fold(
    pool: &Arc<dyn MemoryPool>,
    dict_reg: &DictRegistry,
    dict_codes: &[DictCodeRef],
    dedup_ctx: &DedupContext<'_>,
) {
    reset_distinct_fold_telemetry();
    let mut table = DictMergeTable::with_capacity(128, 0, 1, false);
    let mut table_tracked = TrackedReservation::new("grouped_fold::dict_empty", pool);
    table_tracked
        .sync_exact(table.allocated_bytes())
        .expect("init dict table");

    let mut pairs: Vec<DictDistinctPair<i64>> = Vec::with_capacity(50_000);
    let mut expected: HashMap<Option<String>, HashSet<i64>> = HashMap::new();
    for (gi, &code) in dict_codes.iter().enumerate() {
        let mut hash_scratch = DictComparisonScratch::new();
        let gh = dict_reg
            .try_hash_ref(code, dedup_ctx.hasher, &mut hash_scratch)
            .expect("hash");
        let label = dict_code_label(dict_reg, code);
        let count = if gi == 0 { 10_400i64 } else { 400i64 };
        for r in 0..count {
            let v = (r * 7 + i64::try_from(gi).expect("fits")) % 251;
            let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
            pairs.push(DictDistinctPair::new(code, v, ph));
            expected.entry(label.clone()).or_default().insert(v);
        }
    }
    assert!(
        pairs.len() > 32_768,
        "dict fold must cross 32,768 direct threshold"
    );
    let unique_survivors: usize = expected.values().map(HashSet::len).sum();
    let merge_ctx =
        build_test_dict_merge_ctx(&[], AggregateOutputMode::Single, dict_reg, dedup_ctx);
    let mut scratch = super::PairScratch::new(pairs.len(), dedup_ctx.owner_share.bytes());
    fold_dict_partition_into_table(
        &[pairs],
        &mut scratch,
        0,
        &mut table,
        &merge_ctx,
        dedup_ctx,
        &mut table_tracked,
    )
    .expect("empty dict batched fold must succeed");
    drop(scratch);

    let snap = snapshot_distinct_fold_telemetry();
    assert_eq!(snap.dict_emitted_group_batches, dict_codes.len());
    assert_eq!(
        snap.dict_merge_table_fold_lookups, snap.dict_emitted_group_batches,
        "DictMergeTable lookups must equal emitted group batches"
    );
    assert!(
        snap.dict_merge_table_fold_lookups < unique_survivors,
        "DictMergeTable lookups ({}) must be strictly less than unique pair survivors ({})",
        snap.dict_merge_table_fold_lookups,
        unique_survivors
    );

    let drained = table
        .try_drain_groups(&mut table_tracked, None)
        .expect("drain dict table");
    assert_eq!(drained.len(), dict_codes.len());
    for g in &drained {
        let label = dict_code_label(dict_reg, g.key);
        assert_eq!(
            g.distinct_counts[0],
            u64::try_from(expected[&label].len()).expect("fits")
        );
    }
    drop(drained);
    table_tracked.sync_exact(0).expect("release");
}

/// Verifies rider-populated [`DictMergeTable`] batched folding under 100%
/// forced `pair_hash` collisions and cache-slot collisions.
///
/// # Panics
///
/// Panics if lookup batching or distinct counts fail.
fn assert_dict_rider_collision_fold(
    pool: &Arc<dyn MemoryPool>,
    dict_reg: &DictRegistry,
    dict_codes: &[DictCodeRef],
    dedup_ctx: &DedupContext<'_>,
) {
    reset_distinct_fold_telemetry();
    let rider_kinds = [RiderKind::CountStar];
    let mut rider_dict_table = DictMergeTable::with_capacity(128, 1, 1, false);
    let mut rider_dict_tracked =
        TrackedReservation::new("grouped_fold::dict_rider_collision", pool);
    rider_dict_tracked
        .sync_exact(rider_dict_table.allocated_bytes())
        .expect("init rider dict table");
    for &code in dict_codes {
        let mut hash_scratch = DictComparisonScratch::new();
        let gh = dict_reg
            .try_hash_ref(code, dedup_ctx.hasher, &mut hash_scratch)
            .expect("hash");
        let _ = rider_dict_table
            .try_probe_or_insert(code, gh, &rider_kinds, dict_reg, &mut rider_dict_tracked, 0)
            .expect("seed rider dict group");
    }

    let forced_dict_hash: u64 = 0x1234_5678_9ABC_DEF0;
    let mut colliding_pairs: Vec<DictDistinctPair<i32>> = Vec::with_capacity(20_000);
    let mut exp_colliding: HashMap<Option<String>, HashSet<i32>> = HashMap::new();
    for (gi, &code) in dict_codes.iter().enumerate() {
        let label = dict_code_label(dict_reg, code);
        for r in 0..100i32 {
            let v = (r * 3 + i32::try_from(gi).expect("fits")) % 67;
            colliding_pairs.push(DictDistinctPair::new(code, v, forced_dict_hash));
            colliding_pairs.push(DictDistinctPair::new(code, v, forced_dict_hash));
            exp_colliding.entry(label.clone()).or_default().insert(v);
        }
    }
    let colliding_survivors: usize = exp_colliding.values().map(HashSet::len).sum();
    let merge_ctx = build_test_dict_merge_ctx(
        &rider_kinds,
        AggregateOutputMode::Single,
        dict_reg,
        dedup_ctx,
    );
    let mut scratch = super::PairScratch::new(colliding_pairs.len(), dedup_ctx.owner_share.bytes());
    fold_dict_partition_into_table(
        &[colliding_pairs],
        &mut scratch,
        0,
        &mut rider_dict_table,
        &merge_ctx,
        dedup_ctx,
        &mut rider_dict_tracked,
    )
    .expect("rider dict collision fold must succeed");
    drop(scratch);

    let snap_col = snapshot_distinct_fold_telemetry();
    assert_eq!(snap_col.dict_emitted_group_batches, dict_codes.len());
    assert_eq!(
        snap_col.dict_merge_table_fold_lookups, snap_col.dict_emitted_group_batches,
        "rider-populated DictMergeTable fold lookups must equal emitted group batches"
    );
    assert!(snap_col.dict_merge_table_fold_lookups < colliding_survivors);

    let drained_col = rider_dict_table
        .try_drain_groups(&mut rider_dict_tracked, None)
        .expect("drain rider dict table");
    assert_eq!(drained_col.len(), dict_codes.len());
    for g in &drained_col {
        let label = dict_code_label(dict_reg, g.key);
        assert_eq!(
            g.distinct_counts[0],
            u64::try_from(exp_colliding[&label].len()).expect("fits")
        );
    }
    drop(drained_col);
    rider_dict_tracked.sync_exact(0).expect("release");
}

/// Verifies `Partial` mode batched folding via [`DictLocalGroupValues`] across
/// `> 32,768` pairs and returns the generated pairs and expected value sets
/// for reuse in scheduled-merge checks.
///
/// Partial dictionary distinct pairs and expected per-group `i32` sets.
type DictPartialBatchResult = (
    Vec<DictDistinctPair<i32>>,
    HashMap<Option<String>, HashSet<i32>>,
);

/// Verifies batched partial dictionary folding and returns the emitted pairs
/// and expected distinct sets.
///
/// # Panics
///
/// Panics if lookup batching or partial scalar sets fail.
fn assert_dict_partial_batched_fold(
    pool: &Arc<dyn MemoryPool>,
    dict_reg: &DictRegistry,
    dict_codes: &[DictCodeRef],
    dedup_ctx: &DedupContext<'_>,
) -> DictPartialBatchResult {
    reset_distinct_fold_telemetry();
    let mut partial_dict_table = DictMergeTable::with_capacity(128, 0, 1, true);
    let mut partial_dict_tracked =
        TrackedReservation::new("grouped_fold::dict_partial_batch", pool);
    partial_dict_tracked
        .sync_exact(partial_dict_table.allocated_bytes())
        .expect("init partial dict table");

    let mut partial_pairs: Vec<DictDistinctPair<i32>> = Vec::with_capacity(40_000);
    let mut exp_partial: HashMap<Option<String>, HashSet<i32>> = HashMap::new();
    for (gi, &code) in dict_codes.iter().enumerate() {
        let mut hash_scratch = DictComparisonScratch::new();
        let gh = dict_reg
            .try_hash_ref(code, dedup_ctx.hasher, &mut hash_scratch)
            .expect("hash");
        let label = dict_code_label(dict_reg, code);
        for r in 0..420i32 {
            let v = (r * 11 + i32::try_from(gi).expect("fits")) % 89;
            let ph = combine_pair_hash(gh, mix_u64(i64::from(v).cast_unsigned()));
            partial_pairs.push(DictDistinctPair::new(code, v, ph));
            exp_partial.entry(label.clone()).or_default().insert(v);
        }
    }
    assert!(partial_pairs.len() > 32_768);
    let partial_survivors: usize = exp_partial.values().map(HashSet::len).sum();
    let merge_ctx =
        build_test_dict_merge_ctx(&[], AggregateOutputMode::Partial, dict_reg, dedup_ctx);
    let mut scratch = super::PairScratch::new(partial_pairs.len(), dedup_ctx.owner_share.bytes());
    fold_dict_partition_into_table(
        &[partial_pairs.clone()],
        &mut scratch,
        0,
        &mut partial_dict_table,
        &merge_ctx,
        dedup_ctx,
        &mut partial_dict_tracked,
    )
    .expect("partial dict batched fold must succeed");
    drop(scratch);

    let snap_partial = snapshot_distinct_fold_telemetry();
    assert_eq!(snap_partial.dict_emitted_group_batches, dict_codes.len());
    assert_eq!(
        snap_partial.dict_merge_table_fold_lookups,
        snap_partial.dict_emitted_group_batches
    );
    assert!(snap_partial.dict_merge_table_fold_lookups < partial_survivors);
    let drained_partial = partial_dict_table
        .try_drain_groups(&mut partial_dict_tracked, None)
        .expect("drain partial dict table");
    assert_eq!(drained_partial.len(), dict_codes.len());
    for g in &drained_partial {
        let label = dict_code_label(dict_reg, g.key);
        let got: HashSet<i32> = g.distinct_values[0]
            .iter()
            .map(|s| match *s {
                DistinctScalar::I32(v) => v,
                ref other => panic!("expected I32 scalar, got {other:?}"),
            })
            .collect();
        assert_eq!(got, exp_partial[&label]);
    }
    drop(drained_partial);
    partial_dict_tracked.sync_exact(0).expect("release");
    (partial_pairs, exp_partial)
}

/// Runs both `Single` and `Partial` dictionary merges across `1` and `4`
/// workers through [`run_dict_grouped_merge`] and asserts batched lookups and
/// exact distinct counts.
///
/// # Panics
///
/// Panics if scheduled dictionary merge fails or returns mismatched counts.
fn assert_dict_scheduled_modes(
    pool: &Arc<dyn MemoryPool>,
    dict_reg: &Arc<DictRegistry>,
    dict_codes: &[DictCodeRef],
    partial_pairs: &[DictDistinctPair<i32>],
    exp_partial: &HashMap<Option<String>, HashSet<i32>>,
    partition_plan: PartitionPlan,
) {
    for num_workers in [1usize, 4usize] {
        for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
            reset_distinct_fold_telemetry();
            let (heavy_groups, heavy_res) = run_dict_grouped_merge(
                vec![vec![]],
                vec![vec![Some(DictDistinctPartitionChunks::I32(vec![
                    partial_pairs.to_vec(),
                ]))]],
                TrackedReservation::new("indices", pool),
                GroupedMergeSpec {
                    rider_kinds: Arc::new(vec![]),
                    num_distincts: 1,
                    mode,
                    effective_top_k: None,
                    partition_plan,
                    payload: PayloadStats::default(),
                },
                GroupedMergeResources {
                    arena: Arc::new(ByteArena::new()),
                    memory_pool: pool.clone(),
                    ingest_pool: Arc::new(IngestReservationPool::default()),
                    cpu_budget: num_workers,
                    cancel: None,
                    diagnostics: None,
                },
                dict_reg.clone(),
            )
            .expect("dictionary partition");
            let snap_heavy = snapshot_distinct_fold_telemetry();
            assert_eq!(
                snap_heavy.dict_merge_table_fold_lookups,
                snap_heavy.dict_emitted_group_batches
            );
            assert_eq!(heavy_groups.len(), dict_codes.len());
            for g in &heavy_groups {
                let label = dict_code_label(dict_reg, g.key);
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(exp_partial[&label].len()).expect("fits")
                );
            }
            drop(heavy_groups);
            drop(heavy_res);
        }
    }
}

/// Verifies deliberate `group_hash` collision separation in [`DictMergeTable`].
///
/// # Panics
///
/// Panics if colliding keys merge or counts diverge.
fn assert_dict_group_hash_collision(
    pool: &Arc<dyn MemoryPool>,
    dict_reg: &DictRegistry,
    dict_codes: &[DictCodeRef],
) {
    let mut gcol_table = DictMergeTable::with_capacity(16, 0, 1, false);
    let mut gcol_tracked = TrackedReservation::new("grouped_fold::dict_group_hash_collision", pool);
    gcol_tracked
        .sync_exact(gcol_table.allocated_bytes())
        .expect("init gcol table");
    let colliding_group_hash: u64 = 0xCAFE_BABE_1111_2222;
    for (i, &code) in dict_codes.iter().take(16).enumerate() {
        let slot = gcol_table
            .try_probe_or_insert(
                code,
                colliding_group_hash,
                &[],
                dict_reg,
                &mut gcol_tracked,
                0,
            )
            .expect("insert colliding group key");
        gcol_table.add_distinct_count(slot, 0, u64::try_from(i + 1).expect("fits"));
    }
    for (i, &code) in dict_codes.iter().take(16).enumerate() {
        let slot = gcol_table
            .try_probe_or_insert(
                code,
                colliding_group_hash,
                &[],
                dict_reg,
                &mut gcol_tracked,
                0,
            )
            .expect("re-probe colliding group key");
        gcol_table.add_distinct_count(slot, 0, u64::try_from(i + 1).expect("fits"));
    }
    let drained_gcol = gcol_table
        .try_drain_groups(&mut gcol_tracked, None)
        .expect("drain gcol table");
    assert_eq!(drained_gcol.len(), 16);
    for (i, g) in drained_gcol.iter().enumerate() {
        assert_eq!(g.key, dict_codes[i]);
        assert_eq!(
            g.distinct_counts[0],
            u64::try_from(2 * (i + 1)).expect("fits")
        );
    }
    drop(drained_gcol);
    gcol_tracked.sync_exact(0).expect("release");
}

/// Runs all dictionary-grouped fold sub-cases (`5a` through `5e`) and verifies
/// complete memory-pool drainage.
///
/// # Panics
///
/// Panics if any dictionary fold assertion fails or reservations leak.
fn assert_dict_grouped_fold_suite(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    let (dict_reg, dict_codes, reg_res) = build_colliding_dict_fixture(pool);
    let dedup_ctx = DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
        workers_probe: None,
    };

    assert_dict_empty_batched_fold(pool, &dict_reg, &dict_codes, &dedup_ctx);
    assert_dict_rider_collision_fold(pool, &dict_reg, &dict_codes, &dedup_ctx);
    let (partial_pairs, exp_partial) =
        assert_dict_partial_batched_fold(pool, &dict_reg, &dict_codes, &dedup_ctx);
    assert_dict_scheduled_modes(
        pool,
        &dict_reg,
        &dict_codes,
        &partial_pairs,
        &exp_partial,
        dedup_ctx.partition_plan,
    );
    assert_dict_group_hash_collision(pool, &dict_reg, &dict_codes);

    drop(dict_reg);
    drop(reg_res);
    assert_eq!(pool.reserved(), 0);
}

/// Streams two distinct lanes (`i64` and `i32`) through [`DistinctSwwcStage`]
/// into partition 0 and returns both partition-0 chunk sets and their expected
/// unique value maps.
///
/// Two-lane partition-0 distinct buckets and expected per-group sets.
type TwoLaneP0Streams = (
    DistinctPairBuckets<Int64GroupKey, i64>,
    DistinctPairBuckets<Int64GroupKey, i32>,
    HashMap<Option<i64>, HashSet<i64>>,
    HashMap<Option<i64>, HashSet<i32>>,
);

/// Builds two-lane partition-0 streams and expected unique value maps.
///
/// # Panics
///
/// Panics if either lane fails to cross the 32,768 pair threshold.
fn build_two_lane_p0_streams(
    rows: usize,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> TwoLaneP0Streams {
    let p0_keys = collect_p0_int64_groups(32, arena, hasher);
    let plan = PartitionPlan::with_bits(5);
    let mut lane0_stream: DistinctWorkerStream<Int64GroupKey, i64> =
        DistinctWorkerStream::new(plan, false);
    let mut lane1_stream: DistinctWorkerStream<Int64GroupKey, i32> =
        DistinctWorkerStream::new(plan, false);
    let mut lane0_stage = DistinctSwwcStage::new(plan);
    let mut lane1_stage = DistinctSwwcStage::new(plan);
    let mut exp_l0: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    let mut exp_l1: HashMap<Option<i64>, HashSet<i32>> = HashMap::new();

    for r in 0..rows {
        let g = p0_keys[r % p0_keys.len()];
        let gk = Int64GroupKey(g);
        let gh = gk.hash_key(arena, hasher);
        let v0 = i64::try_from((r * 7) % 257).expect("fits");
        let v1 = i32::try_from((r * 13) % 193).expect("fits");
        lane0_stage.push(
            gk,
            gh,
            v0,
            mix_u64(v0.cast_unsigned()),
            arena,
            &mut lane0_stream,
        );
        lane1_stage.push(
            gk,
            gh,
            v1,
            mix_u64(i64::from(v1).cast_unsigned()),
            arena,
            &mut lane1_stream,
        );
        exp_l0.entry(g).or_default().insert(v0);
        exp_l1.entry(g).or_default().insert(v1);
    }
    lane0_stage.flush(&mut lane0_stream);
    lane1_stage.flush(&mut lane1_stream);

    let mut parts0 = lane0_stream.finish();
    let mut parts1 = lane1_stream.finish();
    let p0 = std::mem::take(&mut parts0[0]);
    let p1 = std::mem::take(&mut parts1[0]);
    let p0_len: usize = p0.iter().map(Vec::len).sum();
    let p1_len: usize = p1.iter().map(Vec::len).sum();
    assert!(
        p0_len > 32_768 && p1_len > 32_768,
        "both lanes must cross 32,768 direct threshold so second scatter executes"
    );
    (p0, p1, exp_l0, exp_l1)
}

/// Verifies two-lane SWWC scatter and folding (`num_distincts = 2`) telemetry
/// and exact per-lane counts.
///
/// # Panics
///
/// Panics if scatter counts, lane counts, or memory release fail.
fn assert_two_lane_swwc_and_fold(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    reset_distinct_fold_telemetry();
    let rows = 40_000usize;
    let input_pairs = rows * 2;
    let (p0, p1, exp_l0, exp_l1) = build_two_lane_p0_streams(rows, arena, hasher);
    let first_stage_survivors: usize =
        p0.iter().map(Vec::len).sum::<usize>() + p1.iter().map(Vec::len).sum::<usize>();
    let fixture_unique_pairs: usize = exp_l0.values().map(HashSet::len).sum::<usize>()
        + exp_l1.values().map(HashSet::len).sum::<usize>();

    let two_lane_ctx = PartitionMergeContext {
        rider_kinds: &[],
        num_distincts: 2,
        mode: AggregateOutputMode::Single,
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
    };

    let mut tbl = MergeTable::<Int64GroupKey>::with_capacity(32, &[], 2, false);
    let mut tr = TrackedReservation::new("grouped_fold::two_lane", pool);
    tr.sync_exact(tbl.allocated_bytes()).expect("init two_lane");
    let mut scratch = PairScratch::new(
        p0.iter().map(Vec::len).sum(),
        two_lane_ctx.owner_share.bytes(),
    );
    fold_partition_into_merge_table(
        p0,
        0,
        &mut tbl,
        &two_lane_ctx,
        (&mut tr, 0),
        &mut scratch,
        (512_000, None),
    )
    .expect("lane 0 fold");
    drop(scratch);
    let mut scratch = PairScratch::new(
        p1.iter().map(Vec::len).sum(),
        two_lane_ctx.owner_share.bytes(),
    );
    fold_partition_into_merge_table(
        p1,
        1,
        &mut tbl,
        &two_lane_ctx,
        (&mut tr, 0),
        &mut scratch,
        (512_000, None),
    )
    .expect("lane 1 fold");
    drop(scratch);

    let snap_two_lane = snapshot_distinct_fold_telemetry();
    assert_eq!(snap_two_lane.first_scatter_input_records, input_pairs);
    assert!(first_stage_survivors > 0);

    let drained = tbl
        .try_drain_groups(&mut tr, 0, None)
        .expect("drain two_lane");
    let mut final_distinct_pairs = 0usize;
    for g in &drained {
        let e0 = u64::try_from(exp_l0[&g.key.0].len()).expect("fits");
        let e1 = u64::try_from(exp_l1[&g.key.0].len()).expect("fits");
        assert_eq!(g.distinct_counts[0], e0);
        assert_eq!(g.distinct_counts[1], e1);
        final_distinct_pairs +=
            usize::try_from(g.distinct_counts[0] + g.distinct_counts[1]).expect("fits");
    }
    assert_eq!(final_distinct_pairs, fixture_unique_pairs);
    drop(drained);
    drop(tbl);
    tr.sync_exact(0).expect("release two_lane");
    assert_eq!(pool.reserved(), 0);
}

/// Verifies grouped distinct single-hash scatter, sparse parallel
/// slot-delta folding, batched [`DictMergeTable`] folding, accurate
/// [`MergeTable`] lookup instrumentation, bounded-pool skew transfer, two
/// distinct lanes, dictionary parallel & `Partial` (`DictLocalGroupValues`)
/// folding, measured ingest work, and exactness under
/// deliberate pair-hash and group-hash collisions.
///
/// # Panics
///
/// Panics if a fold violates its result or work budget.
#[test]
fn grouped_distinct_single_hash_sparse_batch_fold_budget() {
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    assert_empty_table_parallel_int64_fold(&pool, &arena, &hasher);
    assert_rider_populated_parallel_sparse_fold(&pool, &arena, &hasher);
    assert_direct_pair_hash_collision_fold(&pool, &arena, &hasher);
    assert_dict_grouped_fold_suite(&pool, &arena, &hasher);
    assert_two_lane_swwc_and_fold(&pool, &arena, &hasher);
}
