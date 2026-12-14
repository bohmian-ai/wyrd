//! [`FlatDict`] schema-matrix, entry-hash, and segment-cache adoption copy-budget test scenarios.

use std::sync::Arc;

use vortex::array::arrays::VarBinViewArray;
use vortex::array::buffer::BufferHandle;
use vortex::array::dtype::{DType, Nullability};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::buffer::ByteBuffer;

use super::super::decoded_onpair::{DECODED_ONPAIR_SHARDS, ENTRY_STRUCTURAL_BYTES};
use super::super::dict_key::extract_decoded_dict_key;
use super::super::{
    DecodedOnPairCache, RangeCache, SegmentExternalOwner, SegmentIdentity, Span, StorageOrigin,
};
use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity};
use wyrd_spec::DataTenantId;

/// Tags `data` with `(tenant, object, segment_id)` and `file_offset`.
fn tag_segment_bytes(
    data: &[u8],
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    segment_id: u32,
    file_offset: u64,
) -> ByteBuffer {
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
}

/// Builds a `VarBinArray` over `entries` whose offset and byte buffers carry
/// `(tenant_id, object, segment_id)` provenance.
fn make_tagged_varbin_dict(
    entries: &[&[u8]],
    dtype: DType,
    validity: Validity,
    identity: SegmentIdentity,
    ctx: &mut ExecutionCtx,
) -> VortexArrayRef {
    use vortex::array::arrays::VarBinArray;

    let mut raw_bytes = Vec::new();
    let mut raw_offsets = vec![0_u32];
    for e in entries {
        raw_bytes.extend_from_slice(e);
        raw_offsets.push(u32::try_from(raw_bytes.len()).expect("fits u32"));
    }
    let offsets_bytes: Vec<u8> = raw_offsets.iter().flat_map(|v| v.to_le_bytes()).collect();
    let offsets_prim = vortex::array::arrays::PrimitiveArray::from_byte_buffer(
        tag_segment_bytes(
            &offsets_bytes,
            identity.tenant_id,
            identity.object,
            identity.segment_id,
            0,
        ),
        vortex::dtype::PType::U32,
        Validity::NonNullable,
    );
    VarBinArray::new(
        offsets_prim.into_array(),
        tag_segment_bytes(
            &raw_bytes,
            identity.tenant_id,
            identity.object,
            identity.segment_id,
            64,
        ),
        dtype,
        validity,
        ctx,
    )
    .into_array()
}

/// Exercises cases (a) non-nullable `Utf8` and (b) nullable all-valid `Utf8`
/// of the dictionary schema matrix, asserting cold/warm counters and zero-copy
/// Arrow pointer identity.
fn assert_schema_matrix_all_valid_utf8(
    dict_cache: &DecodedOnPairCache,
    file_cache: &ImmutableFileCache,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    ctx: &mut ExecutionCtx,
) {
    use arrow::array::StringArray;
    use arrow::datatypes::{DataType, Field};

    for (nullable, segment_id) in [(false, 10_u32), (true, 11_u32)] {
        let dtype = DType::Utf8(if nullable {
            Nullability::Nullable
        } else {
            Nullability::NonNullable
        });
        let validity = if nullable {
            Validity::AllValid
        } else {
            Validity::NonNullable
        };
        let src = make_tagged_varbin_dict(
            &[b"alpha-long-value", b"beta-long-value"],
            dtype,
            validity,
            SegmentIdentity {
                tenant_id,
                object,
                segment_id,
            },
            ctx,
        );
        let before_cold = file_cache.dict_hot_path_stats();
        let first = dict_cache
            .get_or_decode_varbinview(&src, ctx)
            .expect("cold decode");
        let after_cold = file_cache.dict_hot_path_stats();
        assert_eq!(
            after_cold.flat_dict_builds - before_cold.flat_dict_builds,
            1
        );
        assert_eq!(
            after_cold.legacy_dict_fallbacks - before_cold.legacy_dict_fallbacks,
            0
        );
        let cached_flat = first.flat_dict().expect("cached FlatDict");
        let (bytes_before_warm, _) = file_cache.flat_dicts_accounted_bytes();

        let second = dict_cache
            .get_or_decode_varbinview(&src, ctx)
            .expect("warm decode");
        let after_warm = file_cache.dict_hot_path_stats();
        let (bytes_after_warm, _) = file_cache.flat_dicts_accounted_bytes();
        assert_eq!(after_warm.flat_dict_builds - after_cold.flat_dict_builds, 0);
        assert_eq!(
            after_warm.legacy_dict_fallbacks - after_cold.legacy_dict_fallbacks,
            0
        );
        assert_eq!(after_warm.prefix_scans - after_cold.prefix_scans, 0);
        assert!(after_warm.flat_dict_hits > after_cold.flat_dict_hits);
        assert_eq!(bytes_after_warm, bytes_before_warm);

        let field = Field::new("c", DataType::Utf8, nullable);
        let (arrow_arr, did_cast) = second
            .to_arrow_array(&DataType::Utf8, &field, ctx)
            .expect("to_arrow_array Utf8");
        assert!(!did_cast);
        let str_arr = arrow_arr
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        assert_eq!(
            str_arr.values().as_ptr(),
            cached_flat.value().bytes.as_ptr()
        );
        assert_eq!(
            str_arr.offsets().as_ptr().cast::<u32>(),
            cached_flat.value().offsets.as_ptr()
        );
        assert_eq!(str_arr.value(0), "alpha-long-value");
        assert_eq!(str_arr.value(1), "beta-long-value");
    }
}

/// Exercises case (d) of the dictionary schema matrix: `Binary`, `BinaryView`,
/// and `LargeBinary` with non-UTF-8 bytes.
fn assert_schema_matrix_binary(
    dict_cache: &DecodedOnPairCache,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    ctx: &mut ExecutionCtx,
) {
    use arrow::array::{BinaryArray, BinaryViewArray, LargeBinaryArray};
    use arrow::datatypes::{DataType, Field};

    let non_utf8_a: &[u8] = b"\xff\xfe\x00\x80-bin-alpha-payload";
    let non_utf8_b: &[u8] = b"\x81\x82\xfe\xff-bin-beta-payload";
    let src_bin = make_tagged_varbin_dict(
        &[non_utf8_a, non_utf8_b],
        DType::Binary(Nullability::NonNullable),
        Validity::NonNullable,
        SegmentIdentity {
            tenant_id,
            object,
            segment_id: 13,
        },
        ctx,
    );
    let decoded_bin = dict_cache
        .get_or_decode_varbinview(&src_bin, ctx)
        .expect("binary dict decode");
    let cached_bin = decoded_bin.flat_dict().expect("Binary FlatDict");
    assert!(cached_bin.value().is_binary);

    let lazy_vbv = decoded_bin.array();
    assert!(matches!(lazy_vbv.dtype(), DType::Binary(_)));
    assert_eq!(lazy_vbv.bytes_at(0).as_slice(), non_utf8_a);
    assert_eq!(lazy_vbv.bytes_at(1).as_slice(), non_utf8_b);

    let (arr_bin, did_cast_bin) = decoded_bin
        .to_arrow_array(
            &DataType::Binary,
            &Field::new("b", DataType::Binary, false),
            ctx,
        )
        .expect("to_arrow_array Binary");
    assert!(!did_cast_bin);
    let bin_arr = arr_bin
        .as_any()
        .downcast_ref::<BinaryArray>()
        .expect("BinaryArray");
    assert_eq!(bin_arr.values().as_ptr(), cached_bin.value().bytes.as_ptr());
    assert_eq!(
        bin_arr.offsets().as_ptr().cast::<u32>(),
        cached_bin.value().offsets.as_ptr()
    );
    assert_eq!(bin_arr.value(0), non_utf8_a);
    assert_eq!(bin_arr.value(1), non_utf8_b);

    let (arr_bv, _) = decoded_bin
        .to_arrow_array(
            &DataType::BinaryView,
            &Field::new("b", DataType::BinaryView, true),
            ctx,
        )
        .expect("to_arrow_array BinaryView");
    let bv_arr = arr_bv
        .as_any()
        .downcast_ref::<BinaryViewArray>()
        .expect("BinaryViewArray");
    assert_eq!(bv_arr.value(0), non_utf8_a);
    assert_eq!(bv_arr.value(1), non_utf8_b);

    let (arr_lb, _) = decoded_bin
        .to_arrow_array(
            &DataType::LargeBinary,
            &Field::new("b", DataType::LargeBinary, true),
            ctx,
        )
        .expect("to_arrow_array LargeBinary");
    let lb_arr = arr_lb
        .as_any()
        .downcast_ref::<LargeBinaryArray>()
        .expect("LargeBinaryArray");
    assert_eq!(lb_arr.value(0), non_utf8_a);
    assert_eq!(lb_arr.value(1), non_utf8_b);
}

/// Parameterized 4-case dictionary schema matrix on `DecodedOnPairCache` +
/// `ImmutableFileCache` covering:
/// (a) non-nullable `Utf8`,
/// (b) nullable `Utf8` all-valid,
/// (c) nullable `Utf8` with NULLs (clean `VarBinView` fallback without
///     corrupting NULLs or returning a hard execution error), and
/// (d) `Binary` / `BinaryView` / `LargeBinary` with non-UTF-8 bytes,
/// plus warm-read counter invariants and zero-copy Arrow/Vortex pointer
/// identity.
pub(super) fn flat_dict_schema_matrix_invariants_and_zero_copy() {
    use arrow::array::{Array as _, StringArray};
    use arrow::datatypes::{DataType, Field};
    use vortex::array::VortexSessionExecute as _;

    let session = vortex::session::VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant");
    let object = ObjectIdentity::from_path("warehouse/matrix/part-000.vortex", None);
    let file_cache = Arc::new(ImmutableFileCache::new(4 * 1024 * 1024, None));
    let dict_cache = DecodedOnPairCache::new(1024 * 1024, None)
        .with_immutable_file_cache(Arc::clone(&file_cache));

    assert_schema_matrix_all_valid_utf8(&dict_cache, &file_cache, tenant, object, &mut ctx);

    // Case (c): nullable Utf8 with NULLs -> clean fallback to VarBinView.
    let src_with_nulls = make_tagged_varbin_dict(
        &[b"alpha", b"", b"gamma"],
        DType::Utf8(Nullability::Nullable),
        Validity::from_iter([true, false, true]),
        SegmentIdentity {
            tenant_id: tenant,
            object,
            segment_id: 12,
        },
        &mut ctx,
    );
    let before_nulls = file_cache.dict_hot_path_stats();
    let decoded_nulls = dict_cache
        .get_or_decode_varbinview(&src_with_nulls, &mut ctx)
        .expect("nullable dict with NULLs must fall back cleanly");
    let after_nulls = file_cache.dict_hot_path_stats();
    assert!(decoded_nulls.flat_dict().is_none());
    assert_eq!(
        after_nulls.legacy_dict_fallbacks - before_nulls.legacy_dict_fallbacks,
        1
    );
    let mask = decoded_nulls
        .validity_mask(&mut ctx)
        .expect("validity mask");
    assert!(mask.value(0) && !mask.value(1) && mask.value(2));
    let (arrow_nulls, _) = decoded_nulls
        .to_arrow_array(
            &DataType::Utf8,
            &Field::new("c", DataType::Utf8, true),
            &mut ctx,
        )
        .expect("to_arrow_array nullable with NULLs");
    let str_nulls = arrow_nulls
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("StringArray");
    assert!(!str_nulls.is_null(0) && str_nulls.is_null(1) && !str_nulls.is_null(2));
    assert_eq!(str_nulls.value(0), "alpha");
    assert_eq!(str_nulls.value(2), "gamma");

    assert_schema_matrix_binary(&dict_cache, tenant, object, &mut ctx);
}

/// Wraps every buffer of `vbv` with [`SegmentExternalOwner`] provenance under
/// `(tenant_id, object, segment_id)`.
fn tag_varbinview_with_identity(
    vbv: VarBinViewArray,
    identity: SegmentIdentity,
    dtype: DType,
) -> VortexArrayRef {
    let parts = vbv.into_data_parts();
    let tag_handle = |h: &BufferHandle, file_offset: u64| -> BufferHandle {
        let host = h.as_host().clone();
        let align = host.alignment();
        let origin = StorageOrigin {
            path_hash: identity.object.to_bytes(),
            file_offset,
            base_ptr: host.as_ptr().addr(),
            base_len: host.len(),
        };
        BufferHandle::new_host(ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer_with_identity(host, origin, identity),
            align,
        ))
    };
    let tagged_views = tag_handle(&parts.views, 0);
    let tagged_bufs: Arc<[BufferHandle]> = parts
        .buffers
        .iter()
        .enumerate()
        .map(|(i, h)| tag_handle(h, u64::try_from((i + 1) * 4096).expect("fits u64")))
        .collect();
    VarBinViewArray::new_handle(tagged_views, tagged_bufs, dtype, parts.validity).into_array()
}

/// Verifies tight-shard refusal and same-shard LRU peer eviction when
/// initializing `entry_hashes` on `tagged_vbv`.
fn assert_entry_hashes_tight_shard_and_peer_eviction(
    oracle: &crate::resources::OracleResources,
    tagged_vbv: &VortexArrayRef,
    raw_strings: &[String],
    single_charged: usize,
    identity: SegmentIdentity,
    ctx: &mut ExecutionCtx,
) {
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let all_valid = vortex::mask::Mask::AllTrue(raw_strings.len());
    let expected_hash_bytes = raw_strings.len() * size_of::<u64>();

    let too_tight_shard = single_charged + expected_hash_bytes.saturating_sub(1);
    let tight_cache = DecodedOnPairCache::new(
        too_tight_shard * DECODED_ONPAIR_SHARDS,
        Some(oracle.metadata()),
    );
    let tight_entry = tight_cache
        .get_or_decode_varbinview(tagged_vbv, ctx)
        .expect("admit");
    assert_eq!(
        tight_cache.entry_hashes_or_init(&tight_entry, &all_valid),
        (None, 0)
    );
    assert_eq!(tight_entry.entry_hashes_bytes(), 0);
    assert_eq!(tight_cache.total_bytes(), single_charged);
    drop(tight_entry);
    tight_cache.clear();
    assert_eq!(used(), idle);

    let target_shard =
        DecodedOnPairCache::shard_index(extract_decoded_dict_key(tagged_vbv).expect("key"));
    let peer_vbv = (8_u32..512_u32)
        .map(|segment_id| {
            tag_varbinview_with_identity(
                VarBinViewArray::from_iter_str(raw_strings.iter().map(String::as_str)),
                SegmentIdentity {
                    segment_id,
                    ..identity
                },
                DType::Utf8(Nullability::NonNullable),
            )
        })
        .find(|cand| {
            DecodedOnPairCache::shard_index(extract_decoded_dict_key(cand).expect("peer key"))
                == target_shard
        })
        .expect("found same-shard peer");
    let evict_shard_limit = single_charged * 2 + expected_hash_bytes.saturating_sub(1);
    let evict_cache = DecodedOnPairCache::new(
        evict_shard_limit * DECODED_ONPAIR_SHARDS,
        Some(oracle.metadata()),
    );
    let first_e = evict_cache
        .get_or_decode_varbinview(tagged_vbv, ctx)
        .expect("first");
    let second_e = evict_cache
        .get_or_decode_varbinview(&peer_vbv, ctx)
        .expect("second");
    let (h2, c2) = evict_cache.entry_hashes_or_init(&second_e, &all_valid);
    assert!(h2.is_some());
    assert_eq!(c2, raw_strings.len());
    assert_eq!(evict_cache.entry_count(), 1);
    assert_eq!(evict_cache.stats().evictions, 1);
    assert_eq!(
        evict_cache.total_bytes(),
        single_charged + expected_hash_bytes
    );
    drop((first_e, second_e));
    evict_cache.clear();
    assert_eq!(used(), idle);
}

/// Verifies metadata-budget exhaustion and tight-shard-limit refusal + peer
/// eviction for lazy `entry_hashes` on `tagged_vbv`.
fn assert_entry_hashes_budget_and_shard_eviction(
    oracle: &crate::resources::OracleResources,
    cache: &DecodedOnPairCache,
    tagged_vbv: &VortexArrayRef,
    raw_strings: &[String],
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    ctx: &mut ExecutionCtx,
) {
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let all_valid = vortex::mask::Mask::AllTrue(raw_strings.len());

    // OOM refusal preserves target residency/accounting without self-eviction.
    let cached_for_oom = cache
        .get_or_decode_varbinview(tagged_vbv, ctx)
        .expect("admit");
    let total_before_oom = cache.total_bytes();
    let evictions_before_oom = cache.stats().evictions;
    let snap = oracle.snapshot().expect("snapshot");
    let remaining = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.oracle_memory_used_bytes);
    let exhaust = oracle
        .metadata()
        .try_reserve_metadata(remaining)
        .expect("exhaust");
    assert_eq!(
        cache.entry_hashes_or_init(&cached_for_oom, &all_valid),
        (None, 0)
    );
    assert_eq!(cached_for_oom.entry_hashes_bytes(), 0);
    assert_eq!(cache.entry_count(), 1);
    assert!(cache.peek_decoded(tagged_vbv));
    assert_eq!(cache.total_bytes(), total_before_oom);
    assert_eq!(cache.stats().evictions, evictions_before_oom);
    drop((exhaust, cached_for_oom));
    cache.clear();
    assert_eq!(used(), idle);

    let probe_entry = cache
        .get_or_decode_varbinview(tagged_vbv, ctx)
        .expect("probe");
    let single_charged = probe_entry.retained_bytes() + ENTRY_STRUCTURAL_BYTES;
    drop(probe_entry);
    cache.clear();

    assert_entry_hashes_tight_shard_and_peer_eviction(
        oracle,
        tagged_vbv,
        raw_strings,
        single_charged,
        SegmentIdentity {
            tenant_id,
            object,
            segment_id: 7,
        },
        ctx,
    );
}

/// Verifies a NULL slot with an out-of-bounds `BinaryView` is skipped safely
/// via the validity mask and retains positional `0_u64`.
fn assert_entry_hashes_skips_corrupt_null_view(
    oracle: &crate::resources::OracleResources,
    cache: &DecodedOnPairCache,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    idle: usize,
    ctx: &mut ExecutionCtx,
) {
    use datafusion::common::hash_utils::LocalByteHasher;

    let base_nullable = VarBinViewArray::from_iter_nullable_str([
        Some("valid-short"),
        Some("placeholder-will-become-null-corrupt-view"),
        Some("valid-long-out-of-line-payload-entry"),
    ]);
    let null_parts = base_nullable.into_data_parts();
    let mut corrupt_views = null_parts.views.as_host().to_vec();
    corrupt_views[16..20].copy_from_slice(&100_u32.to_le_bytes());
    corrupt_views[20..24].copy_from_slice(b"xxxx");
    corrupt_views[24..28].copy_from_slice(&99_u32.to_le_bytes());
    corrupt_views[28..32].copy_from_slice(&999_999_u32.to_le_bytes());

    let corrupt_seg_id = SegmentIdentity {
        tenant_id,
        object,
        segment_id: 999,
    };
    let tagged_validity_buf = tag_segment_bytes(&[0b0000_0101_u8], tenant_id, object, 999, 65_536);
    let tagged_validity_bits = vortex::buffer::BitBuffer::new(tagged_validity_buf, 3);
    let corrupt_vbv = VarBinViewArray::new_handle(
        BufferHandle::new_host(ByteBuffer::copy_from(corrupt_views)),
        null_parts.buffers,
        DType::Utf8(Nullability::Nullable),
        Validity::Array(
            vortex::array::arrays::BoolArray::new(tagged_validity_bits, Validity::NonNullable)
                .into_array(),
        ),
    );
    let tagged_corrupt = tag_varbinview_with_identity(
        corrupt_vbv,
        corrupt_seg_id,
        DType::Utf8(Nullability::Nullable),
    );
    let cached_corrupt = cache
        .get_or_decode_varbinview(&tagged_corrupt, ctx)
        .expect("cache nullable vbv with invalid NULL-slot view");
    assert!(cached_corrupt.is_cache_charged());
    let mask = cached_corrupt.validity_mask(ctx).expect("validity mask");
    let (corrupt_hashes_opt, corrupt_computed) = cache.entry_hashes_or_init(&cached_corrupt, &mask);
    let corrupt_hashes =
        corrupt_hashes_opt.expect("NULL slot with invalid view must not fail or panic");
    let canonical_hasher =
        LocalByteHasher::with_seed(crate::oracle::fused::keys::strings::BYTE_HASHER_SEED);
    assert_eq!(corrupt_computed, 2);
    assert_eq!(
        corrupt_hashes[0],
        canonical_hasher.hash_bytes(b"valid-short")
    );
    assert_eq!(corrupt_hashes[1], 0_u64);
    assert_eq!(
        corrupt_hashes[2],
        canonical_hasher.hash_bytes(b"valid-long-out-of-line-payload-entry")
    );
    drop(cached_corrupt);
    cache.clear();
    assert_eq!(cache.total_bytes(), 0);
    assert_eq!(
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes,
        idle
    );
}

/// Verifies that `CachedDecodedVarBinView::entry_hashes_or_init`:
/// 1. Lazily computes canonical `LocalByteHasher::with_seed(BYTE_HASHER_SEED)`
///    hashes on first access and charges exact `len * 8` bytes against
///    [`OracleMetadataResources`];
/// 2. Reuses cached hashes on warm hits with `computed == 0` and zero
///    additional ledger charge;
/// 3. Releases both payload and hash reservations back to idle when the
///    final `Arc` drops;
/// 4. Cleanly refuses hash allocation (`(None, 0)`) under metadata budget
///    exhaustion with zero uncharged cache growth;
/// 5. Caches warehouse [`SegmentIdentity`]-tagged `VarBinView` arrays in
///    [`DecodedOnPairCache`] so warm queries reuse `entry_hashes`, while
///    untagged synthetic `VarBinView` arrays stay uncached.
pub(super) fn decoded_onpair_cache_varbinview_entry_hashes_caching_and_budget_enforcement() {
    use datafusion::common::hash_utils::LocalByteHasher;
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

    let raw_strings: Vec<String> = (0..64)
        .map(|i| {
            if i % 2 == 0 {
                format!("short-{i}")
            } else {
                format!("longer-search-phrase-entry-{i:04}-payload")
            }
        })
        .collect();
    let plain_vbv = VarBinViewArray::from_iter_str(raw_strings.iter().map(String::as_str));
    let plain_arr = plain_vbv.clone().into_array();
    let all_valid = vortex::mask::Mask::AllTrue(raw_strings.len());

    let synthetic = cache
        .get_or_decode_varbinview(&plain_arr, &mut ctx)
        .expect("synthetic");
    assert!(!synthetic.is_cache_charged());
    assert_eq!(
        cache.entry_hashes_or_init(&synthetic, &all_valid),
        (None, 0)
    );
    assert_eq!(synthetic.entry_hashes_bytes(), 0);
    assert_eq!(cache.entry_count(), 0);
    assert_eq!(used(), idle);

    let tenant_id = DataTenantId::new_v7();
    let object = ObjectIdentity::from_path("tenants/t1/hits/00001.vortex", None);
    let tagged_vbv = tag_varbinview_with_identity(
        plain_vbv,
        SegmentIdentity {
            tenant_id,
            object,
            segment_id: 7,
        },
        DType::Utf8(Nullability::NonNullable),
    );
    let cold = cache
        .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
        .expect("cold");
    assert!(cold.is_cache_charged());
    assert_eq!(cold.entry_hashes_bytes(), 0);
    let used_before = used();
    let total_before = cache.total_bytes();

    let (hashes_opt, computed_cold) = cache.entry_hashes_or_init(&cold, &all_valid);
    let hashes = hashes_opt.expect("entry_hashes");
    assert_eq!(computed_cold, raw_strings.len());
    let expected_hash_bytes = raw_strings.len() * size_of::<u64>();
    assert_eq!(cold.entry_hashes_bytes(), expected_hash_bytes);
    assert_eq!(used(), used_before + expected_hash_bytes);
    assert_eq!(cache.total_bytes(), total_before + expected_hash_bytes);
    let canonical_hasher =
        LocalByteHasher::with_seed(crate::oracle::fused::keys::strings::BYTE_HASHER_SEED);
    for (idx, s) in raw_strings.iter().enumerate() {
        assert_eq!(hashes[idx], canonical_hasher.hash_bytes(s.as_bytes()));
    }

    let warm = cache
        .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
        .expect("warm");
    assert!(Arc::ptr_eq(&cold, &warm));
    let (warm_hashes, computed_warm) = cache.entry_hashes_or_init(&warm, &all_valid);
    assert_eq!(computed_warm, 0);
    assert_eq!(warm_hashes.expect("warm hashes"), hashes);
    drop((cold, warm));
    cache.clear();
    assert_eq!(used(), idle);

    assert_entry_hashes_budget_and_shard_eviction(
        &oracle,
        &cache,
        &tagged_vbv,
        &raw_strings,
        tenant_id,
        object,
        &mut ctx,
    );
    assert_entry_hashes_skips_corrupt_null_view(&oracle, &cache, tenant_id, object, idle, &mut ctx);
}

/// Exercises zero-copy adoption for a padded coalesced slice, duplicate
/// insertion no-op, and eviction-while-pinned re-adoption on `cache`.
fn assert_padded_slice_duplicate_and_pinned_readoption(
    cache: &RangeCache,
    oracle: &crate::resources::OracleResources,
    path: &Arc<str>,
    held_staged: ByteBuffer,
    hit3: bytes::Bytes,
    staged_ptr: *const u8,
    base_charged: usize,
) {
    use vortex::buffer::{Alignment, BufferMut};

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let path_hash = *blake3::hash(path.as_bytes()).as_bytes();

    // 1c. Staged coalesced read with leading alignment padding adopts zero-copy.
    let mut padded_raw = BufferMut::<u8>::with_capacity_aligned(4_096, Alignment::new(64));
    let padded_cap = padded_raw.capacity();
    padded_raw.extend_from_slice(&[0x44_u8; 4_096]);
    let padded_staged = cache.prepare_segment_read(padded_raw.freeze());
    let padded_base_ptr = padded_staged.as_ptr();
    let padded_tagged = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            padded_staged,
            StorageOrigin {
                path_hash,
                file_offset: 16_384,
                base_ptr: padded_base_ptr.addr(),
                base_len: 4_096,
            },
        ),
        Alignment::new(64),
    );
    let aligned_slice = padded_tagged.slice(64..4_096);
    let aligned_slice_ptr = aligned_slice.as_ptr();
    cache.put_segment_buffer_arc(path, 4, aligned_slice);
    assert_eq!(cache.aligned_copy_count(), 0);
    let (hit4, align4, origin4) = cache.get_segment_arc(path, 4).expect("seg 4 cached");
    assert_eq!(hit4.as_ptr(), aligned_slice_ptr);
    assert_eq!(align4, 64);
    assert_eq!(hit4.len(), 4_032);
    assert_eq!(origin4, Some((path_hash, 16_384 + 64)));
    drop((padded_tagged, hit4));

    // 2 & 3. Duplicate insert + eviction while pinned + re-adoption.
    cache.put_segment_buffer_arc(path, 3, held_staged.clone());
    assert_eq!(cache.aligned_copy_count(), 0);
    let (dup_hit, _, _) = cache.get_segment_arc(path, 3).expect("seg 3 still cached");
    assert_eq!(dup_hit.as_ptr(), staged_ptr);
    assert_eq!(used(), base_charged + padded_cap);
    drop(dup_hit);

    let path_obj = object_store::path::Path::from(path.as_ref());
    cache.invalidate_for_test(&path_obj, Span::Segment(3));
    assert!(cache.peek_segment_arc(path, 3).is_none());
    assert_eq!(used(), base_charged + padded_cap);
    drop(hit3);
    cache.put_segment_buffer_arc(path, 3, held_staged);
    assert_eq!(cache.aligned_copy_count(), 0);
    let (rehit3, _, _) = cache.get_segment_arc(path, 3).expect("seg 3 re-cached");
    assert_eq!(rehit3.as_ptr(), staged_ptr);
}

/// Exercises zero-copy segment adoption for bare unique buffers, staged
/// nested [`SegmentExternalOwner`] buffers, padded slices, duplicate inserts,
/// and eviction-while-pinned re-adoption.
fn assert_zero_copy_segment_adoption_cases(
    cache: &RangeCache,
    oracle: &crate::resources::OracleResources,
    path: &Arc<str>,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    idle: usize,
) {
    use vortex::buffer::{Alignment, BufferMut};

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let path_hash = *blake3::hash(path.as_bytes()).as_bytes();

    // 1a. Bare uniquely owned ByteBuffer adopts zero-copy.
    let mut unique_raw = BufferMut::<u8>::with_capacity_aligned(1_024, Alignment::new(64));
    let unique_cap = unique_raw.capacity();
    unique_raw.extend_from_slice(&[0x11_u8; 1_024]);
    let unique_buf = unique_raw.freeze();
    let unique_ptr = unique_buf.as_ptr();
    cache.put_segment_buffer_arc(path, 1, unique_buf);
    assert_eq!(cache.aligned_copy_count(), 0);
    let (hit1, align1, _) = cache.get_segment_arc(path, 1).expect("seg 1 cached");
    assert_eq!(hit1.as_ptr(), unique_ptr);
    assert_eq!(align1, 64);
    assert_eq!(hit1.as_ptr().align_offset(64), 0);
    assert_eq!(hit1.as_ref(), &[0x11_u8; 1_024]);
    assert_eq!(used(), idle + unique_cap);
    drop(hit1);

    // 1b. Staged/shared charged segment wrapped in nested SegmentExternalOwner.
    let mut staged_raw = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
    let staged_cap = staged_raw.capacity();
    staged_raw.extend_from_slice(&[0x33_u8; 2_048]);
    let staged_buf = staged_raw.freeze();
    let staged_ptr = staged_buf.as_ptr();
    let staged = cache.prepare_segment_read(staged_buf);
    let staged_origin = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            staged,
            StorageOrigin {
                path_hash,
                file_offset: 8_192,
                base_ptr: staged_ptr.addr(),
                base_len: 2_048,
            },
        ),
        Alignment::new(64),
    );
    let held_staged = SegmentExternalOwner::tag_buffer(
        staged_origin,
        SegmentIdentity {
            tenant_id,
            object,
            segment_id: 3,
        },
        path_hash,
    );
    cache.put_segment_buffer_arc(path, 3, held_staged.clone());
    assert_eq!(cache.aligned_copy_count(), 0);
    let (hit3, align3, origin3) = cache.get_segment_arc(path, 3).expect("seg 3 cached");
    assert_eq!(hit3.as_ptr(), staged_ptr);
    assert_eq!(align3, 64);
    assert_eq!(origin3, Some((path_hash, 8_192)));
    let base_charged = idle + unique_cap + staged_cap;
    assert_eq!(used(), base_charged);

    assert_padded_slice_duplicate_and_pinned_readoption(
        cache,
        oracle,
        path,
        held_staged,
        hit3,
        staged_ptr,
        base_charged,
    );
}

/// Exercises single-copy alignment/oversized/tail-slice fallback cases on `cache`.
fn assert_single_copy_segment_fallback_cases(
    cache: &RangeCache,
    oracle: &crate::resources::OracleResources,
    path: &Arc<str>,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
) {
    use vortex::buffer::{Alignment, BufferMut};

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let path_hash = *blake3::hash(path.as_bytes()).as_bytes();

    // 4. Incompatible alignment performs exactly 1 copy.
    let mut align_src = BufferMut::<u8>::with_capacity_aligned(512, Alignment::new(64));
    align_src.extend_from_slice(
        &(0usize..512)
            .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
            .collect::<Vec<_>>(),
    );
    let unaligned_slice = align_src.freeze().slice_unaligned(1..257);
    let unaligned_ptr = unaligned_slice.as_ptr();
    assert_ne!(unaligned_ptr.align_offset(64), 0);
    cache.put_segment_buffer_with_alignment(path, 5, unaligned_slice.clone(), 64);
    assert_eq!(cache.aligned_copy_count(), 1);
    let (hit5, align5, _) = cache.get_segment_arc(path, 5).expect("seg 5 cached");
    assert_ne!(hit5.as_ptr(), unaligned_ptr);
    assert_eq!(align5, 64);
    assert_eq!(hit5.as_ptr().align_offset(64), 0);
    assert_eq!(hit5.as_ref(), unaligned_slice.as_slice());
    drop(hit5);

    // 5. Oversized parent backing performs exactly 1 copy.
    let mut big_parent = BufferMut::<u8>::with_capacity_aligned(8_192, Alignment::new(64));
    big_parent.extend_from_slice(&[0x55_u8; 8_192]);
    let staged_big = cache.prepare_segment_read(big_parent.freeze());
    let tiny_slice = staged_big.slice(64..192);
    let tiny_ptr = tiny_slice.as_ptr();
    cache.put_segment_buffer_arc(path, 6, tiny_slice);
    assert_eq!(cache.aligned_copy_count(), 2);
    let (hit6, align6, _) = cache.get_segment_arc(path, 6).expect("seg 6 cached");
    assert_ne!(hit6.as_ptr(), tiny_ptr);
    assert_eq!(align6, 64);
    assert_eq!(hit6.len(), 128);
    assert_eq!(hit6.as_ref(), &[0x55_u8; 128]);
    drop((staged_big, hit6));

    // 6. Unique tail slice copies once so 8,192 B parent is released.
    let before_tail_used = used();
    let parent_buf = ByteBuffer::from(vec![0x99_u8; 8_192]);
    let tail_slice = parent_buf.slice(8_064..8_192);
    drop(parent_buf);
    let tail_ptr = tail_slice.as_ptr();
    let tail_origin = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            tail_slice,
            StorageOrigin {
                path_hash,
                file_offset: 32_768 + 8_064,
                base_ptr: tail_ptr.addr(),
                base_len: 128,
            },
        ),
        Alignment::none(),
    );
    let tail_tagged = SegmentExternalOwner::tag_buffer(
        tail_origin,
        SegmentIdentity {
            tenant_id,
            object,
            segment_id: 9,
        },
        path_hash,
    );
    cache.put_segment_buffer_arc(path, 9, tail_tagged);
    assert_eq!(cache.aligned_copy_count(), 3);
    let (hit9, align9, origin9) = cache.get_segment_arc(path, 9).expect("seg 9 cached");
    assert_ne!(hit9.as_ptr(), tail_ptr);
    assert_eq!(align9, 1);
    assert_eq!(hit9.len(), 128);
    assert_eq!(hit9.as_ref(), &[0x99_u8; 128]);
    assert_eq!(origin9, Some((path_hash, 32_768 + 8_064)));
    assert_eq!(used() - before_tail_used, 128);
}

/// Verifies zero-copy segment cache adoption for uniquely owned and staged
/// charged segments (including nested [`SegmentExternalOwner`] provenance
/// wrappers and alignment-padded coalesced slices), pins at most one
/// aligned copy when alignment is incompatible or parent backing is
/// oversized, and covers duplicate insertion, eviction while pinned,
/// admission refusal, and cancellation settling [`OracleMetadataResources`]
/// back to zero.
///
/// # Panics
///
/// Panics if zero-copy pointer identity, copy budget counts, alignment,
/// provenance, or memory-ledger accounting deviate from contract.
pub(super) fn segment_cache_adoption_copy_budget() {
    use vortex::buffer::{Alignment, BufferMut};

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = RangeCache::new(1 << 20, oracle.metadata());
    let path: Arc<str> = Arc::from("tenant/spans/segment-adopt.vortex");
    let tenant_id = DataTenantId::new_v7();
    let object = ObjectIdentity::from_path(path.as_ref(), None);

    assert_zero_copy_segment_adoption_cases(&cache, &oracle, &path, tenant_id, object, idle);
    assert_single_copy_segment_fallback_cases(&cache, &oracle, &path, tenant_id, object);

    // 7. Admission refusal under memory pressure performs 0 copies and leaks 0 bytes.
    let managed = oracle
        .snapshot()
        .expect("snapshot")
        .plan
        .managed_memory_bytes;
    let fill = oracle
        .metadata()
        .try_reserve_metadata(managed.saturating_sub(used()).saturating_sub(256))
        .expect("fill ledger to force refusal");
    let mut refused_raw = BufferMut::<u8>::with_capacity_aligned(1_024, Alignment::new(64));
    refused_raw.extend_from_slice(&[0x66_u8; 1_024]);
    cache.put_segment_buffer_arc(&path, 7, refused_raw.freeze());
    assert!(cache.peek_segment_arc(&path, 7).is_none());
    cache.put_segment_buffer_with_alignment(
        &path,
        8,
        ByteBuffer::copy_from(vec![0x77_u8; 512]),
        64,
    );
    assert!(cache.peek_segment_arc(&path, 8).is_none());
    assert_eq!(cache.aligned_copy_count(), 3);
    drop(fill);

    // 8. Cancellation / drop settles reservations cleanly; clear returns to idle.
    let before_cancel = used();
    let mut cancel_raw = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
    let cancel_cap = cancel_raw.capacity();
    cancel_raw.extend_from_slice(&[0x88_u8; 2_048]);
    let cancelled = cache.prepare_segment_read(cancel_raw.freeze());
    assert_eq!(used(), before_cancel + cancel_cap);
    drop(cancelled);
    assert_eq!(used(), before_cancel);

    cache.clear_for_test();
    assert_eq!(cache.total_bytes(), 0);
    assert_eq!(used(), idle);
}

/// Exercises rows 3, 4, 5, and 7 of the range-cache ownership table
/// (misaligned, excess capacity, incompatible owner, oversized, and
/// reservation refusal) on `cache`.
fn assert_range_cache_copy_and_refusal_rows(
    cache: &RangeCache,
    other_cache: &RangeCache,
    oracle: &crate::resources::OracleResources,
    path: &Arc<str>,
    path_hash: [u8; 32],
) {
    use vortex::buffer::{Alignment, BufferMut};

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };

    // Row 3: Misaligned backing -> 1 aligned copy.
    let mut raw3 = BufferMut::<u8>::with_capacity_aligned(1_024, Alignment::new(64));
    raw3.extend_from_slice(&[0xC3_u8; 1_024]);
    let misaligned = raw3.freeze().slice_unaligned(3..515);
    assert_ne!(misaligned.as_ptr().align_offset(64), 0);
    cache.put_segment_buffer_with_alignment(path, 3, misaligned.clone(), 64);
    assert_eq!(cache.aligned_copy_count(), 1);
    let (hit3, align3, _) = cache.get_segment_arc(path, 3).expect("seg 3");
    assert_ne!(hit3.as_ptr(), misaligned.as_ptr());
    assert_eq!(align3, 64);
    assert_eq!(hit3.as_ptr().align_offset(64), 0);
    assert_eq!(hit3.as_ref(), misaligned.as_slice());
    drop(hit3);

    // Row 4: Excess backing capacity (> 2 * len) -> 1 copy.
    let mut excess_raw = BufferMut::<u8>::with_capacity_aligned(4_096, Alignment::new(64));
    excess_raw.extend_from_slice(&[0xD4_u8; 256]);
    let excess_buf = excess_raw.freeze();
    let excess_ptr = excess_buf.as_ptr();
    cache.put_segment_buffer_arc(path, 4, excess_buf);
    assert_eq!(cache.aligned_copy_count(), 2);
    let (hit4, _, _) = cache.get_segment_arc(path, 4).expect("seg 4");
    assert_ne!(hit4.as_ptr(), excess_ptr);
    assert_eq!(hit4.as_ref(), &[0xD4_u8; 256]);
    drop(hit4);

    // Row 5: Incompatible charged owner -> 1 justified copy without pinning foreign charge.
    let mut foreign_raw = BufferMut::<u8>::with_capacity_aligned(1_024, Alignment::new(64));
    let foreign_cap = foreign_raw.capacity();
    foreign_raw.extend_from_slice(&[0xE5_u8; 1_024]);
    let foreign_staged = other_cache.prepare_segment_read(foreign_raw.freeze());
    let foreign_ptr = foreign_staged.as_ptr();
    let foreign_wrapped = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            foreign_staged,
            StorageOrigin {
                path_hash,
                file_offset: 8_192,
                base_ptr: foreign_ptr.addr(),
                base_len: 1_024,
            },
        ),
        Alignment::new(64),
    );
    let used_with_foreign = used();
    cache.put_segment_buffer_arc(path, 5, foreign_wrapped);
    assert_eq!(cache.aligned_copy_count(), 3);
    let (hit5, align5, _) = cache.get_segment_arc(path, 5).expect("seg 5");
    assert_ne!(hit5.as_ptr(), foreign_ptr);
    assert_eq!(align5, 64);
    assert_eq!(hit5.as_ref(), &[0xE5_u8; 1_024]);
    assert!(
        used()
            <= used_with_foreign
                .saturating_sub(foreign_cap)
                .saturating_add(1_088)
    );
    drop(hit5);

    // Row 7: Entry too large and reservation refusal -> 0 speculative copies, no insertion.
    cache.put_segment_buffer_arc(path, 6, ByteBuffer::copy_from(vec![0xF6_u8; 20 * 1024]));
    assert!(cache.peek_segment_arc(path, 6).is_none());
    let managed = oracle.snapshot().expect("snap").plan.managed_memory_bytes;
    let fill = oracle
        .metadata()
        .try_reserve_metadata(managed.saturating_sub(used()).saturating_sub(128))
        .expect("fill ledger");
    cache.put_segment_buffer_with_alignment(
        path,
        7,
        ByteBuffer::copy_from(vec![0x77_u8; 1_024]),
        64,
    );
    assert!(cache.peek_segment_arc(path, 7).is_none());
    assert_eq!(cache.aligned_copy_count(), 3);
    drop(fill);
}

/// Verifies the full 7-row range-cache segment ownership decision table on
/// production segment insertion/read paths (`prepare_segment_read`,
/// `put_segment_buffer_arc`, `put_segment_buffer_with_alignment`,
/// `get_segment_arc`), capturing original addresses before staging, testing
/// incompatible cross-cache ownership, capacity-pressure LRU eviction,
/// explicit clear, cancellation, duplicate insertion, multiple held
/// borrowers, and asserting final process-charge settlement AFTER cache
/// destruction.
///
/// # Panics
///
/// Panics if pointer adoption, copy budget, alignment, cross-cache owner
/// isolation, borrower charge retention, or post-destruction settlement fail.
pub(super) fn g4_range_cache_aligned_adoption_and_copy_budget() {
    use vortex::buffer::{Alignment, BufferMut};

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = RangeCache::new(16 * 1024, oracle.metadata());
    let other_cache = RangeCache::new(16 * 1024, oracle.metadata());
    let path: Arc<str> = Arc::from("tenant/g4_range_cache_adoption.vortex");
    let path_hash = *blake3::hash(path.as_bytes()).as_bytes();

    // Row 1: Unique, admissible, aligned backing -> adopt original address, 0 copies.
    let mut raw1 = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
    let cap1 = raw1.capacity();
    raw1.extend_from_slice(&[0xA1_u8; 2_048]);
    let buf1 = raw1.freeze();
    let ptr1 = buf1.as_ptr();
    cache.put_segment_buffer_arc(&path, 1, buf1);
    assert_eq!(cache.aligned_copy_count(), 0);
    let (hit1, align1, _) = cache.get_segment_arc(&path, 1).expect("seg 1");
    assert_eq!(hit1.as_ptr(), ptr1);
    assert_eq!(align1, 64);
    assert_eq!(hit1.as_ref(), &[0xA1_u8; 2_048]);
    assert_eq!(used(), idle + cap1);

    // Row 2 & Row 6: Staged same-owner adoption (zero copies) + duplicate no-op.
    let mut raw2 = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
    let cap2 = raw2.capacity();
    raw2.extend_from_slice(&[0xB2_u8; 2_048]);
    let pre_stage2 = raw2.freeze();
    let orig_ptr2 = pre_stage2.as_ptr();
    let staged2 = cache.prepare_segment_read(pre_stage2);
    let tagged2 = ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_byte_buffer(
            staged2,
            StorageOrigin {
                path_hash,
                file_offset: 4_096,
                base_ptr: orig_ptr2.addr(),
                base_len: 2_048,
            },
        ),
        Alignment::new(64),
    );
    cache.put_segment_buffer_arc(&path, 2, tagged2.clone());
    cache.put_segment_buffer_arc(&path, 2, tagged2);
    assert_eq!(cache.aligned_copy_count(), 0);
    let (hit2a, align2, origin2) = cache.get_segment_arc(&path, 2).expect("seg 2a");
    let (hit2b, _, _) = cache.get_segment_arc(&path, 2).expect("seg 2b");
    assert_eq!(hit2a.as_ptr(), orig_ptr2);
    assert_eq!(hit2b.as_ptr(), orig_ptr2);
    assert_eq!(align2, 64);
    assert_eq!(origin2, Some((path_hash, 4_096)));
    assert_eq!(used(), idle + cap1 + cap2);

    assert_range_cache_copy_and_refusal_rows(&cache, &other_cache, &oracle, &path, path_hash);

    // Genuine capacity-pressure LRU eviction + cancellation + clear + cache destruction.
    for seg_id in 20..26_u32 {
        let mut filler = BufferMut::<u8>::with_capacity_aligned(4_096, Alignment::new(64));
        filler.extend_from_slice(&[u8::try_from(seg_id).expect("u8"); 4_096]);
        cache.put_segment_buffer_arc(&path, seg_id, filler.freeze());
    }
    assert!(cache.peek_segment_arc(&path, 1).is_none());
    assert!(cache.total_bytes() <= 16 * 1024);
    assert!(used() >= idle + cache.total_bytes() + cap1 + cap2);

    let before_cancel = used();
    let mut cancel_raw = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
    cancel_raw.extend_from_slice(&[0x99_u8; 2_048]);
    let cancelled = cache.prepare_segment_read(cancel_raw.freeze());
    assert!(used() > before_cancel);
    drop(cancelled);
    assert_eq!(used(), before_cancel);

    cache.clear_for_test();
    assert_eq!(cache.total_bytes(), 0);
    assert_eq!(used(), idle + cap1 + cap2);
    drop(hit2a);
    assert_eq!(used(), idle + cap1 + cap2);
    drop(hit2b);
    assert_eq!(used(), idle + cap1);
    drop(hit1);
    drop(cache);
    drop(other_cache);
    assert_eq!(used(), idle);
}
