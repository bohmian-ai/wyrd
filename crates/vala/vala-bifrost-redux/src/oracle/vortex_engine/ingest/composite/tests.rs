//! Unit and integration tests for composite fixed + multi-string key ingestion.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::collect;
use vortex::array::IntoArray as _;
use vortex::array::arrays::VarBinViewArray;

use super::super::super::agg_state::{
    AccSlot, AggKind, AggregateOutputMode, ResolvedScatterCol, ResolvedSegment, ScatterSpec,
};
use super::super::super::fuse_vortex_plans;
use super::super::super::german_str::{
    DictHandle, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
};
use super::super::super::memory::{IngestReservationPool, TrackedReservation};
use super::super::super::merge::{MergeContext, MergeTable};
use super::super::super::tests::setup_vortex_table;
use super::super::FinishedWorkerParts;
use super::super::SegmentWorkBufs;
use super::super::worker::WorkerKeyState;
use super::{
    CasePredScratch, CompositeIngestStats, CompositeLayout, CompositeRows, FixedIngestPlan,
    ResolvedHandleRow,
};
use crate::storage::CachedDecodedVarBinView;
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

/// Rows streamed through the single-probe composite ingest loop.
const STREAM_ROWS: u64 = 100_000_000;
/// Rows per streamed segment.
const BATCH_ROWS: usize = 65_536;
/// Semantic hosts (string column 0).
const HOSTS: usize = 61;
/// Distinct `(host, path)` group ids drawn by the generator.
const GROUPS: usize = 8_192;
/// Distinct path strings (string column 1).
const PATHS: usize = GROUPS.div_ceil(HOSTS);
/// Number of distinct fixed-key words.
const FIXED: usize = 5;

/// SplitMix64 finalizer used to derive deterministic run structure.
fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// One registered dictionary: its slot and per-code semantic hashes.
struct TestDict {
    /// Shared dictionary slot assigned by [`SharedBorrowedDictRegistry`].
    slot: u32,
    /// Per-code 64-bit semantic hashes matching `slot`'s entries.
    hashes: Vec<u64>,
}

impl TestDict {
    /// Returns the non-null [`ResolvedHandleRow`] for dictionary `code`.
    ///
    /// # Panics
    ///
    /// Panics if `code` exceeds `u32::MAX` or is out of bounds for [`Self::hashes`].
    fn row(&self, code: usize) -> ResolvedHandleRow {
        ResolvedHandleRow {
            valid: true,
            handle: DictHandle::new(self.slot, u32::try_from(code).expect("code")),
            hash: self.hashes[code],
        }
    }
}

/// Registers `values` as a decoded dictionary in `reg` and returns its
/// [`TestDict`] handle metadata.
///
/// # Panics
///
/// Panics if dictionary registration or hash computation fails.
fn register_dict(reg: &SharedBorrowedDictRegistry, values: &[String]) -> TestDict {
    let src = VarBinViewArray::from_iter_str(values.iter().map(String::as_str)).into_array();
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(values.iter().map(String::as_str)),
    ));
    let (slot, decoded) = reg.register(&src, &cached).expect("register dict");
    let hashes = reg
        .entry_hashes_for_decoded(slot, &decoded)
        .expect("entry hashes")
        .as_slice()
        .to_vec();
    TestDict { slot, hashes }
}

/// Returns the standard `(COUNT(*), SUM(i64), AVG(i64))` test aggregate suite.
fn build_count_sum_avg_aggs() -> [AggKind; 3] {
    [
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 0,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 0,
            input_type: DataType::Int64,
            input_nullable: false,
        },
    ]
}

/// Returns the standard 8-byte fixed + 2-string test [`CompositeLayout`].
const fn default_test_layout() -> CompositeLayout {
    CompositeLayout {
        fixed_class: 1,
        fixed_bytes: 8,
        valid_bytes: 1,
        num_strs: 2,
    }
}

/// Canonical semantic group id of `(fixed, host, path)`; a `NULL` path
/// collapses all paths of one `(fixed, host)` pair.
fn canon(fixed: usize, host: usize, path: Option<usize>) -> usize {
    match path {
        Some(p) => p * HOSTS + host,
        None => PATHS * HOSTS + fixed * HOSTS + host,
    }
}

/// Total canonical group slot count across non-null and `NULL`-path groups.
const CANON_SLOTS: usize = PATHS * HOSTS + FIXED * HOSTS;

/// Deterministic skewed run generator over multi-dictionary composite rows.
///
/// Each run repeats one semantic group under one of four handle encodings
/// (two dictionaries per string column with differing code assignments and
/// duplicate entries), so equal semantic keys arrive under different handles.
struct RunGen {
    /// Monotonic PRNG block counter.
    block: u64,
    /// Remaining repetitions of the current run.
    remaining: u32,
    /// Current fixed-key word.
    fixed: u64,
    /// Current host handle row (string column 0).
    h0: ResolvedHandleRow,
    /// Current path handle row (string column 1, nullable).
    h1: ResolvedHandleRow,
    /// Canonical group id of the current run.
    canon: usize,
}

impl RunGen {
    /// Creates a fresh deterministic [`RunGen`] starting at block `0`.
    fn new() -> Self {
        Self {
            block: 0,
            remaining: 0,
            fixed: 0,
            h0: ResolvedHandleRow::NULL,
            h1: ResolvedHandleRow::NULL,
            canon: 0,
        }
    }

    /// Starts a new deterministic run with skewed group selection and
    /// alternating dictionary encodings.
    ///
    /// # Panics
    ///
    /// Panics if derived indices overflow `u32`/`usize`.
    fn start_run(&mut self, hosts: &[TestDict; 2], paths: &[TestDict; 2]) {
        let x = splitmix(self.block);
        self.block += 1;
        self.remaining = 1 + u32::try_from(x % 12).expect("run");
        let u = x >> 32;
        let skew = (u * u) >> 32;
        let g = usize::try_from((skew * GROUPS as u64) >> 32).expect("group");
        let host = g % HOSTS;
        let path = g / HOSTS;
        let fixed = g % FIXED;
        let enc = splitmix(self.block ^ 0x55);
        // Host: dictionary A holds duplicate entries at `host` and `host + HOSTS`;
        // dictionary B holds hosts in reverse order.
        self.h0 = if enc & 1 == 0 {
            hosts[0].row(host + HOSTS * usize::from(enc & 4 != 0))
        } else {
            hosts[1].row(HOSTS - 1 - host)
        };
        let null_path = g % 97 == 0;
        self.h1 = if null_path {
            ResolvedHandleRow::NULL
        } else if enc & 2 == 0 {
            paths[0].row(path)
        } else {
            paths[1].row(PATHS - 1 - path)
        };
        self.fixed = fixed as u64;
        self.canon = canon(fixed, host, (!null_path).then_some(path));
    }

    /// Advances the generator by one row, starting a new run when `remaining == 0`.
    ///
    /// # Panics
    ///
    /// Panics if [`Self::start_run`] panics on index conversion.
    fn next(&mut self, hosts: &[TestDict; 2], paths: &[TestDict; 2]) {
        if self.remaining == 0 {
            self.start_run(hosts, paths);
        }
        self.remaining -= 1;
    }
}

/// Decodes a stored composite record back to its canonical group id.
///
/// # Panics
///
/// Panics if `key` is malformed, non-UTF-8, or missing expected `"host-"`/`"path-"` prefixes.
fn decode_canon(store: &StrStore<'_>, key: GermanStr) -> usize {
    let rec = store.resolve_out_of_line(key);
    let fixed =
        usize::try_from(u64::from_le_bytes(rec[0..8].try_into().expect("fixed"))).expect("fixed");
    let mask = rec[8];
    let handle = |i: usize| {
        let off = 9 + i * 8;
        DictHandle::from_le_bytes(rec[off..off + 8].try_into().expect("handle"))
    };
    let parse = |bytes: &[u8], prefix: &str| {
        std::str::from_utf8(bytes)
            .expect("utf8")
            .strip_prefix(prefix)
            .expect("prefix")
            .parse::<usize>()
            .expect("number")
    };
    assert_eq!(mask & 1, 1, "host column is never NULL");
    let host = parse(store.dict_handle_bytes(handle(0)), "host-");
    let path = (mask & 2 != 0).then(|| parse(store.dict_handle_bytes(handle(1)), "path-"));
    canon(fixed, host, path)
}

/// Asserts exact COUNT/SUM/AVG, HAVING, and Top-K parity between L2 output
/// `(keys, accs)` and per-canonical-group reference totals.
///
/// # Panics
///
/// Panics on any group count, aggregate value, HAVING, or Top-K mismatch.
fn assert_l2_parity_having_topk(
    keys: &[HashedGermanStr],
    accs: &[AccSlot],
    num_aggs: usize,
    store: &StrStore<'_>,
    ref_count: &[u64],
    ref_sum: &[i64],
) {
    let mut got_count = vec![0u64; CANON_SLOTS];
    let mut got_sum = vec![0i64; CANON_SLOTS];
    for (si, key) in keys.iter().enumerate() {
        let c = decode_canon(store, key.str);
        let base = si * num_aggs;
        let count = accs[base].lo;
        let sum = i64::from_ne_bytes(accs[base + 1].lo.to_ne_bytes());
        let AccSlot {
            lo: avg_sum_bits,
            hi: avg_count,
        } = accs[base + 2];
        assert_eq!(got_count[c], 0, "canonical group {c} stored exactly once");
        got_count[c] = count;
        got_sum[c] = sum;
        assert_eq!(avg_count, count, "AVG count matches COUNT(*)");
        assert_eq!(
            f64::from_bits(avg_sum_bits),
            sum as f64,
            "AVG sum matches SUM"
        );
    }
    assert_eq!(got_count, ref_count);
    assert_eq!(got_sum, ref_sum);

    // HAVING COUNT(*) >= threshold and Top-K by (SUM desc, group asc).
    let having = |counts: &[u64]| -> BTreeSet<usize> {
        (0..CANON_SLOTS).filter(|&c| counts[c] >= 200_000).collect()
    };
    assert_eq!(having(&got_count), having(ref_count));
    assert!(!having(ref_count).is_empty(), "skew yields heavy hitters");
    let top_k = |counts: &[u64], sums: &[i64]| -> Vec<usize> {
        let mut ids: Vec<usize> = (0..CANON_SLOTS).filter(|&c| counts[c] > 0).collect();
        ids.sort_by(|&a, &b| sums[b].cmp(&sums[a]).then(a.cmp(&b)));
        ids.truncate(10);
        ids
    };
    assert_eq!(top_k(&got_count, &got_sum), top_k(ref_count, ref_sum));
}

/// Registers two host dictionaries (one with duplicates, one reversed) and two
/// path dictionaries (forward and reversed) for multi-dictionary stream tests.
fn register_stream_dicts(reg: &SharedBorrowedDictRegistry) -> ([TestDict; 2], [TestDict; 2]) {
    let host_strs: Vec<String> = (0..HOSTS)
        .map(|h| format!("host-{h}"))
        .chain((0..HOSTS).map(|h| format!("host-{h}")))
        .collect();
    let host_rev: Vec<String> = (0..HOSTS).rev().map(|h| format!("host-{h}")).collect();
    let path_strs: Vec<String> = (0..PATHS).map(|p| format!("path-{p}")).collect();
    let path_rev: Vec<String> = (0..PATHS).rev().map(|p| format!("path-{p}")).collect();
    let hosts = [
        register_dict(reg, &host_strs),
        register_dict(reg, &host_rev),
    ];
    let paths = [
        register_dict(reg, &path_strs),
        register_dict(reg, &path_rev),
    ];
    (hosts, paths)
}

/// Asserts single-probe work-budget invariants for the streamed L2-resident run.
///
/// # Panics
///
/// Panics if row, probe, hash, scatter, or arena-record counts deviate from
/// the single-probe contract.
fn assert_stream_work_budget(
    worker: &WorkerKeyState<HashedGermanStr>,
    stats: &CompositeIngestStats,
    expected_probes: usize,
    ref_count: &[u64],
) {
    assert_eq!(stats.rows as u64, STREAM_ROWS);
    assert_eq!(
        stats.probes, expected_probes,
        "exactly one probe per run head"
    );
    assert_eq!(stats.hashes, stats.probes, "one hash evaluation per probe");
    assert!(
        stats.hashes < stats.rows / 2,
        "run-reused rows must not inflate hashes: {} vs {} rows",
        stats.hashes,
        stats.rows
    );
    assert!(!worker.is_scattered(), "admitted layout stays L2-resident");
    assert_eq!(
        worker.scattered_key_count(),
        0,
        "no raw aggregate replay rows"
    );
    let (keys, _) = worker.l2_keys_and_accs();
    let distinct_seen = ref_count.iter().filter(|&&c| c > 0).count();
    assert_eq!(keys.len(), distinct_seen);
    assert_eq!(
        stats.arena_records, distinct_seen,
        "arena records only for L2 inserts; existing-key hits under other handles allocate none"
    );
}

/// Populates one streamed segment batch of `n` rows from `generator`, updating
/// per-group reference `(ref_count, ref_sum)` and returning the batch's exact
/// expected probe count.
fn fill_stream_batch(
    generator: &mut RunGen,
    dicts: (&[TestDict; 2], &[TestDict; 2]),
    produced: u64,
    n: usize,
    rows: &mut CompositeRows,
    fixed_and_vals: (&mut Vec<u128>, &mut Vec<i64>),
    refs: (&mut [u64], &mut [i64]),
) -> usize {
    let (hosts, paths) = dicts;
    let (fixed_keys, vals) = fixed_and_vals;
    let (ref_count, ref_sum) = refs;
    fixed_keys.clear();
    vals.clear();
    for c in &mut rows.cols {
        c.clear();
    }
    let mut probes = 0usize;
    let mut prev: Option<(u64, DictHandle, DictHandle, bool, bool)> = None;
    for i in 0..n {
        generator.next(hosts, paths);
        let id = (
            generator.fixed,
            generator.h0.handle,
            generator.h1.handle,
            generator.h0.valid,
            generator.h1.valid,
        );
        if prev != Some(id) {
            probes += 1;
        }
        prev = Some(id);
        let v = i64::try_from((produced + i as u64) % 1000).expect("v") - 500;
        fixed_keys.push(u128::from(generator.fixed));
        rows.cols[0].push(generator.h0);
        rows.cols[1].push(generator.h1);
        vals.push(v);
        ref_count[generator.canon] += 1;
        ref_sum[generator.canon] += v;
    }
    rows.len = n;
    probes
}

/// Streams `STREAM_ROWS` multi-dictionary composite rows through the
/// worker's single-probe L2 ingest, then verifies exact COUNT/SUM/AVG,
/// HAVING, and Top-K parity against a per-row reference and the probe,
/// hash, and arena-record work budget.
fn stream_single_probe_exact_merge() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);
    let (hosts, paths) = register_stream_dicts(&reg);
    let dicts = reg.snapshot();

    let aggs = build_count_sum_avg_aggs();
    let spec = ScatterSpec::build(&aggs);
    let plan = FixedIngestPlan::select(&aggs);
    let mut worker = WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&pool))
        .with_l2_max_entries(CANON_SLOTS + 1);
    let layout = default_test_layout();
    let mut rows = CompositeRows {
        len: 0,
        cols: vec![
            Vec::with_capacity(BATCH_ROWS),
            Vec::with_capacity(BATCH_ROWS),
        ],
        pred_buf: Vec::new(),
        case_scratch: CasePredScratch::default(),
        reservation: None,
    };
    let mut fixed_keys: Vec<u128> = Vec::with_capacity(BATCH_ROWS);
    let mut vals: Vec<i64> = Vec::with_capacity(BATCH_ROWS);
    let mut arena = StrArena::new();
    let mut work = SegmentWorkBufs::default();
    let mut stats = CompositeIngestStats::default();

    let mut ref_count = vec![0u64; CANON_SLOTS];
    let mut ref_sum = vec![0i64; CANON_SLOTS];
    let mut expected_probes = 0usize;
    let mut generator = RunGen::new();
    let mut produced = 0u64;
    while produced < STREAM_ROWS {
        let n = usize::try_from((STREAM_ROWS - produced).min(BATCH_ROWS as u64)).expect("n");
        expected_probes += fill_stream_batch(
            &mut generator,
            (&hosts, &paths),
            produced,
            n,
            &mut rows,
            (&mut fixed_keys, &mut vals),
            (&mut ref_count, &mut ref_sum),
        );
        let cols = [ResolvedScatterCol::I64 {
            vals: std::mem::take(&mut vals),
            valid: Vec::new(),
            has_nulls: false,
        }];
        let resolved = ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        };
        stats += worker.ingest_composite_segment(
            (&rows, layout, &fixed_keys),
            (&plan, &aggs),
            resolved,
            (&dicts, &mut arena),
            &mut work,
        );
        let [ResolvedScatterCol::I64 { vals: v, .. }] = cols else {
            unreachable!("single i64 column")
        };
        vals = v;
        produced += n as u64;
    }

    assert_stream_work_budget(&worker, &stats, expected_probes, &ref_count);
    let (keys, accs) = worker.l2_keys_and_accs();
    let store = StrStore::single(&dicts, arena.as_slice());
    assert_l2_parity_having_topk(keys, accs, aggs.len(), &store, &ref_count, &ref_sum);

    drop(worker);
    drop(rows);
    drop(dicts);
    drop(reg);
    assert_eq!(
        pool.reserved(),
        0,
        "success path releases every reservation"
    );
}

/// Merges all flushed and scattered partitions in `finished` through a
/// fixed-layout [`MergeTable`] and asserts `generic_replay_rows() == 0` plus
/// exact COUNT/SUM/AVG parity against `(ref_count, ref_sum)`.
///
/// # Panics
///
/// Panics on merge failure, replay-row violation, or aggregate mismatch.
fn merge_and_verify_fixed_layout(
    finished: FinishedWorkerParts<HashedGermanStr>,
    aggs: &[AggKind],
    spec: &ScatterSpec,
    store: &StrStore<'_>,
    pool: &Arc<dyn MemoryPool>,
    ref_count: &[u64],
    ref_sum: &[i64],
) {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let out_schema: SchemaRef = Arc::new(Schema::empty());
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs,
        scatter_spec: spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 3,
        arrow_rows: false,
        store,
        hasher: &hasher,
        output_schema: &out_schema,
        ingest_res: &ingest_res,
    };
    let mut tracked = TrackedReservation::new("composite_merge_test", pool);
    let mut table = MergeTable::<HashedGermanStr>::new(aggs);
    for (flushed_vec, scattered_vec) in finished.flushed.into_iter().zip(finished.scattered) {
        table
            .merge_chunks(flushed_vec, scattered_vec, &ctx, &mut tracked, 0, false)
            .expect("fixed-layout merge");
    }
    assert_eq!(
        table.generic_replay_rows(),
        0,
        "admitted fixed-layout merge must perform 0 generic raw aggregate-column replay rows"
    );

    let mut unpacked = Vec::with_capacity(table.keys.len() * aggs.len());
    let mut row_scratch = Vec::with_capacity(aggs.len());
    let stride = table.word_layout.stride;
    for gi in 0..table.keys.len() {
        let gw = if stride > 0 {
            &table.acc_words[gi * stride..(gi + 1) * stride]
        } else {
            &[]
        };
        table.word_layout.unpack_group(gw, aggs, &mut row_scratch);
        unpacked.extend_from_slice(&row_scratch);
    }
    let mut got_count = vec![0u64; CANON_SLOTS];
    let mut got_sum = vec![0i64; CANON_SLOTS];
    for (si, key) in table.keys.iter().enumerate() {
        let c = decode_canon(store, key.str);
        let base = si * aggs.len();
        let count = unpacked[base].lo;
        let sum = unpacked[base + 1].lo.cast_signed();
        let avg = unpacked[base + 2];
        assert_eq!(got_count[c], 0, "group {c} merged exactly once");
        got_count[c] = count;
        got_sum[c] = sum;
        assert_eq!(avg.hi, count);
        assert_eq!(f64::from_bits(avg.lo), sum as f64);
    }
    assert_eq!(got_count, ref_count);
    assert_eq!(got_sum, ref_sum);
}

/// Asserts that `finished` flushed exactly `cap` distinct L2 groups and that
/// flushed + scattered row counts account for every input row `n`.
///
/// # Panics
///
/// Panics if flushed group count or total row count mismatches.
fn assert_overflow_partition_totals(
    finished: &FinishedWorkerParts<HashedGermanStr>,
    cap: usize,
    num_aggs: usize,
    n: usize,
) {
    let flushed_groups: usize = finished
        .flushed
        .iter()
        .flat_map(|v| v.iter())
        .map(|c| c.keys.len())
        .sum();
    assert_eq!(
        flushed_groups, cap,
        "L2 flushed exactly cap distinct groups"
    );
    let flushed_rows: u64 = finished
        .flushed
        .iter()
        .flat_map(|v| v.iter())
        .flat_map(|c| c.accs.chunks_exact(num_aggs).map(|s| s[0].lo))
        .sum();
    let scattered_rows: u64 = finished
        .scattered
        .iter()
        .flat_map(|v| v.iter())
        .map(|p| p.keys.len() as u64)
        .sum();
    assert_eq!(
        flushed_rows + scattered_rows,
        n as u64,
        "every row is either L2-aggregated or scattered"
    );
}

/// Forces L2 overflow so the tail bypasses L2 into partition scatter buffers
/// carrying the evaluated hash, then merges every flushed and scattered
/// partition through [`MergeTable`], asserting `generic_replay_rows() == 0`,
/// exact merged COUNT/SUM/AVG parity, and zero leaked reservations.
fn overflow_tail_and_fixed_layout_exact_merge() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);
    let host_strs: Vec<String> = (0..HOSTS).map(|h| format!("host-{h}")).collect();
    let path_strs: Vec<String> = (0..PATHS).map(|p| format!("path-{p}")).collect();
    let hosts = [
        register_dict(&reg, &host_strs),
        register_dict(&reg, &host_strs),
    ];
    let paths = [
        register_dict(&reg, &path_strs),
        register_dict(&reg, &path_strs),
    ];
    let dicts = reg.snapshot();
    let aggs = build_count_sum_avg_aggs();
    let spec = ScatterSpec::build(&aggs);
    let plan = FixedIngestPlan::select(&aggs);
    let cap = 1_000usize;
    let mut worker = WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&pool))
        .with_l2_max_entries(cap);
    let layout = default_test_layout();
    let n = 20_000usize;
    let mut rows = CompositeRows {
        len: n,
        cols: vec![Vec::with_capacity(n), Vec::with_capacity(n)],
        pred_buf: Vec::new(),
        case_scratch: CasePredScratch::default(),
        reservation: None,
    };
    let mut fixed_keys = Vec::with_capacity(n);
    let mut ref_count = vec![0u64; CANON_SLOTS];
    let mut ref_sum = vec![0i64; CANON_SLOTS];
    for i in 0..n {
        let g = (i / 2) % GROUPS;
        let fixed = g % FIXED;
        let host = g % HOSTS;
        let path = g / HOSTS;
        fixed_keys.push(fixed as u128);
        rows.cols[0].push(hosts[(i / 2) % 2].row(host));
        rows.cols[1].push(paths[(i / 4) % 2].row(path));
        let c = canon(fixed, host, Some(path));
        ref_count[c] += 1;
        ref_sum[c] += i64::try_from(i).expect("i fits i64");
    }
    let cols = [ResolvedScatterCol::I64 {
        vals: (0..i64::try_from(n).expect("n fits i64")).collect(),
        valid: Vec::new(),
        has_nulls: false,
    }];
    let resolved = ResolvedSegment {
        cols: &cols,
        agg_to_col: &spec.agg_to_col,
    };
    let mut arena = StrArena::new();
    let mut work = SegmentWorkBufs::default();
    let stats = worker.ingest_composite_segment(
        (&rows, layout, &fixed_keys),
        (&plan, &aggs),
        resolved,
        (&dicts, &mut arena),
        &mut work,
    );
    assert!(worker.is_scattered(), "cap {cap} overflows into scatter");
    let (keys, _) = worker.l2_keys_and_accs();
    assert!(
        keys.is_empty(),
        "enter_scatter_mode flushes L2 into partition chunks"
    );
    for &(key, hash) in &work.str_khs {
        assert_eq!(key.hash, hash, "scatter key carries its evaluated hash");
    }
    drop(work);
    assert!(stats.hashes < n, "adjacent duplicate rows reuse hashes");

    let finished = worker.finish(0, &aggs).expect("finish");
    assert_overflow_partition_totals(&finished, cap, aggs.len(), n);
    let store = StrStore::single(&dicts, arena.as_slice());
    merge_and_verify_fixed_layout(finished, &aggs, &spec, &store, &pool, &ref_count, &ref_sum);

    drop(rows);
    drop(dicts);
    drop(reg);
    assert_eq!(pool.reserved(), 0);
}

/// Forces two distinct composite keys to share an identical 64-bit hash and
/// verifies both survive L2 probing with exact separate aggregates and zero
/// arena-record allocations on subsequent hits.
fn forced_hash_collision_preserves_distinct_groups() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);
    let d = register_dict(
        &reg,
        &[
            "host-0".to_owned(),
            "host-1".to_owned(),
            "path-0".to_owned(),
        ],
    );
    let dicts = reg.snapshot();
    let aggs = [
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 0,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let spec = ScatterSpec::build(&aggs);
    let plan = FixedIngestPlan::select(&aggs);
    let mut worker = WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&pool))
        .with_l2_max_entries(CANON_SLOTS + 1);
    let layout = default_test_layout();
    // Force identical hash for both distinct host strings!
    let mut h_a = d.row(0);
    let mut h_b = d.row(1);
    h_a.hash = 0xDEAD_BEEF_CAFE_BABEu64;
    h_b.hash = 0xDEAD_BEEF_CAFE_BABEu64;
    let p0 = d.row(2);
    let rows = CompositeRows {
        len: 4,
        cols: vec![vec![h_a, h_b, h_a, h_b], vec![p0, p0, p0, p0]],
        pred_buf: Vec::new(),
        case_scratch: CasePredScratch::default(),
        reservation: None,
    };
    let fixed_keys = vec![7u128; 4];
    let cols = [ResolvedScatterCol::I64 {
        vals: vec![10, 100, 20, 200],
        valid: Vec::new(),
        has_nulls: false,
    }];
    let resolved = ResolvedSegment {
        cols: &cols,
        agg_to_col: &spec.agg_to_col,
    };
    let mut arena = StrArena::new();
    let mut work = SegmentWorkBufs::default();
    let stats = worker.ingest_composite_segment(
        (&rows, layout, &fixed_keys),
        (&plan, &aggs),
        resolved,
        (&dicts, &mut arena),
        &mut work,
    );
    assert_eq!(stats.probes, 4);
    assert_eq!(
        stats.arena_records, 2,
        "forced hash collision inserts 2 distinct groups and allocates 0 records on hits"
    );
    let (keys, accs) = worker.l2_keys_and_accs();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0].hash, keys[1].hash, "forced hash collision active");
    let store = StrStore::single(&dicts, arena.as_slice());
    let mut by_canon = std::collections::BTreeMap::new();
    for (si, k) in keys.iter().enumerate() {
        let c = decode_canon(&store, k.str);
        by_canon.insert(c, (accs[si * 2].lo, accs[si * 2 + 1].lo.cast_signed()));
    }
    assert_eq!(by_canon[&canon(7, 0, Some(0))], (2, 30));
    assert_eq!(by_canon[&canon(7, 1, Some(0))], (2, 300));
    drop(worker);
    drop(dicts);
    drop(reg);
    assert_eq!(pool.reserved(), 0);
}

/// End-to-end SQL composite GROUP BY over two string columns plus a fixed
/// key: parity with DataFusion for COUNT/SUM/AVG/HAVING/Top-K, actual hash
/// evaluations below row count, and a tight pool failing cleanly.
async fn sql_composite_parity_and_tight_pool() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("s1", DataType::Utf8, true),
        Field::new("s2", DataType::Utf8, true),
        Field::new("v", DataType::Int64, false),
    ]));
    let n = 8_192i64 * 7;
    let run_len = 8i64;
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from_iter_values(
                (0..n).map(|i| i32::try_from((i / run_len) % 7).expect("k")),
            )),
            Arc::new(StringArray::from_iter((0..n).map(|i| {
                let g = (i / run_len) % 211;
                (g % 23 != 0).then(|| format!("https://s1.example.com/{}/path-segment", g % 31))
            }))),
            Arc::new(StringArray::from_iter_values((0..n).map(|i| {
                format!(
                    "https://s2.example.com/{}/path-segment",
                    ((i / run_len) * 7) % 53
                )
            }))),
            Arc::new(Int64Array::from_iter_values((0..n).map(|i| i % 1000 - 500))),
        ],
    )
    .expect("batch");
    let sql = "SELECT k, s1, s2, COUNT(*) AS c, SUM(v) AS s, AVG(v) AS a FROM t \
               GROUP BY k, s1, s2 HAVING COUNT(*) > 20 ORDER BY s DESC, c DESC, k, s1, s2 \
               LIMIT 15";
    let n_usize = usize::try_from(n).expect("n");
    let expected_run_heads = n_usize / usize::try_from(run_len).expect("run_len");

    // Power-of-two run length (8) aligns with every Vortex segment/partition
    // boundary, yielding exact equality for `hashes_computed`.
    let ctx_single =
        setup_vortex_table(std::slice::from_ref(&batch), 1, Some(64 * 1024 * 1024)).await;
    let hashes_single = super::super::tests::assert_fused_parity(
        &ctx_single,
        sql,
        "layout=RowBytes(CompositeDict)",
    )
    .await
    .expect("hashes_computed metric");
    assert_eq!(
        hashes_single, expected_run_heads,
        "1-partition hashes_computed must equal exact run-head count"
    );

    let ctx = setup_vortex_table(std::slice::from_ref(&batch), 2, Some(64 * 1024 * 1024)).await;
    let hashes =
        super::super::tests::assert_fused_parity(&ctx, sql, "layout=RowBytes(CompositeDict)")
            .await
            .expect("hashes_computed metric");
    assert_eq!(
        hashes, expected_run_heads,
        "2-partition hashes_computed must equal exact run-head count"
    );

    // Tight-pool OOM during ingest.
    let oom_ctx = setup_vortex_table(&[batch], 2, Some(8 * 1024)).await;
    let pool = Arc::clone(&oom_ctx.runtime_env().memory_pool);
    let plan = fuse_vortex_plans(
        oom_ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let res = collect(plan, oom_ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "tight pool must fail with ResourcesExhausted: {res:?}"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "tight-pool OOM releases every reservation"
    );
}

/// Runs fixed-layout [`MergeTable`] merge under a 4 KiB pool and asserts
/// `ResourcesExhausted` with zero generic replay rows and zero leaked bytes.
///
/// # Panics
///
/// Panics if OOM is not triggered, an unexpected error occurs, or any
/// reservation leaks.
fn assert_tight_pool_fixed_layout_merge_oom(
    finished: FinishedWorkerParts<HashedGermanStr>,
    aggs: &[AggKind],
    spec: &ScatterSpec,
    store: &StrStore<'_>,
) {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let out_schema: SchemaRef = Arc::new(Schema::empty());
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs,
        scatter_spec: spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 3,
        arrow_rows: false,
        store,
        hasher: &hasher,
        output_schema: &out_schema,
        ingest_res: &ingest_res,
    };

    // 4 KiB merge pool admits initial entries then exhausts during fixed-layout merge growth.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let mut tracked = TrackedReservation::new("composite_merge_oom", &tight_pool);
    let mut table = MergeTable::<HashedGermanStr>::new(aggs);
    let mut saw_oom = false;
    for (flushed_vec, scattered_vec) in finished.flushed.into_iter().zip(finished.scattered) {
        match table.merge_chunks(flushed_vec, scattered_vec, &ctx, &mut tracked, 0, false) {
            Ok(()) => {}
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_oom = true;
                break;
            }
            Err(other) => panic!("expected ResourcesExhausted, got {other:?}"),
        }
    }
    assert!(
        saw_oom,
        "4 KiB merge pool must trigger ResourcesExhausted during fixed-layout merge"
    );
    assert_eq!(table.generic_replay_rows(), 0);
    drop(table);
    drop(tracked);
    assert_eq!(
        tight_pool.reserved(),
        0,
        "MergeTable OOM must release every reservation"
    );
}

/// Exercises tight-pool OOM specifically inside `MergeTable` fixed-layout
/// merge admission, asserting `ResourcesExhausted` and `pool.reserved() == 0`.
fn merge_table_fixed_layout_tight_pool_oom() {
    let ingest_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&ingest_pool, false);
    let host_strs: Vec<String> = (0..HOSTS).map(|h| format!("host-{h}")).collect();
    let path_strs: Vec<String> = (0..PATHS).map(|p| format!("path-{p}")).collect();
    let h_dict = register_dict(&reg, &host_strs);
    let p_dict = register_dict(&reg, &path_strs);
    let dicts = reg.snapshot();
    let aggs = build_count_sum_avg_aggs();
    let spec = ScatterSpec::build(&aggs);
    let plan = FixedIngestPlan::select(&aggs);
    let mut worker =
        WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&ingest_pool))
            .with_l2_max_entries(256);
    let layout = default_test_layout();
    let n = 4_096usize;
    let mut rows = CompositeRows {
        len: n,
        cols: vec![Vec::with_capacity(n), Vec::with_capacity(n)],
        pred_buf: Vec::new(),
        case_scratch: CasePredScratch::default(),
        reservation: None,
    };
    let mut fixed_keys = Vec::with_capacity(n);
    for i in 0..n {
        let g = i % GROUPS;
        fixed_keys.push((g % FIXED) as u128);
        rows.cols[0].push(h_dict.row(g % HOSTS));
        rows.cols[1].push(p_dict.row(g / HOSTS));
    }
    let cols = [ResolvedScatterCol::I64 {
        vals: (0..i64::try_from(n).expect("n fits i64")).collect(),
        valid: Vec::new(),
        has_nulls: false,
    }];
    let resolved = ResolvedSegment {
        cols: &cols,
        agg_to_col: &spec.agg_to_col,
    };
    let mut arena = StrArena::new();
    let mut work = SegmentWorkBufs::default();
    let _stats = worker.ingest_composite_segment(
        (&rows, layout, &fixed_keys),
        (&plan, &aggs),
        resolved,
        (&dicts, &mut arena),
        &mut work,
    );
    drop(work);
    let finished = worker.finish(0, &aggs).expect("finish");
    let store = StrStore::single(&dicts, arena.as_slice());
    assert_tight_pool_fixed_layout_merge_oom(finished, &aggs, &spec, &store);

    drop(rows);
    drop(dicts);
    drop(reg);
    assert_eq!(ingest_pool.reserved(), 0);
}

/// Verifies that a 5-deep right-nested `AND`/`OR` `CASE` predicate tree
/// pre-admits all 5 `rhs_stack` slots up front via `max_rhs_depth` so
/// unwinding never reallocates `rhs_stack` and releases every reservation.
fn right_nested_case_pred_pre_admits_rhs_stack_without_unwind_realloc() {
    use super::super::super::key_layout::{CaseIntPred, IntCmpOp};
    use super::{max_rhs_depth, pre_admit_vec_reserve};

    let leaf = |rhs: i64| CaseIntPred::ColCmpI64 {
        proj_col: 0,
        op: IntCmpOp::Gt,
        rhs,
    };
    let pred = CaseIntPred::And(
        Box::new(leaf(0)),
        Box::new(CaseIntPred::Or(
            Box::new(leaf(1)),
            Box::new(CaseIntPred::And(
                Box::new(leaf(2)),
                Box::new(CaseIntPred::Or(
                    Box::new(leaf(3)),
                    Box::new(CaseIntPred::And(Box::new(leaf(4)), Box::new(leaf(5)))),
                )),
            )),
        )),
    );
    let depth = max_rhs_depth(&pred);
    assert_eq!(depth, 5, "5-deep right-nested AND/OR needs 5 RHS buffers");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let mut res = TrackedReservation::new("case_rhs_depth_test", &pool);
    let mut scratch = CasePredScratch::default();
    pre_admit_vec_reserve(&mut scratch.rhs_stack, depth, &mut res, 0)
        .expect("pre-admit 5 RHS slots");
    let ptr_before = scratch.rhs_stack.as_ptr();
    let cap_before = scratch.rhs_stack.capacity();
    assert!(cap_before >= depth);
    // Simulate 5-deep right recursion popping and unwinding without realloc.
    let mut live = Vec::with_capacity(depth);
    for _ in 0..depth {
        live.push(scratch.rhs_stack.pop().unwrap_or_default());
    }
    for buf in live.into_iter().rev() {
        scratch.rhs_stack.push(buf);
    }
    assert_eq!(scratch.rhs_stack.len(), depth);
    assert_eq!(
        scratch.rhs_stack.as_ptr(),
        ptr_before,
        "unwind must not reallocate rhs_stack"
    );
    assert_eq!(scratch.rhs_stack.capacity(), cap_before);
    drop(scratch);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Composite multi-aggregate ingest probes each selected row once (adjacent
/// identical rows reuse the probe), allocates arena records only on L2
/// misses, counts only actual hash evaluations, and keeps exact
/// COUNT/SUM/AVG/HAVING/Top-K parity across dictionaries with differing code
/// assignments, at 100M streamed rows, under overflow, and end to end.
#[tokio::test]
async fn composite_multiagg_100m_rows_single_probe_exact_merge() {
    stream_single_probe_exact_merge();
    overflow_tail_and_fixed_layout_exact_merge();
    forced_hash_collision_preserves_distinct_groups();
    merge_table_fixed_layout_tight_pool_oom();
    right_nested_case_pred_pre_admits_rhs_stack_without_unwind_realloc();
    sql_composite_parity_and_tight_pool().await;
}
