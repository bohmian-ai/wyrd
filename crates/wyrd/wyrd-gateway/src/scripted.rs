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
use crate::engine::{
    AttemptResult, AttemptUsage, GatewayEngine, JsonAnswer, ProviderAttempt, ResponseBody,
};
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

/// Step played by every attempt past the queue.
///
/// It holds only answers that can be copied for each attempt, so a one-shot
/// stream is refused when the script is built, not mid-test.
enum Repeated {
    /// Repeats [`Step::Return`].
    Return(Answer),
    /// Repeats [`Step::Park`].
    Park(Answer),
    /// Repeats [`Step::Hang`].
    Hang,
}

/// Completed JSON answer a [`Repeated`] step copies for each attempt.
struct Answer {
    /// Operation response body.
    body: JsonAnswer,
    /// Usage evidence of the answer.
    usage: AttemptUsage,
}

impl Repeated {
    /// The step of the next attempt past the queue.
    fn step(&self) -> Step {
        match self {
            Self::Return(answer) => Step::Return(answer.result()),
            Self::Park(answer) => Step::Park(answer.result()),
            Self::Hang => Step::Hang,
        }
    }
}

impl From<Step> for Repeated {
    /// Keeps `step` in its repeatable form.
    ///
    /// # Panics
    /// Panics when `step` carries anything but an uncaptured JSON completion.
    fn from(step: Step) -> Self {
        match step {
            Step::Return(result) => Self::Return(result.into()),
            Step::Park(result) => Self::Park(result.into()),
            Step::Hang => Self::Hang,
        }
    }
}

impl Answer {
    /// A fresh result carrying this answer.
    fn result(&self) -> AttemptResult {
        AttemptResult::Completed {
            body: ResponseBody::Json(self.body.clone()),
            usage: self.usage.clone(),
            capture: None,
        }
    }
}

impl From<AttemptResult> for Answer {
    /// Takes the answer of `result`.
    ///
    /// # Panics
    /// Panics when `result` is not a JSON completion without a capture.
    fn from(result: AttemptResult) -> Self {
        match result {
            AttemptResult::Completed {
                body: ResponseBody::Json(body),
                usage,
                capture: None,
            } => Self { body, usage },
            other => panic!("only an uncaptured JSON completion repeats, not {other:?}"),
        }
    }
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
    /// Step of each attempt past the queue.
    repeated: Repeated,
    /// One permit per attempt parked and not yet awaited by the test.
    entered: Semaphore,
    /// One permit per parked attempt the test released.
    released: Semaphore,
}

impl Scripted {
    /// Builds an empty shared script whose unscripted attempts hang.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Self::past_queue(Repeated::Hang)
    }

    /// Builds a shared script whose every unscripted attempt plays the step
    /// `step` builds; it is called once, here.
    ///
    /// # Panics
    /// Panics when the step carries anything but a JSON completion without a
    /// capture, the only result a script repeats. Queue any other with
    /// [`Self::push`].
    #[must_use]
    pub fn repeating(step: impl FnOnce() -> Step) -> Arc<Self> {
        Self::past_queue(step().into())
    }

    /// Builds an empty shared script playing `repeated` past its queue.
    fn past_queue(repeated: Repeated) -> Arc<Self> {
        Arc::new(Self {
            progress: Mutex::default(),
            repeated,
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
        match step.unwrap_or_else(|| self.repeated.step()) {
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
