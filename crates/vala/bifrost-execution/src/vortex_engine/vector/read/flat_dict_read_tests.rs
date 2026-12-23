use std::sync::Arc;

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use uuid::Uuid;
use vortex::VortexSessionDefault as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::{DType, Nullability};
use vortex::mask::Mask;
use vortex::session::VortexSession;
use wyrd_spec::DataTenantId;

use super::{resolve_str_segment, sparse_str_dict_take_calls};
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
use crate::storage::file_cache::{
    CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
    varbin_array_from_retained_flat_dict,
};
use crate::vortex_engine::german_str::{
    SharedBorrowedDictRegistry, StrArena, StrStore, hash_opt_bytes,
};
use crate::vortex_engine::vector::{DictCodes, DictValuesCache, VortexColumn, WorkerScratch};

/// Exercises sparse code growth and worker eviction under a shared grant.
///
/// # Panics
///
/// Panics if sparse remapping loses rows or dictionary charges outlive the cache.
#[test]
fn sparse_codes_and_decoded_values_fit_the_worker_grant() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 10));
    let shared = SharedBorrowedDictRegistry::new(&pool, false);
    let mut cache = DictValuesCache::new(&pool);
    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut arena = StrArena::default();
    let mut local = Vec::new();
    let mut scratch = WorkerScratch {
        dict_cache: &mut cache,
        shared_dicts: &shared,
        shared_eval: None,
        local_dicts: &mut local,
        arena: &mut arena,
        hasher: &hasher,
        ctx: &mut ctx,
    };
    let keys = (0..512).map(|i| format!("key{i}")).collect::<Vec<_>>();
    let values =
        VarBinViewArray::from_iter_str(keys.iter().map(String::as_str).cycle().take(100_000))
            .into_array();
    let codes = DictCodes::Primitive(PrimitiveArray::from_iter((0..512u32).cycle().take(10_000)));
    let mut out = Vec::new();
    let column = VortexColumn::Dict {
        codes,
        codes_validity: Mask::new_true(10_000),
        values,
        compacted: None,
        offset: 0,
        len: 10_000,
    };
    resolve_str_segment(&column, 10_000, &mut scratch, &mut out).expect("sparse decode");
    assert_eq!(out.len(), 10_000);
    for (i, (_, hash)) in out.iter().enumerate() {
        assert_eq!(
            *hash,
            hash_opt_bytes(&hasher, Some(keys[i % keys.len()].as_bytes()))
        );
    }
    assert_eq!(pool.reserved(), 0);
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
    let key = FlatDictKey {
        tenant_id: DataTenantId::new(Uuid::now_v7()).expect("valid tenant id"),
        object: ObjectIdentity::from_path("test/flat_dict_read.vortex", None),
        col_id: 0,
        dict_slice_id: 1,
    };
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

/// Verifies that `resolve_str_segment` recognizes an already-decoded
/// `RetainedFlatDict` BEFORE sparse decompression (`would_full_decompress == false`),
/// never invokes `take(...).execute::<VarBinViewArray>()`, copies zero bytes
/// into `scratch.arena`, and reuses cached `FlatDict::entry_hashes()`.
#[test]
fn retained_flat_dict_skips_sparse_take_and_reuses_entry_hashes() {
    let (flat, entry, values) = build_cached_flat_dict_fixture(4_096);
    let expected_hashes = entry.entry_hashes();

    // Sparse segment: 32 rows out of 4,096 dict entries (`len * 4 < values.len()`).
    let codes_vec: Vec<u32> = (0..32u32).map(|r| (r * 97) % 4_096).collect();
    let col = VortexColumn::Dict {
        codes: DictCodes::Primitive(PrimitiveArray::from_iter(codes_vec.clone())),
        codes_validity: Mask::new_true(codes_vec.len()),
        values: values.clone(),
        compacted: None,
        offset: 0,
        len: codes_vec.len(),
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();
    let mut out = Vec::new();

    let takes_before = sparse_str_dict_take_calls();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        resolve_str_segment(&col, codes_vec.len(), &mut scratch, &mut out)
            .expect("resolve retained flat dict segment");
    }
    let takes_after = sparse_str_dict_take_calls();

    assert_eq!(
        takes_after, takes_before,
        "retained FlatDict must NOT invoke sparse take(...).execute::<VarBinViewArray>()"
    );
    assert_eq!(
        arena.allocated_bytes(),
        0,
        "retained FlatDict must borrow strings zero-copy without copying into scratch.arena"
    );
    assert!(
        shared_dicts.contains(&values).expect("registry lock"),
        "retained FlatDict owner must be registered in shared_dicts"
    );
    assert_eq!(out.len(), codes_vec.len());

    let store = StrStore::single(&local_dicts, arena.as_slice());
    for (r, &(gs, h)) in out.iter().enumerate() {
        let code = codes_vec[r];
        let expected_bytes = flat.get_bytes(code).expect("valid code");
        assert!(
            gs.is_dict_ref(),
            "long FlatDict string (> 12B) must remain a zero-copy dict ref"
        );
        store.resolve_resident_bytes(gs, |opt| {
            assert_eq!(opt, Some(expected_bytes));
        });
        assert_eq!(h, expected_hashes[code as usize]);
        assert_eq!(h, hash_opt_bytes(&hasher, Some(expected_bytes)));
    }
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

/// Runs one bounded-memory sparse dictionary resolution case and verifies
/// admission, peak memory tracking, and arena retention invariants.
fn assert_sparse_peak_case(
    session: &VortexSession,
    limit: usize,
    col: &VortexColumn,
    selected_long: bool,
    long: &str,
) {
    use crate::fused::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::memory::{MemorySessionExt as _, RecyclingBufferAllocator};

    let measured = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        limit,
    ))));
    let pool: Arc<dyn MemoryPool> = measured.clone();
    let shared = SharedBorrowedDictRegistry::new(&pool, false);
    let mut cache = DictValuesCache::new(&pool);
    let allocator = RecyclingBufferAllocator::new(0);
    let mut ctx = session
        .fork()
        .with_allocator(allocator.as_allocator_ref())
        .create_execution_ctx();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut arena = StrArena::default();
    let mut local = Vec::new();
    let mut scratch = WorkerScratch {
        dict_cache: &mut cache,
        shared_dicts: &shared,
        shared_eval: None,
        local_dicts: &mut local,
        arena: &mut arena,
        hasher: &hasher,
        ctx: &mut ctx,
    };
    let mut out = Vec::new();
    let result = resolve_str_segment(col, 3, &mut scratch, &mut out);
    if !selected_long {
        result.expect("the unselected outlier must not consume the grant");
        assert!(arena.as_slice().is_empty());
        assert!(allocator.stats().requested_bytes < 4096);
        assert_eq!(out[0].1, hash_opt_bytes(&hasher, Some(b"short")));
        assert!(out[1].0.is_null());
    } else if limit < 2 * long.len() {
        assert!(matches!(
            result,
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ));
        assert!(out.is_empty());
        assert_eq!(arena.allocated_bytes(), 0);
        assert!(
            allocator.stats().requested_bytes < 4096,
            "decoded before admission: {:?}",
            allocator.stats()
        );
    } else {
        result.expect("sufficient grant");
        assert_eq!(arena.as_slice(), long.as_bytes());
        assert!(out[1].0.is_null());
        assert_eq!(out[0].1, out[2].1);
        assert!(measured.peak_reserved() >= 2 * long.len());
        assert_eq!(pool.reserved(), arena.allocated_bytes());
    }
    drop(arena);
    assert_eq!(pool.reserved(), 0);
}

/// A selected outlier must be refused before the decoder asks for its payload.
/// A larger grant must retain the arena charge after transient buffers drop.
///
/// # Panics
///
/// Panics if the query allocates the selected value before admission, loses a
/// null, copies duplicate codes, or releases the worker charge prematurely.
#[test]
fn byte_governed_morsel_limit_and_dict_eval_contract_sparse_peak() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex_onpair::{Config, onpair_compress};

    let session = VortexSession::default();
    let long = "a".repeat(64 * 1024);
    let entries = (0..2048).map(|i| match i {
        17 => Some(long.as_str()),
        18 => None,
        _ => Some("short"),
    });
    let values = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let compressed = onpair_compress(
        &values,
        Config::default(),
        &mut session.create_execution_ctx(),
    )
    .expect("compress")
    .into_array();
    let sliced = compressed.slice(1..33).expect("sliced dictionary");
    let short_dict = onpair_compress(
        &values.slice(0..32).expect("small dictionary"),
        Config::default(),
        &mut session.create_execution_ctx(),
    )
    .expect("compress small dictionary")
    .into_array();
    let selected = |values, code, null| VortexColumn::Dict {
        codes: DictCodes::Primitive(PrimitiveArray::from_iter([code, null, code])),
        codes_validity: Mask::new_true(3),
        values,
        compacted: None,
        offset: 0,
        len: 3,
    };
    for (limit, col, selected_long) in [
        (4096, selected(values.clone(), 19u32, 18u32), false),
        (4096, selected(values, 17, 18), true),
        (4096, selected(sliced, 18, 17), false),
        (4096, selected(short_dict, 19, 18), false),
        (4096, selected(compressed.clone(), 19, 18), false),
        (4096, selected(compressed.clone(), 17, 18), true),
        (96 * 1024, selected(compressed.clone(), 17, 18), true),
        (1024 * 1024, selected(compressed, 17, 18), true),
    ] {
        assert_sparse_peak_case(&session, limit, &col, selected_long, &long);
    }
}

/// Physical rows outside the logical dictionary slice are never addressable.
///
/// # Panics
/// Panics if an invalid code reads the adjacent slice or overflows on rebase.
#[test]
fn sparse_rejects_codes_outside_the_dictionary_slice() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let values = VarBinViewArray::from_iter_str(["value"; 64])
        .into_array()
        .slice(1..33)
        .expect("sliced dictionary");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let shared = SharedBorrowedDictRegistry::new(&pool, false);
    let mut cache = DictValuesCache::new(&pool);
    let mut ctx = VortexSession::default().create_execution_ctx();
    let mut scratch = WorkerScratch {
        dict_cache: &mut cache,
        shared_dicts: &shared,
        shared_eval: None,
        local_dicts: &mut Vec::new(),
        arena: &mut StrArena::default(),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        ctx: &mut ctx,
    };
    for code in [32u32, u32::MAX] {
        let col = VortexColumn::Dict {
            codes: DictCodes::Primitive(PrimitiveArray::from_iter([code])),
            codes_validity: Mask::new_true(1),
            values: values.clone(),
            compacted: None,
            offset: 0,
            len: 1,
        };
        let mut out = Vec::new();
        assert!(matches!(
            resolve_str_segment(&col, 1, &mut scratch, &mut out),
            Err(datafusion::error::DataFusionError::Execution(_))
        ));
        assert!(out.is_empty());
        assert_eq!(pool.reserved(), 0);
    }
}
