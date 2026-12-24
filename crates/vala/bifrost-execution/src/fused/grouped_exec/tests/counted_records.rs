/// A `FrontLight`-counted claim whose flush pushes `T1` past its planned
/// groups switches the compact counted writer to the 4-word bypass writer
/// mid-flush, while duplicate dictionary values and a second dictionary
/// sharing fingerprints merge at their exact count and minimum
/// cross-segment representative, with every reservation settled.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn counted_flush_enters_bypass_with_exact_duplicate_and_cross_segment_groups() {
    use crate::engine::t1::T1Plan;

    let dup_dict = (0..20_000).map(|i| format!("https://ex.test/p/{}", i % 19_000)).collect();
    let shared_dict = (0..1_024)
        .map(|i| if i < 64 { format!("https://ex.test/p/{i}") } else { format!("https://ex.test/q/{i}") })
        .collect();
    let claims = [(0, (0..20_000).collect()), (1, (0..2_048).map(|i| i % 1_024).collect())];
    let plan = T1Plan { groups: 16_385, width: 8, ..T1Plan::default() };
    let (groups, _) = fl_claims_fold(64 << 20, &[dup_dict, shared_dict], &claims, plan, |w| {
        assert!(w.shared.layout.front_plan.is_compact_counted(), "Q33/Q34 layout writes compact records");
        let bound = w.front.bound_counted_rows_mut().copied();
        assert_eq!(bound, Some(2_048), "the second claim counts in FrontLight");
        assert_eq!(w.direct_writes, (0, 0, 0), "no claim streams direct");
        assert!(w.t1.is_bypass() && w.t1.flushes() > 0, "the first flush entered bypass");
    });
    assert_eq!(groups, 19_000 + 960, "duplicates and shared fingerprints merge");
}

/// Native `u32` code tiles the counted route borrows count exactly like the
/// widened `u16` tiles it copies and like the Direct route, over duplicate
/// dictionary values with and without NULL rows, on both the compact and
/// the nullable record layouts.
///
/// # Panics
///
/// Panics if a claim fails or any route's groups or NULL credit differ.
#[test]
fn borrowed_copied_and_direct_code_tiles_count_identically() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let dict = VarBinViewArray::from_iter_str((0..1_024).map(|i| format!("v{}", i % 1_000))).into_array();
    let codes: Vec<u32> = (0..4_096).map(|i| (i * 7) % 1_024).collect();
    let u32s = || PrimitiveArray::from_iter(codes.iter().copied()).into_array();
    let u16s = || PrimitiveArray::from_iter(codes.iter().map(|&c| u16::try_from(c).expect("u16"))).into_array();
    let masked = Validity::Array(BoolArray::from_iter((0..4_096).map(|i| i % 9 != 0)).into_array());
    let layouts = [(vec![DictGroupAggKind::CountStar], true), (vec![DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol], false)];
    for (aggs, compact) in layouts {
        for validity in [Validity::AllValid, masked.clone()] {
            let run = |codes, decline| run_fl_worker_merge(aggs.clone(), (dict.clone(), codes, validity.clone()), compact, decline);
            let borrowed = run(u32s(), false);
            assert_eq!(borrowed.0.keys().flatten().count(), 1_000, "compact={compact}: duplicate values merge");
            assert_eq!(run(u16s(), false), borrowed, "compact={compact}: copied tile");
            assert_eq!(run(u32s(), true), borrowed, "compact={compact}: direct route");
        }
    }
}

/// The counted route borrows a native `u32` tile in place exactly when its
/// window needs no compaction: always for the nullable layout, and for the
/// compact layout only when every row and dictionary entry is valid. Narrow
/// `u16` codes are borrowed at their own width rather than widened.
///
/// # Panics
///
/// Panics if a tile is borrowed when it must be compacted or copied, or
/// copied when it could be borrowed.
#[test]
fn counted_route_borrows_u32_tiles_only_without_compaction() {
    use crate::engine::front_light::DictEntryValidity;
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let (codes, mask) = ([3_u32, 1, 3], [true, false, true]);
    let all = DictEntryValidity::AllValid;
    let bits = DictEntryValidity::Bits(vortex::buffer::BitBuffer::from_iter([true, false, true, true]));
    let borrowed = |kw, validity, dv| {
        let tile = PreparedPrimitiveTile::U32(PrimitiveTile { values: &codes, validity });
        super::borrow_single_tile_codes(kw, tile, dv)
            .map(|(c, v)| (if let super::SingleTileCodes::U32(c) = c { c.as_ptr() } else { std::ptr::null() }, v))
    };
    assert_eq!(borrowed(2, TileValidity::AllValid, &all), Some((codes.as_ptr(), TileValidity::AllValid)));
    let nullable = borrowed(3, TileValidity::Mask(&mask), &bits);
    assert_eq!(nullable, Some((codes.as_ptr(), TileValidity::Mask(&mask))));
    assert_eq!(borrowed(2, TileValidity::Mask(&mask), &all), None, "compact NULL rows compact");
    assert_eq!(borrowed(2, TileValidity::AllValid, &bits), None, "compact NULL entries compact");
    let narrow = PreparedPrimitiveTile::U16(PrimitiveTile { values: &[3_u16], validity: TileValidity::AllValid });
    let narrow = super::borrow_single_tile_codes(3, narrow, &all);
    assert!(matches!(narrow, Some((super::SingleTileCodes::U16([3]), TileValidity::AllValid))), "narrow codes stay narrow");
}

/// Direct-span runs carry across tile boundaries and NULL rows (masked rows
/// and all-NULL tiles never close a run), close only on a different code,
/// and flush exactly once; a NULL dictionary entry's run is credited as NULL
/// and a code past `dict_len` fails when its run is emitted.
///
/// # Errors
///
/// Propagates a run-emission error from any tile but the malformed one.
///
/// # Panics
///
/// Panics if an emitted run, the valid or NULL credit, or the malformed-code
/// error differs.
#[test]
fn direct_code_runs_carry_across_tiles_and_flush_each_run_once() -> datafusion::error::Result<()> {
    use vortex::encodings::fastlanes::TileValidity;

    let fps: Vec<[u64; 2]> = (0..8_u64).map(|c| [c, !c]).collect();
    let mut runs = super::DirectCodeRuns::new(&fps, 8);
    let mut got = Vec::new();
    let mut emit = |code: u32, fp: [u64; 2], rows: u64| {
        got.push((code, fp[0], rows));
        Ok(code != 6)
    };
    runs.feed(&[5, 5, 5], TileValidity::AllValid, &mut emit)?;
    runs.feed(&[5, 4, 7, 7], TileValidity::Mask(&[true, false, true, true]), &mut emit)?;
    runs.feed(&[3], TileValidity::AllNull, &mut emit)?;
    runs.feed(&[7, 6, 6, 2], TileValidity::AllValid, &mut emit)?;
    runs.flush(&mut emit)?;
    runs.flush(&mut emit)?;
    assert_eq!(got, [(5, 5, 4), (7, 7, 3), (6, 6, 2), (2, 2, 1)], "one record per carried run");
    assert_eq!((runs.valid, runs.nulls), (10, 4), "1 masked + 1 all-NULL + 2 NULL-entry rows");
    let mut bad = super::DirectCodeRuns::new(&fps, 4);
    bad.feed(&[4, 4], TileValidity::AllValid, &mut |_, _, _| Ok(true))?;
    let flushed = bad.flush(&mut |_, _, _| Ok(true));
    assert!(matches!(flushed, Err(DataFusionError::Execution(_))), "code past dict_len: {flushed:?}");
    Ok(())
}

/// Direct spans over two dictionaries, on the compact and nullable layouts,
/// write one record per run even where runs cross tile boundaries, keep runs
/// of different codes for one value apart, and never carry a run across the
/// dictionary change: code `9` ends the first span as `v9` and fills the
/// second as `v10`, so a carried run would credit `v10`'s rows to `v9`.
///
/// # Errors
///
/// Propagates worker, claim, `FrontLight`, and `T1` failures.
///
/// # Panics
///
/// Panics if a span routes through `FrontLight`, a count differs, or the
/// record tally differs.
#[test]
fn direct_spans_carry_runs_across_tiles_on_both_record_shapes() -> datafusion::error::Result<()> {
    use crate::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let dict = |shift: u32| VarBinViewArray::from_iter_str((0..65_536).map(|i| format!("v{}", i % 60_000 + shift))).into_array();
    let pattern = [7_u32, 60_007, 7, 60_009, 9];
    let spans = [(dict(0), (0..3_500).map(|i| pattern[i / 700]).collect::<Vec<_>>()), (dict(1), vec![9; 1_500])];
    let mut want = BTreeMap::new();
    for (key, rows) in [("v10", 1_500), ("v7", 2_100), ("v9", 1_400)] {
        want.insert(Some(key.to_owned()), (rows, rows));
    }
    let both = vec![DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol];
    for (aggs, compact) in [(vec![DictGroupAggKind::CountStar], true), (both, false)] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let (spec, lay, shared) = make_fl_worker_test_shared(aggs, compact, &pool);
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
        let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default())?;
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
        for (vals, codes) in &spans {
            w.claim_seq += 1;
            let codes = PrimitiveArray::from_iter(codes.iter().copied()).into_array();
            assert!(w.try_consume_single_dict_leaf(vals, codes, &[Validity::AllValid])?);
        }
        assert_eq!(w.direct_writes.0 + w.direct_writes.1, 6, "compact={compact}: 5 + 1 runs, not 8 + 2 tile runs");
        let (mut st, mut t1, parts) = (w.store, w.t1, w.local_parts);
        w.front.finish(&mut t1, &mut st)?;
        let state = t1.suspend();
        drop((w.lane, w.dict_cache, w.part_charge, shared));
        assert_eq!(merge_fl_worker_store_to_map((st, state, std::mem::take(&mut t1_buf)), parts, lay, spec, &pool), want, "compact={compact}");
    }
    Ok(())
}

/// Cancellation observed between tiles flushes the run carried from earlier
/// tiles exactly once before the cancellation error returns.
///
/// # Errors
///
/// Propagates code-lane preparation and pre-cancellation feed failures.
///
/// # Panics
///
/// Panics if the stream does not fail with cancellation or the carried run
/// is not emitted exactly once.
#[test]
fn direct_stream_flushes_carried_run_before_returning_cancellation() -> datafusion::error::Result<()> {
    use crate::vortex_scan::prepared_lanes::{PreparedLaneStorage, PreparedPrimitiveAny, TILE_ROWS};
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::encodings::fastlanes::TileValidity;

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let codes = PrimitiveArray::from_iter([5_u32; 2_048]).into_array();
    let prep = PreparedPrimitiveAny::try_open(codes, &[Validity::AllValid], &mut ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .ok_or_else(|| DataFusionError::Internal("u32 codes prepare".to_owned()))?;
    let (mut lane, mut scratch) = (PreparedLaneStorage::new(None), [0_u32; TILE_ROWS]);
    let fps: Vec<[u64; 2]> = (0..8_u64).map(|c| [c, !c]).collect();
    let mut runs = super::DirectCodeRuns::new(&fps, 8);
    runs.feed(&[5, 5], TileValidity::AllValid, &mut |_, _, _| Ok(true))?;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let tiles = super::DirectTiles { prep: &prep, start: 0, lane: &mut lane, scratch: &mut scratch, cancel: Some(&cancel) };
    let mut got = Vec::new();
    let streamed = runs.stream(tiles, |code, _, rows| {
        got.push((code, rows));
        Ok(true)
    });
    assert!(matches!(streamed, Err(DataFusionError::Execution(_))), "cancelled: {streamed:?}");
    assert_eq!((got, runs.valid), (vec![(5, 2)], 2), "carried run flushed once");
    Ok(())
}

/// A direct span whose fingerprints collide on the low (partition and
/// bucket) word across unequal values, keeping distinct high words, merges
/// to exactly the groups and counts the counted `FrontLight` route ingests
/// with real fingerprints, on the compact and nullable record layouts, over
/// duplicate dictionary values.
///
/// # Errors
///
/// Propagates worker, binding, code-lane, `FrontLight`, and `T1` failures.
///
/// # Panics
///
/// Panics if a group or count differs from the counted route or the exact
/// per-value counts.
#[test]
fn direct_span_low_word_collisions_between_unequal_keys_match_counted_route() -> datafusion::error::Result<()> {
    use crate::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let dict = VarBinViewArray::from_iter_str((0..1_024).map(|i| format!("v{}", i % 1_000))).into_array();
    let codes: Vec<u32> = (0..4_096).map(|i| (i * 7) % 1_024).collect();
    let code_arr = || PrimitiveArray::from_iter(codes.iter().copied()).into_array();
    let mut want = BTreeMap::new();
    for c in &codes {
        let n = want.entry(Some(format!("v{}", c % 1_000))).or_insert((0, 0));
        *n = (n.0 + 1, n.1 + 1);
    }
    let missing = |what: &str| DataFusionError::Internal(format!("{what} unavailable"));
    let both = vec![DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol];
    for (aggs, compact) in [(vec![DictGroupAggKind::CountStar], true), (both, false)] {
        let counted = run_fl_worker_merge(aggs.clone(), (dict.clone(), code_arr(), Validity::AllValid), compact, false).0;
        assert_eq!(counted, want, "compact={compact}: counted route");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let (spec, lay, shared) = make_fl_worker_test_shared(aggs, compact, &pool);
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
        let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default())?;
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
        let id = w.ensure_cached_dict_binding(&dict, true)?.ok_or_else(|| missing("binding"))?;
        let (prep, _res) = w.prepare_dict_code_lane(code_arr(), &[Validity::AllValid])?.ok_or_else(|| missing("code lane"))?;
        let real = w.dict_cache[&id].binding.valid_fingerprints().ok_or_else(|| missing("fingerprints"))?;
        let forced: Vec<[u64; 2]> = real.iter().map(|fp| [0xC011_1DE5 ^ (fp[1] & 7), fp[1]]).collect();
        let part_id = w.register_or_get_tuple_part(&[id])?;
        assert!(w.stream_direct_runs(part_id, super::DirectCodeRuns::new(&forced, 1_024), None, &prep, 0)?);
        let (mut st, mut t1, parts) = (w.store, w.t1, w.local_parts);
        w.front.finish(&mut t1, &mut st)?;
        let state = t1.suspend();
        drop((w.lane, w.dict_cache, w.part_charge, shared));
        assert_eq!(merge_fl_worker_store_to_map((st, state, std::mem::take(&mut t1_buf)), parts, lay, spec, &pool), counted, "compact={compact}");
    }
    Ok(())
}

/// Drains every partition of `store` into `(part -> records)` preserving
/// delivery order and asserting no word retains `poison`.
///
/// # Errors
///
/// Propagates partition visit errors.
///
/// # Panics
///
/// Panics if any emitted word equals `poison`.
fn collect_raw_store_records(
    store: &crate::engine::block_store::BlockStore,
    parts: usize,
    rw: usize,
    poison: u64,
) -> datafusion::error::Result<BTreeMap<u32, Vec<Vec<u64>>>> {
    use crate::engine::owner::PartitionInput as _;
    let mut by_part = BTreeMap::<u32, Vec<Vec<u64>>>::new();
    for p in 0..u32::try_from(parts).expect("parts") {
        let mut recs = Vec::new();
        store.visit_partition(p, &mut |span| {
            for r in span.chunks_exact(rw) {
                assert!(!r.contains(&poison), "poison leaked into part {p}: {r:?}");
                recs.push(r.to_vec());
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })?;
        if !recs.is_empty() {
            by_part.insert(p, recs);
        }
    }
    Ok(by_part)
}

/// Builds the expected partition-routed raw records for the 3 valid runs
/// (`(0, 2)`, `(2, 3)`, `(3, 2)`) plus the 1 masked NULL row (for 6w/7w).
fn expected_direct_span_raw_records(
    fps: &[[u64; 2]],
    part_id: u32,
    rw: usize,
    route_words: usize,
    pbits: u32,
) -> BTreeMap<u32, Vec<Vec<u64>>> {
    use crate::engine::MINCODE_NONE;
    use crate::engine::key::CodeRepresentative;
    use crate::storage::dictionary::key::KeyHash;

    let mut want = BTreeMap::<u32, Vec<Vec<u64>>>::new();
    for (code, rows) in [(0_u32, 2_u64), (2, 3), (3, 2)] {
        let fp = fps[code as usize];
        let rep = CodeRepresentative::new(part_id, code).word();
        let rec = match rw {
            4 => vec![fp[0], fp[1], rows, rep],
            6 => vec![fp[0], fp[1], 0, rows, rep, 0b11],
            7 => vec![fp[0], fp[1], 0, rows, rep, rows, 0b111],
            _ => unreachable!("unexpected rw {rw}"),
        };
        let p = KeyHash::of(&rec[..route_words]).partition(pbits);
        want.entry(p).or_default().push(rec);
    }
    if rw == 6 || rw == 7 {
        let null_rec = if rw == 6 {
            vec![0, 0, 1, 1, MINCODE_NONE, 0b01 | (1 << 8)]
        } else {
            vec![0, 0, 1, 1, MINCODE_NONE, 0, 0b101 | (1 << 8)]
        };
        let p = KeyHash::of(&null_rec[..route_words]).partition(pbits);
        want.entry(p).or_default().push(null_rec);
    }
    want
}

/// Forced bypass independently exercises direct-to-slot emission over poisoned
/// slab storage for compact 4-word (`(4,2)`), nullable 6-word (`(6,3)`), and
/// nullable 7-word (`(7,3)`) direct spans, verifying every raw emitted record
/// word (fingerprint, representative, validity, count, partition routing),
/// merged counts, zero `push_fixed` calls, positive `direct_slot_bypass_calls`,
/// and `0 B` tracked memory settlement.
///
/// # Errors
///
/// Propagates worker, claim, `FrontLight`, and `T1` failures.
///
/// # Panics
///
/// Panics if raw records, bypass counters, merged counts, or memory teardown differ.
#[test]
fn direct_span_emits_direct_slot_bypass_for_4w_6w_7w() -> datafusion::error::Result<()> {
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    const POISON: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let bypass_plan = T1Plan {
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let dict = VarBinViewArray::from_iter_str(["a", "b", "c", "a"]).into_array();
    let codes = PrimitiveArray::from_iter([0_u32, 0, 1, 2, 2, 2, 3, 3]).into_array();
    let mask = Validity::Array(
        BoolArray::from_iter([true, true, false, true, true, true, true, true]).into_array(),
    );
    let layouts = [
        (vec![DictGroupAggKind::CountStar], true, 4_usize, 2_usize),
        (vec![DictGroupAggKind::CountStar], false, 6, 3),
        (
            vec![DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol],
            false,
            7,
            3,
        ),
    ];
    for (aggs, compact, want_rw, want_kw) in layouts {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let (spec, lay, shared) = make_fl_worker_test_shared(aggs, compact, &pool);
        assert_eq!((lay.desc.words, lay.desc.key_words), (want_rw, want_kw));
        let (mut t1_buf, mut fl_buf) = (vec![POISON; 4_096], vec![0_u64; 1_024]);
        let t1 = T1::try_open(&mut t1_buf, &lay.desc, bypass_plan)?;
        assert!(t1.is_bypass());
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
        let id = w
            .ensure_cached_dict_binding(&dict, true)?
            .ok_or_else(|| DataFusionError::Internal("binding".to_owned()))?;
        let (prep, _res) = w
            .prepare_dict_code_lane(codes.clone(), std::slice::from_ref(&mask))?
            .ok_or_else(|| DataFusionError::Internal("code lane".to_owned()))?;
        let fps = w.dict_cache[&id]
            .binding
            .valid_fingerprints()
            .ok_or_else(|| DataFusionError::Internal("fps".to_owned()))?
            .to_vec();
        let part_id = w.register_or_get_tuple_part(&[id])?;
        assert!(w.stream_direct_runs(
            part_id,
            super::DirectCodeRuns::new(&fps, 4),
            None,
            &prep,
            0,
        )?);
        assert_eq!(w.direct_writes, (0, 3, 0), "rw={want_rw}");
        assert_eq!(w.t1.direct_slot_bypass_calls(), 3, "rw={want_rw}");
        assert_eq!(w.t1.fixed_push_calls(), 0, "rw={want_rw}");
        let (mut st, mut t1, parts, null_rows) = (w.store, w.t1, w.local_parts, w.null_rows);
        w.front.finish(&mut t1, &mut st)?;
        t1.flush_and_drain(&mut st)?;
        let t1_geo = t1.geometry();
        let raw = collect_raw_store_records(&st, t1_geo.parts, want_rw, POISON)?;
        let want_raw = expected_direct_span_raw_records(
            &fps,
            part_id,
            want_rw,
            lay.desc.route_words.min(lay.desc.key_words),
            u32::from(t1_geo.pbits),
        );
        assert_eq!(raw, want_raw, "raw word-for-word partition parity rw={want_rw}");
        let state = t1.suspend();
        drop((w.lane, w.dict_cache, w.part_charge, shared));
        let got = merge_fl_worker_store_to_map(
            (st, state, std::mem::take(&mut t1_buf)),
            parts,
            lay,
            spec,
            &pool,
        );
        let mut want = BTreeMap::from([
            (Some("a".to_owned()), (4, 4)),
            (Some("c".to_owned()), (3, 3)),
        ]);
        if compact {
            assert_eq!(null_rows, 1);
        } else if want_rw == 6 {
            want.insert(None, (1, 1));
        } else {
            want.insert(None, (1, 0));
        }
        assert_eq!(got, want, "rw={want_rw}");
        assert_eq!(pool.reserved(), 0, "rw={want_rw} leaked memory");
    }
    Ok(())
}

/// Compact 4-word Arrow fallback under forced bypass over poisoned slab storage
/// emits through `CompactCountWriter` -> `T1Writer::emit_fixed`, writes exact
/// raw words and partitions (fingerprint, count, representative, routing),
/// preserves null accounting and merged counts, and settles tracked memory to `0 B`.
///
/// # Errors
///
/// Propagates worker, fallback, `FrontLight`, and `T1` failures.
///
/// # Panics
///
/// Panics if raw records, direct-slot counters, merged counts, or memory teardown differ.
#[test]
fn direct_span_compact_arrow_fallback_emits_direct_slot_bypass() -> datafusion::error::Result<()> {
    use crate::engine::key::CodeRepresentative;
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::storage::dictionary::key::{KeyHash, fp128_bytes};
    use arrow::array::StringArray;

    const POISON: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let bypass_plan = T1Plan {
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![POISON; 4_096], vec![0_u64; 1_024]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, bypass_plan)?;
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vec![
        Some("x"),
        None,
        Some("y"),
        Some("x"),
    ]));
    w.push_arrow_fallback(&[arr], None)?;
    assert_eq!(w.t1.direct_slot_bypass_calls(), 3);
    assert_eq!(w.t1.fixed_push_calls(), 0);
    assert_eq!(w.null_rows, 1);
    let (mut st, mut t1, parts) = (w.store, w.t1, w.local_parts);
    w.front.finish(&mut t1, &mut st)?;
    t1.flush_and_drain(&mut st)?;
    let t1_geo = t1.geometry();
    let raw = collect_raw_store_records(&st, t1_geo.parts, 4, POISON)?;
    let mut want_raw = BTreeMap::<u32, Vec<Vec<u64>>>::new();
    let route_words = lay.desc.route_words.min(lay.desc.key_words);
    let pbits = u32::from(t1_geo.pbits);
    for (row, val) in [(0_u32, b"x" as &[u8]), (2, b"y"), (3, b"x")] {
        let fp = fp128_bytes(val);
        let rep = CodeRepresentative::new(0, row).word();
        let rec = vec![fp[0], fp[1], 1, rep];
        let p = KeyHash::of(&rec[..route_words]).partition(pbits);
        want_raw.entry(p).or_default().push(rec);
    }
    assert_eq!(raw, want_raw, "arrow fallback raw word-for-word parity");
    let state = t1.suspend();
    drop((w.lane, w.dict_cache, w.part_charge, shared));
    let got = merge_fl_worker_store_to_map(
        (st, state, std::mem::take(&mut t1_buf)),
        parts,
        lay,
        spec,
        &pool,
    );
    assert_eq!(
        got,
        BTreeMap::from([
            (Some("x".to_owned()), (2, 2)),
            (Some("y".to_owned()), (1, 1)),
        ])
    );
    assert_eq!(pool.reserved(), 0, "arrow fallback leaked memory");
    Ok(())
}
