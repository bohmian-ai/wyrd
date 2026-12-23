// Included into `fused/grouped_exec/tests.rs`: end-to-end tests for lexical
// order preservation in encoded derived aggregation (`CountWalk`).

/// Shared test session state pairing a `CountWalkScanShared` with the
/// `deferred_front_coded_fixture` Vortex session and buffers.
struct EncodedExtremaFixture {
    shared: Arc<super::CountWalkScanShared>,
    ctx: vortex::array::ExecutionCtx,
    raws: Vec<vortex::array::ArrayRef>,
    t1_buf: Vec<u64>,
    cw_buf: Vec<u64>,
}

/// Builds a [`EncodedExtremaFixture`] over `dicts` using the shared
/// [`crate::vortex_scan::deferred_front_coded_fixture`] encoder.
fn open_extrema_fixture(
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<CancellationToken>,
    dicts: &[(&[Option<&str>], &str)],
) -> EncodedExtremaFixture {
    use vortex::array::VortexSessionExecute as _;

    let (session, raws) =
        crate::vortex_scan::deferred_front_coded_fixture(dicts, pool).expect("fc fixture");
    let (mut shared, t1_buf, cw_buf) = make_q28_cw_worker_parts(pool, None);
    Arc::get_mut(&mut shared).expect("unique shared").cancel = cancel;
    let ctx = session.create_execution_ctx();
    EncodedExtremaFixture {
        shared,
        ctx,
        raws,
        t1_buf,
        cw_buf,
    }
}

/// Builds two strictly byte-sorted 96-entry (3 restart-block) dictionaries
/// where `d1`'s global `MIN` for `alpha.example` sits at a strictly larger
/// code index than `d0`'s losing candidate.
fn sorted_encoded_extrema_dicts() -> (Vec<String>, Vec<String>) {
    let mut d0: Vec<String> = (0..96)
        .map(|i| format!("https://p{i:03}.example/r{i:03}"))
        .collect();
    d0[0] = String::new();
    d0[1] = "http://alpha.example/z".to_owned();
    d0[2] = "http://www.alpha.example/y".to_owned();
    d0[3] = "https://alpha.example/x\n".to_owned();
    d0.sort();

    let mut d1: Vec<String> = (0..96)
        .map(|i| {
            let prefix = if i < 5 { "http://00" } else { "https://q" };
            format!("{prefix}{i:03}.example/r{i:03}")
        })
        .collect();
    d1[5] = "http://alpha.example/a".to_owned();
    d1[6] = "plain-unmatched".to_owned();
    d1.sort();
    let d0_code = d0
        .iter()
        .position(|s| s == "http://alpha.example/z")
        .expect("d0 min");
    let d1_code = d1
        .iter()
        .position(|s| s == "http://alpha.example/a")
        .expect("d1 min");
    assert!(
        d1_code > d0_code,
        "d1 winning code must exceed d0 losing code"
    );
    (d0, d1)
}

/// Strictly byte-sorted 3-restart-block dictionaries stay encoded with
/// `is_sorted = true` inside `retain_dict_entry`, resolve zero restart blocks
/// during the warm local fold, handle newline-tail and unmatched inputs
/// verbatim, and merge exact cross-part original `MIN(referer)`.
#[test]
fn encoded_extrema_sorted_stays_encoded_and_merges_cross_part_min() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (d0, d1) = sorted_encoded_extrema_dicts();
    let o0: Vec<Option<&str>> = d0.iter().map(|s| Some(s.as_str())).collect();
    let o1: Vec<Option<&str>> = d1.iter().map(|s| Some(s.as_str())).collect();
    let mut f = open_extrema_fixture(&pool, None, &[(&o0, "d0.vortex"), (&o1, "d1.vortex")]);
    let mut w = open_cw_test_worker(&f.shared, &mut f.t1_buf, &mut f.cw_buf, &pool);
    w.ctx = f.ctx;

    let (k0, e0) = w
        .retain_dict_entry(&f.raws[0])
        .expect("d0")
        .expect("some d0");
    let (k1, e1) = w
        .retain_dict_entry(&f.raws[1])
        .expect("d1")
        .expect("some d1");
    assert!(e0.is_sorted && e1.is_sorted);
    let fp0 = match &e0.dict_slice {
        DictValuesSlice::FrontCodedFingerprints(fp) => Arc::clone(fp),
        _ => panic!("sorted dict must stay FrontCodedFingerprints"),
    };
    assert!(matches!(
        &e1.dict_slice,
        DictValuesSlice::FrontCodedFingerprints(_)
    ));
    assert!(fp0.is_strictly_byte_sorted());

    let pred = f.shared.spec.vortex_source.predicate();
    let codes = |d: &[String], needle: &[&str], weight: u64| -> Vec<(u32, u64)> {
        d.iter()
            .enumerate()
            .filter(|(_, s)| needle.iter().any(|n| s.contains(n)))
            .map(|(i, _)| (u32::try_from(i).expect("u32"), weight))
            .collect()
    };
    let c0 = codes(&d0, &["alpha.example"], 2);
    let c1 = codes(&d1, &["alpha.example", "plain-unmatched"], 3);
    let mut e0_warm = e0.clone();
    e0_warm.drains_done = 1;
    w.flush_borrowed_live_code_chunk(k0, &e0_warm, &c0, pred, true)
        .expect("warm r1");
    fp0.reset_resolve_block_calls();
    w.flush_borrowed_live_code_chunk(k0, &e0_warm, &c0, pred, true)
        .expect("warm r2");
    assert_eq!(fp0.resolve_block_calls(), 0);
    w.flush_active_borrowed().expect("flush d0");
    w.flush_borrowed_live_code_chunk(k1, &e1, &c1, pred, true)
        .expect("d1");
    w.flush_active_borrowed().expect("flush d1");

    let map = merge_q28_worker_batches(w, &f.shared, &pool);
    assert_eq!(
        map.get("alpha.example").map(|g| (g.1, g.2.as_str())),
        Some((11, "http://alpha.example/a")),
        "cross-part merge must compare original bytes, not local codes"
    );
    assert_eq!(
        map.get("https://alpha.example/x\n")
            .map(|g| (g.1, g.2.as_str())),
        Some((4, "https://alpha.example/x\n"))
    );
    assert_eq!(
        map.get("plain-unmatched").map(|g| (g.1, g.2.as_str())),
        Some((3, "plain-unmatched"))
    );
    drop((e0, e1, fp0, e0_warm, f.raws, f.shared));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies a restart-boundary-only inversion expands out of
/// fingerprint-only inside `retain_dict_entry` and yields exact `MIN`, and
/// that an undecoded-raw binary entry returns `CountWalkFallback` without
/// mutating `seen_dicts` or `local_parts`.
#[test]
fn encoded_extrema_unsorted_fallback_and_undecoded_raw_guard() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut strs: Vec<String> = (0..64)
        .map(|i| {
            format!(
                "{}{i:03}.example/r",
                if i < 31 { "http://00" } else { "https://z" }
            )
        })
        .collect();
    strs[31] = "https://alpha.example/z".to_owned();
    strs[32] = "http://alpha.example/a".to_owned();
    let opts: Vec<Option<&str>> = strs.iter().map(|s| Some(s.as_str())).collect();
    let mut f = open_extrema_fixture(&pool, None, &[(&opts, "unsorted.vortex")]);
    let mut w = open_cw_test_worker(&f.shared, &mut f.t1_buf, &mut f.cw_buf, &pool);
    w.ctx = f.ctx;
    let (k, e) = w
        .retain_dict_entry(&f.raws[0])
        .expect("unsorted")
        .expect("some");
    assert!(!e.is_sorted);
    assert!(!matches!(
        &e.dict_slice,
        DictValuesSlice::FrontCodedFingerprints(_)
    ));
    let pred = f.shared.spec.vortex_source.predicate();
    w.flush_borrowed_live_code_chunk(k, &e, &[(31, 1), (32, 1)], pred, true)
        .expect("flush");
    w.flush_active_borrowed().expect("flush active");
    let map = merge_q28_worker_batches(w, &f.shared, &pool);
    assert_eq!(
        map.get("alpha.example").map(|g| (g.1, g.2.as_str())),
        Some((2, "http://alpha.example/a"))
    );
    drop((e, f.raws, f.shared));
    assert_eq!(pool.reserved(), 0);

    // Undecoded binary raw entry with no FrontCodedDictCache session must
    // return CountWalkFallback and leave worker state untouched.
    let (mut shared2, mut t1_b2, mut cw_b2) = make_q28_cw_worker_parts(&pool, None);
    Arc::get_mut(&mut shared2).expect("unique").cancel = None;
    let mut w2 = open_cw_test_worker(&shared2, &mut t1_b2, &mut cw_b2, &pool);
    let raw_bin = vortex::array::IntoArray::into_array(
        vortex::array::arrays::VarBinViewArray::from_iter_bin([b"a".as_slice(), b"b".as_slice()]),
    );
    let fp = Arc::new(
        crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[1, 1], [2, 2]].into_boxed_slice(),
                validity: None,
            },
            raw_bin,
        ),
    );
    let wrapped = crate::vortex_scan::varbinview_from_front_coded_fingerprints_emptiness_for_test(
        &fp,
        vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
        &crate::vortex_scan::VortexAttemptContext::new(),
    )
    .expect("wrap");
    let err = w2
        .retain_dict_entry(&wrapped)
        .err()
        .expect("undecoded raw must decline");
    assert!(
        matches!(err, DataFusionError::External(ref e) if e.is::<super::CountWalkFallback>()),
        "expected CountWalkFallback, got {err}"
    );
    assert!(w2.seen_dicts.is_empty() && w2.local_parts.is_empty());
    drop(w2);
    drop(shared2);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies cancellation before opening a dictionary and tight-pool refusal
/// during unsorted fallback expansion leave `seen_dicts` / `local_parts` empty
/// and release all reserved bytes.
#[test]
fn encoded_extrema_tight_pool_and_cancellation_leave_state_clean() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = CancellationToken::new();
    let mut f = open_extrema_fixture(
        &pool,
        Some(cancel.clone()),
        &[(&[Some("https://a.example/1")], "cancel.vortex")],
    );
    let mut w = open_cw_test_worker(&f.shared, &mut f.t1_buf, &mut f.cw_buf, &pool);
    w.ctx = f.ctx;
    cancel.cancel();
    assert!(w.retain_dict_entry(&f.raws[0]).is_err());
    assert!(w.seen_dicts.is_empty() && w.local_parts.is_empty());
    drop(w);
    drop((f.raws, f.shared));
    assert_eq!(pool.reserved(), 0);

    // Build a 4,096-entry unsorted dict via the shared encoder, then rebind it
    // under a 0-budget file cache so fallback expansion hits `tiny_pool` (256 KiB).
    let big: Vec<String> = (0..4_096)
        .rev()
        .map(|i| format!("https://long-subdomain-{i:06}.example/path/{i:06}/padding-bytes"))
        .collect();
    let big_opts: Vec<Option<&str>> = big.iter().map(|s| Some(s.as_str())).collect();
    let (_s, mut raws) =
        crate::vortex_scan::deferred_front_coded_fixture(&[(&big_opts, "big.vortex")], &pool)
            .expect("big");
    let big_raw = raws.pop().expect("big raw");
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 10));
    let fc_zero = Arc::new(crate::storage::file_cache::ImmutableFileCache::new(0, None));
    let attempt = crate::vortex_scan::VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&tiny_pool)));
    attempt.bind_hash_only_cols([7]);
    let mut map = HashMap::new();
    map.insert(
        (
            crate::storage::file_cache::ObjectIdentity::from_path("big.vortex", None),
            1_u32,
        ),
        (7_u32, 0_u32),
    );
    let fc = Arc::new(crate::vortex_scan::FrontCodedDictCache::new(
        Arc::clone(&fc_zero),
        attempt,
        Arc::new(std::sync::RwLock::new(map)),
    ));
    let sess = crate::vortex_scan::with_session_front_coded_cache_for_test(
        crate::vortex_scan::oracle_vortex_session().fork(),
        Arc::clone(&fc),
    );
    let mut ctx2 = vortex::array::VortexSessionExecute::create_execution_ctx(&sess);
    let _ = vortex::layout::layouts::dict::FrontCodedDictCache::decode_front_coded(
        fc.as_ref(),
        big_raw.clone(),
        &mut ctx2,
    )
    .expect("hook");
    let (shared2, mut t1_b2, mut cw_b2) = make_q28_cw_worker_parts(&tiny_pool, None);
    let mut w2 = open_cw_test_worker(&shared2, &mut t1_b2, &mut cw_b2, &tiny_pool);
    w2.ctx = ctx2;
    let err = w2
        .retain_dict_entry(&big_raw)
        .err()
        .expect("tight pool must refuse expansion");
    assert_eq!(fc_zero.dict_hot_path_stats().fingerprint_only_builds, 1);
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_))
            || err.to_string().contains("memory pool exhausted"),
        "unexpected err: {err}"
    );
    assert!(w2.seen_dicts.is_empty() && w2.local_parts.is_empty());
    drop(w2);
    drop((err, sess, fc, fc_zero, big_raw, shared2));
    assert_eq!(tiny_pool.reserved(), 0);
}
