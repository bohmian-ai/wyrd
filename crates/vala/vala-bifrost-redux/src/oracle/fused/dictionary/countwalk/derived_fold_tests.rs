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
    verify_bounded_rep_resolutions_across_front_coded_merge();
    verify_exact_collision_equality_across_distinct_provenance_inline_and_long();
    verify_derived_long_rep_arena_oom_and_settlement();
    verify_sparse_uncached_long_derived_buf_stepped_refusal_and_recovery();
    verify_nullable_dict_local_fold_charges_full_valid_touched_capacity();
    verify_fp128_with_primary_matches_fp128_bytes();
    verify_direct_single_pass_fold_flat_sorted_unsorted_and_collisions();
    verify_sparse_flat_direct_fold_skips_full_newline_scan();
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

/// Builds a front-coded [`crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry`]
/// over `raw_entries` backed by `pool`.
fn build_front_coded_entry_for_derived_test(
    raw_entries: &[Option<&str>],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry> {
    use vortex::array::IntoArray as _;

    let dict_len = raw_entries.len();
    let mut fc_encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(dict_len);
    let mut prev_plain: &[u8] = &[];
    let mut val_bits = vortex::buffer::BitBufferMut::new_set(dict_len);
    for (idx, opt) in raw_entries.iter().enumerate() {
        match opt {
            None => {
                val_bits.unset(idx);
                fc_encoded.push(None);
                prev_plain = &[];
            }
            Some(s) => {
                let bytes = s.as_bytes();
                if idx % 32 == 0 {
                    fc_encoded.push(Some(bytes.to_vec()));
                } else {
                    let shared = prev_plain
                        .iter()
                        .zip(bytes.iter())
                        .take_while(|(a, b)| a == b)
                        .count()
                        .min(127);
                    let mut enc = Vec::with_capacity(1 + bytes.len() - shared);
                    enc.push(u8::try_from(shared).expect("shared fits u7"));
                    enc.extend_from_slice(&bytes[shared..]);
                    fc_encoded.push(Some(enc));
                }
                prev_plain = bytes;
            }
        }
    }
    let fc_arr = vortex::array::arrays::VarBinArray::from_iter(
        fc_encoded.iter().map(|opt| opt.as_deref()),
        vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::Nullable),
    )
    .into_array();
    Arc::new(
        crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0_u64, 0_u64]; dict_len].into_boxed_slice(),
                validity: Some(val_bits.freeze()),
            },
            fc_arr,
        )
        .with_pool_for_test(Arc::clone(pool)),
    )
}

/// Built front-coded worker accumulators, cached fingerprint handles, and
/// expected `(count, byte_length_sum)` per derived host.
struct FrontCodedDerivedWorkers {
    /// Worker accumulators to merge.
    workers: Vec<DictGroupAccumulator>,
    /// Front-coded dictionary fingerprint handles for decode-count inspection.
    fp_entries: Vec<Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>>,
    /// Ground-truth `(row_count, orig_byte_len_sum)` per derived host.
    expected_bytes: HashMap<String, (u64, u64)>,
}

/// Builds `workers` front-coded worker accumulators with shared inline and
/// long (`> 24B`) hosts.
fn build_front_coded_derived_workers(
    worker_count: usize,
    short_hosts: &[&str],
    long_host: &str,
    aggs: &[DictGroupAggKind],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> FrontCodedDerivedWorkers {
    use super::DerivedDictKeyCache;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    const CODES_PER_HOST: usize = 6;
    let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(pool)));
    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };
    let mut fp_entries = Vec::with_capacity(worker_count);
    let mut workers = Vec::with_capacity(worker_count);
    let mut expected_bytes: HashMap<String, (u64, u64)> = HashMap::new();

    for w in 0..worker_count {
        let mut owned_urls: Vec<String> = Vec::new();
        for &h in short_hosts.iter().chain(std::iter::once(&long_host)) {
            for k in 0..CODES_PER_HOST {
                let scheme = if k % 2 == 0 {
                    "https://www."
                } else {
                    "http://"
                };
                let url = format!("{scheme}{h}/w{w}/p{k}");
                let e = expected_bytes.entry(h.to_owned()).or_insert((0, 0));
                e.0 += 2;
                e.1 += 2 * u64::try_from(url.len()).expect("len fits");
                owned_urls.push(url);
            }
        }
        let refs: Vec<Option<&str>> = owned_urls.iter().map(|s| Some(s.as_str())).collect();
        let fp_entry = build_front_coded_entry_for_derived_test(&refs, pool);
        let dict_slice = DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry));
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(refs.len());
        let tile_codes: Vec<u32> = (0..refs.len())
            .flat_map(|i| {
                let c = u32::try_from(i).expect("fits");
                [c, c]
            })
            .collect();
        counter
            .consume_tile(PrimitiveTile {
                values: &tile_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume front-coded tile");

        let mut acc = DictGroupAccumulator::new(aggs);
        acc.set_derived_key_cache(Some(Arc::clone(&cache)));
        let mut worker_res = FusedReservation::new("fc_worker", pool);
        acc.consume_live_codes_with_reservation(
            dict_slice,
            &counter,
            &flush_ctx,
            Some((&mut worker_res, 0)),
        )
        .expect("flush worker");
        assert_eq!(
            acc.derived_key_interns(),
            short_hosts.len() + 1,
            "weighted per-dict fold must intern exactly one entry per distinct derived host"
        );
        acc.clear_derived_key_cache();
        drop(worker_res);
        fp_entries.push(fp_entry);
        workers.push(acc);
    }
    FrontCodedDerivedWorkers {
        workers,
        fp_entries,
        expected_bytes,
    }
}

/// Verifies emitted `(host, cnt, avg_len)` rows against expected byte-length
/// totals.
fn assert_front_coded_host_cnt_avg(
    dest: &mut DictGroupAccumulator,
    expected_bytes: &HashMap<String, (u64, u64)>,
) {
    use num_traits::ToPrimitive as _;

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("host", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
        Field::new("avg_len", DataType::Float64, true),
    ]));
    let batch = dest
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit merged");
    assert_eq!(batch.num_rows(), expected_bytes.len());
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
    let avgs = batch
        .column(2)
        .as_any()
        .downcast_ref::<arrow::array::Float64Array>()
        .expect("avgs");
    for r in 0..batch.num_rows() {
        let host = keys.value(r);
        let (want_cnt, want_sum) = expected_bytes[host];
        assert_eq!(cnts.value(r), i64::try_from(want_cnt).expect("fits"));
        let want_avg = want_sum.to_f64().expect("f64") / want_cnt.to_f64().expect("f64");
        assert!((avgs.value(r) - want_avg).abs() < 1e-9);
    }
}

/// Verifies that per-dictionary weighted code folding collapses many codes per
/// dictionary into one intern per distinct derived host and that merging 8
/// distinct front-coded worker accumulators performs bounded representative
/// resolutions (zero for inline `<= 24B` hosts, and zero re-resolution of
/// cached destination representatives for long `> 24B` hosts), while settling
/// `pool.reserved()` to 0 on drop.
#[test]
fn verify_bounded_rep_resolutions_across_front_coded_merge() {
    use super::{LengthMetric, MergeSlotRemapScratch};
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    const WORKERS: usize = 8;
    let short_hosts = ["alpha.ru", "beta.com", "gamma.org"];
    let long_host = "very-long-subdomain-hostname-1234567890.example.org";
    assert!(long_host.len() > super::COMPACT_DERIVED_INLINE_MAX);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let aggs = [
        DictGroupAggKind::CountStar,
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
    ];
    let built = build_front_coded_derived_workers(WORKERS, &short_hosts, long_host, &aggs, &pool);

    for entry in &built.fp_entries {
        entry.reset_resolve_block_calls();
    }
    let mut selected: Vec<(u32, u32)> = Vec::new();
    for (w_idx, worker) in built.workers.iter().enumerate() {
        for g in 0..worker.len() {
            selected.push((
                u32::try_from(w_idx).expect("fits"),
                u32::try_from(g).expect("fits"),
            ));
        }
    }
    let mut remap_scratch = MergeSlotRemapScratch::default();
    remap_scratch.prepare(&built.workers);
    let mut dest = DictGroupAccumulator::new(&aggs);
    let (est_bytes, arena_hint) = dest
        .estimate_reused_dest_bytes_cancellable(&built.workers, &selected, &mut remap_scratch, None)
        .expect("estimate merge");
    let mut dest_res = FusedReservation::new("fc_dest", &pool);
    dest_res.sync_exact(est_bytes).expect("admit merge");
    dest.reserve_for_empty_merge(selected.len(), arena_hint, true);
    dest.merge_selected_from_cancellable_with_scratch(
        &built.workers,
        &selected,
        &mut remap_scratch,
        None,
    )
    .expect("merge front-coded workers");
    assert!(
        dest.allocated_bytes()
            .saturating_add(remap_scratch.allocated_bytes())
            <= est_bytes,
    );

    let dest_dfp = dest.derived_fp_keys.as_ref().expect("dest dfp");
    assert!(
        dest_dfp.rep_resolutions() <= WORKERS,
        "rep_resolutions={} must stay <= {WORKERS}",
        dest_dfp.rep_resolutions()
    );
    let total_fc_resolves: usize = built
        .fp_entries
        .iter()
        .map(|e| e.resolve_block_calls())
        .sum();
    assert!(
        total_fc_resolves <= WORKERS,
        "front-coded resolve_block_calls={total_fc_resolves} during merge must stay <= {WORKERS}"
    );
    assert_front_coded_host_cnt_avg(&mut dest, &built.expected_bytes);

    drop((dest, dest_res, built));
    assert_eq!(pool.reserved(), 0);
}

/// Forces identical 128-bit fingerprints across distinct provenances for both
/// short inline (`<= 24B`) keys and long (`> 24B`) keys sharing an identical
/// 20-byte prefix and byte length, proving exact collision separation, exact
/// cross-provenance merging, and bounded representative resolution counts.
#[test]
fn verify_exact_collision_equality_across_distinct_provenance_inline_and_long() {
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let pattern = PrefixDelimPattern { strip_www: true };
    let forced_fp = [0xCAFE_BABE_1234_5678, 0x9ABC_DEF0_1122_3344];

    let long_a = "shared-prefix-1234567890-alpha.example.org";
    let long_b = "shared-prefix-1234567890-betaa.example.org";
    assert_eq!(long_a.len(), long_b.len());
    assert!(long_a.len() > super::COMPACT_DERIVED_INLINE_MAX);
    assert_eq!(&long_a[..24], &long_b[..24]);

    let mut registry = DictRegistry::default();
    let mut entries = Vec::new();
    let mut slots = Vec::new();
    for d in 0..6_usize {
        let urls = [
            format!("https://www.short-a.ru/d{d}"),
            format!("http://short-b.ru/d{d}"),
            format!("https://www.{long_a}/d{d}"),
            format!("http://{long_b}/d{d}"),
        ];
        let refs: Vec<Option<&str>> = urls.iter().map(|s| Some(s.as_str())).collect();
        let fc = build_front_coded_entry_for_derived_test(&refs, &pool);
        let slot = registry.register(DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fc)));
        entries.push(fc);
        slots.push(slot);
    }

    let mut keys = DerivedFpGroupKeys::new(pattern);
    let mut gids = Vec::new();
    for (d, &slot) in slots.iter().enumerate() {
        let mut round = Vec::with_capacity(4);
        for code in 0..4_u32 {
            let (gid, is_new) = keys
                .intern_rep(forced_fp, DerivedFpRep::DictCode { slot, code }, &registry)
                .expect("intern colliding");
            assert_eq!(is_new, d == 0);
            round.push(gid);
        }
        if d == 0 {
            gids = round;
        } else {
            assert_eq!(round, gids);
        }
    }
    assert_eq!(keys.len(), 4);
    assert_eq!(keys.collisions[&forced_fp].len(), 3);
    let res_before_same_prov = keys.rep_resolutions();
    assert!(
        res_before_same_prov <= 24,
        "initial 24 provenances took {res_before_same_prov} resolutions (expected <= 24)"
    );
    for &slot in &slots {
        for code in 0..4_u32 {
            let (gid, is_new) = keys
                .intern_rep(forced_fp, DerivedFpRep::DictCode { slot, code }, &registry)
                .expect("same provenance");
            assert!(!is_new && gid == gids[code as usize]);
        }
    }
    assert!(
        keys.rep_resolutions() <= res_before_same_prov + 5 * 4,
        "cached candidates must never be re-resolved on chain traversal"
    );

    drop((keys, registry, entries));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a 16-entry `VarBinView` dictionary containing 4 long (`> 24B`) hosts.
fn make_long_oom_dict(tag: usize) -> DictValuesSlice {
    let urls: Vec<String> = (0..16_usize)
        .map(|i| {
            format!(
                "https://www.very-long-oom-domain-segment-{:02}.example.org/t{tag}/p{i}",
                i % 4
            )
        })
        .collect();
    DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter_str(
            urls.iter().map(String::as_str),
        ),
        validity: vortex::mask::Mask::new_true(urls.len()),
    }
}

/// Verifies stepped OOM refusal, graceful degradation, and zero residual pool
/// reservations when folding and merging long (`> 24B`) derived representatives.
#[test]
fn verify_derived_long_rep_arena_oom_and_settlement() {
    use super::{DerivedDictKeyCache, MergeSlotRemapScratch};
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };
    let aggs = [DictGroupAggKind::CountStar];
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(16);
    let codes: Vec<u32> = (0..16_u32).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count");

    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    {
        let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&tiny_pool)));
        let mut acc = DictGroupAccumulator::new(&aggs);
        acc.set_derived_key_cache(Some(Arc::clone(&cache)));
        let mut res = FusedReservation::new("tiny_long_derived", &tiny_pool);
        let err = acc
            .consume_live_codes_with_reservation(
                make_long_oom_dict(0),
                &counter,
                &flush_ctx,
                Some((&mut res, 0)),
            )
            .expect_err("tiny pool must reject");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        acc.clear_derived_key_cache();
        drop((acc, res, cache));
    }
    assert_eq!(tiny_pool.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    {
        let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&ok_pool)));
        let mut workers = Vec::new();
        for tag in 0..2 {
            let mut acc = DictGroupAccumulator::new(&aggs);
            acc.set_derived_key_cache(Some(Arc::clone(&cache)));
            let mut res = FusedReservation::new("ok_worker", &ok_pool);
            acc.consume_live_codes_with_reservation(
                make_long_oom_dict(tag),
                &counter,
                &flush_ctx,
                Some((&mut res, 0)),
            )
            .expect("flush ok");
            acc.clear_derived_key_cache();
            drop(res);
            workers.push(acc);
        }
        let mut selected = Vec::new();
        for (w, acc) in workers.iter().enumerate() {
            for g in 0..acc.len() {
                selected.push((
                    u32::try_from(w).expect("fits"),
                    u32::try_from(g).expect("fits"),
                ));
            }
        }
        let mut remap = MergeSlotRemapScratch::default();
        remap.prepare(&workers);
        let mut dest = DictGroupAccumulator::new(&aggs);
        let (est_bytes, arena_hint) = dest
            .estimate_reused_dest_bytes_cancellable(&workers, &selected, &mut remap, None)
            .expect("estimate");
        let mut dest_res = FusedReservation::new("ok_dest", &ok_pool);
        dest_res.sync_exact(est_bytes).expect("admit");
        dest.reserve_for_empty_merge(selected.len(), arena_hint, true);
        dest.merge_selected_from_cancellable_with_scratch(&workers, &selected, &mut remap, None)
            .expect("merge");
        assert!(
            dest.allocated_bytes()
                .saturating_add(remap.allocated_bytes())
                <= est_bytes
        );
        let counts = emit_derived_counts(&dest);
        assert_eq!(counts.len(), 4);
        assert!(counts.values().all(|&c| c == 8));
        drop((dest, dest_res, workers, cache));
    }
    assert_eq!(ok_pool.reserved(), 0);
}

/// Builds a sparse 128-entry dictionary with 3 live uncached long derived
/// hosts (`32 KiB`, `32 KiB`, and `64 KiB`) so the second code grows `cand_buf`
/// alongside `head_buf` and the third code triggers `cand_buf` replacement-peak
/// overlap (`32 + 32 + 64 = 128 KiB`, settling to `96 KiB`).
fn build_sparse_uncached_long_derived_fixture() -> (
    DictValuesSlice,
    crate::oracle::fused::dictionary::front_light::SliceCodeCounter,
    [String; 3],
) {
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let host_a = format!("a-{}.example", "x".repeat(32_768 - 10));
    let host_b = format!("b-{}.example", "y".repeat(32_768 - 10));
    let host_c = format!("c-{}.example", "z".repeat(65_536 - 10));
    assert_eq!(host_a.len(), 32_768);
    assert_eq!(host_b.len(), 32_768);
    assert_eq!(host_c.len(), 65_536);

    let mut urls: Vec<String> = (0..128)
        .map(|i| format!("http://untouched-{i}.invalid/never"))
        .collect();
    urls[0] = format!("https://www.{host_a}/p0");
    urls[1] = format!("http://{host_b}/p1");
    urls[2] = format!("https://{host_c}/p2");
    let dict_slice = DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter_str(
            urls.iter().map(String::as_str),
        ),
        validity: vortex::mask::Mask::new_true(urls.len()),
    };

    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(urls.len());
    let codes: [u32; 4] = [0, 1, 2, 0];
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count sparse long codes");
    assert!(!counter.is_dense());
    assert_eq!(counter.live_code_count(), 3);
    (dict_slice, counter, [host_a, host_b, host_c])
}

/// Runs one sparse uncached long-derived flush under a `budget`-byte
/// [`PeakTrackingPool`], returning `Ok((peak_reserved, post_flush_reserved, counts))`
/// or `Err(DataFusionError)` after asserting zero residual pool bytes on drop.
fn run_sparse_long_flush_with_budget(
    dict_slice: &DictValuesSlice,
    counter: &crate::oracle::fused::dictionary::front_light::SliceCodeCounter,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    budget: usize,
) -> datafusion::error::Result<(usize, usize, HashMap<Option<String>, i64>)> {
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        budget,
    ))));
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
    let outcome = {
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        let mut res = FusedReservation::new("sparse_long_buf", &pool_dyn);
        let r = acc.consume_live_codes_with_reservation(
            dict_slice.clone(),
            counter,
            flush_ctx,
            Some((&mut res, 0)),
        );
        match r {
            Ok(()) => Ok((
                peak_pool.peak_reserved(),
                pool_dyn.reserved(),
                emit_derived_counts(&acc),
            )),
            Err(err) => {
                assert!(acc.len() < 3);
                Err(err)
            }
        }
    };
    assert_eq!(pool_dyn.reserved(), 0);
    outcome
}

/// Verifies zero-copy borrowed direct fold on long `VarBinView` derived keys
/// (avoiding intermediate `head_buf`/`cand_buf` copies) AND stepped OOM
/// refusal + exact recovery across `replace_admitted_byte_buf` replacement-peak
/// growth on a streamed `FrontCodedFingerprints` dictionary with 32 KiB ->
/// 64 KiB derived keys.
#[test]
fn verify_sparse_uncached_long_derived_buf_stepped_refusal_and_recovery() {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };
    let (dict_slice, counter, [host_a, host_b, host_c]) =
        build_sparse_uncached_long_derived_fixture();
    let expected = HashMap::from([
        (Some(host_a.clone()), 2),
        (Some(host_b.clone()), 1),
        (Some(host_c.clone()), 1),
    ]);

    let (_vbv_peak, vbv_post_reserved, vbv_counts) =
        run_sparse_long_flush_with_budget(&dict_slice, &counter, &flush_ctx, 4 << 20)
            .expect("baseline borrowed sparse long flush succeeds");
    assert_eq!(vbv_counts, expected);
    // Borrowed direct fold on VarBinView requires zero 32 KiB/64 KiB scratch
    // copies (`head_buf`/`cand_buf`), succeeding even when budget leaves only
    // 8 KiB above the retained accumulator + pinned dictionary footprint.
    let tight_vbv_budget = vbv_post_reserved.saturating_add(8 * 1024);
    let (tight_vbv_peak, _, tight_vbv_counts) =
        run_sparse_long_flush_with_budget(&dict_slice, &counter, &flush_ctx, tight_vbv_budget)
            .expect("borrowed direct fold must succeed without 32/64 KiB scratch buffers");
    assert!(tight_vbv_peak <= tight_vbv_budget);
    assert_eq!(tight_vbv_counts, expected);

    let mut fc_urls: Vec<String> = (0..128)
        .map(|i| format!("http://untouched-{i}.invalid/never"))
        .collect();
    fc_urls[0] = format!("https://www.{host_a}/p0");
    fc_urls[1] = format!("http://{host_b}/p1");
    fc_urls[2] = format!("https://{host_c}/p2");
    let fc_refs: Vec<Option<&str>> = fc_urls.iter().map(|s| Some(s.as_str())).collect();
    let build_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let fc_entry = build_front_coded_entry_for_derived_test(&fc_refs, &build_pool);
    let fc_slice = DictValuesSlice::FrontCodedFingerprints(fc_entry);

    // Run with a 128 KiB budget so optional `rep_arena` pre-admission is
    // bypassed and `exact_peak` pins the exact `head_buf` 32 KiB -> 64 KiB
    // replacement-peak overlap (~99 KiB).
    let (exact_peak, post_reserved, fc_counts) =
        run_sparse_long_flush_with_budget(&fc_slice, &counter, &flush_ctx, 128 * 1024)
            .expect("streamed sparse long flush succeeds");
    assert!(
        exact_peak >= 96 * 1024,
        "streamed peak ({exact_peak}) must cover 32 KiB -> 64 KiB replacement overlap"
    );
    assert!(
        post_reserved < exact_peak.saturating_sub(64 * 1024),
        "streamed scratch buffers must release on drop: reserved={post_reserved} peak={exact_peak}"
    );
    assert_eq!(fc_counts, expected);

    for budget in [
        exact_peak.saturating_sub(96 * 1024),
        exact_peak.saturating_sub(16 * 1024),
        exact_peak.saturating_sub(1),
    ] {
        let err = run_sparse_long_flush_with_budget(&fc_slice, &counter, &flush_ctx, budget)
            .expect_err("budget below streamed buffer admission boundary must refuse");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    }

    let (recovered_peak, _, recovered_counts) =
        run_sparse_long_flush_with_budget(&fc_slice, &counter, &flush_ctx, exact_peak)
            .expect("exact streamed replacement-peak budget succeeds");
    assert_eq!(recovered_peak, exact_peak);
    assert_eq!(recovered_counts, expected);
    drop(fc_slice);
    assert_eq!(build_pool.reserved(), 0);
}

/// Builds a dense nullable dictionary with `dict_len` entries (`valid_len`
/// valid URLs across 4 hosts, the rest SQL `NULL`) and its counted
/// [`SliceCodeCounter`].
fn build_nullable_local_fold_fixture(
    dict_len: usize,
    valid_len: usize,
) -> (
    DictValuesSlice,
    crate::oracle::fused::dictionary::front_light::SliceCodeCounter,
) {
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let entries: Vec<Option<String>> = (0..dict_len)
        .map(|i| {
            (i < valid_len).then(|| format!("https://www.nullable-host-{}.example/p{i}", i % 4))
        })
        .collect();
    let dict_slice = DictValuesSlice::VarBinView {
        values: vortex::array::arrays::VarBinViewArray::from_iter(
            entries,
            vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::Nullable),
        ),
        validity: vortex::mask::Mask::from_iter((0..dict_len).map(|i| i < valid_len)),
    };
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(dict_len);
    let codes: Vec<u32> = (0..dict_len)
        .map(|i| u32::try_from(i).expect("fits u32"))
        .collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count all nullable dict codes");
    assert!(counter.is_dense());
    assert_eq!(counter.live_code_count(), dict_len);
    (dict_slice, counter)
}

/// Verifies that direct single-pass derived-key folding over a dense nullable
/// dictionary does not allocate an intermediate `valid_touched` vector,
/// accumulates exact SQL `NULL` and non-null host counts, and settles
/// `pool.reserved()` to `0`.
#[test]
fn verify_nullable_dict_local_fold_charges_full_valid_touched_capacity() {
    use super::DerivedDictKeyCache;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    const DICT_LEN: usize = 4_096;
    const VALID_LEN: usize = 512;

    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };
    let (dict_slice, counter) = build_nullable_local_fold_fixture(DICT_LEN, VALID_LEN);

    let cache_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&cache_pool)));

    let fold_peak = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        4 << 20,
    ))));
    let fold_dyn: Arc<dyn MemoryPool> = Arc::clone(&fold_peak) as Arc<dyn MemoryPool>;
    {
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        acc.set_derived_key_cache(Some(Arc::clone(&cache)));
        let mut res = FusedReservation::new("nullable_local_fold", &fold_dyn);
        acc.consume_live_codes_with_reservation(
            dict_slice,
            &counter,
            &flush_ctx,
            Some((&mut res, 0)),
        )
        .expect("nullable direct fold succeeds");
        let avoided_valid_touched = DICT_LEN * size_of::<u32>();
        let transient_overhead = fold_peak
            .peak_reserved()
            .saturating_sub(acc.allocated_bytes());
        assert!(
            transient_overhead < avoided_valid_touched,
            "direct nullable fold must not allocate valid_touched ({avoided_valid_touched} B), got overhead={transient_overhead} (peak={} acc={})",
            fold_peak.peak_reserved(),
            acc.allocated_bytes()
        );
        assert_eq!(cache.hit_miss_counts(), (0, 0));
        let counts = emit_derived_counts(&acc);
        assert_eq!(
            counts.get(&None),
            Some(&i64::try_from(DICT_LEN - VALID_LEN).expect("fits i64"))
        );
        for h in 0..4 {
            assert_eq!(
                counts.get(&Some(format!("nullable-host-{h}.example"))),
                Some(&i64::try_from(VALID_LEN / 4).expect("fits i64"))
            );
        }
        acc.clear_derived_key_cache();
    }
    drop(cache);
    assert_eq!(fold_dyn.reserved(), 0);
    assert_eq!(cache_pool.reserved(), 0);
}

/// Verifies that [`super::derived_cache::fp128_with_primary`] produces
/// bit-for-bit identical 128-bit fingerprints to
/// [`crate::oracle::vortex_scan::fp128_bytes`] while reusing the primary hash.
#[test]
fn verify_fp128_with_primary_matches_fp128_bytes() {
    use super::derived_cache::{DERIVED_FP128_SECONDARY_SEED, fp128_with_primary};
    use crate::oracle::vortex_scan::fp128_bytes;
    use datafusion::common::hash_utils::LocalByteHasher;

    let secondary = LocalByteHasher::with_seed(DERIVED_FP128_SECONDARY_SEED);
    let long_s = "a".repeat(257);
    let samples: [&[u8]; 6] = [
        b"",
        b"example.com",
        b"sub.domain-123.co.uk",
        "日本語-host.example".as_bytes(),
        b"0123456789abcdef0123456789abcdef",
        long_s.as_bytes(),
    ];
    for bytes in samples {
        let [want_lo, want_hi] = fp128_bytes(bytes);
        let got = fp128_with_primary(want_lo, &secondary, bytes);
        assert_eq!(got, [want_lo, want_hi]);
    }
}

/// Full-aggregate row payload: `(count, avg_byte_bits, avg_char_bits, min, max)`.
type DerivedFullAggValue = (i64, u64, u64, Option<String>, Option<String>);

/// Map from optional derived key to [`DerivedFullAggValue`] for direct-fold parity checks.
type DerivedFullAggRows = HashMap<Option<String>, DerivedFullAggValue>;

/// Emits `(key -> (count, avg_byte_bits, avg_char_bits, min, max))` for
/// direct-fold parity checks.
fn extract_derived_full_agg_rows(acc: &DictGroupAccumulator) -> DerivedFullAggRows {
    use arrow::array::Float64Array;

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
        Field::new("ab", DataType::Float64, true),
        Field::new("ac", DataType::Float64, true),
        Field::new("mn", DataType::Utf8, true),
        Field::new("mx", DataType::Utf8, true),
    ]));
    let batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    let ks = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("k");
    let cs = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c");
    let abs = batch
        .column(2)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("ab");
    let acs = batch
        .column(3)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("ac");
    let mns = batch
        .column(4)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("mn");
    let mxs = batch
        .column(5)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("mx");
    let mut out = HashMap::new();
    for i in 0..batch.num_rows() {
        let k = (!ks.is_null(i)).then(|| ks.value(i).to_owned());
        let mn = (!mns.is_null(i)).then(|| mns.value(i).to_owned());
        let mx = (!mxs.is_null(i)).then(|| mxs.value(i).to_owned());
        out.insert(
            k,
            (
                cs.value(i),
                abs.value(i).to_bits(),
                acs.value(i).to_bits(),
                mn,
                mx,
            ),
        );
    }
    out
}

/// Builds a cache-backed [`DictValuesSlice::Flat`] from string entries.
fn build_cached_flat_slice_for_test(
    entries: &[Option<&str>],
    is_sorted: bool,
    tag: u32,
) -> DictValuesSlice {
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, NullableFlatDict, ObjectIdentity,
        RetainedFlatDict,
    };

    let cache = ImmutableFileCache::new(4 << 20, None);
    let key = FlatDictKey {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        object: ObjectIdentity::from_path(
            &format!("warehouse/hits/direct_fold_{tag}.vortex"),
            None,
        ),
        col_id: tag,
        dict_slice_id: 0,
    };
    let mut offsets = vec![0_u32];
    let mut bytes = Vec::new();
    let mut has_null = false;
    let mut valid_bits = vortex::buffer::BitBufferMut::new_set(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        if let Some(s) = entry {
            bytes.extend_from_slice(s.as_bytes());
        } else {
            has_null = true;
            valid_bits.unset(idx);
        }
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted,
        empty_code: None,
        is_binary: false,
    };
    if has_null {
        let nullable = NullableFlatDict {
            flat,
            validity: Some(valid_bits.freeze()),
        };
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_nullable_flat_dict_cancellable(key, 8192, None, || Ok::<_, ()>(nullable))
            .expect("cache nullable flat dict")
        else {
            panic!("expected cached nullable flat dict");
        };
        DictValuesSlice::Flat(RetainedFlatDict::CachedNullable(entry))
    } else {
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_flat_dict_cancellable(key, 8192, None, || Ok::<_, ()>(flat))
            .expect("cache flat dict")
        else {
            panic!("expected cached flat dict");
        };
        DictValuesSlice::Flat(RetainedFlatDict::Cached(entry))
    }
}

/// Verifies forced 64-bit hash collision splitting through
/// [`super::DerivedFpGroupKeys::intern_derived_bytes_fast`].
fn assert_intern_derived_bytes_fast_collision_split(flat_slice: DictValuesSlice) {
    use super::DerivedRepResolveScratch;
    use super::derived_cache::{DERIVED_FP128_SECONDARY_SEED, FastDerivedKey};
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use datafusion::common::hash_utils::LocalByteHasher;

    let pattern = PrefixDelimPattern { strip_www: true };
    let mut keys = DerivedFpGroupKeys::new(pattern);
    let mut reg = DictRegistry::default();
    let slot = reg.register(flat_slice);
    let secondary = LocalByteHasher::with_seed(DERIVED_FP128_SECONDARY_SEED);
    let mut scratch = DerivedRepResolveScratch::default();
    let forced_lo = 0xDEAD_BEEF_CAFE_BABE_u64;
    let (id_a, new_a) = keys
        .intern_derived_bytes_fast(
            FastDerivedKey {
                fp_lo: forced_lo,
                bytes: b"zeta.example",
                rep: DerivedFpRep::DictCode { slot, code: 0 },
            },
            &secondary,
            &reg,
            &mut scratch,
            true,
        )
        .expect("intern a");
    let (id_a2, new_a2) = keys
        .intern_derived_bytes_fast(
            FastDerivedKey {
                fp_lo: forced_lo,
                bytes: b"zeta.example",
                rep: DerivedFpRep::DictCode { slot, code: 3 },
            },
            &secondary,
            &reg,
            &mut scratch,
            true,
        )
        .expect("intern a repeat");
    let (id_b, new_b) = keys
        .intern_derived_bytes_fast(
            FastDerivedKey {
                fp_lo: forced_lo,
                bytes: b"alpha.example",
                rep: DerivedFpRep::DictCode { slot, code: 2 },
            },
            &secondary,
            &reg,
            &mut scratch,
            true,
        )
        .expect("intern b colliding fp_lo");
    assert!(new_a && !new_a2 && new_b && id_a2 == id_a && id_b != id_a && keys.len() == 2);
}

/// Verifies direct single-pass folding over a sorted `FlatDict` collapses
/// adjacent identical hosts into exactly one derived key intern per host.
///
/// # Panics
///
/// Panics if tile counting, direct folding, or intern-count assertions fail.
fn assert_sorted_flat_direct_fold(
    aggs: &[DictGroupAggKind],
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let mut sorted_urls: Vec<String> = (0..8_usize)
        .flat_map(|h| {
            (0..16_usize).map(move |p| format!("https://host{h:02}.example/path/{p:02}/\u{00fc}"))
        })
        .collect();
    sorted_urls.sort();
    let sorted_refs: Vec<Option<&str>> = sorted_urls.iter().map(|s| Some(s.as_str())).collect();
    let flat_sorted = build_cached_flat_slice_for_test(&sorted_refs, true, 1);
    let mut sorted_counter = SliceCodeCounter::default();
    sorted_counter.prepare_for_dict(sorted_urls.len());
    let sorted_codes: Vec<u32> = (0..sorted_urls.len())
        .flat_map(|i| {
            let c = u32::try_from(i).expect("fits");
            [c, c]
        })
        .collect();
    sorted_counter
        .consume_tile(PrimitiveTile {
            values: &sorted_codes,
            validity: TileValidity::AllValid,
        })
        .expect("count sorted flat");
    let mut acc_sorted = DictGroupAccumulator::new(aggs);
    let mut res_sorted = FusedReservation::new("flat_sorted", pool);
    acc_sorted
        .consume_live_codes_with_reservation(
            flat_sorted,
            &sorted_counter,
            flush_ctx,
            Some((&mut res_sorted, 0)),
        )
        .expect("sorted flat direct fold");
    assert_eq!(acc_sorted.derived_key_interns(), 8);
}

/// Verifies direct single-pass folding over sorted `FlatDict` (adjacent host
/// collapse + sorted integer extrema), unsorted nullable `FlatDict` (byte-wise
/// extrema + byte/char length sums + NULL group), and forced 64-bit collision
/// splitting via [`super::DerivedFpGroupKeys::intern_derived_bytes_fast`].
#[test]
fn verify_direct_single_pass_fold_flat_sorted_unsorted_and_collisions() {
    use super::LengthMetric;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::ArrayRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };
    let aggs = vec![
        DictGroupAggKind::CountStar,
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
        DictGroupAggKind::MaxSameCol {
            data_type: DataType::Utf8,
        },
    ];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    assert_sorted_flat_direct_fold(&aggs, &flush_ctx, &pool);

    let unsorted_entries: Vec<Option<&str>> = vec![
        Some("https://www.zeta.example/z9"),
        None,
        Some("http://alpha.example/a9/\u{2603}"),
        Some("https://zeta.example/a0"),
        Some("http://www.alpha.example/b1"),
        Some(""),
        Some("not-a-url"),
        None,
    ];
    let flat_unsorted = build_cached_flat_slice_for_test(&unsorted_entries, false, 2);
    let mut unsorted_counter = SliceCodeCounter::default();
    unsorted_counter.prepare_for_dict(unsorted_entries.len());
    let unsorted_codes: [u32; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 0, 2, 3, 1];
    unsorted_counter
        .consume_tile(PrimitiveTile {
            values: &unsorted_codes,
            validity: TileValidity::AllValid,
        })
        .expect("count unsorted flat");
    let mut acc_unsorted = DictGroupAccumulator::new(&aggs);
    let mut res_unsorted = FusedReservation::new("flat_unsorted", &pool);
    acc_unsorted
        .consume_live_codes_with_reservation(
            flat_unsorted.clone(),
            &unsorted_counter,
            &flush_ctx,
            Some((&mut res_unsorted, 0)),
        )
        .expect("unsorted flat direct fold");

    let flat_rows: Vec<Option<&str>> = unsorted_codes
        .iter()
        .map(|&c| unsorted_entries[c as usize])
        .collect();
    let arrow_arr: ArrayRef = Arc::new(StringArray::from(flat_rows));
    let mut expected_acc = DictGroupAccumulator::new(&aggs);
    expected_acc
        .consume_fallback_arrow(&arrow_arr, None, &source_field, Some(&key_expr), None)
        .expect("fallback unsorted");
    assert_eq!(
        extract_derived_full_agg_rows(&acc_unsorted),
        extract_derived_full_agg_rows(&expected_acc)
    );
    assert_intern_derived_bytes_fast_collision_split(flat_unsorted);

    drop((acc_unsorted, res_unsorted, expected_acc));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that sparse `FlatDict` derived folding skips scanning the entire
/// flat dictionary payload for newlines (`flat_full_newline_scans() == 0`),
/// bounds intern work by live codes, and still produces bit-identical results
/// on live entries containing embedded newlines (while dense folds execute one
/// full-payload scan).
fn verify_sparse_flat_direct_fold_skips_full_newline_scan() {
    use super::derived_cache::{flat_full_newline_scans, reset_flat_full_newline_scans};
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::ArrayRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    const D: usize = 4_096;
    const SPARSE_TILE: [u32; 9] = [1, 17, 17, 1_024, 2_048, 3_072, 4_090, 1, 2_048];

    let (_, _, source_field, key_expr) = build_derived_test_dicts_and_expr();
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };
    let mut owned_entries: Vec<String> = (0..D)
        .map(|i| match i {
            17 => "https://www.nl-host.example/line1\nline2".to_owned(),
            _ if i % 2 == 0 => format!("http://host-{:02}.example/p/{i}\nuntouched-tail", i % 8),
            _ => format!("https://www.host-{:02}.example/p/{i}", i % 8),
        })
        .collect();
    owned_entries[1] = "https://www.host-01.example/a".to_owned();
    let opt_refs: Vec<Option<&str>> = owned_entries.iter().map(|s| Some(s.as_str())).collect();
    let flat_slice = build_cached_flat_slice_for_test(&opt_refs, false, 77);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let aggs = [DictGroupAggKind::CountStar];

    let mut sparse_counter = SliceCodeCounter::default();
    sparse_counter.prepare_for_dict(D);
    sparse_counter
        .consume_tile(PrimitiveTile {
            values: &SPARSE_TILE,
            validity: TileValidity::AllValid,
        })
        .expect("count sparse flat codes");
    assert!(!sparse_counter.is_dense());

    let mut sparse_acc = DictGroupAccumulator::new(&aggs);
    let mut sparse_res = FusedReservation::new("sparse_flat_nl", &pool);
    reset_flat_full_newline_scans();
    sparse_acc
        .consume_live_codes_with_reservation(
            flat_slice.clone(),
            &sparse_counter,
            &flush_ctx,
            Some((&mut sparse_res, 0)),
        )
        .expect("sparse flat direct fold");
    assert_eq!(flat_full_newline_scans(), 0);
    assert!(sparse_acc.derived_key_interns() <= 6);

    let sparse_rows: Vec<Option<&str>> =
        SPARSE_TILE.iter().map(|&c| opt_refs[c as usize]).collect();
    let sparse_arrow: ArrayRef = Arc::new(StringArray::from(sparse_rows));
    let mut expected_sparse = DictGroupAccumulator::new(&aggs);
    expected_sparse
        .consume_fallback_arrow(&sparse_arrow, None, &source_field, Some(&key_expr), None)
        .expect("fallback sparse flat");
    assert_eq!(
        emit_derived_counts(&sparse_acc),
        emit_derived_counts(&expected_sparse)
    );

    let mut dense_counter = SliceCodeCounter::default();
    dense_counter.prepare_for_dict(D);
    let dense_codes: Vec<u32> = (0..u32::try_from(D).expect("fits u32")).collect();
    dense_counter
        .consume_tile(PrimitiveTile {
            values: &dense_codes,
            validity: TileValidity::AllValid,
        })
        .expect("count dense flat codes");
    assert!(dense_counter.is_dense());

    let mut dense_acc = DictGroupAccumulator::new(&aggs);
    let mut dense_res = FusedReservation::new("dense_flat_nl", &pool);
    reset_flat_full_newline_scans();
    dense_acc
        .consume_live_codes_with_reservation(
            flat_slice,
            &dense_counter,
            &flush_ctx,
            Some((&mut dense_res, 0)),
        )
        .expect("dense flat direct fold");
    assert_eq!(flat_full_newline_scans(), 1);

    drop((
        sparse_acc,
        sparse_res,
        expected_sparse,
        dense_acc,
        dense_res,
    ));
    assert_eq!(pool.reserved(), 0);
}
