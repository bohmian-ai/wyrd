//! Derived live-code countwalk tests covering multi-dictionary folding, sparse
//! code tracking, UTF-8, many-to-one derived keys, SQL NULLs, forced 128-bit
//! fingerprint collisions in [`super::DerivedFpGroupKeys::intern_rep`], and
//! bounded compact table reuse.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};

use super::compact::{
    CompactBoundedIngestStatus, CompactHashBucketTable, CompactHashRecord, CompactHashSubSplit,
    CompactPartitionBlocks,
};
use super::{
    AggregateOutputMode, DerivedFpGroupKeys, DerivedFpRep, DictGroupAccumulator, DictGroupAggKind,
    DictRegistry, DictValuesSlice,
};

/// Runs the full derived live-code countwalk verification suite.
pub(super) fn run_derived_live_code_fold_suite() {
    verify_derived_multi_dict_sparse_utf8_and_nulls();
    verify_derived_forced_fp128_collision_chaining();
    verify_derived_collision_preadmission_and_recovery();
    verify_compact_table_bounded_reuse_and_fold();
}

/// Builds two distinct immutable dictionaries (`dict_a` sparse with 128 entries
/// and dictionary-level NULL at code 42; `dict_b` with overlapping UTF-8 hosts)
/// plus the native `regexp_replace` host extraction expression.
fn build_derived_test_dicts_and_expr() -> (
    DictValuesSlice,
    DictValuesSlice,
    Arc<Field>,
    Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) {
    use datafusion::functions::regex::regexp_replace;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    let source_field = Arc::new(Field::new("Referer", DataType::Utf8, true));
    let key_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new("Referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let mut entries_a: Vec<Option<String>> = (0..128)
        .map(|i| Some(format!("http://untouched-{i}.invalid/never")))
        .collect();
    entries_a[0] = Some("https://www.büro.example/path/a".to_owned());
    entries_a[5] = Some("http://büro.example/path/b".to_owned());
    entries_a[17] = Some("https://東京.example/news".to_owned());
    entries_a[42] = None;
    let dict_a = DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter(
            entries_a,
            vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::Nullable),
        ),
        validity: vortex::mask::Mask::from_iter((0..128).map(|i| i != 42)),
    };
    let dict_b = DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter_str([
            "http://www.東京.example/other",
            "https://nord.example/p",
            "http://www.nord.example/q",
        ]),
        validity: vortex::mask::Mask::new_true(3),
    };
    (dict_a, dict_b, source_field, key_expr)
}

/// Exercises two distinct dictionaries with sparse codes, UTF-8 hosts,
/// many-to-one URL host folding, and SQL NULLs (both code validity and dict
/// entry validity), verifying zero owned-arena copies until output rendering.
fn verify_derived_multi_dict_sparse_utf8_and_nulls() {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let aggs = [DictGroupAggKind::CountStar];
    let (dict_a, dict_b, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };

    let mut acc_a = DictGroupAccumulator::new(&aggs);
    let mut counter_a = SliceCodeCounter::default();
    counter_a.prepare_for_dict(128);
    let codes_a: [u32; 8] = [0, 5, 0, 17, 42, 0, 99, 5];
    let valid_a: [bool; 8] = [true, true, true, true, true, true, false, true];
    counter_a
        .consume_tile(PrimitiveTile {
            values: &codes_a,
            validity: TileValidity::Mask(&valid_a),
        })
        .expect("consume sparse dict_a tile");
    assert!(!counter_a.is_dense());
    assert_eq!(counter_a.touched().len(), 4);
    acc_a
        .consume_live_codes_with_reservation(dict_a, &counter_a, &flush_ctx, None)
        .expect("flush dict_a");

    let dfp_a = acc_a.derived_fp_keys.as_ref().expect("derived_fp_keys");
    assert_eq!(dfp_a.owned_arena.len(), 0);
    assert_eq!(dfp_a.pattern, PrefixDelimPattern { strip_www: true });

    let mut acc_b = DictGroupAccumulator::new(&aggs);
    let mut counter_b = SliceCodeCounter::default();
    counter_b.prepare_for_dict(3);
    let codes_b: [u32; 5] = [0, 1, 2, 0, 2];
    counter_b
        .consume_tile(PrimitiveTile {
            values: &codes_b,
            validity: TileValidity::AllValid,
        })
        .expect("consume dict_b tile");
    acc_b
        .consume_live_codes_with_reservation(dict_b, &counter_b, &flush_ctx, None)
        .expect("flush dict_b");

    acc_a.merge_from(acc_b).expect("merge dict_b into dict_a");

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("host", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
    ]));
    let batch = acc_a
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit merged derived batch");
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let cnts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnts");

    let mut observed: HashMap<Option<String>, i64> = HashMap::new();
    for i in 0..batch.num_rows() {
        let k = (!keys.is_null(i)).then(|| keys.value(i).to_owned());
        observed.insert(k, cnts.value(i));
    }
    assert_eq!(observed.get(&Some("büro.example".to_owned())), Some(&5));
    assert_eq!(observed.get(&Some("東京.example".to_owned())), Some(&3));
    assert_eq!(observed.get(&Some("nord.example".to_owned())), Some(&3));
    assert_eq!(observed.get(&None), Some(&2));
    assert_eq!(observed.len(), 4);
}

/// Forces identical 128-bit fingerprints across genuinely unequal derived
/// representatives (both `DictCode` and `Owned` fallback + SQL NULL) and
/// verifies [`DerivedFpGroupKeys::intern_rep`] distinguishes unequal values
/// via exact derived-byte comparison and merges equal ones accurately.
fn verify_derived_forced_fp128_collision_chaining() {
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;

    let pattern = PrefixDelimPattern { strip_www: true };
    let mut registry = DictRegistry::default();
    let slot_a = registry.register(DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter_str([
            "https://www.alpha.example/1",
            "https://www.beta.example/2",
            "http://alpha.example/3",
        ]),
        validity: vortex::mask::Mask::new_true(3),
    });
    let slot_b = registry.register(DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter_str([
            "http://beta.example/other",
            "https://gamma.example/z",
        ]),
        validity: vortex::mask::Mask::new_true(2),
    });

    let mut keys = DerivedFpGroupKeys::new(pattern);
    let forced_fp = [0xDEAD_BEEF_CAFE_BABE, 0x0123_4567_89AB_CDEF];

    let (g_alpha, new_a) = keys
        .intern_rep(
            forced_fp,
            DerivedFpRep::DictCode {
                slot: slot_a,
                code: 0,
            },
            &registry,
        )
        .expect("intern alpha");
    let (g_beta, new_b) = keys
        .intern_rep(
            forced_fp,
            DerivedFpRep::DictCode {
                slot: slot_a,
                code: 1,
            },
            &registry,
        )
        .expect("intern beta colliding");
    let (g_gamma, new_g) = keys
        .intern_rep(
            forced_fp,
            DerivedFpRep::DictCode {
                slot: slot_b,
                code: 1,
            },
            &registry,
        )
        .expect("intern gamma colliding");
    assert!(new_a && new_b && new_g);
    assert_ne!(g_alpha, g_beta);
    assert_ne!(g_beta, g_gamma);
    assert_ne!(g_alpha, g_gamma);

    let (g_alpha_dup, new_ad) = keys
        .intern_rep(
            forced_fp,
            DerivedFpRep::DictCode {
                slot: slot_a,
                code: 2,
            },
            &registry,
        )
        .expect("intern alpha dup");
    let (g_beta_dup, new_bd) = keys
        .intern_rep(
            forced_fp,
            DerivedFpRep::DictCode {
                slot: slot_b,
                code: 0,
            },
            &registry,
        )
        .expect("intern beta dup");
    assert!(!new_ad && g_alpha_dup == g_alpha);
    assert!(!new_bd && g_beta_dup == g_beta);

    let (g_beta_owned, new_bo) = keys
        .intern_owned_fp(forced_fp, b"beta.example", &registry)
        .expect("owned beta matches dict beta");
    assert!(!new_bo && g_beta_owned == g_beta);
    let (g_delta, new_d) = keys
        .intern_owned_fp(forced_fp, b"delta.example", &registry)
        .expect("owned delta chains");
    assert!(new_d && g_delta != g_alpha && g_delta != g_beta && g_delta != g_gamma);

    let (g_null1, new_n1) = keys
        .intern_rep([0, 0], DerivedFpRep::Null, &registry)
        .expect("intern null");
    let (g_null2, new_n2) = keys
        .intern_rep([0, 0], DerivedFpRep::Null, &registry)
        .expect("intern null again");
    assert!(new_n1 && !new_n2 && g_null1 == g_null2);
    assert_eq!(keys.len(), 5);
}

/// Verifies fresh and incremental collision-storage preadmission in
/// [`DerivedFpGroupKeys::estimate_growth_peak_bytes`] and
/// [`DerivedFpGroupKeys::worst_case_growth_bytes`]: a forced collision with
/// spare ordinary table capacity refuses with `ResourcesExhausted` without
/// mutating existing groups when collision admission is insufficient, and
/// succeeds with exact parity and zero residual reservation once sufficient
/// memory is provided.
fn verify_derived_collision_preadmission_and_recovery() {
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;

    let pattern = PrefixDelimPattern { strip_www: true };
    let mut registry = DictRegistry::default();
    let urls: Vec<String> = (0..17)
        .map(|i| format!("https://www.host{i}.example/path"))
        .collect();
    let slot = registry.register(DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter_str(
            urls.iter().map(String::as_str),
        ),
        validity: vortex::mask::Mask::new_true(urls.len()),
    });
    let forced_fp = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];

    // Fresh estimator must cover all-colliding growth including collision map + chains.
    for n in [2_usize, 8, 17] {
        let est = DerivedFpGroupKeys::estimate_growth_peak_bytes(n);
        let mut fresh = DerivedFpGroupKeys::new(pattern);
        for code in 0..n {
            fresh
                .intern_rep(
                    forced_fp,
                    DerivedFpRep::DictCode {
                        slot,
                        code: u32::try_from(code).expect("code fits u32"),
                    },
                    &registry,
                )
                .expect("fresh colliding intern");
        }
        assert!(
            est >= fresh.allocated_bytes(),
            "estimate_growth_peak_bytes({n})={est} must cover actual allocated_bytes={}",
            fresh.allocated_bytes()
        );
    }

    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let dict_slice = registry.get(slot).clone();
    verify_dict_collision_admitted_refusal_and_retry(
        &dict_slice,
        pattern,
        &source_field,
        &key_expr,
    );
    verify_owned_collision_admitted_refusal_and_retry(
        &dict_slice,
        pattern,
        &source_field,
        &key_expr,
    );
}

/// Seeds a [`DictGroupAccumulator`] with one `COUNT(*)` group (`host0.example`,
/// count `seed_count`) indexed under the real 128-bit fingerprint of
/// `colliding_host`, leaving spare ordinary table slots and an empty collision
/// map so the next admitted insertion of `colliding_host` forces an unequal
/// collision.
fn seed_colliding_derived_acc(
    dict_slice: &DictValuesSlice,
    pattern: crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern,
    colliding_host: &[u8],
    seed_count: u64,
) -> DictGroupAccumulator {
    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    let slot = acc.registry.register(dict_slice.clone());
    let mut keys = DerivedFpGroupKeys::new(pattern);
    let colliding_fp = crate::oracle::vortex_scan::fp128_bytes(colliding_host);
    let (g0, new0) = keys
        .intern_rep(
            colliding_fp,
            DerivedFpRep::DictCode { slot, code: 0 },
            &acc.registry,
        )
        .expect("seed group");
    assert!(new0 && g0 == 0);
    assert!(keys.table.capacity() >= 3);
    assert!(keys.fps.capacity() >= 4);
    assert!(keys.reps.capacity() >= 4);
    assert_eq!(keys.collisions.capacity(), 0);
    acc.derived_fp_keys = Some(keys);
    acc.push_new_group();
    acc.count_lanes[0][0] = seed_count;
    acc
}

/// Emits `(Option<String> -> i64)` group counts from `acc`.
fn emit_derived_counts(acc: &DictGroupAccumulator) -> HashMap<Option<String>, i64> {
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("host", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
    ]));
    let batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit derived batch");
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("host col");
    let cnts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt col");
    let mut out = HashMap::new();
    for i in 0..batch.num_rows() {
        let k = (!keys.is_null(i)).then(|| keys.value(i).to_owned());
        out.insert(k, cnts.value(i));
    }
    out
}

/// Drives actual admitted dictionary-backed insertion
/// (`consume_live_codes_with_reservation`) under a forced unequal 128-bit
/// collision: verifies `ResourcesExhausted` leaves existing groups unchanged,
/// retry with sufficient memory yields exact counts, and dropping the owner
/// settles pool reservations to zero.
fn verify_dict_collision_admitted_refusal_and_retry(
    dict_slice: &DictValuesSlice,
    pattern: crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern,
    source_field: &Arc<Field>,
    key_expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let flush_ctx = DictFlushCtx {
        source_field,
        key_expr: Some(key_expr),
        work_diag: None,
        cancel: None,
    };
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(dict_slice.len());
    let codes: [u32; 3] = [1, 1, 1];
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count colliding dict code");

    let mut acc = seed_colliding_derived_acc(dict_slice, pattern, b"host1.example", 5);
    let base_bytes = acc.allocated_bytes();
    let coll_growth = acc.worst_case_growth_bytes_for_lengths(1, [0_usize]);
    assert!(coll_growth > 0);

    // Tight pool below base + collision growth refuses admitted insertion with
    // ResourcesExhausted without mutating groups or collision storage.
    let tight_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(base_bytes + coll_growth - 1));
    {
        let mut tight_res = FusedReservation::new("derived_dict_coll_tight", &tight_pool);
        tight_res.sync(base_bytes).expect("base bytes fit");
        let err = acc
            .consume_live_codes_with_reservation(
                dict_slice.clone(),
                &counter,
                &flush_ctx,
                Some((&mut tight_res, 0)),
            )
            .expect_err("insufficient collision admission must refuse dict insertion");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(acc.len(), 1);
        assert_eq!(acc.count_lanes[0], vec![5]);
        assert!(
            acc.derived_fp_keys
                .as_ref()
                .expect("dfp")
                .collisions
                .is_empty()
        );
        assert_eq!(
            emit_derived_counts(&acc),
            HashMap::from([(Some("host0.example".to_owned()), 5)])
        );
    }
    assert_eq!(tight_pool.reserved(), 0);

    // Retry on the exact same accumulator under sufficient memory succeeds and
    // settles to zero once the owner and reservation drop.
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    {
        let mut ok_res = FusedReservation::new("derived_dict_coll_ok", &ok_pool);
        ok_res.sync(acc.allocated_bytes()).expect("base fit");
        acc.consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter,
            &flush_ctx,
            Some((&mut ok_res, 0)),
        )
        .expect("admitted dict collision retry succeeds");
        acc.consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter,
            &flush_ctx,
            Some((&mut ok_res, 0)),
        )
        .expect("duplicate colliding dict key merges into existing colliding group");
        let dfp = acc.derived_fp_keys.as_ref().expect("dfp");
        assert_eq!(dfp.collisions.len(), 1);
        assert_eq!(acc.len(), 2);
        assert!(acc.allocated_bytes() <= ok_res.reserved());
        assert_eq!(
            emit_derived_counts(&acc),
            HashMap::from([
                (Some("host0.example".to_owned()), 5),
                (Some("host1.example".to_owned()), 6),
            ])
        );
        drop(acc);
    }
    assert_eq!(ok_pool.reserved(), 0);
}

/// Drives actual admitted fallback-Arrow insertion
/// (`consume_fallback_arrow_with_reservation`) under a forced unequal 128-bit
/// collision: verifies `ResourcesExhausted` leaves existing groups and owned
/// arena unchanged, retry with sufficient memory yields exact counts, and
/// dropping the owner settles pool reservations to zero.
fn verify_owned_collision_admitted_refusal_and_retry(
    dict_slice: &DictValuesSlice,
    pattern: crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern,
    source_field: &Arc<Field>,
    key_expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::ArrayRef;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let flush_ctx = DictFlushCtx {
        source_field,
        key_expr: Some(key_expr),
        work_diag: None,
        cancel: None,
    };
    let fallback_col: ArrayRef = Arc::new(StringArray::from(vec![
        Some("https://www.owned-coll.example/a"),
        Some("https://www.owned-coll.example/b"),
        None,
    ]));

    let mut acc = seed_colliding_derived_acc(dict_slice, pattern, b"owned-coll.example", 7);
    let base_bytes = acc.allocated_bytes();
    let coll_growth = acc.worst_case_growth_bytes_for_lengths(1, [b"owned-coll.example".len()]);
    assert!(coll_growth > 0);

    let tight_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(base_bytes + coll_growth - 1));
    {
        let mut tight_res = FusedReservation::new("derived_owned_coll_tight", &tight_pool);
        tight_res.sync(base_bytes).expect("base bytes fit");
        let err = acc
            .consume_fallback_arrow_with_reservation(
                &fallback_col,
                None,
                &flush_ctx,
                Some((&mut tight_res, 0)),
            )
            .expect_err("insufficient collision admission must refuse owned fallback insertion");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        let dfp = acc.derived_fp_keys.as_ref().expect("dfp");
        assert_eq!(acc.len(), 1);
        assert_eq!(acc.count_lanes[0], vec![7]);
        assert!(dfp.collisions.is_empty());
        assert!(dfp.owned_arena.is_empty());
        assert_eq!(
            emit_derived_counts(&acc),
            HashMap::from([(Some("host0.example".to_owned()), 7)])
        );
    }
    assert_eq!(tight_pool.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    {
        let mut ok_res = FusedReservation::new("derived_owned_coll_ok", &ok_pool);
        ok_res.sync(acc.allocated_bytes()).expect("base fit");
        acc.consume_fallback_arrow_with_reservation(
            &fallback_col,
            None,
            &flush_ctx,
            Some((&mut ok_res, 0)),
        )
        .expect("admitted owned collision retry succeeds");
        let dfp = acc.derived_fp_keys.as_ref().expect("dfp");
        assert_eq!(dfp.collisions.len(), 1);
        assert!(!dfp.owned_arena.is_empty());
        assert_eq!(acc.len(), 3);
        assert!(acc.allocated_bytes() <= ok_res.reserved());
        assert_eq!(
            emit_derived_counts(&acc),
            HashMap::from([
                (Some("host0.example".to_owned()), 7),
                (Some("owned-coll.example".to_owned()), 2),
                (None, 1),
            ])
        );
        drop(acc);
    }
    assert_eq!(ok_pool.reserved(), 0);
}

/// Exercises bounded `CompactHashBucketTable` reuse across partitions via
/// `clear_retain_capacity`, `try_ingest_partition_bounded`, and
/// `fold_partition_bounded` with exact total count preservation under overflow
/// subdivision.
fn verify_compact_table_bounded_reuse_and_fold() {
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut res = FusedReservation::new("compact_bounded_reuse", &pool);
    let mut table = CompactHashBucketTable::default();
    table
        .reserve_bounded(32, &mut res, 0)
        .expect("reserve bounded 32-key table");
    let initial_bytes = table.allocated_bytes();
    assert!(initial_bytes > 0);

    let mut records = Vec::with_capacity(200);
    for i in 1_u64..=200 {
        let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        records.push(CompactHashRecord {
            hash: h,
            count: 3,
            dict_slot: 0,
            code: u32::try_from(i).expect("fits u32"),
        });
    }
    let chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

    let root_status = table
        .try_ingest_partition_bounded(&chunks, CompactHashSubSplit::default(), None)
        .expect("try_ingest_partition_bounded");
    assert!(matches!(
        root_status,
        CompactBoundedIngestStatus::Overflowed { .. }
    ));
    assert_eq!(table.allocated_bytes(), initial_bytes);

    let mut folded_keys = 0_usize;
    let mut folded_count = 0_u64;
    table
        .fold_partition_bounded(&chunks, None, |leaf, _| {
            leaf.for_each_live_bucket(|_h, c| {
                folded_keys += 1;
                folded_count += c;
            });
            Ok(())
        })
        .expect("fold_partition_bounded");
    assert_eq!(folded_keys, 200);
    assert_eq!(folded_count, 600);

    table.clear_retain_capacity();
    assert_eq!(table.allocated_bytes(), initial_bytes);
    drop(table);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}
