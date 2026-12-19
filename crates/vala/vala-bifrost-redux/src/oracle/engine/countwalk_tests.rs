use arrow::array::AsArray as _;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource as _};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::{ExecutionPlan as _, collect};
use datafusion::prelude::SessionContext;
use std::sync::atomic::{AtomicUsize, Ordering};
use vortex_datafusion::VortexSource;

use super::{CountWalkSlotOp as Op, FrontDecision as Fd, *};
use crate::oracle::engine::t1::{MachineFacts, T1Plan, T1State, T1View};
use crate::oracle::engine::topk::CancelPoll;
use crate::oracle::fused as ofu;
use crate::oracle::fused::dictionary::countwalk::{
    DictGroupAggKind, DictHavingCountFloor, LengthMetric,
    tests::{make_prefix_regex_expr, write_utf8_vortex_fixture},
};
use crate::oracle::fused::grouped_exec::{FusedDictGroupExec, FusedDictGroupSpec};
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::storage::dictionary::derive::DerivedLengthMetric as Dlm;

struct NoopSink;
impl BlockSink for NoopSink {
    fn flush_block(&mut self, _p: u32, _r: &[u64], _c: usize) -> DataFusionResult<()> {
        Ok(())
    }
}

fn open_t1<'a>(t1s: &'a mut [u64], desc: &'a RecordDesc) -> T1<'a> {
    let p = T1Plan {
        machine: MachineFacts::reference(),
        groups: 64,
        pinned_partition_bits: Some(3),
        ..T1Plan::default()
    };
    T1::try_open(t1s, desc, p).expect("t1")
}

fn rd(k: &[SlotKind], ic: bool) -> RecordDesc {
    RecordDesc::try_new(2, 2, k, Some(0), ic).unwrap()
}
fn rep_w(p: u32, c: u32) -> u64 {
    CodeRepresentative::new(p, c).word()
}
fn str_tbl(id: u64, owned: &[Vec<u8>], m: Dlm) -> DerivedFingerprintTable {
    let refs: Vec<_> = owned.iter().map(Vec::as_slice).collect();
    id_tbl(id, 0, &refs, m)
}

fn cw_plan(desc: RecordDesc, ops: &[Op], req: bool, m: Dlm, width: usize) -> CountWalkPlan {
    CountWalkPlan {
        desc,
        slot_ops: Arc::from(ops),
        append_part_key: false,
        requires_length: req,
        expected_length_metric: m,
        width,
        decline_weights: REFERENCE_DECLINE_WEIGHTS,
        strategy: CountWalkStrategy::PartWide,
        cancel: CancellationToken::new(),
    }
}

fn db(dict_id: u64, part_id: u32, ncodes: u32) -> DictBindingId {
    DictBindingId {
        dict_id,
        part_id,
        ncodes,
    }
}

#[test]
fn derived_table_is_bound_to_part_and_expression() {
    let keys = FingerprintKeys::from_words(11, 22);
    let mut scope = DerivedBindingScope::default();
    let (b0, b1) = (db(10, 0, 3), db(10, 1, 3));
    let eb = ExprBindingKey::prefix_delim(b"/", 1, Dlm::ByteLength);
    let ec = ExprBindingKey::prefix_delim(b"/", 1, Dlm::CharLength);
    let d0: [&[u8]; 3] = [b"alpha", b"alpha", b"\xff"];
    let gb = |sc: &mut DerivedBindingScope, b, e, f| {
        sc.get_or_build(
            b,
            e,
            keys,
            |c| {
                if f && c == 2 {
                    DerivedEval::Fault("e")
                } else {
                    DerivedEval::Value(d0[c as usize])
                }
            },
            None,
        )
    };
    let t0 = gb(&mut scope, b0, eb.clone(), false).expect("t0");
    let _ = gb(&mut scope, b0, eb.clone(), true).unwrap();
    assert_eq!(
        (scope.build_count, t0.fingerprints()[0]),
        (1, t0.fingerprints()[1])
    );
    let t1 = gb(&mut scope, b1, eb, false).expect("t1");
    assert!(scope.build_count == 2 && !Arc::ptr_eq(&t0, &t1));
    let err = gb(&mut scope, b0, ec, true).expect("fault");
    assert!(err.fps[2] == [0, 0] && test_bit(&err.fault_words, 2) && !err.is_null(2));
    let mut m = (*t0).clone();
    m.fps[0] = [0, 0];
    assert!(!m.is_null(0) && !test_bit(&m.fault_words, 0) && scope.tables.len() == 3);
    scope.clear();
    assert_eq!(scope.tables.len(), 0);
}

fn id_tbl(dict_id: u64, part_id: u32, vals: &[&[u8]], m: Dlm) -> DerivedFingerprintTable {
    let b = db(dict_id, part_id, u32::try_from(vals.len()).expect("n"));
    let (k, expr) = (
        FingerprintKeys::from_words(31, 41),
        ExprBindingKey::identity(m),
    );
    let ev = |c: u32| DerivedEval::Value(vals[c as usize]);
    DerivedFingerprintTable::build_reserved(b, expr, k, ev, None, None).unwrap()
}

fn w<'a>(p: u32, c: &'a [u32], t: &'a DerivedFingerprintTable) -> DerivedWindow<'a> {
    DerivedWindow::from_table(p, c, t)
}

fn collect_t1_rows(storage: &[u64], desc: &RecordDesc, st: &T1State) -> Vec<Vec<u64>> {
    let view = T1View::from_state(storage, desc, st).expect("v");
    let (mut rows, cancel) = (Vec::new(), CancellationToken::new());
    let mut poll = CancelPoll::new(&cancel);
    for p in 0..u32::try_from(st.geo.parts).expect("p") {
        let mut f = |s: &[u64]| {
            rows.extend(s.chunks_exact(desc.words()).map(<[u64]>::to_vec));
            Ok(std::ops::ControlFlow::Continue(()))
        };
        view.visit_partition(p, &mut poll, &mut f).expect("v");
    }
    rows
}

fn with_cw(
    plan: CountWalkPlan,
    f: impl FnOnce(CountWalk<'_>, &mut T1<'_>, &mut NoopSink) -> CountWalkStats,
) -> Vec<Vec<u64>> {
    let (desc, mut t1s, mut sink) = (plan.desc.clone(), vec![0_u64; 64 * 1024], NoopSink);
    let mut t1 = open_t1(&mut t1s, &desc);
    let mut buf = vec![0_u64; countwalk_storage_words(desc.words()).expect("w")];
    let cw = CountWalk::try_open(&mut buf, plan).expect("cw");
    let _ = f(cw, &mut t1, &mut sink);
    let st = t1.suspend();
    collect_t1_rows(&t1s, &desc, &st)
}

#[test]
fn code_order_collapses_equal_live_images() {
    use SlotKind::{Count, MaxCode, MinCode, SumU64};
    let é = "é".as_bytes();
    let tbl = id_tbl(99, 2, &[b"a", é, é, b"skip", é, b"bb"], Dlm::CharLength);
    assert_eq!(tbl.lengths[1], 1);
    let desc = rd(&[Count, SumU64, SumU64, MinCode, MaxCode], true);
    let ops = [
        Op::RowCount,
        Op::SumLength,
        Op::SumVerdict,
        Op::MinCode,
        Op::MaxCode,
    ];
    let plan = cw_plan(desc, &ops, true, Dlm::CharLength, 1);
    let rows = with_cw(plan, |mut cw, t1, s| {
        let (mut win, verdicts) = (w(2, &[5, 2, 1, 2, 4, 3], &tbl), [1_u32, 3, 5, 0, 2, 1]);
        win.verdict = PerCodeVerdict::PerCode(&verdicts);
        assert_eq!(cw.consume(win, t1, s).unwrap(), Fd::Consumed);
        let s0 = cw.stats();
        assert_eq!((s0.runs_recorded, s0.touched_entries), (0, 0));
        let st = cw.finish_stats(t1, s).expect("f");
        assert_eq!(st.runs_recorded, 2);
        st
    });
    let row_k = |r: Vec<u64>| ([r[0], r[1]], (r[2], r[3], r[4], r[5], r[6]));
    let map: std::collections::BTreeMap<_, _> = rows.into_iter().map(row_k).collect();
    let exp = (4, 4, 15, rep_w(2, 1), rep_w(2, 4));
    assert_eq!(map[&tbl.fingerprints()[1]], exp);
}

fn assert_8192_and_part_settlement(desc: &RecordDesc) {
    let t0 = id_tbl(11, 0, &[b"aa", b"bb", b"cc"], Dlm::None);
    let t1_df = id_tbl(12, 1, &[b"dd"], Dlm::None);
    let p0 = cw_plan(desc.clone(), &[Op::RowCount], false, Dlm::None, 1);
    with_cw(p0, |mut cw, t1, s| {
        cw.consume(w(0, &[0, 1], &t0), t1, s).expect("w1");
        cw.consume(w(0, &[1, 2], &t0), t1, s).expect("w2");
        assert_eq!((cw.stats().live_records, cw.stats().flushes), (0, 0));
        cw.consume(w(1, &[0], &t1_df), t1, s).expect("p1");
        let st = cw.stats();
        assert_eq!((st.flushed_records, st.live_records), (3, 0));
        cw.finish_stats(t1, s).expect("finish")
    });
    let d2 = rd(&[SlotKind::Count, SlotKind::SumU64], false);
    let owned: Vec<_> = (0_u32..10_000)
        .map(|i| format!("k{i:05}").into_bytes())
        .collect();
    let tbl = str_tbl(17, &owned, Dlm::ByteLength);
    let p2 = cw_plan(d2, &[Op::RowCount, Op::SumLength], true, Dlm::ByteLength, 2)
        .with_strategy(CountWalkStrategy::TouchedSample);
    let rows = with_cw(p2, |mut cw, t1, s| {
        let pre: Vec<u32> = (0..8_192_u32).collect();
        cw.consume(w(0, &pre, &tbl), t1, s).expect("8192");
        let s1 = cw.stats();
        assert_eq!(
            (s1.live_records, s1.flushes, s1.touched_entries),
            (8_192, 0, 0)
        );
        let mid: Vec<u32> = (8_192..10_000_u32).flat_map(|c| [c, c, c]).collect();
        cw.consume(w(0, &mid, &tbl), t1, s).expect("mid");
        let s2 = cw.stats();
        assert_eq!(
            (s2.live_records, s2.flushes, s2.touched_entries),
            (1_808, 1, 0)
        );
        let st = cw.finish_stats(t1, s).expect("finish");
        assert_eq!(
            (st.flushes, st.flushed_records, st.live_records),
            (2, 10_000, 0)
        );
        st
    });
    let (rs, ls) = rows.iter().fold((0, 0), |a, r| (a.0 + r[2], a.1 + r[3]));
    let n = (8_192 + 3 * 1_808) as u64;
    assert_eq!((rows.len(), rs, ls), (10_000, n, 6 * n));
}

#[test]
fn percode_capacity_and_serial_decline_boundaries() {
    let desc = rd(&[SlotKind::Count], false);
    let need = countwalk_storage_words(desc.words()).expect("words");
    assert_eq!(
        need,
        RECORDS_BASE_WORDS + PERCODE_RECORDS * (desc.words() + 1) + 3
    );
    let plan = cw_plan(desc.clone(), &[Op::RowCount], false, Dlm::None, 1);
    assert!(CountWalk::try_open(&mut vec![0_u64; need - 1], plan.clone()).is_err());
    for (wn, r, e, k, dw, exp) in [
        (1, 200, 4_096, 200, REFERENCE_DECLINE_WEIGHTS, false),
        (1, 3_000, 4_096, 1_300, REFERENCE_DECLINE_WEIGHTS, true),
        (2, 4_096, 4_096, 4_096, REFERENCE_DECLINE_WEIGHTS, false),
        (1, 4_096, 4_096, 4_096, 0, false),
    ] {
        assert_eq!(serial_declines(wn, r, e, k, dw), exp);
    }
    assert_8192_and_part_settlement(&desc);
    let owned: Vec<Vec<u8>> = (0_u32..4_096).map(|i| i.to_le_bytes().to_vec()).collect();
    let tbl = str_tbl(7, &owned, Dlm::None);
    let touched = plan.with_strategy(CountWalkStrategy::TouchedSample);
    with_cw(touched.clone(), |mut cw, t1, s| {
        let (h1, h2): (Vec<u32>, Vec<u32>) = ((0..2_048).collect(), (2_048..4_096).collect());
        assert_eq!(cw.consume(w(0, &h1, &tbl), t1, s).unwrap(), Fd::Consumed);
        assert!(!cw.stats().declined && cw.stats().sample == [2_048, 2_048, 2_048]);
        assert_eq!(cw.consume(w(0, &h2, &tbl), t1, s).unwrap(), Fd::Consumed);
        let s2 = cw.stats();
        assert!(s2.declined && s2.flushed_records == 4_096 && s2.touched_entries == 0);
        assert_eq!(cw.consume(w(0, &[0], &tbl), t1, s).unwrap(), Fd::Declined);
        cw.finish_stats(t1, s).expect("finish")
    });
    let dup_rows: Vec<u32> = (0_u32..2_048).chain(0_u32..2_048).collect();
    with_cw(touched, |mut cw, t1, s| {
        let d = cw.consume(w(0, &dup_rows, &tbl), t1, s).unwrap();
        let st = cw.stats();
        assert!(d == Fd::Consumed && st.declined && st.flushed_records == 2_048);
        assert_eq!(st.sample, [0, 0, 0]);
        cw.finish_stats(t1, s).expect("finish")
    });
    let par = cw_plan(desc, &[Op::RowCount], false, Dlm::None, 2)
        .with_strategy(CountWalkStrategy::TouchedSample);
    with_cw(par, |mut cw, t1, s| {
        assert_eq!(
            cw.consume(w(0, &dup_rows, &tbl), t1, s).unwrap(),
            Fd::Consumed
        );
        assert!(!cw.stats().declined && cw.stats().sample == [0, 0, 0]);
        assert_eq!(cw.consume(w(0, &[0], &tbl), t1, s).unwrap(), Fd::Consumed);
        cw.finish_stats(t1, s).expect("finish")
    });
}

#[test]
fn countwalk_interleaved_codes_and_bit31_aux_governance() {
    use SlotKind::{Count, MaxCode, MinCode};
    let desc = rd(&[Count, MinCode, MaxCode], true);
    let owned: Vec<Vec<u8>> = (0_u32..8_192)
        .map(|i| match i {
            0 | 2 => b"alt_a".to_vec(),
            1 => b"alt_b".to_vec(),
            3 => b"alt_c".to_vec(),
            _ => format!("g{:04}", i / 4).into_bytes(),
        })
        .collect();
    let tbl = str_tbl(21, &owned, Dlm::None);
    let evens: Vec<u32> = (0..4_096).map(|i| i * 2).collect();
    let odds: Vec<u32> = (0..4_096).map(|i| i * 2 + 1).collect();
    let ops = [Op::RowCount, Op::MinCode, Op::MaxCode];
    let plan = cw_plan(desc, &ops, false, Dlm::None, 1);
    let rows = with_cw(plan, |mut cw, t1, s| {
        cw.consume(w(0, &evens, &tbl), t1, s).unwrap();
        cw.consume(w(0, &odds, &tbl), t1, s).unwrap();
        let st = cw.finish_stats(t1, s).unwrap();
        assert_eq!((st.runs_recorded, st.flushed_records), (2_051, 2_050));
        st
    });
    assert_eq!(rows.len(), 2_050);
    let a = rows
        .iter()
        .find(|r| [r[0], r[1]] == tbl.fingerprints()[0])
        .expect("alt_a");
    assert_eq!((a[2], a[3], a[4]), (2, rep_w(0, 0), rep_w(0, 2)));
    let big = (1_u32 << 31) | 5;
    let (res, [_, _, reserved]) = run_aux_window(
        (&[b"x", b"y"], &[&[0, 1]]),
        (&[big, 3], &[2, 1]),
        true,
        4096,
    );
    let aux_rows = res.unwrap();
    assert!(reserved == 0 && aux_rows.iter().any(|r| r[3] == u64::from(big) && r[4] == 2));
}

fn run_aux_window(
    (vals, windows): (&[&[u8]], &[&[u32]]),
    (lens, verdicts): (&[u32], &[u32]),
    per_row: bool,
    limit: usize,
) -> (DataFusionResult<Vec<Vec<u64>>>, [usize; 3]) {
    let desc = rd(
        &[SlotKind::Count, SlotKind::SumU64, SlotKind::SumU64],
        false,
    );
    let ops = [Op::RowCount, Op::SumLength, Op::SumVerdict];
    let tbl = id_tbl(22, 0, vals, Dlm::ByteLength);
    let plan = cw_plan(desc.clone(), &ops, true, Dlm::ByteLength, 2)
        .with_strategy(CountWalkStrategy::TouchedSample);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let (mut t1s, mut sink) = (vec![0_u64; 64 * 1024], NoopSink);
    let mut t1 = open_t1(&mut t1s, &desc);
    let mut buf = vec![0_u64; countwalk_storage_words(desc.words()).unwrap()];
    let mut cw = CountWalk::try_open(&mut buf, plan)
        .unwrap()
        .with_aux_reservation(TrackedReservation::new("aux", &pool));
    let (mut res, mut min_live, mut min_cap) =
        (Ok(FrontDecision::Consumed), usize::MAX, usize::MAX);
    for &codes in windows {
        let mut win = w(0, codes, &tbl);
        win.derived_lengths = (!per_row).then_some(lens);
        win.length_lane =
            [LengthLane::PerCode(lens), LengthLane::PerRow(lens)][usize::from(per_row)];
        win.verdict = PerCodeVerdict::PerCode(verdicts);
        res = cw.consume(win, &mut t1, &mut sink);
        if res.is_err() {
            break;
        }
        min_live = min_live.min(pool.reserved());
        min_cap = min_cap.min(cw.aux.extra_meta.capacity());
    }
    let cap = if res.is_ok() {
        min_cap
    } else {
        cw.aux.extra_meta.capacity()
    };
    let rows = res.and_then(|_| cw.finish(&mut t1, &mut sink));
    let st = t1.suspend();
    (
        rows.map(|()| collect_t1_rows(&t1s, &desc, &st)),
        [cap, min_live, pool.reserved()],
    )
}

#[test]
fn extra_meta_overflow_admits_before_growth_and_releases_zero() {
    let vals = &[b"a".as_slice(), b"b", b"c", b"d"];
    let (lens, verdicts, codes) = ([(1_u32 << 31) | 1; 4], [2_u32; 4], [0_u32, 1, 2, 3]);
    let init = crate::resources::hashmap_bytes::hashmap_next_backing_bytes::<u32, (u64, u64)>(0);
    let grow = crate::resources::hashmap_bytes::hashmap_next_backing_bytes::<u32, (u64, u64)>(3);
    let ov = init + grow;
    for (lim, sl, ec) in [(init - 1, &codes[..1], 0_usize), (ov - 1, &codes[..], 3)] {
        let (r, [cap, _, res]) = run_aux_window((vals, &[sl]), (&lens, &verdicts), false, lim);
        assert!(matches!(r, Err(DataFusionError::ResourcesExhausted(_))) && (cap, res) == (ec, 0));
    }
    for (lim, ws, me) in [
        (init, [&codes[..1]].as_slice(), init),
        (ov, [&codes[..], &codes[..1]].as_slice(), grow),
    ] {
        let (r, [_, live, res]) = run_aux_window((vals, ws), (&lens, &verdicts), false, lim);
        assert!(r.is_ok() && live >= me && res == 0);
    }
    // 28 codes `[0..14, 18..32]` hash via `IdentityCodeHasher` into one wrapped
    // contiguous 28-bucket cluster `18..31, 0..13` (empty slots `14..17`).
    // Ascending removal starts at `code 0` (center of the cluster: 14 occupied
    // before, 13 after -> `>= Group::WIDTH`), deterministically leaving
    // `Tag::DELETED` tombstones and dropping reported `capacity()` below `phys32`.
    let big_vals: Vec<Vec<u8>> = (0_u32..32)
        .map(|i| format!("k{i:02}").into_bytes())
        .collect();
    let big_refs: Vec<&[u8]> = big_vals.iter().map(Vec::as_slice).collect();
    let (blens, bverds) = (vec![(1_u32 << 31) | 1; 32], vec![2_u32; 32]);
    let bcodes: Vec<u32> = (0_u32..14).chain(18_u32..32).collect();
    let phys32 = crate::resources::hashmap_bytes::hashmap_phys_bytes::<u32, (u64, u64)>(32);
    let (r, [cap, live, res]) = run_aux_window(
        (&big_refs, &[&bcodes[..], &bcodes[..1]]),
        (&blens, &bverds),
        false,
        4096,
    );
    let reported = crate::resources::hashmap_bytes::hashmap_backing_bytes::<u32, (u64, u64)>(cap);
    assert!(
        r.is_ok() && reported < phys32 && live >= phys32 && res == 0,
        "r={r:?} cap={cap} reported={reported} phys32={phys32} live={live} res={res}"
    );
}

#[derive(Debug)]
struct CountingFaultExpr(&'static str, Arc<AtomicUsize>);
impl PartialEq for CountingFaultExpr {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}
impl Eq for CountingFaultExpr {}
impl std::hash::Hash for CountingFaultExpr {
    fn hash<H: std::hash::Hasher>(&self, s: &mut H) {
        self.0.hash(s);
    }
}
impl std::fmt::Display for CountingFaultExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fault({})", self.0)
    }
}
impl PhysicalExpr for CountingFaultExpr {
    fn data_type(&self, _: &Schema) -> DataFusionResult<DataType> {
        Ok(DataType::Utf8)
    }
    fn nullable(&self, _: &Schema) -> DataFusionResult<bool> {
        Ok(true)
    }
    fn evaluate(
        &self,
        b: &RecordBatch,
    ) -> DataFusionResult<datafusion::logical_expr::ColumnarValue> {
        let col = arrow::compute::cast(b.column(0), &DataType::Utf8)?;
        for s in col.as_string::<i32>().iter().flatten() {
            if s.contains(self.0) {
                self.1.fetch_add(1, Ordering::Relaxed);
                return Err(DataFusionError::Execution(
                    "injected fault: fault.test".into(),
                ));
            }
        }
        Ok(datafusion::logical_expr::ColumnarValue::Array(col))
    }
    fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
        Vec::new()
    }
    fn with_new_children(
        self: Arc<Self>,
        _: Vec<Arc<dyn PhysicalExpr>>,
    ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
        Ok(self)
    }
    fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fault({})", self.0)
    }
}

type VxSrc = (
    Arc<dyn object_store::ObjectStore>,
    Vec<FileGroup>,
    SchemaRef,
    vortex::session::VortexSession,
);

async fn run_cw_spec(
    (store, fgs, s, vx): &VxSrc,
    key_expr: Option<Arc<dyn PhysicalExpr>>,
    aggs: Vec<DictGroupAggKind>,
    os: SchemaRef,
    pred: Option<Arc<dyn PhysicalExpr>>,
    hav: Option<DictHavingCountFloor>,
) -> DataFusionResult<(Vec<RecordBatch>, [usize; 3])> {
    let base = VortexSource::new(Arc::clone(s).into(), vx.clone());
    let has_filter = pred.is_some();
    let vs = if let Some(p) = pred {
        let u = base
            .try_pushdown_filters(vec![p], &datafusion::config::ConfigOptions::default())?
            .updated_node;
        Arc::new(
            u.expect("u")
                .downcast_ref::<VortexSource>()
                .expect("vx")
                .clone(),
        )
    } else {
        Arc::new(base)
    };
    let url = datafusion::execution::object_store::ObjectStoreUrl::parse("memory://cw_e2e/")
        .expect("url");
    let spec = FusedDictGroupSpec {
        file_scan_config: FileScanConfigBuilder::new(url.clone(), Arc::clone(&vs) as _)
            .with_file_groups(fgs.clone())
            .build(),
        vortex_source: vs,
        source_scan_col: 0,
        source_field: Arc::new(s.field(0).clone()),
        key_expr,
        key_output_type: os.field(0).data_type().clone(),
        aggs,
        output_mode: AggregateOutputMode::Single,
        output_schema: os,
        has_filter,
    };
    let exec = Arc::new(FusedDictGroupExec::from_spec(spec).with_having_count_floor(hav));
    let ctx = SessionContext::new();
    ctx.runtime_env()
        .register_object_store(url.as_ref(), Arc::clone(store));
    let bs = collect(Arc::clone(&exec) as _, ctx.task_ctx()).await?;
    let ms = exec.metrics().expect("metrics");
    let m = |n| {
        ms.iter()
            .filter(|x| x.value().name() == n)
            .map(|x| x.value().as_usize())
            .sum()
    };
    let (cr, fb, dm) = (
        m(ofu::CODE_DOMAIN_ROWS_METRIC),
        m(ofu::FULL_STRING_FALLBACK_ROWS_METRIC),
        m(ofu::DEFERRED_MATERIALIZATIONS_METRIC),
    );
    Ok((bs, [cr, fb, dm]))
}

async fn run_fault_case(
    src: &VxSrc,
    pred: Option<Arc<dyn PhysicalExpr>>,
) -> (DataFusionResult<Vec<RecordBatch>>, usize) {
    let calls = Arc::new(AtomicUsize::new(0));
    let ke = Arc::new(CountingFaultExpr("fault.test", Arc::clone(&calls)));
    let os = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let hav = Some(DictHavingCountFloor {
        count_agg_idx: 0,
        min_count: 1,
    });
    let aggs = vec![DictGroupAggKind::CountStar];
    let res = run_cw_spec(src, Some(ke), aggs, os, pred, hav).await;
    (res.map(|r| r.0), calls.load(Ordering::Relaxed))
}

#[tokio::test]
async fn faulted_selected_codes_preserve_sql_errors() {
    let (b, ek) = (db(3, 0, 3), ExprBindingKey::identity(Dlm::CharLength));
    let fk = FingerprintKeys::from_words(71, 81);
    let ev = |c| match c {
        2 => DerivedEval::Fault("invalid UTF-8"),
        _ => DerivedEval::Value(b"ok"),
    };
    let mut tbl = DerivedFingerprintTable::build_reserved(b, ek, fk, ev, None, None).unwrap();
    let d = rd(&[SlotKind::Count], false);
    let plan = cw_plan(d, &[Op::RowCount], true, Dlm::CharLength, 1);
    with_cw(plan, |mut cw, t1, s| {
        let codes = [0_u32, 1, 2];
        let mut w_ok = w(0, &codes, &tbl);
        w_ok.verdict = PerCodeVerdict::PerCode(&[1_u32, 1, 0]);
        assert_eq!(cw.consume(w_ok, t1, s).unwrap(), Fd::Consumed);
        let mut w_bad = w(0, &codes, &tbl);
        w_bad.sel = Some(&[2_u32]);
        assert_eq!(cw.consume(w_bad, t1, s).unwrap(), Fd::Declined);
        tbl.fps[0] = [0, 0];
        assert_eq!(
            cw.consume(w(0, &[0_u32], &tbl), t1, s).unwrap(),
            Fd::Declined
        );
        cw.finish_stats(t1, s).expect("f")
    });
    let r = [
        "https://g.test/1",
        "https://g.test/2",
        "https://fault.test/b",
    ]
    .repeat(700);
    let (store, fgs, s, vx, _) = write_utf8_vortex_fixture(&[&r]).await;
    let src: VxSrc = (store, fgs, s, vx);
    let lit = Arc::new(datafusion::physical_expr::expressions::Literal::new(
        datafusion::scalar::ScalarValue::Utf8View(Some("https://fault.test/b".into())),
    ));
    let col = Arc::new(datafusion::physical_expr::expressions::Column::new(
        "url", 0,
    ));
    let pred = Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
        col,
        datafusion::logical_expr::Operator::NotEq,
        lit,
    ));
    let (ok_res, ok_calls) = run_fault_case(&src, Some(pred)).await;
    assert!(ok_res.is_ok() && ok_calls <= 2, "ok_calls={ok_calls}");
    let (err_res, err_calls) = run_fault_case(&src, None).await;
    let err = err_res.expect_err("selected fault must raise on row path");
    assert!(err.to_string().contains("injected fault: fault.test") && err_calls > ok_calls);
}

#[test]
fn parted_having_defers_min_until_floor() {
    let keys = FingerprintKeys::from_words(91, 92);
    let mut ents = [
        (b"low".as_slice(), 0, 2, 1),
        (b"low", 1, 2, 2),
        (b"surv", 0, 3, 5),
        (b"surv", 1, 3, 1),
        (b"s", 2, 5, 0),
    ]
    .map(|(k, part_id, count, c)| PartHavingEntry {
        key_image: keys.fingerprint(k),
        part_id,
        count,
        min_rep: CodeRepresentative::new(part_id, c),
        rider_sum: 0,
    });
    let rep = |r: CodeRepresentative| match (r.part(), r.code()) {
        (0, 5) => "zebra",
        (1, 1) => "aardvark",
        (2, 0) => "solo_winner",
        _ => "dropped",
    };
    let (mut cmps, mut rnds, cancel) = (0_usize, 0_usize, CancellationToken::new());
    let mut floor = PartHavingFloor {
        k: Some(4),
        strict_gt: true,
    };
    let ws = reduce_parted_having(
        &mut ents,
        floor,
        &cancel,
        |a, b| {
            cmps += 1;
            Ok(rep(a).cmp(rep(b)))
        },
        |r| {
            rnds += 1;
            Ok(rep(r).to_owned())
        },
    )
    .expect("red");
    assert_eq!((cmps, rnds, ws.len()), (1, 2, 2));
    let mut out: Vec<_> = ws
        .into_iter()
        .map(|w| (w.rendered, w.total_count))
        .collect();
    out.sort();
    assert_eq!(out, [("aardvark".into(), 6), ("solo_winner".into(), 5)]);
    let z = |_: CodeRepresentative| Ok(String::new());
    let bad = |_: CodeRepresentative, _: CodeRepresentative| {
        Err(DataFusionError::Internal("rep decode error".into()))
    };
    let e = reduce_parted_having(&mut ents, floor, &cancel, bad, z);
    assert!(e.unwrap_err().to_string().contains("rep decode error"));
    floor.k = None;
    let eq = |_: CodeRepresentative, _: CodeRepresentative| Ok(std::cmp::Ordering::Equal);
    assert_eq!(
        reduce_parted_having(&mut ents, floor, &cancel, eq, z)
            .unwrap()
            .len(),
        0
    );
}

fn collect_typed_results(
    s: &SchemaRef,
    bs: &[RecordBatch],
) -> (Vec<(DataType, bool)>, Vec<String>) {
    let tys = s
        .fields()
        .iter()
        .map(|f| (f.data_type().clone(), f.is_nullable()))
        .collect();
    let txt = arrow::util::pretty::pretty_format_batches(bs)
        .unwrap()
        .to_string();
    let mut rows: Vec<_> = txt
        .lines()
        .filter(|l| l.starts_with('|'))
        .map(String::from)
        .collect();
    rows.sort();
    (tys, rows)
}

#[tokio::test]
async fn q27_q28_match_typed_sql_without_probe_decode() {
    let a = "https://a.t/é";
    let p0 = [a, a, "https://b.t/東京", "https://c.t/x"].repeat(600);
    let p1 = ["https://a.t/aa", "https://b.t/東京", "https://d.t/y"].repeat(600);
    let (store, fgs, schema, vx, sql_batches) = write_utf8_vortex_fixture(&[&p0, &p1]).await;
    let sql_ctx = SessionContext::new();
    let all = arrow::compute::concat_batches(&sql_batches[0].schema(), &sql_batches).unwrap();
    sql_ctx.register_batch("hits", all).unwrap();
    let q28 = "SELECT regexp_replace(url, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, COUNT(*) AS c, CAST(SUM(character_length(url)) AS BIGINT) AS cl, MIN(url) AS mn FROM hits GROUP BY 1 HAVING COUNT(*) >= 1000";
    let q27 = "SELECT url, COUNT(*) AS c, SUM(octet_length(url)) AS bl FROM hits GROUP BY 1";
    let hav = Some(DictHavingCountFloor {
        count_agg_idx: 0,
        min_count: 1_000,
    });
    let src: VxSrc = (store, fgs, schema, vx);
    for (ke, m, sql, edef, w_hav, with_min) in [
        (None, LengthMetric::ByteLength, q27, 5, None, false),
        (
            Some(make_prefix_regex_expr()),
            LengthMetric::CharLength,
            q28,
            2,
            hav,
            true,
        ),
    ] {
        let want = sql_ctx.sql(sql).await.unwrap().collect().await.unwrap();
        let ws = want[0].schema();
        let sl = DictGroupAggKind::SumLengthSameCol {
            metric: m,
            output_type: DataType::Int64,
        };
        let mut aggs = vec![DictGroupAggKind::CountStar, sl];
        if with_min {
            let dt = ws.field(3).data_type().clone();
            aggs.push(DictGroupAggKind::MinSameCol { data_type: dt });
        }
        let _g = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let (got, [cr, fb, dm]) = run_cw_spec(&src, ke, aggs, Arc::clone(&ws), None, w_hav)
            .await
            .unwrap();
        assert!(cr > 0 && fb == 0 && dm == edef);
        assert_eq!(
            collect_typed_results(&got[0].schema(), &got),
            collect_typed_results(&ws, &want)
        );
    }
}

#[test]
fn cancel_oom_and_part_reset_leave_zero_retention() {
    let desc = rd(&[SlotKind::Count], false);
    let need = countwalk_storage_words(desc.words()).expect("words");
    let mut plan = cw_plan(desc.clone(), &[Op::RowCount], false, Dlm::None, 1);
    assert!(CountWalk::try_open(&mut [0_u64; 10], plan.clone()).is_err());
    plan.cancel.cancel();
    let mut buf = vec![0_u64; need];
    assert!(CountWalk::try_open(&mut buf, plan.clone()).is_err());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let mut scope = DerivedBindingScope::with_reservation(TrackedReservation::new("cw", &pool));
    let (bid, ek) = (db(1, 0, 1024), ExprBindingKey::identity(Dlm::None));
    let ks = FingerprintKeys::from_words(1, 2);
    let r = scope.get_or_build(bid, ek, ks, |_| DerivedEval::Value(b"a"), None);
    assert!(r.is_err());
    drop(scope);
    assert_eq!(pool.reserved(), 0);
    let cancel = CancellationToken::new();
    plan.cancel = cancel.clone();
    let t0 = id_tbl(1, 0, &[b"x", b"y"], Dlm::None);
    let t1d = id_tbl(2, 1, &[b"x", b"z"], Dlm::None);
    let (mut t1s, mut sink) = (vec![0_u64; 64 * 1024], NoopSink);
    let mut t1 = open_t1(&mut t1s, &desc);
    let mut cw = CountWalk::try_open(&mut buf, plan).expect("open");
    cw.consume(w(0, &[0, 1], &t0), &mut t1, &mut sink)
        .expect("p0");
    cw.consume(w(1, &[0], &t1d), &mut t1, &mut sink)
        .expect("p1");
    let st = cw.stats();
    assert_eq!((st.flushed_records, st.live_records), (2, 0));
    cancel.cancel();
    assert!(cw.consume(w(1, &[1], &t1d), &mut t1, &mut sink).is_err());
    let mut sort_entries: Vec<[u64; 3]> = (0..1_500_u64).rev().map(|c| [0, 0, c]).collect();
    assert!(sort_touched_by_code(&mut sort_entries, &cancel).is_err());
    drop(cw);
    buf[..RECORDS_BASE_WORDS].fill(0);
    assert!(buf[..RECORDS_BASE_WORDS].iter().all(|&w| w == 0));
}

#[test]
fn reduce_parted_having_into_polls_cancel_across_long_run() {
    let cancel = CancellationToken::new();
    let mut entries: Vec<PartHavingEntry> = (0..(super::super::topk::CANCEL_POLL_INTERVAL + 128))
        .map(|i| PartHavingEntry {
            key_image: [42, 99],
            part_id: u32::try_from(i).unwrap_or(0),
            count: 1,
            min_rep: CodeRepresentative::new(0, u32::try_from(i).unwrap_or(0)),
            rider_sum: 0,
        })
        .collect();
    let flag = super::super::topk::CancelFlag::new(cancel.clone());
    let mut checks = 0_usize;
    let err = reduce_parted_having_into(
        &mut entries,
        PartHavingFloor {
            k: Some(1),
            strict_gt: false,
        },
        &flag,
        |a, b| {
            checks += 1;
            if checks == 1 {
                cancel.cancel();
            }
            Ok(a.word().cmp(&b.word()))
        },
        Ok,
        |_| Ok(()),
    )
    .expect_err("cancelled mid-run must abort");
    assert!(err.to_string().contains("cancelled"));
    assert!(checks < 2_048);
}
