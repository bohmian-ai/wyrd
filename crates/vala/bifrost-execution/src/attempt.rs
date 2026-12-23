//! The concrete execution inputs Oracle binds once per admitted attempt.
//!
//! A physical root is planned before its query is admitted, so no operator may
//! capture an attempt's cancellation at planning time. Oracle installs an empty
//! [`ExecutionAttemptLock`] in the session configuration it plans with, and
//! after admission and the audited read decision publishes the attempt's
//! [`ExecutionAttempt`] into it exactly once. Every `TaskContext` derived from
//! that configuration observes the bound value; planning observes it unbound.
//!
//! The lock is the session's only attempt binding. Oracle's own bindings (its
//! grant, live dispatch, and degraded-source accounting) ride in the attempt as
//! an opaque context that only Oracle downcasts; execution never reads it.
//!
//! The lock lives in the per-attempt configuration, never in a cached plan
//! template, so a restored template starts every attempt unbound and dropping
//! an attempt leaves none of its handles behind on the template.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use datafusion::execution::TaskContext;
use tokio_util::sync::CancellationToken;

/// Execution inputs of one admitted query attempt that the `TaskContext`
/// cannot carry itself.
///
/// The runtime and memory pool arrive through the `TaskContext`; this value
/// carries the attempt's cancellation, which every operator derives its worker,
/// merge, and gather cancellation from, and the binder's opaque context.
#[derive(Debug, Clone)]
pub struct ExecutionAttempt {
    /// Cancellation of the admitted attempt.
    cancellation: CancellationToken,
    /// Binder-owned per-attempt state execution carries but never inspects.
    context: Option<Arc<dyn Any + Send + Sync>>,
}

/// The session-configuration extension type an executing operator resolves
/// its [`ExecutionAttempt`] through.
pub type ExecutionAttemptLock = OnceLock<ExecutionAttempt>;

impl ExecutionAttempt {
    /// Builds the execution inputs of one admitted attempt.
    #[must_use]
    pub const fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            context: None,
        }
    }

    /// Attaches the binder's opaque per-attempt `context`.
    ///
    /// Execution only carries it; the binder that attached it is the only
    /// reader, through [`Self::context`].
    #[must_use]
    pub fn with_context(mut self, context: Arc<dyn Any + Send + Sync>) -> Self {
        self.context = Some(context);
        self
    }

    /// Returns the binder's opaque per-attempt context, if one was attached.
    #[must_use]
    pub const fn context(&self) -> Option<&Arc<dyn Any + Send + Sync>> {
        self.context.as_ref()
    }

    /// Returns the admitted attempt's cancellation.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Returns a clone of the cancellation bound for `task`'s attempt.
    ///
    /// `None` when the task's configuration carries no lock, as a distributed
    /// worker's stage session does not, or when the lock is still unbound,
    /// which is how planning observes it. Neither case allocates.
    #[must_use]
    pub fn cancellation_for_task(task: &TaskContext) -> Option<CancellationToken> {
        task.session_config()
            .get_extension::<ExecutionAttemptLock>()
            .and_then(|lock| lock.get().map(|attempt| attempt.cancellation.clone()))
    }
}

/// Builds one task context bound to `attempt` for tests that execute an
/// operator outside Oracle admission.
///
/// Production binds through Oracle; an operator-level test still has to
/// publish an attempt, because operators resolve their cancellation from the
/// task they execute with rather than from anything captured at planning time.
///
/// # Panics
///
/// Panics when the runtime environment cannot be built from `memory_pool`, or
/// when the fresh lock refuses its first binding; neither can happen.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn bind_test_attempt(
    config: datafusion::prelude::SessionConfig,
    memory_pool: std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    attempt: ExecutionAttempt,
) -> std::sync::Arc<TaskContext> {
    let runtime = std::sync::Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(memory_pool)
            .build()
            .expect("a runtime environment builds from a memory pool"),
    );
    datafusion::prelude::SessionContext::new_with_config_rt(
        with_test_attempt(config, attempt),
        runtime,
    )
    .task_ctx()
}

/// Returns `config` with a fresh [`ExecutionAttemptLock`] bound to `attempt`.
///
/// # Panics
///
/// Panics when the fresh lock refuses its first binding, which cannot happen.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn with_test_attempt(
    config: datafusion::prelude::SessionConfig,
    attempt: ExecutionAttempt,
) -> datafusion::prelude::SessionConfig {
    let lock = Arc::new(ExecutionAttemptLock::new());
    assert!(
        lock.set(attempt).is_ok(),
        "a fresh execution attempt lock binds exactly once"
    );
    config.with_extension(lock)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::UnboundedMemoryPool;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use tokio_util::sync::CancellationToken;

    use super::{ExecutionAttempt, ExecutionAttemptLock, bind_test_attempt};

    /// A task without the lock, and a task whose lock is still unbound, both
    /// resolve no cancellation; a bound task resolves exactly its attempt's.
    #[test]
    fn cancellation_resolves_only_from_a_bound_attempt() {
        let absent = SessionContext::new().task_ctx();
        assert!(ExecutionAttempt::cancellation_for_task(&absent).is_none());

        let unbound = SessionContext::new_with_config(
            SessionConfig::new().with_extension(Arc::new(ExecutionAttemptLock::new())),
        )
        .task_ctx();
        assert!(ExecutionAttempt::cancellation_for_task(&unbound).is_none());

        let cancel = CancellationToken::new();
        let bound = bind_test_attempt(
            SessionConfig::new(),
            Arc::new(UnboundedMemoryPool::default()),
            ExecutionAttempt::new(cancel.clone()),
        );
        let resolved = ExecutionAttempt::cancellation_for_task(&bound)
            .expect("a bound attempt resolves its cancellation");
        assert!(!resolved.is_cancelled());
        cancel.cancel();
        assert!(resolved.is_cancelled());
    }

    /// Two sibling attempts planned from one configuration template each bind
    /// their own lock, so cancelling one never reaches the other.
    #[test]
    fn sibling_attempts_bind_independent_cancellation() {
        let template = SessionConfig::new();
        let first_cancel = CancellationToken::new();
        let second_cancel = CancellationToken::new();
        let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::new(UnboundedMemoryPool::default());
        let first = bind_test_attempt(
            template.clone(),
            Arc::clone(&pool),
            ExecutionAttempt::new(first_cancel.clone()),
        );
        let second =
            bind_test_attempt(template.clone(), pool, ExecutionAttempt::new(second_cancel));
        first_cancel.cancel();
        assert!(
            ExecutionAttempt::cancellation_for_task(&first)
                .is_some_and(|cancel| cancel.is_cancelled())
        );
        assert!(
            ExecutionAttempt::cancellation_for_task(&second)
                .is_some_and(|cancel| !cancel.is_cancelled())
        );
        assert!(
            template.get_extension::<ExecutionAttemptLock>().is_none(),
            "binding an attempt never mutates the configuration it was cloned from"
        );
    }
}
