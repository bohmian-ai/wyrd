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
    use crate::oracle::engine::t1::T1Plan;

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
        assert!(w.t1.is_bypass_4w_eligible() && w.t1.flushes() > 0, "the first flush entered bypass");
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
/// compact layout only when every row and dictionary entry is valid.
///
/// # Panics
///
/// Panics if a tile is borrowed when it must be compacted or copied, or
/// copied when it could be borrowed.
#[test]
fn counted_route_borrows_u32_tiles_only_without_compaction() {
    use crate::oracle::engine::front_light::DictEntryValidity;
    use crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveTile;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let (codes, mask) = ([3_u32, 1, 3], [true, false, true]);
    let all = DictEntryValidity::AllValid;
    let bits = DictEntryValidity::Bits(vortex::buffer::BitBuffer::from_iter([true, false, true, true]));
    let borrowed = |kw, validity, dv| {
        let tile = PreparedPrimitiveTile::U32(PrimitiveTile { values: &codes, validity });
        super::borrow_single_tile_codes(kw, tile, dv).map(|(c, v)| (c.as_ptr(), v))
    };
    assert_eq!(borrowed(2, TileValidity::AllValid, &all), Some((codes.as_ptr(), TileValidity::AllValid)));
    let nullable = borrowed(3, TileValidity::Mask(&mask), &bits);
    assert_eq!(nullable, Some((codes.as_ptr(), TileValidity::Mask(&mask))));
    assert_eq!(borrowed(2, TileValidity::Mask(&mask), &all), None, "compact NULL rows compact");
    assert_eq!(borrowed(2, TileValidity::AllValid, &bits), None, "compact NULL entries compact");
    let narrow = PreparedPrimitiveTile::U16(PrimitiveTile { values: &[3_u16], validity: TileValidity::AllValid });
    assert!(super::borrow_single_tile_codes(3, narrow, &all).is_none(), "narrow codes are widened");
}
