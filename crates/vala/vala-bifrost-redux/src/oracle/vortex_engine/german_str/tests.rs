//! Unit tests for [`super::GermanStr`], [`crate::storage::dictionary::onpair::CompressedOnPairDict`], and
//! cached `OnPair` dictionary registration.

use vortex::array::arrays::PrimitiveArray;
use vortex::array::{
    ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _, VortexSessionExecute as _,
};
use vortex::buffer::ByteBuffer;
use vortex::session::VortexSession;
use vortex_onpair::OnPair;

use super::*;
use crate::storage::dictionary::onpair::varbinview_bytes_at;

/// Compresses `vals` into an `OnPair` array and unpacks it as a
/// [`CompressedOnPairDict`] fixture for unit tests.
///
/// # Panics
///
/// Panics if `OnPair` compression or [`CompressedOnPairDict::try_new`] fails.
pub(in super::super) fn make_onpair_dict(vals: &[Option<&str>]) -> CompressedOnPairDict {
    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let vbv = VarBinViewArray::from_iter_nullable_str(vals.iter().copied()).into_array();
    let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
        .expect("onpair compress");
    CompressedOnPairDict::try_new(&onpair, &mut ctx)
        .expect("try_new succeeds")
        .expect("array is OnPair")
}

/// Verifies [`StrArena::push_onpair_row`] matches
/// [`CompressedOnPairDict::decode_row_into`] across empty, inline (`<= 12 B`),
/// and out-of-line (`> 12 B`) strings without reallocating a pre-reserved arena.
///
/// # Panics
///
/// Panics if any decoded byte slice or arena capacity invariant fails.
#[test]
fn decode_row_into_arena_matches_decode_row_into_without_realloc() {
    let mut owned: Vec<String> = vec![
        String::new(),
        "a".to_owned(),
        "short-12byte".to_owned(),
        "thirteen-byte".to_owned(),
        "https://www.example.org/articles/2026/04/deep-path?query=1&lang=en".to_owned(),
    ];
    for i in 0..64 {
        owned.push(format!(
            "https://www.domain-{:02}.example.org/items/{i:04}/detail?src=home",
            i % 7
        ));
    }
    let refs: Vec<Option<&str>> = owned.iter().map(|s| Some(s.as_str())).collect();
    let dict = make_onpair_dict(&refs);

    let mut reserve_bytes = 0usize;
    let mut has_inline = false;
    for (row, expected) in owned.iter().enumerate() {
        let len = dict.decoded_row_len(row);
        assert_eq!(len, expected.len(), "decoded_row_len mismatch at row {row}");
        if len > INLINE_STR_MAX {
            reserve_bytes = reserve_bytes.saturating_add(len);
        } else if len > 0 {
            has_inline = true;
        }
    }
    if has_inline {
        reserve_bytes = reserve_bytes.saturating_add(INLINE_STR_MAX);
    }

    let mut arena = StrArena::new();
    arena.reserve(reserve_bytes);
    let initial_cap = arena.allocated_bytes();
    let mut handles = Vec::with_capacity(dict.len());

    for (row, expected) in owned.iter().enumerate() {
        let before_len = arena.len();
        let gs = arena.push_onpair_row(&dict, row);
        if expected.is_empty() {
            assert!(gs.is_empty_non_null());
            assert_eq!(arena.len(), before_len);
        } else if expected.len() <= INLINE_STR_MAX {
            assert!(gs.is_inline_or_null());
            assert_eq!(arena.len(), before_len);
        } else {
            assert!(!gs.is_inline_or_null());
            assert_eq!(arena.len(), before_len + expected.len());
        }
        handles.push(gs);
    }
    assert_eq!(
        arena.allocated_bytes(),
        initial_cap,
        "pre-reserved arena must not reallocate during push_onpair_row"
    );

    let store = StrStore::single(&[], arena.as_slice());
    let mut scratch = Vec::new();
    for (row, &gs) in handles.iter().enumerate() {
        scratch.clear();
        dict.decode_row_into(row, &mut scratch);
        store.resolve_resident_bytes(gs, |resolved| {
            assert_eq!(
                resolved,
                Some(scratch.as_slice()),
                "arena-decoded string must match decode_row_into at row {row}"
            );
        });
    }
}

/// Rebuilds an `OnPair` array with synthetic [`crate::storage::StorageOrigin`]
/// tags so [`DecodedOnPairCache`] recognizes its physical buffer identities.
///
/// # Panics
///
/// Panics if `source` is not an `OnPair` array or rebuilding fails.
fn tag_onpair_array(
    source: &VortexArrayRef,
    path_hash: [u8; 32],
    base_offset: u64,
    ctx: &mut ExecutionCtx,
) -> VortexArrayRef {
    use vortex::array::buffer::BufferHandle;
    use vortex::array::validity::Validity;
    use vortex_onpair::OnPairArraySlotsExt as _;

    let view = source.as_opt::<OnPair>().expect("onpair");
    let mut cursor = base_offset;
    let mut next_tagged = |bytes: &[u8]| -> ByteBuffer {
        let owned = ByteBuffer::copy_from(bytes);
        let alignment = owned.alignment();
        let off = cursor;
        cursor = cursor.saturating_add(bytes.len() as u64 + 64);
        let origin = crate::storage::StorageOrigin {
            path_hash,
            file_offset: off,
            base_ptr: owned.as_ptr().addr(),
            base_len: owned.len(),
        };
        ByteBuffer::from_external_owner(
            crate::storage::SegmentExternalOwner::from_byte_buffer(owned, origin),
            alignment,
        )
    };
    let dict_bytes = BufferHandle::new_host(next_tagged(view.dict_bytes().as_slice()));
    let mut tag_prim = |child: &VortexArrayRef| -> VortexArrayRef {
        let prim = child
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("prim child");
        let tagged = next_tagged(prim.buffer_handle().as_host().as_slice());
        PrimitiveArray::from_byte_buffer(tagged, prim.ptype(), Validity::NonNullable).into_array()
    };
    OnPair::try_new(
        view.dtype().clone(),
        dict_bytes,
        tag_prim(view.dict_offsets()),
        tag_prim(view.codes()),
        tag_prim(view.codes_offsets()),
        tag_prim(view.uncompressed_lengths()),
        Validity::NonNullable,
    )
    .expect("rebuild tagged onpair")
    .into_array()
}

/// Exercises the hot-query cached-decoded registry path and verifies zero
/// `redecode_dirty_workers`, zero query-pool double charging, and exact string
/// equality across heterogeneous `OnPair` dictionaries.
///
/// # Panics
///
/// Panics if cache hits, memory charges, or string equality fail.
fn assert_hot_cached_heterogeneous_onpair(
    onpair_a: &VortexArrayRef,
    onpair_b: &VortexArrayRef,
    cold_decoded: (&Arc<CachedDecodedVarBinView>, &Arc<CachedDecodedVarBinView>),
    shared_idx: usize,
    pool: &Arc<dyn MemoryPool>,
    cache: &Arc<DecodedOnPairCache>,
    ctx: &mut ExecutionCtx,
) {
    let (dec_a_cold, dec_b_cold) = cold_decoded;
    let reg_hot =
        SharedBorrowedDictRegistry::with_onpair_cache(pool, true, Some(Arc::clone(cache)));
    assert!(
        reg_hot
            .get_or_try_build_compressed(onpair_a, ctx)
            .expect("hot comp a")
            .is_none(),
        "cached decoded entry must fast-skip compressed registration"
    );
    assert!(
        !reg_hot.allow_compressed(),
        "registry must immediately disable compressed mode"
    );
    let (slot_a, dec_a_hot) = reg_hot
        .get_or_decode_varbinview(onpair_a, ctx)
        .expect("hot decode a");
    let (slot_b, dec_b_hot) = reg_hot
        .get_or_decode_varbinview(onpair_b, ctx)
        .expect("hot decode b");
    assert!(
        Arc::ptr_eq(dec_a_cold, &dec_a_hot),
        "onpair_a must hit Decoded cache"
    );
    assert!(
        Arc::ptr_eq(dec_b_cold, &dec_b_hot),
        "onpair_b must hit Decoded cache"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "hot query borrowing cache-charged decoded dicts must not double-charge query MemoryPool"
    );

    let frozen = reg_hot.freeze().expect("freeze hot registry");
    assert!(
        !frozen.has_mixed_compressed(),
        "hot query must require zero redecode_dirty_workers"
    );
    assert!(
        !frozen.has_any_compressed(),
        "hot query must register zero compressed slots"
    );
    let store = StrStore::single(frozen.as_slice(), &[]);
    let gs_a = GermanStr::from_dict_entry(
        varbinview_bytes_at(&dec_a_hot, shared_idx),
        slot_a,
        u32::try_from(shared_idx).expect("fits u32"),
    );
    let gs_b = GermanStr::from_dict_entry(
        varbinview_bytes_at(&dec_b_hot, shared_idx),
        slot_b,
        u32::try_from(shared_idx).expect("fits u32"),
    );
    let mut cmp_scratch = StrComparisonScratch::default();
    assert!(
        store
            .try_eq_with_scratch(gs_a, gs_b, &mut cmp_scratch.left, &mut cmp_scratch.right)
            .expect("eq"),
        "equal strings across heterogeneous OnPair dicts must compare equal"
    );
}

/// Verifies that heterogeneous local `OnPair` dictionaries sharing equal
/// strings merge accurately, skip speculative compressed registration
/// (zero `redecode_dirty_workers`) on hot queries once canonical decoded
/// [`CachedDecodedVarBinView`] entries are cached in [`crate::storage::DecodedOnPairCache`],
/// and do not double-charge the query [`MemoryPool`] when cache-charged.
///
/// # Panics
///
/// Panics if `OnPair` compression, dictionary registration, pool charge
/// checks, or string equality checks fail.
#[test]
fn shared_borrowed_dict_registry_cached_decoded_skips_redecode_on_heterogeneous_onpair() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    let shared_url = "https://common.wyrd.example.com/shared/analytics/path?id=42";
    let mut rows_a: Vec<String> = (0..64)
        .map(|i| format!("https://alpha-corpus-{i:02}.example.org/segment/alpha/{i}"))
        .collect();
    rows_a.push(shared_url.to_owned());

    let mut rows_b: Vec<String> = (0..64)
        .map(|i| format!("https://omega-corpus-{i:02}.different.net/bucket/omega/{i}"))
        .collect();
    rows_b.push(shared_url.to_owned());

    let vbv_a = VarBinViewArray::from_iter_str(rows_a.iter().map(String::as_str)).into_array();
    let vbv_b = VarBinViewArray::from_iter_str(rows_b.iter().map(String::as_str)).into_array();
    let raw_a = vortex_onpair::onpair_compress(&vbv_a, vortex_onpair::Config::default(), &mut ctx)
        .expect("compress onpair_a");
    let raw_b = vortex_onpair::onpair_compress(&vbv_b, vortex_onpair::Config::default(), &mut ctx)
        .expect("compress onpair_b");

    let tenant = *blake3::hash(b"tenants/t1/hits/00001.vortex").as_bytes();
    let onpair_a = tag_onpair_array(&raw_a, tenant, 4096, &mut ctx);
    let onpair_b = tag_onpair_array(&raw_b, tenant, 1_048_576, &mut ctx);

    let oracle = crate::resources::OracleResources::for_test();
    let cache = Arc::new(DecodedOnPairCache::new(
        16 * 1024 * 1024,
        Some(oracle.metadata()),
    ));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));

    // Cold query: onpair_a registers compressed, onpair_b forces Mixed and
    // populates Decoded entries in DecodedOnPairCache.
    let reg_cold =
        SharedBorrowedDictRegistry::with_onpair_cache(&pool, true, Some(Arc::clone(&cache)));
    assert!(
        reg_cold
            .get_or_try_build_compressed(&onpair_a, &mut ctx)
            .expect("cold comp a")
            .is_some()
    );
    assert!(
        reg_cold
            .get_or_try_build_compressed(&onpair_b, &mut ctx)
            .expect("cold comp b")
            .is_none(),
        "heterogeneous onpair_b must reject compressed mode"
    );
    let (_, dec_b_cold) = reg_cold
        .get_or_decode_varbinview(&onpair_b, &mut ctx)
        .expect("cold decode b");
    let (_, dec_a_cold) = reg_cold
        .get_or_decode_varbinview(&onpair_a, &mut ctx)
        .expect("cold decode a");
    assert!(dec_a_cold.is_cache_charged());
    assert!(dec_b_cold.is_cache_charged());
    assert_eq!(
        pool.reserved(),
        0,
        "cache-charged decoded dicts must not double-charge query MemoryPool"
    );
    let frozen_cold = reg_cold.freeze().expect("freeze cold registry");
    assert!(
        frozen_cold.has_mixed_compressed(),
        "cold query had dirty compressed slot"
    );
    assert!(cache.peek_decoded(&onpair_a));
    assert!(cache.peek_decoded(&onpair_b));

    assert_hot_cached_heterogeneous_onpair(
        &onpair_a,
        &onpair_b,
        (&dec_a_cold, &dec_b_cold),
        rows_a.len() - 1,
        &pool,
        &cache,
        &mut ctx,
    );

    // Uncached origin-free dictionary MUST charge the query MemoryPool.
    let reg_uncached =
        SharedBorrowedDictRegistry::with_onpair_cache(&pool, false, Some(Arc::clone(&cache)));
    let (_, dec_uncached) = reg_uncached
        .get_or_decode_varbinview(&raw_a, &mut ctx)
        .expect("uncached decode");
    assert!(!dec_uncached.is_cache_charged());
    assert_eq!(
        pool.reserved(),
        dec_uncached.retained_bytes(),
        "uncached decoded dict must charge query MemoryPool"
    );
}
