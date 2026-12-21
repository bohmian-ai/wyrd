//! Handle-reuse and accounting checks for Oracle memory transitions, observed
//! through a counting metrics recorder.

use std::sync::Arc;

use datafusion::execution::memory_pool::MemoryConsumer;

use super::interactive_query;
use crate::resources::{
    BifrostResourceError, BifrostRole, BifrostRoleResources, BifrostRuntimeResources, MIB,
    MemoryHolder, OracleResources,
};

/// Metrics recorder that counts handle registrations while delegating storage
/// to a [`wyrd_bench::BenchmarkRecorder`].
struct CountingRecorder {
    inner: wyrd_bench::BenchmarkRecorder,
    registrations: std::sync::atomic::AtomicUsize,
}

impl CountingRecorder {
    /// Returns the number of metric handles registered so far.
    fn registrations(&self) -> usize {
        self.registrations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the current value of the counter at `key`, or zero when unset.
    fn counter(&self, key: &str) -> u64 {
        self.inner
            .snapshot()
            .counters
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// Returns the current value of the gauge at `key`, if set.
    fn gauge(&self, key: &str) -> Option<f64> {
        self.inner.snapshot().gauges.get(key).copied()
    }
}

impl metrics::Recorder for CountingRecorder {
    fn describe_counter(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.inner.describe_counter(key, unit, description);
    }

    fn describe_gauge(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.inner.describe_gauge(key, unit, description);
    }

    fn describe_histogram(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.inner.describe_histogram(key, unit, description);
    }

    fn register_counter(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Counter {
        self.registrations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.register_counter(key, metadata)
    }

    fn register_gauge(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Gauge {
        self.registrations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.register_gauge(key, metadata)
    }

    fn register_histogram(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        self.registrations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.register_histogram(key, metadata)
    }
}

/// Oracle memory `acquired` acquisition counter key.
const MEMORY_ACQ_KEY: &str =
    r#"bifrost_resource_acquisitions_total{resource="memory",result="acquired",role="oracle"}"#;
/// Oracle memory `released` acquisition counter key.
const MEMORY_REL_KEY: &str =
    r#"bifrost_resource_acquisitions_total{resource="memory",result="released",role="oracle"}"#;
/// Oracle memory `refused` acquisition counter key.
const MEMORY_REF_KEY: &str =
    r#"bifrost_resource_acquisitions_total{resource="memory",result="refused",role="oracle"}"#;
/// Oracle current-memory gauge key.
const MEMORY_CUR_KEY: &str = r#"bifrost_resource_current_bytes{resource="memory",role="oracle"}"#;
/// Oracle `memory_used` local-bytes gauge key.
const MEMORY_USED_KEY: &str = r#"bifrost_oracle_local_bytes{kind="memory_used"}"#;

/// Drives 65,536 funded grow/shrink cycles on `bytes` and asserts they
/// register no new metric handles and emit one `acquired` and one `released`
/// per cycle. Returns the `acquired` and `released` counters after the cycles.
///
/// # Panics
///
/// Panics when growth is refused or any steady-state invariant is violated.
fn assert_steady_transitions_reuse_handles(
    recorder: &CountingRecorder,
    bytes: &datafusion::execution::memory_pool::MemoryReservation,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> (u64, u64) {
    let before_regs = recorder.registrations();
    let acq_before = recorder.counter(MEMORY_ACQ_KEY);
    let rel_before = recorder.counter(MEMORY_REL_KEY);
    let ref_before = recorder.counter(MEMORY_REF_KEY);

    for _ in 0..65_536 {
        bytes.try_grow(64).expect("funded growth");
        bytes.shrink(64);
    }

    let after_regs = recorder.registrations();
    let acq_after = recorder.counter(MEMORY_ACQ_KEY);
    let rel_after = recorder.counter(MEMORY_REL_KEY);
    let ref_after = recorder.counter(MEMORY_REF_KEY);

    assert_eq!(after_regs - before_regs, 0);
    assert_eq!(acq_after - acq_before, 65_536);
    assert_eq!(rel_after - rel_before, 65_536);
    assert_eq!(ref_after - ref_before, 0);
    assert_eq!(pool.reserved(), 1);
    (acq_after, rel_after)
}

/// Asserts infallible growth and shrink on `bytes` emit one `acquired` and one
/// `released` against the `acq_after`/`rel_after` baselines, and that a
/// root-cap overflow is refused with one `refused` and unchanged gauges.
///
/// # Panics
///
/// Panics when any counter or gauge differs from the expected transition.
fn assert_infallible_growth_and_root_cap_refusal(
    recorder: &CountingRecorder,
    roles: &BifrostRoleResources,
    bytes: &datafusion::execution::memory_pool::MemoryReservation,
    (acq_after, rel_after): (u64, u64),
) {
    bytes.grow(128);
    assert_eq!(recorder.counter(MEMORY_ACQ_KEY) - acq_after, 1);
    assert_eq!(recorder.gauge(MEMORY_CUR_KEY), Some(129.0));
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(129.0));

    bytes.shrink(128);
    assert_eq!(recorder.counter(MEMORY_REL_KEY) - rel_after, 1);
    assert_eq!(recorder.gauge(MEMORY_CUR_KEY), Some(1.0));
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(1.0));

    let ref_pre = recorder.counter(MEMORY_REF_KEY);
    let refused = roles
        .governor
        .try_reserve_pool_memory(MemoryHolder::Oracle, 768 * MIB + 1);
    assert!(matches!(
        refused,
        Err(BifrostResourceError::Occupied { .. })
    ));
    assert_eq!(recorder.counter(MEMORY_REF_KEY) - ref_pre, 1);
    assert_eq!(recorder.gauge(MEMORY_CUR_KEY), Some(1.0));
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(1.0));
}

/// Asserts a Forge infallible charge lands only in infallible headroom and
/// never in Oracle `memory_used`, then releases it.
///
/// # Panics
///
/// Panics when the Forge charge leaks into Oracle accounting or cannot be
/// reserved or released.
fn assert_forge_headroom_isolated(
    recorder: &CountingRecorder,
    roles: &BifrostRoleResources,
    oracle: &OracleResources,
) {
    let headroom_before = oracle
        .snapshot()
        .expect("pre-forge")
        .infallible_headroom_bytes;
    let forge_charge = roles
        .governor
        .reserve_pool_memory_infallible(MemoryHolder::Forge, 128, 0)
        .expect("forge infallible");
    assert_eq!(forge_charge.governed_bytes, 0);
    assert_eq!(forge_charge.headroom_bytes, 128);
    let mid_snap = oracle.snapshot().expect("mid-forge");
    assert_eq!(mid_snap.infallible_headroom_bytes, headroom_before + 128);
    assert_eq!(mid_snap.oracle_memory_used_bytes, 1);
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(1.0));
    roles
        .governor
        .release_pool_memory(MemoryHolder::Forge, forge_charge)
        .expect("release forge");
    let post_forge = oracle.snapshot().expect("post-forge");
    assert_eq!(post_forge.infallible_headroom_bytes, headroom_before);
    assert_eq!(post_forge.oracle_memory_used_bytes, 1);
}

/// Proves steady-state memory lifecycle transitions reuse cached metric handles
/// with zero additional metric registrations, emits `acquired` on infallible
/// growth, refuses root-cap overflow cleanly, and isolates Forge infallible
/// headroom from Oracle `memory_used`.
#[test]
fn memory_transitions_reuse_handles_and_preserve_accounting() {
    let recorder = CountingRecorder {
        inner: wyrd_bench::BenchmarkRecorder::default(),
        registrations: std::sync::atomic::AtomicUsize::new(0),
    };
    metrics::with_local_recorder(&recorder, || {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle, BifrostRole::Forge],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("query owner");
        let pool = Arc::clone(query.execution().memory_pool());
        let bytes = MemoryConsumer::new("steady-transitions").register(&pool);

        // Warm handles and retain a 1-byte floor so the consumer ledger stays live.
        bytes.try_grow(1).expect("floor");
        bytes.try_grow(64).expect("warm grow");
        bytes.shrink(64);

        let baselines = assert_steady_transitions_reuse_handles(&recorder, &bytes, &pool);
        assert_infallible_growth_and_root_cap_refusal(&recorder, &roles, &bytes, baselines);
        assert_forge_headroom_isolated(&recorder, &roles, &oracle);

        // Final teardown.
        bytes.shrink(1);
        drop(bytes);
        drop(query);
        let final_snap = oracle.snapshot().expect("final snapshot");
        assert_eq!(oracle.shared_memory_reserved(), 0);
        assert_eq!(final_snap.infallible_headroom_bytes, 0);
        assert_eq!(final_snap.oracle_query_memory_used_bytes, 0);
        assert_eq!(final_snap.oracle_memory_used_bytes, 0);
    });
}
