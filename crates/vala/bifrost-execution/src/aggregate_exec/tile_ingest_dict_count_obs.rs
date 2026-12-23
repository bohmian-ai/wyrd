//! Test-only dispatch counters and scoped thread-local traversal observation
//! for the specialized mixed-key `COUNT(*)` producer.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use super::DictCountLayout;

/// Monotonic process-wide test-only counters (for multi-threaded async SQL tests):
/// `[0..4]` = layout tiles, `[4]` = admitted rows, `[5]` = closed runs,
/// `[6]` = direct hot-pair tiles, `[7]` = bound 2-column pair tiles.
static DISPATCH_CTRS: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

thread_local! {
    /// Monotonic thread-local mirror of `DISPATCH_CTRS` so synchronous unit tests
    /// remain completely isolated under concurrent `--test-threads > 1`.
    static LOCAL_DISPATCH_CTRS: Cell<[usize; 8]> = const { Cell::new([0; 8]) };
}

/// Snapshot of positive production-dispatch counters for the specialized
/// mixed-key `COUNT(*)` producer in tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MixedCountDispatchCounters {
    /// Admitted tiles dispatched to `NarrowPacked` (`KW = 3, RW = 5`).
    pub(crate) narrow_packed_tiles: usize,
    /// Admitted tiles dispatched to `NarrowSeparate` (`KW = 4, RW = 6`).
    pub(crate) narrow_separate_tiles: usize,
    /// Admitted tiles dispatched to `WidePacked` (`KW = 4, RW = 6`).
    pub(crate) wide_packed_tiles: usize,
    /// Admitted tiles dispatched to `WideSeparate` (`KW = 5, RW = 7`).
    pub(crate) wide_separate_tiles: usize,
    /// Total prepared rows processed by the specialized producer.
    pub(crate) admitted_rows: usize,
    /// Total closed runs accepted by `T1` through `FixedLayoutEmitter`.
    pub(crate) closed_runs: usize,
    /// Admitted 2-column tiles dispatched to the four direct hot pairs.
    pub(crate) direct_pair_tiles: usize,
    /// Admitted 2-column tiles dispatched through `TwoCol<BoundColumn, BoundColumn>`.
    pub(crate) bound_pair_tiles: usize,
}

impl MixedCountDispatchCounters {
    /// Builds a snapshot from an 8-element counter array.
    #[must_use]
    const fn from_array(v: [usize; 8]) -> Self {
        Self {
            narrow_packed_tiles: v[0],
            narrow_separate_tiles: v[1],
            wide_packed_tiles: v[2],
            wide_separate_tiles: v[3],
            admitted_rows: v[4],
            closed_runs: v[5],
            direct_pair_tiles: v[6],
            bound_pair_tiles: v[7],
        }
    }

    /// Returns the monotonically accrued counter delta since `before`.
    #[must_use]
    pub(crate) const fn delta_since(self, before: Self) -> Self {
        Self {
            narrow_packed_tiles: self.narrow_packed_tiles - before.narrow_packed_tiles,
            narrow_separate_tiles: self.narrow_separate_tiles - before.narrow_separate_tiles,
            wide_packed_tiles: self.wide_packed_tiles - before.wide_packed_tiles,
            wide_separate_tiles: self.wide_separate_tiles - before.wide_separate_tiles,
            admitted_rows: self.admitted_rows - before.admitted_rows,
            closed_runs: self.closed_runs - before.closed_runs,
            direct_pair_tiles: self.direct_pair_tiles - before.direct_pair_tiles,
            bound_pair_tiles: self.bound_pair_tiles - before.bound_pair_tiles,
        }
    }
}

/// Returns the current process-wide test-only mixed-key `COUNT(*)` dispatch counters.
#[must_use]
pub(crate) fn mixed_count_counters_for_test() -> MixedCountDispatchCounters {
    MixedCountDispatchCounters::from_array(std::array::from_fn(|i| {
        DISPATCH_CTRS[i].load(AtomicOrdering::Relaxed)
    }))
}

/// Returns the current thread-local mixed-key `COUNT(*)` dispatch counters for
/// race-free assertions in synchronous unit tests.
#[must_use]
pub(in super::super) fn mixed_count_local_counters_for_test() -> MixedCountDispatchCounters {
    LOCAL_DISPATCH_CTRS.with(|c| MixedCountDispatchCounters::from_array(c.get()))
}

/// Increments counter slot `idx` by `n` in both process-wide and thread-local tables.
fn bump_ctr(idx: usize, n: usize) {
    DISPATCH_CTRS[idx].fetch_add(n, AtomicOrdering::Relaxed);
    LOCAL_DISPATCH_CTRS.with(|c| {
        let mut v = c.get();
        v[idx] += n;
        c.set(v);
    });
}

/// Records one admitted tile and its prepared row count for `layout`.
pub(super) fn record_admitted_tile(layout: DictCountLayout, tile_len: usize) {
    let idx = match layout {
        DictCountLayout::NarrowPacked(_) => 0,
        DictCountLayout::NarrowSeparate => 1,
        DictCountLayout::WidePacked(_) => 2,
        DictCountLayout::WideSeparate => 3,
    };
    bump_ctr(idx, 1);
    bump_ctr(4, tile_len);
}

/// Records one closed run emitted to `T1`.
pub(super) fn record_closed_run() {
    bump_ctr(5, 1);
}

/// Records one 2-column tile dispatched to a direct hot primitive pair.
pub(super) fn record_direct_pair_tile() {
    bump_ctr(6, 1);
}

/// Records one 2-column tile dispatched through `TwoCol<BoundColumn, BoundColumn>`.
pub(super) fn record_bound_pair_tile() {
    bump_ctr(7, 1);
}

/// Scalar-reader consumption and dictionary demand event recorded during a
/// scoped single-pass traversal observation test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum TraversalEvent {
    /// First fixed column reader consumed row `r`.
    Fixed0(usize),
    /// Second fixed column reader consumed row `r`.
    Fixed1(usize),
    /// Dictionary demand load (excluding advisory prefetch) consumed row `r`.
    DictDemand(usize),
}

thread_local! {
    static TRAVERSAL_TRACE: RefCell<Option<Vec<TraversalEvent>>> = const { RefCell::new(None) };
}

/// Records one traversal event if scoped observation is active on this thread.
#[inline]
pub(super) fn record_traversal(ev: TraversalEvent) {
    TRAVERSAL_TRACE.with(|cell| {
        if let Some(buf) = cell.borrow_mut().as_mut() {
            buf.push(ev);
        }
    });
}

/// Drop guard restoring thread-local traversal tracing to disabled on unwind.
struct TraceGuard;

impl Drop for TraceGuard {
    fn drop(&mut self) {
        TRAVERSAL_TRACE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

/// Runs `f` with thread-local traversal observation enabled and returns its
/// result together with the exact sequence of observed [`TraversalEvent`]s.
pub(in super::super) fn trace_traversal<T>(f: impl FnOnce() -> T) -> (T, Vec<TraversalEvent>) {
    TRAVERSAL_TRACE.with(|cell| {
        *cell.borrow_mut() = Some(Vec::new());
    });
    let guard = TraceGuard;
    let out = f();
    let events = TRAVERSAL_TRACE.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    drop(guard);
    (out, events)
}

/// Test-only wrapper recording `Fixed0(r)` for 1-column and all-null-folded
/// fixed-key reads without affecting production builds.
#[derive(Clone, Copy)]
pub(super) struct ObservedOne<C>(pub(super) C);

impl<C: super::FixedColInput> super::FixedColInput for ObservedOne<C> {
    #[inline]
    fn read_row(self, r: usize) -> (u64, u64) {
        let out = self.0.read_row(r);
        record_traversal(TraversalEvent::Fixed0(r));
        out
    }
}

/// Test entry point exercising the exact production validation, binding, and
/// specialized loop with a caller-supplied fingerprint slice.
///
/// # Errors
///
/// Propagates descriptor validation, fingerprint lookup, and `T1` errors.
pub(in super::super) fn push_dict_count_with_fps_for_test(
    plan: &crate::aggregate_exec::execution::EngineAggPlan,
    tile_cols: &[super::super::TileCol<'_>],
    raw: super::RawDict<'_>,
    tile_len: usize,
    bufs: &mut super::super::TileIngestBuffers,
    sink: &mut super::super::TileSink<'_, '_>,
) -> datafusion::error::Result<()> {
    super::push_dict_count_with_fps(plan, tile_cols, raw, tile_len, bufs, sink)
        .ok_or_else(|| super::bad_desc("expected admitted mixed-key count layout"))?
}

/// Runs one mutated [`RecordDesc`] plan through `push_decoded_tile_fast` using
/// `T1` opened on the intact descriptor, asserting `Err(Internal)` and zero
/// mutation to carry, hashes, fallback rows, dispatch counters, or pool storage.
fn assert_malformed_plan_rejected_before_mutation(
    label: &str,
    intact_desc: &crate::engine::RecordDesc,
    bad_plan: &crate::aggregate_exec::execution::EngineAggPlan,
    cols: &[super::super::TileCol<'_>],
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::aggregate_exec::state::AggKind;
    use crate::engine::block_store::BlockStore;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::common::DataFusionError;
    use vortex::array::VortexSessionExecute as _;

    let poison = 0xDEAD_BEEF_CAFE_BABE_u64;
    let rw = intact_desc.words();
    let mut storage = vec![poison; (64 << 10) / 8];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let t1 = T1::try_open(&mut storage, intact_desc, t1_plan).expect("intact t1");
    let geo = t1.geometry();
    let state_before = t1.suspend();
    let meta_before = storage[..geo.table_off / 8].to_vec();
    let mut t1 = T1::resume(&mut storage, intact_desc, state_before).expect("resume t1");
    let mut store = BlockStore::new(8, rw, TrackedReservation::new("t01_bad", pool)).expect("st");
    let mut bufs = super::super::tests::new_test_bufs(rw, pool);
    bufs.carry_rec.fill(0x5555_u64);
    let carry_before = bufs.carry_rec.clone();
    let ctrs_before = mixed_count_local_counters_for_test();
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let res = super::super::push_decoded_tile_fast(
        bad_plan,
        &[AggKind::CountStar],
        cols,
        2,
        &mut bufs,
        &mut ctx,
        super::super::TileSink {
            t1: t1.writer(None),
            store: &mut store,
        },
    );
    assert!(
        matches!(res, Err(DataFusionError::Internal(_))),
        "{label}: expected Internal, got {res:?}"
    );
    assert_eq!(bufs.carry_rec, carry_before, "{label}: carry_rec mutated");
    assert!(!bufs.carry_open, "{label}: carry_open mutated");
    assert_eq!(
        (bufs.hashes, bufs.fallback_rows),
        (0, 0),
        "{label}: counters mutated"
    );
    assert_eq!(
        mixed_count_local_counters_for_test().delta_since(ctrs_before),
        MixedCountDispatchCounters::default(),
        "{label}: dispatch counters mutated"
    );
    assert_eq!(
        (t1.direct_slot_bypass_calls(), t1.appender_records()),
        (0, 0),
        "{label}: writer call counters mutated"
    );
    let state_after = t1.suspend();
    assert_eq!(
        (state_after.next_block, state_after.buffered),
        (state_before.next_block, state_before.buffered),
        "{label}: t1 pool progress mutated"
    );
    assert_eq!(
        &storage[..geo.table_off / 8],
        meta_before.as_slice(),
        "{label}: t1 meta_words mutated"
    );
    let pool_off = geo.pool_off / 8;
    assert!(
        storage[pool_off..pool_off + geo.nblocks * geo.block_words]
            .iter()
            .all(|&w| w == poison),
        "{label}: writer pool storage mutated"
    );
    drop((store, bufs));
}

/// Section 4 T01 verification: structurally valid `validity`, `implicit_count`,
/// and `group_sentinel` descriptors return `Unsupported`, while every single-field
/// structural mutation returns `Err(Internal)` both in `classify_dict_count_layout`
/// and end-to-end through `push_decoded_tile_fast` without mutating any state.
pub(in super::super) fn verify_structural_record_desc_validation(
    base: &crate::aggregate_exec::execution::EngineAggPlan,
    cols: &[super::super::TileCol<'_>],
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::{DictCountAdmission, classify_dict_count_layout};
    use crate::engine::{RecordDesc, SlotKind};

    let kw = base.record.key_words;
    let schema = base.fixed_schema().expect("schema");
    let slots = [SlotKind::Count, SlotKind::MinCode];
    let val_desc = RecordDesc::try_new(kw, kw, &slots, Some(0), true).expect("val");
    let imp_desc = RecordDesc::try_new(kw, kw, &slots, None, false).expect("imp");
    let mut grp_desc = RecordDesc::try_new(kw, kw, &slots, Some(0), false).expect("grp");
    grp_desc.group_sentinel = true;

    // Valid unsupported controls must return Unsupported.
    for (lbl, desc) in [
        ("validity", &val_desc),
        ("implicit", &imp_desc),
        ("group_sent", &grp_desc),
    ] {
        let mut p = crate::aggregate_exec::ingest::t1_phase_tests::dict_count_plan(&[(
            0,
            arrow::datatypes::DataType::Int32,
            true,
        )]);
        p.record = desc.clone();
        assert_eq!(
            classify_dict_count_layout(&p, schema, 0, 1).expect(lbl),
            DictCountAdmission::Unsupported,
            "{lbl} control must return Unsupported"
        );
    }

    // Build single-mutation malformed descriptors paired with their intact descriptor.
    let mut cases: Vec<(&str, RecordDesc, RecordDesc)> = Vec::new();
    let mut bad = val_desc.clone();
    bad.validity = Some(bad.validity.expect("v") + 1);
    cases.push(("validity_off_plus_1", val_desc.clone(), bad));

    let mut bad = val_desc.clone();
    bad.sentinel = kw + 1;
    cases.push(("validity_sentinel_mincode", val_desc.clone(), bad));

    let mut bad = imp_desc.clone();
    bad.sentinel = kw;
    cases.push(("implicit_sentinel_explicit_count", imp_desc.clone(), bad));

    let mut bad = val_desc.clone();
    bad.route_words = kw + 1;
    cases.push(("validity_route_gt_kw", val_desc.clone(), bad));

    let mut bad = imp_desc.clone();
    bad.route_words = kw + 1;
    cases.push(("implicit_route_gt_kw", imp_desc.clone(), bad));

    let mut bad = base.record.clone();
    let mut s = bad.slots.to_vec();
    s[1].offset += 1;
    bad.slots = std::sync::Arc::from(s);
    cases.push(("slot_gap", base.record.clone(), bad));

    let mut bad = base.record.clone();
    let mut s = bad.slots.to_vec();
    s[0].words = 2;
    bad.slots = std::sync::Arc::from(s);
    cases.push(("slot_wrong_width", base.record.clone(), bad));

    let mut bad = val_desc.clone();
    bad.words -= 1;
    cases.push(("truncated_bitmap_stride", val_desc.clone(), bad));

    let mut bad = base.record.clone();
    bad.words += 1;
    cases.push(("excess_stride", base.record.clone(), bad));

    let mut bad = imp_desc.clone();
    bad.group_sentinel = true;
    cases.push(("group_sentinel_with_implicit", imp_desc.clone(), bad));

    for (label, intact, mutated) in cases {
        let mut p = crate::aggregate_exec::ingest::t1_phase_tests::dict_count_plan(&[(
            0,
            arrow::datatypes::DataType::Int32,
            true,
        )]);
        p.record = mutated;
        assert!(
            classify_dict_count_layout(&p, schema, 0, 1).is_err(),
            "{label}: classifier must reject"
        );
        assert_malformed_plan_rejected_before_mutation(label, &intact, &p, cols, pool);
    }

    // Explicit slot index pointing at implicit sentinel must also fail.
    let mut p_imp = crate::aggregate_exec::ingest::t1_phase_tests::dict_count_plan(&[(
        0,
        arrow::datatypes::DataType::Int32,
        true,
    )]);
    p_imp.record = imp_desc.clone();
    p_imp.agg_slot_indices = vec![2];
    assert!(classify_dict_count_layout(&p_imp, schema, 2, 1).is_err());
    assert_malformed_plan_rejected_before_mutation(
        "implicit_slot_idx",
        &imp_desc,
        &p_imp,
        cols,
        pool,
    );
}

/// Drains all `parts` partitions of `store` into `(part, records)` pairs.
fn drain_obs_store(
    store: &crate::engine::block_store::BlockStore,
    parts: usize,
    rw: usize,
) -> Vec<(u32, Vec<Vec<u64>>)> {
    use crate::engine::owner::PartitionInput as _;
    (0..u32::try_from(parts).expect("parts"))
        .map(|part| {
            let mut recs = Vec::new();
            store
                .visit_partition(part, &mut |span| {
                    recs.extend(span.chunks_exact(rw).map(<[u64]>::to_vec));
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit");
            (part, recs)
        })
        .collect()
}

/// Asserts single-pass traversal event order and direct/bound dispatch counters.
fn assert_t16_trace_and_counters(
    label: &str,
    n: usize,
    events: &[TraversalEvent],
    delta: MixedCountDispatchCounters,
    (expect_direct, expect_bound, folded_null): (bool, bool, bool),
) {
    assert_eq!(delta.admitted_rows, n, "{label}: admitted rows {delta:?}");
    assert_eq!(
        delta.direct_pair_tiles,
        usize::from(expect_direct),
        "{label}: direct {delta:?}"
    );
    assert_eq!(
        delta.bound_pair_tiles,
        usize::from(expect_bound),
        "{label}: bound {delta:?}"
    );
    let want_events: Vec<TraversalEvent> = if folded_null {
        (0..n)
            .flat_map(|i| [TraversalEvent::Fixed0(i), TraversalEvent::DictDemand(i)])
            .collect()
    } else {
        (0..n)
            .flat_map(|i| {
                [
                    TraversalEvent::Fixed0(i),
                    TraversalEvent::Fixed1(i),
                    TraversalEvent::DictDemand(i),
                ]
            })
            .collect()
    };
    assert_eq!(events, want_events.as_slice(), "{label}: traversal trace");
}

/// Executes one 2-column case under `trace_traversal`, checking exact
/// interleaved single-pass ordering, direct/bound dispatch counters, exact
/// general-oracle records & carry, untouched poisoned scratch, zero fallback
/// rows, and restored nonzero memory baseline.
fn verify_t16_pair_case(
    label: &str,
    plan: &crate::aggregate_exec::execution::EngineAggPlan,
    cols_with_const: &[super::super::TileCol<'_>],
    n: usize,
    flags: (bool, bool, bool),
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::aggregate_exec::ingest::t1_phase_tests::ingest_tiles_partitioned;
    use crate::aggregate_exec::state::AggKind;
    use crate::engine::block_store::BlockStore;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::MemoryConsumer;
    use vortex::array::VortexSessionExecute as _;

    let baseline = MemoryConsumer::new("t16_base").register(pool);
    baseline.try_grow(4096).expect("base");
    let before_mem = pool.reserved();
    let gen_aggs = [AggKind::Count {
        proj_col: 3,
        input_type: arrow::datatypes::DataType::Int64,
    }];
    let general = ingest_tiles_partitioned(
        (plan, &gen_aggs),
        &[(cols_with_const.to_vec(), n)],
        (None, true),
        pool,
    );
    let rw = plan.record.words();
    let (sentinel_fixed, sentinel_valid) = (vec![0x1111_2222_3333_4444_u128; 4], vec![0x5A_u8; 4]);
    let mut storage = vec![0xDEAD_u64; (64 << 10) / 8];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(4),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
    let parts = t1.geometry().parts;
    let mut store = BlockStore::new(parts, rw, TrackedReservation::new("t16s", pool)).expect("st");
    let mut bufs = super::super::tests::new_test_bufs(rw, pool);
    bufs.scratch_fixed = sentinel_fixed.clone();
    bufs.scratch_valid = sentinel_valid.clone();
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let ctrs_before = mixed_count_local_counters_for_test();
    let (res, events) = trace_traversal(|| {
        super::super::push_decoded_tile_fast(
            plan,
            &[AggKind::CountStar],
            cols_with_const,
            n,
            &mut bufs,
            &mut ctx,
            super::super::TileSink {
                t1: t1.writer(None),
                store: &mut store,
            },
        )
    });
    res.expect(label);
    let delta = mixed_count_local_counters_for_test().delta_since(ctrs_before);
    assert_t16_trace_and_counters(label, n, &events, delta, flags);
    assert_eq!(
        (&bufs.scratch_fixed, &bufs.scratch_valid),
        (&sentinel_fixed, &sentinel_valid),
        "{label}"
    );
    assert_eq!(bufs.fallback_rows, 0, "{label}");
    let spec_carry = bufs.carry_open.then(|| bufs.carry_rec.clone());
    assert_eq!(
        spec_carry.as_deref(),
        general.carries.first().map(Vec::as_slice),
        "{label}: carry"
    );
    assert_eq!(bufs.hashes, general.hashes, "{label}: hashes");
    super::super::close_open_carry(plan, &mut bufs, None, &mut t1, &mut store)
        .expect("close carry");
    t1.flush_and_drain(&mut store).expect("drain");
    assert_eq!(
        drain_obs_store(&store, parts, rw),
        general.parts,
        "{label}: oracle parts"
    );
    drop((store, bufs));
    assert_eq!(pool.reserved(), before_mem, "{label}: memory baseline");
    drop(baseline);
}

/// Verifies malformed dictionary demand at row 16 consumes zero fixed rows
/// beyond row 16 (and excludes advisory prefetch from demand events).
fn verify_t16_malformed_row16_stops_fixed_consumption(
    label: &str,
    plan: &crate::aggregate_exec::execution::EngineAggPlan,
    cols: &[super::super::TileCol<'_>],
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::aggregate_exec::state::AggKind;
    use crate::engine::block_store::BlockStore;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use vortex::array::VortexSessionExecute as _;

    let rw = plan.record.words();
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
    let mut store = BlockStore::new(8, rw, TrackedReservation::new("t16m", pool)).expect("st");
    let mut bufs = super::super::tests::new_test_bufs(rw, pool);
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let (res, events) = trace_traversal(|| {
        super::super::push_decoded_tile_fast(
            plan,
            &[AggKind::CountStar],
            cols,
            32,
            &mut bufs,
            &mut ctx,
            super::super::TileSink {
                t1: t1.writer(None),
                store: &mut store,
            },
        )
    });
    assert!(res.is_err(), "{label}: row 16 bad code must fail");
    let want: Vec<TraversalEvent> = (0..=16)
        .flat_map(|i| {
            [
                TraversalEvent::Fixed0(i),
                TraversalEvent::Fixed1(i),
                TraversalEvent::DictDemand(i),
            ]
        })
        .collect();
    assert_eq!(
        events, want,
        "{label}: must stop at row 16 with zero future fixed reads"
    );
    drop((store, bufs));
}

/// One T16 2-column case descriptor for [`run_t16_pair_cases`].
struct T16PairCase<'a> {
    label: &'static str,
    specs: [(usize, arrow::datatypes::DataType, bool); 2],
    c0: super::super::TileCol<'a>,
    c1: super::super::TileCol<'a>,
    flags: (bool, bool, bool),
}

/// Runs all T16 pair cases and malformed row-16 truncation checks.
fn run_t16_pair_cases(
    cases: &[T16PairCase<'_>],
    one_col: super::super::TileCol<'_>,
    codes_ok: &[u32],
    codes_bad: &[u32],
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::super::TileCol;
    use crate::aggregate_exec::ingest::t1_phase_tests::dict_count_plan;
    use crate::vortex_scan::prepared_lanes::dict::PreparedDictCodeTile;
    use vortex::encodings::fastlanes::TileValidity;

    let n = codes_ok.len();
    for case in cases {
        let plan = dict_count_plan(&case.specs);
        let lane = super::super::tests::open_test_dict_lane(
            &[Some(0), Some(1)],
            &["a", "b"],
            plan.fp_keys,
            true,
            pool,
        );
        let dict_ok = TileCol::Dict {
            tile: PreparedDictCodeTile {
                codes: codes_ok,
                validity: TileValidity::AllValid,
            },
            lane: &lane,
            part_id: 0,
            extrema_part_id: None,
        };
        verify_t16_pair_case(
            case.label,
            &plan,
            &[case.c0, case.c1, dict_ok, one_col],
            n,
            case.flags,
            pool,
        );
        if matches!(
            case.label,
            "direct_i64_i32" | "bound_u64_i16" | "bound_i32_const_u16"
        ) {
            let dict_bad = TileCol::Dict {
                tile: PreparedDictCodeTile {
                    codes: codes_bad,
                    validity: TileValidity::AllValid,
                },
                lane: &lane,
                part_id: 0,
                extrema_part_id: None,
            };
            verify_t16_malformed_row16_stops_fixed_consumption(
                case.label,
                &plan,
                &[case.c0, case.c1, dict_bad, one_col],
                pool,
            );
        }
        drop(lane);
    }
}

/// Section 5 T16 verification: exercises all four hot direct pairs, `U64×I16`,
/// `I32×constant U16`, masked `U16×I32`, `RunEnd×constant`, all-null folding,
/// and malformed row-16 demand truncation.
/// Runs the four hot direct pairs and three all-null-folding T16 cases.
fn run_t16_direct_and_fold_suite(
    codes_ok: &[u32],
    codes_bad: &[u32],
    one_col: super::super::TileCol<'_>,
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::super::TileCol;
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile as P;
    use arrow::datatypes::DataType as D;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity as V};

    let i64_v: Vec<i64> = (0..32_i64).map(|i| (i / 3) - 5).collect();
    let i32_v: Vec<i32> = (0..32_i32).map(|i| (i / 2) - 4).collect();
    let i16_v: Vec<i16> = (0..32_i16).map(|i| (i % 7) - 3).collect();
    let p_i64 = TileCol::Primitive(P::I64(PrimitiveTile {
        values: &i64_v,
        validity: V::AllValid,
    }));
    let p_i32 = TileCol::Primitive(P::I32(PrimitiveTile {
        values: &i32_v,
        validity: V::AllValid,
    }));
    let p_i16 = TileCol::Primitive(P::I16(PrimitiveTile {
        values: &i16_v,
        validity: V::AllValid,
    }));
    let p_i64_n = TileCol::Primitive(P::I64(PrimitiveTile {
        values: &i64_v,
        validity: V::AllNull,
    }));
    let p_i32_n = TileCol::Primitive(P::I32(PrimitiveTile {
        values: &i32_v,
        validity: V::AllNull,
    }));
    let mk = |label, specs, c0, c1, flags| T16PairCase {
        label,
        specs,
        c0,
        c1,
        flags,
    };
    let cases = [
        mk(
            "direct_i64_i32",
            [(0, D::Int64, false), (1, D::Int32, false)],
            p_i64,
            p_i32,
            (true, false, false),
        ),
        mk(
            "direct_i64_i16",
            [(0, D::Int64, false), (1, D::Int16, false)],
            p_i64,
            p_i16,
            (true, false, false),
        ),
        mk(
            "direct_i64_i64",
            [(0, D::Int64, false), (1, D::Int64, false)],
            p_i64,
            p_i64,
            (true, false, false),
        ),
        mk(
            "direct_i32_i64",
            [(0, D::Int32, false), (1, D::Int64, false)],
            p_i32,
            p_i64,
            (true, false, false),
        ),
        mk(
            "fold_null_left",
            [(0, D::Int64, true), (1, D::Int32, false)],
            p_i64_n,
            p_i32,
            (false, false, true),
        ),
        mk(
            "fold_null_right",
            [(0, D::Int64, false), (1, D::Int32, true)],
            p_i64,
            p_i32_n,
            (false, false, true),
        ),
        mk(
            "fold_null_both",
            [(0, D::Int64, true), (1, D::Int32, true)],
            p_i64_n,
            p_i32_n,
            (false, false, true),
        ),
    ];
    run_t16_pair_cases(&cases, one_col, codes_ok, codes_bad, pool);
}

/// Runs the four `BoundColumn` 2-column T16 cases (`U64×I16`, `I32×const U16`,
/// masked `U16×I32`, and `RunEnd×const`).
fn run_t16_bound_suite(
    codes_ok: &[u32],
    codes_bad: &[u32],
    one_col: super::super::TileCol<'_>,
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::super::TileCol;
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile as P;
    use arrow::datatypes::DataType as D;
    use vortex::dtype::PType;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity as V};
    use vortex::scalar::Scalar;

    let i32_v: Vec<i32> = (0..32_i32).map(|i| (i / 2) - 4).collect();
    let i16_v: Vec<i16> = (0..32_i16).map(|i| (i % 7) - 3).collect();
    let u64_v: Vec<u64> = (0..32_u64).map(|i| (i / 3) * 100).collect();
    let u16_v: Vec<u16> = (0..32_u16).map(|i| (i / 2) * 5).collect();
    let re_bits: Vec<u64> = (0..32_u64).map(|i| i / 4).collect();
    let re_val = [true; 32];
    let m0: Vec<bool> = (0..32).map(|i| i % 5 != 0).collect();
    let m1: Vec<bool> = (0..32).map(|i| i % 7 != 0).collect();
    let (u16_c, i16_c) = (Scalar::from(7_u16), Scalar::from(42_i16));

    let p_i32 = TileCol::Primitive(P::I32(PrimitiveTile {
        values: &i32_v,
        validity: V::AllValid,
    }));
    let p_i16 = TileCol::Primitive(P::I16(PrimitiveTile {
        values: &i16_v,
        validity: V::AllValid,
    }));
    let p_u64 = TileCol::Primitive(P::U64(PrimitiveTile {
        values: &u64_v,
        validity: V::AllValid,
    }));
    let p_u16_m = TileCol::Primitive(P::U16(PrimitiveTile {
        values: &u16_v,
        validity: V::Mask(&m0),
    }));
    let p_i32_m = TileCol::Primitive(P::I32(PrimitiveTile {
        values: &i32_v,
        validity: V::Mask(&m1),
    }));
    let c_u16 = TileCol::Constant {
        scalar: &u16_c,
        ancestor_valid: &m0,
    };
    let c_i16 = TileCol::Constant {
        scalar: &i16_c,
        ancestor_valid: &m1,
    };
    let re_i64 = TileCol::RunEnd {
        bits: &re_bits,
        valid: &re_val,
        ptype: PType::I64,
    };
    let mk = |label, specs, c0, c1| T16PairCase {
        label,
        specs,
        c0,
        c1,
        flags: (false, true, false),
    };
    let cases = [
        mk(
            "bound_u64_i16",
            [(0, D::UInt64, false), (1, D::Int16, false)],
            p_u64,
            p_i16,
        ),
        mk(
            "bound_i32_const_u16",
            [(0, D::Int32, false), (1, D::UInt16, true)],
            p_i32,
            c_u16,
        ),
        mk(
            "bound_masked_u16_i32",
            [(0, D::UInt16, true), (1, D::Int32, true)],
            p_u16_m,
            p_i32_m,
        ),
        mk(
            "bound_runend_const",
            [(0, D::Int64, false), (1, D::Int16, true)],
            re_i64,
            c_i16,
        ),
    ];
    run_t16_pair_cases(&cases, one_col, codes_ok, codes_bad, pool);
}

/// Section 5 T16 verification: exercises all four hot direct pairs, `U64×I16`,
/// `I32×constant U16`, masked `U16×I32`, `RunEnd×constant`, all-null folding,
/// and malformed row-16 demand truncation.
pub(in super::super) fn verify_t16_single_pass_work_budget() {
    use super::super::TileCol;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::scalar::Scalar;

    let pool: std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        std::sync::Arc::new(GreedyMemoryPool::new(16 << 20));
    let (one, all_t) = (Scalar::from(1_i64), [true; 32]);
    let one_col = TileCol::Constant {
        scalar: &one,
        ancestor_valid: &all_t,
    };
    let codes_ok: Vec<u32> = (0..32).map(|i| u32::try_from(i % 2).expect("c")).collect();
    let mut codes_bad = codes_ok.clone();
    codes_bad[16] = 999;

    run_t16_direct_and_fold_suite(&codes_ok[..24], &codes_bad, one_col, &pool);
    run_t16_bound_suite(&codes_ok[..24], &codes_bad, one_col, &pool);
    assert_eq!(pool.reserved(), 0);
}
