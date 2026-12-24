use std::sync::Arc;

use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use super::*;

fn eligible_input(limit: usize, offset: usize) -> TwoPassEligibilityInput {
    TwoPassEligibilityInput {
        output_mode: AggregateOutputMode::Single,
        domain_coverage: DomainCoverage::Complete,
        total_selected_files: 2,
        total_selected_partitions: 2,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: PrimaryOrderKind::CountStarDesc,
        secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
        having_clause: HavingClause::Absent,
        expression_fallibility: ExpressionFallibility::Infallible,
        limit,
        offset,
    }
}

#[test]
fn split_worker_partial_mode_and_incomplete_coverage_must_decline() {
    let mut partial_input = eligible_input(1, 0);
    partial_input.output_mode = AggregateOutputMode::Partial;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(partial_input),
        Err(TwoPassDeclineReason::SplitWorkerDomain)
    );

    let mut incomplete_input = eligible_input(1, 0);
    incomplete_input.domain_coverage = DomainCoverage::Incomplete;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(incomplete_input),
        Err(TwoPassDeclineReason::IncompleteDomainCoverage)
    );

    let mut final_input = eligible_input(2, 1);
    final_input.output_mode = AggregateOutputMode::Final;
    let spec = TwoPassAdmissionSpec::try_new(final_input).expect("Final mode eligible");
    assert_eq!(
        spec.domain_proof().output_mode(),
        AggregateOutputMode::Final
    );
    assert_eq!(spec.retention_bound(), 3);
}

#[test]
fn having_non_count_sort_bad_secondary_sort_missing_key_and_fallible_expr_decline() {
    let mut having_input = eligible_input(1, 0);
    having_input.having_clause = HavingClause::Present;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(having_input),
        Err(TwoPassDeclineReason::HasHavingPredicate)
    );

    let mut non_count_input = eligible_input(1, 0);
    non_count_input.primary_order = PrimaryOrderKind::Other;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(non_count_input),
        Err(TwoPassDeclineReason::NonCountPrimaryOrder)
    );

    let mut not_in_group_input = eligible_input(1, 0);
    not_in_group_input.scalar_key_membership = ScalarKeyMembership::OutsideFinalGroupKey;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(not_in_group_input),
        Err(TwoPassDeclineReason::ScalarKeyNotInGroupKey)
    );

    let mut bad_secondary_input = eligible_input(1, 0);
    bad_secondary_input.secondary_scalar_order = None;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(bad_secondary_input),
        Err(TwoPassDeclineReason::UnsupportedSecondaryOrder)
    );

    let mut fallible_input = eligible_input(1, 0);
    fallible_input.expression_fallibility = ExpressionFallibility::Fallible;
    assert_eq!(
        TwoPassAdmissionSpec::try_new(fallible_input),
        Err(TwoPassDeclineReason::FallibleExpression)
    );

    let overflow_input = eligible_input(usize::MAX, 1);
    assert_eq!(
        TwoPassAdmissionSpec::try_new(overflow_input),
        Err(TwoPassDeclineReason::UnsupportedAggregateShape)
    );
}

#[test]
fn metric_constants_preserve_contract() {
    assert_eq!(TWO_PASS_ADMITTED_KEYS_METRIC, "two_pass_admitted_keys");
    assert_eq!(TWO_PASS_ELIMINATED_ROWS_METRIC, "two_pass_eliminated_rows");
    assert_eq!(TWO_PASS_DECLINED_METRIC, "two_pass_declined");
}

#[test]
fn profitability_gate_declines_q14_q16_q40_q41_and_admits_profitable_composite_shapes() {
    // Q40: (URLHash: Int64, EventDate: Date32) -> all fixed -> decline.
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Int64, DataType::Date32], None),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Q41: (WindowClientWidth: Int16, WindowClientHeight: Int16) -> all fixed -> decline.
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Int16, DataType::Int16], None),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Q14: (SearchEngineID: Int16, SearchPhrase: Utf8) -> FixedPlusStr / low-card -> decline.
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Int16, DataType::Utf8], None),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Q16: (UserID: Int64, SearchPhrase: Utf8) -> FixedPlusStr -> decline.
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Int64, DataType::Utf8], None),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Pinned low-card Int16 on (Int16, Utf8, Utf8) -> decline.
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Int16, DataType::Utf8, DataType::Utf8], Some(0),),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Unpinned (Int16, Int64, Utf8, Utf8) -> skips low-card Int16 (0) and selects Int64 (1).
    assert_eq!(
        select_profitable_scalar_key(
            &[
                DataType::Int16,
                DataType::Int64,
                DataType::Utf8,
                DataType::Utf8,
            ],
            None,
        ),
        Ok(1)
    );
    // Profitable (Int64, Utf8, Utf8) -> selects Int64 (0).
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Int64, DataType::Utf8, DataType::Utf8], None,),
        Ok(0)
    );
    // Tier-1 (Utf8, Utf8) with pinned secondary scalar order -> admitted at pos 0.
    assert_eq!(
        select_profitable_scalar_key(&[DataType::Utf8, DataType::Utf8], Some(0)),
        Ok(0)
    );
}

/// Fixed-limit test memory pool whose `try_grow` refusal returns an empty
/// `ResourcesExhausted` error with zero heap allocations, isolating
/// table/prefilter allocations under `count_thread_allocations`.
#[derive(Debug)]
struct ZeroAllocLimitPool {
    limit: usize,
    reserved: std::sync::atomic::AtomicUsize,
}

impl ZeroAllocLimitPool {
    /// Creates a new zero-alloc refusal pool capped at `limit` bytes.
    fn new(limit: usize) -> Self {
        Self {
            limit,
            reserved: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl std::fmt::Display for ZeroAllocLimitPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ZeroAllocLimitPool(limit={})", self.limit)
    }
}

impl MemoryPool for ZeroAllocLimitPool {
    fn name(&self) -> &'static str {
        "ZeroAllocLimitPool"
    }

    fn grow(
        &self,
        _reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.reserved.fetch_add(additional, AtomicOrdering::SeqCst);
    }

    fn shrink(
        &self,
        _reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.reserved.fetch_sub(shrink, AtomicOrdering::SeqCst);
    }

    fn try_grow(
        &self,
        _reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        let mut cur = self.reserved.load(AtomicOrdering::SeqCst);
        loop {
            let Some(next) = cur.checked_add(additional) else {
                return Err(DataFusionError::ResourcesExhausted(String::new()));
            };
            if next > self.limit {
                return Err(DataFusionError::ResourcesExhausted(String::new()));
            }
            match self.reserved.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::SeqCst,
                AtomicOrdering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn reserved(&self) -> usize {
        self.reserved.load(AtomicOrdering::SeqCst)
    }
}

/// Verifies tight-pool pre-admission refuses BEFORE allocating table or
/// prefilter storage, while a generous pool allocates above baseline.
///
/// # Panics
///
/// Panics if refusal allocates beyond baseline or reservations do not settle.
fn assert_flat_u64_admit_pre_admission_and_non_vacuity() {
    let tight_keys = vec![1_u64];
    let (_, _, exact_bytes, filter_bytes) =
        numeric_admit_layout(tight_keys.len()).expect("numeric size fits");
    let est_bytes = tight_keys
        .capacity()
        .saturating_mul(size_of::<u64>())
        .saturating_add(exact_bytes)
        .saturating_add(filter_bytes);
    let baseline_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(32));
    let mut baseline_res = FusedReservation::new("test_tight_admit", &baseline_pool);
    let (baseline_out, baseline_refusal_allocs) =
        crate::fused::test_support::count_thread_allocations(|| baseline_res.sync_exact(est_bytes));
    assert!(matches!(
        baseline_out,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(baseline_refusal_allocs, 0);
    drop(baseline_res);
    assert_eq!(baseline_pool.reserved(), 0);

    let tight: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(32));
    let tight_res = FusedReservation::new("test_tight_admit", &tight);
    let (refused_out, refused_allocs) =
        crate::fused::test_support::count_thread_allocations(|| {
            FlatU64AdmitSet::try_from_keys(tight_keys, false, 0, tight_res, None)
        });
    let err = refused_out
        .err()
        .expect("32 B pool must refuse FlatU64AdmitSet pre-admission");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(
        refused_allocs, baseline_refusal_allocs,
        "refused FlatU64AdmitSet::try_from_keys must perform zero table/prefilter \
         allocations beyond sync_exact refusal baseline (got {refused_allocs}, baseline {baseline_refusal_allocs})"
    );
    assert_eq!(tight.reserved(), 0);

    let generous: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(1024 * 1024));
    let generous_keys: Vec<u64> = (0..64).collect();
    let generous_res = FusedReservation::new("test_generous_admit", &generous);
    let (generous_out, generous_allocs) =
        crate::fused::test_support::count_thread_allocations(|| {
            FlatU64AdmitSet::try_from_keys(generous_keys, false, 0, generous_res, None)
        });
    let generous_set = generous_out.expect("generous pool must admit FlatU64AdmitSet");
    assert!(
        generous_allocs > baseline_refusal_allocs,
        "generous FlatU64AdmitSet::try_from_keys must allocate table/prefilter above \
         refusal baseline (got {generous_allocs}, baseline {baseline_refusal_allocs})"
    );
    assert!(generous_set.is_admitted(42));
    drop(generous_set);
    assert_eq!(generous.reserved(), 0);
}

#[test]
fn compact_admit_set_pre_admits_before_alloc_and_releases_on_drop() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    {
        let set = FlatU64AdmitSet::try_from_keys(
            vec![
                10_i64.cast_unsigned(),
                42_i64.cast_unsigned(),
                (-7_i64).cast_unsigned(),
            ],
            true,
            15,
            FusedReservation::new("test_i64_admit", &pool),
            None,
        )
        .expect("admit i64 set");
        let i64_set = CompactAdmitSet::I64(set);
        assert!(i64_set.is_admitted_i64(42));
        assert!(i64_set.is_admitted_i64(-7));
        assert!(!i64_set.is_admitted_i64(99));
        assert!(i64_set.admit_null());
        assert_eq!(i64_set.admitted_key_count(), 4);
        assert_eq!(i64_set.eliminated_rows(), 15);
        assert!(pool.reserved() > 0);
    }
    assert_eq!(pool.reserved(), 0);

    {
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut arena = StringArena::default();
        let keys = vec![
            HashedStringKey::from_bytes(b"short", &mut arena, &hasher),
            HashedStringKey::from_bytes(b"long_out_of_line_string_key_value", &mut arena, &hasher),
        ];
        let set = FlatBytesAdmitSet::try_from_owned_keys(
            keys,
            arena,
            false,
            50,
            FusedReservation::new("test_bytes_admit", &pool),
            None,
        )
        .expect("admit bytes set");
        let bytes_set = CompactAdmitSet::Bytes(set);
        assert!(bytes_set.is_admitted_bytes(b"short"));
        assert!(bytes_set.is_admitted_bytes(b"long_out_of_line_string_key_value"));
        assert!(!bytes_set.is_admitted_bytes(b"missing"));
        assert!(!bytes_set.admit_null());
        assert_eq!(bytes_set.admitted_key_count(), 2);
        assert_eq!(bytes_set.eliminated_rows(), 50);
        assert!(pool.reserved() > 0);
    }
    assert_eq!(pool.reserved(), 0);

    assert_flat_u64_admit_pre_admission_and_non_vacuity();
}

/// Verifies [`estimate_flat_tag_table_bytes`] matches DataFusion's exact
/// `FlatTagTable::allocation_size()` across empty, small, boundary, and
/// large capacities.
#[test]
fn estimate_flat_tag_table_bytes_matches_actual_allocation_size() {
    for cap in [0, 1, 11, 12, 13, 24, 25, 100, 1024, 4096] {
        let table: FlatTagTable<u32> = FlatTagTable::with_capacity(cap);
        assert_eq!(
            estimate_flat_tag_table_bytes(cap),
            table.allocation_size(),
            "estimate must match FlatTagTable::allocation_size for cap={cap}"
        );
    }
}

/// Helper constructing a baseline [`TwoPassCostInput`] for cost-model tests.
fn test_cost_input(
    columns: &[TwoPassColumnCostInput],
    pinned_scalar_pos: Option<usize>,
    retention_bound: usize,
    estimated_rows: Option<usize>,
    memory_budget_bytes: Option<usize>,
) -> TwoPassCostInput<'_> {
    TwoPassCostInput {
        columns,
        pinned_scalar_pos,
        retention_bound,
        estimated_rows,
        has_filter: false,
        memory_budget_bytes,
        rider_col_count: 0,
        rider_work_weight: 0,
    }
}

/// Verifies [`select_profitable_scalar_key_with_cost`] uses cardinality,
/// null counts, retention bounds, and memory budgets to admit profitable
/// shapes and conservatively decline unprofitable or over-budget shapes.
#[test]
fn profitability_cost_model_uses_cardinality_nulls_retention_and_budget() {
    let base_cols = [
        TwoPassColumnCostInput {
            data_type: DataType::Int64,
            distinct_count: Some(90_000),
            null_count: Some(100),
            avg_byte_width: 8,
            is_computed: false,
        },
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
    ];
    let mem64 = Some(64 * 1024 * 1024);

    // High-NDV scalar key over 100k rows with small LIMIT+OFFSET -> profitable!
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &base_cols,
            None,
            10,
            Some(100_000),
            mem64,
        )),
        Ok(0)
    );

    // Low-NDV scalar key where every key repeats heavily -> MUST decline.
    let mut low_ndv_cols = base_cols.clone();
    low_ndv_cols[0].distinct_count = Some(1_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &low_ndv_cols,
            Some(0),
            10,
            Some(100_000),
            mem64,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );

    // High null rate (>= 50% NULLs unconditionally admitted) -> MUST decline.
    let mut high_null_cols = base_cols.clone();
    high_null_cols[0].null_count = Some(60_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &high_null_cols,
            Some(0),
            10,
            Some(100_000),
            mem64,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );

    // Retention bound >= NDV or >= estimated_rows -> MUST decline.
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &base_cols,
            Some(0),
            95_000,
            Some(100_000),
            mem64,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );

    // Uncosted huge retention bound (no row stats) -> conservatively decline.
    let uncosted_cols = [
        TwoPassColumnCostInput::from_data_type(DataType::Int64),
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
    ];
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &uncosted_cols,
            None,
            100_000,
            None,
            None,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );

    // Memory budget too tight for retention state -> decline.
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &base_cols,
            Some(0),
            10_000,
            Some(100_000),
            Some(64 * 1024),
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
}

/// Verifies `FixedPlusStr` shapes (`Q16` `UserID: Int64 + SearchPhrase: Utf8`
/// and `Q14` `SearchEngineID: Int32 + SearchPhrase: Utf8`) stay on the
/// memory-bounded single-pass grouped path and do NOT take the two-pass
/// 64-bit scalar path even on 100M-row scans or with high-NDV statistics.
#[test]
fn fixed_plus_str_q16_declines_two_pass_to_safe_grouped_path() {
    let q16_uncosted_ndv = [
        TwoPassColumnCostInput::from_data_type(DataType::Int64),
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
    ];
    // Large 100M-row scan without NDV stats (Q16) -> declines to safe grouped path.
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q16_uncosted_ndv,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: Some(100_000_000),
            has_filter: false,
            memory_budget_bytes: None,
            rider_col_count: 0,
            rider_work_weight: 0,
        }),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Tiny scan without NDV stats -> declines.
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q16_uncosted_ndv,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: Some(500),
            has_filter: false,
            memory_budget_bytes: None,
            rider_col_count: 0,
            rider_work_weight: 0,
        }),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Explicit high-NDV Q16 -> still declines to single-pass FixedPlusStr.
    let q16_high_ndv = [
        TwoPassColumnCostInput {
            data_type: DataType::Int64,
            distinct_count: Some(90_000),
            null_count: Some(0),
            avg_byte_width: 8,
            is_computed: false,
        },
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
    ];
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q16_high_ndv,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: Some(100_000),
            has_filter: false,
            memory_budget_bytes: Some(64 * 1024 * 1024),
            rider_col_count: 0,
            rider_work_weight: 0,
        }),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Q14 (SearchEngineID: Int32, SearchPhrase: Utf8) -> declines.
    let q14_int32 = [
        TwoPassColumnCostInput::from_data_type(DataType::Int32),
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
    ];
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q14_int32,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: Some(100_000_000),
            has_filter: true,
            memory_budget_bytes: None,
            rider_col_count: 0,
            rider_work_weight: 0,
        }),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
}

/// Proves that [`FlatU64AdmitSet`] (capped L1 prefilter + contiguous exact
/// slots) and [`FlatBytesAdmitSet`] ([`TwoBitPrefilter`] + [`FlatTagTable`])
/// reject non-admitted keys before exact probing (zero false negatives and
/// `>= 90%` prefilter rejection rate on misses).
#[test]
fn two_bit_prefilter_rejects_misses_before_exact_table_probe() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));

    // 1. FlatU64AdmitSet proof.
    {
        let admitted_keys: Vec<u64> = (0..512_u64).map(|i| i * 3 + 7).collect();
        let set = FlatU64AdmitSet::try_from_keys(
            admitted_keys.clone(),
            false,
            10_000,
            FusedReservation::new("test_u64_prefilter", &pool),
            None,
        )
        .expect("build FlatU64AdmitSet");

        // Reservation charges exact contiguous two-word slots plus capped prefilter.
        let (_, _, expected_exact, expected_filter) =
            numeric_admit_layout(admitted_keys.len()).expect("layout fits");
        assert!(expected_filter > 0);
        assert_eq!(pool.reserved(), expected_exact + expected_filter);

        // Zero false negatives on all admitted keys.
        for &k in &admitted_keys {
            assert!(set.is_admitted(k), "admitted key {k} must not be rejected");
        }
        assert_eq!(set.prefilter_reject_count(), 0);
        assert_eq!(set.exact_probe_count(), admitted_keys.len() as u64);

        // Probe 10,000 non-admitted keys: >= 90% must fail in prefilter
        // before touching exact contiguous slots.
        let misses = 10_000_u64;
        for i in 0..misses {
            let k = 1_000_000 + i;
            assert!(!set.is_admitted(k));
        }
        let rejects = set.prefilter_reject_count();
        let exact = set.exact_probe_count();
        assert_eq!(rejects + exact, admitted_keys.len() as u64 + misses);
        assert!(
            rejects >= (misses * 90) / 100,
            "expected >= 90% prefilter rejection on misses, got {rejects}/{misses}"
        );
    }
    assert_eq!(pool.reserved(), 0);

    // 2. FlatBytesAdmitSet proof.
    {
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut arena = StringArena::default();
        let raw_admitted: Vec<String> = (0..256).map(|i| format!("admitted_key_{i:04}")).collect();
        let keys: Vec<HashedStringKey> = raw_admitted
            .iter()
            .map(|s| HashedStringKey::from_bytes(s.as_bytes(), &mut arena, &hasher))
            .collect();
        let set = FlatBytesAdmitSet::try_from_owned_keys(
            keys,
            arena,
            false,
            5_000,
            FusedReservation::new("test_bytes_prefilter", &pool),
            None,
        )
        .expect("build FlatBytesAdmitSet");

        for s in &raw_admitted {
            assert!(set.is_admitted(s.as_bytes()));
        }
        assert_eq!(set.prefilter_reject_count(), 0);
        assert_eq!(set.exact_probe_count(), raw_admitted.len() as u64);

        let misses = 5_000_u64;
        for i in 0..misses {
            let probe = format!("absent_candidate_key_{i:06}");
            assert!(!set.is_admitted(probe.as_bytes()));
        }
        let rejects = set.prefilter_reject_count();
        let exact = set.exact_probe_count();
        assert_eq!(rejects + exact, raw_admitted.len() as u64 + misses);
        assert!(
            rejects >= (misses * 90) / 100,
            "expected >= 90% bytes prefilter rejection on misses, got {rejects}/{misses}"
        );
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that cheap rider-free computed mixed grouping (Q18-like)
/// declines when selectivity is unknown or low-elimination, admits only
/// under credible high-elimination NDV, and preserves Q32-style shapes
/// carrying deferred scalar riders.
#[test]
fn admission_computed_mixed_requires_high_elimination_evidence_and_preserves_q32() {
    let mut q18_cols = [
        TwoPassColumnCostInput {
            data_type: DataType::Int64,
            distinct_count: None,
            null_count: None,
            avg_byte_width: 8,
            is_computed: false,
        },
        TwoPassColumnCostInput {
            data_type: DataType::Int32,
            distinct_count: None,
            null_count: None,
            avg_byte_width: 4,
            is_computed: true,
        },
        TwoPassColumnCostInput::from_data_type(DataType::Utf8),
    ];
    // Unknown NDV (large or uncosted) -> declines speculative two-pass.
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &q18_cols,
            None,
            10,
            Some(100_000_000),
            None,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(&q18_cols, None, 10, None, None)),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // Low-elimination NDV (Q18 ~17.6M/100M and ~60k/100k) -> declines.
    q18_cols[0].distinct_count = Some(17_630_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &q18_cols,
            None,
            10,
            Some(100_000_000),
            None,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    q18_cols[0].distinct_count = Some(60_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &q18_cols,
            None,
            10,
            Some(100_000),
            None,
        )),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
    // High-elimination NDV (~90% singletons) -> admits two-pass.
    q18_cols[0].distinct_count = Some(95_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&test_cost_input(
            &q18_cols,
            None,
            10,
            Some(100_000),
            None,
        )),
        Ok(0)
    );
}

/// Verifies Q32-style shapes with deferred scalar riders remain admitted
/// when NDV is high or uncosted and decline only when NDV shows poor
/// elimination.
#[test]
fn admission_preserves_q32_rider_shapes_and_declines_low_ndv() {
    let q32_uncosted = [
        TwoPassColumnCostInput::from_data_type(DataType::Int64),
        TwoPassColumnCostInput::from_data_type(DataType::Int32),
    ];
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q32_uncosted,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: None,
            has_filter: false,
            memory_budget_bytes: None,
            rider_col_count: 2,
            rider_work_weight: 20,
        }),
        Ok(0)
    );

    let mut q32_costed = q32_uncosted.clone();
    q32_costed[0].distinct_count = Some(95_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q32_costed,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: Some(100_000),
            has_filter: false,
            memory_budget_bytes: None,
            rider_col_count: 2,
            rider_work_weight: 20,
        }),
        Ok(0)
    );

    q32_costed[0].distinct_count = Some(1_000);
    assert_eq!(
        select_profitable_scalar_key_with_cost(&TwoPassCostInput {
            columns: &q32_costed,
            pinned_scalar_pos: None,
            retention_bound: 10,
            estimated_rows: Some(100_000),
            has_filter: false,
            memory_budget_bytes: None,
            rider_col_count: 2,
            rider_work_weight: 20,
        }),
        Err(TwoPassDeclineReason::UnprofitableShape)
    );
}
