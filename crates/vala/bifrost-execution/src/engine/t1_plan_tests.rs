//! Tests for sizing `T1` storage and fanout before a phase opens.

use std::sync::Arc;

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use super::*;
use crate::engine::SlotKind;
use crate::engine::block_store::BlockStore;
use crate::resources::memory::TrackedReservation;

/// A 64-byte record: seven key words plus a count.
///
/// # Panics
///
/// Panics if the fixed seven-key-word descriptor is rejected.
pub(super) fn wide64_desc() -> RecordDesc {
    RecordDesc::try_new(7, 7, &[SlotKind::Count], Some(0), false).expect("64B")
}

/// Phase storage stays row-derived and capped instead of growing with
/// fanout: 100M 64-byte rows over 16 workers plan 32 MiB at 11 bits under a
/// 1 GiB grant (cut by grant share, not the 32 MiB storage cap), a 16 MiB
/// grant caps storage at its 8 MiB share, and small inputs keep row-sized
/// storage even under an unlimited grant.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn plan_phase_storage_is_row_derived_and_grant_capped() {
    let (desc, facts) = (wide64_desc(), MachineFacts::reference());
    assert_eq!(desc.bytes(), 64);
    let wide =
        T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, 1 << 30, facts).expect("wide");
    assert_eq!(
        (wide.common_pbits, wide.worker_storage_bytes),
        (11, 32 << 20)
    );
    let mut storage = vec![0_u64; wide.worker_storage_bytes / 8];
    let geo = T1::try_open(&mut storage, &desc, wide.t1_plan)
        .expect("open")
        .geometry();
    assert_eq!(geo.parts, 1 << 11);
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");

    let tight =
        T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, 1 << 24, facts).expect("tight");
    assert_eq!(tight.worker_storage_bytes, 8 << 20);

    let small = T1Plan::plan_phase(&desc, 10_000, 2_500, 16, 1 << 30, facts).expect("small");
    assert_eq!(small.common_pbits, PARTITION_WIDE_MIN_BITS);
    assert!(small.worker_storage_bytes < 1 << 20, "{small:?}");

    let narrow = RecordDesc::try_new(4, 4, &[SlotKind::Count], Some(0), false).expect("40B");
    let fits = T1Plan::plan_phase(&narrow, 8_192, 2_048, 4, usize::MAX, facts).expect("fits");
    assert_eq!(fits.common_pbits, PARTITION_DEFAULT_BITS);
    assert!(fits.worker_storage_bytes < 1 << 20, "{fits:?}");
}

/// A non-page-aligned 66 KiB per-worker grant plans 32 KiB of storage (its
/// 33 KiB half aligned down to whole pages) with multi-record blocks at the
/// common bits, and eight simultaneous leases charge the same bytes from a
/// cold depot and from one holding an oversized warm buffer, all within
/// `8 x 33 KiB`.
///
/// # Panics
///
/// Panics if planning or a lease fails, or an assertion does not hold.
#[test]
fn plan_phase_page_aligns_half_grant_for_warm_and_cold_leases() {
    use crate::resources::memory::{PooledInitializedU64, RegionDepot};
    let region = Arc::new(RegionDepot::with_max_bytes(4 << 20));
    let (desc, facts) = (wide64_desc(), MachineFacts::reference());
    let (grant, workers) = (66 << 10, 8_usize);
    let phase = T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, grant, facts).expect("plan");
    assert_eq!(phase.worker_storage_bytes, 32 << 10);
    let geo =
        compute_t1_geometry(phase.worker_storage_bytes, &desc, &phase.t1_plan).expect("geometry");
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");
    let words = phase.worker_storage_bytes / 8;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(workers * grant));
    let open_all = || {
        let leases: Vec<_> = (0..workers)
            .map(|w| {
                PooledInitializedU64::try_take(
                    Arc::clone(&region),
                    words,
                    format!("t1[{w}]"),
                    &pool,
                )
            })
            .collect::<DataFusionResult<_>>()
            .expect("every planned lease is admitted");
        let reserved = pool.reserved();
        drop(leases);
        reserved
    };
    let cold = open_all();
    region.put_initialized_u64_vec(vec![7_u64; 2 * words + 512]);
    let warm = open_all();
    assert_eq!(warm, cold, "oversized warm buffer changes no admission");
    assert!(cold <= workers * (33 << 10), "{cold}");
    assert_eq!(pool.reserved(), 0);
}

/// A small worker opening keeps the most partition bits whose chain blocks
/// still hold [`T1_MIN_BLOCK_RECS`] records: each halving of a 512 KiB
/// opening drops one bit, one more bit would leave one-record blocks, a
/// 1.5 MiB opening holds 10 bits, and a 4 MiB opening keeps all 11 planned
/// bits.
///
/// # Panics
///
/// Panics if planning fails or an assertion does not hold.
#[test]
fn fit_open_bytes_drops_bits_only_to_avoid_one_record_blocks() {
    let (desc, facts) = (wide64_desc(), MachineFacts::reference());
    let phase =
        T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, 1 << 30, facts).expect("plan");
    for (open, bits) in [
        (32 << 10, 5),
        (128 << 10, 7),
        (512 << 10, 9),
        (1536 << 10, 10),
        (4 << 20, 11),
    ] {
        let mut fitted = phase;
        fitted.fit_open_bytes(&desc, open);
        assert_eq!(fitted.common_pbits, bits, "{open}");
        let geo = compute_t1_geometry(open, &desc, &fitted.t1_plan).expect("geometry");
        assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{open}: {geo:?}");
        if bits < phase.common_pbits {
            let mut wider = fitted.t1_plan;
            wider.pinned_partition_bits = Some(bits + 1);
            let geo = compute_t1_geometry(open, &desc, &wider).map(|g| g.block_recs);
            assert!(!matches!(geo, Ok(r) if r >= T1_MIN_BLOCK_RECS), "{open}");
        }
    }
}

/// A 512-byte record whose 32 KiB opening still gives one-record blocks at
/// [`PARTITION_MIN_BITS`] raises the fitted opening within worker storage
/// until blocks hold [`T1_MIN_BLOCK_RECS`] records, and a phase whose worker
/// storage admits no such opening refuses every admission candidate.
///
/// # Panics
///
/// Panics if planning fails or an assertion does not hold.
#[test]
fn fit_open_bytes_raises_wide_record_floor_or_refuses_admission() {
    let (desc, facts) = (
        RecordDesc::try_new(63, 63, &[SlotKind::Count], Some(0), false).expect("512B"),
        MachineFacts::reference(),
    );
    assert_eq!(desc.bytes(), 512);
    let mut phase = T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 1 << 30, facts).expect("plan");
    phase.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    assert!(phase.min_open_bytes > 32 << 10, "{phase:?}");
    let open = phase.admit_open_bytes(&desc, 32 << 10).expect("admitted");
    let geo = compute_t1_geometry(open, &desc, &phase.t1_plan).expect("geometry");
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");

    let mut tight = T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 64 << 10, facts).expect("plan");
    tight.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(tight.admit_open_bytes(&desc, 32 << 10), None, "{tight:?}");
}

/// A 504-byte record at [`PARTITION_MIN_BITS`] gives one-record blocks at
/// 32 KiB and just past the 64-slot table step at 64,768 bytes, but two-record
/// blocks below the step: the fitted floor is the smallest multi-record
/// opening, admission of an opening past the step opens the largest one below
/// it, and a worker opened there drains with every reservation released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn fit_open_bytes_finds_multi_record_opening_below_table_step() {
    let (desc, facts) = (
        RecordDesc::try_new(62, 62, &[SlotKind::Count], Some(0), false).expect("504B"),
        MachineFacts::reference(),
    );
    assert_eq!(desc.bytes(), 504);
    let mut phase = T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 128 << 10, facts).expect("plan");
    assert_eq!(phase.worker_storage_bytes, 64 << 10);
    phase.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    let recs = |bytes: usize| {
        compute_t1_geometry(bytes, &desc, &phase.t1_plan).map_or(0, |geo| geo.block_recs)
    };
    assert_eq!((recs(32 << 10), recs(60 << 10), recs(64_800)), (1, 2, 1));
    let fitting: Vec<usize> = ((32 << 10)..=64_800)
        .step_by(8)
        .filter(|&bytes| recs(bytes) >= T1_MIN_BLOCK_RECS)
        .collect();
    assert_eq!(Some(&phase.min_open_bytes), fitting.first(), "{phase:?}");
    let open = phase.admit_open_bytes(&desc, 64_800).expect("admitted");
    assert_eq!(Some(&open), fitting.last());
    assert_eq!(
        phase.admit_open_bytes(&desc, 32 << 10),
        fitting.first().copied()
    );

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut storage = vec![0_u64; open / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, phase.t1_plan).expect("open");
    assert!(t1.geometry().block_recs >= T1_MIN_BLOCK_RECS);
    let res = TrackedReservation::new("wide504", &pool);
    let mut store = BlockStore::new(1 << phase.common_pbits, desc.words(), res).expect("store");
    let mut rec = [0_u64; 63];
    rec[62] = 1;
    for k in 0..2_000_u64 {
        rec[0] = k;
        t1.push(&rec, &mut store).expect("push");
    }
    t1.finish(&mut store).expect("finish");
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// A 6,144-byte record at [`PARTITION_MIN_BITS`] under a 728 KiB storage
/// ceiling gives two-record blocks at 640 KiB but one-record blocks at the
/// same table capacity once the pool crosses the eight-blocks-per-partition
/// threshold: the fitted floor and the admitted opening are the smallest
/// and largest multi-record openings, and a worker opened there drains with
/// every reservation released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn fit_open_bytes_splits_runs_at_block_halving_threshold() {
    let (desc, facts) = (
        RecordDesc::try_new(767, 767, &[SlotKind::Count], Some(0), false).expect("6144B"),
        MachineFacts::reference(),
    );
    assert_eq!(desc.bytes(), 6_144);
    let mut phase =
        T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 1_456 << 10, facts).expect("plan");
    assert_eq!(phase.worker_storage_bytes, 728 << 10);
    phase.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    let recs = |bytes: usize| {
        compute_t1_geometry(bytes, &desc, &phase.t1_plan).map_or(0, |geo| geo.block_recs)
    };
    assert_eq!(
        (recs(32 << 10), recs(640 << 10), recs(728 << 10)),
        (1, 2, 1)
    );
    let fitting: Vec<usize> = ((32 << 10)..=(728 << 10))
        .step_by(8)
        .filter(|&bytes| recs(bytes) >= T1_MIN_BLOCK_RECS)
        .collect();
    assert_eq!(
        (fitting.first(), fitting.last()),
        (Some(&590_248), Some(&721_312))
    );
    assert_eq!(phase.min_open_bytes, 590_248, "{phase:?}");
    let open = phase.admit_open_bytes(&desc, 728 << 10).expect("admitted");
    assert_eq!(open, 721_312);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut storage = vec![0_u64; open / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, phase.t1_plan).expect("open");
    assert!(t1.geometry().block_recs >= T1_MIN_BLOCK_RECS);
    let res = TrackedReservation::new("wide6144", &pool);
    let mut store = BlockStore::new(1 << phase.common_pbits, desc.words(), res).expect("store");
    let mut rec = vec![0_u64; desc.words()];
    rec[767] = 1;
    for k in 0..2_000_u64 {
        rec[0] = k;
        t1.push(&rec, &mut store).expect("push");
    }
    t1.finish(&mut store).expect("finish");
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Phase fanout follows group cardinality capped at rows on a host with a
/// 128 KiB partition slice and 32 workers: 100M rows of 25M high-cardinality
/// 56-byte groups keep the 11-bit ceiling, a 65,536-group key domain over
/// 15M rows plans only the wide-worker floor instead of 11 bits, unknown
/// groups fall back to rows, and groups beyond the rows never widen fanout.
///
/// # Errors
///
/// Propagates a planning or descriptor failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn plan_phase_partitions_by_groups_capped_at_rows() -> DataFusionResult<()> {
    let facts = MachineFacts::with_l2(Some(512 << 10));
    assert_eq!(facts.partition_slice_bytes, 128 << 10);
    let bits = |desc: &RecordDesc, rows: u64, groups: u64| {
        T1Plan::plan_phase(desc, rows, groups, 32, 1 << 30, facts).map(|p| p.common_pbits)
    };
    let wide = RecordDesc::try_new(6, 6, &[SlotKind::Count], Some(0), false)?;
    assert_eq!(bits(&wide, 100_000_000, 25_000_000)?, PARTITION_MAX_BITS);

    let narrow = super::tests::count_desc();
    assert_eq!(bits(&narrow, 15_000_000, 15_000_000)?, PARTITION_MAX_BITS);
    assert_eq!(bits(&narrow, 15_000_000, 0)?, PARTITION_MAX_BITS);
    assert_eq!(bits(&narrow, 15_000_000, 65_536)?, PARTITION_WIDE_MIN_BITS);
    assert_eq!(
        bits(&narrow, 1_000_000, 1 << 40)?,
        bits(&narrow, 1_000_000, 1_000_000)?
    );
    let unknown = T1Plan::plan_phase(&narrow, 0, 65_536, 32, 1 << 30, facts)?;
    assert_eq!(unknown.t1_plan.partition_bits, None);
    Ok(())
}
