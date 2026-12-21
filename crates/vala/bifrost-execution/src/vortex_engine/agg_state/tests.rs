use arrow::datatypes::Field;

use super::super::key_layout::{FixedKeySchema, KeyLayout};
use super::*;

/// Verifies that [`InlinePayloadSpec::update_group_words`] matches
/// [`InlinePayloadSpec::update_group_words_generic`] bit-for-bit across all
/// `raw_words` and compiles to the expected [`InlineFastPlan`].
fn verify_fast_vs_generic(
    aggs: &[AggKind],
    agg_bounds: &[Option<(i64, i64)>],
    raw_words: &[u128],
    expected_plan_check: impl Fn(InlineFastPlan),
) {
    let key_field = Arc::new(Field::new("k", DataType::Int32, false));
    let key_cols = vec![(0usize, key_field)];
    let mut layout = KeyLayout::FixedU64(
        FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false)
            .expect("FixedU64 schema"),
    );
    let scatter_spec = ScatterSpec::build_with_inline(aggs, agg_bounds, &key_cols, &mut layout);
    let inline = scatter_spec
        .inline_payload
        .as_ref()
        .expect("inline payload must activate");
    expected_plan_check(inline.fast_plan);

    let word_layout = AccWordLayout::new(aggs);
    let mut fast_words = Vec::new();
    let mut generic_words = Vec::new();
    word_layout.init_group(&mut fast_words, aggs);
    word_layout.init_group(&mut generic_words, aggs);

    for &raw in raw_words {
        inline.update_group_words(
            &mut fast_words,
            raw,
            aggs,
            &scatter_spec.agg_to_col,
            &word_layout,
        );
        inline.update_group_words_generic(
            &mut generic_words,
            raw,
            aggs,
            &scatter_spec.agg_to_col,
            &word_layout,
        );
    }
    assert_eq!(
        fast_words, generic_words,
        "fast plan words must match generic words bit-for-bit"
    );
}

/// Verifies `CountStarSumI64Avg` fast-plan bit-for-bit parity with the
/// generic path for narrowed signed negatives, reversed aggregate order,
/// and IEEE `f32` payloads.
#[test]
fn inline_fast_plan_count_star_sum_avg_parity_with_signed_negatives() {
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int32,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int32,
            input_nullable: false,
        },
    ];
    // Narrow Sum to I8 (at bit 32) and Avg to I16 (at bit 40).
    let bounds = vec![None, Some((-128, 127)), Some((-32_768, 32_767))];
    let samples: &[(i8, i16)] = &[
        (i8::MIN, i16::MIN),
        (-42, -1000),
        (0, 0),
        (17, 1920),
        (i8::MAX, i16::MAX),
    ];
    let words: Vec<u128> = samples
        .iter()
        .enumerate()
        .map(|(i, &(s, a))| {
            (i as u128)
                | (u128::from(s.cast_unsigned()) << 32)
                | (u128::from(a.cast_unsigned()) << 40)
        })
        .collect();
    verify_fast_vs_generic(&aggs, &bounds, &words, |plan| {
        assert!(matches!(
            plan,
            InlineFastPlan::CountStarSumI64Avg {
                sum_kind: InlineValKind::I8,
                avg_kind: InlineValKind::I16,
                ..
            }
        ));
    });

    // Reversed aggregate order (`Avg, Sum, CountStar`) with I32 + F32 IEEE bits.
    let aggs_rev = vec![
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Float32,
            input_nullable: false,
        },
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int32,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::CountStar,
    ];
    let float_samples: &[(f32, i32)] = &[(-0.5, -100_000), (0.0, 0), (3.25, 250_000)];
    let words_rev: Vec<u128> = float_samples
        .iter()
        .enumerate()
        .map(|(i, &(f, s))| {
            (i as u128) | (u128::from(f.to_bits()) << 32) | (u128::from(s.cast_unsigned()) << 64)
        })
        .collect();
    verify_fast_vs_generic(&aggs_rev, &[None, None, None], &words_rev, |plan| {
        assert!(matches!(
            plan,
            InlineFastPlan::CountStarSumI64Avg {
                sum_kind: InlineValKind::I32,
                avg_kind: InlineValKind::F32,
                ..
            }
        ));
    });
}

/// Verifies `CountStarSumI64`, `CountStarAvg`, `SumI64Only`, and `Generic`
/// fallback parity against the generic inline update path.
#[test]
fn inline_fast_plan_count_sum_count_avg_sum_only_and_generic_parity() {
    // 1. CountStarSumI64
    let aggs_cs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let words_i64: Vec<u128> = [-9_000_000_000i64, 0, 123_456_789]
        .iter()
        .enumerate()
        .map(|(i, &v)| (i as u128) | (u128::from(v.cast_unsigned()) << 32))
        .collect();
    verify_fast_vs_generic(&aggs_cs, &[None, None], &words_i64, |plan| {
        assert!(matches!(
            plan,
            InlineFastPlan::CountStarSumI64 {
                sum_kind: InlineValKind::I64,
                ..
            }
        ));
    });

    // 2. CountStarAvg
    let aggs_ca = vec![
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Float64,
            input_nullable: false,
        },
    ];
    let words_f64: Vec<u128> = [-12.5f64, 0.25, 999.75]
        .iter()
        .enumerate()
        .map(|(i, &v)| (i as u128) | (u128::from(v.to_bits()) << 32))
        .collect();
    verify_fast_vs_generic(&aggs_ca, &[None, None], &words_f64, |plan| {
        assert!(matches!(
            plan,
            InlineFastPlan::CountStarAvg {
                avg_kind: InlineValKind::F64,
                ..
            }
        ));
    });

    // 3. SumI64Only
    let aggs_s = vec![AggKind::Sum {
        proj_col: 1,
        input_type: DataType::Int16,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let words_i16: Vec<u128> = [i16::MIN, -1, 0, 42, i16::MAX]
        .iter()
        .enumerate()
        .map(|(i, &v)| (i as u128) | (u128::from(v.cast_unsigned()) << 32))
        .collect();
    verify_fast_vs_generic(&aggs_s, &[None], &words_i16, |plan| {
        assert!(matches!(
            plan,
            InlineFastPlan::SumI64Only {
                sum_kind: InlineValKind::I16,
                ..
            }
        ));
    });

    // 4. Generic fallback (UInt64 SUM + MIN)
    let aggs_gen = vec![
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::UInt32,
            output_type: DataType::UInt64,
            input_nullable: false,
        },
        AggKind::Min {
            proj_col: 2,
            data_type: DataType::Int32,
            input_nullable: false,
        },
    ];
    let words_gen: Vec<u128> = [(10u32, -50i32), (u32::MAX, -100), (0, 25)]
        .iter()
        .enumerate()
        .map(|(i, &(u, m))| {
            (i as u128) | (u128::from(u) << 32) | (u128::from(m.cast_unsigned()) << 64)
        })
        .collect();
    verify_fast_vs_generic(&aggs_gen, &[None, None], &words_gen, |plan| {
        assert_eq!(plan, InlineFastPlan::Generic);
    });
}
