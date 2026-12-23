//! Worker-local Vortex execution session construction with governed PCO
//! scratch-pool admission.

use std::sync::Arc;

use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use vortex::encodings::pco::PcoScratchPool;
use vortex::session::VortexSession;

/// Conservative heap byte reservation for one worker-local
/// [`PcoScratchPool`] retaining a single `PcoDecodeWorkspace` (matching
/// `vortex_scan::fingerprints`).
const WORKER_PCO_SCRATCH_POOL_BYTES: usize = 16 * 1024;

/// Builds a worker-local [`VortexSession`] carrying a forked
/// [`PcoScratchPool`] when `pool` admits [`WORKER_PCO_SCRATCH_POOL_BYTES`],
/// falling back to a cloned unpooled session on tight-pool refusal. Returns
/// `(reservation, session)` so local destructuring drops the session (and any
/// `ExecutionCtx` built from it) before `reservation`.
pub(crate) fn create_worker_execution_session(
    session: &VortexSession,
    pool: &Arc<dyn MemoryPool>,
    consumer_name: &str,
) -> (Option<MemoryReservation>, VortexSession) {
    let res = MemoryConsumer::new(consumer_name).register(pool);
    if res.try_grow(WORKER_PCO_SCRATCH_POOL_BYTES).is_ok() {
        let forked = session.fork().with_some(PcoScratchPool::new());
        (Some(res), forked)
    } else {
        drop(res);
        (None, session.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies `create_worker_execution_session` attaches an isolated worker-local
    /// `PcoScratchPool` under a generous query pool, releases 100% of pooled
    /// workspaces and reservation bytes on drop, leaves the base session untouched,
    /// and falls back to an unpooled session without error when the pool is tight.
    #[test]
    fn worker_execution_session_attaches_and_releases_pco_scratch_pool() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::VortexSessionExecute as _;
        use vortex::session::SessionExt as _;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let _enter = rt.enter();
        let base =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        assert!(
            base.get_opt::<PcoScratchPool>().is_none(),
            "base session must never hold a process-global PcoScratchPool"
        );

        let generous: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let (res, worker_session) =
            create_worker_execution_session(&base, &generous, "test_worker_pco_generous");
        assert!(res.is_some());
        assert!(generous.reserved() > 0);
        assert!(base.get_opt::<PcoScratchPool>().is_none());
        let weak = worker_session
            .get_opt::<PcoScratchPool>()
            .expect("generous pool must attach worker-local PcoScratchPool")
            .downgrade();
        let ctx = worker_session.create_execution_ctx();
        drop(worker_session);
        assert!(
            weak.upgrade().is_some(),
            "ExecutionCtx keeps worker-local PcoScratchPool live"
        );
        drop(ctx);
        assert!(
            weak.upgrade().is_none(),
            "dropping worker ExecutionCtx must release 100% of PcoScratchPool"
        );
        drop(res);
        assert_eq!(generous.reserved(), 0);

        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
        let (tight_res, tight_session) =
            create_worker_execution_session(&base, &tight, "test_worker_pco_tight");
        assert!(tight_res.is_none());
        assert!(tight_session.get_opt::<PcoScratchPool>().is_none());
        assert_eq!(tight.reserved(), 0);
    }
}
