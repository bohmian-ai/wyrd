//! Acceptance tests for 1,024-row prepared scan lanes, reusable outer-loop
//! storage, unified SipHash-2-4-128 dictionary identity, and Q23/Q27 late
//! materialization.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::array::{RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use object_store::ObjectStoreExt as _;
use object_store::memory::InMemory;
use object_store::path::Path;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::{
    ConstantArray, DictArray, PrimitiveArray, SliceArray, VarBinArray, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray as _, VortexSessionExecute as _};
use vortex::buffer::{BitBuffer, Buffer};
use vortex::encodings::fastlanes::{
    BitPackedArrayExt as _, BitPackedData, BitWidthsView, FoR, PrimitiveTileScratch, RLEData,
};
use vortex::file::OpenOptionsSessionExt as _;
use vortex::layout::LayoutRef;
use vortex::layout::layouts::dict::FrontCodedDictCache as _;
use vortex::layout::layouts::flat::Flat;
use vortex::layout::layouts::struct_::Struct as StructLayout;
use vortex::layout::layouts::zoned::Zoned;
use vortex::layout::segments::{SegmentFuture, SegmentId, SegmentSource};
use vortex::scalar::Scalar;

use super::super::prepared_lanes::dict::{
    PreparedDictBinding, PreparedDictLane, PreparedDictOptions,
};
use super::super::prepared_lanes::late_mat::{
    Phase1LocatorBatch, Phase1OrderEntry, Q23GranuleLanes, Q23Phase1Config, RowLocator,
    gather_q23_winner_payload, gather_q23_winner_payload_with_trip, open_granule_order_lane,
    prepare_granule_filter_lane, scan_phase1_granule_tiles, scan_q23_phase1,
};
use super::super::prepared_lanes::selection::{
    FittedCodecKind, LateFillAction, LateLaneState, PreparedSelectionScratch, RowSelection,
    estimate_touched_frames, gather_pays,
};
use super::super::prepared_lanes::{
    PreparedLaneStorage, PreparedPrimitiveAny, PreparedPrimitiveTile, TILE_ROWS, df_vortex_err,
    tile_row_valid,
};
use super::super::{
    FrontCodedDictCache, FrontCodedLengthDemand, VortexAttemptContext, oracle_vortex_session,
};
use super::{
    FRONT_CODED_LENGTHS_DECODE_CALLS, build_front_coded_onpair_pco_array,
    persist_front_coded_onpair_pco,
};
use crate::oracle::engine::key::{FingerprintKeys, fp128_bytes};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::storage::file_cache::{
    CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, NullableFlatDict, ObjectIdentity,
    RetainedFlatDict,
};
use crate::vortex::tests::write_sealed;

/// Asserts that `lane` decodes all 1,024-row tiles and partial tail matching
/// canonical `array.execute::<PrimitiveArray>` conjoined with `ancestors`.
fn assert_i32_lane_matches_canonical(
    array: &ArrayRef,
    ancestors: &[Validity],
    storage: &mut PreparedLaneStorage,
    ctx: &mut ExecutionCtx,
) {
    let lane = PreparedPrimitiveAny::try_open(array.clone(), ancestors, ctx)
        .expect("prepare i32 lane")
        .expect("supported i32 encoding");
    assert_eq!(lane.len(), array.len());

    let expected = array.clone().execute::<PrimitiveArray>(ctx).expect("canon");
    let mut exp_mask = expected
        .validity()
        .expect("val")
        .execute_mask(expected.len(), ctx)
        .expect("mask");
    for anc in ancestors {
        exp_mask = exp_mask & &anc.execute_mask(expected.len(), ctx).expect("anc");
    }
    let exp_vals = expected.as_slice::<i32>();

    let mut row = 0_usize;
    while row < lane.len() {
        let end = (row + TILE_ROWS).min(lane.len());
        let PreparedPrimitiveTile::I32(tile) = lane.decode_tile(row..end, storage).expect("tile")
        else {
            panic!("expected i32 tile");
        };
        assert_eq!(tile.values.len(), end - row);
        for (i, &v) in tile.values.iter().enumerate() {
            let valid = tile_row_valid(tile.validity, i);
            assert_eq!(valid, exp_mask.value(row + i), "validity at {}", row + i);
            if valid {
                assert_eq!(v, exp_vals[row + i], "value at {}", row + i);
            }
        }
        row = end;
    }
}

/// Asserts that `dict_lane` matches canonical dictionary codes and validity.
fn assert_dict_lane_matches_canonical(
    dict_arr: &ArrayRef,
    expected_strings: &[Option<&str>],
    ancestors: &[Validity],
    storage: &mut PreparedLaneStorage,
    ctx: &mut ExecutionCtx,
) {
    let keys = FingerprintKeys::process();
    let lane = PreparedDictLane::try_open(
        dict_arr,
        ancestors,
        PreparedDictOptions::new(keys, true, true, false),
        ctx,
    )
    .expect("prepare dict lane")
    .expect("supported dict");
    assert_eq!(lane.len(), expected_strings.len());
    let mut anc_mask = ancestors[0]
        .execute_mask(expected_strings.len(), ctx)
        .expect("anc");
    for a in &ancestors[1..] {
        anc_mask = anc_mask & &a.execute_mask(expected_strings.len(), ctx).expect("anc");
    }
    let mut row = 0_usize;
    while row < lane.len() {
        let end = (row + TILE_ROWS).min(lane.len());
        let code_tile = lane.decode_codes_tile(row..end, storage).expect("codes");
        assert_eq!(code_tile.codes.len(), end - row);
        for (i, &code) in code_tile.codes.iter().enumerate() {
            let expected_opt = anc_mask
                .value(row + i)
                .then_some(expected_strings[row + i])
                .flatten();
            assert_eq!(
                tile_row_valid(code_tile.validity, i),
                expected_opt.is_some()
            );
            if let Some(s) = expected_opt {
                assert_eq!(
                    lane.binding().byte_length(code),
                    Some(u32::try_from(s.len()).expect("len"))
                );
            }
        }
        let tile = lane.decode_fingerprint_tile(row..end, storage).expect("fp");
        assert_eq!(tile.fingerprints.len(), end - row);
        for (i, &fp) in tile.fingerprints.iter().enumerate() {
            let g = row + i;
            let expected_opt = anc_mask.value(g).then_some(expected_strings[g]).flatten();
            assert_eq!(tile_row_valid(tile.validity, i), expected_opt.is_some());
            if let Some(s) = expected_opt {
                assert_eq!(fp, keys.fingerprint(s.as_bytes()));
            }
        }
        row = end;
    }
}

/// Builds a sliced, patched `FoR(BitPacked)` and `BitPackedV2` + `RLE` + `Constant`
/// + `Dict` suite and verifies logical rows, tails, and ancestor validity.
#[test]
fn all_encodings_match_logical_rows_and_validity() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let mut storage = PreparedLaneStorage::new_unpooled();
    let anc = vec![Validity::from_iter((0..1_025).map(|i| i % 97 != 0))];

    // 1. Sliced FoR(BitPacked with Patches) + partial 1-row tail (1025 rows).
    let mut raw: Vec<i32> = (0..1_032).map(|i| 1_000 + (i % 7)).collect();
    raw[1_029] = 9_999;
    let bp = BitPackedData::encode(&PrimitiveArray::from_iter(raw).into_array(), 3, &mut ctx)
        .expect("bp");
    assert!(bp.patches().is_some());
    let for_bp = FoR::try_new(bp.into_array(), Scalar::from(50_i32))
        .expect("for")
        .into_array();
    let sliced_for = SliceArray::new(for_bp, 5..1_030).into_array();
    assert_i32_lane_matches_canonical(&sliced_for, &anc, &mut storage, &mut ctx);

    // 2. Sliced BitPackedV2 (blocked bit widths) + RLE + Constant.
    let v2_raw: Vec<i32> = (0..2_050)
        .map(|i| if i < 1_024 { i % 7 } else { 0 })
        .collect();
    let bp_v2 = BitPackedData::encode_blocked(
        &PrimitiveArray::from_iter(v2_raw).into_array(),
        &[3, 1, 1],
        &mut ctx,
    )
    .expect("bp_v2");
    assert!(matches!(bp_v2.bit_widths(), BitWidthsView::Blocked(_)));
    let sliced_v2 = SliceArray::new(bp_v2.into_array(), 3..1_028).into_array();
    assert_i32_lane_matches_canonical(&sliced_v2, &anc, &mut storage, &mut ctx);

    let rle_raw: Vec<i32> = (0..1_030).map(|i| (i / 16) * 3 - 20).collect();
    let rle = RLEData::encode(PrimitiveArray::from_iter(rle_raw).as_view(), &mut ctx)
        .expect("rle")
        .into_array();
    let sliced_rle = SliceArray::new(rle, 5..1_030).into_array();
    assert_i32_lane_matches_canonical(&sliced_rle, &anc, &mut storage, &mut ctx);
    let constant = ConstantArray::new(42_i32, 1_025).into_array();
    assert_i32_lane_matches_canonical(&constant, &anc, &mut storage, &mut ctx);

    // 3. Sliced Dictionary with BitPacked codes, nullable values, and ancestor nulls.
    let dict_vals = VarBinViewArray::from_iter_nullable_str([Some("alpha"), None, Some("")]);
    let raw_codes = PrimitiveArray::from_option_iter((0..1_030).map(|i| {
        if i == 1_028 {
            None
        } else {
            Some(u32::try_from(i % 3).expect("u32"))
        }
    }));
    let bp_codes = BitPackedData::encode(&raw_codes.into_array(), 2, &mut ctx).expect("bp codes");
    let dict = DictArray::try_new(bp_codes.into_array(), dict_vals.into_array())
        .expect("dict")
        .into_array();
    let sliced_dict = SliceArray::new(dict, 5..1_030).into_array();
    let expected: Vec<Option<&str>> = (5..1_030)
        .map(|i| match (i == 1_028, i % 3) {
            (true, _) | (_, 1) => None,
            (_, 0) => Some("alpha"),
            _ => Some(""),
        })
        .collect();
    assert_dict_lane_matches_canonical(&sliced_dict, &expected, &anc, &mut storage, &mut ctx);
}

/// Builds a 3,100-row BitPacked `i64` lane and 4-entry BitPacked-code Dict lane.
fn open_zero_alloc_test_lanes(ctx: &mut ExecutionCtx) -> (PreparedPrimitiveAny, PreparedDictLane) {
    let vals: Vec<i64> = (0..3_100).map(|i| i * 13).collect();
    let bp = BitPackedData::encode(&PrimitiveArray::from_iter(vals).into_array(), 16, ctx)
        .expect("bp")
        .into_array();
    let prim = PreparedPrimitiveAny::try_open(bp, &[], ctx)
        .expect("open")
        .expect("prim");
    let codes = BitPackedData::encode(
        &PrimitiveArray::from_iter((0..3_100_u32).map(|i| i % 4)).into_array(),
        2,
        ctx,
    )
    .expect("codes")
    .into_array();
    let dict = DictArray::try_new(
        codes,
        VarBinViewArray::from_iter_str(["a", "bb", "ccc", ""]).into_array(),
    )
    .expect("dict")
    .into_array();
    let d_lane = PreparedDictLane::try_open(
        &dict,
        &[],
        PreparedDictOptions::new(FingerprintKeys::process(), true, true, false),
        ctx,
    )
    .expect("open dict")
    .expect("dict");
    (prim, d_lane)
}

/// Verifies [`PreparedLaneStorage`] reserves nothing until a decode touches a
/// buffer, charges exactly the touched `i64` width's scratch, refuses a tight
/// first-use charge without leaking bytes, and releases everything on drop.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn prepared_storage_charges_each_buffer_on_first_use() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let (prim_lane, _) = open_zero_alloc_test_lanes(&mut ctx);
    let width_bytes = size_of::<PrimitiveTileScratch<i64>>();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut storage = PreparedLaneStorage::new(Some(FusedReservation::new("lazy", &pool)));
    assert_eq!((storage.reserved_bytes(), pool.reserved()), (0, 0));
    for _ in 0..2 {
        prim_lane
            .decode_tile(0..TILE_ROWS, &mut storage)
            .expect("tile");
        assert_eq!(storage.reserved_bytes(), width_bytes);
    }
    assert_eq!(pool.reserved(), width_bytes);
    drop(storage);
    assert_eq!(pool.reserved(), 0, "drop must release every charged byte");

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(width_bytes - 1));
    let mut storage = PreparedLaneStorage::new(Some(FusedReservation::new("tight", &tight)));
    let err = prim_lane
        .decode_tile(0..TILE_ROWS, &mut storage)
        .expect_err("tight pool must refuse first-use scratch");
    let err = DataFusionError::External(Box::new(err));
    assert!(matches!(
        err.find_root(),
        DataFusionError::ResourcesExhausted(_)
    ));
    assert_eq!((storage.reserved_bytes(), tight.reserved()), (0, 0));
}

/// Verifies the lane error boundary [`df_vortex_err`] surfaces a lane's
/// first-use reservation refusal directly as
/// [`DataFusionError::ResourcesExhausted`] and keeps every other Vortex error
/// as [`DataFusionError::External`].
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn lane_oom_surfaces_as_resources_exhausted() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let (prim_lane, _) = open_zero_alloc_test_lanes(&mut ctx);
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1));
    let mut storage = PreparedLaneStorage::new(Some(FusedReservation::new("tight", &tight)));

    let err = prim_lane
        .decode_tile(0..TILE_ROWS, &mut storage)
        .map_err(df_vortex_err)
        .expect_err("tight pool must refuse first-use scratch");

    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err:?}"
    );
    assert_eq!(tight.reserved(), 0);
    let other = df_vortex_err(vortex::error::vortex_err!("corrupt tile"));
    assert!(matches!(other, DataFusionError::External(_)), "{other:?}");
}

/// Verifies reusable [`PreparedLaneStorage`] performs zero allocations and
/// zero new reservation charges across repeated 1,024-row primitive and
/// dictionary tiles once each touched buffer has been allocated.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn prepared_tiles_allocate_nothing_after_open() {
    let (_, pos_allocs) = count_thread_allocations(|| Vec::<u8>::with_capacity(64));
    assert!(pos_allocs > 0, "positive control must detect allocation");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let res = FusedReservation::new("prepared_lanes_warm", &pool);
    let mut storage = PreparedLaneStorage::new(Some(res));

    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let (prim_lane, dict_lane) = open_zero_alloc_test_lanes(&mut ctx);
    prim_lane
        .decode_tile(0..1, &mut storage)
        .expect("warm tile");
    dict_lane
        .decode_fingerprint_tile(0..1, &mut storage)
        .expect("warm fp");
    dict_lane
        .decode_q27_tile(0..1, true, &mut storage)
        .expect("warm q27");
    let warmed = storage.reserved_bytes();
    assert!(warmed > 0);

    let (sum, tile_allocs) = count_thread_allocations(|| {
        let mut total = 0_i64;
        let mut row = 0_usize;
        while row < prim_lane.len() {
            let end = (row + TILE_ROWS).min(prim_lane.len());
            if let PreparedPrimitiveTile::I64(t) =
                prim_lane.decode_tile(row..end, &mut storage).expect("tile")
            {
                total += t.values.iter().sum::<i64>();
            }
            let fp = dict_lane
                .decode_fingerprint_tile(row..end, &mut storage)
                .expect("fp");
            total = total.wrapping_add(fp.fingerprints[0][0].cast_signed());
            let q27 = dict_lane
                .decode_q27_tile(row..end, true, &mut storage)
                .expect("q27");
            assert_eq!(q27.selected_rows.len(), q27.selected_lengths.len());
            assert_eq!(q27.tile_rows, end - row);
            total = total.wrapping_add(i64::try_from(q27.selected_lengths.len()).expect("i64"));
            row = end;
        }
        total
    });
    assert!(sum != 0);
    assert_eq!(tile_allocs, 0, "tile loop must allocate zero bytes");
    assert_eq!(storage.reserved_bytes(), warmed, "warm tiles add no charge");
    drop(storage);
    assert_eq!(pool.reserved(), 0, "drop must release reservation to zero");
}

/// Builds a cached [`RetainedFlatDict`] (`nullable = true`) from `entries`
/// inside `cache`.
fn insert_test_flat_dict(
    cache: &ImmutableFileCache,
    entries: &[Option<&str>],
    path: &str,
) -> (RetainedFlatDict, usize) {
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    let mut valid_bits = Vec::with_capacity(entries.len());
    offsets.push(0_u32);
    for opt in entries {
        if let Some(s) = opt {
            valid_bits.push(true);
            bytes.extend_from_slice(s.as_bytes());
        } else {
            valid_bits.push(false);
        }
        offsets.push(u32::try_from(bytes.len()).expect("u32 offset"));
    }
    let flat = FlatDict {
        offsets: Buffer::from(offsets),
        bytes,
        is_sorted: false,
        empty_code: Some(1),
        is_binary: false,
    };
    let nfd = NullableFlatDict {
        flat,
        validity: Some(BitBuffer::from_iter(valid_bits)),
    };
    let nfd_bytes = nfd.retained_bytes();
    let key = FlatDictKey {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        object: ObjectIdentity::from_path(path, None),
        col_id: 0,
        dict_slice_id: 0,
    };
    let retained = match cache
        .get_or_insert_nullable_flat_dict_cancellable(key, nfd_bytes, None, || Ok::<_, ()>(nfd))
        .expect("admit")
    {
        CacheOutcome::Cached(e) => RetainedFlatDict::CachedNullable(e),
        CacheOutcome::Uncached(_) => panic!("expected cached"),
    };
    (retained, nfd_bytes)
}

/// Builds a cached [`RetainedFlatDict`] (`nullable = true`) from `entries`.
fn build_test_flat_dict_binding(
    entries: &[Option<&str>],
    keys: FingerprintKeys,
) -> PreparedDictBinding {
    let cache = ImmutableFileCache::new(4 << 20, None);
    let (retained, _) = insert_test_flat_dict(&cache, entries, "test/flat_fp.vortex");
    PreparedDictBinding::from_retained_flat_dict(
        &retained,
        PreparedDictOptions::new(keys, true, true, false),
    )
    .expect("flat bind")
}

/// Verifies identical process-seeded SipHash-2-4-128 fingerprints for the same
/// bytes across every supported dictionary representation (`VarBinView`,
/// `VarBin`, `OnPair` front-coded, `FlatDict`, `Constant`, `Slice`).
#[test]
fn prepared_fingerprints_match_shared_process_identity() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let keys = FingerprintKeys::process();
    let entries = [
        None,
        Some(""),
        Some("https://example.org/shared/prefix/alpha"),
        Some("https://example.org/shared/prefix/beta-utf8-π"),
    ];
    let byte_opts: Vec<Option<&[u8]>> = entries.iter().map(|o| o.map(str::as_bytes)).collect();

    let vbv = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let vb = VarBinArray::from_iter(entries, vortex::dtype::DType::Utf8(true.into())).into_array();
    let onpair = build_front_coded_onpair_pco_array(&session, &byte_opts, false);
    let sliced_vbv = SliceArray::new(vbv.clone(), 1..4).into_array();
    let const_arr = ConstantArray::new(Scalar::from("const-key"), 2).into_array();

    let opts = PreparedDictOptions::new(keys, true, true, false);
    let b_vbv = PreparedDictBinding::from_values_array(&vbv, opts, &mut ctx).expect("vbv");
    let b_vb = PreparedDictBinding::from_values_array(&vb, opts, &mut ctx).expect("vb");
    let b_onpair = PreparedDictBinding::from_values_array(
        &onpair,
        PreparedDictOptions::new(keys, true, true, true),
        &mut ctx,
    )
    .expect("onpair");
    let b_flat = build_test_flat_dict_binding(&entries, keys);
    let b_slice =
        PreparedDictBinding::from_values_array(&sliced_vbv, opts, &mut ctx).expect("slice");
    let b_const =
        PreparedDictBinding::from_values_array(&const_arr, opts, &mut ctx).expect("const");

    for (code_usize, opt) in entries.iter().enumerate() {
        let code = u32::try_from(code_usize).expect("u32");
        let expected = opt.map(|s| fp128_bytes(s.as_bytes()));
        assert_eq!(b_vbv.fingerprint(code), expected);
        assert_eq!(b_vb.fingerprint(code), expected);
        assert_eq!(b_onpair.fingerprint(code), expected);
        assert_eq!(b_flat.fingerprint(code), expected);
        if code_usize >= 1 {
            assert_eq!(b_slice.fingerprint(code - 1), expected);
        }
    }
    assert_eq!(b_const.fingerprint(0), Some(fp128_bytes(b"const-key")));
    assert_eq!(b_const.fingerprint(1), Some(fp128_bytes(b"const-key")));
    assert_eq!(b_vbv.dict_len(), entries.len());
    let det = FingerprintKeys::from_words(0x1122, 0x3344);
    assert_eq!(
        det.fingerprint(b"alpha"),
        FingerprintKeys::from_words(0x1122, 0x3344).fingerprint(b"alpha")
    );
    assert_ne!(
        det.fingerprint(b"alpha"),
        FingerprintKeys::from_words(0x5566, 0x7788).fingerprint(b"alpha")
    );
}

/// Verifies dictionary binding propagates cache refusal, borrows cached tables
/// zero-copy while retaining charged handles until drop, enforces uncached
/// pool admission, and honors mid-build cancellation.
#[test]
fn dict_binding_propagates_cache_errors_borrows_zero_copy_and_cancels() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let entries = [None, Some("alpha"), Some("beta"), Some("gamma")];
    let probe_cache = ImmutableFileCache::new(4 << 20, None);
    let (probe_ret, nfd_bytes) = insert_test_flat_dict(&probe_cache, &entries, "test/probe.vortex");
    let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let fp_bytes = probe_ret
        .entry_fp128(&probe_pool, None)
        .expect("probe fp")
        .charged_bytes();
    let tight_cache = ImmutableFileCache::new(nfd_bytes + fp_bytes - 1, None);
    let (tight_ret, _) = insert_test_flat_dict(&tight_cache, &entries, "test/tight.vortex");
    let opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, false);
    assert!(matches!(
        PreparedDictBinding::from_retained_flat_dict(&tight_ret, opts),
        Err(DataFusionError::ResourcesExhausted(_))
    ));

    let ok_cache = ImmutableFileCache::new(4 << 20, None);
    let (ok_ret, _) = insert_test_flat_dict(&ok_cache, &entries, "test/ok.vortex");
    let cached_tbl = match &ok_ret {
        RetainedFlatDict::CachedNullable(e) => e.entry_fp128(None).expect("fp"),
        _ => panic!("expected cached"),
    };
    let before_bind = Arc::strong_count(&cached_tbl);
    let binding = PreparedDictBinding::from_retained_flat_dict(&ok_ret, opts).expect("bind");
    assert!(std::ptr::eq(
        binding.fingerprints_ptr().expect("ptr"),
        cached_tbl.as_slice().as_ptr()
    ));
    assert!(binding.byte_lengths_ptr().is_none());
    assert_eq!(Arc::strong_count(&cached_tbl), before_bind + 1);
    drop((ok_ret, ok_cache));
    assert_eq!(Arc::strong_count(&cached_tbl), 2);
    drop(binding);
    assert_eq!(Arc::strong_count(&cached_tbl), 1);

    let vbv = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8));
    assert!(matches!(
        PreparedDictBinding::from_values_array(&vbv, opts.with_pool(&tiny_pool), &mut ctx),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tiny_pool.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        PreparedDictBinding::from_values_array(
            &vbv,
            opts.with_pool(&ok_pool).with_cancel(&cancel),
            &mut ctx,
        ),
        Err(DataFusionError::Execution(_))
    ));
    assert_eq!(ok_pool.reserved(), 0);
}

/// SegmentSource wrapper attributing every segment read to filter, order, or
/// payload column counters.
struct ColumnSegmentCounter {
    inner: Arc<dyn SegmentSource>,
    col_by_seg: HashMap<SegmentId, usize>,
    counts: [Arc<AtomicUsize>; 3],
}

impl SegmentSource for ColumnSegmentCounter {
    /// Records one segment fetch for the owning column (`url`, `event_time`,
    /// or `payload`) before delegating to the wrapped [`SegmentSource`].
    fn request(&self, id: SegmentId) -> SegmentFuture {
        if let Some(&col_idx) = self.col_by_seg.get(&id) {
            self.counts[col_idx].fetch_add(1, Ordering::SeqCst);
        }
        self.inner.request(id)
    }
}

/// Collects leaf [`SegmentId`]s for column `col_idx` across any `Chunked` /
/// `Zoned` wrappers down to each [`StructLayout`].
fn collect_col_segments_from_root(
    layout: &LayoutRef,
    col_idx: usize,
    out: &mut HashSet<SegmentId>,
) {
    if layout.is::<StructLayout>() {
        if let Ok(Some(col_layout)) = layout.slot(col_idx + 1) {
            collect_data_segments(&col_layout, out);
        }
        return;
    }
    if layout.is::<Zoned>() {
        if let Ok(Some(data)) = layout.slot(0) {
            collect_col_segments_from_root(&data, col_idx, out);
        }
        return;
    }
    for slot in 0..layout.nslots() {
        if let Ok(Some(child)) = layout.slot(slot) {
            collect_col_segments_from_root(&child, col_idx, out);
        }
    }
}

/// Collects leaf [`SegmentId`]s for a column layout (skipping Zoned stats).
fn collect_data_segments(layout: &LayoutRef, out: &mut HashSet<SegmentId>) {
    if let Some(flat) = layout.as_opt::<Flat>() {
        out.insert(flat.segment_id());
        return;
    }
    if layout.is::<Zoned>() {
        if let Ok(Some(data)) = layout.slot(0) {
            collect_data_segments(&data, out);
        }
        return;
    }
    for slot in 0..layout.nslots() {
        if let Ok(Some(child)) = layout.slot(slot) {
            collect_data_segments(&child, out);
        }
    }
}

/// Writes one multi-granule sealed Vortex file with URL, EventTime (`Timestamp`),
/// and payload columns, returning expected Google-matching rows and segment
/// counters.
async fn open_q23_counted_part(
    store: &Arc<dyn object_store::ObjectStore>,
    path: &Path,
    rows: usize,
    part_id: u32,
    hit_rows: &[usize],
) -> (
    vortex::file::VortexFile,
    [Arc<AtomicUsize>; 3],
    Vec<(i128, RowLocator, String)>,
) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, false),
        Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            false,
        ),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let hit_set: HashSet<usize> = hit_rows.iter().copied().collect();
    let mut urls = Vec::with_capacity(rows);
    let mut times = Vec::with_capacity(rows);
    let mut payloads = Vec::with_capacity(rows);
    let mut expected = Vec::new();
    let base_ts = 1_700_000_000_000_i64 + i64::from(part_id) * 100_000;
    for i in 0..rows {
        let ts = base_ts + i64::try_from((i * 17) ^ (i >> 3)).expect("i64");
        let payload = format!("part-{part_id}-payload-{i:05}");
        let url = if hit_set.contains(&i) {
            expected.push((
                i128::from(ts),
                RowLocator {
                    part_id,
                    row_idx: u64::try_from(i).expect("u64"),
                },
                payload.clone(),
            ));
            format!("https://google.com/search?p={part_id}&r={}", i % 2)
        } else {
            format!("https://example.org/news/cat-{}", i % 16)
        };
        urls.push(url);
        times.push(ts);
        payloads.push(payload);
    }
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(urls)),
            Arc::new(TimestampMicrosecondArray::from(times)),
            Arc::new(StringArray::from(payloads)),
        ],
    )
    .expect("batch");
    let bytes = write_sealed(&batch, &[], wyrd_spec::DataTenantId::new_v7());
    let file_size = u64::try_from(bytes.len()).expect("len");
    store
        .put(path, bytes::Bytes::from(bytes).into())
        .await
        .expect("put");
    let opened = crate::oracle::vortex_scan::open_session_vortex_file(
        &oracle_vortex_session(),
        store,
        &datafusion::datasource::listing::PartitionedFile::new(path.to_string(), file_size),
    )
    .await
    .expect("open");
    let mut col_by_seg = HashMap::new();
    for col_idx in 0..3 {
        let mut segs = HashSet::new();
        collect_col_segments_from_root(opened.footer().layout(), col_idx, &mut segs);
        for s in segs {
            col_by_seg.insert(s, col_idx);
        }
    }
    let counts = [
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ];
    let tracked = opened
        .clone()
        .with_segment_source(Arc::new(ColumnSegmentCounter {
            inner: opened.segment_source(),
            col_by_seg,
            counts: counts.clone(),
        }));
    (tracked, counts, expected)
}

/// Runs Q23 Phase 1 across `files`, returning collected `(order_key, RowLocator)`
/// entries sorted by `(order_key, locator)`.
///
/// # Panics
///
/// Panics if a batch cannot be built, Phase 1 fails, or Phase 1 emits a slice
/// of more than two entries.
async fn collect_q23_phase1_sorted(
    files: &[&vortex::file::VortexFile],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> Vec<Phase1OrderEntry> {
    let mut storage = PreparedLaneStorage::new(Some(FusedReservation::new("q23-storage", pool)));
    let mut batch = Phase1LocatorBatch::try_new(2, Some(FusedReservation::new("q23-batch", pool)))
        .expect("batch");
    let mut emitted = Vec::new();
    for (idx, file) in files.iter().enumerate() {
        let cfg = Q23Phase1Config {
            part_id: u32::try_from(idx).expect("u32"),
            filter_col: "url",
            order_col: "event_time",
            pool: Some(pool),
            cancel,
        };
        scan_q23_phase1(
            file,
            &cfg,
            |u| u.windows(6).any(|w| w == b"google"),
            &mut storage,
            &mut batch,
            |slice| {
                assert!(slice.len() <= 2);
                emitted.extend_from_slice(slice);
                Ok(())
            },
        )
        .await
        .expect("phase1");
    }
    emitted.sort_unstable_by_key(|e| (e.order_key, e.locator));
    emitted
}

/// Verifies Q23 Phase 1 evaluates URL substring predicate over dictionary
/// entries + native EventTime order lane into bounded admitted locator batches
/// with zero premature payload reads, and derives winner gather directly from
/// emitted locators.
#[tokio::test]
async fn q23_payload_is_unread_until_winner_gather() {
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let (f0, c0, exp0) = open_q23_counted_part(
        &store,
        &Path::from("q23_0.vortex"),
        16_384,
        0,
        &[5, 9_000, 14_000],
    )
    .await;
    let (f1, c1, exp1) = open_q23_counted_part(
        &store,
        &Path::from("q23_1.vortex"),
        16_384,
        1,
        &[12, 11_000],
    )
    .await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cancel = CancellationToken::new();
    let emitted = collect_q23_phase1_sorted(&[&f0, &f1], &pool, &cancel).await;
    assert!(c0[0].load(Ordering::SeqCst) > 0 && c0[1].load(Ordering::SeqCst) > 0);
    assert!(c1[0].load(Ordering::SeqCst) > 0 && c1[1].load(Ordering::SeqCst) > 0);
    assert_eq!(c0[2].load(Ordering::SeqCst), 0, "phase 1 must skip payload");
    assert_eq!(c1[2].load(Ordering::SeqCst), 0, "phase 1 must skip payload");

    let winners: Vec<RowLocator> = emitted.iter().take(3).map(|e| e.locator).collect();
    let mut expected_all = [exp0, exp1].concat();
    expected_all.sort_unstable_by_key(|e| (e.0, e.1));
    let expected_payloads: Vec<_> = expected_all.iter().take(3).map(|e| e.2.as_str()).collect();
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let gathered = gather_q23_winner_payload(
        &[f0, f1],
        "payload",
        &winners,
        Some(&pool),
        &cancel,
        &mut ctx,
    )
    .await
    .expect("gather winners");
    let strs: Vec<_> = gathered
        .iter()
        .map(|s| s.as_utf8().value().expect("non-null").as_str())
        .collect();
    assert_eq!(strs, expected_payloads);
    assert!(gathered.reserved_bytes() > 0);
    drop(gathered);
    assert_eq!(pool.reserved(), 0);
    assert!(c0[2].load(Ordering::SeqCst) > 0 && c1[2].load(Ordering::SeqCst) > 0);
}

/// Builds a high-selectivity `(url_dict, event_time_bp)` granule pair for
/// zero-allocation tile-loop testing.
fn build_q23_tile_pair(rows: usize, ctx: &mut ExecutionCtx) -> (ArrayRef, ArrayRef) {
    let dict_vals = VarBinViewArray::from_iter_str([
        "https://example.org/a",
        "https://google.com/q",
        "https://example.org/b",
    ]);
    let codes = BitPackedData::encode(
        &PrimitiveArray::from_iter((0..rows).map(|i| u32::from(i == 17 || i == 1_500)))
            .into_array(),
        2,
        ctx,
    )
    .expect("codes");
    let url_arr = DictArray::try_new(codes.into_array(), dict_vals.into_array())
        .expect("dict")
        .into_array();
    let ts_arr = BitPackedData::encode(
        &PrimitiveArray::from_iter((0..rows).map(|i| 1_000_i64 + i64::try_from(i).unwrap()))
            .into_array(),
        12,
        ctx,
    )
    .expect("ts")
    .into_array();
    (url_arr, ts_arr)
}

/// Verifies Q23 inner tile loop allocates zero bytes across high-selectivity
/// dictionary URL + native EventTime lanes, enforces batch admission, and
/// cancels cleanly.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn q23_tile_loop_allocates_nothing_and_honors_cancel() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let rows = 2_050_usize;
    let (url_arr, ts_arr) = build_q23_tile_pair(rows, &mut ctx);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cancel = CancellationToken::new();
    let pred = |u: &[u8]| u.windows(6).any(|w| w == b"google");
    let filter = prepare_granule_filter_lane(&url_arr, &[], &pred, Some(&pool), &cancel, &mut ctx)
        .expect("filter");
    let order = open_granule_order_lane(ts_arr, &[], &mut ctx).expect("order");
    let mut storage = PreparedLaneStorage::new(Some(FusedReservation::new("s", &pool)));
    let mut batch =
        Phase1LocatorBatch::try_new(2, Some(FusedReservation::new("b", &pool))).unwrap();
    assert_eq!(batch.max_entries(), 2);
    assert!(batch.reserved_bytes() >= 2 * size_of::<Phase1OrderEntry>());
    let lanes = Q23GranuleLanes {
        filter: &filter,
        order: &order,
        url_pred: &pred,
    };
    let mut warm_batch = Phase1LocatorBatch::try_new(2, None).expect("warm batch");
    scan_phase1_granule_tiles(
        0,
        0..rows as u64,
        &lanes,
        &cancel,
        &mut storage,
        &mut warm_batch,
        &mut |_| Ok(()),
    )
    .expect("first-use lane buffers");
    let mut emitted = Vec::with_capacity(4);
    let (res, tile_allocs) = count_thread_allocations(|| {
        scan_phase1_granule_tiles(
            0,
            0..rows as u64,
            &lanes,
            &cancel,
            &mut storage,
            &mut batch,
            &mut |s| {
                emitted.extend_from_slice(s);
                Ok(())
            },
        )
    });
    assert!(res.is_ok() && tile_allocs == 0 && emitted.len() == 2);
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8));
    assert!(matches!(
        Phase1LocatorBatch::try_new(4, Some(FusedReservation::new("tight", &tight))),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    cancel.cancel();
    assert!(matches!(
        scan_phase1_granule_tiles(
            0,
            0..rows as u64,
            &lanes,
            &cancel,
            &mut storage,
            &mut batch,
            &mut |_| Ok(())
        ),
        Err(DataFusionError::Execution(_))
    ));
}

/// Persists a front-coded OnPair+PCO test dictionary and builds its governed
/// cache and key for Q27 length-only decoding.
async fn setup_q27_fc_cache(
    session: &vortex::session::VortexSession,
    entries: &[Option<&str>],
) -> (
    Arc<ImmutableFileCache>,
    FrontCodedDictCache,
    FlatDictKey,
    ArrayRef,
) {
    let byte_opts: Vec<Option<&[u8]>> = entries.iter().map(|o| o.map(str::as_bytes)).collect();
    let path_str = "test/q27_fc.vortex";
    let tagged = persist_front_coded_onpair_pco(session, &byte_opts, false, path_str, 1).await;
    let obj = ObjectIdentity::from_path(path_str, None);
    let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, None));
    let mut dict_map = HashMap::new();
    dict_map.insert((obj, 1_u32), (0_u32, 0_u32));
    let fc_cache = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        VortexAttemptContext::new(),
        Arc::new(std::sync::RwLock::new(dict_map)),
    );
    let key = FlatDictKey {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        object: obj,
        col_id: 0,
        dict_slice_id: 0,
    };
    (file_cache, fc_cache, key, tagged)
}

/// Independently computes expected ordered `(tile_local_row, code, byte_len)`
/// triples for a Q27 test tile range.
fn expected_q27_triples(
    entries: &[Option<&str>],
    range: std::ops::Range<usize>,
) -> Vec<(u32, u32, u32)> {
    range
        .enumerate()
        .filter_map(|(local, global)| {
            let code = u32::try_from(global % 4).expect("u32");
            let blen = u32::try_from(entries[code as usize]?.len()).expect("len");
            (blen > 0).then_some((u32::try_from(local).expect("u32"), code, blen))
        })
        .collect()
}

/// Verifies Q27 length and code tiles decode zero output text (`flat_dict_builds == 0`),
/// allocate zero bytes per tile, and emit exact ordered `(row, code, len)`
/// triples including the partial tail.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q27_length_and_codes_avoid_output_rendering() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let entries = [
        None,
        Some(""),
        Some("https://a.test"),
        Some("https://π.test"),
    ];
    let (file_cache, fc_cache, key, tagged) = setup_q27_fc_cache(&session, &entries).await;
    let len_before = FRONT_CODED_LENGTHS_DECODE_CALLS.load(Ordering::Relaxed);
    let flat_before = file_cache.dict_hot_path_stats().flat_dict_builds;
    let len_vbv = fc_cache
        .decode_front_coded_lengths_sync(
            key,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            tagged.clone(),
            tagged.dtype().clone(),
            &mut ctx,
        )
        .expect("decode lengths");
    assert!(FRONT_CODED_LENGTHS_DECODE_CALLS.load(Ordering::Relaxed) > len_before);
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        flat_before
    );
    let total_rows = 1_028_usize;
    let codes = BitPackedData::encode(
        &PrimitiveArray::from_iter((0..u32::try_from(total_rows).expect("u32")).map(|i| i % 4))
            .into_array(),
        2,
        &mut ctx,
    )
    .expect("codes");
    let dict = DictArray::try_new(codes.into_array(), len_vbv)
        .expect("dict")
        .into_array();
    let lane = PreparedDictLane::try_open(
        &dict,
        &[],
        PreparedDictOptions::new(FingerprintKeys::process(), false, true, false),
        &mut ctx,
    )
    .expect("open")
    .expect("q27 lane");
    let mut storage = PreparedLaneStorage::new_unpooled();
    let exp = [
        expected_q27_triples(&entries, 0..TILE_ROWS),
        expected_q27_triples(&entries, TILE_ROWS..total_rows),
    ];
    assert_eq!(exp[1], vec![(2, 2, 14), (3, 3, 15)]);
    assert!(lane.decode_q27_tile(0..0, true, &mut storage).is_ok());
    let (ok, tile_allocs) = count_thread_allocations(|| {
        [0..TILE_ROWS, TILE_ROWS..total_rows]
            .into_iter()
            .zip(&exp)
            .all(|(r, want)| {
                let t = lane.decode_q27_tile(r, true, &mut storage).expect("q27");
                t.selected_rows.len() == want.len()
                    && t.selected_rows
                        .iter()
                        .zip(t.selected_codes)
                        .zip(t.selected_lengths)
                        .enumerate()
                        .all(|(i, ((&row, &c), &l))| (row, c, l) == want[i])
            })
    });
    assert!(ok && tile_allocs == 0);
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        flat_before
    );
    let _ = fc_cache.decode_front_coded(tagged, &mut ctx).expect("full");
    assert!(file_cache.dict_hot_path_stats().flat_dict_builds > flat_before);
}

/// Verifies granule selection scratch, fitted gather-vs-whole thresholds, and
/// [`LateLaneState`] sparse-to-whole crossover (including empty requests,
/// zero-survivor fitted fallback, and repeated already-decoded frames).
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn selection_late_fill_and_codes_match_spec() {
    let mut selection = PreparedSelectionScratch::new();
    assert!(selection.allocated_bytes() > 0);
    let sparse = selection.evaluate_granule(8_192, true, |r| r % 64 == 0);
    assert!(matches!(sparse, RowSelection::Selected(s) if s.len() == 128));
    assert!(selection.exact);
    assert!(matches!(
        selection.evaluate_granule(8_192, true, |r| r % 2 == 0),
        RowSelection::All
    ));

    let positions = [0_u32, 1_024, 2_048];
    assert_eq!(estimate_touched_frames(&positions), 3);
    assert!(gather_pays(
        FittedCodecKind::ByteFor {
            delta: 4,
            lane_bytes: 8
        },
        8_192,
        16,
        1
    ));
    assert!(gather_pays(FittedCodecKind::Ffor, 1, 0, 0));
    assert!(gather_pays(FittedCodecKind::Other, 8_192, 1_024, 8));
    assert!(!gather_pays(
        FittedCodecKind::Verbatim { lane_bytes: 4 },
        8_192,
        4_096,
        8
    ));

    let mut late = LateLaneState::new();
    let ffor = FittedCodecKind::Ffor;
    assert_eq!(
        late.plan_fill(&[5, 6], 8_192, ffor),
        LateFillAction::DecodeSparse
    );
    assert_eq!(late.needed_positions(), &[5, 6]);
    assert_eq!(
        late.plan_fill(&[5, 6], 8_192, ffor),
        LateFillAction::AlreadyFilled
    );
    assert_eq!(late.calls, 1, "already-decoded frame must not add call");
    assert_eq!(late.requested, 4, "already-decoded frame must add demand");
    assert_eq!(
        late.plan_fill(&[1_024], 8_192, ffor),
        LateFillAction::DecodeSparse
    );
    assert_eq!(late.calls, 2);
    let repeated_f0: Vec<u32> = vec![5; 1_800];
    assert_eq!(
        late.plan_fill(&repeated_f0, 8_192, ffor),
        LateFillAction::ConvertToWhole
    );
    late.reset();
    assert_eq!(
        late.plan_fill(&[], 8_192, ffor),
        LateFillAction::ConvertToWhole
    );
    late.reset();
    assert_eq!(
        late.plan_fill(&[1], 8_192, FittedCodecKind::DeltaFor),
        LateFillAction::DecodeSparse
    );
}

/// Verifies [`LateLaneState`] retires once cumulative freshly decoded rows
/// reach `granule_rows` while preserving the final sparse action, returning
/// `AlreadyFilled` on subsequent empty and repeated requests.
#[test]
fn late_lane_retires_when_sparse_decodes_full_granule() {
    let mut late = LateLaneState::new();
    let tail_rows = 512_usize;
    assert_eq!(
        late.plan_fill(&[0], tail_rows, FittedCodecKind::DeltaFor),
        LateFillAction::DecodeSparse
    );
    assert_eq!(late.needed_positions().len(), tail_rows);
    assert_eq!(late.decoded_rows, tail_rows);
    assert!(late.whole_converted);
    assert_eq!(late.calls, 1);
    assert_eq!(late.frames, 1);
    assert_eq!(
        late.plan_fill(&[], tail_rows, FittedCodecKind::DeltaFor),
        LateFillAction::AlreadyFilled
    );
    assert_eq!(
        late.plan_fill(&[17, 511], tail_rows, FittedCodecKind::DeltaFor),
        LateFillAction::AlreadyFilled
    );
    assert_eq!(late.calls, 1);
    assert_eq!(late.frames, 1);
    assert!(late.needed_positions().is_empty());

    late.reset();
    let verbatim = FittedCodecKind::Verbatim { lane_bytes: 8 };
    let first_half: Vec<u32> = (0..256_u32).collect();
    let second_half: Vec<u32> = (256..512_u32).collect();
    assert_eq!(
        late.plan_fill(&first_half, tail_rows, verbatim),
        LateFillAction::DecodeSparse
    );
    assert!(!late.whole_converted);
    assert_eq!(
        late.plan_fill(&second_half, tail_rows, verbatim),
        LateFillAction::DecodeSparse
    );
    assert_eq!(late.decoded_rows, tail_rows);
    assert!(late.whole_converted);
    assert_eq!(
        late.plan_fill(&[], tail_rows, verbatim),
        LateFillAction::AlreadyFilled
    );
    assert_eq!(
        late.plan_fill(&[42], tail_rows, verbatim),
        LateFillAction::AlreadyFilled
    );
    assert_eq!(late.calls, 2);
}

/// Verifies front-coded rolling scratch accounts for `old + next` replacement
/// capacity before growing, refuses tight pools, honors cancellation, and
/// releases all charges on error or drop across fingerprint and URL predicate
/// preparation.
#[test]
fn fc_rolling_scratch_growth_refusal_cancel_and_release() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let e0 = vec![b'a'; 100];
    let mut e1 = vec![b'a'; 100];
    e1.extend_from_slice(&[b'b'; 29]);
    let onpair = build_front_coded_onpair_pco_array(&session, &[Some(&e0), Some(&e1)], false);
    let codes = BitPackedData::encode(
        &PrimitiveArray::from_iter([0_u32, 1_u32]).into_array(),
        1,
        &mut ctx,
    )
    .expect("codes");
    let dict = DictArray::try_new(codes.into_array(), onpair.clone())
        .expect("dict")
        .into_array();

    let tight_fp: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 * 16 + 300));
    let fp_opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, true);
    assert!(matches!(
        PreparedDictBinding::from_values_array(&onpair, fp_opts.with_pool(&tight_fp), &mut ctx),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tight_fp.reserved(), 0);

    let tight_url: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 + 300));
    let cancel = CancellationToken::new();
    let url_pred = |u: &[u8]| u.len() > 120;
    assert!(matches!(
        prepare_granule_filter_lane(&dict, &[], &url_pred, Some(&tight_url), &cancel, &mut ctx),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tight_url.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let ok_fp =
        PreparedDictBinding::from_values_array(&onpair, fp_opts.with_pool(&ok_pool), &mut ctx)
            .expect("funded fp");
    let ok_filter =
        prepare_granule_filter_lane(&dict, &[], &url_pred, Some(&ok_pool), &cancel, &mut ctx)
            .expect("funded url");
    assert_eq!(ok_fp.dict_len(), 2);
    drop((ok_fp, ok_filter));
    assert_eq!(ok_pool.reserved(), 0);

    cancel.cancel();
    assert!(matches!(
        PreparedDictBinding::from_values_array(
            &onpair,
            fp_opts.with_pool(&ok_pool).with_cancel(&cancel),
            &mut ctx
        ),
        Err(DataFusionError::Execution(_))
    ));
    assert!(matches!(
        prepare_granule_filter_lane(&dict, &[], &|_| true, Some(&ok_pool), &cancel, &mut ctx),
        Err(DataFusionError::Execution(_))
    ));
    assert_eq!(ok_pool.reserved(), 0);
}

/// Verifies `Constant` UTF-8 and Binary scalars borrow bytes without uncharged
/// allocations during fingerprint binding and URL predicate preparation.
#[test]
fn constant_scalar_borrows_bytes_without_allocation() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let fp_opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, false);
    let c_utf8 = ConstantArray::new(Scalar::from("https://google.com/c"), 3).into_array();
    let c_bin = ConstantArray::new(Scalar::from(b"bin-const".as_slice()), 2).into_array();
    let b_bin =
        PreparedDictBinding::from_values_array(&c_bin, fp_opts.with_pool(&ok_pool), &mut ctx)
            .expect("const bin");
    let cancel = CancellationToken::new();
    let (f_utf8_res, allocs) = count_thread_allocations(|| {
        prepare_granule_filter_lane(
            &c_utf8,
            &[],
            &|u| u.starts_with(b"https://google.com"),
            None,
            &cancel,
            &mut ctx,
        )
    });
    let f_utf8 = f_utf8_res.expect("const utf8");
    assert_eq!(allocs, 0);
    assert_eq!(b_bin.fingerprint(0), Some(fp128_bytes(b"bin-const")));
    drop((b_bin, f_utf8));
    assert_eq!(ok_pool.reserved(), 0);
}

/// Verifies constant URL lanes preserve mixed ancestor validity across sliced
/// inputs and partial final tiles during direct tile scanning.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn q23_constant_url_preserves_mixed_ancestor_validity_slice_and_tail() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let rows = 1_037_usize;
    let valid_bits: Vec<bool> = (0..rows)
        .map(|i| matches!(i, 0 | 2 | 1_024 | 1_026 | 1_036))
        .collect();
    let ancestor = Validity::from_iter(valid_bits);
    let sliced_url = SliceArray::new(
        ConstantArray::new(Scalar::from("https://google.com/ok"), rows + 20).into_array(),
        10..(10 + rows),
    )
    .into_array();
    let order_arr =
        PrimitiveArray::from_iter((0..rows).map(|i| 10_000_i64 + i64::try_from(i).unwrap()))
            .into_array();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cancel = CancellationToken::new();
    let pred = |u: &[u8]| u.starts_with(b"https://google.com");
    let anc_slice = std::slice::from_ref(&ancestor);
    let filter = prepare_granule_filter_lane(
        &sliced_url,
        anc_slice,
        &pred,
        Some(&pool),
        &cancel,
        &mut ctx,
    )
    .expect("filter");
    let order = open_granule_order_lane(order_arr, anc_slice, &mut ctx).expect("order");
    let mut storage = PreparedLaneStorage::new(Some(FusedReservation::new("s", &pool)));
    let mut batch =
        Phase1LocatorBatch::try_new(1, Some(FusedReservation::new("b", &pool))).expect("batch");
    let lanes = Q23GranuleLanes {
        filter: &filter,
        order: &order,
        url_pred: &pred,
    };
    let mut emitted = Vec::new();
    scan_phase1_granule_tiles(
        0,
        0..rows as u64,
        &lanes,
        &cancel,
        &mut storage,
        &mut batch,
        &mut |s| {
            emitted.extend_from_slice(s);
            Ok(())
        },
    )
    .expect("tile scan");
    let got_rows: Vec<u64> = emitted.iter().map(|e| e.locator.row_idx).collect();
    assert_eq!(got_rows, vec![0_u64, 2, 1_024, 1_026, 1_036]);
}

/// Verifies end-to-end Q23 Phase-1 scan and Phase-2 winner gather on a Vortex
/// file with a constant URL column, mixed struct ancestor validity, and a
/// partial final tile.
#[tokio::test]
async fn q23_constant_url_file_gathers_mixed_ancestor_validity() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::StructArray;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;

    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let rows = 1_037_usize;
    let valid_bits: Vec<bool> = (0..rows)
        .map(|i| matches!(i, 0 | 2 | 1_024 | 1_026 | 1_036))
        .collect();
    let order_arr =
        PrimitiveArray::from_iter((0..rows).map(|i| 10_000_i64 + i64::try_from(i).unwrap()))
            .into_array();
    let payloads = VarBinViewArray::from_iter_str((0..rows).map(|i| format!("pay-{i}")));
    let root_struct = StructArray::try_new(
        FieldNames::from(["url", "event_time", "payload"]),
        vec![
            ConstantArray::new(Scalar::from("https://google.com/ok"), rows).into_array(),
            order_arr,
            payloads.into_array(),
        ],
        rows,
        Validity::from_iter(valid_bits),
    )
    .expect("struct");
    let mut file_bytes = Vec::new();
    session
        .write_options()
        .write(&mut file_bytes, root_struct.into_array().to_array_stream())
        .await
        .expect("write");
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let path = Path::from("const_mixed_validity.vortex");
    let file_size = u64::try_from(file_bytes.len()).expect("len");
    store
        .put(&path, bytes::Bytes::from(file_bytes).into())
        .await
        .expect("put");
    let file = crate::oracle::vortex_scan::open_session_vortex_file(
        &session,
        &store,
        &datafusion::datasource::listing::PartitionedFile::new(path.to_string(), file_size),
    )
    .await
    .expect("open");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cancel = CancellationToken::new();
    let file_hits = collect_q23_phase1_sorted(&[&file], &pool, &cancel).await;
    let file_rows: Vec<u64> = file_hits.iter().map(|e| e.locator.row_idx).collect();
    assert_eq!(file_rows, vec![0_u64, 2, 1_024, 1_026, 1_036]);
    let winners: Vec<RowLocator> = file_hits.iter().map(|e| e.locator).collect();
    let gathered =
        gather_q23_winner_payload(&[file], "payload", &winners, Some(&pool), &cancel, &mut ctx)
            .await
            .expect("gather");
    let got_strs: Vec<_> = gathered
        .iter()
        .map(|s| s.as_utf8().value().expect("non-null").as_str().to_owned())
        .collect();
    assert_eq!(
        got_strs,
        vec!["pay-0", "pay-2", "pay-1024", "pay-1026", "pay-1036"]
    );
    drop(gathered);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies fixture-owned front-coded resolve metrics isolate independent
/// concurrent threads (> 64) with zero cross-thread interference or overwrites.
#[test]
fn front_coded_fixture_metrics_isolate_concurrent_threads() {
    use super::{CachedFrontCodedFingerprintsEntry, DictFingerprintTable};

    const THREADS: usize = 72;
    const ENTRIES: usize = 160;
    let session = oracle_vortex_session();
    let raw: Vec<Vec<u8>> = (0..ENTRIES)
        .map(|i| format!("concurrent-prefix-{i:03}").into_bytes())
        .collect();
    let refs: Vec<Option<&[u8]>> = raw.iter().map(|v| Some(v.as_slice())).collect();
    let onpair = build_front_coded_onpair_pco_array(&session, &refs, false);
    let barrier = Arc::new(std::sync::Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|tid| {
            let b = Arc::clone(&barrier);
            let arr = onpair.clone();
            let exp_raw = raw.clone();
            std::thread::spawn(move || {
                let fps = vec![[0x1_u64, 0x2_u64]; ENTRIES].into_boxed_slice();
                let entry = CachedFrontCodedFingerprintsEntry::new_for_test(
                    DictFingerprintTable {
                        fingerprints: fps,
                        validity: None,
                    },
                    arr,
                );
                b.wait();
                let mut scratch = entry.resolution_scratch();
                let misses = (tid % 5) + 1;
                let hits = tid % 3;
                for blk in 0..misses {
                    let code = blk * 32;
                    entry
                        .with_resolved_entry_bytes(
                            u32::try_from(code).unwrap(),
                            &mut scratch,
                            |opt| assert_eq!(opt, Some(exp_raw[code].as_slice())),
                        )
                        .expect("resolve miss");
                }
                for _ in 0..hits {
                    entry
                        .with_resolved_entry_bytes(0, &mut scratch, |opt| {
                            assert_eq!(opt, Some(exp_raw[0].as_slice()));
                        })
                        .expect("resolve hit");
                }
                let m = entry.resolve_metrics();
                assert_eq!(m.scratch_constructions, 1);
                assert_eq!(m.valid_misses, misses);
                assert_eq!(m.memo_hits, hits);
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread join");
    }
}

/// Verifies [`gather_q23_winner_payload`] enforces memory-pool admission on
/// winner scratch and retained output, handles `> 1,024` duplicate locators in
/// one granule, polls mid-gather cancellation across duplicate winners, and
/// settles all pool reservations to zero.
#[tokio::test]
async fn q23_winner_gather_enforces_pool_admission_duplicates_and_mid_cancel() {
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let (file, counts, _) =
        open_q23_counted_part(&store, &Path::from("q23_gov.vortex"), 128, 0, &[7, 42]).await;
    let files = [file];
    let winners: Vec<RowLocator> = (0..2_500_usize)
        .map(|i| RowLocator {
            part_id: 0,
            row_idx: if i % 2 == 0 { 42 } else { 7 },
        })
        .collect();
    let mut ctx = oracle_vortex_session().create_execution_ctx();

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let cancel_ok = CancellationToken::new();
    let denied = gather_q23_winner_payload(
        &files,
        "payload",
        &winners,
        Some(&tight),
        &cancel_ok,
        &mut ctx,
    )
    .await;
    assert!(matches!(
        denied,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tight.reserved(), 0);
    assert_eq!(counts[2].load(Ordering::SeqCst), 0);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let payload = gather_q23_winner_payload(
        &files,
        "payload",
        &winners,
        Some(&pool),
        &cancel_ok,
        &mut ctx,
    )
    .await
    .expect("duplicate gather");
    assert_eq!(payload.len(), 2_500);
    assert!(payload.reserved_bytes() > 0);
    assert_eq!(pool.reserved(), payload.reserved_bytes());
    for (i, s) in payload.iter().enumerate() {
        let got = s.as_utf8().value().expect("non-null").as_str();
        let expected = if i % 2 == 0 {
            "part-0-payload-00042"
        } else {
            "part-0-payload-00007"
        };
        assert_eq!(got, expected);
    }
    drop(payload);
    assert_eq!(pool.reserved(), 0);

    let cancel_mid = CancellationToken::new();
    let (mid_res, ops) = gather_q23_winner_payload_with_trip(
        &files,
        "payload",
        &winners,
        Some(&pool),
        &cancel_mid,
        &mut ctx,
        Some(3),
    )
    .await;
    assert!(matches!(mid_res, Err(DataFusionError::Execution(_))));
    assert!(ops < 3_000, "expected mid-gather abort, ran {ops} ops");
    assert_eq!(pool.reserved(), 0);
}

/// Runs [`gather_q23_winner_payload_with_trip`] with `trip_after_polls` and
/// asserts cancellation occurred in `expected_phase` at `expected_ops` with
/// zero lingering pool reservation.
async fn assert_q23_gather_phase_cancel(
    files: &[vortex::file::VortexFile],
    winners: &[RowLocator],
    trip_after_polls: usize,
    expected_phase: &str,
    expected_ops: usize,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cancel = CancellationToken::new();
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let (res, ops) = gather_q23_winner_payload_with_trip(
        files,
        "payload",
        winners,
        Some(&pool),
        &cancel,
        &mut ctx,
        Some(trip_after_polls),
    )
    .await;
    match res {
        Err(DataFusionError::Execution(msg)) => {
            assert!(
                msg.contains(expected_phase),
                "expected phase '{expected_phase}', got '{msg}'"
            );
        }
        Err(other) => panic!("expected Execution cancellation in {expected_phase}, got {other:?}"),
        Ok(_) => panic!("expected Execution cancellation in {expected_phase}, got Ok"),
    }
    assert_eq!(ops, expected_ops);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies deterministic mid-gather cancellation reaches sorting, run
/// discovery, and duplicate scalar extraction within the `1,024`-op bound and
/// settles all reservations to zero.
#[tokio::test]
async fn q23_winner_gather_cancels_in_sort_discovery_and_duplicate_extraction() {
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let (file, counts, _) =
        open_q23_counted_part(&store, &Path::from("q23_phases.vortex"), 128, 0, &[7, 42]).await;
    let files = [file];

    let sort_winners: Vec<RowLocator> = (0..200_usize)
        .map(|i| RowLocator {
            part_id: 0,
            row_idx: if i % 2 == 0 { 42 } else { 7 },
        })
        .collect();
    assert_q23_gather_phase_cancel(&files, &sort_winners, 2, "Q23 Phase-2 winner sort", 1_024)
        .await;
    assert_eq!(counts[2].load(Ordering::SeqCst), 0);

    let dup_winners = vec![
        RowLocator {
            part_id: 0,
            row_idx: 42,
        };
        1_100
    ];
    assert_q23_gather_phase_cancel(&files, &dup_winners, 6, "Q23 Phase-2 run discovery", 5_120)
        .await;
    assert_eq!(counts[2].load(Ordering::SeqCst), 0);

    assert_q23_gather_phase_cancel(
        &files,
        &dup_winners,
        7,
        "Q23 Phase-2 scalar extraction",
        6_144,
    )
    .await;
    assert!(counts[2].load(Ordering::SeqCst) >= 1);
}

/// Verifies a tight pool granting winner key/locator scratch admission cleanly
/// refuses retained output storage (both `Vec<Scalar>` and variable-length
/// payload growth) and settles to zero.
#[tokio::test]
async fn q23_winner_gather_grants_scratch_and_refuses_output_storage() {
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let (file, counts, _) =
        open_q23_counted_part(&store, &Path::from("q23_tight.vortex"), 128, 0, &[42]).await;
    let files = [file];
    let winners = vec![
        RowLocator {
            part_id: 0,
            row_idx: 42,
        };
        16
    ];
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let cancel = CancellationToken::new();

    let scratch_only = 16 * size_of::<(u32, u64, usize)>();
    let pool_vec_denied: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(scratch_only));
    let res1 = gather_q23_winner_payload(
        &files,
        "payload",
        &winners,
        Some(&pool_vec_denied),
        &cancel,
        &mut ctx,
    )
    .await;
    assert!(matches!(res1, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(pool_vec_denied.reserved(), 0);
    assert_eq!(counts[2].load(Ordering::SeqCst), 0);

    let with_vec_no_str = scratch_only + 16 * size_of::<Scalar>() + 10;
    let pool_str_denied: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(with_vec_no_str));
    let res2 = gather_q23_winner_payload(
        &files,
        "payload",
        &winners,
        Some(&pool_str_denied),
        &cancel,
        &mut ctx,
    )
    .await;
    assert!(matches!(res2, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(pool_str_denied.reserved(), 0);
}

/// External [`vortex::buffer::ByteBuffer`] owner tracking source granule buffer
/// drops across [`gather_q23_winner_payload`].
#[derive(Debug)]
struct TrackedSegmentOwner {
    bytes: vortex::buffer::ByteBuffer,
    drops: Arc<AtomicUsize>,
}

impl AsRef<[u8]> for TrackedSegmentOwner {
    /// Exposes the underlying immutable segment slice.
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

impl Drop for TrackedSegmentOwner {
    /// Records destruction of the large source segment buffer.
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

/// [`SegmentSource`] wrapper tagging `tracked_seg` fetches with
/// [`TrackedSegmentOwner`] so tests can observe buffer lifetime after granule
/// completion.
struct SegmentDropWrapper {
    inner: Arc<dyn SegmentSource>,
    tracked_segs: HashSet<SegmentId>,
    created: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}

impl SegmentSource for SegmentDropWrapper {
    /// Wraps fetched [`TrackedSegmentOwner`] payloads for `tracked_segs`.
    fn request(&self, id: SegmentId) -> SegmentFuture {
        let fut = self.inner.request(id);
        if !self.tracked_segs.contains(&id) {
            return fut;
        }
        let created = Arc::clone(&self.created);
        let drops = Arc::clone(&self.drops);
        Box::pin(async move {
            let handle = fut.await?;
            let host = handle.try_to_host_sync()?;
            let align = host.alignment();
            created.fetch_add(1, Ordering::SeqCst);
            let tagged = vortex::buffer::ByteBuffer::from_external_owner(
                TrackedSegmentOwner { bytes: host, drops },
                align,
            );
            Ok(vortex::array::buffer::BufferHandle::new_host(tagged))
        })
    }
}

/// Builds an uncompressed `VortexFile` whose `"payload"` `VarBinArray` holds
/// a 1 MiB non-winner string at row 0 and `"tiny-win"` at row 1, tagged with
/// [`SegmentDropWrapper`].
async fn open_large_backing_varbin_file()
-> (vortex::file::VortexFile, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::dtype::{DType, FieldNames, Nullability};
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};

    let session = oracle_vortex_session();
    let big = "x".repeat(1 << 20);
    let payloads = VarBinArray::from_iter(
        [Some(big.as_str()), Some("tiny-win")],
        DType::Utf8(Nullability::NonNullable),
    )
    .into_array();
    let root_struct = vortex::array::arrays::StructArray::try_new(
        FieldNames::from(["payload"]),
        vec![payloads],
        2,
        Validity::NonNullable,
    )
    .expect("struct");
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_btrblocks_builder(BtrBlocksCompressorBuilder::empty())
        .build();
    let mut file_bytes = Vec::new();
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut file_bytes, root_struct.into_array().to_array_stream())
        .await
        .expect("write");
    let opened = session
        .open_options()
        .open_buffer(vortex::buffer::ByteBuffer::from(file_bytes))
        .expect("open");
    let mut tracked_segs = HashSet::new();
    collect_col_segments_from_root(opened.footer().layout(), 0, &mut tracked_segs);
    let created = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let wrapped = opened
        .clone()
        .with_segment_source(Arc::new(SegmentDropWrapper {
            inner: opened.segment_source(),
            tracked_segs,
            created: Arc::clone(&created),
            drops: Arc::clone(&drops),
        }));
    (wrapped, created, drops)
}

/// Verifies a short winning `Utf8` scalar sliced from a 1 MiB `VarBin` source
/// buffer (a) refuses admission below logical bytes, (b) detaches into tightly
/// sized storage without retaining the 1 MiB source buffer under exact logical
/// accounting, and (c) settles to zero on drop.
#[tokio::test]
async fn q23_winner_gather_detaches_short_scalar_from_large_source_buffer() {
    let (file, created, drops) = open_large_backing_varbin_file().await;
    let files = [file];
    let winners = [RowLocator {
        part_id: 0,
        row_idx: 1,
    }];
    let cancel = CancellationToken::new();
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let base = size_of::<(u32, u64, usize)>() + size_of::<Scalar>();

    let low_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + 7));
    let denied = gather_q23_winner_payload(
        &files,
        "payload",
        &winners,
        Some(&low_pool),
        &cancel,
        &mut ctx,
    )
    .await;
    assert!(matches!(
        denied,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(low_pool.reserved(), 0);
    assert_eq!(drops.load(Ordering::SeqCst), created.load(Ordering::SeqCst));

    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + 8));
    let payload = gather_q23_winner_payload(
        &files,
        "payload",
        &winners,
        Some(&exact_pool),
        &cancel,
        &mut ctx,
    )
    .await
    .expect("exact logical budget must fit detached short winner");
    assert!(created.load(Ordering::SeqCst) >= 2);
    assert_eq!(drops.load(Ordering::SeqCst), created.load(Ordering::SeqCst));
    let val = payload[0].as_utf8().value().expect("non-null");
    assert_eq!(val.as_str(), "tiny-win");
    assert!(
        val.inner()
            .external_owner::<TrackedSegmentOwner>()
            .is_none()
    );
    assert_eq!(payload.reserved_bytes(), size_of::<Scalar>() + 8);
    assert_eq!(exact_pool.reserved(), payload.reserved_bytes());
    drop(payload);
    assert_eq!(exact_pool.reserved(), 0);
}
