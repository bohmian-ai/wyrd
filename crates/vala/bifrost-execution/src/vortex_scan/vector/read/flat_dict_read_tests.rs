use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vortex::VortexSessionDefault as _;
use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, IntoArray as _, VortexSessionExecute as _};
use vortex::dtype::{DType, Nullability};
use vortex::session::VortexSession;
use wyrd_spec::DataTenantId;

use crate::fused::distinct_exec::plan::TextPart;
use crate::storage::dictionary::key::{FingerprintKeys, fp128_bytes};
use crate::storage::file_cache::{
    CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
    flat_dict_fp128_builds, varbin_array_from_retained_flat_dict,
};
use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
use crate::vortex_scan::prepared_lanes::dict::{
    PreparedDictLane, open_prepared_dict_lane_and_part,
};
use crate::vortex_scan::vector::DictValuesCache;

/// Opens the prepared lane an aggregate uses to read `codes` into `values`.
///
/// # Errors
///
/// Returns the lane's decode, admission, or cancellation error.
///
/// # Panics
///
/// Panics if the pair is not a dictionary the prepared lane supports.
fn open_lane(
    codes: Vec<u32>,
    values: VortexArrayRef,
    pool: &Arc<dyn MemoryPool>,
    session: &VortexSession,
) -> DataFusionResult<(PreparedDictLane, TextPart)> {
    let dict = DictArray::try_new(PrimitiveArray::from_iter(codes).into_array(), values)
        .expect("dictionary")
        .into_array();
    let (lane, part, _) = open_prepared_dict_lane_and_part(
        &dict,
        &[],
        FingerprintKeys::process(),
        pool,
        &CancellationToken::new(),
        &mut session.create_execution_ctx(),
    )?
    .expect("prepared lane");
    Ok((lane, part))
}

/// Exercises sparse codes over a large dictionary and worker eviction under a
/// shared grant.
///
/// # Panics
///
/// Panics if sparse codes lose rows, a grant too small for the dictionary's
/// identities is exceeded, or charges outlive their owner.
#[test]
fn sparse_codes_and_decoded_values_fit_the_worker_grant() {
    const ROWS: usize = 10_000;
    let session = VortexSession::default();
    let keys = (0..512).map(|i| format!("key{i}")).collect::<Vec<_>>();
    let values =
        VarBinViewArray::from_iter_str(keys.iter().map(String::as_str).cycle().take(100_000))
            .into_array();
    let codes: Vec<u32> = (0..512u32).cycle().take(ROWS).collect();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 10));
    assert!(matches!(
        open_lane(codes.clone(), values.clone(), &pool, &session),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), 0);

    let roomy: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let (lane, part) = open_lane(codes, values, &roomy, &session).expect("sparse decode");
    let mut storage = PreparedLaneStorage::new_unpooled();
    for start in (0..ROWS).step_by(1024) {
        let rows = start..(start + 1024).min(ROWS);
        let tile = lane
            .decode_fingerprint_tile(rows.clone(), &mut storage)
            .expect("sparse tile");
        for (row, fp) in rows.zip(tile.fingerprints) {
            assert_eq!(*fp, fp128_bytes(keys[row % keys.len()].as_bytes()));
        }
    }
    drop((lane, part, storage));
    assert_eq!(roomy.reserved(), 0);

    let mut cache = DictValuesCache::new(&pool);
    let mut ctx = session.create_execution_ctx();
    for i in 0..40 {
        let values = PrimitiveArray::from_iter(i..i + 2048_i32).into_array();
        assert_eq!(
            cache
                .get_or_decode_prim(&values, &mut ctx)
                .expect("evict cold values")
                .get_i64(0),
            Some(i64::from(i))
        );
    }
    assert!(pool.reserved() > 0);
    drop(cache);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a cached `FlatDict` fixture with `dict_len` URL-shaped entries.
fn build_cached_flat_dict_fixture(
    dict_len: usize,
) -> (
    FlatDict,
    Arc<crate::storage::file_cache::ChargedEntry<FlatDict>>,
    vortex::array::ArrayRef,
) {
    let mut offsets = Vec::with_capacity(dict_len + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for i in 0..dict_len {
        let s = format!("https://domain-{:03}.example.com/path/{i:06}", i % 64);
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: false,
        empty_code: None,
        is_binary: false,
    };
    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let key = FlatDictKey::logical(
        DataTenantId::new(Uuid::now_v7()).expect("valid tenant id"),
        ObjectIdentity::from_path("test/flat_dict_read.vortex", None),
        0,
        1,
    );
    let est_bytes = flat.retained_bytes();
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(key, est_bytes, || Ok::<_, ()>(flat.clone()))
        .expect("cache admits flat dict")
    else {
        panic!("expected cached FlatDict");
    };
    let retained = RetainedFlatDict::Cached(Arc::clone(&entry));
    let values =
        varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable));
    (flat, entry, values)
}

/// A lane over an already-decoded `RetainedFlatDict` borrows its strings from
/// the cached dictionary and hashes its entries once across lanes, however
/// sparse the addressed codes are.
///
/// # Panics
///
/// Panics if a lane copies a string, rebuilds the fingerprints, or charges the
/// query for cached bytes.
#[test]
fn retained_flat_dict_skips_sparse_take_and_reuses_entry_hashes() {
    let (flat, entry, values) = build_cached_flat_dict_fixture(4_096);
    let codes: Vec<u32> = (0..32u32).map(|r| (r * 97) % 4_096).collect();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let session = VortexSession::default();

    let builds_before = flat_dict_fp128_builds();
    for _ in 0..2 {
        let (lane, part) =
            open_lane(codes.clone(), values.clone(), &pool, &session).expect("retained lane");
        assert_eq!(lane.binding().hashed_fingerprints(), 0);
        assert_eq!(pool.reserved(), 0, "cached strings are not charged again");
        for &code in &codes {
            let expected = flat.get_bytes(code).expect("valid code");
            assert_eq!(
                lane.binding().fingerprint(code),
                Some(fp128_bytes(expected))
            );
            let bytes = part.resolve_bytes(code).expect("resident string");
            assert_eq!(bytes, expected);
            let cached = entry.value().get_bytes(code).expect("cached string");
            assert!(std::ptr::eq(bytes, cached), "strings are borrowed");
        }
    }
    assert_eq!(flat_dict_fp128_builds() - builds_before, 1);
}

#[test]
fn resolve_arrow_dict_entry_covers_all_eight_integer_key_types_and_nulls() {
    use arrow::array::{
        Array, DictionaryArray, PrimitiveArray as ArrowPrimitiveArray, StringArray,
    };
    use arrow::datatypes::{
        ArrowDictionaryKeyType, DataType, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type,
        UInt16Type, UInt32Type, UInt64Type,
    };

    fn check_key_type<K: ArrowDictionaryKeyType>()
    where
        K::Native: TryFrom<usize>,
        <K::Native as TryFrom<usize>>::Error: std::fmt::Debug,
    {
        let values: Arc<dyn Array> = Arc::new(StringArray::from(vec!["alpha", "beta", "gamma"]));
        let k0 = K::Native::try_from(0).expect("0 fits");
        let k2 = K::Native::try_from(2).expect("2 fits");
        let keys = ArrowPrimitiveArray::<K>::from_iter([Some(k2), None, Some(k0)]);
        let dict = DictionaryArray::<K>::try_new(keys, values).expect("dict");

        let (vals0, idx0) = super::resolve_arrow_dict_entry(&dict, 0).expect("row 0");
        assert_eq!(idx0, Some(2));
        assert_eq!(
            vals0
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("str")
                .value(2),
            "gamma"
        );

        let (vals1, idx1) = super::resolve_arrow_dict_entry(&dict, 1).expect("row 1 null");
        assert_eq!(idx1, None);
        assert_eq!(vals1.data_type(), &DataType::Utf8);

        let (_vals2, idx2) = super::resolve_arrow_dict_entry(&dict, 2).expect("row 2");
        assert_eq!(idx2, Some(0));
    }

    check_key_type::<Int8Type>();
    check_key_type::<Int16Type>();
    check_key_type::<Int32Type>();
    check_key_type::<Int64Type>();
    check_key_type::<UInt8Type>();
    check_key_type::<UInt16Type>();
    check_key_type::<UInt32Type>();
    check_key_type::<UInt64Type>();

    // Non-dictionary array must return an execution error.
    let plain = StringArray::from(vec!["plain"]);
    assert!(super::resolve_arrow_dict_entry(&plain, 0).is_err());
}

/// A compressed dictionary is refused before the decoder asks for its payload,
/// and an admitted one resolves every entry and releases its whole charge.
///
/// # Panics
///
/// Panics if a payload is allocated before admission, a null is lost, or the
/// charge leaks.
#[test]
fn byte_governed_morsel_limit_and_dict_eval_contract_sparse_peak() {
    use vortex::array::memory::{MemorySessionExt as _, RecyclingBufferAllocator};
    use vortex_onpair::{Config, onpair_compress};

    let session = VortexSession::default();
    let long = "a".repeat(64 * 1024);
    let entries = (0..2048).map(|i| match i {
        17 => Some(long.as_str()),
        18 => None,
        _ => Some("short"),
    });
    let compressed = onpair_compress(
        &VarBinViewArray::from_iter_nullable_str(entries).into_array(),
        Config::default(),
        &mut session.create_execution_ctx(),
    )
    .expect("compress")
    .into_array();
    let sliced = compressed.slice(1..33).expect("sliced dictionary");

    for (limit, values, codes, admitted) in [
        (4096, &compressed, [17, 18, 17], false),
        (4096, &sliced, [16, 17, 16], false),
        (1 << 20, &compressed, [17, 18, 17], true),
        (1 << 20, &sliced, [16, 17, 16], true),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let allocator = RecyclingBufferAllocator::new(0);
        let governed = session.fork().with_allocator(allocator.as_allocator_ref());
        let opened = open_lane(codes.to_vec(), values.clone(), &pool, &governed);
        if !admitted {
            assert!(matches!(
                opened,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert!(
                allocator.stats().requested_bytes < 64 * 1024,
                "decoded before admission: {:?}",
                allocator.stats()
            );
            assert_eq!(pool.reserved(), 0);
            continue;
        }
        let (lane, part) = opened.expect("sufficient grant");
        assert!(!lane.binding().is_valid(codes[1]), "null entry survives");
        let whole = part
            .with_resolved_bytes(codes[0], |bytes| Ok(bytes == long.as_bytes()))
            .expect("long entry");
        assert!(whole, "long entry survives");
        assert!(pool.reserved() > 0, "admitted identities are charged");
        drop((lane, part));
        assert_eq!(pool.reserved(), 0);
    }
}

/// Physical rows outside the logical dictionary slice are never addressable.
///
/// # Panics
///
/// Panics if an invalid code reads the adjacent slice or overflows on rebase.
#[test]
fn sparse_rejects_codes_outside_the_dictionary_slice() {
    let session = VortexSession::default();
    let values = VarBinViewArray::from_iter_str(["value"; 64])
        .into_array()
        .slice(1..33)
        .expect("sliced dictionary");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    for code in [32u32, u32::MAX] {
        let (lane, part) =
            open_lane(vec![code], values.clone(), &pool, &session).expect("lazy code validation");
        let mut storage = PreparedLaneStorage::new_unpooled();
        assert!(lane.decode_fingerprint_tile(0..1, &mut storage).is_err());
        assert_eq!(lane.binding().fingerprint(code), None);
        assert!(matches!(
            part.with_resolved_bytes(code, |bytes| Ok(bytes.len())),
            Err(DataFusionError::Execution(_))
        ));
        drop((lane, part, storage));
        assert_eq!(pool.reserved(), 0);
    }
}
