/// Builds a one-file scan configuration whose single `rows`-row file carries
/// an exact row-count statistic and optional `plan`, plus its source.
///
/// # Panics
///
/// Panics if the row count does not fit `usize`.
fn claim_test_config(
    rows: u64,
    plan: Option<vortex_datafusion::VortexAccessPlan>,
) -> (datafusion::datasource::physical_plan::FileScanConfig, Arc<VortexSource>) {
    use datafusion::common::stats::{Precision, Statistics};

    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut file = PartitionedFile::new("part-0.vortex", 64 << 20);
    file.statistics = Some(Arc::new(Statistics {
        num_rows: Precision::Exact(usize::try_from(rows).expect("rows fit usize")),
        total_byte_size: Precision::Absent,
        column_statistics: Vec::new(),
    }));
    if let Some(plan) = plan {
        file.extensions.insert(plan);
    }
    let spec = make_spec(
        &schema,
        vec![FileGroup::new(vec![file])],
        &session,
        AggregateOutputMode::Final,
    );
    (spec.file_scan_config, spec.vortex_source)
}

/// The production seeded parallel cursor starts its seeded claim exactly like
/// a later acquisition: every bounded morsel of each claim carries that
/// claim's sequence and its full scheduled rows (never `0` on the seed), the
/// sequence advances once per claim, and the claims cover every row not
/// held by the (dropped) peer seed.
///
/// # Panics
///
/// Panics if the scan cannot be prepared or a claim tuple differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_parallel_cursor_carries_scheduled_claim_rows() {
    let rows = 1_000_000_u64;
    let (fsc, source) = claim_test_config(rows, None);
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let prepared = super::PreparedGroupedScan::try_new(&fsc, &source, &store, 2, &pool, 1, "t")
        .expect("prepare")
        .expect("seeded");
    assert!(prepared.parallel_row_range);
    let mut seeds = prepared.seeds.into_iter();
    let (worker, seed) = seeds.next().expect("seed");
    let peer_rows: u64 = seeds
        .map(|(_, s)| match s {
            super::GroupedWorkerSeed::Claim(c) => c.scheduled_rows().expect("row claim"),
            super::GroupedWorkerSeed::Morsel(_) => panic!("parallel seeds are claims"),
        })
        .sum();
    let mut cursor = super::GroupedMorselCursor::new(
        worker,
        seed,
        prepared.scheduler,
        prepared.scan_pool,
        true,
    );
    let mut claims: BTreeMap<u64, (u64, u64, usize)> = BTreeMap::new();
    while let Some(m) = cursor.next_morsel() {
        let e = claims.entry(cursor.claim_seq).or_insert((cursor.claim_rows, 0, 0));
        assert_eq!(e.0, cursor.claim_rows, "claim rows change mid-claim");
        (e.1, e.2) = (e.1 + m.scheduled_rows(), e.2 + 1);
    }
    let seqs: Vec<u64> = claims.keys().copied().collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    let (seed_rows, _, seed_morsels) = claims[&1];
    assert!(seed_morsels > 1, "seed claim must split across deliveries");
    assert!(seed_rows > super::GROUPED_CLAIM_MAX_ROWS);
    for (seq, (scheduled, delivered, _)) in &claims {
        assert_eq!(scheduled, delivered, "claim {seq}");
    }
    assert_eq!(claims.values().map(|c| c.1).sum::<u64>(), rows - peer_rows, "dropped peer seeds clear their slots");
}

/// Planned row resolution sums every normalized access-plan range, reports a
/// selection-only plan or a byte range as unknown instead of inheriting the
/// whole-file statistic, and falls back to that statistic only for an
/// unplanned whole file.
///
/// # Panics
///
/// Panics if a resolved row count differs from the expectation.
#[tokio::test]
async fn planned_rows_sum_ranges_and_ignore_whole_file_statistics() {
    use crate::vortex_engine::morsel::planned_file_rows;
    use vortex_datafusion::VortexAccessPlan;

    let ranges = VortexAccessPlan::default().with_row_ranges(vec![0..10, 40..70, 5..20]);
    let selection = VortexAccessPlan::default().with_selection(vortex::scan::selection::Selection::All);
    let file = |plan| claim_test_config(1_000, plan).0.file_groups[0].files()[0].clone();
    assert_eq!(planned_file_rows(&file(Some(ranges))), Some(50));
    assert_eq!(planned_file_rows(&file(Some(selection))), None);
    assert_eq!(planned_file_rows(&file(None)), Some(1_000));
    let mut byte_range = file(None);
    byte_range.range = Some(datafusion::datasource::listing::FileRange { start: 0, end: 8 });
    assert_eq!(planned_file_rows(&byte_range), None);
    let morsel = crate::vortex_engine::morsel::Morsel::new(0, byte_range, 1);
    assert_eq!(morsel.scheduled_rows(), 0);
}

/// The single-key FrontLight phase plan fits its shared partition bits to the
/// small-input opening and opens exactly what that fitted plan admits: a
/// 64-byte record at a 32 KiB opening under a wide fanout never reaches workers
/// with an unadmitted (one-record-block) geometry.
///
/// # Errors
///
/// Propagates a FrontLight budget or phase planning failure.
///
/// # Panics
///
/// Panics if the descriptor is rejected or the opening differs from the
/// admitted one.
#[tokio::test]
async fn front_light_phase_plan_opens_only_admitted_geometry() -> datafusion::common::Result<()> {
    use crate::engine::front_light::detect_host_machine_facts;
    use crate::engine::t1::T1Plan;
    use crate::engine::{RecordDesc, SlotKind};

    let desc = RecordDesc::try_new(7, 7, &[SlotKind::Count], Some(0), false).expect("64B");
    assert_eq!(desc.bytes(), 64);
    let (fsc, _) = claim_test_config(1_000, None);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 30));
    let (plan, words, pbits) = super::plan_front_light_t1_budget(&desc, &fsc, 16, &pool)?;
    let mut oracle = T1Plan::plan_phase(&desc, 1_000, 1_000, 16, (1 << 30) / 16, detect_host_machine_facts())?;
    oracle.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(oracle.admit_open_bytes(&desc, 32 << 10), Some(words * 8));
    assert_eq!((pbits, plan.pinned_partition_bits), (oracle.common_pbits, Some(oracle.common_pbits)));
    Ok(())
}

/// Sixteen 6.25M-row files plan a FrontLight budget of at least 9 pinned
/// partition bits.
///
/// # Errors
///
/// Propagates a fixture or FrontLight budget planning failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn plan_front_light_t1_budget_scales_partitions_for_large_inputs() -> datafusion::common::Result<()> {
    use datafusion::common::Statistics;
    use datafusion::common::stats::Precision;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;

    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, false)]));
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
        VortexSession::empty(),
    ));
    let mut files = Vec::new();
    for i in 0..16 {
        let mut pf = PartitionedFile::new(format!("part-{i}.vortex"), 512 << 20);
        pf.statistics = Some(Arc::new(Statistics { num_rows: Precision::Exact(6_250_000), ..Default::default() }));
        files.push(pf);
    }
    let cfg = FileScanConfigBuilder::new(ObjectStoreUrl::parse("memory://fl/")?, source)
        .with_file_group(FileGroup::new(files))
        .build();
    let desc = crate::engine::RecordDesc::try_new(
        3,
        2,
        &[crate::engine::SlotKind::Count, crate::engine::SlotKind::MinCode],
        Some(0),
        true,
    )?;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 30));
    let (plan, t1_words, pbits) =
        super::plan_front_light_t1_budget(&desc, &cfg, 16, &pool)?;
    assert!(pbits >= 9, "expected pbits >= 9 for 100M rows, got {pbits}");
    assert_eq!(plan.pinned_partition_bits, Some(pbits));
    assert!(t1_words > 65_536);
    Ok(())
}

/// Per-worker record counts, total input rows, and production-merged
/// `key -> (count_star, count_nonnull)` results for claim-local tests.
type ClaimLocalOut = ([usize; 3], u64, BTreeMap<Option<String>, (i64, i64)>);

/// Retains every worker's `WorkerPartitions` and folds them through the
/// production `OwnerFold` owner (`fold_engine_partition`).
///
/// # Panics
///
/// Panics if fold, downcast, or pool release fails.
fn merge_fl_worker_retained_to_map(
    stores: Vec<super::WorkerPartitions>,
    entries: Vec<(u32, super::WorkerPartEntry)>,
    lay: Arc<super::EngineCountLayout>,
    spec: Arc<FusedDictGroupSpec>,
    pool: &Arc<dyn MemoryPool>,
) -> BTreeMap<Option<String>, (i64, i64)> {
    use super::{
        EngineMergeShared, EnginePartitionInput, FRONT_LIGHT_PARTS, FRONT_LIGHT_PBITS,
        MergeWorkerOut, fold_engine_partition,
    };

    let max_pid = entries
        .iter()
        .map(|(pid, _)| *pid as usize + 1)
        .max()
        .unwrap_or(0);
    let mut parts_by_id: Vec<_> = (0..max_pid).map(|_| None).collect();
    for (pid, entry) in entries {
        parts_by_id[pid as usize] = entry.into_single();
    }
    let merge_shared = EngineMergeShared {
        stores,
        parts_by_id,
        layout: lay,
        spec,
        pbits: FRONT_LIGHT_PBITS,
        top_k: None,
        global_floor: None,
        next_part: std::sync::atomic::AtomicUsize::new(0),
        cancel: CancellationToken::new(),
        cancel_flag: crate::engine::topk::CancelFlag::new(CancellationToken::new()),
        pool: Arc::clone(pool),
        work_diag: None,
        render_metrics: None,
    };
    let input = EnginePartitionInput::new(
        &merge_shared.stores,
        &merge_shared.layout.desc,
        &merge_shared.cancel_flag,
    );
    let (mut fc_scratch, mut reusable, mut out) = (None, None, MergeWorkerOut::new("m", pool));
    for p in 0..FRONT_LIGHT_PARTS {
        fold_engine_partition(
            (0, p, 64),
            &input,
            &merge_shared,
            &mut fc_scratch,
            &mut reusable,
            &mut out,
        )
        .expect("fold");
    }
    let mut map = BTreeMap::new();
    for rb in &out.batches {
        let ks = rb
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("ks");
        let c0 = rb
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c0");
        let c1 = rb
            .columns()
            .get(2)
            .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
        for row in 0..rb.num_rows() {
            let k = (!ks.is_null(row)).then(|| ks.value(row).to_owned());
            let v1 = c1.map_or(c0.value(row), |a| a.value(row));
            map.insert(k, (c0.value(row), v1));
        }
    }
    drop((out, reusable, merge_shared));
    assert_eq!(pool.reserved(), 0);
    map
}

/// Suspended worker `(store, T1 state, T1 storage)` and its registered parts.
type WorkerResident = (
    (
        crate::engine::block_store::BlockStore,
        crate::engine::t1::T1State,
        Vec<u64>,
    ),
    Vec<(u32, super::WorkerPartEntry)>,
);

/// Retains every worker's `(store, T1 state, T1 storage)` and folds them
/// through the production `OwnerFold` owner (`fold_engine_partition`).
///
/// # Panics
///
/// Panics if retention, fold, downcast, or pool release fails.
fn merge_fl_worker_stores_to_map(
    workers: Vec<WorkerResident>,
    lay: Arc<super::EngineCountLayout>,
    spec: Arc<FusedDictGroupSpec>,
    pool: &Arc<dyn MemoryPool>,
) -> BTreeMap<Option<String>, (i64, i64)> {
    use super::WorkerPartitions;

    let (mut stores, mut entries) = (Vec::with_capacity(workers.len()), Vec::new());
    for ((st, state, buf), local_parts) in workers {
        let storage = crate::engine::resident::T1StorageGuard {
            buf,
            res: crate::resources::memory::TrackedReservation::new("fl_t1", pool),
            region: crate::resources::memory::RegionDepot::governing(pool),
        };
        stores.push(
            WorkerPartitions::retain(st, storage, state, &lay.desc, &CancellationToken::new())
                .expect("retain"),
        );
        entries.extend(local_parts);
    }
    merge_fl_worker_retained_to_map(stores, entries, lay, spec, pool)
}

/// Independently derives each worker's expected `[fp_lo, fp_hi, rep] -> count`
/// table from `(dict, base, span, part_id)` without inspecting `FrontLight`
/// output.
fn expected_worker_records(
    dict: &[String],
    base: u32,
    span: u32,
    part_id: u32,
) -> BTreeMap<([u64; 2], u64), u64> {
    use crate::engine::key::CodeRepresentative;
    use crate::storage::dictionary::key::fp128_bytes;

    let mut out = BTreeMap::new();
    for i in 0..2_048_u32 {
        let code = base + i % span;
        let fp = fp128_bytes(dict[code as usize].as_bytes());
        let rep = CodeRepresentative::new(part_id, code).word();
        *out.entry((fp, rep)).or_insert(0) += 1;
    }
    out
}

/// Runs three `FrontLight` workers with claim-local conversion (no
/// cross-worker parking): workers `0` and `1` claim overlapping code ranges
/// (`0..512`, `256..768`, 4 rows per code) of one 1,024-entry dictionary as
/// parts `0` and `1`, worker `2` codes `0..100` of a second dictionary with
/// the same values as part `2`. Workers finish in `order`. Asserts every
/// worker's exact `[fp_lo, fp_hi, count, rep]` records against an independent
/// oracle, merges all three retained stores through the production `OwnerFold`
/// owner (`merge_fl_worker_stores_to_map`), and verifies zero remaining pool
/// charge.
///
/// # Panics
///
/// Panics if a claim fails, a worker's records diverge from the independent
/// oracle, a finish or merge fails, or the pool retains any charge after drop.
fn fl_claim_local_workers(order: [usize; 3]) -> ClaimLocalOut {
    use crate::engine::owner::PartitionInput as _;
    use crate::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let dict: Vec<_> = (0..1_024).map(|i| format!("v{i}")).collect();
    let values = || VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
    let (a, d) = (values(), values());
    let claims = [(&a, 0_u32, 512_u32), (&a, 256, 512), (&d, 0, 100)];
    let mut bufs = vec![(vec![0_u64; 4_096], vec![0_u64; 1_025]); 3];
    let mut workers = Vec::new();
    let mut input_rows = 0_u64;
    for ((t1_buf, fl_buf), (vals, base, span)) in bufs.iter_mut().zip(claims) {
        let t1 = T1::try_open(t1_buf, &lay.desc, T1Plan::default()).expect("t1");
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, fl_buf);
        let codes = PrimitiveArray::from_iter((0..2_048_u32).map(|i| base + i % span));
        input_rows += codes.len() as u64;
        let ok = w.try_consume_single_dict_leaf(vals, codes.into_array(), &[Validity::AllValid]);
        assert!(ok.expect("claim"));
        workers.push(Some(w));
    }
    let mut local_records = [0_usize; 3];
    let mut suspended = Vec::with_capacity(3);
    for idx in order {
        let super::FrontLightWorkerState {
            front,
            mut t1,
            mut store,
            local_parts,
            part_charge,
            lane,
            dict_cache,
            ..
        } = workers[idx].take().expect("worker");
        if let Some((buf, res)) = front.finish(&mut t1, &mut store).expect("fl finish") {
            shared.slab_depot.checkin(buf, res);
        }
        let state = t1.suspend();
        drop((lane, dict_cache, part_charge));
        suspended.push((idx, store, state, local_parts));
    }
    drop(workers);
    let mut retained_stores = Vec::with_capacity(3);
    let mut all_entries = Vec::new();
    for (idx, store, state, local_parts) in suspended {
        let storage = crate::engine::resident::T1StorageGuard {
            buf: std::mem::take(&mut bufs[idx].0),
            res: crate::resources::memory::TrackedReservation::new("fl_t1", &pool),
            region: crate::resources::memory::RegionDepot::governing(&pool),
        };
        let wp = super::WorkerPartitions::retain(
            store,
            storage,
            state,
            &lay.desc,
            &CancellationToken::new(),
        )
        .expect("retain");
        let cancel_flag = crate::engine::topk::CancelFlag::new(CancellationToken::new());
        let input = super::EnginePartitionInput::new(
            std::slice::from_ref(&wp),
            &lay.desc,
            &cancel_flag,
        );
        let mut got = BTreeMap::new();
        for part in 0..u32::try_from(super::FRONT_LIGHT_PARTS).expect("parts") {
            input
                .visit_partition(part, &mut |words| {
                    for &[fp0, fp1, count, rep_word] in words.as_chunks::<4>().0 {
                        assert!(
                            got.insert(([fp0, fp1], rep_word), count).is_none(),
                            "duplicate record for worker {idx}"
                        );
                    }
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit");
        }
        local_records[idx] = got.len();
        let (_, base, span) = claims[idx];
        let want = expected_worker_records(&dict, base, span, u32::try_from(idx).expect("u32"));
        assert_eq!(got, want, "worker {idx} exact records order {order:?}");
        all_entries.extend(local_parts);
        retained_stores.push(wp);
    }
    drop(shared);
    let merged = merge_fl_worker_retained_to_map(retained_stores, all_entries, lay, spec, &pool);
    assert_eq!(pool.reserved(), 0, "workers and merge release all bytes");
    (local_records, input_rows, merged)
}

/// Three independent workers convert claim-locally without cross-worker
/// parking under every finish order: the workers emit `512`, `512`, and `100`
/// exact claim-local records (`1,124` total across `6,144` input rows), the
/// production `OwnerFold` merge matches an independently derived exact string
/// count map, results are independent of finish order, and all pool
/// reservations settle to zero.
///
/// # Panics
///
/// Panics if per-worker contributions, exact records, production-merged counts,
/// order independence, or reservation release differ.
#[test]
fn test_fl_workers_convert_claim_locally_independent_of_order() {
    let mut expected_merged: BTreeMap<Option<String>, (i64, i64)> = BTreeMap::new();
    for (base, span) in [(0_u32, 512_u32), (256, 512), (0, 100)] {
        for i in 0..2_048_u32 {
            let key = Some(format!("v{}", base + i % span));
            let entry = expected_merged.entry(key).or_insert((0, 0));
            *entry = (entry.0 + 1, entry.1 + 1);
        }
    }
    for order in [[0, 2, 1], [2, 0, 1], [1, 0, 2], [1, 2, 0]] {
        let (local_records, input_rows, merged) = fl_claim_local_workers(order);
        assert_eq!(local_records, [512, 512, 100], "order {order:?}");
        assert_eq!(local_records.into_iter().sum::<usize>(), 1_124);
        assert_eq!(input_rows, 6_144);
        assert_eq!(merged, expected_merged, "order {order:?}");
    }
}

/// Two consecutive scheduled claims of nonempty same-dictionary Vortex batches
/// convert claim-locally inside `consume_claim_batch` before binding the next
/// claim (never merging inside `FrontLight`), and constrained split-claim
/// sizing admits a `4,096`-row claim with `1,024`-row windows into a tight
/// `1,025`-word buffer even when the pool refuses 4-way growth.
///
/// # Panics
///
/// Panics if claim-boundary flush ordering, exact record counts, or
/// constrained split-claim sizing diverge.
#[test]
fn test_fl_scheduled_claim_boundary_converts_and_sizes_on_window_rows() {
    use crate::engine::t1::T1;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    assert_eq!(
        lay.front_plan.single_claim_words(4_096, 1_024, 1_024),
        Some(1_025)
    );
    assert_eq!(
        lay.front_plan.single_claim_words(4_096, 4_096, 1_024),
        Some(2_561)
    );

    let dict: Vec<_> = (0..1_024).map(|i| format!("k{i}")).collect();
    let vals = VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
    let make_batch = || {
        let codes = PrimitiveArray::from_iter((0..1_024_u32).map(|i| i % 64)).into_array();
        let dict_arr = DictArray::try_new(codes, vals.clone())
            .expect("dict")
            .into_array();
        let struct_arr = StructArray::try_new(
            vortex::dtype::FieldNames::from(["url"]),
            vec![dict_arr],
            1_024,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();
        vortex_datafusion::VortexScanBatch::Vortex(struct_arr)
    };
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_025]);
    let t1_plan = crate::engine::t1::T1Plan {
        pinned_partition_bits: Some(super::FRONT_LIGHT_PBITS),
        policy: crate::engine::t1::T1BypassPolicy {
            declared_bypass: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, t1_plan).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    // Warm claim 1a first, then pin the pool below 4-way growth (2,561 * 8 B) for claim 1b.
    w.consume_claim_batch(make_batch(), (1, 4_096)).expect("seq 1a");
    assert_eq!(w.front.bound_counted_rows_mut().copied(), Some(1_024));
    assert_eq!(w.front.storage_words(), 1_025, "must not grow to 4-way 2,561 words");
    let ballast = datafusion::execution::memory_pool::MemoryConsumer::new("ballast")
        .register(&pool);
    ballast.try_grow((16 << 20) - pool.reserved() - 1024).expect("ballast");
    w.consume_claim_batch(make_batch(), (1, 4_096)).expect("seq 1b");
    assert_eq!(w.front.bound_counted_rows_mut().copied(), Some(2_048));
    // Claim 2 (same dictionary) must flush claim 1 BEFORE binding claim 2.
    w.consume_claim_batch(make_batch(), (2, 1_024)).expect("seq 2");
    assert_eq!(
        w.front.bound_counted_rows_mut().copied(),
        Some(1_024),
        "claim 1 must flush before claim 2 binds"
    );
    drop(ballast);
    let _ = w.front.finish(&mut w.t1, &mut w.store).expect("fl fin");
    w.t1.finish(&mut w.store).expect("t1 fin");
    assert_eq!(w.store.total_records(), 128, "two independent claims emit 64 + 64");
    drop((w.lane, w.dict_cache, w.part_charge, w.store, shared));
    assert_eq!(pool.reserved(), 0);
}
