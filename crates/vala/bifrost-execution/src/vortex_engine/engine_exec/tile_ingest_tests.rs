//! Differential and poison tests of the fixed-plus-dictionary `COUNT(*)`
//! direct-to-slot emission kernel.

use super::super::ingest::t1_phase_tests::{DictTile, dict_count_differential, dict_count_plan};
use super::*;
use arrow::array::{Int16Array, Int64Array};
use std::collections::BTreeMap;

/// Builds one tile keyed by one `dt` column from `(key, code)` rows.
///
/// # Panics
/// Panics if the keys do not cast to `dt`.
fn single_key_tile(
    rows: &[(Option<i64>, Option<u32>)],
    dict: Vec<&'static str>,
    dt: &DataType,
) -> DictTile {
    let keys = Int64Array::from_iter(rows.iter().map(|r| r.0));
    let fixed = vec![arrow::compute::cast(&keys, dt).expect("cast")];
    let codes = rows.iter().map(|r| r.1).collect();
    DictTile { fixed, dict, codes }
}

/// Differential plans select packed `5`/`6` or separate `6`/`7` fixed
/// direct-emission layouts; invalid descriptors take the general path, and
/// unknown codes fail before reserving a destination slot.
///
/// # Panics
/// Panics if any layout classification or unknown-code error differs.
#[test]
fn dict_count_kernel_takes_only_fixed_layouts_and_rejects_unknown_codes() {
    let layout = |fixed: &[(usize, DataType, bool)], count| {
        let plan = dict_count_plan(fixed);
        let schema = plan.fixed_schema().expect("fixed");
        dict_count_fixed_layout(&plan, schema, count, 1)
    };
    let (i64_k, i16_k) = ((0, DataType::Int64, false), (1, DataType::Int16, false));
    assert_eq!(
        layout(&[(0, DataType::Int32, true)], 0),
        Some(DictCountLayout::NarrowPacked(63))
    );
    assert_eq!(
        layout(&[(0, DataType::Int64, true)], 0),
        Some(DictCountLayout::WidePacked(63))
    );
    assert_eq!(
        layout(&[i64_k.clone(), i16_k], 0),
        Some(DictCountLayout::WidePacked(63))
    );
    assert_eq!(
        layout(std::slice::from_ref(&i64_k), 0),
        Some(DictCountLayout::NarrowSeparate)
    );
    assert_eq!(
        layout(&[i64_k.clone(), (1, DataType::Int64, false)], 0),
        Some(DictCountLayout::WideSeparate)
    );
    assert_eq!(layout(&[(0, DataType::Int32, true)], 1), None);
    let mut plan = dict_count_plan(&[i64_k]);
    let schema = plan.fixed_schema().expect("fixed").clone();
    let slots = [SlotKind::Count, SlotKind::MinCode];
    for (sentinel, validity) in [(None, false), (Some(0), true)] {
        plan.record = RecordDesc::try_new(4, 4, &slots, sentinel, validity).expect("desc");
        assert_eq!(dict_count_fixed_layout(&plan, &schema, 0, 1), None);
    }
    let codes = PreparedDictCodeTile {
        codes: &[0, 1],
        validity: TileValidity::AllValid,
    };
    let t = DictCountTile {
        codes,
        fps: Some(&[[1, 2]]),
        part_id: 0,
        wide: false,
    };
    let err = fold_dict_count_rows(&t, &[7, 7], None, |_| Ok(())).expect_err("unknown code");
    assert!(err.to_string().contains("code 1 fingerprint missing"));
}

/// Packed (`5`/`6`) and separate (`6`) kernel folds match general rows
/// partition-by-partition over singletons, NULL keys, NULL and `""` strings,
/// and cross-part runs over poisoned slabs and carries.
///
/// # Panics
/// Panics if any group fold, closed-run count, or differential check diverges.
#[test]
fn dict_count_kernel_matches_general_rows_across_nulls_runs_and_dictionaries() {
    let part0: Vec<_> = (0..1024_i64)
        .map(|r| match r {
            600..700 => (Some(7), Some(1)),
            700..900 => (Some(r), Some(u32::try_from(r % 3).expect("code"))),
            900..1000 => (None, (r % 2 == 1).then_some(0)),
            _ => (Some(7), Some(3)),
        })
        .collect();
    let part1: Vec<_> = (0..300_i64)
        .map(|r| match r {
            0..100 => (Some(7), Some(0)),
            100..200 => (Some(9), None),
            _ => (Some(r / 10), Some(u32::try_from(r % 2).expect("code"))),
        })
        .collect();
    for (dt, nullable, words) in [
        (DataType::Int32, true, 5),
        (DataType::Int64, true, 6),
        (DataType::Int64, false, 6),
    ] {
        let plan = dict_count_plan(&[(0, dt.clone(), nullable)]);
        assert_eq!(plan.record.words(), words);
        let p0: Vec<_> = part0
            .iter()
            .map(|&(k, s)| (k.or_else(|| (!nullable).then_some(i64::MIN)), s))
            .collect();
        let tiles = [
            single_key_tile(&p0, vec!["", "a", "b", "a"], &dt),
            single_key_tile(&part1, vec!["a", ""], &dt),
        ];
        let (groups, _) = dict_count_differential(&plan, &tiles);
        let has = |g: (u64, u64)| groups.values().any(|&v| v == g);
        let a = CodeRepresentative::new(0, 1).word();
        assert!(has((824, a)), "one \"a\" run spans codes, tiles, and parts");
        assert!(has((100, MINCODE_NONE)) && has((50, MINCODE_NONE)));
        assert!(has((50, CodeRepresentative::new(0, 0).word())));
        assert_eq!(groups.values().filter(|g| g.0 == 1).count(), 200);
        assert_eq!(groups.values().map(|g| g.0).sum::<u64>(), 1324);
        let full = single_key_tile(&vec![(Some(7), Some(0)); 1024], vec!["a"], &dt);
        let tail = single_key_tile(&vec![(Some(7), Some(0)); 300], vec!["a"], &dt);
        let (groups, pushes) = dict_count_differential(&plan, &[full.clone(), full, tail]);
        let want = (vec![(2348, CodeRepresentative::new(0, 0).word())], 0);
        assert_eq!((groups.into_values().collect::<Vec<_>>(), pushes), want);
    }
}

/// Wide separate `(KW=5, RW=7)` dictionary-count emission matches the general
/// producer word-for-word per partition across NULL strings, empty strings,
/// duplicate dictionary values, cross-part runs, empty intervening tiles, and
/// poisoned slab/carry memory.
///
/// # Panics
/// Panics if the plan layout, differential parity, or group model diverges.
#[test]
fn dict_count_kernel_matches_general_rows_on_wide_separate_layout() {
    let plan = dict_count_plan(&[(0, DataType::Int64, false), (1, DataType::Int64, false)]);
    assert_eq!((plan.record.key_words, plan.record.words()), (5, 7));
    assert_eq!(plan.packed_str_null_bit(), None);
    let schema = plan.fixed_schema().expect("fixed");
    assert_eq!(
        dict_count_fixed_layout(&plan, schema, 0, 1),
        Some(DictCountLayout::WideSeparate)
    );
    let mut model = BTreeMap::<(i64, i64, Option<&'static str>), u64>::new();
    let dicts = [vec!["", "alpha", "beta", "alpha"], vec!["alpha", ""]];
    let tile0_rows: Vec<_> = (0..1024_i64)
        .map(|r| match r {
            0..400 => (7_i64, 100_i64, Some(3_u32)),
            400..650 => (7, 100, Some(1)),
            650..800 => (9, -42, None),
            800..900 => (9, -42, Some(0)),
            _ => (r, r * 3, Some(u32::try_from(r % 3).expect("code"))),
        })
        .collect();
    let tile1_rows: Vec<_> = (0..320_i64)
        .map(|r| match r {
            0..120 => (1023_i64, 1023 * 3, Some(0_u32)),
            120..220 => (7, 100, Some(0)),
            220..280 => (7, 100, None),
            _ => (r, -r, Some(1)),
        })
        .collect();
    let build_tile =
        |rows: &[(i64, i64, Option<u32>)],
         dict: Vec<&'static str>,
         model: &mut BTreeMap<(i64, i64, Option<&'static str>), u64>| {
            for &(k0, k1, code) in rows {
                let s = code.map(|c| dict[usize::try_from(c).expect("c")]);
                *model.entry((k0, k1, s)).or_insert(0) += 1;
            }
            let c0 = Int64Array::from_iter_values(rows.iter().map(|r| r.0));
            let c1 = Int64Array::from_iter_values(rows.iter().map(|r| r.1));
            DictTile {
                fixed: vec![Arc::new(c0) as ArrayRef, Arc::new(c1)],
                dict,
                codes: rows.iter().map(|r| r.2).collect(),
            }
        };
    let tiles = [
        build_tile(&tile0_rows, dicts[0].clone(), &mut model),
        build_tile(&tile1_rows, dicts[1].clone(), &mut model),
    ];
    let (groups, pushes) = dict_count_differential(&plan, &tiles);
    assert!(pushes > 0, "wide separate must close runs into T1");
    let mut got: Vec<_> = groups.values().map(|g| g.0).collect();
    let mut want: Vec<_> = model.into_values().collect();
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want);
}

/// Kernel folds on packed `4x6` composite keys match a row-at-a-time count model.
///
/// # Panics
/// Panics if differential parity or model counts diverge.
#[test]
fn dict_count_kernel_matches_general_rows_on_composite_minute_keys() {
    let plan = dict_count_plan(&[(0, DataType::Int64, false), (1, DataType::Int16, false)]);
    assert_eq!((plan.record.key_words, plan.record.words()), (4, 6));
    let narrow = |v: i64| i16::try_from(v).expect("minute");
    let code = |v: i64| u32::try_from(v).expect("code");
    // 16-row runs, a singleton tile, long runs, and a run crossing into the other part.
    let shapes: [&dyn Fn(i64) -> (i64, i16, u32); 4] = [
        &|r| (r / 256, narrow((r / 64) % 60), code((r / 16) % 3)),
        &|r| (r, narrow(r % 60), code(r % 2)),
        &|r| (5, narrow(r / 128), 0),
        &|r| (5, 7, code(r / 200)),
    ];
    let (values, mut model) = (["x", "y", "x"], BTreeMap::new());
    let tiles: Vec<DictTile> = (shapes.iter().zip([1024, 1024, 1024, 400]))
        .map(|(shape, n)| {
            let rows: Vec<_> = (0..n).map(shape).collect();
            for &(u, m, c) in &rows {
                let value = values[usize::try_from(c).expect("c")];
                *model.entry((u, m, value)).or_insert(0_u64) += 1;
            }
            let users = Int64Array::from_iter_values(rows.iter().map(|r| r.0));
            let minutes = Int16Array::from_iter_values(rows.iter().map(|r| r.1));
            let fixed = vec![Arc::new(users) as ArrayRef, Arc::new(minutes)];
            let (dict, codes) = (values.to_vec(), rows.iter().map(|r| Some(r.2)).collect());
            DictTile { fixed, dict, codes }
        })
        .collect();
    let (groups, _) = dict_count_differential(&plan, &tiles);
    let mut got: Vec<_> = groups.values().map(|g| g.0).collect();
    let mut want: Vec<_> = model.into_values().collect();
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want, "group counts match a row-at-a-time model");
}

/// Fixed key column descriptor `(proj_col, data_type, nullable)` for test plans.
type KeyColSpec = (usize, DataType, bool);

/// Verifies one admitted `(rw, kw)` layout emits alternating valid `[0, 0]`
/// fingerprints and `NULL` strings over poisoned slab and carry buffers.
///
/// # Panics
/// Panics if any emitted word, null encoding, or direct-slot counter differs.
fn verify_zero_fp_vs_null_poison(
    cols: &[KeyColSpec],
    rw: usize,
    kw: usize,
    pool: &Arc<dyn MemoryPool>,
) {
    use crate::engine::block_store::BlockStore;
    use crate::engine::owner::PartitionInput as _;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;

    let plan = dict_count_plan(cols);
    let schema = plan.fixed_schema().expect("fixed");
    let layout = dict_count_fixed_layout(&plan, schema, 0, 1).expect("layout");
    assert_eq!((plan.record.words(), plan.record.key_words), (rw, kw));
    let mut storage = vec![0xDEAD_BEEF_CAFE_BABE_u64; (64 << 10) / 8];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
    let mut store =
        BlockStore::new(8, rw, TrackedReservation::new("poison_dict", pool)).expect("store");
    let mut bufs = TileIngestBuffers {
        dict_cache: DictValuesCache::new(pool),
        text_reg: WorkerTextRegistry::new(0),
        text_res: FusedReservation::new("poison_text", pool),
        carry_rec: vec![0xCAFE_BABE_DEAD_BEEF_u64; rw],
        carry_key: CarryKey::default(),
        carry_open: false,
        scratch_fixed: vec![7_u128, 7, 7, 7],
        scratch_valid: Vec::new(),
        agg_ops: Vec::new(),
        hashes: 0,
        fallback_rows: 0,
        short_runs: false,
    };
    let fps = [[0_u64, 0]];
    let codes = [0_u32, 0, 0, 0];
    let mask = [true, false, true, false];
    let tile = DictCountTile {
        codes: PreparedDictCodeTile {
            codes: &codes,
            validity: TileValidity::Mask(&mask),
        },
        fps: Some(&fps),
        part_id: 2,
        wide: matches!(
            layout,
            DictCountLayout::WidePacked(_) | DictCountLayout::WideSeparate
        ),
    };
    {
        let mut sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        dispatch_dict_count_tile(layout, &tile, 4, &mut bufs, &mut sink).expect("push");
    }
    assert_eq!(
        (
            bufs.hashes,
            t1.direct_slot_bypass_calls(),
            t1.fixed_push_calls()
        ),
        (3, 3, 0)
    );
    assert!(bufs.carry_open && plan.string_is_null(&bufs.carry_rec));
    assert_eq!(
        (bufs.carry_rec[kw], bufs.carry_rec[kw + 1]),
        (1, MINCODE_NONE)
    );
    t1.flush_and_drain(&mut store).expect("drain");
    let mut recs = Vec::new();
    for p in 0..8 {
        store
            .visit_partition(p, &mut |span| {
                recs.extend(span.chunks_exact(rw).map(<[u64]>::to_vec));
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("visit");
    }
    let non_null_rep = CodeRepresentative::new(2, 0).word();
    let non_nulls = recs.iter().filter(|r| !plan.string_is_null(r)).count();
    let nulls = recs.iter().filter(|r| plan.string_is_null(r)).count();
    assert_eq!((recs.len(), non_nulls, nulls), (3, 2, 1));
    for r in &recs {
        assert_eq!(r[kw], 1);
        assert_eq!(
            r[kw + 1],
            if plan.string_is_null(r) {
                MINCODE_NONE
            } else {
                non_null_rep
            }
        );
        assert!(!r.contains(&0xDEAD_BEEF_CAFE_BABE_u64) && !r.contains(&0xCAFE_BABE_DEAD_BEEF_u64));
    }
    drop((store, bufs));
    assert_eq!(pool.reserved(), 0);
}

/// Direct-to-slot dictionary emission overwrites poisoned slab and carry words
/// and keeps a valid all-zero `[0, 0]` fingerprint distinct from `NULL` across
/// all four admitted layouts (`(5,3)`, `(6,4)` separate, `(6,4)` wide packed,
/// `(7,5)` wide separate).
///
/// # Panics
/// Panics if any emitted word, null encoding, or direct-slot counter differs.
#[test]
fn dict_count_kernel_zero_fp_vs_null_overwrites_poisoned_slab_and_carry() {
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let cases: &[(&[KeyColSpec], usize, usize)] = &[
        (&[(0, DataType::Int32, true)], 5, 3),
        (&[(0, DataType::Int64, false)], 6, 4),
        (
            &[(0, DataType::Int64, false), (1, DataType::Int16, false)],
            6,
            4,
        ),
        (
            &[(0, DataType::Int64, false), (1, DataType::Int64, false)],
            7,
            5,
        ),
    ];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    for &(cols, rw, kw) in cases {
        verify_zero_fp_vs_null_poison(cols, rw, kw, &pool);
    }
}
