//! Prepared-tile fused physical execution engine for Vortex-backed Oracle plans.
//!
//! This module replaces the legacy `vortex_engine` execution path incrementally
//! across Journeys 3.2–3.6. Journey 3.2 owns scalar zero-group-key
//! `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` execution over [`vortex::encodings::fastlanes::PreparedPrimitive`]
//! tiles with reusable `<=1,024`-value scratch buffers and zero per-tile heap
//! allocations.

pub(crate) mod admission;
pub mod aggregate;
pub(crate) mod aggregate_exec;
#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod cost_contracts;
pub mod dictionary;
pub(crate) mod distinct_exec;
pub(crate) mod grouped_exec;
pub(crate) mod keys;
pub(crate) mod memory;
pub mod merge;
pub(crate) mod planner;
pub(crate) mod scan;
#[cfg(test)]
mod settlement_tests;
pub mod spec;
#[cfg(test)]
pub(crate) mod test_support;
pub mod top_k;
pub mod top_k_scan;
pub(crate) mod two_pass_exec;
pub(crate) mod unordered_limit;
pub(crate) mod unordered_limit_exec;

/// Scoped cross-thread worker hot-loop span observer available under both unit
/// tests and `test-support` without installing a `#[global_allocator]`.
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod worker_span {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    thread_local! {
        /// Nesting depth of active [`run_in_worker_hot_loop_scope`] regions on
        /// the current thread.
        static WORKER_HOT_LOOP_DEPTH: Cell<usize> = const { Cell::new(0) };
    }

    /// Whether a [`WorkerSpanScope`] is currently observing worker hot-loop spans.
    static WORKER_SPAN_ACTIVE: AtomicBool = AtomicBool::new(false);

    /// Aggregated top-level worker hot-loop spans entered across all worker
    /// threads while [`WORKER_SPAN_ACTIVE`] is `true`.
    static WORKER_SPAN_COUNT: AtomicUsize = AtomicUsize::new(0);

    /// Process-wide async mutex serializing [`WorkerSpanScope`] owners so
    /// concurrent callers never interleave span counts.
    static WORKER_SPAN_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// RAII guard decrementing [`WORKER_HOT_LOOP_DEPTH`] on exit or unwind.
    struct WorkerHotLoopDepthGuard;

    impl Drop for WorkerHotLoopDepthGuard {
        fn drop(&mut self) {
            let _ = WORKER_HOT_LOOP_DEPTH.try_with(|depth| {
                depth.set(depth.get().saturating_sub(1));
            });
        }
    }

    /// Scoped cross-thread observer counting top-level worker hot-loop spans
    /// entered inside concrete fused operators without installing a global
    /// allocator.
    ///
    /// Serialized across concurrent callers via an async mutex and disabled
    /// automatically on drop.
    pub struct WorkerSpanScope {
        /// Exclusive guard preventing concurrent overlapping span scopes.
        _lock: tokio::sync::MutexGuard<'static, ()>,
    }

    impl WorkerSpanScope {
        /// Acquires exclusive ownership of the worker-span observer, resets
        /// the observed span counter to zero, and activates recording.
        pub async fn enter() -> Self {
            let lock = WORKER_SPAN_MUTEX.lock().await;
            WORKER_SPAN_COUNT.store(0, Ordering::SeqCst);
            WORKER_SPAN_ACTIVE.store(true, Ordering::SeqCst);
            Self { _lock: lock }
        }

        /// Resets the observed span counter to zero while keeping the scope active.
        pub fn reset(&self) {
            WORKER_SPAN_COUNT.store(0, Ordering::SeqCst);
        }

        /// Returns total top-level worker hot-loop spans entered across all
        /// worker threads since this scope was entered (or last reset).
        #[must_use]
        pub fn observed_spans(&self) -> usize {
            WORKER_SPAN_COUNT.load(Ordering::SeqCst)
        }
    }

    impl Drop for WorkerSpanScope {
        fn drop(&mut self) {
            WORKER_SPAN_ACTIVE.store(false, Ordering::SeqCst);
        }
    }

    /// Returns `true` when the current thread is inside an active
    /// [`run_in_worker_hot_loop_scope`] region.
    #[cfg(test)]
    #[inline]
    pub(crate) fn in_worker_hot_loop() -> bool {
        WORKER_HOT_LOOP_DEPTH
            .try_with(|depth| depth.get() > 0)
            .unwrap_or(false)
    }

    /// Runs `f` inside a worker hot-loop span observation region.
    ///
    /// When a [`WorkerSpanScope`] (or, in unit tests, `WorkerAllocScope`) is
    /// active, entering a top-level region on the current thread increments the
    /// active span counter(s). When no scope is active, executes `f` with a
    /// single relaxed/acquire atomic load and zero heap allocation.
    pub(crate) fn run_in_worker_hot_loop_scope<R>(f: impl FnOnce() -> R) -> R {
        let span_active = WORKER_SPAN_ACTIVE.load(Ordering::Acquire);
        #[cfg(test)]
        let alloc_active = super::test_support::is_worker_alloc_scope_active();
        #[cfg(not(test))]
        let alloc_active = false;
        if !span_active && !alloc_active {
            return f();
        }
        let prev_depth = WORKER_HOT_LOOP_DEPTH.with(|depth| {
            let prev = depth.get();
            depth.set(prev.saturating_add(1));
            prev
        });
        if prev_depth == 0 {
            if span_active {
                WORKER_SPAN_COUNT.fetch_add(1, Ordering::AcqRel);
            }
            #[cfg(test)]
            if alloc_active {
                super::test_support::record_worker_alloc_scope_span_and_inject();
            }
        }
        let _guard = WorkerHotLoopDepthGuard;
        f()
    }
}

/// Zero-cost release-build pass-through for [`worker_span`].
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod worker_span {
    /// Executes `f` directly with zero overhead outside test builds.
    #[inline]
    pub(crate) fn run_in_worker_hot_loop_scope<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use self::worker_span::WorkerSpanScope;

pub(crate) use self::aggregate_exec::FusedScalarAggregateExec;
pub(crate) use self::distinct_exec::FusedDistinctRidersExec;
#[cfg(feature = "test-support")]
pub use self::distinct_exec::{
    CompositeDistinctObservation, TopKMultiRunMergeObservation, observe_composite_distinct_topk,
    observe_top_k_multi_run_merge, observe_top_k_scan_plan_admission,
    warm_composite_distinct_fixtures,
};
pub(crate) use self::grouped_exec::FusedDictGroupExec;
pub(crate) use self::planner::{fuse_vortex_plans, fuse_worker_vortex_plans};
#[cfg(feature = "test-support")]
pub use crate::storage::dictionary::diagnostics::{DictLifecycleScope, DictLifecycleSnapshot};

/// Estimates the backing byte footprint of a flat-tag table for `cap` buckets
/// under `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub const fn estimate_flat_tag_table_bytes(cap: usize) -> usize {
    self::memory::estimate_flat_tag_table_bytes(cap)
}

/// Fuses eligible Vortex physical plans under `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn fuse_vortex_plans_for_test(
    plan: std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan> {
    self::planner::fuse_vortex_plans(plan)
}

/// Depth-first search returning the first node in `plan` whose concrete type
/// downcasts to `T`.
#[cfg(feature = "test-support")]
fn find_fused_operator<T: datafusion::physical_plan::ExecutionPlan + 'static>(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    if plan.downcast_ref::<T>().is_some() {
        return Some(std::sync::Arc::clone(plan));
    }
    for child in plan.children() {
        if let Some(found) = find_fused_operator::<T>(child) {
            return Some(found);
        }
    }
    None
}

/// Extracts a concrete [`FusedScalarAggregateExec`] node from `plan` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn extract_fused_scalar_aggregate(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    find_fused_operator::<FusedScalarAggregateExec>(plan)
}

/// Extracts a concrete [`FusedDictGroupExec`] node from `plan` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn extract_fused_dict_group(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    find_fused_operator::<FusedDictGroupExec>(plan)
}

/// Extracts a concrete [`FusedDistinctRidersExec`] node from `plan` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn extract_fused_distinct_riders(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    find_fused_operator::<FusedDistinctRidersExec>(plan)
}

/// Extracts a concrete [`FusedTwoPassTopKExec`] node from `plan` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn extract_fused_two_pass_top_k(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    find_fused_operator::<FusedTwoPassTopKExec>(plan)
}

/// Extracts a concrete [`VortexTopKScanExec`] node from `plan` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn extract_vortex_top_k_scan(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    find_fused_operator::<VortexTopKScanExec>(plan)
}

/// Extracts a concrete [`FusedUnorderedLimitExec`] node from `plan` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn extract_fused_unordered_limit(
    plan: &std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
    find_fused_operator::<FusedUnorderedLimitExec>(plan)
}

/// Connects `cancel` and `memory_pool` to every Vortex/fused execution node in
/// `plan` via the production attempt-context binder under `test-support`.
#[cfg(feature = "test-support")]
pub fn bind_plan_attempt_context_for_test(
    plan: &dyn datafusion::physical_plan::ExecutionPlan,
    cancel: Option<tokio_util::sync::CancellationToken>,
    memory_pool: Option<std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
) {
    super::vortex_scan::bind_plan_attempt_context(plan, cancel, memory_pool);
}

/// Computes the canonical 128-bit dictionary fingerprint of `bytes` under
/// `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn fp128_bytes_for_test(bytes: &[u8]) -> [u64; 2] {
    crate::storage::dictionary::key::fp128_bytes(bytes)
}

/// Attaches `depot` to `session` via the production decode-buffer depot binder
/// under `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn attach_decode_buffer_depot_for_test(
    session: vortex::session::VortexSession,
    depot: crate::resources::DecodeBufferDepot,
) -> vortex::session::VortexSession {
    super::vortex_scan::attach_decode_buffer_depot(session, depot)
}

/// Request options for [`evaluate_vortex_zone_walk_for_test`].
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy)]
pub struct VortexZoneWalkTestRequest {
    /// Leading Iceberg field ID matching the sealed schema.
    pub leading_field_id: u32,
    /// Part sort order metadata (or `None` to test missing sort metadata decline).
    pub part_sort: Option<arrow::compute::SortOptions>,
    /// Query requested sort order.
    pub query_sort: arrow::compute::SortOptions,
    /// When `true`, forces the prepared file statistics to be marked inexact.
    pub force_inexact: bool,
}

/// Evaluates [`self::top_k_scan::evaluate_part_zone_walk`] against a real
/// persisted Vortex file's [`crate::oracle::vortex_scan::PreparedFileIndex`]
/// under `test-support`, returning `"forward"`, `"reverse"`, or
/// `"declined:<reason>"`.
///
/// # Errors
///
/// Returns an error string if the persisted Vortex buffer cannot be opened.
#[cfg(feature = "test-support")]
pub async fn evaluate_vortex_zone_walk_for_test(
    file_bytes: &[u8],
    sealed_schema: &arrow::datatypes::Schema,
    request: VortexZoneWalkTestRequest,
) -> Result<&'static str, String> {
    use vortex::file::OpenOptionsSessionExt as _;
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let vf = session
        .open_options()
        .open_buffer(vortex::buffer::ByteBuffer::copy_from(file_bytes))
        .map_err(|e| format!("open vortex for zone walk: {e}"))?;
    let mut index =
        super::vortex_scan::build_prepared_file_index_from_file(&vf, Some(sealed_schema), &session)
            .await;
    if request.force_inexact {
        for col in &mut index.columns {
            col.file_stats.exact = false;
            for g in &mut col.granules {
                g.exact = false;
            }
        }
    }
    let evidence = self::top_k_scan::PartSortEvidence {
        sort_columns: request
            .part_sort
            .map(|sort| {
                vec![self::top_k_scan::PartSortColumn {
                    field_id: request.leading_field_id,
                    descending: sort.descending,
                    nulls_first: sort.nulls_first,
                }]
            })
            .unwrap_or_default(),
        prepared_index: Some(self::top_k_scan::SharedPreparedFileIndex::from_uncharged(
            index,
        )),
    };
    Ok(
        match self::top_k_scan::evaluate_part_zone_walk(
            &evidence,
            request.leading_field_id,
            &arrow::datatypes::DataType::Int64,
            request.query_sort,
        ) {
            self::top_k_scan::ZoneWalkEligibility::Eligible {
                direction: self::top_k_scan::WalkDirection::Forward,
            } => "forward",
            self::top_k_scan::ZoneWalkEligibility::Eligible {
                direction: self::top_k_scan::WalkDirection::Reverse,
            } => "reverse",
            self::top_k_scan::ZoneWalkEligibility::Declined(reason) => match reason {
                self::top_k_scan::ZoneWalkDeclineReason::UnsupportedSortType => {
                    "declined:unsupported_sort_type"
                }
                self::top_k_scan::ZoneWalkDeclineReason::MissingSortMetadata => {
                    "declined:missing_sort_metadata"
                }
                self::top_k_scan::ZoneWalkDeclineReason::SortKeyMismatch => {
                    "declined:sort_key_mismatch"
                }
                self::top_k_scan::ZoneWalkDeclineReason::NullOrderMismatch => {
                    "declined:null_order_mismatch"
                }
                self::top_k_scan::ZoneWalkDeclineReason::MissingPreparedIndex => {
                    "declined:missing_prepared_index"
                }
                self::top_k_scan::ZoneWalkDeclineReason::EmptyGranules => "declined:empty_granules",
                self::top_k_scan::ZoneWalkDeclineReason::InexactStatistics => {
                    "declined:inexact_statistics"
                }
            },
        },
    )
}

/// Test-only handle wrapping a live production [`super::vortex_engine::morsel::MorselScheduler`]
/// so differential scenarios can observe real claim lifecycle, early-stop
/// release, resumption, and peer reclamation under `test-support`.
#[cfg(feature = "test-support")]
pub struct TestMorselScheduler {
    files: std::sync::Arc<[(String, u64)]>,
    _pool: std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    _res: self::memory::FusedReservation,
    sched: std::sync::Arc<super::vortex_engine::morsel::MorselScheduler>,
}

/// Test-only handle wrapping an active production [`super::vortex_engine::morsel::RunningClaim`]
/// under `test-support`.
#[cfg(feature = "test-support")]
pub struct TestRunningClaim {
    files: std::sync::Arc<[(String, u64)]>,
    claim: super::vortex_engine::morsel::RunningClaim,
}

#[cfg(feature = "test-support")]
impl TestRunningClaim {
    /// Advances this running claim and returns the next `(file_idx, row_lo, row_hi)`
    /// span materialized by the production scheduler.
    #[must_use]
    pub fn next_span(&self) -> Option<(usize, u64, u64)> {
        let meta = self.claim.next_span_meta()?;
        let file_idx = self
            .files
            .iter()
            .position(|(p, _)| p.trim_start_matches('/') == meta.location)
            .unwrap_or(meta.group_idx);
        let total_rows = self.files.get(file_idx).map_or(0, |&(_, r)| r);
        let (lo, hi) = meta.range.unwrap_or((0, total_rows));
        Some((file_idx, lo, hi))
    }

    /// Returns the number of unstarted units currently remaining in this claim.
    #[must_use]
    pub fn remaining_units(&self) -> u32 {
        self.claim.remaining_units()
    }
}

#[cfg(feature = "test-support")]
impl TestMorselScheduler {
    /// Constructs a live production scheduler over `(path, size_bytes, row_count)`
    /// files with `worker_count` slots under `test-support`.
    ///
    /// # Panics
    ///
    /// Panics if the synthetic file list exceeds the 64 MiB test memory pool.
    #[must_use]
    pub fn new(files: &[(&str, u64, u64)], worker_count: usize) -> Self {
        use datafusion::common::stats::{Precision, Statistics};
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::execution::object_store::ObjectStoreUrl;
        use vortex_datafusion::VortexSource;

        let schema = std::sync::Arc::new(arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new("a", arrow::datatypes::DataType::Int64, true),
        ]));
        let part_files: Vec<PartitionedFile> = files
            .iter()
            .map(|&(path, size, rows)| {
                let mut pf = PartitionedFile::new(path, size);
                pf.statistics = Some(std::sync::Arc::new(Statistics {
                    num_rows: Precision::Exact(usize::try_from(rows).unwrap_or(usize::MAX)),
                    total_byte_size: Precision::Absent,
                    column_statistics: Vec::new(),
                }));
                pf.extensions
                    .insert(vortex_datafusion::VortexAccessPlan::default().with_row_range(0..rows));
                pf
            })
            .collect();
        let table_schema = datafusion::datasource::table_schema::TableSchema::from(schema);
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let file_src = std::sync::Arc::new(VortexSource::new(table_schema, session));
        let fsc = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), file_src)
            .with_file_group(FileGroup::new(part_files))
            .build();
        let pool: std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            std::sync::Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                64 << 20,
            ));
        let mut res = self::memory::FusedReservation::new("test_morsel_scheduler", &pool);
        let sched = std::sync::Arc::new(
            super::vortex_engine::morsel::MorselScheduler::try_new_reserved(
                &fsc,
                worker_count,
                0,
                &mut res,
            )
            .expect("morsel scheduler fits 64 MiB test pool"),
        );
        Self {
            files: files
                .iter()
                .map(|&(p, _, r)| (p.to_owned(), r))
                .collect::<Vec<_>>()
                .into(),
            _pool: pool,
            _res: res,
            sched,
        }
    }

    /// Claims the next contiguous run for `worker_idx`.
    #[must_use]
    pub fn claim_for_worker(&self, worker_idx: usize) -> Option<TestRunningClaim> {
        let claim = self.sched.claim_for_worker(worker_idx)?;
        Some(TestRunningClaim {
            files: std::sync::Arc::clone(&self.files),
            claim,
        })
    }

    /// Returns the count of worker slots currently holding an active claim with
    /// unstarted units.
    #[must_use]
    pub fn active_slot_count(&self) -> usize {
        self.sched.active_slot_count()
    }
}

/// Runs the production [`super::vortex_engine::morsel::MorselScheduler`] over a
/// set of files (identified by `(path, size_bytes, row_count)`) and returns all
/// claimed `(file_idx, row_lo, row_hi)` spans so tests can verify claim
/// boundaries never cross a file and achieve complete coverage under
/// `test-support`.
///
/// # Panics
///
/// Panics if the synthetic file list exceeds the 64 MiB test memory pool used
/// to construct the scheduler.
#[cfg(feature = "test-support")]
#[must_use]
pub fn morsel_claims_for_test(
    files: &[(&str, u64, u64)],
    worker_count: usize,
) -> Vec<(usize, u64, u64)> {
    use datafusion::common::stats::{Precision, Statistics};
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;
    use vortex_datafusion::VortexSource;

    let schema = std::sync::Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new("a", arrow::datatypes::DataType::Int64, true),
    ]));
    // Build partitioned files directly with exact row counts.
    let part_files: Vec<PartitionedFile> = files
        .iter()
        .map(|&(path, size, rows)| {
            let mut pf = PartitionedFile::new(path, size);
            pf.statistics = Some(std::sync::Arc::new(Statistics {
                num_rows: Precision::Exact(usize::try_from(rows).unwrap_or(usize::MAX)),
                total_byte_size: Precision::Absent,
                column_statistics: Vec::new(),
            }));
            pf.extensions
                .insert(vortex_datafusion::VortexAccessPlan::default().with_row_range(0..rows));
            pf
        })
        .collect();
    let table_schema = datafusion::datasource::table_schema::TableSchema::from(schema);
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let file_src = std::sync::Arc::new(VortexSource::new(table_schema, session));
    let fsc = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), file_src)
        .with_file_group(FileGroup::new(part_files))
        .build();
    let pool: std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        std::sync::Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            64 << 20,
        ));
    let mut res = self::memory::FusedReservation::new("morsel_claims_for_test", &pool);
    let sched = std::sync::Arc::new(
        super::vortex_engine::morsel::MorselScheduler::try_new_reserved(
            &fsc,
            worker_count,
            0,
            &mut res,
        )
        .expect("morsel scheduler fits 64 MiB test pool"),
    );
    let mut out = Vec::new();
    while let Some(claim) = sched.claim_for_worker(0) {
        while let Some(morsel) = claim.next_morsel() {
            let loc = morsel.file.object_meta.location.as_ref();
            let file_idx = files
                .iter()
                .position(|&(p, _, _)| p.trim_start_matches('/') == loc)
                .unwrap_or(morsel.group_idx);
            let total_rows = files.get(file_idx).map_or(0, |&(_, _, r)| r);
            let (lo, hi) = morsel
                .file
                .extensions
                .get::<vortex_datafusion::VortexAccessPlan>()
                .and_then(vortex_datafusion::VortexAccessPlan::row_range)
                .map_or_else(
                    || {
                        morsel.file.range.as_ref().map_or((0, total_rows), |r| {
                            (
                                u64::try_from(r.start.max(0)).unwrap_or(0),
                                u64::try_from(r.end.max(0)).unwrap_or(0),
                            )
                        })
                    },
                    |r| (r.start, r.end),
                );
            out.push((file_idx, lo, hi));
        }
    }
    out
}

/// Builds a production cached [`vortex_datafusion::VortexSource`] wired to
/// `warehouse` (`RangeCache` + `ImmutableFileCache` + `DecodeBufferDepot`)
/// under `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub fn vortex_cached_file_source_for_test(
    warehouse: &std::sync::Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    tenant: wyrd_spec::DataTenantId,
    schema: &arrow::datatypes::SchemaRef,
    cache_writes: bool,
) -> std::sync::Arc<dyn datafusion::datasource::physical_plan::FileSource> {
    super::vortex_scan::vortex_source_with_options(
        &super::exec::HotObjects::Warehouse(std::sync::Arc::clone(warehouse)),
        tenant,
        schema,
        cache_writes,
        None,
    )
}
pub(crate) use self::top_k_scan::VortexTopKScanExec;
pub(crate) use self::two_pass_exec::FusedTwoPassTopKExec;
pub(crate) use self::unordered_limit_exec::FusedUnorderedLimitExec;

/// Pinned DataFusion `MetricValue::Count` name for `<=1,024`-value prepared
/// tiles consumed by `oracle/fused/` execution when work diagnostics are
/// explicitly enabled.
pub(crate) const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned DataFusion `MetricValue::Count` name for generic/fallback decoded
/// spans on unsupported encodings or legacy editions when work diagnostics are
/// explicitly enabled.
pub(crate) const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

/// Pinned DataFusion `MetricValue::Count` name for selected rows processed in
/// the dictionary code domain when work diagnostics are explicitly enabled.
pub(crate) const CODE_DOMAIN_ROWS_METRIC: &str = "code_domain_rows";

/// Pinned DataFusion `MetricValue::Count` name for deferred dictionary-entry
/// materializations when work diagnostics are explicitly enabled.
pub(crate) const DEFERRED_MATERIALIZATIONS_METRIC: &str = "deferred_materializations";

/// Pinned DataFusion `MetricValue::Count` name for selected rows that fell back
/// to full-string processing when work diagnostics are explicitly enabled.
pub(crate) const FULL_STRING_FALLBACK_ROWS_METRIC: &str = "full_string_fallback_rows";

/// Returns `true` when Oracle query work diagnostics are explicitly opted in
/// via `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
///
/// Ordinary `metrics` recorders or `DEBUG` tracing alone must leave this off
/// so steady-state execution allocates zero diagnostic counter state.
#[inline]
#[must_use]
pub(crate) fn work_diagnostics_enabled() -> bool {
    super::profile::work_diagnostics_enabled()
}

#[cfg(test)]
mod distinct_topk_contract_tests;
