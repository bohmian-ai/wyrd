//! One window of engine executions and what it proved.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hdrhistogram::Histogram;
use nix::sys::resource::{UsageWho, getrusage};
use nix::sys::time::TimeValLike as _;
use serde::Serialize;
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use tokio::time::Instant;
use vala_verify::VerificationEngine;
use wyrd_benchmark::{Buckets, HIGHEST_NS, LOWEST_NS, SIGNIFICANT_DIGITS};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::VerificationRequest;

use crate::Error;
use crate::host::{CAPACITY, NoQueue, Recording, Resources};

/// Execution ids the tasks of a window reserve room for together, so a
/// window seldom grows a list.
const EXPECTED_EXECUTIONS: usize = 1 << 24;

/// Executions a task runs before it lets the next task of its worker run. An
/// empty execution never waits, so without this the first 16 tasks would hold
/// the 16 workers until the window ended.
const BATCH: usize = 64;

/// The engine over the in-memory host.
type Engine = VerificationEngine<Resources, Recording, NoQueue>;

/// What one window executed.
#[derive(Debug, Serialize)]
pub(crate) struct Window {
    /// Seconds from the one instant every task started at until the first
    /// task saw the window end. `cpu_seconds` covers exactly this interval.
    pub(crate) seconds: f64,
    /// User plus system CPU this process used over `seconds`.
    pub(crate) cpu_seconds: f64,
    /// Tasks that started no execution inside the window.
    pub(crate) idle: u64,
    /// Executions that answered inside the window.
    pub(crate) executions: u64,
    /// Executions started inside the window that answered after it.
    pub(crate) late: u64,
    /// Answers whose verdict was not inconclusive, the empty Verifier's only
    /// verdict.
    pub(crate) wrong: u64,
    /// Answers that repeated another's execution id.
    pub(crate) repeated: u64,
    /// Executions the recording was handed.
    pub(crate) recorded: u64,
    /// Refused executions by stable error code.
    pub(crate) errors: BTreeMap<&'static str, u64>,
    /// The latency histogram's lowest and highest value, nanoseconds, and its
    /// significant digits.
    pub(crate) bounds: [u64; 3],
    /// Each execution inside the window, from its call until its verdict was
    /// read, nanoseconds.
    pub(crate) latency: Buckets,
}

/// One end of a window's interval: the instant, and the CPU this process had
/// used by then.
#[derive(Debug, Clone, Copy)]
struct Mark {
    /// The instant.
    at: Instant,
    /// User plus system CPU, or why it could not be read.
    cpu: nix::Result<Duration>,
}

impl Mark {
    /// This instant.
    fn now() -> Self {
        let cpu = getrusage(UsageWho::RUSAGE_SELF).map(|usage| {
            let used = usage.user_time() + usage.system_time();
            Duration::from_micros(u64::try_from(used.num_microseconds()).unwrap_or(0))
        });
        Self {
            at: Instant::now(),
            cpu,
        }
    }
}

/// The one interval every task of a window shares.
struct Interval {
    /// How long it lasts.
    length: Duration,
    /// Set by the first task past the start barrier.
    opened: OnceLock<Mark>,
    /// Set by the first task that sees it end.
    closed: OnceLock<Mark>,
}

impl Interval {
    /// An interval of `length` that no task has opened.
    const fn new(length: Duration) -> Self {
        Self {
            length,
            opened: OnceLock::new(),
            closed: OnceLock::new(),
        }
    }

    /// When the interval ends, opening it now unless another task did.
    fn stop(&self) -> Instant {
        self.opened.get_or_init(Mark::now).at + self.length
    }

    /// The seconds between both marks and the CPU used between them.
    ///
    /// # Errors
    /// Returns an interval no task opened and closed, or an unreadable CPU
    /// time.
    fn measured(&self) -> Result<(f64, f64), Error> {
        let (Some(opened), Some(closed)) = (self.opened.get(), self.closed.get()) else {
            return Err("no task opened and closed the window".into());
        };
        Ok((
            (closed.at - opened.at).as_secs_f64(),
            closed.cpu?.saturating_sub(opened.cpu?).as_secs_f64(),
        ))
    }
}

/// One task's share of a window.
struct Share {
    /// Executions it started.
    started: u64,
    /// Every answered execution.
    ids: Vec<ExecutionId>,
    /// Latency of the answers inside the window.
    latency: Histogram<u64>,
    /// See [`Window::late`].
    late: u64,
    /// See [`Window::wrong`].
    wrong: u64,
    /// See [`Window::errors`].
    errors: BTreeMap<&'static str, u64>,
}

impl Share {
    /// An empty share of a window of `clients` tasks.
    ///
    /// # Errors
    /// Returns invalid histogram bounds.
    fn new(clients: usize) -> Result<Self, Error> {
        Ok(Self {
            started: 0,
            ids: Vec::with_capacity(EXPECTED_EXECUTIONS / clients),
            latency: latencies()?,
            late: 0,
            wrong: 0,
            errors: BTreeMap::new(),
        })
    }

    /// Run `request` on `engine` one execution at a time until `interval`
    /// ends, yielding after each [`BATCH`]. A task first scheduled after the
    /// end starts nothing.
    async fn fill(&mut self, engine: &Engine, request: &VerificationRequest, interval: &Interval) {
        let stop = interval.stop();
        for n in 1_usize.. {
            let started = Instant::now();
            if started >= stop {
                interval.closed.get_or_init(Mark::now);
                return;
            }
            self.started += 1;
            match engine.execute(&(), request.clone(), started).await {
                Ok(result) => {
                    self.wrong +=
                        u64::from(result.outcome.verdict != VerificationVerdict::Inconclusive);
                    self.ids.push(result.execution_id);
                    let answered = Instant::now();
                    if answered < stop {
                        self.latency
                            .saturating_record(nanoseconds(answered - started));
                    } else {
                        self.late += 1;
                    }
                }
                Err(error) => {
                    *self
                        .errors
                        .entry(WyrdError::from(error).code())
                        .or_default() += 1;
                }
            }
            if n.is_multiple_of(BATCH) {
                tokio::task::yield_now().await;
            }
        }
    }
}

/// An empty histogram in the parameters every benchmark latency uses.
///
/// # Errors
/// Returns invalid bounds.
fn latencies() -> Result<Histogram<u64>, Error> {
    Ok(Histogram::new_with_bounds(
        LOWEST_NS,
        HIGHEST_NS,
        SIGNIFICANT_DIGITS,
    )?)
}

/// `elapsed` in nanoseconds, at most `u64::MAX`.
fn nanoseconds(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// The engine every window of this process runs on, and the one request it
/// runs.
pub(crate) struct Executions {
    /// The engine.
    engine: Arc<Engine>,
    /// A request for the empty Verifier.
    request: VerificationRequest,
    /// Executions its recording was handed since the process started.
    recorded: Arc<AtomicU64>,
}

impl Executions {
    /// The production engine over an idle in-memory host.
    ///
    /// # Errors
    /// Returns an invalid target or request.
    pub(crate) fn new() -> Result<Self, Error> {
        let resources = Resources::new()?;
        let request = resources.request()?;
        let recorded = Arc::new(AtomicU64::new(0));
        Ok(Self {
            engine: Arc::new(VerificationEngine::new(
                resources,
                Recording::new(Arc::clone(&recorded)),
                NoQueue,
            )),
            request,
            recorded,
        })
    }

    /// Run `clients` tasks over one shared interval of `seconds`, each one
    /// execution at a time, and return what they executed once every one has
    /// answered.
    ///
    /// Counts and ids are merged after the window, so no task waits for
    /// another inside it.
    ///
    /// # Errors
    /// Returns a window without a task, with more than [`CAPACITY`]
    /// tasks or without a positive length, a task that panicked, or an
    /// unreadable CPU time.
    pub(crate) async fn run(&self, clients: usize, seconds: f64) -> Result<Window, Error> {
        if !(1..=CAPACITY).contains(&clients) {
            return Err(format!("{clients} tasks: a window runs 1 to {CAPACITY}").into());
        }
        let length = Duration::try_from_secs_f64(seconds)?;
        if length.is_zero() {
            return Err("the window's length is zero".into());
        }
        let recorded = self.recorded.load(Ordering::Relaxed);
        let ready = Arc::new(Barrier::new(clients));
        let interval = Arc::new(Interval::new(length));
        let mut tasks = JoinSet::new();
        for _ in 0..clients {
            let mut share = Share::new(clients)?;
            let (engine, request) = (Arc::clone(&self.engine), self.request.clone());
            let (ready, interval) = (Arc::clone(&ready), Arc::clone(&interval));
            tasks.spawn(async move {
                ready.wait().await;
                share.fill(&engine, &request, &interval).await;
                share
            });
        }
        let mut ids = Vec::new();
        let mut latency = latencies()?;
        let (mut idle, mut late, mut wrong) = (0, 0, 0);
        let mut errors = BTreeMap::new();
        while let Some(joined) = tasks.join_next().await {
            let share = joined?;
            idle += u64::from(share.started == 0);
            latency.add(&share.latency)?;
            late += share.late;
            wrong += share.wrong;
            for (code, count) in share.errors {
                *errors.entry(code).or_default() += count;
            }
            ids.extend(share.ids);
        }
        let (seconds, cpu_seconds) = interval.measured()?;
        let answered = ids.len();
        // Ids are time ordered, so each task's are already one sorted run and
        // the stable sort only merges them: tens of millions take seconds.
        ids.sort();
        ids.dedup();
        Ok(Window {
            seconds,
            cpu_seconds,
            idle,
            executions: latency.len(),
            late,
            wrong,
            repeated: u64::try_from(answered - ids.len())?,
            recorded: self.recorded.load(Ordering::Relaxed) - recorded,
            errors,
            bounds: [latency.low(), latency.high(), u64::from(latency.sigfig())],
            latency: Buckets(
                latency
                    .iter_recorded()
                    .map(|bucket| [bucket.value_iterated_to(), bucket.count_at_value()])
                    .collect(),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One task and 64 each answer inside the window with the empty
    /// Verifier's verdict, a distinct id and one record per execution, and
    /// nothing is refused.
    ///
    /// # Panics
    /// Panics when a window executes nothing or loses, repeats or misjudges an
    /// execution.
    #[tokio::test(flavor = "multi_thread", worker_threads = 16)]
    async fn windows_account_for_every_execution() {
        let executions = Executions::new().expect("the engine builds");
        for clients in [1, 64] {
            let window = executions.run(clients, 0.1).await.expect("the window runs");
            assert!(window.executions > 0, "{window:?}");
            assert!(window.late <= clients as u64, "{window:?}");
            assert_eq!(
                window.recorded,
                window.executions + window.late,
                "every answer was recorded"
            );
            assert_eq!((window.wrong, window.repeated), (0, 0), "{window:?}");
            assert!(window.errors.is_empty(), "{window:?}");
            assert_eq!(window.idle, 0, "{window:?}");
            assert!(window.cpu_seconds > 0.0, "{window:?}");
            let sampled: u64 = window.latency.0.iter().map(|[_, count]| count).sum();
            assert_eq!(sampled, window.executions);
        }
    }

    /// 64 tasks on one worker, so 63 are always scheduled late, still share
    /// one interval: every one executes inside it, none extends it with a
    /// deadline of its own, and the CPU is read over that interval.
    ///
    /// # Panics
    /// Panics when a task is starved or the window outlasts one length.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn late_tasks_share_the_one_interval() {
        let executions = Executions::new().expect("the engine builds");
        let began = Instant::now();
        let window = executions.run(64, 0.1).await.expect("the window runs");
        assert!(
            began.elapsed().as_secs_f64() < 3.2,
            "64 deadlines in a row take 6.4 s: {:?}",
            began.elapsed()
        );
        assert_eq!(window.idle, 0, "every task executes inside the window");
        assert!((0.1..1.6).contains(&window.seconds), "{}", window.seconds);
        assert!(
            window.cpu_seconds > 0.0 && window.cpu_seconds < window.seconds * 2.0,
            "one worker's CPU: {} s of {} s",
            window.cpu_seconds,
            window.seconds
        );
    }

    /// A task first scheduled after the shared end starts nothing.
    ///
    /// # Panics
    /// Panics when it executes past the end.
    #[tokio::test]
    async fn a_task_scheduled_after_the_end_starts_nothing() {
        let executions = Executions::new().expect("the engine builds");
        let interval = Interval::new(Duration::from_millis(1));
        let stop = interval.stop();
        tokio::time::sleep_until(stop).await;
        let mut share = Share::new(1).expect("a share");
        share
            .fill(&executions.engine, &executions.request, &interval)
            .await;
        assert_eq!((share.started, share.ids.len()), (0, 0));
        assert!(interval.measured().expect("closed").0 >= 0.001);
    }

    /// The host is bounded: an execution it has no capacity for is refused,
    /// counted by its code, and recorded nowhere.
    ///
    /// # Panics
    /// Panics when the refusal is lost or the execution recorded.
    #[tokio::test]
    async fn a_full_host_refuses_and_records_nothing() {
        let executions = Executions::new().expect("the engine builds");
        let held = executions
            .engine
            .resources()
            .hold_capacity()
            .expect("an idle host has every execution free");
        let window = executions.run(1, 0.01).await.expect("the window runs");
        assert_eq!((window.executions, window.recorded), (0, 0), "{window:?}");
        assert!(
            window.errors["WYRD_VERIFICATION_429_STAGING_FULL"] > 0,
            "{window:?}"
        );
        drop(held);
        let window = executions.run(1, 0.01).await.expect("the window runs");
        assert!(window.executions > 0 && window.errors.is_empty());
    }

    /// A window needs a task and a length.
    ///
    /// # Panics
    /// Panics when either invalid window runs.
    #[tokio::test]
    async fn invalid_windows_are_refused() {
        let executions = Executions::new().expect("the engine builds");
        for (clients, seconds) in [(0, 0.1), (1, 0.0), (1, f64::NAN), (1, -1.0)] {
            assert!(executions.run(clients, seconds).await.is_err());
        }
    }
}
