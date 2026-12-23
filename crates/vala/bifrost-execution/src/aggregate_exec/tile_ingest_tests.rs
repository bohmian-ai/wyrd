//! Differential and poison tests of the fixed-plus-dictionary `COUNT(*)`
//! direct-to-slot emission kernel.

use super::dict_count::{
    DictCountAdmission, DictCountLayout, classify_dict_count_layout,
    push_dict_count_with_fps_for_test,
};
use super::*;
use crate::aggregate_exec::ingest::t1_phase_tests::{
    DictTile, dict_count_differential, dict_count_plan,
};
use arrow::array::{Int16Array, Int64Array};
use std::collections::BTreeMap;
use vortex::encodings::fastlanes::PrimitiveTile;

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
/// direct-emission layouts; valid unsupported descriptors fall through to the
/// general path, malformed descriptors fail before reservation, and unknown
/// codes fail before reserving a destination slot.
///
/// # Panics
/// Panics if any layout classification or unknown-code error differs.
#[test]
fn dict_count_kernel_takes_only_fixed_layouts_and_rejects_unknown_codes() {
    use crate::engine::block_store::BlockStore;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let layout = |fixed: &[(usize, DataType, bool)], count| {
        let plan = dict_count_plan(fixed);
        let schema = plan.fixed_schema().expect("fixed");
        classify_dict_count_layout(&plan, schema, count, 1)
    };
    let (i64_k, i16_k) = ((0, DataType::Int64, false), (1, DataType::Int16, false));
    assert_eq!(
        layout(&[(0, DataType::Int32, true)], 0).expect("narrow packed"),
        DictCountAdmission::Admitted(DictCountLayout::NarrowPacked(63))
    );
    assert_eq!(
        layout(&[(0, DataType::Int64, true)], 0).expect("wide packed 1-col"),
        DictCountAdmission::Admitted(DictCountLayout::WidePacked(63))
    );
    assert_eq!(
        layout(&[i64_k.clone(), i16_k], 0).expect("wide packed 2-col"),
        DictCountAdmission::Admitted(DictCountLayout::WidePacked(63))
    );
    assert_eq!(
        layout(std::slice::from_ref(&i64_k), 0).expect("narrow separate"),
        DictCountAdmission::Admitted(DictCountLayout::NarrowSeparate)
    );
    assert_eq!(
        layout(&[i64_k.clone(), (1, DataType::Int64, false)], 0).expect("wide separate"),
        DictCountAdmission::Admitted(DictCountLayout::WideSeparate)
    );
    assert!(
        layout(&[(0, DataType::Int32, true)], 1).is_err(),
        "count slot pointing to MinCode must be rejected as malformed"
    );
    let mut plan = dict_count_plan(&[i64_k]);
    let schema = plan.fixed_schema().expect("fixed").clone();
    let slots = [SlotKind::Count, SlotKind::MinCode];
    for (sentinel, validity) in [(None, false), (Some(0), true)] {
        plan.record = RecordDesc::try_new(4, 4, &slots, sentinel, validity).expect("desc");
        assert_eq!(
            classify_dict_count_layout(&plan, &schema, 0, 1).expect("unsupported"),
            DictCountAdmission::Unsupported
        );
    }

    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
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
    let mut store = BlockStore::new(
        8,
        plan.record.words(),
        TrackedReservation::new("unknown_code", &pool),
    )
    .expect("store");
    let mut bufs = new_test_bufs(plan.record.words(), &pool);
    let fixed_vals = [7_i32, 7];
    let tile_cols = [TileCol::Primitive(PreparedPrimitiveTile::I32(
        PrimitiveTile {
            values: &fixed_vals,
            validity: TileValidity::AllValid,
        },
    ))];
    let codes = PreparedDictCodeTile {
        codes: &[0, 1],
        validity: TileValidity::AllValid,
    };
    let fps = [[1_u64, 2]];
    let err = {
        let mut sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_dict_count_with_fps_for_test(
            &plan,
            &tile_cols,
            (codes, Some(&fps), 0),
            2,
            &mut bufs,
            &mut sink,
        )
        .expect_err("unknown code")
    };
    assert!(err.to_string().contains("code 1 fingerprint missing"));
    assert_eq!((bufs.hashes, t1.direct_slot_bypass_calls()), (0, 0));
    drop((store, bufs));
    assert_eq!(pool.reserved(), 0);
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
        classify_dict_count_layout(&plan, schema, 0, 1).expect("wide separate"),
        DictCountAdmission::Admitted(DictCountLayout::WideSeparate)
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
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;

    let plan = dict_count_plan(cols);
    let schema = plan.fixed_schema().expect("fixed");
    assert!(matches!(
        classify_dict_count_layout(&plan, schema, 0, 1).expect("layout"),
        DictCountAdmission::Admitted(_)
    ));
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
    let mut bufs = new_test_bufs(rw, pool);
    let (fps, codes, mask) = ([[0_u64, 0]], [0_u32; 4], [true, false, true, false]);
    let (i32_vals, i64_vals, i16_vals) = ([7_i32; 4], [7_i64; 4], [3_i16; 4]);
    let tile_cols: Vec<TileCol<'_>> = cols
        .iter()
        .map(|(_, dt, _)| match dt {
            DataType::Int32 => TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
                values: &i32_vals,
                validity: TileValidity::AllValid,
            })),
            DataType::Int64 => TileCol::Primitive(PreparedPrimitiveTile::I64(PrimitiveTile {
                values: &i64_vals,
                validity: TileValidity::AllValid,
            })),
            DataType::Int16 => TileCol::Primitive(PreparedPrimitiveTile::I16(PrimitiveTile {
                values: &i16_vals,
                validity: TileValidity::AllValid,
            })),
            other => panic!("unexpected test key type {other:?}"),
        })
        .collect();
    let dict_tile = PreparedDictCodeTile {
        codes: &codes,
        validity: TileValidity::Mask(&mask),
    };
    {
        let mut sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_dict_count_with_fps_for_test(
            &plan,
            &tile_cols,
            (dict_tile, Some(&fps), 2),
            4,
            &mut bufs,
            &mut sink,
        )
        .expect("push");
    }
    assert!(bufs.scratch_fixed.is_empty() && bufs.scratch_valid.is_empty());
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
    let recs: Vec<_> = drain_test_store(&store, 8, rw)
        .into_iter()
        .flat_map(|(_, r)| r)
        .collect();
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

/// Opens a prepared dictionary lane for `codes` and `dict` values with
/// `compute_fingerprints` controlling whether a fingerprint table is bound.
///
/// # Panics
///
/// Panics if dictionary array or prepared-lane construction fails.
pub(super) fn open_test_dict_lane(
    codes: &[Option<u32>],
    dict: &[&str],
    fp_keys: crate::storage::dictionary::key::FingerprintKeys,
    compute_fingerprints: bool,
    pool: &Arc<dyn MemoryPool>,
) -> PreparedDictLane {
    use crate::vortex_scan::prepared_lanes::dict::PreparedDictOptions;
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, VarBinViewArray};
    let session = crate::vortex_scan::oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let codes_arr = PrimitiveArray::from_option_iter(codes.iter().copied()).into_array();
    let values_arr = VarBinViewArray::from_iter_str(dict.iter().copied()).into_array();
    let dict_arr = DictArray::try_new(codes_arr, values_arr)
        .expect("dict")
        .into_array();
    let opts = PreparedDictOptions {
        keys: fp_keys,
        compute_fingerprints,
        compute_byte_lengths: false,
        front_coded: false,
        pool: Some(pool),
        cancel: None,
    };
    PreparedDictLane::try_open(&dict_arr, &[], opts, &mut ctx)
        .expect("open")
        .expect("lane")
}

/// Allocates clean [`TileIngestBuffers`] with poison-filled `carry_rec`.
pub(super) fn new_test_bufs(rw: usize, pool: &Arc<dyn MemoryPool>) -> TileIngestBuffers {
    TileIngestBuffers {
        dict_cache: DictValuesCache::new(pool),
        text_reg: WorkerTextRegistry::new(0),
        text_res: FusedReservation::new("mk_text", pool),
        carry_rec: vec![0xCAFE_BABE_DEAD_BEEF_u64; rw],
        carry_key: CarryKey::default(),
        carry_open: false,
        scratch_fixed: Vec::new(),
        scratch_valid: Vec::new(),
        agg_ops: Vec::new(),
        hashes: 0,
        fallback_rows: 0,
        short_runs: false,
        composite: composite::CompositeScratch::default(),
    }
}

/// Drains all partitions `0..parts` from `store` into `(part, records)`.
fn drain_test_store(store: &BlockStore, parts: usize, rw: usize) -> Vec<(u32, Vec<Vec<u64>>)> {
    use crate::engine::owner::PartitionInput as _;
    (0..u32::try_from(parts).expect("p"))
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

/// Verifies malformed runtime tile coverage fails before any `T1` reservation.
fn verify_malformed_tile_coverage_fails_before_reservation(
    base: &EngineAggPlan,
    pool: &Arc<dyn MemoryPool>,
) {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use vortex::array::VortexSessionExecute as _;

    const FIXED_SHORT: [i32; 2] = [1, 2];
    const FIXED_OK: [i32; 4] = [1, 2, 3, 4];
    const CODES_SHORT: [u32; 2] = [0, 0];
    const CODES_OK: [u32; 4] = [0; 4];
    const MASK_SHORT: [bool; 2] = [true, false];

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let lane = open_test_dict_lane(&[Some(0); 4], &["a"], base.fp_keys, true, pool);
    let mut storage = vec![0xDEAD_u64; (64 << 10) / 8];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &base.record, t1_plan).expect("t1");
    let mut store = BlockStore::new(8, base.record.words(), TrackedReservation::new("t01", pool))
        .expect("store");
    let prim = |vals: &'static [i32]| {
        TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
            values: vals,
            validity: TileValidity::AllValid,
        }))
    };
    let dict = |codes: &'static [u32], validity: TileValidity<'static>| TileCol::Dict {
        tile: PreparedDictCodeTile { codes, validity },
        lane: &lane,
        part_id: 0,
        extrema_part_id: None,
    };
    let cases = [
        (
            [prim(&FIXED_SHORT), dict(&CODES_OK, TileValidity::AllValid)],
            4,
            base.record.words(),
        ),
        (
            [prim(&FIXED_OK), dict(&CODES_SHORT, TileValidity::AllValid)],
            4,
            base.record.words(),
        ),
        (
            [
                prim(&FIXED_OK),
                dict(&CODES_OK, TileValidity::Mask(&MASK_SHORT)),
            ],
            4,
            base.record.words(),
        ),
        (
            [prim(&FIXED_OK), dict(&CODES_OK, TileValidity::AllValid)],
            4,
            base.record.words() - 1,
        ),
        (
            [prim(&FIXED_OK), dict(&CODES_OK, TileValidity::AllValid)],
            TILE_ROWS + 1,
            base.record.words(),
        ),
    ];
    for (cols, len, carry_w) in cases {
        let mut bufs = new_test_bufs(carry_w, pool);
        let sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        let res = push_decoded_tile_fast(
            base,
            &[AggKind::CountStar],
            &cols,
            len,
            &mut bufs,
            &mut ctx,
            sink,
        );
        assert!(
            res.is_err(),
            "expected malformed error len={len} carry_w={carry_w}"
        );
        assert_eq!((bufs.hashes, bufs.carry_open), (0, false));
    }
    assert_eq!(
        (t1.direct_slot_bypass_calls(), t1.appender_records()),
        (0, 0)
    );
    drop((store, lane));
}

/// T01: All four layouts are admitted; valid unsupported descriptors fall
/// through; malformed schemas, overlapping packed bits, bad slot indices, and
/// short slice coverage fail before any `T1` reservation or mutation.
///
/// # Panics
///
/// Panics if any admission or malformed-descriptor check diverges.
#[test]
fn mixed_count_layout_admission() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let base = dict_count_plan(&[(0, DataType::Int32, true)]);
    let base_schema = base.fixed_schema().expect("schema");

    let mut bad_total = base_schema.clone();
    bad_total.total_bits = 0;
    assert!(classify_dict_count_layout(&base, &bad_total, 0, 1).is_err());
    bad_total.total_bits = 129;
    assert!(classify_dict_count_layout(&base, &bad_total, 0, 1).is_err());

    let mut bad_col = base_schema.clone();
    bad_col.cols[0].bit_width = 0;
    assert!(classify_dict_count_layout(&base, &bad_col, 0, 1).is_err());
    bad_col.cols[0].bit_width = 8;
    assert!(classify_dict_count_layout(&base, &bad_col, 0, 1).is_err());
    bad_col.cols[0].bit_width = 65;
    assert!(classify_dict_count_layout(&base, &bad_col, 0, 1).is_err());

    let mut bad_null = base_schema.clone();
    bad_null.cols[0].null_bit = None;
    assert!(classify_dict_count_layout(&base, &bad_null, 0, 1).is_err());

    let mut overlap_packed = base_schema.clone();
    overlap_packed.total_bits = 64;
    overlap_packed.cols[0].bit_offset = 32;
    overlap_packed.cols[0].bit_width = 32;
    assert!(classify_dict_count_layout(&base, &overlap_packed, 0, 1).is_err());

    let mut null_side = base_schema.clone();
    null_side.single_col_null_side = true;
    assert_eq!(
        classify_dict_count_layout(&base, &null_side, 0, 1).expect("null_side"),
        DictCountAdmission::Unsupported
    );
    let mut float_schema = base_schema.clone();
    float_schema.cols[0].data_type = DataType::Float64;
    assert_eq!(
        classify_dict_count_layout(&base, &float_schema, 0, 1).expect("float"),
        DictCountAdmission::Unsupported
    );

    let mut short_kw = dict_count_plan(&[(0, DataType::Int32, true)]);
    short_kw.record.key_words = 0;
    assert!(classify_dict_count_layout(&short_kw, base_schema, 0, 1).is_err());

    verify_malformed_tile_coverage_fails_before_reservation(&base, &pool);
    verify_missing_projection_and_slots_fail_before_reservation(&base, &pool);
    let lane = open_test_dict_lane(&[Some(0); 2], &["a"], base.fp_keys, true, &pool);
    let vals = [1_i32, 2];
    let cols = mk_i32_dict_cols(&vals, &[0, 0], &lane);
    super::dict_count::verify_structural_record_desc_validation(&base, &cols, &pool);
    drop(lane);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies out-of-bounds `str_proj_col` and missing `agg_slot_indices` /
/// `str_rep_slot_idx` return `Err(Internal)` before mutating `T1`.
fn verify_missing_projection_and_slots_fail_before_reservation(
    base: &EngineAggPlan,
    pool: &Arc<dyn MemoryPool>,
) {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use vortex::array::VortexSessionExecute as _;

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let lane = open_test_dict_lane(&[Some(0); 2], &["a"], base.fp_keys, true, pool);
    let vals = [1_i32, 2];
    let cols = mk_i32_dict_cols(&vals, &[0, 0], &lane);
    let mut bad_proj = dict_count_plan(&[(0, DataType::Int32, true)]);
    bad_proj.str_proj_col = Some(9);
    let mut bad_agg = dict_count_plan(&[(0, DataType::Int32, true)]);
    bad_agg.agg_slot_indices.clear();
    let mut bad_rep = dict_count_plan(&[(0, DataType::Int32, true)]);
    bad_rep.str_rep_slot_idx = None;
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    for bad in [&bad_proj, &bad_agg, &bad_rep] {
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &bad.record, t1_plan).expect("t1");
        let mut store = BlockStore::new(
            8,
            bad.record.words(),
            TrackedReservation::new("bad_m", pool),
        )
        .expect("store");
        let mut bufs = new_test_bufs(bad.record.words(), pool);
        let res = push_decoded_tile_fast(
            bad,
            &[AggKind::CountStar],
            &cols,
            2,
            &mut bufs,
            &mut ctx,
            TileSink {
                t1: t1.writer(None),
                store: &mut store,
            },
        );
        assert!(matches!(res, Err(DataFusionError::Internal(_))), "{res:?}");
        assert_eq!((bufs.hashes, t1.direct_slot_bypass_calls()), (0, 0));
    }
    drop(lane);
}

/// T02: Q14 narrow signed integer + dictionary differential across exact tile
/// boundary lengths (`0, 1, 2, 15, 16, 17, 31, 32, 33, TILE_ROWS-1, TILE_ROWS`),
/// `NULL`s, empty strings, and negative/`MIN` integer keys.
///
/// # Panics
///
/// Panics if any differential check or dispatch counter fails.
#[test]
fn mixed_count_q14_filtered_differential() {
    use super::dict_count::mixed_count_local_counters_for_test;
    let plan = dict_count_plan(&[(0, DataType::Int16, true)]);
    let dict = vec!["", "search", "query", "search"];
    for n in [
        0_usize,
        1,
        2,
        15,
        16,
        17,
        31,
        32,
        33,
        TILE_ROWS - 1,
        TILE_ROWS,
    ] {
        let rows: Vec<_> = (0..n)
            .map(|r| {
                let k = match r % 7 {
                    0 => None,
                    1 => Some(i64::from(i16::MIN)),
                    2 => Some(i64::from(i16::MAX)),
                    _ => Some(i64::try_from(r % 11).expect("k") - 5),
                };
                let s = match r % 5 {
                    0 => None,
                    1 => Some(0_u32),
                    _ => Some(u32::try_from(1 + (r % 3)).expect("c")),
                };
                (k, s)
            })
            .collect();
        let tile = single_key_tile(&rows, dict.clone(), &DataType::Int16);
        let before = mixed_count_local_counters_for_test();
        let (groups, _) = dict_count_differential(&plan, &[tile]);
        assert_eq!(groups.values().map(|g| g.0).sum::<u64>(), n as u64);
        if n > 0 {
            let cnt = mixed_count_local_counters_for_test().delta_since(before);
            assert!(cnt.narrow_packed_tiles > 0, "n={n} {cnt:?}");
        }
    }
}

/// T03: Q16 full-width signed `Int64` (`i64::MIN`, `-1`, `0`, `i64::MAX`) both
/// non-null (`NarrowSeparate`) and nullable (`WidePacked(63)`, straddling bit 64).
///
/// # Panics
///
/// Panics if differential parity or layout dispatch fails.
#[test]
fn mixed_count_q16_user_phrase_differential() {
    use super::dict_count::mixed_count_local_counters_for_test;
    let dict = vec!["", "one", "two", "one"];
    for (nullable, expect_wide) in [(false, false), (true, true)] {
        let plan = dict_count_plan(&[(0, DataType::Int64, nullable)]);
        let rows: Vec<_> = (0..300_usize)
            .map(|r| {
                let k = match r % 8 {
                    0 if nullable => None,
                    0 => Some(0_i64),
                    1 => Some(i64::MIN),
                    2 => Some(i64::MAX),
                    3 => Some(-1_i64),
                    _ => Some(i64::try_from(r / 4).expect("k") - 20),
                };
                let s = (r % 6 != 0).then(|| u32::try_from(r % 4).expect("c"));
                (k, s)
            })
            .collect();
        let before = mixed_count_local_counters_for_test();
        let tile = single_key_tile(&rows, dict.clone(), &DataType::Int64);
        let (groups, _) = dict_count_differential(&plan, &[tile]);
        assert_eq!(groups.values().map(|g| g.0).sum::<u64>(), 300);
        let cnt = mixed_count_local_counters_for_test().delta_since(before);
        if expect_wide {
            assert!(cnt.wide_packed_tiles > 0, "{cnt:?}");
        } else {
            assert!(cnt.narrow_separate_tiles > 0, "{cnt:?}");
        }
    }
    verify_high_null_bit_on_low_and_straddle_placements();
}

/// Regression test for B3: verifies `null_bit >= 64` on `ColPlacement::Low`
/// (`bit_offset = 0, bit_width = 64, null_bit = Some(64)`) and on
/// `ColPlacement::Straddle` (`bit_offset = 1, bit_width = 64, null_bit = Some(65)`)
/// preserves `n_hi` so valid `Some(0_i64)` never collapses with SQL `NULL`.
fn verify_high_null_bit_on_low_and_straddle_placements() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    for (bit_offset, null_bit) in [(0_u8, 64_u8), (1_u8, 65_u8)] {
        let mut plan = dict_count_plan(&[(0, DataType::Int64, true)]);
        if let crate::aggregate_exec::key_layout::KeyLayout::FixedPlusStr(ref mut s) = plan.layout {
            s.fixed_schema.cols[0].bit_offset = bit_offset;
            s.fixed_schema.cols[0].null_bit = Some(null_bit);
            s.fixed_schema.total_bits = u16::from(null_bit) + 1;
        }
        let lane = open_test_dict_lane(&[Some(0); 2], &["a"], plan.fp_keys, true, &pool);
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
        let mut store =
            BlockStore::new(8, plan.record.words(), TrackedReservation::new("b3", &pool))
                .expect("store");
        let mut bufs = new_test_bufs(plan.record.words(), &pool);
        let vals = [0_i64, 0_i64];
        let mask = [true, false];
        let cols = [
            TileCol::Primitive(PreparedPrimitiveTile::I64(PrimitiveTile {
                values: &vals,
                validity: TileValidity::Mask(&mask),
            })),
            TileCol::Dict {
                tile: PreparedDictCodeTile {
                    codes: &[0, 0],
                    validity: TileValidity::AllValid,
                },
                lane: &lane,
                part_id: 0,
                extrema_part_id: None,
            },
        ];
        push_decoded_tile_fast(
            &plan,
            &[AggKind::CountStar],
            &cols,
            2,
            &mut bufs,
            &mut ctx,
            TileSink {
                t1: t1.writer(None),
                store: &mut store,
            },
        )
        .expect("push");
        assert_eq!(
            bufs.hashes, 1,
            "Some(0) and NULL must stay distinct (bit_offset={bit_offset}, null_bit={null_bit})"
        );
        drop((store, bufs, lane));
    }
    assert_eq!(pool.reserved(), 0);
}

/// T04: Q18 composite integer keys (`Int64` + `Int32` minute `0..=59`, plus
/// straddling-bit-64 `Int32` + `Int64`, plus `RunEnd` and `Constant` fixed lanes).
///
/// # Panics
///
/// Panics if composite key bit-packing or differential parity diverges.
#[test]
fn mixed_count_q18_minute_differential() {
    use super::dict_count::mixed_count_local_counters_for_test;
    use crate::aggregate_exec::ingest::t1_phase_tests::ingest_tiles_partitioned;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use arrow::array::Int32Array;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    // Straddling bit 64: col0 = nullable Int32 (33 bits), col1 = Int64 (64 bits, offset 33..97).
    let plan = dict_count_plan(&[(0, DataType::Int32, true), (1, DataType::Int64, false)]);
    assert_eq!((plan.record.key_words, plan.record.words()), (4, 6));
    let n = 120_usize;
    let c0 = Int32Array::from_iter((0..n).map(|r| {
        (r % 5 != 0).then(|| {
            if r % 11 == 0 {
                i32::MIN
            } else {
                i32::try_from(r / 3).expect("c0") - 10
            }
        })
    }));
    let c1 = Int64Array::from_iter_values((0..n).map(|r| {
        if r % 7 == 0 {
            i64::MIN
        } else {
            i64::try_from(r % 60).expect("min")
        }
    }));
    let tile = DictTile {
        fixed: vec![Arc::new(c0) as ArrayRef, Arc::new(c1)],
        dict: vec!["", "m0", "m59"],
        codes: (0..n)
            .map(|r| (r % 9 != 0).then_some(u32::try_from(r % 3).expect("c")))
            .collect(),
    };
    let before = mixed_count_local_counters_for_test();
    let (groups, _) = dict_count_differential(&plan, &[tile]);
    assert_eq!(groups.values().map(|g| g.0).sum::<u64>(), n as u64);
    assert!(
        mixed_count_local_counters_for_test()
            .delta_since(before)
            .wide_packed_tiles
            > 0
    );

    // RunEnd + Constant fixed lanes directly through push_decoded_tile_fast.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let plan_rc = dict_count_plan(&[(0, DataType::Int64, false), (1, DataType::Int16, true)]);
    let codes_in: Vec<Option<u32>> = (0..40_usize)
        .map(|r| (r % 4 != 0).then_some(u32::try_from(r % 2).expect("c")))
        .collect();
    let lane = open_test_dict_lane(&codes_in, &["a", "b"], plan_rc.fp_keys, true, &pool);
    let mut st = PreparedLaneStorage::new_unpooled();
    let dict_tile = lane.decode_codes_tile(0..40, &mut st).expect("codes");
    let re_bits: Vec<u64> = (0..40_u64).map(|r| (r / 8).wrapping_sub(2)).collect();
    let re_valid = [true; 40];
    let const_val = Scalar::from(59_i16);
    let anc_valid: Vec<bool> = (0..40).map(|r| r % 5 != 0).collect();
    let one = Scalar::from(1_i64);
    let all_true = [true; 40];
    let cols = vec![
        TileCol::RunEnd {
            bits: &re_bits,
            valid: &re_valid,
            ptype: PType::I64,
        },
        TileCol::Constant {
            scalar: &const_val,
            ancestor_valid: &anc_valid,
        },
        TileCol::Dict {
            tile: dict_tile,
            lane: &lane,
            part_id: 0,
            extrema_part_id: None,
        },
        TileCol::Constant {
            scalar: &one,
            ancestor_valid: &all_true,
        },
    ];
    let gen_aggs = [AggKind::Count {
        proj_col: 3,
        input_type: DataType::Int64,
    }];
    let general = ingest_tiles_partitioned(
        (&plan_rc, &gen_aggs),
        &[(cols.clone(), 40)],
        (None, true),
        &pool,
    );
    let spec = ingest_tiles_partitioned(
        (&plan_rc, &[AggKind::CountStar]),
        &[(cols, 40)],
        (None, true),
        &pool,
    );
    assert_eq!(spec.parts, general.parts);
    assert_eq!(spec.hashes, general.hashes);
    assert_eq!(spec.carries, general.carries);
    drop((st, lane));
    assert_eq!(pool.reserved(), 0);
}

/// Checks one `(cols_spec, kw)` layout across all `0..=kw` route prefixes in
/// both held and bypass modes against the general tile producer.
fn verify_layout_all_routes(cols_spec: &[KeyColSpec], kw: usize, pool: &Arc<dyn MemoryPool>) {
    use crate::aggregate_exec::ingest::t1_phase_tests::ingest_tiles_partitioned;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;

    let n = 48_usize;
    let i32_v: Vec<i32> = (0..n)
        .map(|r| i32::try_from(r / 2).expect("i32") - 10)
        .collect();
    let i64_a: Vec<i64> = (0..n)
        .map(|r| i64::try_from(r / 2).expect("a") * 17 - 100)
        .collect();
    let i64_b: Vec<i64> = (0..n)
        .map(|r| i64::try_from(r % 5).expect("b") - 2)
        .collect();
    let i16_v: Vec<i16> = (0..n)
        .map(|r| i16::try_from(r % 60).expect("i16"))
        .collect();
    let codes_in: Vec<Option<u32>> = (0..n)
        .map(|r| (r % 7 != 0).then_some(u32::try_from(r % 3).expect("c")))
        .collect();
    let (one, all_true) = (Scalar::from(1_i64), [true; 48]);
    let base_plan = dict_count_plan(cols_spec);
    let lane = open_test_dict_lane(&codes_in, &["", "x", "y"], base_plan.fp_keys, true, pool);
    let mut st = PreparedLaneStorage::new_unpooled();
    let dt = lane.decode_codes_tile(0..n, &mut st).expect("codes");
    let mut tile_cols: Vec<_> = cols_spec
        .iter()
        .enumerate()
        .map(|(i, (_, ty, _))| match ty {
            DataType::Int32 => TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
                values: &i32_v,
                validity: TileValidity::AllValid,
            })),
            DataType::Int16 => TileCol::Primitive(PreparedPrimitiveTile::I16(PrimitiveTile {
                values: &i16_v,
                validity: TileValidity::AllValid,
            })),
            DataType::Int64 => TileCol::Primitive(PreparedPrimitiveTile::I64(PrimitiveTile {
                values: if i == 0 { &i64_a } else { &i64_b },
                validity: TileValidity::AllValid,
            })),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    tile_cols.push(TileCol::Dict {
        tile: dt,
        lane: &lane,
        part_id: 0,
        extrema_part_id: None,
    });
    let const_col = tile_cols.len();
    tile_cols.push(TileCol::Constant {
        scalar: &one,
        ancestor_valid: &all_true,
    });
    let gen_aggs = [AggKind::Count {
        proj_col: const_col,
        input_type: DataType::Int64,
    }];
    for route_words in 0..=kw {
        let mut plan = dict_count_plan(cols_spec);
        plan.record = RecordDesc::try_new(
            kw,
            route_words,
            &[SlotKind::Count, SlotKind::MinCode],
            Some(0),
            false,
        )
        .expect("desc");
        for bypass in [false, true] {
            let general = ingest_tiles_partitioned(
                (&plan, &gen_aggs),
                &[(tile_cols.clone(), n)],
                (None, bypass),
                pool,
            );
            let spec = ingest_tiles_partitioned(
                (&plan, &[AggKind::CountStar]),
                &[(tile_cols.clone(), n)],
                (None, bypass),
                pool,
            );
            assert_eq!(
                spec.parts, general.parts,
                "kw={kw} route={route_words} bypass={bypass}"
            );
            assert_eq!(
                spec.hashes, general.hashes,
                "kw={kw} route={route_words} bypass={bypass}"
            );
            assert_eq!(spec.carries, general.carries);
            if bypass {
                assert_eq!(
                    (spec.direct_slot_bypass_calls, spec.fixed_push_calls),
                    (spec.hashes, 0)
                );
            }
        }
    }
}

/// T05: All four layouts (`NarrowPacked`, `NarrowSeparate`, `WidePacked`,
/// `WideSeparate`), both held and bypass routes, and all admitted route
/// prefixes (`0..=KW`) match the general producer partition-by-partition.
///
/// # Panics
///
/// Panics if any layout, route mode, or route prefix diverges.
#[test]
fn mixed_count_all_layouts_all_routes() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let cases: &[(&[KeyColSpec], usize)] = &[
        (&[(0, DataType::Int32, true)], 3),
        (&[(0, DataType::Int64, false)], 4),
        (
            &[(0, DataType::Int64, false), (1, DataType::Int16, false)],
            4,
        ),
        (
            &[(0, DataType::Int64, false), (1, DataType::Int64, false)],
            5,
        ),
    ];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    for &(cols_spec, kw) in cases {
        verify_layout_all_routes(cols_spec, kw, &pool);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Named row-pattern case `(name, rows, expected_total_runs)` for T06.
type RunPatternCase = (&'static str, Vec<(Option<i64>, Option<u32>)>, usize);

/// T06: Exact closed-run counts for all-equal (`1`), all-unique (`N`),
/// alternating (`N`), consecutive pairs (`ceil(N/2)`), runs of seven
/// (`ceil(N/7)`), and multi-tile identical keys (`1`).
///
/// # Panics
///
/// Panics if closed-run counts before or after carry closure diverge.
#[test]
fn mixed_count_repeated_and_singleton_runs() {
    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let n = 65_usize;
    let dict = vec!["a", "b", "c"];
    let to_i64 = |v: usize| i64::try_from(v).expect("i64");
    let cases: &[RunPatternCase] = &[
        ("all_equal", vec![(Some(5), Some(0)); n], 1),
        (
            "all_unique",
            (0..n).map(|r| (Some(to_i64(r)), Some(0))).collect(),
            n,
        ),
        (
            "alternating",
            (0..n).map(|r| (Some(to_i64(r % 2)), Some(0))).collect(),
            n,
        ),
        (
            "pairs",
            (0..n).map(|r| (Some(to_i64(r / 2)), Some(0))).collect(),
            n.div_ceil(2),
        ),
        (
            "runs_of_7",
            (0..n).map(|r| (Some(to_i64(r / 7)), Some(0))).collect(),
            n.div_ceil(7),
        ),
    ];
    for (name, rows, want_total_runs) in cases {
        let tile = single_key_tile(rows, dict.clone(), &DataType::Int32);
        let (_, pre_close_pushes) = dict_count_differential(&plan, &[tile]);
        assert_eq!(
            pre_close_pushes + 1,
            *want_total_runs,
            "pattern={name} pre_close={pre_close_pushes}"
        );
    }
    let full = single_key_tile(
        &vec![(Some(42), Some(0)); TILE_ROWS],
        dict,
        &DataType::Int32,
    );
    let (_, pushes) = dict_count_differential(&plan, &[full.clone(), full]);
    assert_eq!(
        pushes, 0,
        "identical keys across multiple tiles stay one open carry"
    );
}

/// T07: Equal keys across adjacent tiles (with empty intervening tile) merge
/// into one run; equal keys across separate windows close separately; carry
/// interchanges cleanly with the general producer.
///
/// # Panics
///
/// Panics if cross-tile or cross-window carry boundaries diverge.
#[test]
fn mixed_count_cross_tile_window_carry() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let lane = open_test_dict_lane(&[Some(0); 8], &["same"], plan.fp_keys, true, &pool);
    let mut st = PreparedLaneStorage::new_unpooled();
    let dt = lane.decode_codes_tile(0..8, &mut st).expect("codes");
    let vals = [7_i32; 8];
    let cols = [
        TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
            values: &vals,
            validity: TileValidity::AllValid,
        })),
        TileCol::Dict {
            tile: dt,
            lane: &lane,
            part_id: 0,
            extrema_part_id: None,
        },
    ];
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
    let mut store = BlockStore::new(
        8,
        plan.record.words(),
        TrackedReservation::new("t07", &pool),
    )
    .expect("store");
    let mut bufs = new_test_bufs(plan.record.words(), &pool);
    // Window 1: two non-empty tiles separated by an empty tile -> 1 carry of count 16.
    for len in [8_usize, 0, 8] {
        let sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_decoded_tile_fast(
            &plan,
            &[AggKind::CountStar],
            &cols,
            len,
            &mut bufs,
            &mut ctx,
            sink,
        )
        .expect("window1");
    }
    assert!(bufs.carry_open && bufs.hashes == 0);
    assert_eq!(bufs.carry_rec[plan.record.key_words], 16);
    // Close window 1 carry via production `close_open_carry`.
    close_open_carry(&plan, &mut bufs, None, &mut t1, &mut store).expect("close w1");
    assert!(!bufs.carry_open && bufs.hashes == 1);
    // Window 2: same key -> separate producer run of count 8.
    {
        let sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_decoded_tile_fast(
            &plan,
            &[AggKind::CountStar],
            &cols,
            8,
            &mut bufs,
            &mut ctx,
            sink,
        )
        .expect("window2");
    }
    assert!(bufs.carry_open && bufs.carry_rec[plan.record.key_words] == 8);
    close_open_carry(&plan, &mut bufs, None, &mut t1, &mut store).expect("close w2");
    assert!(!bufs.carry_open && bufs.hashes == 2);
    t1.flush_and_drain(&mut store).expect("drain");
    let recs: Vec<_> = drain_test_store(&store, 8, plan.record.words())
        .into_iter()
        .flat_map(|(_, r)| r)
        .collect();
    assert_eq!(recs.len(), 2);
    let counts: Vec<u64> = recs.iter().map(|r| r[plan.record.key_words]).collect();
    assert_eq!(counts, vec![16, 8]);
    drop((store, bufs, st, lane));
    assert_eq!(pool.reserved(), 0);
}

/// T08: Aliased dictionary entries across codes and parts merge with minimum
/// representative, while the same numeric code in different parts with
/// different strings never merges.
///
/// # Panics
///
/// Panics if alias merging, representative minimization, or cross-part separation fails.
#[test]
fn mixed_count_dictionary_aliases_and_min_rep() {
    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let t0 = single_key_tile(
        &[(Some(1), Some(2)), (Some(1), Some(0)), (Some(1), Some(1))],
        vec!["alpha", "beta", "alpha"],
        &DataType::Int32,
    );
    // Part 1 reuses code 1 for "alpha" and code 0 for "gamma" (different from part 0's code 0!).
    let t1 = single_key_tile(
        &[(Some(1), Some(1)), (Some(1), Some(0))],
        vec!["gamma", "alpha"],
        &DataType::Int32,
    );
    let (groups, pushes) = dict_count_differential(&plan, &[t0, t1]);
    assert_eq!(pushes, 3);
    assert_eq!(groups.len(), 3);
    let want_alpha = (3_u64, CodeRepresentative::new(0, 0).word());
    let want_beta = (1_u64, CodeRepresentative::new(0, 1).word());
    let want_gamma = (1_u64, CodeRepresentative::new(1, 0).word());
    let mut got: Vec<_> = groups.into_values().collect();
    got.sort_unstable();
    let mut want = vec![want_alpha, want_beta, want_gamma];
    want.sort_unstable();
    assert_eq!(got, want);
}

/// T09: Valid `[0, 0]` fingerprint stays distinct from `NULL` across all four
/// layouts under `AllValid`, `AllNull`, and `Mask`, overwriting every word of
/// reserved slots while leaving unreserved poisoned storage untouched.
///
/// # Panics
///
/// Panics if zero fingerprint collides with `NULL` or poison leaks/disturbs neighbors.
#[test]
fn mixed_count_zero_fingerprint_null_poison() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let plan = dict_count_plan(&[(0, DataType::Int32, true)]);
    let (rw, kw) = (plan.record.words(), plan.record.key_words);
    let poison = 0xDEAD_BEEF_CAFE_BABE_u64;
    let mut storage = vec![poison; (64 << 10) / 8];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
    let mut store = BlockStore::new(8, rw, TrackedReservation::new("t09", &pool)).expect("store");
    let mut bufs = new_test_bufs(rw, &pool);
    let vals = [1_i32, 1, 2, 2];
    let cols = [TileCol::Primitive(PreparedPrimitiveTile::I32(
        PrimitiveTile {
            values: &vals,
            validity: TileValidity::AllValid,
        },
    ))];
    let fps = [[0_u64, 0]];
    // AllNull succeeds even with fps = None and leaves zero poison in carry.
    {
        let mut sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_dict_count_with_fps_for_test(
            &plan,
            &cols,
            (
                PreparedDictCodeTile {
                    codes: &[99, 99, 99, 99],
                    validity: TileValidity::AllNull,
                },
                None,
                0,
            ),
            4,
            &mut bufs,
            &mut sink,
        )
        .expect("all_null");
    }
    assert!(bufs.carry_open && plan.string_is_null(&bufs.carry_rec));
    assert!(!bufs.carry_rec.contains(&poison));
    // Now AllValid with [0, 0] fingerprint must NOT merge with NULL carry!
    {
        let mut sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_dict_count_with_fps_for_test(
            &plan,
            &cols,
            (
                PreparedDictCodeTile {
                    codes: &[0, 0, 0, 0],
                    validity: TileValidity::AllValid,
                },
                Some(&fps),
                1,
            ),
            4,
            &mut bufs,
            &mut sink,
        )
        .expect("all_valid_zero_fp");
    }
    assert!(bufs.carry_open && !plan.string_is_null(&bufs.carry_rec));
    assert_eq!(bufs.carry_rec[kw], 2);
    assert_eq!(bufs.carry_rec[kw + 1], CodeRepresentative::new(1, 0).word());
    drop((store, bufs));
    assert_eq!(pool.reserved(), 0);
}

/// Runs one single-column `Int32` + dictionary tile through
/// `push_decoded_tile_fast`, returning `(result, accepted_hashes)`.
fn push_prefetch_case(
    plan: &EngineAggPlan,
    codes: &[u32],
    validity: TileValidity<'_>,
    lane: &PreparedDictLane,
    aggs: &[AggKind],
    pool: &Arc<dyn MemoryPool>,
) -> (DataFusionResult<()>, usize) {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use vortex::array::VortexSessionExecute as _;

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let n = codes.len();
    let vals: Vec<i32> = (0..n).map(|r| i32::try_from(r).expect("r")).collect();
    let (one, anc) = (Scalar::from(1_i64), vec![true; n]);
    let cols = [
        TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
            values: &vals,
            validity: TileValidity::AllValid,
        })),
        TileCol::Dict {
            tile: PreparedDictCodeTile { codes, validity },
            lane,
            part_id: 0,
            extrema_part_id: None,
        },
        TileCol::Constant {
            scalar: &one,
            ancestor_valid: &anc,
        },
    ];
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
    let mut store = BlockStore::new(8, plan.record.words(), TrackedReservation::new("t10", pool))
        .expect("store");
    let mut bufs = new_test_bufs(plan.record.words(), pool);
    let res = {
        let sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_decoded_tile_fast(plan, aggs, &cols, n, &mut bufs, &mut ctx, sink)
    };
    (res, bufs.hashes)
}

/// T10: Prefetch lookahead stays checked and harmless for out-of-bounds future
/// codes (including exactly 16 rows ahead, `code == len`, `u32::MAX`, and
/// invalid codes in null rows); absent/empty fingerprint tables fail at the
/// exact demand row matching the general producer.
///
/// # Panics
///
/// Panics if prefetch faults, fails early, or changes demand-error order.
/// Verifies an empty fingerprint slice `Some(&[])` fails before reservation.
fn verify_empty_fps_fails_before_reservation(plan: &EngineAggPlan, pool: &Arc<dyn MemoryPool>) {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;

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
    let mut store = BlockStore::new(
        8,
        plan.record.words(),
        TrackedReservation::new("t10e", pool),
    )
    .expect("store");
    let mut bufs = new_test_bufs(plan.record.words(), pool);
    let v0 = [1_i32, 2];
    let err = {
        let mut sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_dict_count_with_fps_for_test(
            plan,
            &[TileCol::Primitive(PreparedPrimitiveTile::I32(
                PrimitiveTile {
                    values: &v0,
                    validity: TileValidity::AllValid,
                },
            ))],
            (
                PreparedDictCodeTile {
                    codes: &[0, 0],
                    validity: TileValidity::AllValid,
                },
                Some(&[]),
                0,
            ),
            2,
            &mut bufs,
            &mut sink,
        )
        .expect_err("empty fps")
    };
    assert!(err.to_string().contains("dict code 0 fingerprint missing"));
    assert_eq!((bufs.hashes, t1.direct_slot_bypass_calls()), (0, 0));
}

#[test]
fn mixed_count_prefetch_bounds_and_errors() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let lane_ok = open_test_dict_lane(&[Some(0), Some(1)], &["a", "b"], plan.fp_keys, true, &pool);
    let lane_nofp =
        open_test_dict_lane(&[Some(0), Some(1)], &["a", "b"], plan.fp_keys, false, &pool);
    assert!(lane_nofp.binding().fingerprints_slice().is_none());
    let gen_aggs = [AggKind::Count {
        proj_col: 2,
        input_type: DataType::Int64,
    }];
    for bad_code in [2_u32, u32::MAX] {
        let mut codes = vec![0_u32; 20];
        (codes[1], codes[16]) = (1, bad_code);
        let (r_spec, h_spec) = push_prefetch_case(
            &plan,
            &codes,
            TileValidity::AllValid,
            &lane_ok,
            &[AggKind::CountStar],
            &pool,
        );
        let (r_gen, h_gen) = push_prefetch_case(
            &plan,
            &codes,
            TileValidity::AllValid,
            &lane_ok,
            &gen_aggs,
            &pool,
        );
        let e_spec = r_spec.expect_err("spec malformed").to_string();
        assert!(e_spec.contains(&format!("dict code {bad_code} fingerprint missing")));
        assert_eq!(
            (e_spec, h_spec),
            (r_gen.expect_err("gen").to_string(), h_gen)
        );
        assert_eq!(h_spec, 15);
    }
    let (mut codes_null, mut mask_null) = (vec![0_u32; 20], vec![true; 20]);
    (codes_null[0], mask_null[0], codes_null[16], mask_null[16]) =
        (u32::MAX, false, u32::MAX, false);
    let (r_ok, h_ok) = push_prefetch_case(
        &plan,
        &codes_null,
        TileValidity::Mask(&mask_null),
        &lane_ok,
        &[AggKind::CountStar],
        &pool,
    );
    assert!(r_ok.is_ok() && h_ok == 19);

    let (r_an, h_an) = push_prefetch_case(
        &plan,
        &[u32::MAX; 8],
        TileValidity::AllNull,
        &lane_nofp,
        &[AggKind::CountStar],
        &pool,
    );
    assert!(r_an.is_ok() && h_an == 7);
    let (r_mf, h_mf) = push_prefetch_case(
        &plan,
        &[u32::MAX; 8],
        TileValidity::Mask(&[false; 8]),
        &lane_nofp,
        &[AggKind::CountStar],
        &pool,
    );
    assert!(r_mf.is_ok() && h_mf == 7);
    let mut mask_v5 = [false; 8];
    mask_v5[5] = true;
    let (r_v5, h_v5) = push_prefetch_case(
        &plan,
        &[0, 1, 2, 3, 4, 77, 6, 7],
        TileValidity::Mask(&mask_v5),
        &lane_nofp,
        &[AggKind::CountStar],
        &pool,
    );
    assert!(
        r_v5.expect_err("missing fp")
            .to_string()
            .contains("dict code 77 fingerprint missing")
    );
    assert_eq!(h_v5, 4);

    verify_empty_fps_fails_before_reservation(&plan, &pool);
    drop((lane_ok, lane_nofp));
    assert_eq!(pool.reserved(), 0);
}

/// T11: Exact block-boundary and full-pool rollover counts (`B-1`, `B`, `B+1`,
/// `P*B`, `P*B+1`) through `push_decoded_tile_fast` over poison-filled storage
/// preserve exact records, ordering, and cursor/count invariants.
///
/// # Panics
/// Collects `count` distinct `Int32` values whose `[v, fp[0], fp[1]]` key
/// routes to partition `0` under `pbits`.
fn collect_part0_i32_keys(fp: [u64; 2], pbits: u8, count: usize) -> Vec<i32> {
    use crate::storage::dictionary::key::KeyHash;
    let mut vals = Vec::with_capacity(count);
    for cand in 0_i32.. {
        let key = [u64::from(cand.cast_unsigned()), fp[0], fp[1]];
        if KeyHash::of(&key).partition(u32::from(pbits)) == 0 {
            vals.push(cand);
            if vals.len() == count {
                break;
            }
        }
    }
    vals
}

/// T11: Exact block-rollover boundaries (`B-1`, `B`, `B+1`, `P*B`, `P*B+1`)
/// preserve exact ordered partition contents, block rollover transitions, zero
/// duplicates/losses, and overwrite poisoned backing storage cleanly.
///
/// # Panics
///
/// Panics if any rollover count loses/duplicates/reorders records or leaves poison.
#[test]
fn mixed_count_rollover_exactly_once() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let rw = plan.record.words();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut probe = vec![0_u64; (64 << 10) / 8];
    let geo = T1::try_open(&mut probe, &plan.record, t1_plan)
        .expect("geo")
        .geometry();
    let (b, p, nparts) = (geo.block_recs, geo.nblocks, geo.parts);
    let lane = open_test_dict_lane(&[Some(0)], &["k"], plan.fp_keys, true, &pool);
    let fp = lane.binding().fingerprints_slice().expect("fps")[0];
    let rep_word = CodeRepresentative::new(0, 0).word();
    let p0_vals = collect_part0_i32_keys(fp, geo.pbits, p * b + 2);
    let poison = 0xDEAD_BEEF_CAFE_BABE_u64;
    for target_closed in [b - 1, b, b + 1, p * b, p * b + 1] {
        let total_rows = target_closed + 1;
        let mut storage = vec![poison; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
        let mut store =
            BlockStore::new(nparts, rw, TrackedReservation::new("t11", &pool)).expect("store");
        let mut bufs = new_test_bufs(rw, &pool);
        let mut off = 0_usize;
        while off < total_rows {
            let len = (total_rows - off).min(TILE_ROWS);
            let codes = vec![0_u32; len];
            let cols = mk_i32_dict_cols(&p0_vals[off..off + len], &codes, &lane);
            let sink = TileSink {
                t1: t1.writer(None),
                store: &mut store,
            };
            push_decoded_tile_fast(
                &plan,
                &[AggKind::CountStar],
                &cols,
                len,
                &mut bufs,
                &mut ctx,
                sink,
            )
            .expect("push");
            off += len;
        }
        let pre_flushed = drain_test_store(&store, nparts, rw)[0].1.len();
        assert_eq!(pre_flushed, if target_closed > p * b { p * b } else { 0 });
        assert_eq!(
            (bufs.hashes, t1.direct_slot_bypass_calls(), bufs.carry_open),
            (target_closed, target_closed, true)
        );
        close_open_carry(&plan, &mut bufs, None, &mut t1, &mut store).expect("close carry");
        t1.flush_and_drain(&mut store).expect("drain");
        let got_parts = drain_test_store(&store, nparts, rw);
        let want_p0: Vec<Vec<u64>> = p0_vals[..total_rows]
            .iter()
            .map(|&v| vec![u64::from(v.cast_unsigned()), fp[0], fp[1], 1, rep_word])
            .collect();
        assert_eq!(got_parts[0].1, want_p0, "exact ordered partition 0");
        assert!(got_parts[1..].iter().all(|(_, r)| r.is_empty()));
        assert!(got_parts[0].1.iter().all(|r| !r.contains(&poison)));
        if total_rows <= p * b {
            let pool_off = geo.pool_off / 8;
            let blocks_used = total_rows.div_ceil(b);
            let recs_in_last = total_rows - (blocks_used - 1) * b;
            let last_start = pool_off + (blocks_used - 1) * geo.block_words;
            assert!(
                storage[last_start + recs_in_last * rw..last_start + geo.block_words]
                    .iter()
                    .all(|&w| w == poison)
            );
            assert!(
                storage[pool_off + blocks_used * geo.block_words..pool_off + p * geo.block_words]
                    .iter()
                    .all(|&w| w == poison)
            );
        }
        drop((store, bufs));
    }
    drop(lane);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a two-column `(Int32, Dict)` tile slice for lifecycle tests.
fn mk_i32_dict_cols<'a>(
    v: &'a [i32],
    c: &'a [u32],
    lane: &'a PreparedDictLane,
) -> [TileCol<'a>; 2] {
    [
        TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
            values: v,
            validity: TileValidity::AllValid,
        })),
        TileCol::Dict {
            tile: PreparedDictCodeTile {
                codes: c,
                validity: TileValidity::AllValid,
            },
            lane,
            part_id: 0,
            extrema_part_id: None,
        },
    ]
}

/// T12: Live [`T1CancelRegistration`] cancelled before rollover refuses the
/// pending record cleanly with zero slot initialization and exact accepted
/// counters; failed final carry closure preserves `carry_open`.
///
/// # Panics
///
/// Panics if cancellation fails to trigger, corrupts counters, or clears `carry_open`.
#[test]
fn mixed_count_cancelled_rollover() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1CancelRegistration, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use tokio_util::sync::CancellationToken;
    use vortex::array::VortexSessionExecute as _;

    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let rw = plan.record.words();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut storage = vec![0xBEEF_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
    let geo = t1.geometry();
    let mut store =
        BlockStore::new(geo.parts, rw, TrackedReservation::new("t12", &pool)).expect("store");
    let mut bufs = new_test_bufs(rw, &pool);
    let lane = open_test_dict_lane(&[Some(0)], &["x"], plan.fp_keys, true, &pool);
    let fp = lane.binding().fingerprints_slice().expect("fps")[0];
    let tok = CancellationToken::new();
    let reg = T1CancelRegistration::new(tok.clone());
    let vals = collect_part0_i32_keys(fp, geo.pbits, geo.block_recs + 2);
    let fill_len = geo.block_recs + 1;
    let codes = vec![0_u32; fill_len];
    let cols = mk_i32_dict_cols(&vals[..fill_len], &codes, &lane);
    let sink = TileSink {
        t1: t1.writer(Some(reg.flag())),
        store: &mut store,
    };
    push_decoded_tile_fast(
        &plan,
        &[AggKind::CountStar],
        &cols,
        fill_len,
        &mut bufs,
        &mut ctx,
        sink,
    )
    .expect("fill block 0");
    assert_eq!(
        (bufs.hashes, t1.direct_slot_bypass_calls(), bufs.carry_open),
        (geo.block_recs, geo.block_recs, true)
    );
    tok.cancel();
    let cols_next = mk_i32_dict_cols(&vals[fill_len..], &[0_u32], &lane);
    let sink = TileSink {
        t1: t1.writer(Some(reg.flag())),
        store: &mut store,
    };
    let res = push_decoded_tile_fast(
        &plan,
        &[AggKind::CountStar],
        &cols_next,
        1,
        &mut bufs,
        &mut ctx,
        sink,
    );
    assert!(matches!(res, Err(DataFusionError::Execution(_))), "{res:?}");
    assert_eq!(
        (bufs.hashes, t1.direct_slot_bypass_calls(), bufs.carry_open),
        (geo.block_recs, geo.block_recs, true)
    );
    let close_res = close_open_carry(&plan, &mut bufs, Some(reg.flag()), &mut t1, &mut store);
    assert!(
        matches!(close_res, Err(DataFusionError::Execution(_))),
        "{close_res:?}"
    );
    assert!(bufs.carry_open && bufs.hashes == geo.block_recs);
    let pool_off = geo.pool_off / 8;
    let rep_word = CodeRepresentative::new(0, 0).word();
    let want_blk0: Vec<u64> = vals[..geo.block_recs]
        .iter()
        .flat_map(|&v| [u64::from(v.cast_unsigned()), fp[0], fp[1], 1, rep_word])
        .collect();
    assert_eq!(storage[pool_off..pool_off + geo.block_recs * rw], want_blk0);
    assert!(
        storage[pool_off + geo.block_recs * rw..pool_off + geo.nblocks * geo.block_words]
            .iter()
            .all(|&w| w == 0xBEEF_u64)
    );
    drop((store, bufs, lane));
    assert_eq!(pool.reserved(), 0);
}

/// T13: Producer boundary propagates sink refusal terminally without bumping
/// `hashes` for the refused run, preserves the exact partial-flushed prefix
/// plus buffered remainder with zero loss/duplication, and releases all
/// tracked memory cleanly.
///
/// # Panics
///
/// Panics if terminal error propagation, prefix conservation, or settlement fails.
#[test]
fn mixed_count_partial_flush_retry() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use crate::storage::dictionary::key::KeyHash;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    let plan = dict_count_plan(&[(0, DataType::Int32, false)]);
    let rw = plan.record.words();
    let lane_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let lane = open_test_dict_lane(&[Some(0)], &["z"], plan.fp_keys, true, &lane_pool);
    let fp = lane.binding().fingerprints_slice().expect("fps")[0];
    let rep_word = CodeRepresentative::new(0, 0).word();
    let store_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(12 << 10));
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut storage = vec![0xDEAD_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &plan.record, t1_plan).expect("t1");
    let geo = t1.geometry();
    let mut store =
        BlockStore::new(geo.parts, rw, TrackedReservation::new("t13", &store_pool)).expect("store");
    let mut bufs = new_test_bufs(rw, &lane_pool);
    let total = geo.nblocks * geo.block_recs + 64;
    let mut off = 0_usize;
    let mut err = None;
    while off < total {
        let len = (total - off).min(TILE_ROWS);
        let vals: Vec<i32> = (off..off + len)
            .map(|i| i32::try_from(i).expect("i32"))
            .collect();
        let codes = vec![0_u32; len];
        let cols = mk_i32_dict_cols(&vals, &codes, &lane);
        let sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        if let Err(e) = push_decoded_tile_fast(
            &plan,
            &[AggKind::CountStar],
            &cols,
            len,
            &mut bufs,
            &mut ctx,
            sink,
        ) {
            err = Some(e);
            break;
        }
        off += len;
    }
    assert!(
        matches!(err, Some(DataFusionError::ResourcesExhausted(_))),
        "expected terminal ResourcesExhausted on tight BlockStore pool: {err:?}"
    );
    assert_eq!(bufs.hashes, t1.direct_slot_bypass_calls());
    let flushed_parts = drain_test_store(&store, geo.parts, rw);
    let flushed_count: usize = flushed_parts.iter().map(|(_, r)| r.len()).sum();
    assert!(
        flushed_count > 0,
        "at least one block must flush before refusal"
    );
    let mut healed =
        BlockStore::new(geo.parts, rw, TrackedReservation::new("t13h", &lane_pool)).expect("heal");
    t1.flush_and_drain(&mut healed).expect("drain remaining");
    let remaining_parts = drain_test_store(&healed, geo.parts, rw);
    let mut want_parts = vec![Vec::new(); geo.parts];
    for i in 0..bufs.hashes {
        let rec = vec![u64::try_from(i).expect("u64"), fp[0], fp[1], 1, rep_word];
        let part =
            usize::try_from(KeyHash::of(&rec[..3]).partition(u32::from(geo.pbits))).expect("part");
        want_parts[part].push(rec);
    }
    for p in 0..geo.parts {
        let mut combined = flushed_parts[p].1.clone();
        combined.extend(remaining_parts[p].1.iter().cloned());
        assert_eq!(combined, want_parts[p], "partition {p} accepted prefix");
    }
    drop((store, healed, bufs, lane));
    assert_eq!((store_pool.reserved(), lane_pool.reserved()), (0, 0));
}

/// Verifies one held-to-bypass mode (`groups`, `expect_est`) through
/// `push_decoded_tile_fast` matches the general producer partition-by-partition.
fn verify_held_transition_mode(
    plan: &EngineAggPlan,
    lane: &PreparedDictLane,
    (label, groups, expect_est): (&str, u64, bool),
    pool: &Arc<dyn MemoryPool>,
) {
    use crate::engine::t1::{T1, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use vortex::array::VortexSessionExecute as _;

    let rw = plan.record.words();
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let (one, all_true) = (Scalar::from(1_i64), [true; TILE_ROWS]);
    let gen_aggs = [AggKind::Count {
        proj_col: 2,
        input_type: DataType::Int64,
    }];
    let t1_plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups,
        ..T1Plan::default()
    };
    let (mut st_s, mut st_g) = (
        vec![0xDEAD_u64; (128 << 10) / 8],
        vec![0_u64; (128 << 10) / 8],
    );
    let mut t_s = T1::try_open(&mut st_s, &plan.record, t1_plan).expect("t_s");
    let mut t_g = T1::try_open(&mut st_g, &plan.record, t1_plan).expect("t_g");
    assert_eq!(t_s.is_est(), expect_est, "{label}");
    assert!(!t_s.is_bypass(), "{label}");
    let mut store_s =
        BlockStore::new(8, rw, TrackedReservation::new("t14s", pool)).expect("store_s");
    let mut store_g =
        BlockStore::new(8, rw, TrackedReservation::new("t14g", pool)).expect("store_g");
    let (mut bufs_s, mut bufs_g) = (new_test_bufs(rw, pool), new_test_bufs(rw, pool));
    for tile_idx in 0..12_usize {
        let vals: Vec<i64> = (0..TILE_ROWS)
            .map(|r| i64::try_from(tile_idx * TILE_ROWS + r).expect("i64"))
            .collect();
        let codes: Vec<u32> = (0..TILE_ROWS)
            .map(|r| u32::try_from(r % 2).expect("u32"))
            .collect();
        let cols = [
            TileCol::Primitive(PreparedPrimitiveTile::I64(PrimitiveTile {
                values: &vals,
                validity: TileValidity::AllValid,
            })),
            TileCol::Dict {
                tile: PreparedDictCodeTile {
                    codes: &codes,
                    validity: TileValidity::AllValid,
                },
                lane,
                part_id: 0,
                extrema_part_id: None,
            },
            TileCol::Constant {
                scalar: &one,
                ancestor_valid: &all_true,
            },
        ];
        let mut push = |aggs: &[AggKind], bufs: &mut TileIngestBuffers, sink: TileSink<'_, '_>| {
            push_decoded_tile_fast(plan, aggs, &cols, TILE_ROWS, bufs, &mut ctx, sink)
                .expect("push");
        };
        let s_sink = TileSink {
            t1: t_s.writer(None),
            store: &mut store_s,
        };
        push(&[AggKind::CountStar], &mut bufs_s, s_sink);
        let g_sink = TileSink {
            t1: t_g.writer(None),
            store: &mut store_g,
        };
        push(&gen_aggs, &mut bufs_g, g_sink);
    }
    assert!(
        t_s.is_bypass() && t_s.direct_slot_bypass_calls() > 0 && t_s.fixed_push_calls() == 0,
        "{label}"
    );
    assert_eq!(
        (bufs_s.hashes, &bufs_s.carry_rec),
        (bufs_g.hashes, &bufs_g.carry_rec),
        "{label}"
    );
    t_s.push(&bufs_s.carry_rec, &mut store_s).expect("close s");
    t_g.push(&bufs_g.carry_rec, &mut store_g).expect("close g");
    t_s.flush_and_drain(&mut store_s).expect("drain s");
    t_g.flush_and_drain(&mut store_g).expect("drain g");
    assert_eq!(
        drain_test_store(&store_s, 8, rw),
        drain_test_store(&store_g, 8, rw),
        "{label}"
    );
}

/// T14: Mid-tile held-to-bypass transitions (both EST confirmation and
/// observation-driven) through `push_decoded_tile_fast` preserve exact
/// partition parity against the general path, open exactly one `T1Appender`,
/// and preserve the trailing carry.
///
/// # Panics
///
/// Panics if held-to-bypass transition parity, appender count, or carry diverges.
#[test]
fn mixed_count_held_transition() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let plan = dict_count_plan(&[(0, DataType::Int64, false)]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let lane = open_test_dict_lane(&[Some(0), Some(1)], &["p", "q"], plan.fp_keys, true, &pool);
    for mode in [("observation", 256_u64, false), ("est", 100_000_u64, true)] {
        verify_held_transition_mode(&plan, &lane, mode, &pool);
    }
    drop(lane);
    assert_eq!(pool.reserved(), 0);
}

/// T15: Isolated memory pools return to exact `0 B` and nonzero-baseline pools
/// return to exact baseline after success, malformed refusal, and drop.
///
/// # Panics
///
/// Panics if any tracked reservation leaks.
#[test]
fn mixed_count_memory_settlement() {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
    use vortex::array::VortexSessionExecute as _;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let baseline = MemoryConsumer::new("baseline").register(&pool);
    baseline.try_grow(4096).expect("baseline");
    let before = pool.reserved();
    assert_eq!(before, 4096);

    let plan = dict_count_plan(&[(0, DataType::Int32, true)]);
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let lane = open_test_dict_lane(&[Some(0)], &["s"], plan.fp_keys, true, &pool);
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
    let mut store = BlockStore::new(
        8,
        plan.record.words(),
        TrackedReservation::new("t15", &pool),
    )
    .expect("store");
    let mut bufs = new_test_bufs(plan.record.words(), &pool);
    let vals = [1_i32, 2, 3, 4];
    let cols_ok = [
        TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
            values: &vals,
            validity: TileValidity::AllValid,
        })),
        TileCol::Dict {
            tile: PreparedDictCodeTile {
                codes: &[0, 0, 0, 0],
                validity: TileValidity::AllValid,
            },
            lane: &lane,
            part_id: 0,
            extrema_part_id: None,
        },
    ];
    push_decoded_tile_fast(
        &plan,
        &[AggKind::CountStar],
        &cols_ok,
        4,
        &mut bufs,
        &mut ctx,
        TileSink {
            t1: t1.writer(None),
            store: &mut store,
        },
    )
    .expect("ok");
    let cols_bad = [
        TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
            values: &vals,
            validity: TileValidity::AllValid,
        })),
        TileCol::Dict {
            tile: PreparedDictCodeTile {
                codes: &[99, 0, 0, 0],
                validity: TileValidity::AllValid,
            },
            lane: &lane,
            part_id: 0,
            extrema_part_id: None,
        },
    ];
    assert!(
        push_decoded_tile_fast(
            &plan,
            &[AggKind::CountStar],
            &cols_bad,
            4,
            &mut bufs,
            &mut ctx,
            TileSink {
                t1: t1.writer(None),
                store: &mut store,
            },
        )
        .is_err()
    );
    drop((store, bufs, lane));
    assert_eq!(
        pool.reserved(),
        before,
        "must restore exact nonzero baseline"
    );
    drop(baseline);
    assert_eq!(pool.reserved(), 0, "fresh pool must settle to 0 B");
}

/// Verifies one direct-lane fixed spec touches zero `scratch_fixed` /
/// `scratch_valid` and emits through the specialized mixed-key producer.
fn verify_direct_lane_case(specs: &[(usize, DataType, bool)], pool: &Arc<dyn MemoryPool>) {
    use super::dict_count::mixed_count_local_counters_for_test;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::resources::memory::TrackedReservation;
    use vortex::array::VortexSessionExecute as _;

    let sentinel_fixed = vec![0x1111_2222_3333_4444_u128; 3];
    let sentinel_valid = vec![0x5A_u8; 3];
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let plan = dict_count_plan(specs);
    let lane = open_test_dict_lane(&[Some(0); 8], &["v"], plan.fp_keys, true, pool);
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
    let mut store = BlockStore::new(8, plan.record.words(), TrackedReservation::new("t16", pool))
        .expect("store");
    let mut bufs = new_test_bufs(plan.record.words(), pool);
    bufs.scratch_fixed = sentinel_fixed.clone();
    bufs.scratch_valid = sentinel_valid.clone();
    let i32_v = [1_i32, 2, 2, 3, 3, 3, 4, 5];
    let i64_v = [10_i64, 20, 20, 30, 30, 30, 40, 50];
    let u64_v = [10_u64, 20, 20, 30, 30, 30, 40, 50];
    let i16_v = [1_i16, 2, 2, 3, 3, 3, 4, 5];
    let u16_const = Scalar::from(7_u16);
    let anc_true = [true; 8];
    let mut cols: Vec<TileCol<'_>> = specs
        .iter()
        .map(|(_, dt, _)| match dt {
            DataType::Int32 => TileCol::Primitive(PreparedPrimitiveTile::I32(PrimitiveTile {
                values: &i32_v,
                validity: TileValidity::AllValid,
            })),
            DataType::Int64 => TileCol::Primitive(PreparedPrimitiveTile::I64(PrimitiveTile {
                values: &i64_v,
                validity: TileValidity::AllValid,
            })),
            DataType::UInt64 => TileCol::Primitive(PreparedPrimitiveTile::U64(PrimitiveTile {
                values: &u64_v,
                validity: TileValidity::AllValid,
            })),
            DataType::Int16 => TileCol::Primitive(PreparedPrimitiveTile::I16(PrimitiveTile {
                values: &i16_v,
                validity: TileValidity::AllValid,
            })),
            DataType::UInt16 => TileCol::Constant {
                scalar: &u16_const,
                ancestor_valid: &anc_true,
            },
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    cols.push(TileCol::Dict {
        tile: PreparedDictCodeTile {
            codes: &[0; 8],
            validity: TileValidity::AllValid,
        },
        lane: &lane,
        part_id: 0,
        extrema_part_id: None,
    });
    let before = mixed_count_local_counters_for_test();
    let sink = TileSink {
        t1: t1.writer(None),
        store: &mut store,
    };
    push_decoded_tile_fast(
        &plan,
        &[AggKind::CountStar],
        &cols,
        8,
        &mut bufs,
        &mut ctx,
        sink,
    )
    .expect("push");
    assert_eq!(
        mixed_count_local_counters_for_test()
            .delta_since(before)
            .admitted_rows,
        8
    );
    assert_eq!(
        (&bufs.scratch_fixed, &bufs.scratch_valid),
        (&sentinel_fixed, &sentinel_valid)
    );
    assert_eq!(
        (
            bufs.fallback_rows,
            bufs.hashes,
            t1.direct_slot_bypass_calls()
        ),
        (0, 4, 4)
    );
    drop((store, bufs, lane));
}

/// T16: Specialized native 1-column and 2-column mixed-key tiles never touch
/// `scratch_fixed` or `scratch_valid` and record zero `fallback_rows`.
///
/// # Panics
///
/// Panics if fixed scratch is modified or fallback rows increment.
#[test]
fn mixed_count_direct_lane_no_scratch() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    for specs in [
        vec![(0, DataType::Int32, true)],
        vec![(0, DataType::Int64, false)],
        vec![(0, DataType::Int64, false), (1, DataType::Int16, false)],
        vec![(0, DataType::Int64, false), (1, DataType::Int64, false)],
        vec![(0, DataType::UInt64, false), (1, DataType::Int16, false)],
        vec![(0, DataType::Int32, false), (1, DataType::UInt16, true)],
    ] {
        verify_direct_lane_case(&specs, &pool);
    }
    assert_eq!(pool.reserved(), 0);
    super::dict_count::verify_t16_single_pass_work_budget();
}
