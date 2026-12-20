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
#[cfg(test)]
mod dictionary_group_tests;
pub(crate) mod distinct_exec;
pub(crate) mod grouped_exec;
pub(crate) mod keys;
pub(crate) mod memory;
pub mod merge;
pub(crate) mod planner;
#[cfg(test)]
mod prepared_scalar_tests;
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

pub use self::aggregate_exec::FusedScalarAggregateExec;
pub use self::distinct_exec::FusedDistinctRidersExec;
#[cfg(feature = "test-support")]
pub use self::distinct_exec::{TopKMultiRunMergeObservation, observe_top_k_multi_run_merge};
pub use self::grouped_exec::FusedDictGroupExec;
pub use self::planner::{fuse_vortex_plans, fuse_worker_vortex_plans};

/// Estimates the backing byte footprint of a flat-tag table for `cap` buckets
/// under `test-support`.
#[cfg(feature = "test-support")]
#[must_use]
pub const fn estimate_flat_tag_table_bytes(cap: usize) -> usize {
    self::memory::estimate_flat_tag_table_bytes(cap)
}

/// Rewrites eligible Vortex aggregation subtrees into
/// [`crate::vortex_engine::VortexAggregateExec`] alone, skipping the fused
/// operators [`fuse_vortex_plans`] tries first, so a test outside this crate
/// can drive the engine's own dictionary and scan paths.
#[cfg(feature = "test-support")]
#[must_use]
pub fn fuse_vortex_engine_plans_for_test(
    plan: std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan> {
    crate::vortex_engine::planner::fuse_vortex_plans(plan)
}

pub use self::top_k_scan::VortexTopKScanExec;
pub use self::two_pass_exec::FusedTwoPassTopKExec;
pub use self::unordered_limit_exec::FusedUnorderedLimitExec;
pub(crate) use crate::diagnostics::{
    CODE_DOMAIN_ROWS_METRIC, DEFERRED_MATERIALIZATIONS_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    GENERIC_DECODE_SPANS_METRIC, PREPARED_TILES_CONSUMED_METRIC, work_diagnostics_enabled,
};

#[cfg(test)]
mod distinct_topk_contract_tests;
