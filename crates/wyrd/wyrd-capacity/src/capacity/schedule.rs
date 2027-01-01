//! Open-loop arrivals: the schedule and driver every paced Gateway window,
//! and every Gateway leaderboard load, offers its calls through.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use num_traits::ToPrimitive as _;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Lateness past which an arrival is missed rather than sent late.
pub const MISS_AFTER: Duration = Duration::from_millis(20);

/// Every arrival of a run of fixed-rate segments, placed in advance.
#[derive(Debug, Clone)]
pub struct Schedule {
    /// Segments in order: aggregate rate and duration.
    segments: Vec<(f64, Duration)>,
}

/// One scheduled arrival.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Planned {
    /// Index across the whole schedule.
    pub index: u64,
    /// Its offset from the schedule's start.
    pub offset: Duration,
}

impl Schedule {
    /// The arrivals of `segments` in order, each `1 / rate` apart.
    #[must_use]
    pub const fn new(segments: Vec<(f64, Duration)>) -> Self {
        Self { segments }
    }

    /// Every arrival in order: `rate * duration` per segment, rounded, the
    /// first at the segment's start.
    #[must_use]
    pub fn planned(&self) -> Vec<Planned> {
        let mut planned = Vec::new();
        let mut start = Duration::ZERO;
        for (rate, duration) in &self.segments {
            let count = (rate * duration.as_secs_f64())
                .round()
                .to_u64()
                .unwrap_or(0);
            for step in 0..count {
                planned.push(Planned {
                    index: planned.len() as u64,
                    offset: start + Duration::from_secs_f64(step as f64 / rate),
                });
            }
            start += *duration;
        }
        planned
    }
}

/// What the open-loop driver did with every scheduled arrival.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Driven {
    /// Arrivals scheduled.
    pub scheduled: u64,
    /// Arrivals whose request started.
    pub sent: u64,
    /// Arrivals dropped for waking more than [`MISS_AFTER`] late, or at or
    /// after the schedule's end, when measurement stopped, and launched ones
    /// that ended without starting a request.
    pub missed: u64,
    /// Arrivals dropped because every in-flight slot was held.
    pub capped: u64,
    /// How long after its scheduled instant each sent arrival's request
    /// started, microseconds rounded up: a start any part of a microsecond
    /// past a whole-microsecond limit reads past it.
    pub lateness_us: Vec<u64>,
    /// Most calls open at once.
    pub peak_in_flight: usize,
}

/// Launches every arrival of `schedule` from `start` as its instant comes,
/// never waiting on a response: each sent arrival runs in `calls`, the
/// measurement's owned task set, and holds one of `slots` (sized `cap`)
/// until the future `launch` returns for it completes; an arrival whose
/// wake comes at or after the schedule's end is missed, never sent. That
/// future resolves with the instant its request started, or `None` when it
/// started none: lateness runs to there, so task scheduling and request
/// preparation count, and an arrival that started none is missed. Returns
/// once every sent call has completed. Dropping the future stops launching at once;
/// calls still in flight stay in `calls` for their owner to abort and join.
pub async fn open_loop<F, Fut>(
    schedule: &Schedule,
    start: Instant,
    slots: Arc<Semaphore>,
    cap: usize,
    calls: &Mutex<JoinSet<()>>,
    mut launch: F,
) -> Driven
where
    F: FnMut(Planned) -> Fut,
    Fut: Future<Output = Option<Instant>> + Send + 'static,
{
    let mut driven = Driven::default();
    let mut launched = 0;
    let lateness = Arc::new(Mutex::new(Vec::new()));
    let end = start
        + schedule
            .segments
            .iter()
            .map(|(_, length)| *length)
            .sum::<Duration>();
    for planned in schedule.planned() {
        let at = start + planned.offset;
        tokio::time::sleep_until(at).await;
        driven.scheduled += 1;
        let woke = Instant::now();
        let late = woke.saturating_duration_since(at);
        if late > MISS_AFTER || woke >= end {
            driven.missed += 1;
            continue;
        }
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            driven.capped += 1;
            continue;
        };
        driven.peak_in_flight = driven.peak_in_flight.max(cap - slots.available_permits());
        launched += 1;
        let call = launch(planned);
        let lateness = Arc::clone(&lateness);
        let mut calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
        while calls.try_join_next().is_some() {}
        calls.spawn(async move {
            if let Some(sent) = call.await {
                lateness
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(
                        u64::try_from(
                            sent.saturating_duration_since(at)
                                .as_nanos()
                                .div_ceil(1_000),
                        )
                        .unwrap_or(u64::MAX),
                    );
            }
            drop(slot);
        });
    }
    let cap = u32::try_from(cap).unwrap_or(u32::MAX);
    let _all = slots.acquire_many(cap).await;
    driven.lateness_us =
        std::mem::take(&mut *lateness.lock().unwrap_or_else(PoisonError::into_inner));
    driven.sent = driven.lateness_us.len() as u64;
    driven.missed += launched - driven.sent;
    driven
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;
    use tokio::time::Instant;

    use super::{Schedule, open_loop};

    /// The last due arrival, waking past the schedule's end but within
    /// [`super::MISS_AFTER`] behind a stalled call, is missed and never
    /// sent, while every earlier call is still joined.
    ///
    /// # Panics
    ///
    /// Panics when an arrival is admitted after the end or a call is lost.
    #[tokio::test(start_paused = true)]
    async fn the_last_arrival_waking_after_the_end_is_missed() {
        let calls = Mutex::new(JoinSet::new());
        let done = Arc::new(AtomicU64::new(0));
        let schedule = Schedule::new(vec![(100.0, Duration::from_secs(1))]);
        let driven = open_loop(
            &schedule,
            Instant::now(),
            Arc::new(Semaphore::new(1_000)),
            1_000,
            &calls,
            |planned| {
                let done = Arc::clone(&done);
                async move {
                    let sent = Instant::now();
                    if planned.index == 98 {
                        tokio::time::advance(Duration::from_millis(25)).await;
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                    Some(sent)
                }
            },
        )
        .await;
        assert_eq!(
            (driven.scheduled, driven.sent, driven.missed, driven.capped),
            (100, 99, 1, 0)
        );
        assert_eq!(done.load(Ordering::SeqCst), 99);
    }

    /// Cancelling the scheduler before a later due arrival launches nothing
    /// more, leaves the calls in flight in the measurement's owned set, and
    /// aborting and joining that set, as finish does before its drain,
    /// leaves no live call.
    ///
    /// # Panics
    ///
    /// Panics when an arrival launches after cancellation or a call
    /// outlives the join.
    #[tokio::test(start_paused = true)]
    async fn cancelled_scheduler_launches_nothing_and_its_calls_are_joined() {
        let calls = Mutex::new(JoinSet::new());
        let launched = AtomicU64::new(0);
        let live = Arc::new(());
        let schedule = Schedule::new(vec![(10.0, Duration::from_secs(1))]);
        let driving = open_loop(
            &schedule,
            Instant::now(),
            Arc::new(Semaphore::new(100)),
            100,
            &calls,
            |_| {
                launched.fetch_add(1, Ordering::Relaxed);
                let held = Arc::clone(&live);
                async move {
                    let sent = std::future::pending().await;
                    drop(held);
                    sent
                }
            },
        );
        let cut = tokio::time::timeout(Duration::from_millis(250), driving).await;
        assert!(cut.is_err(), "the schedule outlasts the cut");
        let at_cancel = launched.load(Ordering::Relaxed);
        assert_eq!(at_cancel, 3, "arrivals at 0, 100, and 200 ms");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(launched.load(Ordering::Relaxed), at_cancel);
        assert_eq!(Arc::strong_count(&live), 4, "three calls stay owned");
        calls
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shutdown()
            .await;
        assert_eq!(Arc::strong_count(&live), 1, "no call outlives the join");
    }

    /// A launched arrival that ends without starting a request, by
    /// returning or by panicking, is missed and never counted sent.
    ///
    /// # Panics
    ///
    /// Panics when an arrival without a request counts as sent.
    #[tokio::test(start_paused = true)]
    async fn an_arrival_that_starts_no_request_is_missed() {
        let calls = Mutex::new(JoinSet::new());
        let schedule = Schedule::new(vec![(100.0, Duration::from_millis(100))]);
        let driven = open_loop(
            &schedule,
            Instant::now(),
            Arc::new(Semaphore::new(10)),
            10,
            &calls,
            |planned| async move {
                assert_ne!(planned.index, 3, "this call panics before its request");
                (planned.index != 4).then(Instant::now)
            },
        )
        .await;
        assert_eq!(
            (driven.scheduled, driven.sent, driven.missed, driven.capped),
            (10, 8, 2, 0)
        );
        assert_eq!(driven.lateness_us, [0; 8]);
    }

    /// Open-loop arrivals keep the offered rate whatever responses do,
    /// plan nothing in an arrivals-free tail, count a stalled driver's late
    /// arrivals missed instead of bursting them, count arrivals over the
    /// in-flight bound capped.
    ///
    /// # Panics
    ///
    /// Panics when a schedule or driver count is wrong.
    #[test]
    fn arrivals_preserve_offered_rate() {
        let planned = Schedule::new(vec![
            (100.0, Duration::from_secs(1)),
            (50.0, Duration::from_secs(2)),
        ])
        .planned();
        assert_eq!(planned.len(), 200);
        assert_eq!(planned[100].offset, Duration::from_secs(1));
        assert_eq!(planned[101].offset, Duration::from_millis(1_020));
        let tailed = Schedule::new(vec![
            (100.0, Duration::from_secs(1)),
            (0.0, Duration::from_millis(20)),
        ])
        .planned();
        assert_eq!(tailed.len(), 100, "an arrivals-free tail plans nothing");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a paused test runtime");
        runtime.block_on(async {
            let calls = Mutex::new(JoinSet::new());
            let schedule = Schedule::new(vec![(100.0, Duration::from_secs(1))]);
            let slow = || async {
                let sent = Instant::now();
                tokio::time::sleep(Duration::from_secs(5)).await;
                Some(sent)
            };
            let driven = open_loop(
                &schedule,
                Instant::now(),
                Arc::new(Semaphore::new(1_000)),
                1_000,
                &calls,
                |_| slow(),
            )
            .await;
            assert_eq!(
                (driven.scheduled, driven.sent, driven.missed, driven.capped),
                (100, 100, 0, 0)
            );
            assert_eq!(driven.peak_in_flight, 100);
            assert!(driven.lateness_us.iter().all(|late| *late == 0));
            let schedule = Schedule::new(vec![(100.0, Duration::from_millis(100))]);
            let driven = open_loop(
                &schedule,
                Instant::now(),
                Arc::new(Semaphore::new(2)),
                2,
                &calls,
                |_| slow(),
            )
            .await;
            assert_eq!((driven.scheduled, driven.sent, driven.capped), (10, 2, 8));
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a test runtime");
        runtime.block_on(async {
            let calls = Mutex::new(JoinSet::new());
            let schedule = Schedule::new(vec![(1_000.0, Duration::from_millis(100))]);
            let driven = open_loop(
                &schedule,
                Instant::now(),
                Arc::new(Semaphore::new(1_000)),
                1_000,
                &calls,
                |planned| {
                    if planned.index == 10 {
                        std::thread::sleep(Duration::from_millis(60));
                    }
                    async { Some(Instant::now()) }
                },
            )
            .await;
            assert_eq!(driven.scheduled, 100);
            assert!(driven.missed >= 30, "{driven:?}");
            assert_eq!(driven.sent + driven.missed + driven.capped, 100);
            assert!(
                driven.lateness_us.iter().any(|late| *late >= 50_000),
                "the stalled arrival's own request start is late: {driven:?}"
            );
        });
    }
}
