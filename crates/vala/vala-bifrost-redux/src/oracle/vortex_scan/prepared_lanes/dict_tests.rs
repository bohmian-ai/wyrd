//! Prepared dictionary binding tests: retained flat-dictionary reuse,
//! wrapper peeling, hash accounting, and staging admission.

use std::sync::Arc;

use datafusion::execution::memory_pool::GreedyMemoryPool;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::{DictArray, PrimitiveArray};
use vortex::dtype::{DType, Nullability};
use vortex::layout::arrays::shared::Shared;
use wyrd_spec::DataTenantId;

use super::*;
use crate::oracle::vortex_scan::{ObjectIdentity, oracle_vortex_session};
use crate::storage::file_cache::{
    CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, flat_dict_fp128_builds,
};

fn make_test_flat_dict(entries: &[&str]) -> FlatDict {
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0_u32);
    for s in entries {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("u32 offset"));
    }
    FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: false,
        empty_code: None,
        is_binary: false,
    }
}

#[test]
fn prepared_dict_reuses_retained_flat_dict_slices_and_fp128_once() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
    let flat = make_test_flat_dict(&["alpha", "beta", "gamma", "delta", "epsilon"]);
    let CacheOutcome::Cached(entry) = file_cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id: DataTenantId::new_v7(),
                object: ObjectIdentity::from_path("tenant/a1_test.vortex", None),
                col_id: 7,
                dict_slice_id: 0,
            },
            flat.retained_bytes(),
            || Ok::<_, ()>(flat),
        )
        .expect("admit")
    else {
        panic!("expected cached flat dict");
    };
    let parent = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&entry)),
        DType::Utf8(Nullability::NonNullable),
    );
    let wrapped_parent = Shared::new(parent.clone()).into_array();
    let builds_before = flat_dict_fp128_builds();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let opts =
        PreparedDictOptions::new(FingerprintKeys::process(), true, false, false).with_pool(&pool);

    let b1 =
        PreparedDictBinding::from_values_array(&parent.slice(1..4).expect("s1"), opts, &mut ctx)
            .expect("b1");
    let b2 = PreparedDictBinding::from_values_array(
        &Shared::new(wrapped_parent.slice(2..5).expect("s2")).into_array(),
        opts,
        &mut ctx,
    )
    .expect("b2");
    assert_eq!(flat_dict_fp128_builds() - builds_before, 1);
    assert_eq!(b1.fingerprint(1), b2.fingerprint(0));
    assert_eq!(
        b1.fingerprint(1),
        Some(entry.entry_fp128(None).expect("fp")[2])
    );

    let codes = PrimitiveArray::from_iter([1_u32, 2, 3, 4]).into_array();
    let dict = DictArray::try_new(codes, wrapped_parent)
        .expect("dict")
        .into_array();
    let sliced_dict = Shared::new(dict.slice(1..3).expect("sd")).into_array();
    let cancel = CancellationToken::new();
    let (lane, part, is_fc) = open_prepared_dict_lane_and_part(
        &sliced_dict,
        &[],
        FingerprintKeys::process(),
        &pool,
        &cancel,
        &session,
        &mut ctx,
    )
    .expect("open")
    .expect("some lane");
    assert!(!is_fc);
    assert!(matches!(part, TextPart::FlatDict(_)));
    assert_eq!(lane.binding().fingerprint(2), b2.fingerprint(0));
}

/// `hashed_fingerprints` counts hashes actually computed while binding:
/// nullable entries skip hashing, a slice keeps its unsliced build count,
/// a constant hashes once and a `NULL` constant never, and a borrowed
/// cache-entry table counts zero.
///
/// # Panics
///
/// Panics if a binding fails or a count differs.
#[test]
fn hashed_fingerprints_count_actual_hashes() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let opts =
        PreparedDictOptions::new(FingerprintKeys::process(), true, false, false).with_pool(&pool);
    let mut hashed = |values: &ArrayRef| {
        PreparedDictBinding::from_values_array(values, opts, &mut ctx)
            .expect("bind")
            .hashed_fingerprints()
    };
    let nullable = VarBinViewArray::from_iter_nullable_str([Some("a"), None, Some("c"), Some("d")])
        .into_array();
    assert_eq!(hashed(&nullable), 3);
    assert_eq!(hashed(&nullable.slice(1..3).expect("slice")), 3);
    let constant = vortex::array::arrays::ConstantArray::new(Scalar::from("k"), 5);
    assert_eq!(hashed(&constant.into_array()), 1);
    let null_dtype = DType::Utf8(Nullability::Nullable);
    let null_constant = vortex::array::arrays::ConstantArray::new(Scalar::null(null_dtype), 5);
    assert_eq!(hashed(&null_constant.into_array()), 0);

    let cache = ImmutableFileCache::new(64 << 20, None);
    let flat = make_test_flat_dict(&["x", "y", "z"]);
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id: DataTenantId::new_v7(),
                object: ObjectIdentity::from_path("tenant/e11_hashed.vortex", None),
                col_id: 3,
                dict_slice_id: 0,
            },
            flat.retained_bytes(),
            || Ok::<_, ()>(flat),
        )
        .expect("admit")
    else {
        panic!("expected cached flat dict");
    };
    let cached = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(entry),
        DType::Utf8(Nullability::NonNullable),
    );
    assert_eq!(hashed(&cached), 0);
}

#[test]
fn prepared_dict_fp128_slot_retries_cleanly_after_cancelled_build() {
    let cache = ImmutableFileCache::new(64 << 20, None);
    let flat = make_test_flat_dict(&["k0", "k1", "k2"]);
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id: DataTenantId::new_v7(),
                object: ObjectIdentity::from_path("tenant/a1_retry.vortex", None),
                col_id: 9,
                dict_slice_id: 0,
            },
            flat.retained_bytes(),
            || Ok::<_, ()>(flat),
        )
        .expect("admit")
    else {
        panic!("expected cached");
    };
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let builds_before = flat_dict_fp128_builds();
    assert!(entry.entry_fp128(Some(&cancelled)).is_err());
    let ok_table = entry
        .entry_fp128(None)
        .expect("retry after cancel succeeds");
    assert_eq!(ok_table.len(), 3);
    assert_eq!(flat_dict_fp128_builds() - builds_before, 1);
}

/// Ordinary `OnPair` values bind as plain strings whether bare, `Shared`,
/// or sliced, charging their transient decode to the pool; only proven
/// front-coding metadata (`front_coded`) selects prefix reconstruction.
///
/// # Panics
///
/// Panics if compression, binding, or a fingerprint assertion fails.
#[test]
fn plain_onpair_values_bind_as_plain_strings_through_wrappers() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let plain = ["a", "b", "ab", "abc", "b"];
    let vbv = VarBinViewArray::from_iter_str(plain);
    let onpair = vortex_onpair::onpair_compress(
        &vbv.into_array(),
        vortex_onpair::Config::default(),
        &mut ctx,
    )
    .expect("onpair compress")
    .into_array();
    assert!(onpair.as_opt::<OnPair>().is_some());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let keys = FingerprintKeys::process();
    let opts = PreparedDictOptions::new(keys, true, true, false).with_pool(&pool);
    let shared = Shared::new(onpair.clone()).into_array();
    let sliced = Shared::new(shared.slice(1..4).expect("slice")).into_array();
    for (values, expect) in [
        (&onpair, &plain[..]),
        (&shared, &plain[..]),
        (&sliced, &plain[1..4]),
    ] {
        let binding = PreparedDictBinding::from_values_array(values, opts, &mut ctx).expect("bind");
        assert_eq!(binding.dict_len(), expect.len());
        for (code, s) in (0_u32..).zip(expect) {
            assert_eq!(
                binding.fingerprint(code),
                Some(keys.fingerprint(s.as_bytes()))
            );
            assert_eq!(binding.byte_length(code), u32::try_from(s.len()).ok());
        }
    }
    assert_eq!(pool.reserved(), 0);

    let fc = ["alpha", "alphabet", "alpine"];
    let fc_vbv = VarBinViewArray::from_iter_nullable_bin(
        [
            &b"alpha"[..],
            &[5, b'b', b'e', b't'][..],
            &[3, b'i', b'n', b'e'][..],
        ]
        .map(Some),
    );
    let fc_onpair = vortex_onpair::onpair_compress(
        &fc_vbv.into_array(),
        vortex_onpair::Config::default(),
        &mut ctx,
    )
    .expect("fc compress")
    .into_array();
    let fc_opts = PreparedDictOptions::new(keys, true, false, true).with_pool(&pool);
    let fc_binding =
        PreparedDictBinding::from_values_array(&fc_onpair, fc_opts, &mut ctx).expect("fc bind");
    for (code, s) in (0_u32..).zip(fc) {
        assert_eq!(
            fc_binding.fingerprint(code),
            Some(keys.fingerprint(s.as_bytes()))
        );
    }
}

/// Binding a front-coded `OnPair` dictionary charges its decoded staging
/// before decoding: a pool too small for that staging refuses the source
/// itself, and a roomy pool settles to zero once the binding drops.
///
/// # Panics
///
/// Panics if compression fails, the refusal is not the source charge, or
/// the pool does not settle.
#[test]
fn front_coded_onpair_source_admits_staging_before_decode() {
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let encoded = [
        &b"alpha"[..],
        &[5, b'b', b'e', b't'][..],
        &[3, b'i', b'n'][..],
    ];
    let fc = vortex_onpair::onpair_compress(
        &VarBinViewArray::from_iter_nullable_bin(encoded.map(Some)).into_array(),
        vortex_onpair::Config::default(),
        &mut ctx,
    )
    .expect("fc compress")
    .into_array();
    let keys = FingerprintKeys::process();
    let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1));
    let opts = PreparedDictOptions::new(keys, true, false, true).with_pool(&tiny);
    let Err(err) = PreparedDictBinding::from_values_array(&fc, opts, &mut ctx) else {
        panic!("tiny pool must refuse");
    };
    assert!(
        matches!(&err, DataFusionError::ResourcesExhausted(m) if m.contains("front-coded-source")),
        "{err}"
    );
    assert_eq!(tiny.reserved(), 0);
    let roomy: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let opts = PreparedDictOptions::new(keys, true, false, true).with_pool(&roomy);
    let binding = PreparedDictBinding::from_values_array(&fc, opts, &mut ctx).expect("bind");
    assert_eq!(binding.fingerprint(2), Some(keys.fingerprint(b"alpin")));
    drop(binding);
    assert_eq!(roomy.reserved(), 0);
}

/// Flat-dictionary admission sizes an entry before building it: the estimate
/// equals the built entry's retained bytes for all-valid views and for
/// nullable `VarBin` values.
///
/// # Panics
///
/// Panics if measuring or building fails or an estimate is wrong.
#[test]
fn flat_dict_sizing_estimate_matches_built_retained_bytes() {
    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let views = VarBinViewArray::from_iter_str(["alpha", "", "gamma"]).into_array();
    let sizing = FlatDictSizing::measure(&views, &mut ctx)
        .expect("measure")
        .expect("sized");
    assert!(sizing.mask.all_true());
    let built = sizing.build(&views).expect("build");
    assert_eq!(sizing.estimated_bytes(), built.retained_bytes());
    let nullable = vortex::array::arrays::VarBinArray::from_iter(
        [Some("ab"), None, Some("cde")],
        DType::Utf8(Nullability::Nullable),
    )
    .into_array();
    let sizing = FlatDictSizing::measure(&nullable, &mut ctx)
        .expect("measure")
        .expect("sized");
    let built = NullableFlatDict {
        flat: sizing.build(&nullable).expect("build"),
        validity: Some(sizing.mask.to_bit_buffer()),
    };
    assert_eq!(sizing.estimated_bytes(), built.retained_bytes());
    assert_eq!(built.flat.bytes, b"abcde".to_vec());
}

/// An uncached plain `OnPair` dictionary admits its decode before decoding,
/// with or without a session decode cache (the in-memory dictionary has no
/// stable cache identity), and the charge stays pinned to the decoded views
/// after the lane drops.
///
/// # Panics
///
/// Panics if compression fails, the refusal is not the decode charge, or the
/// charge does not live exactly as long as the decoded views.
#[test]
fn uncached_onpair_lane_admits_decode_and_pins_charge_to_part() {
    let cache = Arc::new(crate::storage::DecodedOnPairCache::new(16 << 20, None));
    let cached = crate::oracle::vortex_scan::with_session_decoded_onpair_cache(
        oracle_vortex_session(),
        Arc::clone(&cache),
    );
    for session in [oracle_vortex_session(), cached] {
        assert_uncached_onpair_lane_admits_decode(&session);
    }
    assert_eq!(
        cache.total_bytes(),
        0,
        "no stable identity: the cache stays empty"
    );
}

/// Opens an in-memory `OnPair` dictionary lane under `session`: a tiny pool
/// refuses the pre-admitted decode, a sufficient one pins the exact charge
/// to the decoded views.
///
/// # Panics
///
/// Panics if an assertion of
/// [`uncached_onpair_lane_admits_decode_and_pins_charge_to_part`] fails.
fn assert_uncached_onpair_lane_admits_decode(session: &VortexSession) {
    let mut ctx = session.create_execution_ctx();
    let plain = VarBinViewArray::from_iter_str(["a", "b", "ab", "abc"]).into_array();
    let values = vortex_onpair::onpair_compress(&plain, vortex_onpair::Config::default(), &mut ctx)
        .expect("onpair compress")
        .into_array();
    let codes = PrimitiveArray::from_iter([3_u32, 0, 2]).into_array();
    let dict = DictArray::try_new(codes, values)
        .expect("dict")
        .into_array();
    let cancel = CancellationToken::new();
    let keys = FingerprintKeys::process();
    let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1));
    let Err(err) =
        open_prepared_dict_lane_and_part(&dict, &[], keys, &tiny, &cancel, session, &mut ctx)
    else {
        panic!("tiny pool must refuse the decode");
    };
    assert!(
        matches!(&err, DataFusionError::ResourcesExhausted(m) if m.contains("plain-decode")),
        "{err}"
    );
    assert_eq!(tiny.reserved(), 0);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (lane, part, _) =
        open_prepared_dict_lane_and_part(&dict, &[], keys, &pool, &cancel, session, &mut ctx)
            .expect("open")
            .expect("lane");
    let TextPart::DirectVarBinView(vbv) = &part else {
        panic!("expected decoded views");
    };
    assert_eq!(vbv.bytes_at(3).as_slice(), b"abc");
    drop(lane);
    assert!(pool.reserved() > 0, "decode charge outlives the lane");
    drop(part);
    assert_eq!(pool.reserved(), 0);
}

/// Codes the prepared code lane cannot open (here chunked) are sliced to the
/// addressed rows, admitted, and decoded once; the lane holds exactly that
/// charge until it drops.
///
/// # Panics
///
/// Panics if the fallback is not taken, decodes unsliced codes, or leaks.
#[test]
fn unsupported_codes_are_sliced_and_admitted_before_decode() {
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let chunk = |c: [u32; 2]| PrimitiveArray::from_iter(c).into_array();
    let codes = vortex::array::arrays::ChunkedArray::try_new(
        vec![chunk([0, 1]), chunk([2, 1])],
        DType::Primitive(PType::U32, Nullability::NonNullable),
    )
    .expect("chunked")
    .into_array();
    let values = VarBinViewArray::from_iter_str(["x", "y", "z"]).into_array();
    let dict = DictArray::try_new(codes, values)
        .expect("dict")
        .into_array();
    let sliced = Shared::new(dict.slice(1..3).expect("slice")).into_array();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = CancellationToken::new();
    let keys = FingerprintKeys::process();
    let (lane, _part, _) =
        open_prepared_dict_lane_and_part(&sliced, &[], keys, &pool, &cancel, &session, &mut ctx)
            .expect("open")
            .expect("lane");
    let charge = lane.decoded_codes_charge.as_ref().expect("fallback decode");
    assert_eq!(charge.reserved(), 2 * size_of::<u32>());
    drop(lane);
    assert_eq!(pool.reserved(), 0);
}
