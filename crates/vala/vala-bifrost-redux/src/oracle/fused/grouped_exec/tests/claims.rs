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
    use crate::oracle::vortex_engine::morsel::planned_file_rows;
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
    let morsel = crate::oracle::vortex_engine::morsel::Morsel::new(0, byte_range, 1);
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
    use crate::oracle::engine::front_light::detect_host_machine_facts;
    use crate::oracle::engine::t1::T1Plan;
    use crate::oracle::engine::{RecordDesc, SlotKind};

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
    let desc = crate::oracle::engine::RecordDesc::try_new(
        3,
        2,
        &[crate::oracle::engine::SlotKind::Count, crate::oracle::engine::SlotKind::MinCode],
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

/// Representative part, counted rows, and code-sorted `[code, count]` pairs
/// of one parked or bound single-key `FrontLight` part.
type FoldSummary = (u32, u64, Vec<[u32; 2]>);

/// Summarizes `parked` as a [`FoldSummary`].
fn fold_summary(parked: &crate::oracle::engine::front_light::fold::ParkedCodes) -> FoldSummary {
    let (rows, counts) = parked.counts();
    let mut counts = counts.to_vec();
    counts.sort_unstable();
    (parked.part_id(), rows, counts)
}

/// Runs three `FrontLight` workers sharing one fold: workers `0` and `1`
/// claim overlapping code ranges (`0..512`, `256..768`, 4 rows per code) of
/// one 1,024-entry dictionary as parts `0` and `1`, worker `2` codes `0..100`
/// of a second dictionary with the same values as part `2`. Worker `late`, if
/// any, parks its part before any peer publishes and publishes it on its
/// turn; workers publish in `order`. Returns the parts parked just before the
/// last worker publishes plus the part it still binds afterwards (sorted by
/// representative), and each worker's `T1` record count once all finish.
///
/// # Panics
///
/// Panics if a claim does not route to `FrontLight` as the expected part, a
/// park, publish, emit, or finish fails, or the pool keeps a charge after
/// every worker drops.
fn fl_fold_workers(order: [usize; 3], late: Option<usize>) -> (Vec<FoldSummary>, Vec<usize>) {
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let dict: Vec<_> = (0..1_024).map(|i| format!("v{i}")).collect();
    let values = || VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
    let (a, d) = (values(), values());
    let claims = [(&a, 0, 512), (&a, 256, 512), (&d, 0, 100)];
    let mut bufs = vec![(vec![0_u64; 4_096], vec![0_u64; 1_024]); 3];
    let mut workers = Vec::new();
    for ((t1_buf, fl_buf), (vals, base, span)) in bufs.iter_mut().zip(claims) {
        let t1 = T1::try_open(t1_buf, &lay.desc, T1Plan::default()).expect("t1");
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, fl_buf);
        let codes = PrimitiveArray::from_iter((0..2_048_u32).map(|i| base + i % span));
        let ok = w.try_consume_single_dict_leaf(vals, codes.into_array(), &[Validity::AllValid]);
        assert!(ok.expect("claim"));
        let part = u32::try_from(workers.len()).ok();
        assert_eq!(w.front.bound_part_id(), part, "claim routes to FrontLight");
        workers.push(w);
    }
    let fold = std::sync::Mutex::new(super::FoldSlots::new(workers.len()));
    let mut own = late.map(|i| workers[i].front.park(&pool).expect("park").expect("parked"));
    let mut parts = Vec::new();
    for (turn, idx) in order.into_iter().enumerate() {
        if turn == 2 {
            parts.extend(fold.lock().expect("fold").parked.values().map(fold_summary));
        }
        let mine = own.take_if(|_| Some(idx) == late);
        workers[idx].publish_front(&fold, mine).expect("publish");
    }
    let last = &mut workers[order[2]];
    if let Some(parked) = last.front.park(&pool).expect("park") {
        parts.push(fold_summary(&parked));
        last.front.emit_parked(parked, &mut last.t1, &mut last.store).expect("emit");
    }
    parts.sort_unstable_by_key(|p| p.0);
    let records = workers
        .into_iter()
        .map(|w| {
            let super::FrontLightWorkerState { front, mut t1, mut store, .. } = w;
            front.finish(&mut t1, &mut store).expect("fl finish");
            t1.finish(&mut store).expect("t1 finish");
            store.total_records()
        })
        .collect();
    drop((fold, shared));
    assert_eq!(pool.reserved(), 0, "parked counts release their charge");
    (parts, records)
}

/// Finished workers over one dictionary fold by code before emitting, under
/// either finish order and when a worker publishes its parked part late
/// (after its peers, or after a peer parked the same dictionary): the folded
/// part keeps the absorbing worker's representative with each code's exact
/// count, every touched code reaches `T1` once (868 records: 768 shared codes
/// plus 100 codes of a second dictionary with the same values, never folded
/// into them), and no counts are lost or emitted twice.
///
/// # Panics
///
/// Panics if a parked or bound part or a worker's record count differs.
#[test]
fn test_fl_workers_fold_each_dictionary_once_before_emission() {
    let span = |lo: u32, hi: u32, n: u32| (lo..hi).map(move |c| [c, n]);
    let a0: FoldSummary = (0, 2_048, span(0, 512, 4).collect());
    let a1: FoldSummary = (1, 2_048, span(256, 768, 4).collect());
    let both = span(0, 256, 4).chain(span(256, 512, 8)).chain(span(512, 768, 4));
    let merged = |rep| (rep, 4_096, both.clone().collect());
    let d: FoldSummary = (2, 2_048, span(0, 48, 21).chain(span(48, 100, 20)).collect());
    for order in [[0, 2, 1], [2, 0, 1]] {
        let expected = (vec![a0.clone(), merged(1), d.clone()], vec![0, 868, 0]);
        assert_eq!(fl_fold_workers(order, None), expected, "order {order:?}");
    }
    let expected = (vec![merged(0), d.clone()], vec![0, 0, 868]);
    assert_eq!(fl_fold_workers([1, 0, 2], Some(0)), expected, "late after a peer parked");
    let expected = (vec![merged(0), a1, d], vec![868, 0, 0]);
    assert_eq!(fl_fold_workers([1, 2, 0], Some(0)), expected, "late as the last worker");
}
