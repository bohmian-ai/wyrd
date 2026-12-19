//! The process-wide laned Vortex runtime shared by Oracle scans and Forge
//! rewrites.
//!
//! Both roles decode Vortex files on tasks their session's runtime spawns.
//! Owning the executor here, below either role, keeps that decode on the
//! spawner's CPU lanes for every caller without either role importing the
//! other.

use futures_util::future::BoxFuture;
use tracing::{Instrument as _, Span};
use wyrd_runtime::resources::Inherited;

/// Carries the spawning task's span and CPU lanes into every task Vortex
/// spawns for an Oracle or Forge scan.
///
/// The Vortex counterpart of Oracle's `DataFusion` join-set tracer: a scan decodes on
/// tasks it spawns through its session's runtime, outside the laned poll that
/// drives the scan, so without this the decode would run beside the lane its
/// query holds. Work spawned from laned execution runs each poll on the
/// spawner's lanes as the same work. Blocking IO takes no lane, because a
/// lane is never held across IO.
struct LanedVortexExecutor;

impl vortex::io::runtime::Executor for LanedVortexExecutor {
    /// Spawns `future` on the current Tokio runtime inside the span current at
    /// spawn time, on the spawner's lanes when the spawner is laned.
    fn spawn(&self, future: BoxFuture<'static, ()>) -> vortex::io::runtime::AbortHandleRef {
        let future = future.instrument(Span::current());
        let handle = tokio::runtime::Handle::current();
        Box::new(
            match Inherited::current() {
                Some(inherited) => handle.spawn(inherited.laned(future)),
                None => handle.spawn(future),
            }
            .abort_handle(),
        )
    }

    /// Spawns CPU-bound `cpu` as a future, as Vortex's Tokio runtime does, so
    /// it runs on the spawner's lanes when the spawner is laned.
    fn spawn_cpu(
        &self,
        cpu: Box<dyn FnOnce() + Send + 'static>,
    ) -> vortex::io::runtime::AbortHandleRef {
        self.spawn(Box::pin(async move { cpu() }))
    }

    /// Spawns blocking IO on Tokio's blocking pool, without a lane.
    fn spawn_blocking_io(
        &self,
        task: Box<dyn FnOnce() + Send + 'static>,
    ) -> vortex::io::runtime::AbortHandleRef {
        Box::new(
            tokio::runtime::Handle::current()
                .spawn_blocking(task)
                .abort_handle(),
        )
    }
}

/// The process's Vortex runtime handle for Oracle and Forge scans: the
/// current Tokio runtime behind [`LanedVortexExecutor`].
///
/// The executor is owned once per process; the handle holds it weakly, as
/// Vortex's own `TokioRuntime::current` does.
#[must_use]
pub fn laned_vortex_runtime() -> vortex::io::runtime::Handle {
    static EXECUTOR: std::sync::LazyLock<std::sync::Arc<dyn vortex::io::runtime::Executor>> =
        std::sync::LazyLock::new(|| std::sync::Arc::new(LanedVortexExecutor));
    vortex::io::runtime::Handle::new(std::sync::Arc::downgrade(&EXECUTOR))
}

#[cfg(test)]
mod tests {
    /// Vortex work spawned from a laned poll runs as the spawner's work, and
    /// work spawned outside lanes runs unlaned.
    ///
    /// # Panics
    /// Panics when the spawned decode does not see the spawner's work context.
    #[tokio::test]
    async fn vortex_spawns_inherit_the_spawners_lane() {
        use wyrd_runtime::resources::{ProcessResources, WorkContext, Workload};

        let runtime = super::laned_vortex_runtime();
        let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let lanes = workloads.lanes();

        let laned = lanes
            .laned(
                operation.context(),
                std::future::poll_fn(|_| {
                    std::task::Poll::Ready(runtime.spawn_cpu(WorkContext::current))
                }),
            )
            .await;
        assert_eq!(laned.await, Some(operation.context()));

        let unlaned = runtime.spawn_cpu(WorkContext::current);
        assert_eq!(unlaned.await, None);
    }

    /// Cancelled Vortex CPU work still queued for the spawner's only lane
    /// never runs, withdraws its lane request, and later work runs.
    ///
    /// # Panics
    /// Panics when the cancelled work runs, its lane request outlives the
    /// cancellation, or the later work does not complete.
    #[tokio::test]
    async fn cancelled_queued_vortex_work_never_runs() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use wyrd_runtime::resources::{ProcessResources, Workload};

        let runtime = super::laned_vortex_runtime();
        let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let lanes = workloads.lanes();

        let ran = Arc::new(AtomicBool::new(false));
        let mut job = Some({
            let ran = Arc::clone(&ran);
            move || ran.store(true, Ordering::SeqCst)
        });
        let queued = lanes
            .laned(
                operation.context(),
                std::future::poll_fn(|_| {
                    std::task::Poll::Ready(
                        runtime.spawn_cpu(job.take().expect("the spawn is polled once")),
                    )
                }),
            )
            .await;
        let lease = lanes.acquire(operation.context()).await;
        while lanes.waiting() == 0 {
            tokio::task::yield_now().await;
        }
        drop(queued);
        while lanes.waiting() != 0 {
            tokio::task::yield_now().await;
        }
        drop(lease);

        let later = lanes
            .laned(
                operation.context(),
                std::future::poll_fn(|_| std::task::Poll::Ready(runtime.spawn_cpu(|| 7))),
            )
            .await;
        assert_eq!(later.await, 7, "later work runs on the freed lane");
        assert!(
            !ran.load(Ordering::SeqCst),
            "cancelled queued work never runs"
        );
        assert_eq!(lanes.free(), 1, "the lane is free again");
    }

    /// Cancelling Vortex CPU work that is already running lets it finish
    /// its chunk, discards its result, and frees the lane it held.
    ///
    /// # Panics
    /// Panics when the running work does not finish or its lane is not
    /// freed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_running_vortex_work_frees_its_lane() {
        use std::sync::mpsc;

        use wyrd_runtime::resources::{ProcessResources, Workload};

        let runtime = super::laned_vortex_runtime();
        let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let lanes = workloads.lanes();

        let (started, on_start) = mpsc::channel();
        let (release, on_release) = mpsc::channel::<()>();
        let (finished, on_finish) = mpsc::channel();
        let mut job = Some(move || {
            started.send(()).expect("the test awaits the start");
            on_release.recv().expect("the test releases the work");
            finished.send(()).expect("the test awaits the finish");
        });
        let running = lanes
            .laned(
                operation.context(),
                std::future::poll_fn(|_| {
                    std::task::Poll::Ready(
                        runtime.spawn_cpu(job.take().expect("the spawn is polled once")),
                    )
                }),
            )
            .await;
        tokio::task::spawn_blocking(move || on_start.recv())
            .await
            .expect("the start wait joins")
            .expect("the work starts");
        assert_eq!(lanes.free(), 0, "the running work holds the only lane");

        drop(running);
        release.send(()).expect("the work awaits its release");
        tokio::task::spawn_blocking(move || on_finish.recv())
            .await
            .expect("the finish wait joins")
            .expect("cancelled running work finishes its chunk");
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            lanes.acquire(operation.context()),
        )
        .await
        .expect("the cancelled work frees its lane");
    }

    /// Many Vortex CPU tasks spawned from laned work on one lane all
    /// complete when awaited off the lane, without deadlock.
    ///
    /// # Panics
    /// Panics when the tasks do not complete in time or their results
    /// differ.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_lane_runs_many_vortex_tasks_awaited_off_lane() {
        use wyrd_runtime::resources::{ProcessResources, Workload};

        let runtime = super::laned_vortex_runtime();
        let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let lanes = workloads.lanes();

        let tasks = lanes
            .laned(
                operation.context(),
                std::future::poll_fn(|_| {
                    std::task::Poll::Ready(
                        (0..32_u64)
                            .map(|task| runtime.spawn_cpu(move || task))
                            .collect::<Vec<_>>(),
                    )
                }),
            )
            .await;
        let sum = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            futures_util::future::join_all(tasks),
        )
        .await
        .expect("every task completes on the one lane")
        .into_iter()
        .sum::<u64>();
        assert_eq!(sum, (0..32).sum::<u64>());
    }
}
