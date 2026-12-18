use super::*;
use crate::storage::file_cache::extract_retained_flat_dict_any;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use std::sync::atomic::{AtomicUsize, Ordering};
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::{IntoArray as _, VortexSessionExecute as _};
use vortex::encodings::pco::Pco;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, FrontCodedDictCache as _};
use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
use vortex_onpair::{OnPair, OnPairArrayExt as _, OnPairArraySlotsExt as _};

/// Test memory pool delegating admission to [`GreedyMemoryPool`] while
/// tracking peak reserved bytes for staging admission assertions.
#[derive(Debug)]
struct TrackingMemoryPool {
    /// Underlying greedy memory pool enforcing the configured byte limit.
    inner: GreedyMemoryPool,
    /// Highest simultaneously reserved byte count observed on this pool.
    peak: AtomicUsize,
}

impl TrackingMemoryPool {
    /// Creates a new [`TrackingMemoryPool`] with ceiling `limit` bytes.
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: GreedyMemoryPool::new(limit),
            peak: AtomicUsize::new(0),
        })
    }

    /// Returns the peak simultaneously reserved byte count observed so far.
    fn peak(&self) -> usize {
        self.peak.load(Ordering::Acquire)
    }
}

impl fmt::Display for TrackingMemoryPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TrackingMemoryPool({})", self.inner)
    }
}

impl MemoryPool for TrackingMemoryPool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.peak.fetch_max(self.inner.reserved(), Ordering::AcqRel);
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(
        &self,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> datafusion::common::Result<()> {
        self.inner.try_grow(reservation, additional)?;
        self.peak.fetch_max(self.inner.reserved(), Ordering::AcqRel);
        Ok(())
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
}

/// Encodes `values` into a front-coded `VarBinViewArray` matching Vortex's
/// 32-entry restart-block wire format for UTF-8 or binary dictionaries.
fn encode_front_coded_bytes(values: &[Option<&[u8]>], is_binary: bool) -> vortex::array::ArrayRef {
    let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(values.len());
    let mut prev: &[u8] = b"";
    for (idx, val) in values.iter().enumerate() {
        let Some(cur) = val else {
            encoded.push(None);
            prev = b"";
            continue;
        };
        if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.push(Some((*cur).to_vec()));
        } else {
            let shared = prev
                .iter()
                .zip(cur.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let mut entry = Vec::with_capacity(5 + cur.len() - shared);
            let mut rem = shared;
            loop {
                let mut byte = u8::try_from(rem & 0x7f).expect("7-bit varint chunk");
                rem >>= 7;
                if rem != 0 {
                    byte |= 0x80;
                }
                entry.push(byte);
                if rem == 0 {
                    break;
                }
            }
            entry.extend_from_slice(&cur[shared..]);
            encoded.push(Some(entry));
        }
        prev = cur;
    }
    if is_binary {
        VarBinViewArray::from_iter_nullable_bin(encoded.iter().map(|opt| opt.as_deref()))
            .into_array()
    } else {
        VarBinViewArray::from_iter_nullable_str(encoded.iter().map(|opt| {
            opt.as_deref()
                .map(|b| std::str::from_utf8(b).expect("valid utf-8 front-coded entry"))
        }))
        .into_array()
    }
}

/// Generates a deterministic multi-block UTF-8 dictionary covering empty
/// strings, long shared prefixes, multi-byte UTF-8, and optional NULLs.
fn sample_entries(count: usize, nullable: bool) -> Vec<Option<String>> {
    (0..count)
        .map(|i| {
            if nullable && (i == 0 || i % 19 == 3) {
                None
            } else if i == 7 {
                Some(String::new())
            } else if i % 11 == 0 {
                Some(format!(
                    "https://www.google.com/search?q=onpair-item-{i:04}&lang=en"
                ))
            } else if i % 13 == 0 {
                Some(format!(
                    "https://shop.example.ru/catalog/Пуховички-{i:04}-🚀"
                ))
            } else {
                Some(format!(
                    "https://news.example.org/article/segment-prefix-{i:04}/index.html"
                ))
            }
        })
        .collect()
}

/// Serializes `leaf` into a flat Vortex buffer tagged with
/// [`SegmentIdentity`] and scans back the single `OnPair` chunk.
async fn serialize_and_scan_tagged_onpair(
    session: &VortexSession,
    leaf: &vortex::array::ArrayRef,
    path_str: &'static str,
    seg_id: u32,
) -> vortex::array::ArrayRef {
    use futures_util::TryStreamExt as _;

    let mut buf = Vec::new();
    session
        .write_options()
        .with_strategy(Arc::new(FlatLayoutStrategy::default()))
        .write(&mut buf, leaf.to_array_stream())
        .await
        .expect("serialize OnPair front-coded leaf");
    let tagged = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(buf),
        SegmentIdentity {
            tenant_id: crate::test_support::tenant(),
            object: ObjectIdentity::from_path(path_str, None),
            segment_id: seg_id,
        },
        *blake3::hash(path_str.as_bytes()).as_bytes(),
    );
    let opened = session
        .open_options()
        .open_buffer(tagged)
        .expect("open tagged OnPair leaf");
    let mut stream = opened
        .scan()
        .expect("scan tagged OnPair leaf")
        .into_array_stream()
        .expect("array stream");
    let persisted = stream
        .try_next()
        .await
        .expect("next chunk")
        .expect("non-empty chunk");
    assert!(
        persisted.as_opt::<OnPair>().is_some(),
        "persisted leaf must remain OnPair-encoded"
    );
    assert!(
        extract_segment_identity_from_array(&persisted).is_some(),
        "persisted OnPair leaf must carry SegmentIdentity"
    );
    persisted
}

/// Compresses a front-coded dictionary with `OnPair` and optionally wraps
/// its integer slot children (`codes`, `codes_offsets`,
/// `uncompressed_lengths`) in `Pco`, then persists and scans it back from
/// a segment-tagged Vortex buffer so production [`FrontCodedDictCache`]
/// cold-miss admission runs end-to-end.
async fn persist_tagged_onpair_front_coded(
    session: &VortexSession,
    values: &[Option<&[u8]>],
    is_binary: bool,
    pco_children: bool,
    path_str: &'static str,
    seg_id: u32,
) -> vortex::array::ArrayRef {
    let mut build_ctx = session.create_execution_ctx();
    let fc_arr = encode_front_coded_bytes(values, is_binary);
    let onpair_raw =
        vortex_onpair::onpair_compress(&fc_arr, vortex_onpair::DEFAULT_CONFIG, &mut build_ctx)
            .expect("compress front-coded dict with OnPair");
    let leaf = if pco_children {
        let op = onpair_raw
            .as_opt::<OnPair>()
            .expect("compressed array must be OnPair");
        let codes = op
            .codes()
            .clone()
            .execute::<PrimitiveArray>(&mut build_ctx)
            .expect("codes");
        let offsets = op
            .codes_offsets()
            .clone()
            .execute::<PrimitiveArray>(&mut build_ctx)
            .expect("codes_offsets");
        let lengths = op
            .uncompressed_lengths()
            .clone()
            .execute::<PrimitiveArray>(&mut build_ctx)
            .expect("uncompressed_lengths");
        OnPair::try_new(
            op.dtype().clone(),
            op.dict_bytes_handle().clone(),
            op.dict_offsets().clone(),
            Pco::from_primitive(codes.as_view(), 3, 256, &mut build_ctx)
                .expect("pco codes")
                .into_array(),
            Pco::from_primitive(offsets.as_view(), 3, 256, &mut build_ctx)
                .expect("pco offsets")
                .into_array(),
            Pco::from_primitive(lengths.as_view(), 3, 256, &mut build_ctx)
                .expect("pco lengths")
                .into_array(),
            op.array_validity().clone(),
        )
        .expect("rebuild OnPair with PCO children")
        .into_array()
    } else {
        onpair_raw
    };
    serialize_and_scan_tagged_onpair(session, &leaf, path_str, seg_id).await
}

/// Builds a fresh `(ImmutableFileCache, TrackingMemoryPool, FrontCodedDictCache)`
/// fixture bound to `cancel`.
fn make_cache_fixture(
    file_cache_bytes: usize,
    pool_limit: usize,
    cancel: CancellationToken,
) -> (
    Arc<ImmutableFileCache>,
    Arc<TrackingMemoryPool>,
    FrontCodedDictCache,
) {
    let file_cache = Arc::new(ImmutableFileCache::new(file_cache_bytes, None));
    let pool = TrackingMemoryPool::new(pool_limit);
    let attempt = VortexAttemptContext::new();
    attempt.bind(Some(cancel), Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    let fc_cache = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        attempt,
        Arc::new(RwLock::new(HashMap::new())),
    );
    (file_cache, pool, fc_cache)
}

/// Invokes either the synchronous (`decode_front_coded`) or asynchronous
/// (`decode_front_coded_async`) production entry point on `fc_cache`.
async fn run_dict_cache_decode(
    fc_cache: &FrontCodedDictCache,
    session: &VortexSession,
    persisted: vortex::array::ArrayRef,
    is_async: bool,
) -> VortexResult<vortex::array::ArrayRef> {
    if is_async {
        fc_cache.decode_front_coded_async(persisted, session).await
    } else {
        let mut exec_ctx = session.create_execution_ctx();
        fc_cache.decode_front_coded(persisted, &mut exec_ctx)
    }
}

/// Asserts that `decoded` is backed by a [`RetainedFlatDict`] matching
/// every expected entry and NULL validity slot byte-for-byte.
fn assert_decoded_matches_expected(
    decoded: &vortex::array::ArrayRef,
    expected: &[Option<&[u8]>],
    expect_nullable: bool,
) {
    let retained = extract_retained_flat_dict_any(decoded)
        .expect("decoded dictionary must be backed by RetainedFlatDict");
    assert_eq!(retained.has_nulls(), expect_nullable);
    assert_eq!(decoded.len(), expected.len());
    assert_eq!(retained.flat().offsets.len(), expected.len() + 1);
    for (idx, exp) in expected.iter().enumerate() {
        let code = u32::try_from(idx).expect("u32 code");
        assert_eq!(
            retained.get_bytes(code),
            *exp,
            "entry mismatch at code {idx}"
        );
    }
}

/// Runs a cold-miss + warm-hit pair on either the sync or async production
/// [`FrontCodedDictCache`] entry point and asserts 0 `VarBinView` staging
/// copies, exact decoded parity, and 0 retained pool bytes after drop.
async fn verify_onpair_cold_and_warm(
    session: &VortexSession,
    persisted: &vortex::array::ArrayRef,
    expected: &[Option<&[u8]>],
    nullable: bool,
    is_async: bool,
    path_str: &str,
) {
    let (file_cache, pool, fc_cache) =
        make_cache_fixture(64 << 20, 64 << 20, CancellationToken::new());
    let cold = run_dict_cache_decode(&fc_cache, session, persisted.clone(), is_async)
        .await
        .expect("OnPair cold decode");
    assert_decoded_matches_expected(&cold, expected, nullable);
    assert!(
        pool.peak() > 0,
        "OnPair cold miss must admit staging bytes on execution pool (is_async={is_async})"
    );
    let stats_cold = file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_cold.staged_varbinview_copies, 0,
        "OnPair cold miss must perform 0 VarBinView copies ({path_str}, is_async={is_async})"
    );
    assert_eq!(stats_cold.legacy_dict_fallbacks, 0);
    assert_eq!(stats_cold.prefix_scans, 1);
    assert_eq!(stats_cold.flat_dict_builds, 1);

    let warm = run_dict_cache_decode(&fc_cache, session, persisted.clone(), is_async)
        .await
        .expect("OnPair warm decode");
    assert_decoded_matches_expected(&warm, expected, nullable);
    let stats_warm = file_cache.dict_hot_path_stats();
    assert_eq!(stats_warm.staged_varbinview_copies, 0);
    assert_eq!(stats_warm.flat_dict_builds, 1);
    assert!(stats_warm.flat_dict_hits >= 1);

    drop(warm);
    drop(cold);
    drop(fc_cache);
    drop(file_cache);
    assert_eq!(pool.reserved(), 0, "OnPair pool must settle to 0");
}

/// Asserts that invoking [`FrontCodedDictCache`] under `pool_limit` and
/// `cancel` returns `Err` with 0 `VarBinView` staging copies and 0 leaked
/// pool bytes for both sync and async entry points.
async fn assert_onpair_decode_err_zero_leak(
    session: &VortexSession,
    persisted: &vortex::array::ArrayRef,
    pool_limit: usize,
    pre_cancel: bool,
    label: &str,
) {
    for is_async in [false, true] {
        let cancel = CancellationToken::new();
        if pre_cancel {
            cancel.cancel();
        }
        let (file_cache, pool, fc_cache) = make_cache_fixture(64 << 20, pool_limit, cancel);
        let res = run_dict_cache_decode(&fc_cache, session, persisted.clone(), is_async).await;
        assert!(
            res.is_err(),
            "{label} (is_async={is_async}) must return Err"
        );
        assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
        assert_eq!(
            pool.reserved(),
            0,
            "{label} (is_async={is_async}) must leak 0 bytes"
        );
    }
}

/// Proves that BOTH synchronous (`decode_front_coded`) and asynchronous
/// (`decode_front_coded_async`) production [`FrontCodedDictCache`] entry
/// points decode persisted `OnPair` and `OnPair+PCO` front-coded
/// dictionaries (all-valid and nullable, UTF-8 and binary) directly via
/// [`FrontCodedEncodedSource::ContiguousDecoded`] with zero `VarBinView`
/// staging copies, exact decoded values, warm cache reuse, and exact
/// execution memory-pool settlement.
#[tokio::test]
async fn front_coded_dict_cache_onpair_sync_and_async_skip_varbinview_staging() {
    let session = ORACLE_VORTEX_SESSION.clone();
    let cases = [
        (
            false,
            false,
            false,
            "tenant/onpair_sync_flat.vortex",
            11_u32,
        ),
        (true, false, false, "tenant/onpair_sync_null.vortex", 12_u32),
        (false, false, true, "tenant/onpair_pco_flat.vortex", 13_u32),
        (true, false, true, "tenant/onpair_pco_null.vortex", 14_u32),
        (true, true, true, "tenant/onpair_pco_bin.vortex", 15_u32),
    ];

    for (nullable, is_binary, pco_children, path_str, seg_id) in cases {
        let owned = sample_entries(192, nullable);
        let expected: Vec<Option<&[u8]>> = owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let persisted = persist_tagged_onpair_front_coded(
            &session,
            &expected,
            is_binary,
            pco_children,
            path_str,
            seg_id,
        )
        .await;

        for is_async in [false, true] {
            verify_onpair_cold_and_warm(
                &session, &persisted, &expected, nullable, is_async, path_str,
            )
            .await;
        }
    }
}

/// Verifies that when `ImmutableFileCache` refuses namespace admission for
/// an `OnPair` front-coded dictionary, both sync and async paths reuse the
/// staged `ContiguousDecoded` source with 0 `VarBinView` copies, hold an
/// active execution-pool reservation covering the returned uncached
/// [`FlatDict`]/[`NullableFlatDict`], and settle to 0 bytes on drop.
#[tokio::test]
async fn front_coded_dict_cache_onpair_cache_refusal_charges_and_releases_cleanly() {
    let session = ORACLE_VORTEX_SESSION.clone();
    for nullable in [false, true] {
        let owned = sample_entries(160, nullable);
        let expected: Vec<Option<&[u8]>> = owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let persisted = persist_tagged_onpair_front_coded(
            &session,
            &expected,
            false,
            true,
            if nullable {
                "tenant/onpair_refused_null.vortex"
            } else {
                "tenant/onpair_refused_flat.vortex"
            },
            if nullable { 21 } else { 22 },
        )
        .await;

        // Tiny 1-byte file cache forces `CacheAdmissionOutcome::Refused`.
        for is_async in [false, true] {
            let (file_cache, pool, fc_cache) =
                make_cache_fixture(1, 64 << 20, CancellationToken::new());
            let decoded = run_dict_cache_decode(&fc_cache, &session, persisted.clone(), is_async)
                .await
                .expect("refused OnPair decode");
            assert_decoded_matches_expected(&decoded, &expected, nullable);
            let retained = extract_retained_flat_dict_any(&decoded).expect("retained dict");
            assert!(
                pool.reserved() >= retained.retained_bytes(),
                "uncached OnPair dict must retain execution-pool reservation"
            );
            assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
            assert_eq!(file_cache.dict_hot_path_stats().legacy_dict_fallbacks, 0);
            drop(retained);
            drop(decoded);
            drop(fc_cache);
            drop(file_cache);
            assert_eq!(
                pool.reserved(),
                0,
                "pool must settle to 0 after dropping refused uncached OnPair dict"
            );
        }
    }
}

/// Verifies that OOM (both pre-decode and post-decode reconciliation),
/// cancellation, and corrupt front-coded payloads on `OnPair` dictionaries
/// return errors with 0 `VarBinView` staging copies and 0 leaked memory
/// pool bytes on both sync and async paths.
#[tokio::test]
async fn front_coded_dict_cache_onpair_oom_cancel_and_error_leak_zero_bytes() {
    let session = ORACLE_VORTEX_SESSION.clone();
    let owned = sample_entries(256, true);
    let expected: Vec<Option<&[u8]>> = owned
        .iter()
        .map(|opt| opt.as_deref().map(str::as_bytes))
        .collect();
    let persisted = persist_tagged_onpair_front_coded(
        &session,
        &expected,
        false,
        true,
        "tenant/onpair_error_paths.vortex",
        31,
    )
    .await;

    let op = persisted.as_opt::<OnPair>().expect("OnPair");
    let mut measure_ctx = session.create_execution_ctx();
    let plan = compute_onpair_staging_plan(op, &mut measure_ctx).expect("staging plan");
    let actual_staged = FrontCodedEncodedSource::try_decode_onpair(&persisted, &mut measure_ctx)
        .expect("decode OnPair for sizing")
        .expect("OnPair decoded")
        .staged_bytes();
    assert!(
        plan.pre_decode_bytes >= actual_staged,
        "exact OnPair pre-decode admission ({}) must cover actual staged bytes ({actual_staged})",
        plan.pre_decode_bytes
    );

    // 1. Pre-decode OOM (both tiny pool and pool just below decoded payload).
    assert_onpair_decode_err_zero_leak(&session, &persisted, 16, false, "pre-decode OOM").await;
    assert_onpair_decode_err_zero_leak(
        &session,
        &persisted,
        actual_staged.saturating_sub(16),
        false,
        "pre-decode decoded-size OOM",
    )
    .await;

    // 2. Cancellation before admission settles with 0 leaked bytes.
    assert_onpair_decode_err_zero_leak(&session, &persisted, 64 << 20, true, "cancelled").await;

    // 3. Corrupt front-coded varint inside OnPair fails cleanly with 0 leaks.
    let mut corrupt_entries: Vec<Option<&[u8]>> = vec![Some(b"restart-entry")];
    corrupt_entries.extend(std::iter::repeat_n(Some(&[0xff_u8; 16][..]), 63));
    let corrupt_vbv =
        VarBinViewArray::from_iter_nullable_bin(corrupt_entries.iter().copied()).into_array();
    let mut build_ctx = session.create_execution_ctx();
    let corrupt_onpair =
        vortex_onpair::onpair_compress(&corrupt_vbv, vortex_onpair::DEFAULT_CONFIG, &mut build_ctx)
            .expect("compress corrupt payload with OnPair");
    let corrupt_persisted = serialize_and_scan_tagged_onpair(
        &session,
        &corrupt_onpair,
        "tenant/onpair_corrupt.vortex",
        32,
    )
    .await;
    assert_onpair_decode_err_zero_leak(
        &session,
        &corrupt_persisted,
        64 << 20,
        false,
        "corrupt OnPair front-coded stream",
    )
    .await;
}

/// Verifies that aborting an in-flight async `OnPair` cold-miss decode
/// AFTER staging (`pool.reserved() >= actual_staged`, 0 `VarBinView`
/// copies) drops [`StagedFrontCodedSource`] cleanly and settles
/// `pool.reserved() == 0`.
#[tokio::test]
async fn front_coded_dict_cache_onpair_inflight_abort_releases_staging_reservation() {
    let session = ORACLE_VORTEX_SESSION.clone();
    let owned = sample_entries(192, false);
    let expected: Vec<Option<&[u8]>> = owned
        .iter()
        .map(|opt| opt.as_deref().map(str::as_bytes))
        .collect();
    let persisted = persist_tagged_onpair_front_coded(
        &session,
        &expected,
        false,
        true,
        "tenant/onpair_inflight_abort.vortex",
        41,
    )
    .await;
    let mut measure_ctx = session.create_execution_ctx();
    let actual_staged = FrontCodedEncodedSource::try_decode_onpair(&persisted, &mut measure_ctx)
        .expect("decode OnPair for sizing")
        .expect("OnPair decoded")
        .staged_bytes();

    let (file_cache, pool, fc_cache) =
        make_cache_fixture(64 << 20, 64 << 20, CancellationToken::new());
    let fc_cache = Arc::new(fc_cache);
    let pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&pause)));

    let leader = tokio::spawn({
        let cache = Arc::clone(&fc_cache);
        let arr = persisted.clone();
        let sess = session.clone();
        async move { cache.decode_front_coded_async(arr, &sess).await }
    });
    pause.wait_leader_entered().await;
    assert!(
        pool.reserved() >= actual_staged,
        "live OnPair staging must hold >= {actual_staged} B reserved, got {}",
        pool.reserved()
    );
    assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);

    leader.abort();
    let join_err = leader
        .await
        .expect_err("aborted task must report JoinError");
    assert!(join_err.is_cancelled());
    pause.release();
    file_cache.set_flat_dict_pause(None);
    drop(fc_cache);
    drop(file_cache);
    assert_eq!(
        pool.reserved(),
        0,
        "aborted in-flight OnPair decode must leak 0 bytes"
    );
}

/// Decodes `persisted` through a fresh dictionary cache whose memory pool
/// grants `pool_limit` bytes, synchronously or asynchronously per
/// `is_async`, and asserts it refuses before allocating any of the
/// `decoded_payload_bytes` payload, settling the pool to zero.
///
/// # Panics
///
/// Panics when the decode succeeds, allocates the decoded payload (or, for
/// primitive lengths without `pco_children`, any payload byte), exceeds the
/// pool grant, stages a view copy, or leaves a pool reservation.
async fn assert_refuses_before_payload(
    base_session: &VortexSession,
    persisted: vortex::array::ArrayRef,
    pco_children: bool,
    is_async: bool,
    pool_limit: usize,
    decoded_payload_bytes: usize,
) {
    use vortex::array::memory::{MemorySessionExt as _, RecyclingBufferAllocator};

    let alloc = RecyclingBufferAllocator::new(0);
    let session = base_session
        .clone()
        .with_allocator(alloc.as_allocator_ref());
    let (file_cache, pool, fc_cache) =
        make_cache_fixture(64 << 20, pool_limit, CancellationToken::new());
    let res = run_dict_cache_decode(&fc_cache, &session, persisted, is_async).await;
    assert!(
        res.is_err(),
        "compressible OnPair (pco={pco_children}, is_async={is_async}) must refuse"
    );
    let stats = alloc.stats();
    assert!(
        stats.backing_alloc_bytes < decoded_payload_bytes as u64,
        "refusal must occur before allocating decoded payload ({} B >= {} B, pco={pco_children}, is_async={is_async})",
        stats.backing_alloc_bytes,
        decoded_payload_bytes
    );
    if !pco_children {
        assert_eq!(
            stats.backing_alloc_bytes, 0,
            "primitive lengths refusal must allocate 0 payload bytes"
        );
    }
    assert!(pool.peak() <= pool_limit);
    assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
    assert_eq!(
        pool.reserved(),
        0,
        "refused compressible OnPair decode must settle pool.reserved() to 0"
    );
}

/// Proves that a highly compressible `OnPair` (both plain and `OnPair+PCO`)
/// front-coded dictionary under a memory-pool grant larger than its
/// compressed bytes but smaller than its exact decoded payload bytes
/// refuses **before** `vortex_onpair::decode_contiguous_bytes` allocates
/// the decoded payload buffer and settles `pool.reserved() == 0`.
#[tokio::test]
async fn front_coded_dict_cache_onpair_highly_compressible_refuses_before_payload_alloc() {
    let base_session = ORACLE_VORTEX_SESSION.clone();
    let repeated_tail = concat!(
        "https://cdn.wyrd-verification.example.org/assets/telemetry/",
        "region-us-east-1/service-oracle/shard-primary/segment-block-alpha/",
        "region-us-east-1/service-oracle/shard-primary/segment-block-beta/",
        "region-us-east-1/service-oracle/shard-primary/segment-block-gamma/",
    )
    .repeat(3);
    let owned: Vec<String> = (0..256)
        .map(|i| format!("{i:04}-{repeated_tail}"))
        .collect();
    let expected: Vec<Option<&[u8]>> = owned.iter().map(|s| Some(s.as_bytes())).collect();

    for (pco_children, path_str, seg_id) in [
        (false, "tenant/onpair_compressible_plain.vortex", 51_u32),
        (true, "tenant/onpair_compressible_pco.vortex", 52_u32),
    ] {
        let persisted = persist_tagged_onpair_front_coded(
            &base_session,
            &expected,
            false,
            pco_children,
            path_str,
            seg_id,
        )
        .await;
        let op = persisted.as_opt::<OnPair>().expect("OnPair");
        let compressed_bytes = usize::try_from(persisted.nbytes()).unwrap_or(0);
        let lengths_est = onpair_uncompressed_lengths_staging_bytes(op);
        let mut size_ctx = base_session.create_execution_ctx();
        let plan = compute_onpair_staging_plan(op, &mut size_ctx).expect("staging plan");
        assert!(
            plan.decoded_payload_bytes >= compressed_bytes.saturating_mul(3),
            "fixture must be highly compressible (decoded={}, compressed={compressed_bytes})",
            plan.decoded_payload_bytes
        );

        // Grant strictly more than compressed bytes (and materialized
        // lengths) but strictly less than decoded payload bytes.
        let pool_limit = compressed_bytes
            .saturating_mul(2)
            .max(lengths_est.saturating_add(4096));
        assert!(
            pool_limit > compressed_bytes && pool_limit < plan.decoded_payload_bytes,
            "pool_limit ({pool_limit}) must lie between compressed ({compressed_bytes}) and decoded ({})",
            plan.decoded_payload_bytes
        );

        for is_async in [false, true] {
            let decoded = plan.decoded_payload_bytes;
            let persisted = persisted.clone();
            assert_refuses_before_payload(
                &base_session, persisted, pco_children, is_async, pool_limit, decoded,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn onpair_lengths_decode_skips_varbinview_staging_and_releases_pool() {
    let base_session = oracle_vortex_session();
    let entries: Vec<Option<&[u8]>> = vec![
        Some(b""),
        Some("https://αβ.example/p0".as_bytes()),
        Some("https://αβ.example/p0/long".as_bytes()),
        None,
        Some("é".as_bytes()),
    ];
    let mut expected_bytes: Vec<Option<u64>> = Vec::with_capacity(entries.len());
    let mut expected_chars: Vec<Option<u64>> = Vec::with_capacity(entries.len());
    for val in &entries {
        expected_bytes.push(val.map(|b| u64::try_from(b.len()).expect("u64")));
        expected_chars.push(val.map(|b| {
            u64::try_from(std::str::from_utf8(b).expect("utf8").chars().count()).expect("u64")
        }));
    }
    let persisted = persist_tagged_onpair_front_coded(
        &base_session,
        &entries,
        false,
        false,
        "lens/fc.vortex",
        91,
    )
    .await;
    for (demand, expected) in [
        (
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            &expected_bytes,
        ),
        (
            FrontCodedLengthDemand::CharLengthsAndEmptiness,
            &expected_chars,
        ),
    ] {
        for is_async in [false, true] {
            let (file_cache, pool, fc_cache) =
                make_cache_fixture(16 << 20, 4 << 20, CancellationToken::new());
            fc_cache.dict_slices.write().expect("lock").insert(
                (ObjectIdentity::from_path("lens/fc.vortex", None), 91),
                (701, 0),
            );
            fc_cache.attempt.bind_length_only_cols([(701, demand)]);
            let decoded =
                run_dict_cache_decode(&fc_cache, &base_session, persisted.clone(), is_async)
                    .await
                    .expect("decode lengths");
            assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
            assert_eq!(file_cache.dict_hot_path_stats().flat_dict_builds, 0);
            let cached = crate::oracle::vortex_scan::extract_front_coded_lengths(&decoded)
                .expect("FrontCodedLengthsOwner");
            assert_eq!(cached.len(), entries.len());
            for (i, exp) in expected.iter().enumerate() {
                let valid = cached.validity().is_none_or(|m| m.value(i));
                let got = valid.then(|| match demand {
                    FrontCodedLengthDemand::ByteLengthsAndEmptiness => {
                        u64::from(cached.byte_lengths()[i])
                    }
                    FrontCodedLengthDemand::CharLengthsAndEmptiness => {
                        u64::from(cached.char_lengths()[i])
                    }
                });
                assert_eq!(got, *exp, "mismatch at code {i} ({demand:?})");
            }
            drop((decoded, cached));
            drop((fc_cache, file_cache));
            assert_eq!(pool.reserved(), 0, "pool must settle to 0");
        }
    }
}
