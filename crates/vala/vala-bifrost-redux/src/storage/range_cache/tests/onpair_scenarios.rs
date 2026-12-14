//! [`DecodedOnPairCache`], [`StorageOrigin`], and [`VarBinViewArray`] cache test scenarios.

use std::sync::Arc;

use vortex::array::arrays::VarBinViewArray;
use vortex::array::buffer::BufferHandle;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::buffer::ByteBuffer;
use vortex::encodings::fastlanes::BitPacked;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use super::super::decoded_onpair::{
    DECODED_ONPAIR_SHARDS, DecodedDictRepr, DecodedOnPairKey, ENTRY_STRUCTURAL_BYTES,
};
use super::super::decoded_view::measure_varbinview_retained_bytes;
use super::super::dict_key::{
    extract_decoded_dict_key, extract_onpair_key, extract_stable_segment_dict_key,
};
use super::super::{
    DecodedOnPairCache, RangeCache, SegmentExternalOwner, SegmentIdentity, StorageOrigin,
    buffer_storage_origin,
};
use crate::oracle::vortex_engine::german_str::CompressedOnPairDict;
use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity};
use wyrd_spec::DataTenantId;

/// Helper building a host-resident `OnPair`-compressed Vortex array for
/// [`DecodedOnPairCache`] tests.
pub(super) fn make_test_onpair(
    seed: usize,
    rows: usize,
    nullable: bool,
    ctx: &mut ExecutionCtx,
) -> VortexArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let vals: Vec<Option<String>> = (0..rows)
        .map(|i| {
            if nullable && i % 11 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.domain-{seed:02}-{:02}.example.org/articles/{seed}/{i:05}?ref=home",
                    i % 19
                ))
            }
        })
        .collect();
    let vbv = if nullable {
        VarBinViewArray::from_iter_nullable_str(vals.iter().map(|s| s.as_deref())).into_array()
    } else {
        VarBinViewArray::from_iter_str(vals.iter().map(|s| s.as_deref().unwrap_or(""))).into_array()
    };
    vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), ctx)
        .expect("onpair compress")
}

/// Verifies nullable `OnPair` row parity and slice non-aliasing on `probe`.
fn assert_onpair_nullable_parity_and_slice_isolation(
    probe: &DecodedOnPairCache,
    arr0: &VortexArrayRef,
    arr1: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) {
    use vortex::array::optimizer::ArrayOptimizer as _;

    let d1 = probe
        .get_or_try_build(arr1, ctx)
        .expect("build 1")
        .expect("is onpair");
    let d1_hit = probe
        .get_or_try_build(arr1, ctx)
        .expect("hit 1")
        .expect("is onpair");
    assert!(Arc::ptr_eq(&d1, &d1_hit));
    assert!(!d1.all_valid());
    let mut scratch = Vec::new();
    for row in 0..512 {
        if row % 11 == 0 {
            assert!(!d1.is_valid(row), "row {row} must be null");
        } else {
            assert!(d1.is_valid(row), "row {row} must be valid");
            scratch.clear();
            d1.decode_row_into(row, &mut scratch);
            let expected = format!(
                "https://www.domain-01-{:02}.example.org/articles/1/{row:05}?ref=home",
                row % 19
            );
            assert_eq!(scratch.as_slice(), expected.as_bytes());
        }
    }

    let slice_a = arr0
        .slice(0..64)
        .expect("slice a")
        .optimize_ctx(ctx)
        .expect("opt slice a");
    let slice_b = arr0
        .slice(64..128)
        .expect("slice b")
        .optimize_ctx(ctx)
        .expect("opt slice b");
    let da = probe
        .get_or_try_build(&slice_a, ctx)
        .expect("slice a")
        .expect("onpair");
    let db = probe
        .get_or_try_build(&slice_b, ctx)
        .expect("slice b")
        .expect("onpair");
    assert!(!Arc::ptr_eq(&da, &db), "distinct slices must not alias");
    let mut buf_a = Vec::new();
    let mut buf_b = Vec::new();
    da.decode_row_into(0, &mut buf_a);
    db.decode_row_into(0, &mut buf_b);
    assert_ne!(buf_a, buf_b, "row 0 of slice 0..64 vs 64..128 must differ");
}

/// Finds three distinct `OnPair` arrays landing in the same shard and verifies
/// per-shard LRU eviction and ledger cleanup under a tight shard budget.
fn assert_onpair_tight_shard_lru_eviction(
    oracle: &crate::resources::OracleResources,
    probe: &DecodedOnPairCache,
    ctx: &mut ExecutionCtx,
) {
    let mut same_shard_arrs: Vec<(VortexArrayRef, usize)> = Vec::new();
    let mut target_shard: Option<usize> = None;
    for seed in 10..2_000usize {
        let candidate = make_test_onpair(seed, 512, false, ctx);
        let key = extract_onpair_key(&candidate).expect("key");
        let shard = DecodedOnPairCache::shard_index(key);
        if *target_shard.get_or_insert(shard) == shard {
            let d = probe
                .get_or_try_build(&candidate, ctx)
                .expect("probe")
                .expect("onpair");
            let entry_bytes = d.allocated_bytes() + ENTRY_STRUCTURAL_BYTES;
            same_shard_arrs.push((candidate, entry_bytes));
            if same_shard_arrs.len() == 3 {
                break;
            }
        }
    }
    assert_eq!(same_shard_arrs.len(), 3, "must find 3 same-shard arrays");
    probe.clear();

    let idle_mem = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    let (ref s_arr0, sb0) = same_shard_arrs[0];
    let (ref s_arr1, sb1) = same_shard_arrs[1];
    let (ref s_arr2, sb2) = same_shard_arrs[2];
    let tight_shard_limit = sb0 + sb1 + sb2.saturating_sub(1);
    let tight = DecodedOnPairCache::new(
        tight_shard_limit * DECODED_ONPAIR_SHARDS,
        Some(oracle.metadata()),
    );
    let t0 = tight
        .get_or_try_build(s_arr0, ctx)
        .expect("t0")
        .expect("onpair");
    let t1 = tight
        .get_or_try_build(s_arr1, ctx)
        .expect("t1")
        .expect("onpair");
    let t0_again = tight
        .get_or_try_build(s_arr0, ctx)
        .expect("t0 again")
        .expect("onpair");
    assert!(Arc::ptr_eq(&t0, &t0_again));
    let t2 = tight
        .get_or_try_build(s_arr2, ctx)
        .expect("t2")
        .expect("onpair");
    assert!(tight.total_bytes() <= tight_shard_limit);
    let t0_after = tight
        .get_or_try_build(s_arr0, ctx)
        .expect("t0 after")
        .expect("onpair");
    assert!(Arc::ptr_eq(&t0, &t0_after));
    let t1_rebuilt = tight
        .get_or_try_build(s_arr1, ctx)
        .expect("t1 rebuilt")
        .expect("onpair");
    assert!(!Arc::ptr_eq(&t1, &t1_rebuilt));
    tight.clear();
    assert_eq!(tight.total_bytes(), 0);
    drop((t0, t0_again, t0_after, t1, t1_rebuilt, t2));
    assert_eq!(
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes,
        idle_mem,
        "OracleMetadataResources reservation must return to idle on clear + drop"
    );
}

/// Verifies eight concurrent threads receive identical `Arc::ptr_eq` instances
/// for every `OnPair` array in `inputs`.
fn assert_onpair_concurrent_shared_hits(
    oracle: &crate::resources::OracleResources,
    inputs: Vec<VortexArrayRef>,
) {
    use std::sync::Barrier;
    use vortex::array::VortexSessionExecute as _;

    let shared = Arc::new(DecodedOnPairCache::new(
        64 * 1024 * 1024,
        Some(oracle.metadata()),
    ));
    let inputs = Arc::new(inputs);
    let n_threads = 8usize;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for _ in 0..n_threads {
        let cache = Arc::clone(&shared);
        let arrs = Arc::clone(&inputs);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let sess = vortex::session::VortexSession::empty();
            let mut local_ctx = sess.create_execution_ctx();
            bar.wait();
            arrs.iter()
                .map(|a| {
                    cache
                        .get_or_try_build(a, &mut local_ctx)
                        .expect("concurrent get_or_try_build")
                        .expect("onpair")
                })
                .collect::<Vec<_>>()
        }));
    }
    let per_thread: Vec<Vec<Arc<CompressedOnPairDict>>> = handles
        .into_iter()
        .map(|h| h.join().expect("thread join"))
        .collect();
    for (slot, first_arc) in per_thread[0].iter().enumerate() {
        for (t, thread_arcs) in per_thread.iter().enumerate().skip(1) {
            assert!(
                Arc::ptr_eq(first_arc, &thread_arcs[slot]),
                "thread {t} must share the same cached Arc for array {slot}"
            );
        }
    }
    assert_eq!(shared.entry_count(), inputs.len());
}

/// Verifies [`DecodedOnPairCache`] returns `Arc::ptr_eq` hits with zero
/// re-unpack, distinguishes different slices and nullable masks, enforces
/// global LRU byte-budget eviction under a tight cap, releases memory-root
/// reservations on eviction/clear, and scales cleanly across concurrent
/// multi-threaded shard accesses.
pub(super) fn decoded_onpair_cache_hit_lru_eviction_concurrency_and_nullable_parity() {
    use vortex::array::VortexSessionExecute as _;

    let session = vortex::session::VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let oracle = crate::resources::OracleResources::for_test();

    let arr0 = make_test_onpair(0, 512, false, &mut ctx);
    let arr1 = make_test_onpair(1, 512, true, &mut ctx);
    let arr2 = make_test_onpair(2, 512, false, &mut ctx);

    let probe = DecodedOnPairCache::new(64 * 1024 * 1024, Some(oracle.metadata()));
    let d0 = probe
        .get_or_try_build(&arr0, &mut ctx)
        .expect("build 0")
        .expect("is onpair");
    assert!(probe.total_bytes() > d0.allocated_bytes());
    assert!(d0.is_cache_charged());
    let d0_hit = probe
        .get_or_try_build(&arr0, &mut ctx)
        .expect("hit 0")
        .expect("is onpair");
    assert!(Arc::ptr_eq(&d0, &d0_hit));

    assert_onpair_nullable_parity_and_slice_isolation(&probe, &arr0, &arr1, &mut ctx);

    let d2 = probe
        .get_or_try_build(&arr2, &mut ctx)
        .expect("build 2")
        .expect("is onpair");
    probe.clear();
    assert_eq!(probe.total_bytes(), 0);
    assert_eq!(probe.entry_count(), 0);
    drop((d0, d0_hit, d2));

    assert_onpair_tight_shard_lru_eviction(&oracle, &probe, &mut ctx);
    assert_onpair_concurrent_shared_hits(&oracle, vec![arr0, arr1, arr2]);
}

/// Builds a minimal non-nullable `OnPair` array sharing `dict_bytes`,
/// `dict_offsets`, and `codes` with uniform `codes_offsets` and `uncomp_lens`.
fn make_synthetic_onpair(
    dict_bytes: BufferHandle,
    dict_offsets: VortexArrayRef,
    codes: VortexArrayRef,
    rows: u32,
) -> VortexArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::buffer::Buffer;
    use vortex::dtype::{DType, Nullability};

    let codes_offsets = PrimitiveArray::new(
        Buffer::from((0..=rows).collect::<Vec<_>>()),
        Validity::NonNullable,
    )
    .into_array();
    let uncomp_lens = PrimitiveArray::new(
        Buffer::from(vec![1u32; usize::try_from(rows).expect("rows fits usize")]),
        Validity::NonNullable,
    )
    .into_array();
    OnPair::try_new(
        DType::Utf8(Nullability::NonNullable),
        dict_bytes,
        dict_offsets,
        codes,
        codes_offsets,
        uncomp_lens,
        Validity::NonNullable,
    )
    .expect("synthetic onpair")
    .into_array()
}

/// Proves that two patched `BitPacked` `OnPair` arrays sharing the exact
/// same backing buffers (packed codes, patch indices, patch values,
/// `dict_bytes`, `dict_offsets`, `codes_offsets`) with different
/// `Patches::offset()` values produce distinct [`DecodedOnPairCache`] keys
/// and decode to their exact distinct strings.
pub(super) fn decoded_onpair_cache_distinguishes_bitpacked_patch_offsets() {
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::patches::Patches;
    use vortex::buffer::Buffer;
    use vortex::dtype::PType;
    use vortex::encodings::fastlanes::BitPackedData;

    let session = vortex::session::VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    let base_rows: Vec<&str> = (0..16)
        .map(|i| {
            if i % 2 == 0 {
                "alpha_token"
            } else {
                "beta_token"
            }
        })
        .collect();
    let base_vbv = VarBinViewArray::from_iter_str(base_rows).into_array();
    let base_onpair =
        vortex_onpair::onpair_compress(&base_vbv, vortex_onpair::Config::default(), &mut ctx)
            .expect("base onpair");
    let base_view = base_onpair.as_opt::<OnPair>().expect("onpair");
    let dict_bytes = BufferHandle::new_host(base_view.dict_bytes().clone());
    let dict_offsets = base_view.dict_offsets().clone();

    let base_codes = PrimitiveArray::new(Buffer::from(vec![0u16; 4]), Validity::NonNullable);
    let packed_handle = BitPackedData::encode(&base_codes.into_array(), 4, &mut ctx)
        .expect("bitpack")
        .packed()
        .clone();
    let patch_indices =
        PrimitiveArray::new(Buffer::from(vec![2u32]), Validity::NonNullable).into_array();
    let patch_values =
        PrimitiveArray::new(Buffer::from(vec![65u16]), Validity::NonNullable).into_array();
    let patches_a = Patches::new(
        4,
        0,
        patch_indices.clone(),
        patch_values.clone(),
        None,
        &mut ctx,
    )
    .expect("patches_a");
    let patches_b =
        Patches::new(4, 1, patch_indices, patch_values, None, &mut ctx).expect("patches_b");

    let bp_a = BitPacked::try_new(
        packed_handle.clone(),
        PType::U16,
        Validity::NonNullable,
        Some(patches_a),
        4,
        4,
        0,
    )
    .expect("bp_a")
    .into_array();
    let bp_b = BitPacked::try_new(
        packed_handle,
        PType::U16,
        Validity::NonNullable,
        Some(patches_b),
        4,
        4,
        0,
    )
    .expect("bp_b")
    .into_array();

    let onpair_a = make_synthetic_onpair(dict_bytes.clone(), dict_offsets.clone(), bp_a, 4);
    let onpair_b = make_synthetic_onpair(dict_bytes, dict_offsets, bp_b, 4);

    let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
    let da = cache
        .get_or_try_build(&onpair_a, &mut ctx)
        .expect("build a")
        .expect("is onpair");
    let db = cache
        .get_or_try_build(&onpair_b, &mut ctx)
        .expect("build b")
        .expect("is onpair");

    assert!(!Arc::ptr_eq(&da, &db));
    assert_eq!(cache.entry_count(), 2);
    assert_eq!(da.row_codes(2), &[65u16]);
    assert_eq!(da.row_codes(1), &[0u16]);
    assert_eq!(db.row_codes(1), &[65u16]);
    assert_eq!(db.row_codes(2), &[0u16]);
}

/// Proves that two `OnPair` arrays backed by **distinct buffer allocations**
/// containing identical bytes hit the same cached `Arc<CompressedOnPairDict>`
/// (Cold→Hot1 hit when `P1 != P2`), and that differing unused slot 3
/// (`uncompressed_lengths`) still hits the exact same cache entry.
pub(super) fn decoded_onpair_cache_content_hit_across_allocations_and_skips_uncompressed_lengths() {
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::buffer::BufferHandle;
    use vortex::buffer::Buffer;
    use vortex::dtype::{DType, Nullability};

    let session = vortex::session::VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let oracle = crate::resources::OracleResources::for_test();
    let idle = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;

    // Build two completely independent OnPair allocations with identical contents.
    let cold_arr = make_test_onpair(42, 256, false, &mut ctx);
    let hot1_arr = make_test_onpair(42, 256, false, &mut ctx);
    let cold_view = cold_arr.as_opt::<OnPair>().expect("cold onpair");
    let hot1_view = hot1_arr.as_opt::<OnPair>().expect("hot1 onpair");
    assert_ne!(
        cold_view.dict_bytes().as_ptr(),
        hot1_view.dict_bytes().as_ptr(),
        "Cold and Hot1 inputs must occupy distinct heap allocations"
    );

    let cache = DecodedOnPairCache::new(64 * 1024 * 1024, Some(oracle.metadata()));
    let d_cold = cache
        .get_or_try_build(&cold_arr, &mut ctx)
        .expect("cold build")
        .expect("onpair");
    let d_hot1 = cache
        .get_or_try_build(&hot1_arr, &mut ctx)
        .expect("hot1 lookup")
        .expect("onpair");
    assert!(
        Arc::ptr_eq(&d_cold, &d_hot1),
        "distinct buffer allocations with identical bytes must hit in DecodedOnPairCache"
    );
    assert_eq!(cache.entry_count(), 1);

    // Rebuild an OnPair array with identical dict_bytes, dict_offsets, codes,
    // and codes_offsets, but a completely different slot 3 (`uncompressed_lengths`).
    let alt_uncomp_lens =
        PrimitiveArray::new(Buffer::from(vec![999u32; 256]), Validity::NonNullable).into_array();
    let alt_slot3 = OnPair::try_new(
        DType::Utf8(Nullability::NonNullable),
        BufferHandle::new_host(ByteBuffer::copy_from(cold_view.dict_bytes().as_slice())),
        cold_view.dict_offsets().clone(),
        cold_view.codes().clone(),
        cold_view.codes_offsets().clone(),
        alt_uncomp_lens,
        Validity::NonNullable,
    )
    .expect("alt slot3 onpair")
    .into_array();
    let d_alt = cache
        .get_or_try_build(&alt_slot3, &mut ctx)
        .expect("alt slot3 lookup")
        .expect("onpair");
    assert!(
        Arc::ptr_eq(&d_cold, &d_alt),
        "differing unused slot 3 (uncompressed_lengths) must still hit the same cache entry"
    );
    assert_eq!(cache.entry_count(), 1);

    cache.clear();
    drop((d_cold, d_hot1, d_alt));
    assert_eq!(
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes,
        idle,
        "all OracleMetadataResources charges must return to idle on clear + drop"
    );
}

/// Proves that two `OnPair` arrays whose `BitPacked` `codes` child has
/// identical length (1024), bit width (1), offset (0), no patches, and
/// identical packed bytes — differing ONLY in `DType` (`U16` vs `U32`) —
/// produce distinct [`DecodedOnPairCache`] keys and decode to their own
/// distinct FastLanes-transposed code sequences.
pub(super) fn decoded_onpair_cache_distinguishes_bitpacked_u16_vs_u32_identical_bytes() {
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::dtype::PType;

    let session = vortex::session::VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    let base_vbv = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();
    let base_onpair =
        vortex_onpair::onpair_compress(&base_vbv, vortex_onpair::Config::default(), &mut ctx)
            .expect("base onpair");
    let base_view = base_onpair.as_opt::<OnPair>().expect("onpair");
    let dict_bytes = BufferHandle::new_host(base_view.dict_bytes().clone());
    let dict_offsets = base_view.dict_offsets().clone();

    let packed_bytes: Vec<u8> = (0..128u8)
        .map(|i| if i % 4 == 0 { 0x0F } else { 0x00 })
        .collect();
    let packed_handle = BufferHandle::new_host(ByteBuffer::copy_from(packed_bytes));

    let bp_u16 = BitPacked::try_new(
        packed_handle.clone(),
        PType::U16,
        Validity::NonNullable,
        None,
        1,
        1024,
        0,
    )
    .expect("bp_u16")
    .into_array();
    let bp_u32 = BitPacked::try_new(
        packed_handle,
        PType::U32,
        Validity::NonNullable,
        None,
        1,
        1024,
        0,
    )
    .expect("bp_u32")
    .into_array();

    let onpair_u16 = make_synthetic_onpair(dict_bytes.clone(), dict_offsets.clone(), bp_u16, 1024);
    let onpair_u32 = make_synthetic_onpair(dict_bytes, dict_offsets, bp_u32, 1024);

    assert_ne!(
        extract_onpair_key(&onpair_u16).expect("key_u16"),
        extract_onpair_key(&onpair_u32).expect("key_u32"),
        "U16 vs U32 BitPacked children with identical packed bytes must produce distinct keys"
    );

    let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
    let d_u16 = cache
        .get_or_try_build(&onpair_u16, &mut ctx)
        .expect("build u16")
        .expect("onpair");
    let d_u32 = cache
        .get_or_try_build(&onpair_u32, &mut ctx)
        .expect("build u32")
        .expect("onpair");
    assert!(!Arc::ptr_eq(&d_u16, &d_u32));
    assert_eq!(cache.entry_count(), 2);
    let codes_u16: Vec<u16> = (0..1024).map(|r| d_u16.row_codes(r)[0]).collect();
    let codes_u32: Vec<u16> = (0..1024).map(|r| d_u32.row_codes(r)[0]).collect();
    assert_ne!(codes_u16, codes_u32);
}

/// Exercises the coalesced sub-slice `insert_aligned_copy` path and verifies
/// shifted `(path_hash, file_offset)` provenance survives isolation copying.
fn assert_coalesced_subslice_preserves_origin(
    cache: &RangeCache,
    path: &Arc<str>,
    path_hash: [u8; 32],
) {
    use vortex::buffer::{Alignment, BufferMut};

    let mut coalesced_raw = BufferMut::<u8>::with_capacity_aligned(1024, Alignment::new(64));
    coalesced_raw.extend_from_slice(
        &(0usize..1024)
            .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
            .collect::<Vec<_>>(),
    );
    let coalesced_buf = coalesced_raw.freeze();
    let coalesced_ptr = coalesced_buf.as_ptr();
    let coalesced_tagged = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            coalesced_buf,
            StorageOrigin {
                path_hash,
                file_offset: 8192,
                base_ptr: coalesced_ptr.addr(),
                base_len: 1024,
            },
        ),
        Alignment::new(64),
    );
    let seg_slice = coalesced_tagged.slice_unaligned(128..384);
    let seg_slice_ptr = seg_slice.as_ptr();
    assert_eq!(
        buffer_storage_origin(&seg_slice),
        Some((path_hash, 8192 + 128))
    );
    cache.put_segment_buffer_arc(path, 2, seg_slice);
    let (copied_bytes, copied_align, copied_origin) = cache
        .get_segment_arc(path, 2)
        .expect("coalesced sub-slice must be cached");
    assert_ne!(copied_bytes.as_ptr(), seg_slice_ptr);
    assert_eq!(copied_align, 1);
    assert_eq!(copied_origin, Some((path_hash, 8192 + 128)));
    assert_eq!(
        copied_bytes.as_ref(),
        &coalesced_tagged.as_slice()[128..384]
    );
}

/// Proves [`buffer_storage_origin`] tracks exact `(path_hash, file_offset)`
/// across zero-copy `slice()` calls and survives [`RangeCache`] admission
/// through both the staged zero-copy path and the coalesced sub-slice
/// `insert_aligned_copy` path.
///
/// # Panics
///
/// Panics if provenance is lost, offset math drifts, or zero-copy staging
/// breaks when wrapped in [`SegmentExternalOwner`].
pub(super) fn range_cache_preserves_storage_origin_across_slices_staging_and_coalesced_copies() {
    use vortex::buffer::{Alignment, BufferMut};

    let cache = RangeCache::new(
        8 * 1024 * 1024,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path: Arc<str> = Arc::from("tenant/spans/origin.vortex");
    let path_hash = *blake3::hash(path.as_bytes()).as_bytes();

    // 1. Staged zero-copy path preserves pointer and (path_hash, file_offset).
    let mut raw = BufferMut::<u8>::with_capacity_aligned(256, Alignment::new(64));
    raw.extend_from_slice(&[0x5Au8; 256]);
    let staged = cache.prepare_segment_read(raw.freeze());
    let staged_ptr = staged.as_ptr();
    let staged_tagged = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            staged,
            StorageOrigin {
                path_hash,
                file_offset: 4096,
                base_ptr: staged_ptr.addr(),
                base_len: 256,
            },
        ),
        Alignment::new(64),
    );
    assert_eq!(staged_tagged.as_ptr(), staged_ptr);
    assert_eq!(
        buffer_storage_origin(&staged_tagged),
        Some((path_hash, 4096))
    );
    let sub_slice = staged_tagged.slice_unaligned(32..96);
    assert_eq!(
        buffer_storage_origin(&sub_slice),
        Some((path_hash, 4096 + 32))
    );
    drop(sub_slice);

    cache.put_segment_buffer_arc(&path, 1, staged_tagged);
    let (hit_bytes, hit_align, hit_origin) = cache
        .get_segment_arc(&path, 1)
        .expect("staged segment must be cached");
    assert_eq!(hit_bytes.as_ptr(), staged_ptr);
    assert_eq!(hit_align, 64);
    assert_eq!(hit_origin, Some((path_hash, 4096)));

    // 2. Coalesced sub-slice copy path.
    assert_coalesced_subslice_preserves_origin(&cache, &path, path_hash);

    // 3. Synthetic untagged buffer returns None.
    let untagged = ByteBuffer::copy_from([1u8, 2, 3, 4]);
    assert_eq!(buffer_storage_origin(&untagged), None);
}

/// Proves [`DecodedOnPairCache`] keys tagged buffers in O(1) via
/// [`StorageOrigin`]: two distinct buffer allocations carrying matching
/// `(path_hash, file_offset, len)` hit the same cached entry, distinct
/// `file_offset` or `path_hash` produce distinct keys even for identical
/// bytes, and untagged synthetic buffers continue to hit via the BLAKE3
/// content-hash fallback.
///
/// # Panics
///
/// Panics if `StorageOrigin` keying misses across distinct allocations,
/// aliases distinct origins, or breaks synthetic BLAKE3 fallback hits.
pub(super) fn decoded_onpair_cache_storage_origin_keying_and_content_fallback() {
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::dtype::{DType, Nullability};

    let session = vortex::session::VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    let base = make_test_onpair(77, 128, false, &mut ctx);
    let base_view = base.as_opt::<OnPair>().expect("onpair");
    let raw_dict = base_view.dict_bytes().as_slice().to_vec();
    let build_with_dict = |dict_buf: ByteBuffer| -> VortexArrayRef {
        OnPair::try_new(
            DType::Utf8(Nullability::NonNullable),
            BufferHandle::new_host(dict_buf),
            base_view.dict_offsets().clone(),
            base_view.codes().clone(),
            base_view.codes_offsets().clone(),
            base_view.uncompressed_lengths().clone(),
            Validity::NonNullable,
        )
        .expect("onpair")
        .into_array()
    };

    let path_a = *blake3::hash(b"tenant/a.vortex").as_bytes();
    let path_b = *blake3::hash(b"tenant/b.vortex").as_bytes();
    let dict_cold = tag_bytes_with_origin(&raw_dict, path_a, 16_384);
    let dict_hot1 = tag_bytes_with_origin(&raw_dict, path_a, 16_384);
    assert_ne!(dict_cold.as_ptr(), dict_hot1.as_ptr());

    let arr_cold = build_with_dict(dict_cold);
    let arr_hot1 = build_with_dict(dict_hot1);
    let arr_other_offset = build_with_dict(tag_bytes_with_origin(&raw_dict, path_a, 32_768));
    let arr_other_path = build_with_dict(tag_bytes_with_origin(&raw_dict, path_b, 16_384));
    let arr_synth_1 = build_with_dict(ByteBuffer::copy_from(raw_dict.as_slice()));
    let arr_synth_2 = build_with_dict(ByteBuffer::copy_from(raw_dict.as_slice()));

    let key_cold = extract_onpair_key(&arr_cold).expect("key cold");
    let key_other_offset = extract_onpair_key(&arr_other_offset).expect("key other offset");
    let key_other_path = extract_onpair_key(&arr_other_path).expect("key other path");
    let key_synth_1 = extract_onpair_key(&arr_synth_1).expect("key synth 1");
    assert_eq!(key_cold, extract_onpair_key(&arr_hot1).expect("key hot1"));
    assert_ne!(key_cold, key_other_offset);
    assert_ne!(key_cold, key_other_path);
    assert_ne!(key_other_offset, key_other_path);
    assert_eq!(
        key_synth_1,
        extract_onpair_key(&arr_synth_2).expect("key synth 2")
    );
    assert_ne!(key_cold, key_synth_1);

    let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
    let d_cold = cache
        .get_or_try_build(&arr_cold, &mut ctx)
        .expect("cold")
        .expect("onpair");
    let d_hot1 = cache
        .get_or_try_build(&arr_hot1, &mut ctx)
        .expect("hot1")
        .expect("onpair");
    assert!(Arc::ptr_eq(&d_cold, &d_hot1));
    assert!(!Arc::ptr_eq(
        &d_cold,
        &cache
            .get_or_try_build(&arr_other_offset, &mut ctx)
            .expect("off")
            .expect("onpair"),
    ));
    assert!(!Arc::ptr_eq(
        &d_cold,
        &cache
            .get_or_try_build(&arr_other_path, &mut ctx)
            .expect("path")
            .expect("onpair"),
    ));
    let d_s1 = cache
        .get_or_try_build(&arr_synth_1, &mut ctx)
        .expect("s1")
        .expect("onpair");
    let d_s2 = cache
        .get_or_try_build(&arr_synth_2, &mut ctx)
        .expect("s2")
        .expect("onpair");
    assert!(Arc::ptr_eq(&d_s1, &d_s2));
    assert_eq!(cache.entry_count(), 4);
}

/// Tags a raw byte slice with a [`SegmentExternalOwner`] carrying
/// [`StorageOrigin`] provenance `(path_hash, file_offset)`.
pub(super) fn tag_bytes_with_origin(
    bytes: &[u8],
    path_hash: [u8; 32],
    file_offset: u64,
) -> ByteBuffer {
    let owned = ByteBuffer::copy_from(bytes);
    let alignment = owned.alignment();
    let base_ptr = owned.as_ptr().addr();
    let base_len = owned.len();
    ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            owned,
            StorageOrigin {
                path_hash,
                file_offset,
                base_ptr,
                base_len,
            },
        ),
        alignment,
    )
}

/// Rebuilds every non-empty payload buffer of an [`OnPair`] array
/// (`dict_bytes`, `dict_offsets`, `codes`, `codes_offsets`,
/// `uncompressed_lengths`, and optional `validity` array) backed by
/// [`SegmentExternalOwner`] provenance under `(path_hash, base_offset)`.
///
/// # Panics
///
/// Panics if executing child arrays to canonical form or rebuilding the
/// `OnPair` array fails.
pub(crate) fn tag_onpair_with_origin(
    source: &VortexArrayRef,
    path_hash: [u8; 32],
    base_offset: u64,
    ctx: &mut ExecutionCtx,
) -> VortexArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray};
    use vortex::buffer::BitBuffer;

    let view = source.as_opt::<OnPair>().expect("onpair");
    let mut cursor = base_offset;
    let mut next_tagged = |bytes: &[u8]| -> ByteBuffer {
        let off = cursor;
        cursor = cursor.saturating_add(bytes.len() as u64 + 64);
        tag_bytes_with_origin(bytes, path_hash, off)
    };
    let dict_bytes = BufferHandle::new_host(next_tagged(view.dict_bytes().as_slice()));
    let mut tag_prim = |child: &VortexArrayRef| -> VortexArrayRef {
        let prim = child
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("execute primitive child");
        let tagged = next_tagged(prim.buffer_handle().as_host().as_slice());
        PrimitiveArray::from_byte_buffer(tagged, prim.ptype(), Validity::NonNullable).into_array()
    };

    let dict_offsets = tag_prim(view.dict_offsets());
    let codes = tag_prim(view.codes());
    let codes_offsets = tag_prim(view.codes_offsets());
    let uncompressed_lengths = tag_prim(view.uncompressed_lengths());
    let validity = match view.array().validity().expect("validity") {
        Validity::Array(arr) => {
            let bool_arr = arr.execute::<BoolArray>(ctx).expect("execute validity");
            let bit_buf = bool_arr.to_bit_buffer();
            let raw = bit_buf.inner().as_slice();
            let tagged = next_tagged(raw);
            let bits = BitBuffer::new(tagged, bool_arr.len());
            Validity::Array(BoolArray::new(bits, Validity::NonNullable).into_array())
        }
        other => other,
    };
    OnPair::try_new(
        view.dtype().clone(),
        dict_bytes,
        dict_offsets,
        codes,
        codes_offsets,
        uncompressed_lengths,
        validity,
    )
    .expect("rebuild tagged onpair")
    .into_array()
}

/// Verifies nullable validity-bitmap accounting and OOM refusal fallback for
/// decoded `VarBinView` entries on `cache`.
fn assert_varbinview_nullable_and_oom_refusal(
    oracle: &crate::resources::OracleResources,
    cache: &DecodedOnPairCache,
    arr0: &VortexArrayRef,
    tenant: [u8; 32],
    idle: usize,
    ctx: &mut ExecutionCtx,
) {
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let raw_null = make_test_onpair(1, 96, true, ctx);
    let arr_null = tag_onpair_with_origin(&raw_null, tenant, 65_536, ctx);
    let dec_null = cache
        .get_or_decode_varbinview(&arr_null, ctx)
        .expect("nullable decode");
    let null_data_sum: usize = dec_null.data_buffers().iter().map(BufferHandle::len).sum();
    assert!(
        dec_null.retained_bytes()
            >= 96 * 16 + null_data_sum + 96usize.div_ceil(8) + size_of::<VarBinViewArray>(),
        "nullable retained bytes ({}) must include validity bitmap",
        dec_null.retained_bytes()
    );
    drop(dec_null);
    cache.clear();
    assert_eq!(used(), idle);

    {
        let snap = oracle.snapshot().expect("snapshot");
        let remaining = snap
            .plan
            .managed_memory_bytes
            .saturating_sub(snap.oracle_memory_used_bytes);
        let _exhaust = oracle
            .metadata()
            .try_reserve_metadata(remaining)
            .expect("reserve remaining budget");
        let uncached = cache
            .get_or_decode_varbinview(arr0, ctx)
            .expect("OOM decode still succeeds uncached");
        assert!(!uncached.is_cache_charged());
        assert_eq!(cache.entry_count(), 0);
    }
    assert_eq!(used(), idle);
}

/// Verifies per-shard LRU eviction for decoded `VarBinView` entries while a
/// live borrower retains its payload reservation on `oracle`.
fn assert_varbinview_tight_shard_lru_eviction(
    oracle: &crate::resources::OracleResources,
    tenant: [u8; 32],
    idle: usize,
    ctx: &mut ExecutionCtx,
) {
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let mut same_shard: Vec<VortexArrayRef> = Vec::new();
    let mut target_shard: Option<usize> = None;
    for seed in 10..2000 {
        let raw = make_test_onpair(seed, 96, false, ctx);
        let candidate = tag_onpair_with_origin(
            &raw,
            tenant,
            u64::try_from(seed).expect("fits u64") * 1_000_000,
            ctx,
        );
        let key = extract_decoded_dict_key(&candidate).expect("decoded key");
        let shard = DecodedOnPairCache::shard_index(key);
        if *target_shard.get_or_insert(shard) == shard {
            same_shard.push(candidate);
            if same_shard.len() == 3 {
                break;
            }
        }
    }
    assert_eq!(same_shard.len(), 3);

    let single_entry_bytes = {
        let probe = DecodedOnPairCache::new(16 * 1024 * 1024, None);
        let d = probe
            .get_or_decode_varbinview(&same_shard[0], ctx)
            .expect("probe");
        d.retained_bytes() + ENTRY_STRUCTURAL_BYTES
    };
    let tight_shard_limit = single_entry_bytes * 2 + single_entry_bytes / 2;
    let tight_cache = DecodedOnPairCache::new(
        tight_shard_limit * DECODED_ONPAIR_SHARDS,
        Some(oracle.metadata()),
    );
    let a0 = tight_cache
        .get_or_decode_varbinview(&same_shard[0], ctx)
        .expect("insert 0");
    let a1 = tight_cache
        .get_or_decode_varbinview(&same_shard[1], ctx)
        .expect("insert 1");
    let a0_hit = tight_cache
        .get_or_decode_varbinview(&same_shard[0], ctx)
        .expect("touch 0");
    assert!(Arc::ptr_eq(&a0, &a0_hit));
    let a2 = tight_cache
        .get_or_decode_varbinview(&same_shard[2], ctx)
        .expect("insert 2");
    assert!(tight_cache.peek_decoded(&same_shard[0]));
    assert!(!tight_cache.peek_decoded(&same_shard[1]));
    assert!(tight_cache.peek_decoded(&same_shard[2]));
    assert_eq!(tight_cache.entry_count(), 2);
    assert!(tight_cache.stats().evictions >= 1);
    assert_eq!(
        used(),
        idle + a0.retained_bytes()
            + a1.retained_bytes()
            + a2.retained_bytes()
            + 2 * ENTRY_STRUCTURAL_BYTES
    );
    drop(a1);
    assert_eq!(
        used(),
        idle + a0.retained_bytes() + a2.retained_bytes() + 2 * ENTRY_STRUCTURAL_BYTES
    );
    drop((a0_hit, a0, a2));
    tight_cache.clear();
    assert_eq!(used(), idle);
}

/// Verifies [`DecodedOnPairCache::get_or_decode_varbinview`] hit/miss
/// behavior, [`DecodedOnPairCache::peek_decoded`], single-charge concurrent
/// borrowing, LRU eviction while a live borrower holds an `Arc`, OOM
/// refusal, and final-drop ledger release against a real
/// [`OracleMetadataResources`] ledger.
///
/// # Panics
///
/// Panics if `OnPair` compression, decoding, byte accounting, ledger
/// tracking, or LRU eviction fails.
pub(super) fn decoded_onpair_cache_varbinview_hit_miss_accounting_and_lru_eviction() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::session::VortexSession;

    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = DecodedOnPairCache::new(16 * 1024 * 1024, Some(oracle.metadata()));
    let tenant = *blake3::hash(b"tenants/t1/hits/00001.vortex").as_bytes();

    let raw0 = make_test_onpair(0, 96, false, &mut ctx);
    let arr0 = tag_onpair_with_origin(&raw0, tenant, 4096, &mut ctx);
    assert!(!cache.peek_decoded(&arr0), "cold array must not peek-hit");

    let dec0_a = cache
        .get_or_decode_varbinview(&arr0, &mut ctx)
        .expect("first decode");
    assert!(dec0_a.is_cache_charged());
    assert!(cache.peek_decoded(&arr0));
    let bytes0 = dec0_a.retained_bytes();
    let data_sum: usize = dec0_a.data_buffers().iter().map(BufferHandle::len).sum();
    assert!(bytes0 >= 96 * 16 + data_sum + size_of::<VarBinViewArray>());
    assert_eq!(cache.total_bytes(), bytes0 + ENTRY_STRUCTURAL_BYTES);
    assert_eq!(used(), idle + bytes0 + ENTRY_STRUCTURAL_BYTES);
    let st1 = cache.stats();
    assert_eq!((st1.decoded_misses, st1.decoded_hits), (1, 0));

    let dec0_b = cache
        .get_or_decode_varbinview(&arr0, &mut ctx)
        .expect("second decode");
    assert!(Arc::ptr_eq(&dec0_a, &dec0_b));
    assert_eq!(used(), idle + bytes0 + ENTRY_STRUCTURAL_BYTES);
    let st2 = cache.stats();
    assert_eq!((st2.decoded_hits, st2.decoded_misses), (1, 1));
    drop(dec0_b);

    cache.clear();
    assert_eq!(cache.entry_count(), 0);
    assert_eq!(used(), idle + bytes0);
    drop(dec0_a);
    assert_eq!(used(), idle);

    assert_varbinview_nullable_and_oom_refusal(&oracle, &cache, &arr0, tenant, idle, &mut ctx);
    assert_varbinview_tight_shard_lru_eviction(&oracle, tenant, idle, &mut ctx);
}

/// Verifies varying `DType` (`Binary`, `Nullable Utf8`) and varying
/// `uncompressed_lengths` produce distinct decoded cache keys.
fn assert_decoded_key_distinguishes_dtype_and_lengths(
    arr_a1: &VortexArrayRef,
    k_a_dec: DecodedOnPairKey,
    tenant_a: [u8; 32],
    ctx: &mut ExecutionCtx,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};

    let a1_view = arr_a1.as_opt::<OnPair>().expect("onpair");
    let arr_binary = OnPair::try_new(
        DType::Binary(Nullability::NonNullable),
        BufferHandle::new_host(a1_view.dict_bytes().clone()),
        a1_view.dict_offsets().clone(),
        a1_view.codes().clone(),
        a1_view.codes_offsets().clone(),
        a1_view.uncompressed_lengths().clone(),
        Validity::NonNullable,
    )
    .expect("binary onpair")
    .into_array();
    let arr_nullable_utf8 = OnPair::try_new(
        DType::Utf8(Nullability::Nullable),
        BufferHandle::new_host(a1_view.dict_bytes().clone()),
        a1_view.dict_offsets().clone(),
        a1_view.codes().clone(),
        a1_view.codes_offsets().clone(),
        a1_view.uncompressed_lengths().clone(),
        Validity::AllValid,
    )
    .expect("nullable utf8 onpair")
    .into_array();
    let k_bin = extract_decoded_dict_key(&arr_binary).expect("binary key");
    let k_null_utf8 = extract_decoded_dict_key(&arr_nullable_utf8).expect("nullable utf8 key");
    assert_ne!(k_a_dec, k_bin);
    assert_ne!(k_a_dec, k_null_utf8);
    assert_ne!(k_bin, k_null_utf8);

    let orig_lengths = a1_view
        .uncompressed_lengths()
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .expect("lengths prim");
    let alt_lengths_buf = tag_bytes_with_origin(
        orig_lengths.buffer_handle().as_host().as_slice(),
        tenant_a,
        999_999,
    );
    let alt_lengths = PrimitiveArray::from_byte_buffer(
        alt_lengths_buf,
        orig_lengths.ptype(),
        Validity::NonNullable,
    )
    .into_array();
    let arr_alt_lengths = OnPair::try_new(
        DType::Utf8(Nullability::NonNullable),
        BufferHandle::new_host(a1_view.dict_bytes().clone()),
        a1_view.dict_offsets().clone(),
        a1_view.codes().clone(),
        a1_view.codes_offsets().clone(),
        alt_lengths,
        Validity::NonNullable,
    )
    .expect("alt lengths onpair")
    .into_array();
    let k_alt_len = extract_decoded_dict_key(&arr_alt_lengths).expect("alt lengths key");
    assert_ne!(k_a_dec, k_alt_len);
}

/// Verifies that:
/// 1. [`DecodedDictRepr::Compressed`] and [`DecodedDictRepr::Decoded`]
///    never collide;
/// 2. Distinct tenant [`StorageOrigin`] paths remain structurally isolated;
/// 3. Origin-free (synthetic) arrays bypass [`DecodedOnPairCache`] for
///    decoded entries so distinct tenants can never alias;
/// 4. Varying `uncompressed_lengths` and varying source `DType` (`Utf8` vs
///    `Binary`, `NonNullable` vs `Nullable`) independently produce distinct
///    decoded cache keys.
///
/// # Panics
///
/// Panics if keys collide, origin-free arrays are cached, or tenant
/// isolation fails.
pub(super) fn decoded_onpair_cache_repr_origin_dtype_lengths_and_tenant_isolation() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::session::VortexSession;

    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let base_untagged = make_test_onpair(88, 64, false, &mut ctx);

    // 1. Origin-free arrays MUST bypass Decoded caching completely.
    assert!(extract_decoded_dict_key(&base_untagged).is_none());
    let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
    let uncached_1 = cache
        .get_or_decode_varbinview(&base_untagged, &mut ctx)
        .expect("uncached 1");
    let uncached_2 = cache
        .get_or_decode_varbinview(&base_untagged, &mut ctx)
        .expect("uncached 2");
    assert!(!Arc::ptr_eq(&uncached_1, &uncached_2));
    assert!(!cache.peek_decoded(&base_untagged));
    assert_eq!(cache.entry_count(), 0);

    // 2. Same tenant hits, distinct tenants isolate, Compressed vs Decoded isolate.
    let tenant_a = *blake3::hash(b"tenants/tenant-a/hits/00001.vortex").as_bytes();
    let tenant_b = *blake3::hash(b"tenants/tenant-b/hits/00001.vortex").as_bytes();
    let arr_a1 = tag_onpair_with_origin(&base_untagged, tenant_a, 4096, &mut ctx);
    let arr_a2 = tag_onpair_with_origin(&base_untagged, tenant_a, 4096, &mut ctx);
    let arr_b = tag_onpair_with_origin(&base_untagged, tenant_b, 4096, &mut ctx);

    let k_a_comp = extract_onpair_key(&arr_a1).expect("comp key a");
    let k_a_dec = extract_decoded_dict_key(&arr_a1).expect("dec key a");
    let k_b_dec = extract_decoded_dict_key(&arr_b).expect("dec key b");
    assert_ne!(k_a_comp, k_a_dec);
    assert_ne!(k_a_dec, k_b_dec);

    let comp_a = cache
        .get_or_try_build(&arr_a1, &mut ctx)
        .expect("comp a")
        .expect("onpair");
    let dec_a1 = cache
        .get_or_decode_varbinview(&arr_a1, &mut ctx)
        .expect("dec a1");
    let dec_a2 = cache
        .get_or_decode_varbinview(&arr_a2, &mut ctx)
        .expect("dec a2");
    let dec_b = cache
        .get_or_decode_varbinview(&arr_b, &mut ctx)
        .expect("dec b");
    assert!(Arc::ptr_eq(&dec_a1, &dec_a2));
    assert!(!Arc::ptr_eq(&dec_a1, &dec_b));
    let comp_a2 = cache
        .get_or_try_build(&arr_a2, &mut ctx)
        .expect("comp a2")
        .expect("onpair");
    assert!(Arc::ptr_eq(&comp_a, &comp_a2));
    assert_eq!(cache.entry_count(), 3);

    assert_decoded_key_distinguishes_dtype_and_lengths(&arr_a1, k_a_dec, tenant_a, &mut ctx);
}

/// Verifies nonzero-offset sliced `VarBinViewArray` compaction and shared
/// backing-buffer deduplication in [`measure_varbinview_retained_bytes`].
fn assert_sliced_and_shared_varbinview_retained_bytes() {
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::dtype::{DType, Nullability};
    use vortex::session::VortexSession;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let rows: Vec<String> = (0..64)
        .map(|i| format!("https://sliced-array.wyrd.example/v1/items/{i:04}/payload-body"))
        .collect();
    let full = VarBinViewArray::from_iter_str(rows.iter().map(String::as_str));
    let sliced = full
        .into_array()
        .slice(4..12)
        .expect("slice")
        .execute::<VarBinViewArray>(&mut ctx)
        .expect("execute sliced vbv");
    let (compacted_sliced, sliced_bytes) = measure_varbinview_retained_bytes(sliced);
    let n_data_bufs = compacted_sliced.data_buffers().len();
    let sliced_parts = compacted_sliced.into_data_parts();
    let sliced_views_cap = sliced_parts
        .views
        .unwrap_host()
        .try_into_mut()
        .expect("uniquely owned views")
        .capacity();
    let sliced_data_bufs: Vec<ByteBuffer> = sliced_parts
        .buffers
        .iter()
        .map(|h| h.as_host().clone())
        .collect();
    drop(sliced_parts.buffers);
    let sliced_data_cap: usize = sliced_data_bufs
        .into_iter()
        .map(|b| b.try_into_mut().expect("uniquely owned data").capacity())
        .sum();
    assert!(sliced_views_cap < 64 * 16);
    let expected_sliced = size_of::<VarBinViewArray>()
        + n_data_bufs * size_of::<BufferHandle>()
        + sliced_views_cap
        + sliced_data_cap;
    assert_eq!(sliced_bytes, expected_sliced);

    let backing_raw = vec![b'x'; 16 * 1024];
    let tenant = *blake3::hash(b"tenants/t1/shared.vortex").as_bytes();
    let shared_buf = tag_bytes_with_origin(&backing_raw, tenant, 0);
    let sub_a = shared_buf.slice(0..4096);
    let sub_b = shared_buf.slice(4096..8192);
    let v_a = BinaryView::make_view(&backing_raw[..32], 0, 0);
    let v_b = BinaryView::make_view(&backing_raw[..32], 1, 0);
    let views_shared = vortex::buffer::Buffer::from_iter([v_a, v_b]).into_byte_buffer();
    let vbv_shared = VarBinViewArray::new_handle(
        BufferHandle::new_host(views_shared),
        Arc::from([BufferHandle::new_host(sub_a), BufferHandle::new_host(sub_b)]),
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
    );
    let (_vbv_shared, shared_bytes) = measure_varbinview_retained_bytes(vbv_shared);
    assert!((16 * 1024..24 * 1024).contains(&shared_bytes));
}

/// Verifies that [`measure_varbinview_retained_bytes`] accurately accounts
/// for trailing spare capacity on uniquely owned buffers, sliced
/// [`VarBinViewArray`] allocations, and shared backing buffers without
/// undercounting or double-counting.
///
/// # Panics
///
/// Panics if constructing test arrays or byte accounting assertions fail.
pub(super) fn measure_varbinview_retained_bytes_accounts_for_spare_capacity_slices_and_shared_buffers()
 {
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::buffer::ByteBufferMut;
    use vortex::dtype::{DType, Nullability};

    let mut spare_buf = ByteBufferMut::with_capacity(64 * 1024);
    let payload = b"https://spare-capacity.wyrd.example/resource/long-path-segment-01";
    spare_buf.extend_from_slice(payload);
    let frozen_data = spare_buf.freeze();
    let _shared_clone = frozen_data.clone();
    assert_eq!(frozen_data.len(), payload.len());
    let view = BinaryView::make_view(payload, 0, 0);
    let views_buf = vortex::buffer::Buffer::from_iter([view]).into_byte_buffer();
    let vbv_spare = VarBinViewArray::new_handle(
        BufferHandle::new_host(views_buf),
        Arc::from([BufferHandle::new_host(frozen_data)]),
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
    );
    let (compacted_spare, spare_bytes) = measure_varbinview_retained_bytes(vbv_spare);
    let compacted_parts = compacted_spare.into_data_parts();
    let compacted_views = compacted_parts.views.unwrap_host();
    let compacted_data = compacted_parts.buffers[0].as_host().clone();
    drop(compacted_parts.buffers);
    let views_cap = compacted_views
        .try_into_mut()
        .expect("uniquely owned views")
        .capacity();
    let data_cap = compacted_data
        .try_into_mut()
        .expect("uniquely owned data")
        .capacity();
    assert!(data_cap < 1024);
    let expected_spare =
        size_of::<VarBinViewArray>() + size_of::<BufferHandle>() + views_cap + data_cap;
    assert_eq!(spare_bytes, expected_spare);

    assert_sliced_and_shared_varbinview_retained_bytes();
}

/// Builds a two-entry `VarBinArray` (`"alpha"`, `"beta"`) whose offset and
/// byte buffers carry a stable [`SegmentIdentity`].
fn make_segment_tagged_varbin(
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    segment_id: u32,
    ctx: &mut ExecutionCtx,
) -> VortexArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinArray;
    use vortex::dtype::{DType, Nullability};

    let raw_bytes = b"alphabeta".to_vec();
    let offsets_bytes: Vec<u8> = [0_u32, 5, 9].iter().flat_map(|v| v.to_le_bytes()).collect();
    let tag = |data: &[u8], file_offset: u64| -> ByteBuffer {
        let buf = ByteBuffer::copy_from(data);
        let align = buf.alignment();
        let origin = StorageOrigin {
            path_hash: object.to_bytes(),
            file_offset,
            base_ptr: buf.as_ptr().addr(),
            base_len: buf.len(),
        };
        let identity = SegmentIdentity {
            tenant_id,
            object,
            segment_id,
        };
        ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer_with_identity(buf, origin, identity),
            align,
        )
    };
    let offsets_prim = vortex::array::arrays::PrimitiveArray::from_byte_buffer(
        tag(&offsets_bytes, 0),
        vortex::dtype::PType::U32,
        Validity::NonNullable,
    );
    VarBinArray::try_new(
        offsets_prim.into_array(),
        tag(&raw_bytes, 64),
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
        ctx,
    )
    .expect("valid VarBinArray")
    .into_array()
}

/// Proves that stable `(DataTenantId, ObjectIdentity, SegmentId)` keying
/// caches decoded dictionaries in O(1) without array-tree metadata
/// formatting, isolates distinct tenants with identical object/segment
/// identities, and populates [`ImmutableFileCache::flat_dicts`].
///
/// # Panics
///
/// Panics if tenant isolation fails, stable-key lookup misses, or
/// `FlatDict` admission fails.
pub(super) fn stable_segment_identity_caches_decoded_dict_and_populates_flat_dict() {
    use vortex::array::VortexSessionExecute as _;

    let session = vortex::session::VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let tenant_a = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant a");
    let tenant_b = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant b");
    let object = ObjectIdentity::from_path("warehouse/hits/part-000.vortex", None);

    let arr_a1 = make_segment_tagged_varbin(tenant_a, object, 7, &mut ctx);
    let arr_a2 = make_segment_tagged_varbin(tenant_a, object, 7, &mut ctx);
    let arr_b = make_segment_tagged_varbin(tenant_b, object, 7, &mut ctx);

    let (key_a1, id_a1) =
        extract_stable_segment_dict_key(&arr_a1, DecodedDictRepr::Decoded).expect("key a1");
    let (key_a2, _) =
        extract_stable_segment_dict_key(&arr_a2, DecodedDictRepr::Decoded).expect("key a2");
    let (key_b, _) =
        extract_stable_segment_dict_key(&arr_b, DecodedDictRepr::Decoded).expect("key b");
    assert_eq!(key_a1, key_a2);
    assert_ne!(key_a1, key_b);
    assert_eq!(id_a1.tenant_id, tenant_a);
    assert_eq!(id_a1.segment_id, 7);

    let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, None));
    let onpair_cache =
        DecodedOnPairCache::new(4 << 20, None).with_immutable_file_cache(Arc::clone(&file_cache));
    let first = onpair_cache
        .get_or_decode_varbinview(&arr_a1, &mut ctx)
        .expect("first decode");
    let second = onpair_cache
        .get_or_decode_varbinview(&arr_a2, &mut ctx)
        .expect("second decode");
    let flat_first = first.flat_dict().expect("first FlatDict");
    let flat_second = second.flat_dict().expect("second FlatDict");
    assert!(Arc::ptr_eq(flat_first, flat_second));

    let flat = file_cache
        .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
            tenant_id: tenant_a,
            object,
            col_id: 7,
            dict_slice_id: 7,
        })
        .expect("ImmutableFileCache flat_dicts must be populated");
    assert!(Arc::ptr_eq(flat_first, &flat));
    assert_eq!(flat.value().get_bytes(0), Some(b"alpha".as_slice()));
    assert_eq!(flat.value().get_bytes(1), Some(b"beta".as_slice()));
    assert!(
        file_cache
            .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                tenant_id: tenant_b,
                object,
                col_id: 7,
                dict_slice_id: 7,
            })
            .is_none(),
        "tenant B must never see tenant A's FlatDict"
    );
}
