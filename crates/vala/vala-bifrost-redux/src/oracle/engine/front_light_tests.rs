use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array as _, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::error::DataFusionError;
use datafusion::execution::SessionStateBuilder;
use datafusion::execution::context::TaskContext;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::collect;
use datafusion::prelude::SessionConfig;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use tokio_util::sync::CancellationToken;
use vortex::array::IntoArray as _;
use vortex::arrow::ArrowSessionExt as _;
use vortex::encodings::fastlanes::TileValidity;
use vortex::file::WriteOptionsSessionExt as _;
use vortex_datafusion::VortexSource;

use super::{
    CodeFingerprints, CodeKeyWindow, CodeWindow, CompactCountWriter, CostAnchor, CostRatios,
    DictEntryValidity, FrontCostFacts, FrontDecision, FrontKeyDesc, FrontLight, FrontPlan,
    LIGHT_KEYS_MAX_GROUPS, LIGHT_MAX_CODES, LIGHT_MIN_CODES, light_dense_on,
    light_way_rows_per_code_on, snap_cost_ratio,
};
use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::key::{CodeRepresentative, write_str_image};
use crate::oracle::engine::owner::{OwnerFold, PartitionInput as _};
use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, RUN_OFF, ResultForm};
use crate::oracle::engine::t1::{MachineFacts, T1, T1BypassPolicy, T1Plan};
use crate::oracle::engine::topk::{KeyTieCmp, KeyWordOrder};
use crate::oracle::engine::{FoldDesc, RecordDesc, SlotKind, open_record_keys, set_record_valid};
use crate::oracle::fused::dictionary::countwalk::{DictGroupAggKind, DictTopKSpec};
use crate::oracle::fused::grouped_exec::{
    DictExecTestHooks, FusedDictGroupExec, FusedDictGroupSpec,
};
use crate::oracle::fused::planner::fuse_vortex_plans;
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::oracle::vortex_scan::prepared_lanes::dict::{PreparedDictBinding, PreparedDictOptions};
use crate::oracle::vortex_scan::{
    FrontCodedDictCache, VortexAttemptContext, extract_front_coded_fingerprints,
    oracle_vortex_session, with_session_front_coded_cache_for_test,
};
use crate::resources::memory::TrackedReservation;
use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
use crate::storage::dictionary::key::{FingerprintKeys, KeyHash, fp128_bytes};
use vortex::array::VortexSessionExecute as _;

/// Builds a single-key nullable `(Count, MinCode)` descriptor and plan.
fn single_str_layout() -> (RecordDesc, FrontPlan) {
    let desc = RecordDesc::try_new(3, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("desc");
    let plan = FrontPlan::single_str(
        desc.clone(),
        0,
        Some(1),
        None,
        true,
        4_096,
        FrontCostFacts::reference(),
    )
    .expect("plan");
    (desc, plan)
}

/// Opens `T1` (`pbits = 3`, `8` partitions) and `BlockStore` for unit tests.
fn open_t1_and_store<'a>(
    buf: &'a mut [u64],
    desc: &'a RecordDesc,
    pool: &Arc<dyn MemoryPool>,
) -> (T1<'a>, BlockStore) {
    let t1_plan = T1Plan {
        machine: MachineFacts::reference(),
        pinned_partition_bits: Some(3),
        ..T1Plan::default()
    };
    let t1 = T1::try_open(buf, desc, t1_plan).expect("t1");
    let store =
        BlockStore::new(8, desc.words, TrackedReservation::new("fl_test", pool)).expect("store");
    (t1, store)
}

/// Generates deterministic `[u64; 2]` fingerprints `[lo, hi]`.
fn make_fps(count: usize, seed: u64) -> Arc<[[u64; 2]]> {
    let fps: Vec<[u64; 2]> = (0..count)
        .map(|i| fp128_bytes(format!("k-{seed}-{i:06}").as_bytes()))
        .collect();
    Arc::from(fps)
}

/// Builds a [`CodeKeyWindow`] with all-valid entries.
fn valid_kw<'a>(
    codes: &'a [u32],
    dict_len: usize,
    dict_id: u64,
    fps: &Arc<[[u64; 2]]>,
) -> CodeKeyWindow<'a> {
    CodeKeyWindow {
        codes,
        validity: TileValidity::AllValid,
        dict_len,
        dict_id,
        dict_validity: DictEntryValidity::AllValid,
        fingerprints: CodeFingerprints::ArcSlice(Arc::clone(fps)),
    }
}

/// Folds all `8` partitions of `store` and returns `([fp0, fp1, flag], count, rep)`.
fn fold_single_partition(
    desc: &RecordDesc,
    store: &BlockStore,
    pool: &Arc<dyn MemoryPool>,
) -> BTreeMap<[u64; 3], (u64, CodeRepresentative)> {
    let mut map = BTreeMap::new();
    let count_off = desc.slots[0].offset;
    let rep_off = desc.slots[1].offset;
    for part in 0..8_u32 {
        if store.estimated_records(part) == 0 {
            continue;
        }
        let owner_plan = OwnerPlan {
            fold: FoldDesc::ordinary(desc.clone()),
            group_key: GroupKeyKind::Bytes,
            groups: 512,
            rows: None,
            pbits: 3,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: Some(KeyTieCmp::uniform(KeyWordOrder::Fingerprint128, Some(2))),
        };
        let bytes = owner_plan.min_bytes().expect("min bytes").max(64 << 10);
        let region = OwnerRegion::try_open(
            TrackedReservation::new("fl_owner", pool),
            bytes,
            &owner_plan,
        )
        .expect("region");
        let mut fold =
            OwnerFold::try_open(owner_plan, region, CancellationToken::new()).expect("fold");
        fold.fold_partition(part, store).expect("fold_partition");
        let owned = fold.finish().expect("finish");
        let words = owned.words();
        let total_bytes = usize::try_from(words[3]).expect("usize");
        if total_bytes > 0 {
            for rec in words[RUN_OFF / 8..(RUN_OFF + total_bytes) / 8].chunks_exact(desc.words) {
                map.insert(
                    [rec[0], rec[1], rec[2]],
                    (rec[count_off], CodeRepresentative::from_word(rec[rep_off])),
                );
            }
        }
    }
    map
}

/// Opens a 2-key `FrontLight` instance, rejecting over-ceiling estimates.
fn open_two_key_front_light<'a>(
    storage: &'a mut [u64],
    pool: &Arc<dyn MemoryPool>,
) -> (RecordDesc, FrontLight<'a>) {
    let mk_desc = RecordDesc::try_new(4, 4, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("mk desc");
    let kd = [
        FrontKeyDesc {
            rep_slot: Some(1),
            nonnull_count_slot: None,
            nullable: false,
        },
        FrontKeyDesc {
            rep_slot: None,
            nonnull_count_slot: None,
            nullable: false,
        },
    ];
    let over_est = FrontPlan::try_new(
        mk_desc.clone(),
        0,
        &kd,
        LIGHT_KEYS_MAX_GROUPS + 1,
        FrontCostFacts::reference(),
    )
    .expect("over est plan");
    assert!(
        FrontLight::try_open(storage, over_est)
            .expect("open")
            .is_declined()
    );
    let _ = pool;
    let mk_plan = FrontPlan::try_new(mk_desc.clone(), 0, &kd, 64, FrontCostFacts::reference())
        .expect("mk plan");
    (
        mk_desc,
        FrontLight::try_open(storage, mk_plan).expect("open mk"),
    )
}

/// Verifies multi-key admission (`product <= 1<<20`, `2*product <= rows`) and
/// retention latching (`24*touched > 10*rows`).
fn verify_multi_key_boundaries(
    storage: &mut [u64],
    fps: &Arc<[[u64; 2]]>,
    pool: &Arc<dyn MemoryPool>,
) {
    let (mk_desc, mut mk_fl) = open_two_key_front_light(storage, pool);
    let mut mk_t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_t1_and_store(&mut mk_t1_buf, &mk_desc, pool);
    let big_kw = valid_kw(&[0_u32], LIGHT_MAX_CODES + 1, 1, fps);
    let one_kw = valid_kw(&[0_u32], 1, 2, fps);
    let over = CodeWindow {
        part_id: 0,
        claim_rows: (LIGHT_MAX_CODES as u64) * 3,
        window_rows: 1,
        bounds: 0..1,
        selection: None,
        keys: &[big_kw, one_kw],
    };
    assert_eq!(
        mk_fl.consume(over, &mut t1, &mut store).expect("over"),
        FrontDecision::Declined
    );

    let k4_a = [0_u32, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3];
    let k4_b = [0_u32, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0];
    let w_bad = CodeWindow {
        part_id: 0,
        claim_rows: 31,
        window_rows: 12,
        bounds: 0..12,
        selection: None,
        keys: &[valid_kw(&k4_a, 4, 10, fps), valid_kw(&k4_b, 4, 20, fps)],
    };
    assert_eq!(
        mk_fl.consume(w_bad, &mut t1, &mut store).expect("2*p"),
        FrontDecision::Declined
    );
    verify_multi_key_retention(&mut mk_fl, fps, &k4_a, &k4_b, &mut t1, &mut store);
}

/// Verifies multi-key sparse admission followed by retention latching on flush.
fn verify_multi_key_retention(
    mk_fl: &mut FrontLight<'_>,
    fps: &Arc<[[u64; 2]]>,
    k4_a: &[u32],
    k4_b: &[u32],
    t1: &mut T1<'_>,
    store: &mut BlockStore,
) {
    let w1 = CodeWindow {
        part_id: 1,
        claim_rows: 32,
        window_rows: 10,
        bounds: 0..10,
        selection: None,
        keys: &[
            valid_kw(&k4_a[..10], 4, 11, fps),
            valid_kw(&k4_b[..10], 4, 21, fps),
        ],
    };
    assert_eq!(
        mk_fl.consume(w1, t1, store).expect("admitted"),
        FrontDecision::Consumed
    );

    let k5_a = [0_u32, 1, 2, 3, 0, 1, 2, 3, 0, 1];
    let k5_b = [0_u32, 0, 0, 0, 1, 0, 0, 0, 0, 0];
    let w2 = CodeWindow {
        part_id: 2,
        claim_rows: 32,
        window_rows: 10,
        bounds: 0..10,
        selection: None,
        keys: &[valid_kw(&k5_a, 4, 12, fps), valid_kw(&k5_b, 4, 22, fps)],
    };
    assert_eq!(
        mk_fl.consume(w2, t1, store).expect("part 2"),
        FrontDecision::Consumed
    );

    let w3 = CodeWindow {
        part_id: 3,
        claim_rows: 32,
        window_rows: 10,
        bounds: 0..10,
        selection: None,
        keys: &[
            valid_kw(&k4_a[..10], 4, 13, fps),
            valid_kw(&k4_b[..10], 4, 23, fps),
        ],
    };
    assert_eq!(
        mk_fl.consume(w3, t1, store).expect("latched"),
        FrontDecision::Declined
    );
    assert!(mk_fl.is_declined());
}

#[test]
fn claim_product_and_retention_boundaries() {
    let (desc, plan) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, &desc, &pool);

    let mut tiny_storage = vec![0_u64; LIGHT_MIN_CODES - 1];
    assert!(matches!(
        FrontLight::try_open(&mut tiny_storage, plan.clone()),
        Err(DataFusionError::ResourcesExhausted(_))
    ));

    let mut storage = vec![0_u64; 4_096];
    let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let fps = make_fps(300, 1);
    let codes = [0_u32; 100];
    let kw = valid_kw(&codes, 300, 1, &fps);
    assert_eq!(
        fl.consume(
            CodeWindow {
                part_id: 0,
                claim_rows: 99,
                window_rows: 100,
                bounds: 0..100,
                selection: None,
                keys: std::slice::from_ref(&kw),
            },
            &mut t1,
            &mut store,
        )
        .expect("below threshold"),
        FrontDecision::Declined
    );
    assert_eq!(
        fl.consume(
            CodeWindow {
                part_id: 0,
                claim_rows: 100,
                window_rows: 100,
                bounds: 0..100,
                selection: None,
                keys: std::slice::from_ref(&kw),
            },
            &mut t1,
            &mut store,
        )
        .expect("at threshold"),
        FrontDecision::Consumed
    );
    fl.finish(&mut t1, &mut store).expect("finish");
    verify_multi_key_boundaries(&mut storage, &fps, &pool);
}

/// Runs one masked single-key walk and folds partition `0` for comparison.
///
/// `sizing` packs `[dict_len, groups, claim_rows]`.
///
/// # Panics
///
/// Panics if `dict_len` exceeds `usize`, setup, consume, or either finish
/// fails, or the window is not consumed.
fn run_masked_walk<C: Copy + Into<u32>>(
    desc: &RecordDesc,
    codes: &[C],
    valids: &[bool],
    fps: &Arc<[[u64; 2]]>,
    sizing: [u64; 3],
    pool: &Arc<dyn MemoryPool>,
) -> BTreeMap<[u64; 3], (u64, CodeRepresentative)> {
    let [dict_len, groups, claim_rows] = sizing;
    let dict_len = usize::try_from(dict_len).expect("dict_len fits usize");
    let mut t1_buf = vec![0_u64; 16_384];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, desc, pool);
    let plan = FrontPlan::single_str(
        desc.clone(),
        0,
        Some(1),
        None,
        true,
        groups,
        FrontCostFacts::reference(),
    )
    .expect("plan");
    let mut storage = vec![0_u64; 16_384];
    let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let kw = CodeKeyWindow {
        codes,
        validity: TileValidity::Mask(valids),
        dict_len,
        dict_id: 1,
        dict_validity: DictEntryValidity::AllValid,
        fingerprints: CodeFingerprints::ArcSlice(Arc::clone(fps)),
    };
    assert_eq!(
        fl.consume(
            CodeWindow {
                part_id: 0,
                claim_rows,
                window_rows: codes.len() as u64,
                bounds: 0..codes.len(),
                selection: None,
                keys: std::slice::from_ref(&kw),
            },
            &mut t1,
            &mut store,
        )
        .expect("consume"),
        FrontDecision::Consumed
    );
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");
    fold_single_partition(desc, &store, pool)
}

/// The 4-way, sparse, and dense walks over row-masked codes fold to the same
/// groups, and narrow `u8` and `u16` code slices count exactly like `u32`.
///
/// # Panics
///
/// Panics if any walk or code width disagrees.
#[test]
fn dense_sparse_and_four_way_walks_agree() {
    let (desc, _) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let codes8: Vec<u8> = (0..20).cycle().take(300).collect();
    let codes16: Vec<u16> = codes8.iter().map(|&c| c.into()).collect();
    let codes: Vec<u32> = codes8.iter().map(|&c| c.into()).collect();
    let valids: Vec<bool> = (0..300_usize).map(|i| i % 15 != 0).collect();
    let fps = make_fps(5_000, 7);

    let r_sparse = run_masked_walk(&desc, &codes, &valids, &fps, [5_000, 5_000, 5_000], &pool);
    for sizing in [[64, 64, 300], [5_000, 5_000, 5_000], [55, 5_000, 300]] {
        let wide = run_masked_walk(&desc, &codes, &valids, &fps, sizing, &pool);
        assert_eq!(wide, r_sparse, "{sizing:?}");
        assert_eq!(
            run_masked_walk(&desc, &codes8, &valids, &fps, sizing, &pool),
            wide
        );
        assert_eq!(
            run_masked_walk(&desc, &codes16, &valids, &fps, sizing, &pool),
            wide
        );
    }
    assert_eq!(r_sparse.get(&[0, 0, 1]).map(|x| x.0), Some(20));
}

#[test]
fn part_change_flushes_and_clears_touched_codes() {
    let (desc, plan) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, &desc, &pool);
    let mut storage = vec![0_u64; 2_048];
    let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let fps0 = make_fps(16, 10);
    let fps1 = make_fps(16, 20);
    let kw0 = valid_kw(&[2_u32, 5, 5], 16, 10, &fps0);
    let kw1 = valid_kw(&[1_u32, 2], 16, 11, &fps1);
    let w0 = CodeWindow {
        part_id: 0,
        claim_rows: 16,
        window_rows: 3,
        bounds: 0..3,
        selection: None,
        keys: std::slice::from_ref(&kw0),
    };
    let w1 = CodeWindow {
        part_id: 1,
        claim_rows: 16,
        window_rows: 2,
        bounds: 0..2,
        selection: None,
        keys: std::slice::from_ref(&kw1),
    };
    assert_eq!(
        fl.consume(w0, &mut t1, &mut store).expect("p0"),
        FrontDecision::Consumed
    );
    assert_eq!(
        fl.consume(w1, &mut t1, &mut store).expect("p1"),
        FrontDecision::Consumed
    );
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");

    let out = fold_single_partition(&desc, &store, &pool);
    assert_eq!(
        out.get(&[fps0[2][0], fps0[2][1], 0]),
        Some(&(1, CodeRepresentative::new(0, 2)))
    );
    assert_eq!(
        out.get(&[fps0[5][0], fps0[5][1], 0]),
        Some(&(2, CodeRepresentative::new(0, 5)))
    );
    assert_eq!(
        out.get(&[fps1[1][0], fps1[1][1], 0]),
        Some(&(1, CodeRepresentative::new(1, 1)))
    );
    assert_eq!(
        out.get(&[fps1[2][0], fps1[2][1], 0]),
        Some(&(1, CodeRepresentative::new(1, 2)))
    );
}

/// Builds a tagged front-coded `VarBinArray`, wraps it through
/// `FrontCodedDictCache::decode_front_coded` (hash-only emptiness mode), and
/// returns `(PreparedDictBinding, CachedFrontCodedFingerprintsEntry, keepalive_pool)`
/// where `binding` is directly backed by that exact `entry`.
fn build_prod_fp_binding_and_entry() -> (
    Arc<PreparedDictBinding>,
    Arc<CachedFrontCodedFingerprintsEntry>,
    Arc<dyn MemoryPool>,
    Arc<FrontCodedDictCache>,
) {
    use std::collections::HashMap;
    use std::sync::RwLock;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::VarBinArray;
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBuffer;

    use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity};
    use crate::storage::{SegmentExternalOwner, SegmentIdentity};

    let strings: Vec<String> = (0..64_usize).map(|i| format!("fl-val-{i:03}")).collect();
    let mut offsets = Vec::with_capacity(65);
    offsets.push(0_u32);
    let mut raw = Vec::new();
    let mut prev: Option<&str> = None;
    for (idx, cur) in strings.iter().enumerate() {
        if idx % 32 == 0 {
            raw.extend_from_slice(cur.as_bytes());
        } else if let Some(p) = prev {
            let shared = p
                .bytes()
                .zip(cur.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            raw.push(u8::try_from(shared).expect("u8"));
            raw.extend_from_slice(&cur.as_bytes()[shared..]);
        }
        offsets.push(u32::try_from(raw.len()).expect("u32"));
        prev = Some(cur.as_str());
    }
    let tagged = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(raw),
        SegmentIdentity {
            tenant_id: *crate::oracle::exec::tests::FIXTURE_TENANT,
            object: ObjectIdentity::from_path("fl_conv_unit.vortex", None),
            segment_id: 901,
        },
        *blake3::hash(b"fl_conv_unit.vortex").as_bytes(),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool)));
    attempt.bind_hash_only_emptiness_cols([20]);
    let mut map = HashMap::new();
    map.insert(
        (
            ObjectIdentity::from_path("fl_conv_unit.vortex", None),
            901_u32,
        ),
        (20_u32, 0_u32),
    );
    let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
    let fc_cache = Arc::new(FrontCodedDictCache::new(
        file_cache,
        attempt,
        Arc::new(RwLock::new(map)),
    ));
    let session = with_session_front_coded_cache_for_test(
        oracle_vortex_session().fork(),
        Arc::clone(&fc_cache),
    );
    let mut exec_ctx = session.create_execution_ctx();
    let fc_arr = VarBinArray::new(
        PrimitiveArray::from_iter(offsets).into_array(),
        tagged,
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
        &mut exec_ctx,
    )
    .into_array();
    let wrapped = vortex::layout::layouts::dict::FrontCodedDictCache::decode_front_coded(
        fc_cache.as_ref(),
        fc_arr,
        &mut exec_ctx,
    )
    .expect("decode_front_coded");
    let entry = extract_front_coded_fingerprints(&wrapped).expect("wrapped entry");
    let opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, true);
    let binding = Arc::new(
        PreparedDictBinding::from_values_array(&wrapped, opts, &mut exec_ctx).expect("binding"),
    );
    (binding, entry, pool, fc_cache)
}

/// Runs one `FrontLight` open + consume + finish conversion cycle under
/// `count_thread_allocations`, optionally injecting a transient allocation as a
/// positive control on the exact same execution path.
fn run_measured_fl_conversion(
    binding: &Arc<PreparedDictBinding>,
    pool: &Arc<dyn MemoryPool>,
    inject_alloc: bool,
) -> (usize, BTreeMap<[u64; 3], (u64, CodeRepresentative)>) {
    let (desc, plan) = single_str_layout();
    let mut t1_buf = vec![0_u64; 16_384];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, &desc, pool);
    let mut storage = vec![0_u64; 4_096];
    let codes: Vec<u32> = (0..256_u32).map(|i| i % 32).collect();
    let kw = CodeKeyWindow {
        codes: &codes,
        validity: TileValidity::AllValid,
        dict_len: 64,
        dict_id: 1,
        dict_validity: DictEntryValidity::AllValid,
        fingerprints: CodeFingerprints::Binding(Arc::clone(binding)),
    };
    let win = CodeWindow {
        part_id: 0,
        claim_rows: 256,
        window_rows: 256,
        bounds: 0..256,
        selection: None,
        keys: std::slice::from_ref(&kw),
    };
    let ((), allocs) = count_thread_allocations(|| {
        let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
        if inject_alloc {
            let b = std::hint::black_box(Box::new([1_u64, 2, 3, 4]));
            std::hint::black_box(b);
        }
        assert_eq!(
            fl.consume(win, &mut t1, &mut store).expect("consume"),
            FrontDecision::Consumed
        );
        fl.finish(&mut t1, &mut store).expect("finish");
    });
    t1.finish(&mut store).expect("finish t1");
    let folded = fold_single_partition(&desc, &store, pool);
    (allocs, folded)
}

#[test]
fn conversion_does_no_decode_scratch_or_allocation() {
    let (binding, entry, _fc_pool, _fc_cache) = build_prod_fp_binding_and_entry();
    let mut ctrl_scratch = crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(&entry);
    entry.reset_resolve_block_calls();
    ctrl_scratch
        .with_entry(&entry, 0, |b| {
            assert_eq!(b, Some(b"fl-val-000".as_slice()));
        })
        .expect("decode positive control");
    assert_eq!(
        entry.resolve_block_calls(),
        1,
        "decode positive control must fire on actual binding entry"
    );
    entry.reset_resolve_block_calls();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let (pos_allocs, _) = run_measured_fl_conversion(&binding, &pool, true);
    assert!(
        pos_allocs > 0,
        "allocation positive control on FrontLight closure failed"
    );
    assert_eq!(entry.resolve_block_calls(), 0);

    let (allocs, folded) = run_measured_fl_conversion(&binding, &pool, false);
    assert_eq!(
        allocs, 0,
        "FrontLight consume+conversion must allocate 0 heap bytes"
    );
    assert_eq!(
        entry.resolve_block_calls(),
        0,
        "FrontLight must never decode dictionary strings from binding entry"
    );
    assert_eq!(
        folded.len(),
        32,
        "positive conversion must convert all 32 distinct codes"
    );
    assert_eq!(folded.values().map(|(c, _)| *c).sum::<u64>(), 256);
}

/// A 30-row claim over a 120-code dictionary is too short for `FrontLight`,
/// so it declines and the caller's direct `T1` rows count the code exactly 30
/// times; a 1,500-code window over a 128-byte pool surfaces
/// `ResourcesExhausted` from the finish instead of dropping rows, and the
/// tight pool settles to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn decline_and_pool_exhaustion_preserve_rows() {
    let (desc, plan) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, &desc, &pool);
    let mut storage = vec![0_u64; 2_048];
    let mut fl = FrontLight::try_open(&mut storage, plan.clone()).expect("open");
    let fps = make_fps(120, 42);
    let codes = [3_u32; 30];
    let kw = valid_kw(&codes, 120, 1, &fps);
    let decl_win = CodeWindow {
        part_id: 0,
        claim_rows: 30,
        window_rows: 30,
        bounds: 0..30,
        selection: None,
        keys: std::slice::from_ref(&kw),
    };
    assert_eq!(
        fl.consume(decl_win, &mut t1, &mut store).expect("declined"),
        FrontDecision::Declined
    );
    let mut rec = vec![0_u64; desc.words];
    let mut keys = [0_u64; 3];
    for &c in &codes {
        write_str_image(fps[c as usize], false, true, &mut keys).expect("img");
        open_record_keys(&desc, &mut rec, &keys);
        rec[desc.slots[0].offset] = 1;
        set_record_valid(&desc, &mut rec, 0);
        rec[desc.slots[1].offset] = CodeRepresentative::new(0, c).word();
        set_record_valid(&desc, &mut rec, 1);
        t1.push(&rec, &mut store).expect("fallback row");
    }
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");
    assert_eq!(
        fold_single_partition(&desc, &store, &pool)
            .get(&[fps[3][0], fps[3][1], 0])
            .map(|x| x.0),
        Some(30)
    );

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let mut tiny_t1_buf = vec![0_u64; 2_048];
    let (mut tiny_t1, mut tiny_store) = open_t1_and_store(&mut tiny_t1_buf, &desc, &tight);
    let mut tiny_fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let many_codes: Vec<u32> = (0..1_500_u32).collect();
    let many_fps = make_fps(1_500, 77);
    let many_kw = valid_kw(&many_codes, 1_500, 9, &many_fps);
    let many_win = CodeWindow {
        part_id: 0,
        claim_rows: 1_500,
        window_rows: 1_500,
        bounds: 0..1_500,
        selection: None,
        keys: std::slice::from_ref(&many_kw),
    };
    let _ = tiny_fl.consume(many_win, &mut tiny_t1, &mut tiny_store);
    let err = tiny_fl
        .finish(&mut tiny_t1, &mut tiny_store)
        .and_then(|_| tiny_t1.finish(&mut tiny_store))
        .expect_err("tight pool must exhaust");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tiny_store);
    assert_eq!(tight.reserved(), 0);
}

/// Builds a two-file Vortex fixture and expected `(COUNT(*), COUNT(url))` map.
async fn build_grouped_plan_fixture(
    vx: &vortex::session::VortexSession,
    mem_store: &Arc<dyn ObjectStore>,
) -> (Vec<PartitionedFile>, BTreeMap<Option<String>, (i64, i64)>) {
    let mut expected: BTreeMap<Option<String>, (i64, i64)> = BTreeMap::new();
    let mut files = Vec::new();
    for f_idx in 0..2_usize {
        let vals: Vec<Option<String>> = (0..400_usize)
            .map(|r| (r % 25 != 0).then(|| format!("https://wyrd.dev/item/{}", r % 30)))
            .collect();
        for v in &vals {
            let entry = expected.entry(v.clone()).or_insert((0, 0));
            entry.0 += 1;
            if v.is_some() {
                entry.1 += 1;
            }
        }
        let arr = Arc::new(StringArray::from(vals));
        let rb = arrow::record_batch::RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)])),
            vec![arr],
        )
        .expect("rb");
        let rb_schema = rb.schema();
        let st = vx
            .arrow()
            .from_arrow_record_batch(rb, &rb_schema)
            .expect("from arrow");
        let mut bytes = Vec::new();
        vx.write_options()
            .write(&mut bytes, st.to_array_stream())
            .await
            .expect("write vortex");
        let path = format!("fl_test_{f_idx}.vortex");
        let file_len = u64::try_from(bytes.len()).expect("len");
        mem_store
            .put(&ObjectPath::from(path.as_str()), bytes.into())
            .await
            .expect("put");
        files.push(PartitionedFile::new(path, file_len));
    }
    (files, expected)
}

/// Extracts `(Option<String>, (c_all, c_nn))` rows from grouped output batches.
fn extract_grouped_rows(
    batches: &[arrow::record_batch::RecordBatch],
) -> Vec<(Option<String>, (i64, i64))> {
    batches
        .iter()
        .flat_map(|b| {
            let k = b
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let c0 = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            let c1 = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            (0..b.num_rows()).map(|i| {
                (
                    (!k.is_null(i)).then(|| k.value(i).to_owned()),
                    (c0.value(i), c1.value(i)),
                )
            })
        })
        .collect()
}

/// Builds a deterministic [`FusedDictGroupExec`] over the two-file Vortex fixture.
fn make_grouped_exec_fixture(
    vx: vortex::session::VortexSession,
    files: Vec<PartitionedFile>,
    top_k: Option<DictTopKSpec>,
    hooks: Option<DictExecTestHooks>,
) -> Arc<FusedDictGroupExec> {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c_all", DataType::Int64, false),
        Field::new("c_nn", DataType::Int64, false),
    ]));
    let vx_source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
        vx,
    ));
    let url = ObjectStoreUrl::parse("memory://").expect("url");
    let fsc = FileScanConfigBuilder::new(url, Arc::clone(&vx_source) as Arc<_>)
        .with_file_group(FileGroup::new(files))
        .build();
    let mut exec = FusedDictGroupExec::from_spec(FusedDictGroupSpec {
        file_scan_config: fsc,
        vortex_source: vx_source,
        source_scan_col: 0,
        source_field: Arc::clone(&schema.fields()[0]),
        key_expr: None,
        key_output_type: DataType::Utf8,
        output_mode: AggregateOutputMode::Single,
        aggs: vec![DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol],
        output_schema: out_schema,
        has_filter: false,
    })
    .with_top_k(top_k);
    if let Some(h) = hooks {
        exec = exec.with_test_hooks(h);
    }
    Arc::new(exec)
}

/// Builds a DataFusion [`TaskContext`] backed by `pool` and `mem_store`.
fn make_grouped_task_ctx(
    mem_store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    partitions: usize,
) -> Arc<TaskContext> {
    let url = ObjectStoreUrl::parse("memory://").expect("url");
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(pool)
        .build_arc()
        .expect("rt");
    rt.register_object_store(url.as_ref(), mem_store);
    let state = SessionStateBuilder::new()
        .with_config(SessionConfig::new().with_target_partitions(partitions))
        .with_runtime_env(rt)
        .build();
    Arc::new(TaskContext::from(&state))
}

/// Finds the first [`FusedDictGroupExec`] node inside a physical plan tree.
fn find_fused_dict_group_node(
    plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    if plan.name() == "FusedDictGroupExec" {
        return Some(Arc::clone(plan));
    }
    plan.children()
        .iter()
        .find_map(|c| find_fused_dict_group_node(c))
}

/// Executes grouped SQL with `ORDER BY ... LIMIT 12 OFFSET 4` through `fuse_vortex_plans`
/// and verifies exact typed SQL parity against `expected` and real `FusedDictGroupExec` execution.
async fn verify_grouped_sql_offset_parity(
    vx: &vortex::session::VortexSession,
    mem_store: &Arc<dyn ObjectStore>,
    files: Vec<PartitionedFile>,
    expected: &BTreeMap<Option<String>, (i64, i64)>,
) {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let url = ObjectStoreUrl::parse("memory://").expect("url");
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("rt");
    rt.register_object_store(url.as_ref(), Arc::clone(mem_store));
    let ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(2),
        rt,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(vx.clone()));
    let provider = datafusion::datasource::listing::ListingTable::try_new(
        datafusion::datasource::listing::ListingTableConfig::new(
            datafusion::datasource::listing::ListingTableUrl::parse("memory:///").expect("tbl"),
        )
        .with_listing_options(
            datafusion::datasource::listing::ListingOptions::new(format)
                .with_file_extension(".vortex"),
        )
        .with_schema(schema),
    )
    .expect("tbl");
    ctx.register_table("t", Arc::new(provider)).expect("reg");
    let _ = files;
    let sql = "SELECT url, COUNT(*) AS c_all, COUNT(url) AS c_nn FROM t GROUP BY url ORDER BY c_all DESC, url ASC NULLS LAST LIMIT 12 OFFSET 4";
    let fused = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let dict_node =
        find_fused_dict_group_node(&fused).expect("OFFSET query must select FusedDictGroupExec");
    let batches = collect(fused, ctx.task_ctx()).await.expect("collect sql");
    assert!(
        dict_node
            .metrics()
            .and_then(|m| m.output_rows())
            .is_some_and(|rows| rows > 0),
        "FusedDictGroupExec must execute and emit rows for OFFSET query"
    );
    let mut exp_vec: Vec<_> = expected.iter().map(|(k, v)| (k.clone(), *v)).collect();
    exp_vec.sort_by(|a, b| {
        b.1.0.cmp(&a.1.0).then_with(|| match (&a.0, &b.0) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => x.cmp(y),
        })
    });
    assert_eq!(extract_grouped_rows(&batches), exp_vec[4..16].to_vec());
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies mid-execution barrier cancellation and tight-pool OOM settle to `0`.
async fn verify_grouped_cancel_and_oom_release(
    vx: &vortex::session::VortexSession,
    mem_store: &Arc<dyn ObjectStore>,
    files: Vec<PartitionedFile>,
) {
    let cancel = CancellationToken::new();
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let hooks = DictExecTestHooks {
        worker_barrier: Some(Arc::clone(&barrier)),
        cancel_override: Some(cancel.clone()),
        ..DictExecTestHooks::default()
    };
    let c_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let exec_c = make_grouped_exec_fixture(vx.clone(), files.clone(), None, Some(hooks));
    let task_c = make_grouped_task_ctx(Arc::clone(mem_store), Arc::clone(&c_pool), 2);
    let jh = tokio::spawn(async move { collect(exec_c, task_c).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while c_pool.reserved() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("workers should admit memory before cancel");
    assert!(c_pool.reserved() > 0);
    cancel.cancel();
    assert!(jh.await.expect("join").is_err(), "cancelled run must error");
    assert_eq!(c_pool.reserved(), 0, "cancel must settle pool to 0");

    let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let exec_o = make_grouped_exec_fixture(vx.clone(), files, None, None);
    let task_o = make_grouped_task_ctx(Arc::clone(mem_store), Arc::clone(&oom_pool), 2);
    let oom_err = collect(exec_o, task_o).await.expect_err("OOM must fail");
    assert!(matches!(oom_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(oom_pool.reserved(), 0, "OOM must settle pool to 0");
}

#[tokio::test]
async fn grouped_plan_matches_sql_and_releases_output() {
    let vx = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mem_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (files, expected) = build_grouped_plan_fixture(&vx, &mem_store).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let exec = make_grouped_exec_fixture(
        vx.clone(),
        files.clone(),
        Some(DictTopKSpec {
            limit: 12,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        }),
        None,
    );
    let batches = collect(
        exec,
        make_grouped_task_ctx(Arc::clone(&mem_store), Arc::clone(&pool), 2),
    )
    .await
    .expect("collect");
    let mut exp_vec: Vec<_> = expected.iter().map(|(k, v)| (k.clone(), *v)).collect();
    exp_vec.sort_by(|a, b| {
        b.1.0.cmp(&a.1.0).then_with(|| match (&a.0, &b.0) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => x.cmp(y),
        })
    });
    assert_eq!(extract_grouped_rows(&batches), exp_vec[..12].to_vec());
    drop(batches);
    assert_eq!(pool.reserved(), 0);
    verify_grouped_sql_offset_parity(&vx, &mem_store, files.clone(), &expected).await;
    verify_grouped_cancel_and_oom_release(&vx, &mem_store, files).await;
}

/// Verifies 2-key [`FrontLight`] conversion with host machine facts and 32-code lookahead.
fn verify_multi_key_lookahead_parity(
    storage: &mut [u64],
    t1_buf: &mut [u64],
    fps: &Arc<[[u64; 2]]>,
    pool: &Arc<dyn MemoryPool>,
) {
    let mk_desc = RecordDesc::try_new(
        5,
        5,
        &[SlotKind::Count, SlotKind::MinCode, SlotKind::MinCode],
        Some(0),
        true,
    )
    .expect("mk");
    let kd = [
        FrontKeyDesc {
            rep_slot: Some(1),
            nonnull_count_slot: None,
            nullable: true,
        },
        FrontKeyDesc {
            rep_slot: Some(2),
            nonnull_count_slot: None,
            nullable: true,
        },
    ];
    let mk_plan = FrontPlan::try_new(mk_desc.clone(), 0, &kd, 64, FrontCostFacts::detect_host())
        .expect("mk plan");
    let (mut mk_t1, mut mk_store) = open_t1_and_store(t1_buf, &mk_desc, pool);
    let mut mk_fl = FrontLight::try_open(storage, mk_plan).expect("open mk");
    let mk_codes: Vec<u32> = (0..96_u32).map(|i| i % 4).collect();
    let mk_w = CodeWindow {
        part_id: 0,
        claim_rows: 96,
        window_rows: 96,
        bounds: 0..96,
        selection: None,
        keys: &[
            valid_kw(&mk_codes, 4, 1, fps),
            valid_kw(&mk_codes, 4, 2, fps),
        ],
    };
    assert_eq!(
        mk_fl
            .consume(mk_w, &mut mk_t1, &mut mk_store)
            .expect("mk consume"),
        FrontDecision::Consumed
    );
    mk_fl.finish(&mut mk_t1, &mut mk_store).expect("mk finish");
    mk_t1.finish(&mut mk_store).expect("mk t1");
    let total_recs: usize = (0..8_u32).map(|p| mk_store.estimated_records(p)).sum();
    assert_eq!(total_recs, 4);
}

#[test]
fn bounded_cancel_and_multi_key_lookahead_preserve_parity() {
    let (desc, base_plan) = single_str_layout();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let plan = base_plan.with_cancel(Some(cancel));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, &desc, &pool);
    let mut storage = vec![0_u64; 4_096];
    let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let fps = make_fps(64, 5);
    let codes: Vec<u32> = (0..128_u32).map(|i| i % 16).collect();
    let kw = valid_kw(&codes, 64, 1, &fps);
    let win = CodeWindow {
        part_id: 0,
        claim_rows: 128,
        window_rows: 128,
        bounds: 0..128,
        selection: None,
        keys: &[kw],
    };
    assert!(
        fl.consume(win, &mut t1, &mut store).is_err(),
        "pre-cancelled FrontLight must abort"
    );
    drop((t1, fl));
    verify_multi_key_lookahead_parity(&mut storage, &mut t1_buf, &fps, &pool);
}

#[test]
fn machine_cost_ratios_adjust_front_thresholds() {
    assert_eq!(snap_cost_ratio(1.05), 1.0);
    assert_eq!(snap_cost_ratio(0.5), 0.5);
    assert_eq!(light_dense_on(&CostRatios::ONE), 3);
    assert_eq!(light_way_rows_per_code_on(&CostRatios::ONE), 4);

    let gather_fast = CostRatios([1.0, 0.5, 1.0]);
    assert_eq!(light_dense_on(&gather_fast), 2);
    let update_slow = CostRatios([1.0, 1.0, 2.0]);
    assert_eq!(light_way_rows_per_code_on(&update_slow), 2);

    let facts = FrontCostFacts::from_topology_and_ratios(32 << 10, 2, &CostRatios([1.0, 0.5, 2.0]));
    assert_eq!(facts.l1_share_bytes, 16 << 10);
    assert_eq!(facts.ways_max_codes(), 1_024);
    assert_eq!(facts.light_dense, 2);
    assert_eq!(facts.way_rows_per_code, 2);

    let host = FrontCostFacts::detect_host();
    assert!(host.l1_share_bytes >= 16);
    assert!(host.light_dense >= 1);
    assert!(host.way_rows_per_code >= 1);
    let _ = CostAnchor::Read;
}

/// Claim admission is strictly two-path: `FrontLight` takes an amortized
/// claim over `1..=LIGHT_MAX_CODES` codes whose counts fit its storage, and
/// every other claim (low reuse, an empty or oversized dictionary, or refused
/// scratch) streams direct records.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn single_claim_route_admits_by_reuse_and_budget() {
    use super::SingleClaimRoute::{Direct, Front};

    let (_, plan) = single_str_layout();
    let max = LIGHT_MAX_CODES;
    let (max_rows, max_words) = (max as u64, max);
    for (front_words, rows, dict_len, want) in [
        (65_536, 4_096, 4_096, Front),
        (65_536, 1_366, 4_096, Front),
        (65_536, 1_365, 4_096, Direct),
        (1_024, 4_096, 4_096, Direct),
        (0, 4_096, 4_096, Direct),
        (max_words, max_rows, max, Front),
        (max_words, max_rows / 3, max, Direct),
        (max_words - 2, max_rows, max, Direct),
        (usize::MAX, u64::MAX, max + 1, Direct),
        (usize::MAX, u64::MAX, 1 << 21, Direct),
        (65_536, 4_096, 0, Direct),
    ] {
        let got = plan.single_claim_route(front_words, rows, dict_len);
        assert_eq!(got, want, "front={front_words} rows={rows} dict={dict_len}");
    }
}

/// Collects `(code, rows)` runs and the row-invalid count from one tile.
///
/// # Panics
///
/// Panics if [`super::for_each_code_run`] rejects the tile.
fn collect_code_runs(codes: &[u32], validity: TileValidity<'_>) -> (Vec<(u32, u64)>, usize) {
    let mut runs = Vec::new();
    let nulls = super::for_each_code_run(codes, validity, &[], |code, rows| {
        runs.push((code, rows));
        Ok(())
    })
    .expect("runs");
    (runs, nulls)
}

/// A 1-row-per-code tile visits every code once, a highly repeated tile
/// collapses to one weighted run, masked rows are counted without splitting
/// the run around them, and codes past a short mask count as invalid.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn code_runs_collapse_repeats_and_count_invalid_rows() {
    let unique: Vec<u32> = (0..1_024).collect();
    let (runs, nulls) = collect_code_runs(&unique, TileValidity::AllValid);
    assert_eq!((runs.len(), nulls), (1_024, 0));
    assert!(
        runs.iter()
            .zip(0_u32..)
            .all(|(&run, code)| run == (code, 1))
    );
    let repeated = [7_u32; 1_024];
    assert_eq!(
        collect_code_runs(&repeated, TileValidity::AllValid),
        (vec![(7, 1_024)], 0)
    );
    let mask = [true, false, true, true, true, true];
    let (runs, nulls) = collect_code_runs(&[3, 3, 9, 3, 3, 5, 5], TileValidity::Mask(&mask));
    assert_eq!((runs, nulls), (vec![(3, 1), (9, 1), (3, 2), (5, 1)], 2));
    let gap = [true, false, true];
    assert_eq!(
        collect_code_runs(&[4, 8, 4], TileValidity::Mask(&gap)),
        (vec![(4, 2)], 1)
    );
    assert_eq!(
        collect_code_runs(&[1, 2], TileValidity::AllNull),
        (Vec::new(), 2)
    );
    assert_eq!(
        collect_code_runs(&[], TileValidity::AllValid),
        (Vec::new(), 0)
    );
}

/// A refusing visitor stops the walk: earlier runs were visited exactly once
/// and no later run is visited.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn code_runs_stop_at_first_visitor_error() {
    let mut seen = Vec::new();
    let res = super::for_each_code_run(
        &[1, 1, 2, 3, 3],
        TileValidity::AllValid,
        &[],
        |code, rows| {
            seen.push((code, rows));
            if code == 2 {
                return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
            }
            Ok(())
        },
    );
    assert!(matches!(res, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(seen, vec![(1, 2), (2, 1)]);
}

/// A warm depot slab up to twice the request (3 MiB parked, 1.5 MiB wanted) is
/// trimmed to exactly the requested words before use, so the warm checkout
/// charges what a cold one does and the trimmed half returns to the pool for
/// a peer worker instead of riding along.
///
/// # Panics
///
/// Panics if a checkout fails or a capacity or charge differs.
#[test]
fn bounded_scratch_checkout_trims_oversized_warm_slabs() {
    use crate::oracle::engine::block_store::SlabDepot;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let words = 196_608;
    let (cold, cold_res) =
        super::checkout_bounded_scratch(&SlabDepot::new(&pool), words, "cold", &pool)
            .expect("cold");
    assert_eq!((cold.capacity(), cold_res.reserved()), (words, words * 8));
    drop((cold, cold_res));
    // Oversized cross-class slab (3 MiB > 2 MiB class) is skipped by the depot.
    let depot = SlabDepot::new(&pool);
    let (big, big_res) = depot
        .checkout_scratch(2 * words, "big", &pool)
        .expect("big");
    depot.checkin(big, big_res);
    let big_total = pool.reserved();
    let (warm, warm_res) =
        super::checkout_bounded_scratch(&depot, words, "warm", &pool).expect("warm");
    assert_eq!((warm.capacity(), warm_res.reserved()), (words, words * 8));
    assert_eq!(pool.reserved(), big_total + words * 8);
    drop((warm, warm_res, depot));
    // Same-4KiB-class larger slab is reused and trimmed in place.
    let depot2 = SlabDepot::new(&pool);
    let unaligned = words - 100;
    let (same, same_res) = depot2.checkout_scratch(words, "same", &pool).expect("same");
    depot2.checkin(same, same_res);
    let same_total = pool.reserved();
    let (trimmed, trim_res) =
        super::checkout_bounded_scratch(&depot2, unaligned, "trim", &pool).expect("trim");
    assert_eq!(
        (trimmed.capacity(), trim_res.reserved()),
        (unaligned, unaligned * 8)
    );
    assert_eq!(pool.reserved(), same_total - (words - unaligned) * 8);
    drop((trimmed, trim_res, depot2));
    assert_eq!(pool.reserved(), 0);
}

/// Only the single non-nullable `[fp_lo, fp_hi, count, rep]` plan takes the
/// compact counted writer; nullable, non-null-counting, and multi-key plans
/// keep opening full records.
#[test]
fn compact_counted_plan_is_exactly_the_four_word_count_rep_layout() {
    let kinds = [SlotKind::Count, SlotKind::MinCode];
    let compact = RecordDesc::try_new(2, 2, &kinds, Some(0), false).expect("compact desc");
    let cost = FrontCostFacts::reference();
    let plan = |desc: &RecordDesc, rep, nonnull, nullable| {
        FrontPlan::single_str(desc.clone(), 0, rep, nonnull, nullable, 64, cost).expect("plan")
    };
    assert!(plan(&compact, Some(1), None, false).is_compact_counted());
    assert!(
        !plan(&compact, None, None, false).is_compact_counted(),
        "no representative slot"
    );
    assert!(
        !single_str_layout().1.is_compact_counted(),
        "nullable key words"
    );
    let with_nonnull = [SlotKind::Count, SlotKind::MinCode, SlotKind::Count];
    let wide = RecordDesc::try_new(2, 2, &with_nonnull, Some(0), false).expect("wide desc");
    assert!(
        !plan(&wide, Some(1), Some(2), false).is_compact_counted(),
        "non-null count"
    );
    let mut storage = vec![0_u64; 4_096];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let (_, two_key) = open_two_key_front_light(&mut storage, &pool);
    assert!(!two_key.plan.is_compact_counted(), "multi-key");
}

/// One single-key window fed to [`run_light_walks`].
struct LightWalk<'a, C = u32> {
    /// Part the window's claim belongs to.
    part_id: u32,
    /// Entries in the key's dictionary.
    dict_len: usize,
    /// Fingerprint source of the key's dictionary.
    fingerprints: CodeFingerprints,
    /// Dictionary codes of every row.
    codes: &'a [C],
    /// Row-level validity of `codes`.
    validity: TileValidity<'a>,
    /// Rows of `codes` the window covers.
    bounds: std::ops::Range<usize>,
    /// Selected rows, or `None` for every row in `bounds`.
    selection: Option<&'a [u32]>,
}

impl<'a, C> LightWalk<'a, C> {
    /// Builds a row-valid, selection-free window over `bounds` of `codes`
    /// backed by the production `binding`.
    fn binding(
        binding: &Arc<PreparedDictBinding>,
        codes: &'a [C],
        bounds: std::ops::Range<usize>,
    ) -> Self {
        Self {
            part_id: 0,
            dict_len: binding.dict_len(),
            fingerprints: CodeFingerprints::Binding(Arc::clone(binding)),
            codes,
            validity: TileValidity::AllValid,
            bounds,
            selection: None,
        }
    }
}

/// Folded `[fp_lo, fp_hi, null_flag] -> (count, rep)` groups.
type FoldedGroups = BTreeMap<[u64; 3], (u64, CodeRepresentative)>;

/// Pre-flush 4-way counters `[code][row & 3]` and row-`NULL` count of a bound part.
type PreFlushLanes = (Vec<[u32; 4]>, u64);

/// Reads `fl`'s bound 4-way part's lane counters before flush; `None` when no
/// part is bound or it counts one-way.
fn pre_flush_lanes(fl: &mut FrontLight<'_>) -> Option<PreFlushLanes> {
    let bound = fl.bound.as_ref().filter(|b| b.four_way)?;
    let (dict_len, nulls) = (bound.product, bound.null_count);
    let words = fl.storage.words();
    let lanes = (0..dict_len)
        .map(|code| std::array::from_fn(|lane| T1::read_u32(words, 0, lane * dict_len + code)))
        .collect();
    Some((lanes, nulls))
}

/// Feeds `walks` through one single-key `FrontLight` over `(desc, plan)` (one
/// bound part per `part_id`), runs `before_flush` on it, then flushes it into
/// a fresh store, returning the last part's pre-flush lanes (`None` unless
/// every window counted 4-way) and the store.
///
/// # Errors
///
/// Propagates `consume`, `finish`, or `T1` errors (cancellation, invalid
/// codes, unexpected `NULL`).
///
/// # Panics
///
/// Panics if a window is declined instead of consumed.
fn flush_light_walks<C: Copy + Into<u32>>(
    walks: Vec<LightWalk<'_, C>>,
    (desc, plan): (&RecordDesc, FrontPlan),
    before_flush: impl FnOnce(&mut FrontLight<'_>),
    pool: &Arc<dyn MemoryPool>,
) -> Result<(Option<PreFlushLanes>, BlockStore), DataFusionError> {
    let mut t1_buf = vec![0_u64; 16_384];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, desc, pool);
    let mut storage = vec![0_u64; 4_096];
    let mut fl = FrontLight::try_open(&mut storage, plan)?;
    let mut lanes = None;
    let mut four_way = true;
    for walk in walks {
        let kw = CodeKeyWindow {
            codes: walk.codes,
            validity: walk.validity,
            dict_len: walk.dict_len,
            dict_id: u64::from(walk.part_id) + 1,
            dict_validity: DictEntryValidity::AllValid,
            fingerprints: walk.fingerprints,
        };
        let rows = walk.selection.map_or(walk.bounds.len(), <[u32]>::len);
        let win = CodeWindow {
            part_id: walk.part_id,
            claim_rows: 4_096,
            window_rows: rows as u64,
            bounds: walk.bounds,
            selection: walk.selection,
            keys: std::slice::from_ref(&kw),
        };
        assert_eq!(
            fl.consume(win, &mut t1, &mut store)?,
            FrontDecision::Consumed
        );
        lanes = pre_flush_lanes(&mut fl);
        four_way &= lanes.is_some();
    }
    before_flush(&mut fl);
    fl.finish(&mut t1, &mut store)?;
    t1.finish(&mut store)?;
    Ok((lanes.filter(|_| four_way), store))
}

/// Runs `walks` through the nullable single-key layout and folds the groups.
///
/// # Errors
///
/// Propagates [`flush_light_walks`] errors.
///
/// # Panics
///
/// Panics if a window is declined or the store fails to fold.
fn run_light_walks<C: Copy + Into<u32>>(
    walks: Vec<LightWalk<'_, C>>,
    cancel: Option<CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
) -> Result<(Option<PreFlushLanes>, FoldedGroups), DataFusionError> {
    let (desc, plan) = single_str_layout();
    let (lanes, store) = flush_light_walks(walks, (&desc, plan.with_cancel(cancel)), |_| {}, pool)?;
    Ok((lanes, fold_single_partition(&desc, &store, pool)))
}

/// Builds a production [`PreparedDictBinding`] over nullable string `entries`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if the binding fails to build.
fn nullable_binding(entries: &[Option<&str>]) -> Result<Arc<PreparedDictBinding>, DataFusionError> {
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let values =
        vortex::array::arrays::VarBinViewArray::from_iter_nullable_str(entries.iter().copied())
            .into_array();
    let opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, false);
    Ok(Arc::new(PreparedDictBinding::from_values_array(
        &values, opts, &mut ctx,
    )?))
}

/// Row-at-a-time oracle: counts each kept row's complete key image, folding
/// null dictionary entries into the `[0, 0, 1]` group.
///
/// # Panics
///
/// Panics if a row indexes past `codes`.
fn oracle_counts(
    binding: &PreparedDictBinding,
    codes: &[u32],
    rows: impl Iterator<Item = usize>,
) -> BTreeMap<[u64; 3], u64> {
    let mut out = BTreeMap::new();
    for row in rows {
        let key = binding
            .fingerprint(codes[row])
            .map_or([0, 0, 1], |fp| [fp[0], fp[1], 0]);
        *out.entry(key).or_insert(0) += 1;
    }
    out
}

/// Drops representatives so folded groups compare against [`oracle_counts`].
fn counts_only(groups: &FoldedGroups) -> BTreeMap<[u64; 3], u64> {
    groups.iter().map(|(k, v)| (*k, v.0)).collect()
}

/// Eight-entry nullable dictionary with an empty string and two `NULL`s.
const NULLABLE_ENTRIES: [Option<&str>; 8] = [
    Some("a"),
    None,
    Some("c"),
    Some(""),
    Some("e"),
    None,
    Some("g"),
    Some("h"),
];

/// A production binding runs the unchecked 4-way loop over an unaligned
/// start and tails of 1, 2, and 3 rows: before flush every row sits in lane
/// `row & 3` of its code, null dictionary entries included, with no row
/// `NULL`s, and the checked loop (forced by an all-true row mask) fills the
/// same lanes. Both fold null entries into the `NULL` group at flush and
/// match a row-at-a-time oracle.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn production_binding_four_way_matches_checked_path_and_oracle() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let binding = nullable_binding(&NULLABLE_ENTRIES)?;
    let codes: Vec<u32> = (0..203_u32).map(|i| (i * 5 + i / 7) % 8).collect();
    let all_true = vec![true; codes.len()];
    let windows = [1..54, 54..108, 108..203];
    let fast_walks = windows
        .iter()
        .map(|w| LightWalk::binding(&binding, &codes, w.clone()))
        .collect();
    let checked_walks = windows
        .iter()
        .map(|w| LightWalk {
            validity: TileValidity::Mask(&all_true),
            ..LightWalk::binding(&binding, &codes, w.clone())
        })
        .collect();
    let (fast_lanes, fast) = run_light_walks(fast_walks, None, &pool)?;
    let (checked_lanes, checked) = run_light_walks(checked_walks, None, &pool)?;
    let nulls = (1..203).filter(|&r| matches!(codes[r], 1 | 5)).count() as u64;
    assert!(nulls > 0);
    let mut want = vec![[0_u32; 4]; NULLABLE_ENTRIES.len()];
    for row in 1..203 {
        want[codes[row] as usize][row & 3] += 1;
    }
    let Some(fast_lanes) = fast_lanes else {
        panic!("fast run counts 4-way");
    };
    assert_eq!(fast_lanes, (want.clone(), 0), "unchecked loop lanes");
    let Some(checked_lanes) = checked_lanes else {
        panic!("checked run counts 4-way");
    };
    assert_eq!(checked_lanes, (want, 0), "checked loop lanes");
    assert_eq!(fast, checked);
    let oracle = oracle_counts(&binding, &codes, 1..203);
    assert_eq!(counts_only(&fast), oracle);
    assert_eq!(oracle.get(&[0, 0, 1]), Some(&nulls));
    assert_eq!(fast.values().map(|v| v.0).sum::<u64>(), 202);
    Ok(())
}

/// Selection masks and row masks over a production binding take the checked
/// 4-way loop and match the row-at-a-time oracle over exactly the kept rows.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn production_binding_selection_and_row_mask_match_oracle() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let binding = nullable_binding(&NULLABLE_ENTRIES)?;
    let codes: Vec<u32> = (0..150_u32).map(|i| (i * 3 + 1) % 8).collect();
    let valids: Vec<bool> = (0..150).map(|i| i % 11 != 4).collect();
    let selection: Vec<u32> = (0..150_u32).filter(|i| i % 3 != 1).collect();
    let selected = LightWalk {
        selection: Some(&selection),
        ..LightWalk::binding(&binding, &codes, 0..150)
    };
    let (lanes, sel_out) = run_light_walks(vec![selected], None, &pool)?;
    assert!(lanes.is_some());
    let sel_rows = selection.iter().map(|&r| r as usize);
    assert_eq!(
        counts_only(&sel_out),
        oracle_counts(&binding, &codes, sel_rows)
    );

    let masked = LightWalk {
        validity: TileValidity::Mask(&valids),
        ..LightWalk::binding(&binding, &codes, 3..150)
    };
    let (_, mask_out) = run_light_walks(vec![masked], None, &pool)?;
    let mut oracle = oracle_counts(&binding, &codes, (3..150).filter(|&r| valids[r]));
    let row_nulls = (3..150).filter(|&r| !valids[r]).count() as u64;
    *oracle.entry([0, 0, 1]).or_insert(0) += row_nulls;
    assert_eq!(counts_only(&mask_out), oracle);
    Ok(())
}

/// The unchecked 4-way loop rejects an out-of-range code in a full chunk and
/// in a tail, and a cancelled query stops before counting.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn production_binding_four_way_rejects_invalid_codes_and_cancellation()
-> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let binding = nullable_binding(&NULLABLE_ENTRIES)?;
    for bad_row in [6_usize, 41] {
        let mut codes: Vec<u32> = (0..42_u32).map(|i| i % 8).collect();
        codes[bad_row] = 8;
        let walk = LightWalk::binding(&binding, &codes, 0..42);
        let err = run_light_walks(vec![walk], None, &pool).expect_err("invalid code");
        assert!(
            matches!(&err, DataFusionError::Execution(m) if m.contains("dict_len 8")),
            "row {bad_row}: {err}"
        );
    }
    let codes: Vec<u32> = (0..64_u32).map(|i| i % 8).collect();
    let token = CancellationToken::new();
    token.cancel();
    let walk = LightWalk::binding(&binding, &codes, 0..64);
    assert!(run_light_walks(vec![walk], Some(token), &pool).is_err());
    Ok(())
}

/// A query cancelled after every window counted fails at flush instead of
/// emitting partial groups.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn production_binding_cancellation_after_accumulation_fails_flush() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let binding = nullable_binding(&NULLABLE_ENTRIES)?;
    let codes: Vec<u32> = (0..64_u32).map(|i| i % 8).collect();
    let token = CancellationToken::new();
    let (desc, plan) = single_str_layout();
    let walk = LightWalk::binding(&binding, &codes, 0..64);
    let cancel_after_counting = |fl: &mut FrontLight<'_>| {
        let counted = pre_flush_lanes(fl).map(|(l, _)| l.iter().flatten().sum::<u32>());
        assert_eq!(counted, Some(64), "every row counted before cancellation");
        token.cancel();
    };
    let layout = (&desc, plan.with_cancel(Some(token.clone())));
    let Err(err) = flush_light_walks(vec![walk], layout, cancel_after_counting, &pool) else {
        panic!("cancelled flush succeeded");
    };
    assert!(
        matches!(&err, DataFusionError::Execution(m) if m.contains("cancelled")),
        "{err}"
    );
    Ok(())
}

/// A non-nullable compact key whose dictionary holds a `NULL` entry fails at
/// flush with the unexpected-`NULL` error instead of emitting a `NULL` group,
/// while the same dictionary flushes when no row references a `NULL` entry.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn non_nullable_compact_key_rejects_null_dictionary_entry() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let binding = nullable_binding(&NULLABLE_ENTRIES)?;
    let kinds = [SlotKind::Count, SlotKind::MinCode];
    let desc = RecordDesc::try_new(2, 2, &kinds, Some(0), false)?;
    let cost = FrontCostFacts::reference();
    let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, false, 4_096, cost);
    let plan = plan?;
    assert!(plan.is_compact_counted());
    let with_null: Vec<u32> = (0..64_u32).map(|i| i % 8).collect();
    let walk = LightWalk::binding(&binding, &with_null, 0..64);
    let Err(err) = flush_light_walks(vec![walk], (&desc, plan.clone()), |_| {}, &pool) else {
        panic!("NULL entry on a non-nullable key flushed");
    };
    assert!(
        matches!(&err, DataFusionError::Execution(m) if m.contains("unexpected NULL")),
        "{err}"
    );
    let no_null: Vec<u32> = (0..64_u32)
        .map(|i| [0, 2, 3, 4, 6, 7][i as usize % 6])
        .collect();
    let walk = LightWalk::binding(&binding, &no_null, 0..64);
    let (_, store) = flush_light_walks(vec![walk], (&desc, plan), |_| {}, &pool)?;
    assert_eq!(store.total_records(), 6);
    Ok(())
}

/// Two files whose dictionaries assign the same strings different codes merge
/// each string into one group with the combined count, at `u8` as at `u32`.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn cross_file_dictionaries_with_different_codes_merge_identical_strings()
-> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let file0 = nullable_binding(&[Some("x"), Some("y"), Some("z")])?;
    let file1 = nullable_binding(&[Some("z"), None, Some("x"), Some("y")])?;
    let codes0_8: Vec<u8> = (0..3).cycle().take(30).collect();
    let codes1_8: Vec<u8> = (0..4).cycle().take(41).collect();
    let codes0: Vec<u32> = codes0_8.iter().map(|&c| c.into()).collect();
    let codes1: Vec<u32> = codes1_8.iter().map(|&c| c.into()).collect();
    let walks = vec![
        LightWalk::binding(&file0, &codes0, 0..30),
        LightWalk {
            part_id: 1,
            ..LightWalk::binding(&file1, &codes1, 0..41)
        },
    ];
    let (lanes, out) = run_light_walks(walks, None, &pool)?;
    assert!(lanes.is_some());
    let key = |b: &PreparedDictBinding, code| {
        b.fingerprint(code).map_or_else(
            || panic!("code {code} is a valid entry"),
            |f| [f[0], f[1], 0],
        )
    };
    let (x, y, z) = (key(&file0, 0), key(&file0, 1), key(&file0, 2));
    assert_eq!((key(&file1, 2), key(&file1, 3), key(&file1, 0)), (x, y, z));
    assert_eq!(out.len(), 4, "x, y, z, and NULL");
    assert_eq!(out.get(&x), Some(&(10 + 10, CodeRepresentative::new(0, 0))));
    assert_eq!(out.get(&y).map(|v| v.0), Some(10 + 10));
    assert_eq!(out.get(&z).map(|v| v.0), Some(10 + 11));
    assert_eq!(out.get(&[0, 0, 1]).map(|v| v.0), Some(10));
    let narrow = vec![
        LightWalk::binding(&file0, &codes0_8, 0..30),
        LightWalk {
            part_id: 1,
            ..LightWalk::binding(&file1, &codes1_8, 0..41)
        },
    ];
    assert_eq!(
        run_light_walks(narrow, None, &pool)?,
        (lanes, out),
        "u8 codes"
    );
    Ok(())
}

/// Fingerprints that collide in their low 64 bits stay distinct groups
/// because the flush emits the complete 128-bit identity.
///
/// # Panics
///
/// Panics if an assertion does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError`] if fixture setup fails.
#[test]
fn forced_low_word_collisions_keep_distinct_complete_keys() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let fps: Arc<[[u64; 2]]> = Arc::from(vec![[7, 1], [7, 2], [7, 3], [8, 1]]);
    let codes: Vec<u32> = (0..37_u32).map(|i| i % 4).collect();
    let walk = LightWalk {
        part_id: 0,
        dict_len: 4,
        fingerprints: CodeFingerprints::ArcSlice(Arc::clone(&fps)),
        codes: &codes,
        validity: TileValidity::AllValid,
        bounds: 0..37,
        selection: None,
    };
    let (lanes, out) = run_light_walks(vec![walk], None, &pool)?;
    assert!(lanes.is_some());
    let counts = counts_only(&out);
    let expected: BTreeMap<[u64; 3], u64> = [
        ([7, 1, 0], 10),
        ([7, 2, 0], 9),
        ([7, 3, 0], 9),
        ([8, 1, 0], 9),
    ]
    .into_iter()
    .collect();
    assert_eq!(counts, expected);
    Ok(())
}

/// Compact `(count, representative)` groups keyed by fingerprint.
type CompactGroups = BTreeMap<[u64; 2], (u64, u64)>;

/// Flushes `codes` (all valid, part `0`) through one compact counted
/// single-key `FrontLight` sized by `(dict_len, groups, claim_rows)`, then
/// folds every stored `[fp_lo, fp_hi, count, rep]` record by fingerprint
/// (summed count, minimum representative); also returns whether `T1` ended
/// in bypass.
///
/// # Panics
///
/// Panics if the plan is not compact counted, `T1` opens in bypass, or the
/// window is not consumed.
///
/// # Errors
///
/// Propagates a setup, consume, flush, or visit failure.
fn run_compact_walk<C: Copy + Into<u32>>(
    codes: &[C],
    fps: &Arc<[[u64; 2]]>,
    (dict_len, groups, claim_rows): (usize, u64, u64),
    pool: &Arc<dyn MemoryPool>,
) -> Result<(bool, CompactGroups), DataFusionError> {
    let kinds = [SlotKind::Count, SlotKind::MinCode];
    let desc = RecordDesc::try_new(2, 2, &kinds, Some(0), false)?;
    let cost = FrontCostFacts::reference();
    let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, false, groups, cost)?;
    assert!(plan.is_compact_counted());
    let mut t1_buf = vec![0_u64; 4_096];
    let t1_plan = T1Plan {
        machine: MachineFacts::reference(),
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
    assert!(!t1.is_bypass(), "T1 opens probing");
    let mut store = BlockStore::new(8, 4, TrackedReservation::new("fl_compact", pool))?;
    let mut storage = vec![0_u64; 131_072];
    let mut fl = FrontLight::try_open(&mut storage, plan)?;
    let kw = valid_kw(&[], dict_len, 1, fps).retyped(codes);
    let win = CodeWindow {
        part_id: 0,
        claim_rows,
        window_rows: codes.len() as u64,
        bounds: 0..codes.len(),
        selection: None,
        keys: std::slice::from_ref(&kw),
    };
    assert_eq!(
        fl.consume(win, &mut t1, &mut store)?,
        FrontDecision::Consumed
    );
    fl.finish(&mut t1, &mut store)?;
    let bypass = t1.is_bypass();
    t1.finish(&mut store)?;
    let mut groups = CompactGroups::new();
    for part in 0..8 {
        store.visit_partition(part, &mut |words| {
            for r in words.as_chunks::<4>().0 {
                let g = groups.entry([r[0], r[1]]).or_insert((0, u64::MAX));
                *g = (g.0 + r[2], g.1.min(r[3]));
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })?;
    }
    Ok((bypass, groups))
}

/// Compact counted conversion delivers exactly the row oracle's per-code
/// counts with each code's own representative over the 4-way, sparse, and
/// dense walks while `T1` stays held (20 codes, home prefetch live), and over
/// the sparse and dense walks of 20,000 codes that drive `T1` from held
/// probing into bypass mid-flush (prefetch suppressed, records appended
/// straight into their partition slots); `u16` code slices match `u32`.
///
/// # Panics
///
/// Panics if a sizing's groups differ from the oracle, its bypass flag
/// differs from the expected one, or its `u16` run differs.
///
/// # Errors
///
/// Propagates a [`run_compact_walk`] failure.
#[test]
fn compact_walks_match_oracle_across_held_to_bypass() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let fps = make_fps(100_000, 11);
    let oracle = |codes: &[u32]| {
        let mut want = CompactGroups::new();
        for &code in codes {
            let rep = CodeRepresentative::new(0, code).word();
            want.entry(fps[code as usize]).or_insert((0, rep)).0 += 1;
        }
        want
    };
    let few: Vec<u32> = (0..300_u32).map(|i| (i * 7) % 20).collect();
    let many: Vec<u32> = (0..20_000_u32).map(|i| (i * 7_919) % 20_000).collect();
    let few_sizings = [(64, 64, 300), (5_000, 5_000, 5_000), (55, 5_000, 300)];
    let many_sizings = [(100_000, 100_000, 100_000), (20_000, 20_000, 20_000)];
    for (codes, sizings) in [(&few, &few_sizings[..]), (&many, &many_sizings[..])] {
        let want = oracle(codes);
        let want_bypass = codes.len() > 300;
        let narrow = codes
            .iter()
            .map(|&c| u16::try_from(c))
            .collect::<Result<Vec<_>, _>>();
        let narrow = narrow.map_err(|e| DataFusionError::External(Box::new(e)))?;
        for &sizing in sizings {
            let (bypass, got) = run_compact_walk(codes, &fps, sizing, &pool)?;
            assert_eq!(got, want, "sizing {sizing:?}");
            assert_eq!(bypass, want_bypass, "sizing {sizing:?}");
            assert_eq!(
                run_compact_walk(&narrow, &fps, sizing, &pool)?,
                (bypass, got)
            );
        }
    }
    Ok(())
}

/// Every stored word of `store`'s eight partitions, in partition and
/// delivery order.
///
/// # Errors
///
/// Propagates a visit failure.
fn stored_parts(store: &BlockStore) -> Result<[Vec<u64>; 8], DataFusionError> {
    let mut parts: [Vec<u64>; 8] = Default::default();
    for (part, words) in (0_u32..).zip(&mut parts) {
        store.visit_partition(part, &mut |w| {
            words.extend_from_slice(w);
            Ok(std::ops::ControlFlow::Continue(()))
        })?;
    }
    Ok(parts)
}

/// A [`CompactCountWriter`] over a probing 4-word `T1`, fed 64-record runs
/// through [`CompactCountWriter::push_all`], folds duplicate keys while held,
/// switches to its bypass writer mid-run on the push that enters bypass, and
/// stores exactly what [`T1::push_cancellable`] stores. Every input count
/// fits `u32`, so held folds whose sums pass `u32::MAX` prove the count
/// carries into 64 bits instead of overflowing, and every key's stored total
/// equals its 64-bit input sum.
///
/// # Panics
///
/// Panics if the writer's bypass transition, stored words, count carry, or
/// per-key totals differ from the expectation.
///
/// # Errors
///
/// Propagates a setup, push, flush, or visit failure.
#[test]
fn compact_count_writer_holds_then_bypasses_like_push() -> Result<(), DataFusionError> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let kinds = [SlotKind::Count, SlotKind::MinCode];
    let desc = RecordDesc::try_new(2, 2, &kinds, Some(0), false)?;
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let recs: Vec<[u64; 4]> = (0..50_000_u64)
        .map(|i| {
            let k = if i < 2_000 { i % 64 } else { i };
            let count = u64::from(u32::MAX) - i % 3;
            [
                k.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                k ^ 0x55,
                count,
                90_000 - i,
            ]
        })
        .collect();
    let mut want = BTreeMap::<[u64; 2], u64>::new();
    for r in &recs {
        *want.entry([r[0], r[1]]).or_default() += r[2];
    }
    let (mut s_r, mut s_w) = (vec![0_u64; (256 << 10) / 8], vec![0_u64; (256 << 10) / 8]);
    let mut t_r = T1::try_open(&mut s_r, &desc, plan)?;
    let mut t_w = T1::try_open(&mut s_w, &desc, plan)?;
    let mut store_r = BlockStore::new(8, 4, TrackedReservation::new("cc_ref", &pool))?;
    let mut store_w = BlockStore::new(8, 4, TrackedReservation::new("cc_writer", &pool))?;
    let mut writer = CompactCountWriter::open(&mut t_w);
    assert!(!writer.is_bypass());
    for rec in &recs {
        t_r.push_cancellable(rec, &mut store_r, None)?;
    }
    for run in recs.chunks(64) {
        let mut done = 0;
        writer.push_all(run, &mut done, &mut store_w, None)?;
        assert_eq!(done, run.len());
    }
    assert!(writer.is_bypass());
    drop(writer);
    t_w.finish(&mut store_w)?;
    t_r.finish(&mut store_r)?;
    let stored = stored_parts(&store_w)?;
    assert_eq!(stored, stored_parts(&store_r)?);
    let (mut got, mut carried) = (BTreeMap::<[u64; 2], u64>::new(), false);
    for r in stored.iter().flat_map(|words| words.as_chunks::<4>().0) {
        carried |= r[2] > u64::from(u32::MAX);
        *got.entry([r[0], r[1]]).or_default() += r[2];
    }
    assert!(carried, "held folds carry counts past u32::MAX");
    assert_eq!(got, want);
    Ok(())
}

/// [`T1Writer::prefetch_home`], the noncompact single-key lookahead, builds
/// its key image only while `T1` is held: a probing writer calls the image
/// closure once, a bypass writer never.
///
/// # Panics
///
/// Panics if either writer's image-closure call count differs.
///
/// # Errors
///
/// Propagates a setup failure.
#[test]
fn writer_prefetch_home_loads_image_only_while_held() -> Result<(), DataFusionError> {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false)?;
    let bypass = T1BypassPolicy {
        declared_bypass: true,
        ..T1BypassPolicy::default()
    };
    let held = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let mut loads = [0_usize; 2];
    for (policy, n) in [held.policy, bypass].into_iter().zip(&mut loads) {
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, T1Plan { policy, ..held })?;
        t1.writer(None).prefetch_home(|| {
            *n += 1;
            Some(KeyHash::of(&[7]))
        });
    }
    assert_eq!(loads, [1, 0]);
    Ok(())
}

/// Multi-key dense and sparse flushes past the [`LIGHT_PF`] home lookahead
/// into a held `T1` still emit every touched tuple exactly once, keyed by
/// both codes' fingerprints with that tuple's input row count.
///
/// # Panics
///
/// Panics if a scenario misses its intended walk, `T1` opens in bypass, the
/// window is not consumed, a tuple is emitted twice, or the emitted keys and
/// counts differ from the input oracle.
///
/// # Errors
///
/// Propagates a setup, consume, flush, or visit failure.
#[test]
fn multi_key_held_home_lookahead_emits_every_tuple() -> Result<(), DataFusionError> {
    let desc = RecordDesc::try_new(4, 4, &[SlotKind::Count], Some(0), true)?;
    let kd = FrontKeyDesc {
        rep_slot: None,
        nonnull_count_slot: None,
        nullable: false,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let fps = make_fps(32, 9);
    // (dict_len, rows, tuples): 8x8 fully touched, 32x32 thinly touched.
    for (dict_len, rows, tuples) in [(8_usize, 128_u32, 64_u32), (32, 2_048, 40)] {
        let plan = FrontPlan::try_new(
            desc.clone(),
            0,
            &[kd, kd],
            u64::from(tuples),
            FrontCostFacts::reference(),
        )?;
        let len = u32::try_from(dict_len).map_err(|e| DataFusionError::External(e.into()))?;
        let dense = plan
            .cost
            .dense_on_flush(tuples as usize, dict_len * dict_len);
        assert_eq!(dense, dict_len == 8, "scenario drives the intended walk");
        let a: Vec<u32> = (0..rows).map(|i| i % tuples % len).collect();
        let b: Vec<u32> = (0..rows).map(|i| i % tuples / len).collect();
        let mut t1_buf = vec![0_u64; 8_192];
        let t1_plan = T1Plan {
            machine: MachineFacts::reference(),
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        };
        let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
        let mut store = BlockStore::new(8, desc.words, TrackedReservation::new("mk_pf", &pool))?;
        assert!(!t1.is_bypass(), "T1 must probe so the home lookahead runs");
        let mut storage = vec![0_u64; 4_096];
        let mut fl = FrontLight::try_open(&mut storage, plan)?;
        let win = CodeWindow {
            part_id: 0,
            claim_rows: u64::from(rows),
            window_rows: u64::from(rows),
            bounds: 0..rows as usize,
            selection: None,
            keys: &[
                valid_kw(&a, dict_len, 1, &fps),
                valid_kw(&b, dict_len, 2, &fps),
            ],
        };
        assert_eq!(
            fl.consume(win, &mut t1, &mut store)?,
            FrontDecision::Consumed
        );
        fl.finish(&mut t1, &mut store)?;
        t1.finish(&mut store)?;
        let mut want = BTreeMap::<[u64; 4], u64>::new();
        for (&ca, &cb) in a.iter().zip(&b) {
            let (fa, fb) = (fps[ca as usize], fps[cb as usize]);
            *want.entry([fa[0], fa[1], fb[0], fb[1]]).or_default() += 1;
        }
        let mut got = BTreeMap::<[u64; 4], u64>::new();
        for rec in stored_parts(&store)?
            .iter()
            .flat_map(|w| w.chunks_exact(desc.words))
        {
            let key = [rec[0], rec[1], rec[2], rec[3]];
            let dup = got.insert(key, rec[desc.slots[0].offset]);
            assert_eq!(dup, None, "tuple {key:?} emitted twice");
        }
        assert_eq!(want.len(), tuples as usize);
        assert_eq!(got, want, "dict_len {dict_len}");
    }
    Ok(())
}

/// Opens a declared-bypass `T1` (`pbits = 3`) and `BlockStore`, so every
/// record [`FrontLight`] emits lands in the store unmerged and
/// [`BlockStore::total_records`] counts emissions.
///
/// # Panics
///
/// Panics if `T1` or the store cannot open.
fn open_bypass_t1_and_store<'a>(
    buf: &'a mut [u64],
    desc: &'a RecordDesc,
    pool: &Arc<dyn MemoryPool>,
) -> (T1<'a>, BlockStore) {
    let policy = T1BypassPolicy {
        declared_bypass: true,
        ..T1BypassPolicy::default()
    };
    let t1_plan = T1Plan {
        machine: MachineFacts::reference(),
        pinned_partition_bits: Some(3),
        policy,
        ..T1Plan::default()
    };
    let t1 = T1::try_open(buf, desc, t1_plan).expect("t1");
    let store =
        BlockStore::new(8, desc.words, TrackedReservation::new("fl_test", pool)).expect("store");
    (t1, store)
}

/// Builds a contiguous single-key window over every row of `kw`.
fn whole_window<'a>(part_id: u32, claim_rows: u64, kw: &'a CodeKeyWindow<'a>) -> CodeWindow<'a> {
    let rows = kw.codes.len();
    CodeWindow {
        part_id,
        claim_rows,
        window_rows: rows as u64,
        bounds: 0..rows,
        selection: None,
        keys: std::slice::from_ref(kw),
    }
}

/// Declined and empty windows between compatible windows of one dictionary
/// leave its part bound, so the resumed part keeps counting and each touched
/// code reaches `T1` once when another dictionary (the same values in reverse
/// code order) binds. The reordered codes count under their own part and meet
/// the original codes only by fingerprint.
///
/// # Panics
///
/// Panics if a window is not consumed or declined as expected, a declined
/// window changes the bound rows, a code is emitted twice, or the folded
/// groups differ.
#[test]
fn declined_windows_keep_bound_dictionary_and_codes_stay_per_dictionary() {
    use FrontDecision::{Consumed, Declined};

    let (desc, plan) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_bypass_t1_and_store(&mut t1_buf, &desc, &pool);
    let mut storage = vec![0_u64; 2_048];
    let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let fps = make_fps(16, 10);
    let reversed: Arc<[[u64; 2]]> = fps.iter().rev().copied().collect();
    let (big_fps, valids) = (make_fps(120, 11), [true, false, true]);
    let shared_a = valid_kw(&[2, 5, 5], 16, 1, &fps);
    let masked_a = CodeKeyWindow {
        validity: TileValidity::Mask(&valids),
        ..valid_kw(&[5, 9, 5], 16, 1, &fps)
    };
    let declined = valid_kw(&[3; 30], 120, 2, &big_fps);
    let empty = valid_kw(&[], 16, 4, &fps);
    let reordered = valid_kw(&[2, 13, 13], 16, 3, &reversed);
    // Steps 1-2 decline without flushing A, step 3 resumes A, step 4 rebinds.
    let steps = [
        (whole_window(0, 16, &shared_a), Consumed, Some(3)),
        (whole_window(1, 30, &declined), Declined, Some(3)),
        (whole_window(4, 16, &empty), Declined, Some(3)),
        (whole_window(0, 16, &masked_a), Consumed, Some(5)),
        (whole_window(2, 16, &reordered), Consumed, Some(3)),
    ];
    for (step, (window, decision, bound_rows)) in steps.into_iter().enumerate() {
        let got = fl.consume(window, &mut t1, &mut store).expect("consume");
        assert_eq!(got, decision, "step {step}");
        assert_eq!(
            fl.bound_counted_rows_mut().copied(),
            bound_rows,
            "step {step}"
        );
    }
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");
    // A emits codes 2 and 5 and its NULL once; the reordered part emits 2 and 13.
    assert_eq!(store.total_records(), 5, "no code is flushed twice");

    // Reordered code 13 is A's value 2; reordered code 2 is A's value 13.
    let rec = |c: usize, n: u64, rep| ([fps[c][0], fps[c][1], 0], (n, rep));
    let expected = BTreeMap::from([
        rec(2, 3, CodeRepresentative::new(0, 2)),
        rec(5, 4, CodeRepresentative::new(0, 5)),
        rec(13, 1, CodeRepresentative::new(2, 2)),
    ]);
    let mut out = fold_single_partition(&desc, &store, &pool);
    assert_eq!(
        out.remove(&[0, 0, 1]).map(|x| x.0),
        Some(1),
        "masked row is NULL"
    );
    assert_eq!(out, expected, "declined rows are left to the caller");
}

/// A `u32` row overflow flushes and rebinds the same dictionary, and 4-way,
/// sparse 1-way with a NULL row, and dense 1-way parts flush exact counts on
/// each part's representative across layout transitions.
///
/// # Panics
///
/// Panics if a window is not consumed, the overflow does not rebind with
/// only the new rows, or the folded groups differ.
#[test]
fn overflow_and_layout_transitions_keep_exact_counts() {
    let (desc, plan) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 16_384];
    let (mut t1, mut store) = open_t1_and_store(&mut t1_buf, &desc, &pool);
    let mut storage = vec![0_u64; 4_096];
    let mut fl = FrontLight::try_open(&mut storage, plan).expect("open");
    let (fps_a, fps_b, fps_c) = (make_fps(64, 21), make_fps(3_000, 22), make_fps(30, 23));
    let a1_codes: Vec<u32> = (0..64).chain([7]).collect();
    let c_codes: Vec<u32> = (0..30).collect();
    let valids = [true, true, false];
    // (kw, part, claim): A four-way, B one-way sparse with a NULL, C one-way dense.
    let a1 = valid_kw(&a1_codes, 64, 1, &fps_a);
    let a2 = valid_kw(&[7, 7], 64, 1, &fps_a);
    let b = CodeKeyWindow {
        validity: TileValidity::Mask(&valids),
        ..valid_kw(&[7, 2_999, 0], 3_000, 2, &fps_b)
    };
    let c = valid_kw(&c_codes, 30, 3, &fps_c);
    assert_eq!(
        fl.consume(whole_window(0, 256, &a1), &mut t1, &mut store)
            .expect("a1"),
        FrontDecision::Consumed
    );
    *fl.bound_counted_rows_mut().expect("A bound") = u64::from(u32::MAX) - 1;
    assert_eq!(
        fl.consume(whole_window(0, 256, &a2), &mut t1, &mut store)
            .expect("a2"),
        FrontDecision::Consumed
    );
    assert_eq!(
        fl.bound_counted_rows_mut().copied(),
        Some(2),
        "u32 overflow flushes and rebinds A"
    );
    assert_eq!(
        fl.consume(whole_window(1, 1_000, &b), &mut t1, &mut store)
            .expect("b"),
        FrontDecision::Consumed
    );
    assert_eq!(
        fl.consume(whole_window(2, 60, &c), &mut t1, &mut store)
            .expect("c"),
        FrontDecision::Consumed
    );
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");

    let mut expected = BTreeMap::new();
    for (fps, part, codes) in [(&fps_a, 0, 0..64_u32), (&fps_c, 2, 0..30)] {
        for code in codes {
            let fp = fps[code as usize];
            expected.insert([fp[0], fp[1], 0], (1, CodeRepresentative::new(part, code)));
        }
    }
    expected.insert(
        [fps_a[7][0], fps_a[7][1], 0],
        (4, CodeRepresentative::new(0, 7)),
    );
    for code in [7_u32, 2_999] {
        let fp = fps_b[code as usize];
        expected.insert([fp[0], fp[1], 0], (1, CodeRepresentative::new(1, code)));
    }
    let mut out = fold_single_partition(&desc, &store, &pool);
    assert_eq!(
        out.remove(&[0, 0, 1]).map(|x| x.0),
        Some(1),
        "B's masked row is NULL"
    );
    assert_eq!(out, expected);
}

/// Parked counts fold by code only into a part over the same dictionary: two
/// parts over one dictionary emit each touched code once on the absorbing
/// part, while a distinct dictionary (other values under the same codes) and
/// a reordered one (the same values under reversed codes) emit on their own
/// parts, as does a fold that would overflow the `u32` counter. Parking
/// charges the pool exactly one `[code, count]` per touched code.
///
/// # Panics
///
/// Panics if a window is not consumed, a part does not park, the pool charge
/// differs, a fold changes the absorbing part's rows unexpectedly, a code is
/// emitted more than once, or the folded groups differ.
#[test]
fn parked_parts_fold_by_code_only_within_one_dictionary() {
    let (desc, plan) = single_str_layout();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut t1_buf = vec![0_u64; 8_192];
    let (mut t1, mut store) = open_bypass_t1_and_store(&mut t1_buf, &desc, &pool);
    let (fps, other) = (make_fps(16, 30), make_fps(16, 31));
    let reversed: Arc<[[u64; 2]]> = fps.iter().rev().copied().collect();
    // Parts 0, 1, and 4 share dictionary 1; 2 is distinct, 3 is reordered.
    let kws = [
        valid_kw(&[2, 5, 5], 16, 1, &fps),
        valid_kw(&[5, 9], 16, 1, &fps),
        valid_kw(&[2, 5], 16, 2, &other),
        valid_kw(&[13, 2], 16, 3, &reversed),
        valid_kw(&[9], 16, 1, &fps),
    ];
    let mut bufs = vec![vec![0_u64; 2_048]; kws.len()];
    let mut fls = Vec::new();
    for ((buf, kw), part) in bufs.iter_mut().zip(&kws).zip(0_u32..) {
        let mut fl = FrontLight::try_open(buf, plan.clone()).expect("open");
        let got = fl.consume(whole_window(part, 16, kw), &mut t1, &mut store);
        assert_eq!(got.expect("consume"), FrontDecision::Consumed);
        fls.push(fl);
    }
    let before = pool.reserved();
    let [a, d, r, over] = [0, 2, 3, 4].map(|i| fls[i].park(&pool).expect("park").expect("parked"));
    assert_eq!(
        pool.reserved() - before,
        7 * 8,
        "one [code, count] per touched code"
    );
    assert_eq!(fls[0].bound_part_id(), None, "parking unbinds the part");
    let w1 = &mut fls[1];
    w1.absorb(a, &mut t1, &mut store).expect("fold A");
    assert_eq!(w1.bound_counted_rows_mut().copied(), Some(5), "A folds");
    for parked in [d, r] {
        w1.absorb(parked, &mut t1, &mut store).expect("emit");
    }
    *w1.bound_counted_rows_mut().expect("bound") = u64::from(u32::MAX);
    w1.absorb(over, &mut t1, &mut store).expect("emit overflow");
    assert_eq!(w1.bound_part_id(), Some(1), "only A folded into part 1");
    for fl in fls {
        fl.finish(&mut t1, &mut store).expect("finish fl");
    }
    t1.finish(&mut store).expect("finish t1");
    // Part 1 emits 2, 5, 9 once; D, R, and the overflow part emit their own.
    assert_eq!(store.total_records(), 3 + 2 + 2 + 1);
    let rec = |fp: [u64; 2], n: u64, part, code| {
        ([fp[0], fp[1], 0], (n, CodeRepresentative::new(part, code)))
    };
    let expected = BTreeMap::from([
        rec(fps[2], 2, 1, 2),
        rec(fps[5], 3, 1, 5),
        rec(fps[9], 2, 1, 9),
        rec(fps[13], 1, 3, 2),
        rec(other[2], 1, 2, 2),
        rec(other[5], 1, 2, 5),
    ]);
    assert_eq!(fold_single_partition(&desc, &store, &pool), expected);
}
