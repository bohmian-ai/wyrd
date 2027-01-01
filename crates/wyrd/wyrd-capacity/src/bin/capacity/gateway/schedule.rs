//! Open-loop arrivals: the schedule and driver every paced Gateway window
//! offers its calls through.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use num_traits::ToPrimitive as _;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::gateway::run::micros;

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
    /// Arrivals sent.
    pub sent: u64,
    /// Arrivals dropped for being more than [`MISS_AFTER`] late, or for
    /// waking at or after the schedule's end, when measurement stopped.
    pub missed: u64,
    /// Arrivals dropped because every in-flight slot was held.
    pub capped: u64,
    /// Send lateness of each sent arrival, microseconds.
    pub lateness_us: Vec<u64>,
    /// Most calls open at once.
    pub peak_in_flight: usize,
}

/// Launches every arrival of `schedule` from `start` as its instant comes,
/// never waiting on a response: each sent arrival runs in `calls`, the
/// measurement's owned task set, and holds one of `slots` (sized `cap`)
/// until the future `launch` returns for it completes; an arrival whose
/// wake comes at or after the schedule's end is missed, never sent. Returns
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
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut driven = Driven::default();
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
        driven.lateness_us.push(micros(late));
        driven.sent += 1;
        let call = launch(planned);
        let mut calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
        while calls.try_join_next().is_some() {}
        calls.spawn(async move {
            call.await;
            drop(slot);
        });
    }
    let cap = u32::try_from(cap).unwrap_or(u32::MAX);
    let _all = slots.acquire_many(cap).await;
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
                    if planned.index == 98 {
                        tokio::time::advance(Duration::from_millis(25)).await;
                    }
                    done.fetch_add(1, Ordering::SeqCst);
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
                    std::future::pending::<()>().await;
                    drop(held);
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
            let slow = || async { tokio::time::sleep(Duration::from_secs(5)).await };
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
                    async {}
                },
            )
            .await;
            assert_eq!(driven.scheduled, 100);
            assert!(driven.missed >= 30, "{driven:?}");
            assert_eq!(driven.sent + driven.missed + driven.capped, 100);
            assert!(driven.lateness_us.iter().all(|late| *late <= 20_000));
        });
    }
}
