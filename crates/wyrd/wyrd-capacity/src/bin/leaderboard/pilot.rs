//! What a saved pilot decides: the one rate every gateway runs at.
//!
//! A pilot starts at [`STARTING_RATE`]. Anything wrong with the hosts,
//! driver, provider, control or a product's configuration must be repaired
//! and piloted again at the same rate, whatever else ran out of capacity.
//! Only gateways running out of capacity, with nothing else wrong anywhere,
//! halve the rate, once, for every gateway; a second shortfall ends the
//! attempt. The decision is always recomputed from the pilot's
//! saved observations.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use serde::Serialize;

use crate::record::{Kind, RETRY_RATE, Record, Run, STABLE_MS, STARTING_RATE};
use crate::{Mode, Path};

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
            let (strained, faulty): (Vec<_>, Vec<_>) = ran
                .faults(mode, &record.workload)
                .into_iter()
                .partition(|fault| fault.capacity);
            repair.extend(faulty.iter().map(|fault| named(fault.to_string())));
            let mut strained: Vec<String> = strained.iter().map(ToString::to_string).collect();
            if let Some(run) = ran.run(mode) {
                repair.extend(fixture(run, record).into_iter().map(named));
                let drift = run.drift_ms();
                if drift > STABLE_MS {
                    strained.push(format!("answers slowed by {drift:.1} ms while measuring"));
                }
            }
            // The control has no gateway to run out of capacity.
            let short = if path == Path::Control {
                &mut repair
            } else {
                &mut short
            };
            short.extend(strained.into_iter().map(named));
        }
    }
    let rate = record.workload.rate;
    if !repair.is_empty() {
        Decision::Repair { reasons: repair }
    } else if short.is_empty() {
        Decision::Freeze { rate }
    } else if rate >= STARTING_RATE {
        Decision::Retry {
            rate: RETRY_RATE,
            reasons: short,
        }
    } else {
        Decision::Stop { reasons: short }
    }
}

/// What the driver or provider did wrong in `run` of `record`, or a warmup
/// too short to settle it.
fn fixture(run: &Run, record: &Record) -> Vec<String> {
    let mut faults = run.fixture_faults(&record.workload, &record.machines);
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
