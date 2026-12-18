/// Builds a nullable `dict_len`-entry dictionary whose entry `1` is `NULL`.
fn nullable_fl_dict(dict_len: u32) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::dtype::{DType, Nullability};

    let entries = (0..dict_len).map(|i| (i != 1).then(|| format!("v{i}")));
    VarBinViewArray::from_iter(entries, DType::Utf8(Nullability::Nullable)).into_array()
}

/// Consumes one claim of `u64` `codes` under row `mask` over
/// [`nullable_fl_dict`]`(dict_len)` on a compact 4-word `COUNT(*)` worker and
/// returns its NULL credit and whether it routed Front (a part stays bound
/// in `FrontLight`), or the claim's error text.
///
/// # Panics
///
/// Panics if the worker cannot open or the claim is declined.
fn fl_compact_claim(dict_len: u32, codes: Vec<u64>, mask: Vec<bool>) -> Result<(u64, bool), String> {
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (spec, lay, shared) = make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let validity = Validity::Array(BoolArray::from_iter(mask).into_array());
    let codes = PrimitiveArray::from_iter(codes).into_array();
    let claimed = w.try_consume_single_dict_leaf(&nullable_fl_dict(dict_len), codes, &[validity]);
    let claimed = claimed.map_err(|e| e.to_string())?;
    assert!(claimed, "claim declined");
    Ok((w.null_rows, w.front.bound_counted_rows_mut().is_some()))
}

/// Front and Direct reject a live out-of-domain code identically instead of
/// Front silently crediting it as `NULL`, and a live `u64` code past
/// `u32::MAX` still overflows on both routes.
///
/// # Panics
///
/// Panics if either route accepts a malformed live code.
#[test]
fn front_and_direct_reject_live_malformed_codes_identically() {
    for (dict_len, rows, front) in [(4_u32, 2_048_usize, true), (131_072, 16, false)] {
        let mask: Vec<bool> = (0..rows).map(|i| i % 3 != 0).collect();
        let valid: Vec<u64> = (0..rows as u64).map(|i| i % 4).collect();
        assert_eq!(fl_compact_claim(dict_len, valid.clone(), mask.clone()).map(|r| r.1), Ok(front));
        for (bad, want) in [(u64::from(dict_len), "exceeds dict_len"), (u64::MAX, "overflows u32")] {
            let mut codes = valid.clone();
            codes[1] = bad;
            let err = fl_compact_claim(dict_len, codes, mask.clone()).expect_err("live malformed code");
            assert!(err.contains(want), "front={front}: {err}");
        }
    }
}

/// Masked rows never inspect their physical payload on either route: masked
/// out-of-domain and `u64::MAX` payloads, including an all-`NULL` claim, count
/// as row-`NULL` alongside live rows whose dictionary entry is `NULL`.
///
/// # Panics
///
/// Panics if a masked payload errors or a route credits different NULLs.
#[test]
fn masked_malformed_code_payloads_count_null_on_both_routes() {
    for (dict_len, rows, front) in [(4_u32, 2_048_usize, true), (131_072, 16, false)] {
        let mask: Vec<bool> = (0..rows).map(|i| i % 2 == 0).collect();
        let codes: Vec<u64> = (0..rows as u64)
            .map(|i| match i % 4 { 1 => u64::MAX, 3 => u64::from(dict_len), _ => i / 2 % 2 })
            .collect();
        let dict_nulls = codes.iter().zip(&mask).filter(|&(&c, &m)| m && c == 1).count();
        let want = (rows / 2 + dict_nulls) as u64;
        assert_eq!(fl_compact_claim(dict_len, codes, mask), Ok((want, front)));
        let all_null = fl_compact_claim(dict_len, vec![u64::MAX; rows], vec![false; rows]);
        assert_eq!(all_null.map(|r| r.0), Ok(rows as u64));
    }
}

/// The shared `u64` code narrowing zeroes masked and all-`NULL` slots and
/// errors only on a live overflow.
///
/// # Panics
///
/// Panics if narrowing errors on a masked slot or accepts a live overflow.
#[test]
fn narrow_u64_codes_normalizes_masked_slots_only() {
    use vortex::encodings::fastlanes::TileValidity;

    let mut dst = [7_u32; 3];
    let mask = [true, false, true];
    super::narrow_u64_codes(&[0, u64::MAX, 5], &TileValidity::Mask(&mask), &mut dst).expect("masked");
    assert_eq!(dst, [0, 0, 5]);
    super::narrow_u64_codes(&[u64::MAX; 3], &TileValidity::AllNull, &mut dst).expect("all null");
    assert_eq!(dst, [0; 3]);
    let err = super::narrow_u64_codes(&[0, u64::MAX], &TileValidity::AllValid, &mut dst);
    assert!(err.expect_err("live overflow").to_string().contains("overflows u32"));
}

/// A compact `COUNT(*)` worker credits complete and partial invalid ancestors
/// exactly once to its NULL total and never writes an ancestor-NULL row into
/// `T1`, so merged output holds only the live non-NULL groups.
///
/// # Panics
///
/// Panics if an ancestor-NULL row reaches `T1` or a count differs.
#[test]
fn compact_count_star_keeps_invalid_ancestors_out_of_t1() {
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, DictArray, PrimitiveArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (spec, lay, shared) = make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let codes = PrimitiveArray::from_iter((0..2_048_u32).map(|i| i / 2 % 4)).into_array();
    let leaf = DictArray::try_new(codes, nullable_fl_dict(4)).expect("dict").into_array();
    let spans = vec![vec![(leaf, 0, 2_048, 0)]];
    w.consume_aligned_spans(&spans, 2_048, &Validity::AllInvalid).expect("complete");
    assert_eq!((w.null_rows, w.t1.len(), w.store.total_records()), (2_048, 0, 0));
    let partial = Validity::Array(BoolArray::from_iter((0..2_048).map(|i| i % 2 == 0)).into_array());
    w.consume_aligned_spans(&spans, 2_048, &partial).expect("partial");
    assert_eq!(w.null_rows, 2_048 + 1_024 + 256, "masked rows plus code 1's NULL entry");
    let (mut st, mut t1, parts) = (w.store, w.t1, w.local_parts);
    w.front.finish(&mut t1, &mut st).expect("fl finish");
    let state = t1.suspend();
    drop((w.lane, w.dict_cache, w.part_charge, shared));
    let map = merge_fl_worker_store_to_map((st, state, std::mem::take(&mut t1_buf)), parts, lay, spec, &pool);
    let want: BTreeMap<_, _> = [0, 2, 3].map(|c| (Some(format!("v{c}")), (256, 256))).into();
    assert_eq!(map, want);
}

/// Builds two-entry nullable `VarBinView` dictionaries over one shared views
/// buffer whose out-of-line strings live in data buffers: the same backing
/// all-valid, the same backing with entry `1` `NULL`, and an all-valid copy
/// referencing a distinct data-buffer list.
fn views_sharing_dicts() -> [vortex::array::ArrayRef; 3] {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::{DType, Nullability};

    let base = VarBinViewArray::from_iter_str(["first-out-of-line-entry", "second-out-of-line-entry"]);
    let (views, bufs) = (base.views_handle().clone(), Arc::clone(base.data_buffers()));
    let dtype = DType::Utf8(Nullability::Nullable);
    let mk = |validity, bufs| VarBinViewArray::new_handle(views.clone(), bufs, dtype.clone(), validity).into_array();
    let masked = Validity::Array(BoolArray::from_iter([true, false]).into_array());
    let copied: Arc<[_]> = bufs.iter().cloned().collect();
    [mk(Validity::AllValid, Arc::clone(&bufs)), mk(masked, bufs), mk(Validity::AllValid, copied)]
}

/// `VarBinView` dictionaries sharing one views buffer keep distinct identities
/// when validity or referenced data buffers differ, while one dictionary's
/// pre-decode identity equals its resolved slice identity (the warm-hit key).
///
/// # Panics
///
/// Panics if identities alias or the warm-hit key diverges.
#[test]
fn views_sharing_dictionaries_never_share_identity() {
    use vortex::array::VortexSessionExecute as _;

    let [valid, masked, copied] = views_sharing_dicts();
    let ids = [&valid, &masked, &copied].map(|d| super::dict_values_identity_key(d).1);
    assert!(ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2], "{ids:?}");
    let mut ctx = VortexSession::empty().create_execution_ctx();
    for (dict, id) in [valid, masked, copied].iter().zip(ids) {
        let slice = crate::oracle::fused::dictionary::resolve_dict_values_slice(dict, &mut ctx, None, false);
        assert_eq!(slice.expect("resolve").expect("slice").identity_key(), id);
    }
}

/// One `FrontLight` worker claiming a views-sharing all-valid dictionary and
/// then its masked twin credits the twin's `NULL` entry as `NULL` instead of
/// reusing the first dictionary's cached binding and part.
///
/// # Panics
///
/// Panics if a claim fails or a group or NULL count differs.
#[test]
fn front_claims_over_views_sharing_dictionaries_keep_their_validity() {
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (spec, lay, shared) = make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let [valid, masked, _] = views_sharing_dicts();
    for (seq, dict) in [(1, valid), (2, masked)] {
        w.claim_seq = seq;
        let codes = PrimitiveArray::from_iter((0..2_048_u32).map(|i| i % 2)).into_array();
        assert!(w.try_consume_single_dict_leaf(&dict, codes, &[Validity::NonNullable]).expect("claim"));
    }
    assert_eq!(w.null_rows, 1_024);
    let (mut st, mut t1, parts) = (w.store, w.t1, w.local_parts);
    w.front.finish(&mut t1, &mut st).expect("fl finish");
    let state = t1.suspend();
    drop((w.lane, w.dict_cache, w.part_charge, shared));
    let map = merge_fl_worker_store_to_map((st, state, std::mem::take(&mut t1_buf)), parts, lay, spec, &pool);
    let want = [("first", 2_048), ("second", 1_024)].map(|(k, n)| (Some(format!("{k}-out-of-line-entry")), (n, n)));
    assert_eq!(map, want.into());
}
