//! Test-only scripted provider attempts, selected by [`GatewayEngine`] in
//! place of its HTTP dispatch.
//!
//! A test composes an engine from a shared [`Scripted`], queues the action of
//! each attempt, and reads back what every attempt carried. The module exists
//! only in this crate's tests and under the `test-support` feature, which
//! dependent test targets enable and the shipped server never does.

use std::collections::VecDeque;
use std::future::pending;
use std::sync::{Arc, Mutex};

use skald_providers::EndpointPolicy;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use wyrd_runtime::resources::WorkContext;

use crate::adapter::HttpProviderDispatch;
use crate::credential::{CredentialResolver, ProviderSecret};
use crate::engine::{AttemptResult, GatewayEngine, ProviderAttempt};
use crate::health::DeploymentHealth;
use crate::providers::BuiltinEndpoints;

/// Action of one scripted provider attempt.
#[derive(Debug)]
pub enum Step {
    /// Returns the result immediately.
    Return(AttemptResult),
    /// Waits for one [`Scripted::release`], then returns the result.
    Park(AttemptResult),
    /// Never returns, so only the caller's deadline or cancellation ends the
    /// attempt.
    Hang,
}

/// What one dispatched attempt carried.
struct Observed {
    /// Deployment the attempt was sent to.
    deployment: String,
    /// Exposed provider credential the attempt resolved.
    credential: Option<String>,
    /// Caller deadline.
    deadline: Instant,
    /// CPU lane context the attempt started in.
    lane: Option<WorkContext>,
}

/// The queue and record one attempt advances together.
#[derive(Default)]
struct Progress {
    /// Remaining queued steps.
    script: VecDeque<Step>,
    /// Every dispatched attempt, in dispatch order.
    observed: Vec<Observed>,
}

/// Script of provider attempts that records everything dispatched to it.
///
/// Queued steps play in dispatch order; once they run out, every further
/// attempt plays the repeated step, or hangs when there is none. One lock covers
/// recording an attempt and taking its step, so the nth recorded attempt plays
/// the nth step. Parked attempts and releases are counted, so concurrent holds
/// are never conflated.
pub struct Scripted {
    /// Queue and record, advanced under one lock.
    progress: Mutex<Progress>,
    /// Builds the step of each attempt past the queue.
    repeated: fn() -> Step,
    /// One permit per attempt parked and not yet awaited by the test.
    entered: Semaphore,
    /// One permit per parked attempt the test released.
    released: Semaphore,
}

impl Scripted {
    /// Builds an empty shared script whose unscripted attempts hang.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Self::repeating(|| Step::Hang)
    }

    /// Builds a shared script whose every unscripted attempt plays `step`.
    #[must_use]
    pub fn repeating(step: fn() -> Step) -> Arc<Self> {
        Arc::new(Self {
            progress: Mutex::default(),
            repeated: step,
            entered: Semaphore::new(0),
            released: Semaphore::new(0),
        })
    }

    /// Queues one step.
    ///
    /// # Panics
    /// Panics when a previous dispatch poisoned the lock.
    pub fn push(&self, step: Step) {
        self.progress
            .lock()
            .expect("progress")
            .script
            .push_back(step);
    }

    /// Waits for the next attempt to park, once per [`Step::Park`]; attempts
    /// that return or hang are never reported.
    ///
    /// # Panics
    /// Panics when the entry semaphore is closed, which a script never does.
    pub async fn entered(&self) {
        self.entered.acquire().await.expect("entries open").forget();
    }

    /// Completes `attempts` parked attempts, now or when they park.
    pub fn release(&self, attempts: usize) {
        self.released.add_permits(attempts);
    }

    /// Projects every dispatched attempt, in dispatch order.
    ///
    /// # Panics
    /// Panics when a previous dispatch poisoned the lock.
    fn observed<T>(&self, project: impl Fn(&Observed) -> T) -> Vec<T> {
        let progress = self.progress.lock().expect("progress");
        progress.observed.iter().map(project).collect()
    }

    /// Deployments dispatched so far.
    pub fn seen(&self) -> Vec<String> {
        self.observed(|attempt| attempt.deployment.clone())
    }

    /// Exposed provider credentials of the dispatched attempts, `None` for an
    /// unauthenticated deployment.
    pub fn credentials(&self) -> Vec<Option<String>> {
        self.observed(|attempt| attempt.credential.clone())
    }

    /// Caller deadlines of the dispatched attempts.
    pub fn deadlines(&self) -> Vec<Instant> {
        self.observed(|attempt| attempt.deadline)
    }

    /// CPU lane contexts the dispatched attempts started in, `None` off the
    /// shared lanes.
    pub fn lanes(&self) -> Vec<Option<WorkContext>> {
        self.observed(|attempt| attempt.lane)
    }

    /// Records `attempt` and plays the next step, reporting its entry when it
    /// parks.
    ///
    /// # Panics
    /// Panics when a panicking holder poisoned the lock.
    pub(crate) async fn dispatch(&self, attempt: ProviderAttempt<'_>) -> AttemptResult {
        let observed = Observed {
            deployment: attempt.deployment.name.as_str().to_owned(),
            credential: attempt
                .credential
                .map(ProviderSecret::expose)
                .map(str::to_owned),
            deadline: attempt.deadline,
            lane: WorkContext::current(),
        };
        let step = {
            let mut progress = self.progress.lock().expect("progress");
            progress.observed.push(observed);
            progress.script.pop_front()
        };
        match step.unwrap_or_else(self.repeated) {
            Step::Return(result) => result,
            Step::Park(result) => {
                self.entered.add_permits(1);
                self.released
                    .acquire()
                    .await
                    .expect("releases open")
                    .forget();
                result
            }
            Step::Hang => pending().await,
        }
    }
}

impl From<HttpProviderDispatch> for GatewayEngine {
    /// An engine sending every attempt through `dispatch`, with no secret
    /// backends and default deployment health.
    fn from(dispatch: HttpProviderDispatch) -> Self {
        Self::new(
            CredentialResolver::default(),
            DeploymentHealth::default(),
            dispatch,
        )
    }
}

impl From<Arc<Scripted>> for GatewayEngine {
    /// An engine playing every attempt from `script`, with no secret backends
    /// and default deployment health.
    ///
    /// # Panics
    /// Panics when the unused HTTP transport cannot be built.
    fn from(script: Arc<Scripted>) -> Self {
        let http =
            HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
                .expect("gateway dispatch builds");
        Self::from(http).with_script(script)
    }
}
