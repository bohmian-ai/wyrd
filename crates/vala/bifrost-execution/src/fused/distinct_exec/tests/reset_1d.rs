// Acceptance contracts for typed producers, resident runs, and compact DISTINCT.

/// Writes `batch` as `files` Vortex files, registers them as `t` over
/// `width` partitions, and asserts every `(sql, fused)` matches unfused SQL
/// with the expected fusion, leaving no reservation behind. Each side runs
/// its own freshly planned query, so no plan node's execution state (such
/// as a `TopK` dynamic filter) carries from one run into the other.
///
/// # Errors
///
/// Propagates planning, execution, and rendering failures.
///
/// # Panics
///
/// Panics if writing a file fails, or if output, fusion, or the pool's
/// final reservation differs.
async fn reset_sql_parity(
    batch: &RecordBatch,
    files: usize,
    width: usize,
    sqls: &[(&str, bool)],
) -> datafusion::error::Result<()> {
    use datafusion::physical_plan::collect;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let per_file = batch.num_rows().div_ceil(files);
    for f in 0..files {
        let rows = batch.slice(f * per_file, per_file.min(batch.num_rows() - f * per_file));
        write_vortex_batch_to_store(&store, &session, &format!("r1d/p-{f}.vortex"), &rows).await;
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx = make_vortex_listing_ctx(
        store,
        &session,
        batch.schema(),
        "memory://r1d/",
        "memory://r1d/r1d/",
        width,
        Arc::clone(&pool),
    );
    let render =
        |b: &[RecordBatch]| arrow::util::pretty::pretty_format_batches(b).map(|t| t.to_string());
    for &(sql, fused) in sqls {
        let base = ctx.sql(sql).await?.create_physical_plan().await?;
        let expected = render(&collect(base, ctx.task_ctx()).await?)?;
        let plan = ctx.sql(sql).await?.create_physical_plan().await?;
        let plan = crate::fused::planner::fuse_vortex_plans(plan);
        assert_eq!(
            plan_contains_fused_distinct(&plan),
            fused,
            "fusion of: {sql}"
        );
        assert_eq!(
            render(&collect(plan, ctx.task_ctx()).await?)?,
            expected,
            "{sql}"
        );
        assert_eq!(pool.reserved(), 0, "leak after: {sql}");
    }
    Ok(())
}

/// Returns `n` distinct fingerprints spread over every route bucket.
fn reset_fps(n: u64) -> Vec<[u64; 2]> {
    (1..=n)
        .map(|i| [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i.rotate_left(17)])
        .collect()
}

/// Returns the route bucket of `fp` at `bits` partition bits.
fn reset_route(fp: [u64; 2], bits: u8) -> u32 {
    crate::storage::dictionary::key::KeyHash::of(&fp).partition(u32::from(bits))
}

/// Maps a missing runs result to an internal error.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`](datafusion::error::DataFusionError::Internal)
/// naming `what` when `value` is `None`.
fn reset_some<T>(value: Option<T>, what: &str) -> datafusion::error::Result<T> {
    value.ok_or_else(|| datafusion::error::DataFusionError::Internal(format!("{what} refused")))
}

/// Direct counting folds each maximal run of equal row-valid codes, across
/// tiles and around row NULLs, into one weighted record: every row counts
/// once, NULL dictionary entries credit NULL, and 4 records stand for 2,048
/// rows.
///
/// # Errors
///
/// Propagates a direct-run feed or flush failure.
///
/// # Panics
///
/// Panics if the emitted runs or the valid and NULL row tallies differ.
#[test]
fn reset_1d_direct_count_weighted_runs() -> datafusion::error::Result<()> {
    use crate::fused::grouped_exec::direct_runs_for_test;

    let fps: Vec<[u64; 2]> = (0..4_u64).map(|c| [c + 1, !c]).collect();
    let a: Vec<u32> = [0; 700].into_iter().chain([1; 324]).collect();
    let b: Vec<u32> = [1; 100]
        .into_iter()
        .chain([2; 400])
        .chain([3; 524])
        .collect();
    let mask: Vec<bool> = (0..1_024).map(|i| i % 10 != 0).collect();
    let (emitted, valid, nulls) =
        direct_runs_for_test(&fps, &[(&a, None), (&b, Some(&mask))], &[3])?;
    assert_eq!(
        emitted,
        vec![(0, 700), (1, 414), (2, 360), (3, 471)],
        "run across tiles emits once"
    );
    assert_eq!((valid, nulls), (1_945, 103 + 471));
    assert_eq!(valid + 103, 2_048, "every row counted exactly once");
    Ok(())
}

/// Filtered `Int32` keys, `Int32` distinct values, and mixed string and
/// `Int32` lanes agree with unfused SQL across files and widths.
///
/// # Errors
///
/// Propagates a malformed fixture batch.
///
/// # Panics
///
/// Panics if any query's output, fusion, or final reservation differs from
/// unfused SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_1d_filtered_mixed_int32() -> datafusion::error::Result<()> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, true),
        Field::new("u", DataType::Int32, true),
        Field::new("s", DataType::Utf8, true),
    ]));
    let n = 12_000_i32;
    let cols: Vec<ArrayRef> = vec![
        Arc::new(arrow::array::Int32Array::from_iter(
            (0..n).map(|i| (i % 29 != 0).then_some(i % 7)),
        )),
        Arc::new(arrow::array::Int32Array::from_iter(
            (0..n).map(|i| (i % 31 != 0).then_some((i * 13) % 500)),
        )),
        Arc::new(StringArray::from_iter(
            (0..n).map(|i| (i % 37 != 0).then(|| format!("s{}", i % 5))),
        )),
    ];
    let batch = RecordBatch::try_new(schema, cols)?;
    let sqls = [
        (
            "SELECT g, COUNT(DISTINCT u) AS d FROM t WHERE u > 37 GROUP BY g ORDER BY g",
            true,
        ),
        (
            "SELECT s, g, COUNT(DISTINCT u) AS d FROM t WHERE g <> 3 GROUP BY s, g ORDER BY s, g",
            true,
        ),
        (
            "SELECT g, COUNT(DISTINCT s) AS d FROM t WHERE u < 400 GROUP BY g ORDER BY g",
            true,
        ),
    ];
    for (files, width) in [(1, 1), (3, 4)] {
        reset_sql_parity(&batch, files, width, &sqls).await?;
    }
    Ok(())
}

/// Concurrent eligible requests elect exactly one builder and all receive
/// that one published run.
///
/// # Errors
///
/// Propagates a refused admission, build, or join.
///
/// # Panics
///
/// Panics if a builder task panics, the requests receive different runs,
/// the run length differs, or more than one build is elected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_1d_fingerprint_single_builder() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::RunsHarness;

    let harness = Arc::new(RunsHarness::new(&reset_fps(20_000))?);
    let start = Arc::new(tokio::sync::Barrier::new(8));
    let mut joins = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (h, start) = (Arc::clone(&harness), Arc::clone(&start));
        joins.spawn(async move {
            start.wait().await;
            h.runs(&tokio_util::sync::CancellationToken::new()).await
        });
    }
    let mut got = Vec::new();
    while let Some(joined) = joins.join_next().await {
        let runs =
            joined.map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))??;
        got.push(reset_some(runs, "runs")?);
    }
    assert!(
        got.iter().all(|r| Arc::ptr_eq(r, &got[0])),
        "one published run"
    );
    assert_eq!(got[0].len(), 20_000);
    assert_eq!(
        harness.census(),
        (1, 0, true, true),
        "exactly one build elected"
    );
    Ok(())
}

/// A cancelled builder publishes nothing, releases its flight and charges,
/// and a later request elects a successor that completes.
///
/// # Errors
///
/// Propagates a refused admission or build.
///
/// # Panics
///
/// Panics if the cancelled build succeeds, publishes, or retains a charge,
/// or the retry's run or census differs.
#[tokio::test]
async fn reset_1d_fingerprint_cancel_retry() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::RunsHarness;

    let harness = RunsHarness::new(&reset_fps(9_000))?;
    let before = harness.used();
    let (cancelled, live) = (
        tokio_util::sync::CancellationToken::new(),
        tokio_util::sync::CancellationToken::new(),
    );
    cancelled.cancel();
    let leader = reset_some(harness.lead(), "leader")?;
    assert!(leader.finish(&harness, &cancelled).is_err());
    assert_eq!(
        harness.census(),
        (1, 0, false, true),
        "no partial run published"
    );
    assert_eq!(
        harness.used(),
        before,
        "cancelled build released every charge"
    );
    assert!(harness.runs(&cancelled).await.is_err());
    let runs = reset_some(harness.runs(&live).await?, "retry")?;
    assert_eq!(runs.len(), 9_000);
    assert_eq!(harness.census(), (2, 0, true, true));
    Ok(())
}

/// Builds runs of `fps` against `resources`, returning them with the
/// number of ledger charges taken and dictionary entries visited.
///
/// # Errors
///
/// Propagates a cancelled build.
fn reset_counted_build(
    fps: &[[u64; 2]],
    validity: Option<Vec<bool>>,
    resources: &crate::resources::OracleMetadataResources,
) -> datafusion::error::Result<(
    Option<crate::storage::dictionary::cache::FingerprintRuns>,
    usize,
    usize,
)> {
    let (mut charges, mut visits) = (0, 0);
    let runs = crate::storage::dictionary::cache::runs_harness::build_runs_visiting(
        fps,
        validity,
        &tokio_util::sync::CancellationToken::new(),
        |b| {
            charges += 1;
            resources.try_reserve_metadata(b).ok()
        },
        || visits += 1,
    )?;
    Ok((runs, charges, visits))
}

/// Building runs over `N` eligible entries visits exactly `2 * N` entries
/// (one counting and one scatter traversal) and places each in source
/// order; an invalid entry declines during counting after `N` visits and
/// before the records charge. The ledger peak during the build equals the
/// published runs' retained bytes, so no scratch is charged, and every
/// charge is released once the runs drop.
///
/// # Errors
///
/// Propagates a cancelled build.
///
/// # Panics
///
/// Panics if the traversal count, charge count, ledger peak or release,
/// bucket placement, or counting-time decline differs.
#[test]
fn reset_1d_two_traversals() -> datafusion::error::Result<()> {
    let resources = crate::resources::OracleResources::for_test().metadata();
    let before = resources.process_memory_used_bytes();
    assert_eq!(
        resources.process_memory_peak_bytes(),
        before,
        "fresh ledger"
    );
    let fps = reset_fps(10_000);
    let (runs, charges, visits) = reset_counted_build(&fps, None, &resources)?;
    let runs = reset_some(runs, "runs")?;
    assert_eq!(visits, 2 * fps.len(), "exactly two traversals");
    assert_eq!(charges, 2, "index then records, once each");
    let retained = runs.retained_bytes() as u64;
    assert_eq!(
        resources.process_memory_peak_bytes() - before,
        retained,
        "build peak is the retained output: no scratch charge"
    );
    assert_eq!(resources.process_memory_used_bytes() - before, retained);
    let mut placed = 0;
    for bucket in 0..1_u32 << 11 {
        let want: Vec<[u64; 2]> = fps
            .iter()
            .copied()
            .filter(|&fp| reset_route(fp, 11) == bucket)
            .collect();
        assert_eq!(
            runs.partition(bucket, 11),
            Some(want.as_slice()),
            "bucket {bucket}"
        );
        placed += want.len();
    }
    assert_eq!(placed, fps.len(), "each entry scattered once");
    drop(runs);
    assert_eq!(resources.process_memory_used_bytes(), before);
    let validity = (0..fps.len()).map(|i| i != 9_999).collect();
    let (declined, charges, visits) = reset_counted_build(&fps, Some(validity), &resources)?;
    assert!(declined.is_none());
    assert_eq!((charges, visits), (1, fps.len()), "declined while counting");
    assert_eq!(resources.process_memory_used_bytes(), before);
    Ok(())
}

/// Runs store 16-byte pairs grouped by 2,049 offsets exactly as a stable
/// bucket sort of the source; the owner plans 24 logical bytes per identity
/// independently of that physical width, and the query pool never carries
/// the metadata-ledger charge.
///
/// # Errors
///
/// Propagates a refused build or pin.
///
/// # Panics
///
/// Panics if the bucket order, offsets, physical or logical byte counts,
/// metadata charge, or query-pool reservation differs.
#[test]
fn reset_1d_physical_logical_bytes() -> datafusion::error::Result<()> {
    use super::merge::entry_runs::EntryRunSet;
    use crate::storage::dictionary::cache::FingerprintRuns;
    use crate::storage::dictionary::cache::runs_harness::build_runs;

    let resources = crate::resources::OracleResources::for_test().metadata();
    let (live, before) = (
        tokio_util::sync::CancellationToken::new(),
        resources.process_memory_used_bytes(),
    );
    let fps = reset_fps(7_000);
    let runs = build_runs(&fps, None, &live, |b| {
        resources.try_reserve_metadata(b).ok()
    })?;
    let runs = Arc::new(reset_some(runs, "runs")?);
    let mut want = fps.clone();
    want.sort_by_key(|&fp| reset_route(fp, 11));
    let mut offsets = vec![0_usize];
    let mut got = Vec::new();
    for bucket in 0..1_u32 << 11 {
        got.extend_from_slice(reset_some(runs.partition(bucket, 11), "bucket")?);
        offsets.push(got.len());
    }
    assert_eq!(
        (got, offsets.len()),
        (want, 2_049),
        "ordered pairs and offsets"
    );
    let header = std::mem::size_of::<FingerprintRuns>() + 2 * std::mem::size_of::<usize>();
    assert_eq!(runs.record_bytes(), 16 * 7_000);
    assert_eq!(runs.retained_bytes(), 2_049 * 4 + 16 * 7_000 + header);
    let charged = resources.process_memory_used_bytes() - before;
    assert_eq!(charged, runs.retained_bytes() as u64);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut pins = EntryRunSet::new("pins", &pool);
    pins.pin(Arc::clone(&runs))?;
    pins.pin(Arc::clone(&runs))?;
    assert_eq!((pins.records(), pins.logical_bytes()), (7_000, 24 * 7_000));
    assert!(
        pool.reserved() < 1_024,
        "query pool holds only the pin vector"
    );
    drop((pins, runs));
    assert_eq!(
        (pool.reserved(), resources.process_memory_used_bytes()),
        (0, before)
    );
    Ok(())
}

/// Aborting a pending leader wakes its waiters, which elect exactly one
/// successor and share its published run.
///
/// # Errors
///
/// Propagates a refused admission or build.
///
/// # Panics
///
/// Panics if a waiter completes before the leader drops, the waiters
/// receive different runs, or more than one successor is elected.
#[tokio::test]
async fn reset_1d_leader_drop_retry() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::RunsHarness;

    let harness = RunsHarness::new(&reset_fps(5_000))?;
    let live = tokio_util::sync::CancellationToken::new();
    let leader = reset_some(harness.lead(), "leader")?;
    let (mut a, mut b) = (Box::pin(harness.runs(&live)), Box::pin(harness.runs(&live)));
    assert!(futures_util::poll!(a.as_mut()).is_pending());
    assert!(futures_util::poll!(b.as_mut()).is_pending());
    drop(leader);
    let (a, b) = (reset_some(a.await?, "a")?, reset_some(b.await?, "b")?);
    assert!(Arc::ptr_eq(&a, &b), "waiters share the successor's run");
    assert_eq!(
        harness.census(),
        (2, 0, true, true),
        "exactly one successor elected"
    );
    Ok(())
}

/// One waiter cancels and returns its own cancellation while the leader
/// and the other waiter complete with the same run.
///
/// # Errors
///
/// Propagates a refused admission or build.
///
/// # Panics
///
/// Panics if a waiter completes early, the cancelled waiter succeeds, or
/// the leader and remaining waiter receive different runs.
#[tokio::test]
async fn reset_1d_waiter_cancel() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::RunsHarness;

    let harness = RunsHarness::new(&reset_fps(5_000))?;
    let (live, quit) = (
        tokio_util::sync::CancellationToken::new(),
        tokio_util::sync::CancellationToken::new(),
    );
    let leader = reset_some(harness.lead(), "leader")?;
    let (mut stay, mut leave) = (Box::pin(harness.runs(&live)), Box::pin(harness.runs(&quit)));
    assert!(futures_util::poll!(stay.as_mut()).is_pending());
    assert!(futures_util::poll!(leave.as_mut()).is_pending());
    quit.cancel();
    assert!(
        leave.await.is_err(),
        "the cancelled waiter returns cancellation"
    );
    let built = reset_some(leader.finish(&harness, &live)?, "leader")?;
    let got = reset_some(stay.await?, "waiter")?;
    assert!(Arc::ptr_eq(&built, &got));
    assert_eq!(harness.census(), (1, 0, true, true));
    Ok(())
}

/// A ledger refusal returns no runs, so the caller ingests the entries
/// exactly; it releases the flight and index charges, and the same request
/// succeeds once room returns.
///
/// # Errors
///
/// Propagates a refused admission or a failed request.
///
/// # Panics
///
/// Panics if the refused request returns runs or keeps a charge, or the
/// retry's run or census differs.
#[tokio::test]
async fn reset_1d_refusal_retry() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::RunsHarness;

    let harness = RunsHarness::new(&reset_fps(6_000))?;
    let live = tokio_util::sync::CancellationToken::new();
    let holds = harness.fill_ledger(4_096)?;
    let used = harness.used();
    assert!(
        harness.runs(&live).await?.is_none(),
        "refused runs fall back to entries"
    );
    assert_eq!(harness.used(), used, "refusal released its reservations");
    assert_eq!(harness.census(), (1, 0, false, true));
    drop(holds);
    let runs = reset_some(harness.runs(&live).await?, "retry")?;
    assert_eq!(runs.len(), 6_000, "admitted build holds every identity");
    assert_eq!(harness.census(), (2, 0, true, true));
    Ok(())
}

/// Table and runs slots of one dictionary evict independently, a held run
/// keeps its own charge after its slot is retired, and a leader elected
/// before a clear never publishes after it.
///
/// # Errors
///
/// Propagates a refused admission or build.
///
/// # Panics
///
/// Panics if slot eviction, the held run's charge, or the retired
/// leader's fencing differs.
#[tokio::test]
async fn reset_1d_generation_lru() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::RunsHarness;

    let live = tokio_util::sync::CancellationToken::new();
    let mut harness = RunsHarness::new(&reset_fps(4_000))?;
    let runs = reset_some(harness.runs(&live).await?, "runs")?;
    assert_eq!(harness.evict_unpinned(), None, "both slots pinned");
    harness.release_entry();
    assert_eq!(
        harness.evict_unpinned(),
        Some(false),
        "unpinned table evicts alone"
    );
    assert_eq!(harness.census(), (1, 0, true, false));
    harness.clear();
    assert_eq!(
        harness.used(),
        runs.retained_bytes() as u64,
        "held run keeps its charge"
    );
    drop(runs);
    assert_eq!(harness.used(), 0);

    let late = RunsHarness::new(&reset_fps(4_000))?;
    let leader = reset_some(late.lead(), "leader")?;
    late.clear();
    assert!(
        leader.finish(&late, &live)?.is_none(),
        "retirement fences the late publisher"
    );
    assert_eq!(late.census(), (1, 0, false, false));
    assert!(
        late.runs(&live).await?.is_none(),
        "retired entry elects nothing"
    );
    Ok(())
}

/// Every owner partition at widths 0 through 11 borrows exactly the
/// identities direct routing sends it, and wider or out-of-range requests
/// are refused.
///
/// # Errors
///
/// Propagates a refused build.
///
/// # Panics
///
/// Panics if any partition's identities differ from direct routing or an
/// out-of-range partition is served.
#[test]
fn reset_1d_bucket_width_parity() -> datafusion::error::Result<()> {
    use crate::storage::dictionary::cache::runs_harness::build_runs;

    let resources = crate::resources::OracleResources::for_test().metadata();
    let live = tokio_util::sync::CancellationToken::new();
    let fps = reset_fps(3_000);
    let runs = build_runs(&fps, None, &live, |b| {
        resources.try_reserve_metadata(b).ok()
    })?;
    let runs = reset_some(runs, "runs")?;
    for bits in 0..=11_u8 {
        let mut routed = vec![Vec::new(); 1 << bits];
        for &fp in &fps {
            routed[reset_route(fp, bits) as usize].push(fp);
        }
        for (part, mut want) in (0_u32..).zip(routed) {
            let mut got = reset_some(runs.partition(part, bits), "partition")?.to_vec();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "width {bits} partition {part}");
        }
        assert!(runs.partition(1 << bits, bits).is_none());
    }
    assert!(runs.partition(0, 12).is_none());
    Ok(())
}

/// Composite grouping with NULL keys, duplicate distinct identities, and
/// `SUM`/`COUNT` riders matches unfused SQL across files and widths.
///
/// # Errors
///
/// Propagates a malformed fixture batch.
///
/// # Panics
///
/// Panics if any query's output, fusion, or final reservation differs from
/// unfused SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_1d_composite_distinct_riders() -> datafusion::error::Result<()> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("a", DataType::Utf8, true),
        Field::new("b", DataType::Int64, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("v", DataType::Int64, false),
    ]));
    let n = 15_000_i64;
    let cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter(
            (0..n).map(|i| (i % 11 != 0).then(|| format!("a{}", i % 4))),
        )),
        Arc::new(Int64Array::from_iter(
            (0..n).map(|i| (i % 13 != 0).then_some(i % 3)),
        )),
        Arc::new(Int64Array::from_iter(
            (0..n).map(|i| (i % 17 != 0).then_some(i % 97)),
        )),
        Arc::new(Int64Array::from_iter_values((0..n).map(|i| i % 10))),
    ];
    let batch = RecordBatch::try_new(schema, cols)?;
    let sqls = [
        (
            "SELECT a, b, COUNT(DISTINCT uid) AS d, SUM(v) AS s, COUNT(*) AS c FROM t GROUP BY a, b ORDER BY a, b",
            true,
        ),
        (
            "SELECT a, b, COUNT(DISTINCT uid) AS d, SUM(v) AS s FROM t GROUP BY a, b ORDER BY d DESC, a, b LIMIT 5",
            true,
        ),
    ];
    for (files, width) in [(1, 1), (4, 4)] {
        reset_sql_parity(&batch, files, width, &sqls).await?;
    }
    Ok(())
}

/// Two-pass admission keeps every complete winner: tied count-6 winners,
/// an OFFSET landing inside the tie, and count-1 singleton winners split
/// across files all match unfused SQL at widths 1 and 4.
///
/// # Errors
///
/// Propagates fixture, planning, or execution failures.
///
/// # Panics
///
/// Panics if any query misses two-pass admission, differs from unfused SQL,
/// or leaks a reservation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_1d_two_pass_admission() -> datafusion::error::Result<()> {
    use crate::fused::two_pass_exec::tests::two_pass_threshold_parity;

    let base = "SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC, user_id ASC";
    let sqls = [
        format!("{base} LIMIT 2"),
        format!("{base} LIMIT 1 OFFSET 1"),
        format!("{base} LIMIT 12 OFFSET 1"),
    ];
    let sqls: Vec<&str> = sqls.iter().map(String::as_str).collect();
    for width in [1, 4] {
        for (sql, (two_pass, got, want, leaked)) in sqls
            .iter()
            .zip(two_pass_threshold_parity(&sqls, width).await?)
        {
            assert!(two_pass, "two-pass admission at width {width}: {sql}");
            assert_eq!(got, want, "width {width}: {sql}");
            assert_eq!(leaked, 0, "width {width}: {sql}");
        }
    }
    Ok(())
}

/// Duplicate-heavy global integer `COUNT(DISTINCT)` input collapses adjacent
/// duplicates before `T1` push so physical records pushed (`pushed_pairs`) and
/// stored (`emitted_pairs`) are strictly fewer than `input_rows`, never
/// inflated to `tile_len`.
///
/// # Panics
///
/// Panics if `pushed_pairs` or `emitted_pairs` equals `input_rows` instead of
/// the actual post-collapse record count.
#[test]
fn global_int_distinct_duplicate_heavy_reports_physical_emitted_pairs_not_tile_len() {
    use crate::fused::distinct_exec::ingest::EngineIngestWorker;
    use crate::fused::distinct_exec::plan::DistinctEngineLayout;
    use crate::fused::distinct_exec::spec::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
    use crate::fused::spec::AggregateOutputMode;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut worker =
        EngineIngestWorker::try_new(layout, 0, 16, 16, 1, &pool, cancel).expect("worker");
    let schema = Arc::new(Schema::new(vec![Field::new("uid", DataType::Int64, true)]));
    // 500 consecutive 42s + 500 consecutive NULLs + 24 consecutive 99s = 1024 input rows,
    // which must collapse to exactly 3 physical records pushed (42, NULL, 99).
    let mut vals: Vec<Option<i64>> = Vec::with_capacity(1024);
    vals.extend(std::iter::repeat_n(Some(42), 500));
    vals.extend(std::iter::repeat_n(None, 500));
    vals.extend(std::iter::repeat_n(Some(99), 24));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vals))])
        .expect("build batch");
    worker.consume_arrow_batch(&batch).expect("ingest");
    let res = worker.finish().expect("finish");
    assert_eq!(res.input_rows, 1024);
    assert_eq!(res.qualifying_rows, 1024);
    assert_eq!(res.pushed_pairs, 3, "pushed_pairs must reflect post-collapse records, not tile_len");
    assert_eq!(res.emitted_pairs, 3, "physical stored records must be fewer than input rows");
    assert_eq!(res.local_duplicate_hits, 1021);
}
