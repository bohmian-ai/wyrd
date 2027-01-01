//! Open-loop arrivals every paced Gateway window offers its calls through,
//! from the owner this driver shares with the Gateway leaderboard.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

pub use wyrd_capacity::capacity::schedule::{Driven, MISS_AFTER, Schedule, open_loop};

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;
    use tokio::time::Instant;
    use wyrd_capacity::experiment::{Phase, Verdict};

    use super::{Schedule, open_loop};
    use crate::cases::Category;
    use crate::gateway::run::{Observed, Samples};
    use crate::tests::case_record;

    /// A paced window whose 1,000 requests each started exactly 5 ms after
    /// their scheduled instant is valid, and one nanosecond more invalidates
    /// the case, from the scheduler through the window's p99 to the verdict.
    ///
    /// # Panics
    ///
    /// Panics when the boundary moves or the nanosecond is lost.
    #[tokio::test(start_paused = true)]
    async fn a_nanosecond_past_the_lateness_limit_invalidates_the_case() {
        for (late_ns, verdict, reasons) in [
            (5_000_000, Verdict::Valid, 0),
            (5_000_001, Verdict::Invalid, 1),
        ] {
            let start = Instant::now();
            let driven = open_loop(
                &Schedule::new(vec![(100.0, Duration::from_secs(10))]),
                start,
                Arc::new(Semaphore::new(64)),
                64,
                &Mutex::new(JoinSet::new()),
                |planned| {
                    let sent = start + planned.offset + Duration::from_nanos(late_ns);
                    async move { Some(sent) }
                },
            )
            .await;
            assert_eq!((driven.sent, driven.missed, driven.capped), (1_000, 0, 0));
            let window = Observed {
                samples: Samples {
                    completion_us: vec![400; 1_000],
                    offered: Some(driven),
                    ..Samples::default()
                },
                ..Observed::default()
            }
            .repetition();
            let record = case_record(
                Category::Gateway,
                "buffered-1kib-capture-metadata.c64",
                None,
                Box::new(move |_, phase, repetition| {
                    if phase == Phase::Repetition(1) {
                        repetition.arrivals = window.arrivals;
                        repetition.lateness.clone_from(&window.lateness);
                    }
                }),
            )
            .await;
            assert_eq!(
                record.verdict, verdict,
                "{late_ns} ns: {:?}",
                record.reasons
            );
            assert_eq!(
                record
                    .reasons
                    .iter()
                    .filter(|reason| reason.contains("send-lateness p99 5001 µs exceeds 5000 µs"))
                    .count(),
                reasons,
                "{late_ns} ns: {:?}",
                record.reasons
            );
        }
    }
}
