//! What a saved pilot decides: the one rate every gateway runs at.
//!
//! A pilot starts at [`STARTING_RATE`]. Anything wrong with the hosts,
//! driver, provider, control or a product's configuration must be repaired
//! and piloted again at the same rate. Only a gateway running out of
//! capacity halves the rate, once, for every gateway; a second shortfall
//! ends the attempt. The decision is always recomputed from the pilot's
//! saved observations.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use serde::Serialize;

use crate::leaderboard::record::{Kind, PathRecord, Record, Run, STABLE_MS};
use crate::leaderboard::{Mode, Path};

/// Requests per second the first pilot offers every path.
pub const STARTING_RATE: f64 = 200.0;

/// What a pilot established.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Every path held this rate; official runs use it.
    Freeze {
        /// Requests per second.
        rate: f64,
    },
    /// Only capacity fell short: pilot every path again at this rate.
    Retry {
        /// Requests per second.
        rate: f64,
        /// Which gateways fell short, and how.
        reasons: Vec<String>,
    },
    /// Something other than capacity was wrong: fix it and pilot this rate
    /// again.
    Repair {
        /// What was wrong.
        reasons: Vec<String>,
    },
    /// The halved rate also exceeded capacity, so there is no common rate.
    Stop {
        /// Which gateways fell short, and how.
        reasons: Vec<String>,
    },
}

/// What `record` decides.
#[must_use]
pub fn decide(record: &Record) -> Decision {
    let mut repair: Vec<String> = Vec::new();
    if record.kind != Kind::Pilot {
        repair.push("the record is not a pilot".to_owned());
    }
    repair.extend(
        record
            .ineligible()
            .into_iter()
            .filter(|reason| !reason.starts_with("pilot:")),
    );
    let mut short = Vec::new();
    for path in Path::ALL {
        let Some(ran) = record.path(path) else {
            repair.push(format!("{path} was skipped"));
            continue;
        };
        if let Err(error) = &ran.memory_check
            && path != Path::Control
        {
            repair.push(format!("{path}: the memory collector is unproven: {error}"));
        }
        for mode in Mode::ALL {
            let named = |reason: String| format!("{path}, {mode}: {reason}");
            let driven = ran.run(mode).map(fixture).unwrap_or_default();
            if !driven.is_empty() {
                repair.extend(driven.into_iter().map(named));
                continue;
            }
            let shortfall = overloaded(ran, mode);
            if shortfall.is_empty() {
                repair.extend(ran.faults(mode, &record.workload).into_iter().map(named));
            } else if path == Path::Control {
                repair.extend(shortfall.into_iter().map(named));
            } else {
                short.extend(shortfall.into_iter().map(named));
            }
        }
    }
    let rate = record.workload.rate;
    if !repair.is_empty() {
        Decision::Repair { reasons: repair }
    } else if short.is_empty() {
        Decision::Freeze { rate }
    } else if rate >= STARTING_RATE {
        Decision::Retry {
            rate: STARTING_RATE / 2.0,
            reasons: short,
        }
    } else {
        Decision::Stop { reasons: short }
    }
}

/// What the driver or provider did wrong in `run`, or a warmup too short to
/// settle it.
fn fixture(run: &Run) -> Vec<String> {
    let mut faults = run.fixture_faults();
    if run.missed + run.capped > 0 {
        faults.push(format!(
            "the driver missed {} arrivals",
            run.missed + run.capped
        ));
    }
    let drift = run.drift_ms();
    if drift < -STABLE_MS {
        faults.push(format!(
            "still warming up: {:.1} ms faster by the end",
            -drift
        ));
    }
    faults
}

/// How `path` ran out of capacity in `mode`: calls timed out or were turned
/// away, answers kept slowing, or logs arrived only after the allowed time.
/// A log that never arrived is a fault, not a backlog.
fn overloaded(path: &PathRecord, mode: Mode) -> Vec<String> {
    let Some(run) = path.run(mode) else {
        return Vec::new();
    };
    let mut short = Vec::new();
    let refused = run
        .calls
        .iter()
        .filter_map(|call| call.error.as_deref())
        .filter(|error| {
            *error == "timed out" || *error == "status 429" || error.starts_with("status 5")
        })
        .count();
    if refused > 0 {
        short.push(format!("{refused} calls timed out or were turned away"));
    }
    let drift = run.drift_ms();
    if drift > STABLE_MS {
        short.push(format!("answers slowed by {drift:.1} ms while measuring"));
    }
    if path.path != Path::Control && run.logged_seconds.is_none() && run.logged() >= 1.0 {
        short.push("the logging backlog outlasted 60 s".to_owned());
    }
    short
}
