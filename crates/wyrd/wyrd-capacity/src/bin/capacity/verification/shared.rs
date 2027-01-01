//! The highest rate all three SDKs share, read from saved reports.
//!
//! Nothing here runs a case or searches for a rate. It reads saved Full
//! single-Assert direct records, one per SDK and rate and repeat, and says
//! which rate every SDK is confirmed to sustain and which tested rate above
//! it failed. A rate counts as confirmed for an SDK only when at least
//! [`REPEATS`] independent runs met every goal and none missed one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use chrono::{DateTime, Utc};
use wyrd_capacity::experiment::{Allowances, Mode, Outcome, Over, Record, StepRecord, Verdict};

use super::ASSERT_STEP;
use super::driver::Language;
use super::reference::Key;
use crate::cases::{Category, Clock};
use crate::summary::{CaseRecord, SweepMode};

/// Independent passing runs that confirm a rate for one SDK.
const REPEATS: usize = 2;

/// What a run's goals show about why it missed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limit {
    /// The server's own request time missed, which no SDK can cause.
    Server,
    /// The call took too long although the server answered in time.
    Sdk,
    /// The call and the server were both in time, so the wait was before the
    /// call started: in the driver, which neither goal measures.
    Start,
    /// Another goal is unsettled or unjudged, so nothing is shown.
    Unknown,
}

impl Limit {
    /// What the outcomes `of` a run's goals show about its miss.
    fn of(of: impl Fn(&str) -> Option<Outcome>) -> Self {
        match (of("server-http-p99"), of("invocation-p99")) {
            (Some(Outcome::Missed), _) => Self::Server,
            (Some(Outcome::Met), Some(Outcome::Missed)) => Self::Sdk,
            (Some(Outcome::Met), Some(Outcome::Met)) => Self::Start,
            _ => Self::Unknown,
        }
    }

    /// How the report says it after the missed goal.
    const fn says(self) -> &'static str {
        match self {
            Self::Server => "limited by the server",
            Self::Sdk => "limited by its SDK",
            Self::Start => "delayed before the call started, by neither its SDK nor the server",
            Self::Unknown => "its limit is unknown",
        }
    }
}

/// What one run says about its rate.
#[derive(Debug, Clone, PartialEq)]
enum Found {
    /// Every goal held in every window.
    Met,
    /// A goal was missed.
    Missed {
        /// The first missed goal, in declared order.
        goal: String,
        /// What the run's other goals show caused it.
        limit: Limit,
    },
    /// The run cannot tell.
    Unproven {
        /// Why.
        why: String,
        /// Whether the driver, and not the server, ran out of capacity.
        driver: bool,
    },
}

/// One saved run at one rate through one SDK.
struct Run {
    /// Its file.
    name: String,
    /// When it started, which tells independent runs apart.
    started_at: DateTime<Utc>,
    /// What it found.
    found: Found,
    /// Server cores used, of the vCPUs it had, client cores used and the
    /// server's peak memory, as a table cell.
    resources: String,
}

/// What the runs of one SDK at one rate establish together.
#[derive(Debug, PartialEq)]
enum Standing<'a> {
    /// [`REPEATS`] independent passes and nothing else.
    Confirmed,
    /// Passes, but too few independent ones.
    Unconfirmed,
    /// A valid run missed this goal.
    Failed(&'a Found),
    /// No miss, but a run that cannot tell.
    Unproven(&'a Found),
    /// Not run.
    Untested,
}

/// The standing of `runs`, one SDK's at one rate. One miss fails the rate
/// however many repeats passed.
fn standing(runs: &[Run]) -> Standing<'_> {
    let found = |wanted: fn(&Found) -> bool| runs.iter().map(|run| &run.found).find(|f| wanted(f));
    if let Some(missed) = found(|found| matches!(found, Found::Missed { .. })) {
        return Standing::Failed(missed);
    }
    if let Some(unproven) = found(|found| matches!(found, Found::Unproven { .. })) {
        return Standing::Unproven(unproven);
    }
    let independent: BTreeSet<DateTime<Utc>> = runs.iter().map(|run| run.started_at).collect();
    match independent.len() {
        0 => Standing::Untested,
        count if count < REPEATS => Standing::Unconfirmed,
        _ => Standing::Confirmed,
    }
}

/// What `step` of `case` says about its rate.
fn found(case: &CaseRecord, record: &Record, step: &StepRecord) -> Found {
    if case.verdict != Verdict::Valid {
        return Found::Unproven {
            why: format!("INVALID: {}", case.reasons.join("; ")),
            driver: record
                .reasons
                .iter()
                .any(|reason| reason.code == "driver.saturated"),
        };
    }
    let goals: Vec<(&str, Option<Outcome>)> = record
        .criteria
        .criteria
        .iter()
        .filter(|criterion| criterion.rule.over != Over::Every)
        .filter_map(|criterion| {
            step.criteria
                .iter()
                .find(|judgment| judgment.criterion == criterion.id && judgment.applicable)
                .map(|judgment| (criterion.id.as_str(), judgment.outcome))
        })
        .collect();
    let missed = |goal: &(&str, Option<Outcome>)| goal.1 == Some(Outcome::Missed);
    if let Some((goal, _)) = goals.iter().find(|goal| missed(goal)) {
        return Found::Missed {
            goal: (*goal).to_owned(),
            limit: Limit::of(|id| {
                goals
                    .iter()
                    .find(|goal| goal.0 == id)
                    .and_then(|goal| goal.1)
            }),
        };
    }
    match goals
        .iter()
        .find(|(_, outcome)| *outcome != Some(Outcome::Met))
    {
        None if !goals.is_empty() => Found::Met,
        unsettled => Found::Unproven {
            why: format!(
                "{} is not settled",
                unsettled.map_or("no goal was judged; the run", |(goal, _)| goal)
            ),
            driver: false,
        },
    }
}

/// The resources `step` used over its windows.
fn resources(step: &StepRecord) -> String {
    let seconds: f64 = step.repetitions.iter().map(|window| window.seconds).sum();
    let cores = |cpu: Option<f64>| {
        cpu.filter(|_| seconds > 0.0).map_or_else(
            || "unknown".to_owned(),
            |cpu| format!("{:.2}", cpu / seconds),
        )
    };
    let server = step
        .repetitions
        .iter()
        .map(|window| window.server_cpu_seconds)
        .sum();
    let client = step
        .repetitions
        .iter()
        .map(|window| window.reading("client_cpu_seconds").value)
        .sum();
    let memory = step
        .repetitions
        .iter()
        .filter_map(|window| window.peak_memory_bytes)
        .max()
        .map_or_else(
            || "unknown".to_owned(),
            |bytes| format!("{:.0} MiB", bytes as f64 / 1_048_576.0),
        );
    let vcpus = step
        .repetitions
        .first()
        .and_then(|window| window.provisioned_vcpus)
        .map_or_else(|| "unknown".to_owned(), |vcpus| vcpus.to_string());
    format!(
        "server {} of {vcpus} cores, {memory}; client {} cores",
        cores(server),
        cores(client)
    )
}

/// Why `case` is no evidence for a shared rate, or its record's step.
fn eligible(case: &CaseRecord) -> Result<(&Record, &StepRecord), String> {
    if case.category != Category::Verification.name() || !case.case.starts_with(ASSERT_STEP) {
        return Err("not a direct single-Assert case; a mixed case is its own result".to_owned());
    }
    let record = case.record.as_ref().ok_or("it kept no engine record")?;
    let full = record
        .lifecycle
        .as_ref()
        .is_some_and(|lifecycle| lifecycle.allowances == Allowances::L1);
    if case.mode != SweepMode::Standard
        || case.profile.is_some()
        || record.mode != Mode::Full
        || !full
    {
        return Err("only an unprofiled run on the full clock is evidence".to_owned());
    }
    let step = record
        .steps
        .iter()
        .find(|step| step.id == case.case)
        .ok_or("it did not run its step")?;
    Ok((record, step))
}

/// What must be equal between two runs of one search: the host, workload and
/// limits ([`Key`]), the source and binaries, and the server's vCPUs.
fn identity(record: &Record, step: &StepRecord) -> (Key, serde_json::Value, String, Option<u64>) {
    (
        Key::recorded(record, Clock::Full),
        record.build.clone(),
        record.commit.clone(),
        step.repetitions
            .first()
            .and_then(|window| window.provisioned_vcpus),
    )
}

/// The reading of the saved L1 records at `paths`, sweeps or cases.
///
/// # Errors
///
/// Returns a message for an unreadable record, or when none is evidence for
/// a shared rate.
pub fn report(paths: &[&Path]) -> Result<String, String> {
    let mut cases = Vec::new();
    for path in paths {
        cases.extend(crate::summary::cases(path)?);
    }
    read(&cases)
}

/// The reading of `cases`, each with the name it is reported by: every run
/// by rate and SDK, then the highest rate confirmed on all three SDKs and the
/// lowest tested rate that failed above it. The first eligible case sets the
/// host and build; a run of any other is listed and never read.
///
/// # Errors
///
/// Returns a message when no case is evidence.
fn read(cases: &[(String, CaseRecord)]) -> Result<String, String> {
    let mut tested: BTreeMap<u64, BTreeMap<Language, Vec<Run>>> = BTreeMap::new();
    let mut ignored = Vec::new();
    let mut search = None;
    for (name, case) in cases {
        let run = eligible(case).and_then(|(record, step)| {
            let identity = identity(record, step);
            if search.get_or_insert_with(|| identity.clone()) != &identity {
                return Err(
                    "another host, build, workload or vCPU count than the first run".to_owned(),
                );
            }
            let language = Language::ALL
                .into_iter()
                .find(|language| {
                    step.params
                        .get("language")
                        .is_some_and(|named| named == language.name())
                })
                .ok_or("it names no SDK")?;
            let rate = step
                .params
                .get("rate")
                .and_then(serde_json::Value::as_u64)
                .ok_or("it names no rate")?;
            let run = Run {
                name: name.clone(),
                started_at: case.started_at,
                found: found(case, record, step),
                resources: resources(step),
            };
            Ok((rate, language, run))
        });
        match run {
            Ok((rate, language, run)) => tested
                .entry(rate)
                .or_default()
                .entry(language)
                .or_default()
                .push(run),
            Err(why) => ignored.push(format!("- not read: {name}: {why}")),
        }
    }
    if tested.is_empty() {
        return Err(format!(
            "no record is evidence for a shared SDK rate\n{}",
            ignored.join("\n")
        ));
    }
    let mut out = String::from(
        "Highest shared SDK rate, direct single-Assert verification\n\n| Rate | SDK | Result | Resources | Record |\n|---|---|---|---|---|\n",
    );
    for (rate, languages) in &tested {
        for (language, runs) in languages {
            for run in runs {
                let result = match &run.found {
                    Found::Met => "met".to_owned(),
                    Found::Missed { goal, .. } => format!("missed {goal}"),
                    Found::Unproven { why, .. } => format!("unproven: {why}"),
                };
                let _ = writeln!(
                    out,
                    "| {rate}/s | {} | {} | {} | {} |",
                    language.name(),
                    result.replace('|', "\\|"),
                    run.resources,
                    run.name
                );
            }
        }
    }
    out.push('\n');
    out.push_str(&bracket(&tested));
    for line in ignored {
        let _ = writeln!(out, "{line}");
    }
    Ok(out)
}

/// The bracket `tested` establishes. The highest confirmed rate must lie
/// below the lowest failing one, so a pass above a failure claims nothing. The
/// server's ceiling is unknown when any run up to and at the failing rate
/// saturated its driver, whatever else failed there; when nothing failed; and
/// when no miss at the failing rate was the server's.
fn bracket(tested: &BTreeMap<u64, BTreeMap<Language, Vec<Run>>>) -> String {
    let standings = |rate: u64| {
        Language::ALL.map(|language| {
            let runs = tested[&rate].get(&language).map_or(&[][..], Vec::as_slice);
            (language, standing(runs))
        })
    };
    let failed = tested.keys().copied().find(|rate| {
        standings(*rate)
            .iter()
            .any(|(_, standing)| matches!(standing, Standing::Failed(_)))
    });
    let below = |rate: &u64| failed.is_none_or(|failed| *rate < failed);
    let highest = tested.keys().copied().filter(below).rfind(|rate| {
        standings(*rate)
            .iter()
            .all(|(_, standing)| *standing == Standing::Confirmed)
    });
    let mut out = highest.map_or_else(
        || "Highest confirmed on all three SDKs: none\n".to_owned(),
        |rate| format!("Highest confirmed on all three SDKs: {rate}/s\n"),
    );
    for rate in tested
        .keys()
        .copied()
        .filter(below)
        .filter(|rate| highest.is_none_or(|highest| *rate > highest))
    {
        let missing: Vec<String> = standings(rate)
            .into_iter()
            .filter_map(|(language, standing)| {
                let why = match standing {
                    Standing::Confirmed => return None,
                    Standing::Unconfirmed => format!("passed fewer than {REPEATS} times"),
                    Standing::Untested => "was not run".to_owned(),
                    Standing::Failed(_) => "failed".to_owned(),
                    Standing::Unproven(Found::Unproven { driver: true, .. }) => {
                        "saturated its driver".to_owned()
                    }
                    Standing::Unproven(_) => "is unproven".to_owned(),
                };
                Some(format!("{} {why}", language.name()))
            })
            .collect();
        let _ = writeln!(out, "Not confirmed at {rate}/s: {}", missing.join(", "));
    }
    if let Some(rate) = failed {
        let misses: Vec<String> = standings(rate)
            .into_iter()
            .filter_map(|(language, standing)| match standing {
                Standing::Failed(Found::Missed { goal, limit }) => Some(format!(
                    "{} missed {goal}, {}",
                    language.name(),
                    limit.says()
                )),
                _ => None,
            })
            .collect();
        let _ = writeln!(out, "Next tested failure: {rate}/s: {}", misses.join("; "));
    }
    let any = |rate: &u64, wanted: fn(&Found) -> bool| {
        tested[rate]
            .values()
            .flatten()
            .any(|run| wanted(&run.found))
    };
    let saturated = tested
        .keys()
        .filter(|rate| highest.is_none_or(|highest| **rate > highest))
        .filter(|rate| failed.is_none_or(|failed| **rate <= failed))
        .find(|rate| {
            any(rate, |found| {
                matches!(found, Found::Unproven { driver: true, .. })
            })
        });
    let server = |found: &Found| {
        matches!(
            found,
            Found::Missed {
                limit: Limit::Server,
                ..
            }
        )
    };
    let unknown = match (saturated, failed) {
        (Some(rate), _) => format!("the driver saturated first, at {rate}/s"),
        (None, None) => "no tested rate failed".to_owned(),
        (None, Some(rate)) if !any(&rate, server) => {
            format!("no miss at {rate}/s was the server's")
        }
        (None, Some(_)) => return out,
    };
    let _ = writeln!(out, "Server ceiling: unknown: {unknown}");
    out
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Duration, Utc};
    use wyrd_capacity::experiment::{Outcome, Reason, Verdict};

    use super::read;
    use crate::cases::Category;
    use crate::summary::CaseRecord;
    use crate::tests::{case_record, case_script};

    /// Saved Full runs of the three SDKs, each a copy of one measured record
    /// with the rate, start and outcome a scenario needs.
    struct Saved {
        /// One measured record per SDK.
        measured: [(&'static str, CaseRecord); 3],
        /// The runs so far.
        runs: Vec<(String, CaseRecord)>,
    }

    impl Saved {
        /// Measures one scripted record per SDK that meets every goal.
        async fn new() -> Self {
            let record = |selector: &'static str| {
                case_record(
                    Category::Verification,
                    selector,
                    None,
                    case_script("verifications", 90_000.0, 0.0, 300_000),
                )
            };
            Self {
                measured: [
                    ("rust", record("direct-verify-assert-r3000").await),
                    ("python", record("direct-verify-assert-python-r3000").await),
                    (
                        "typescript",
                        record("direct-verify-assert-typescript-r3000").await,
                    ),
                ],
                runs: Vec::new(),
            }
        }

        /// Adds `repeats` independent passing runs of every SDK at `rate`.
        fn passes(&mut self, rate: u64, repeats: usize) {
            for _ in 0..repeats {
                for sdk in ["rust", "python", "typescript"] {
                    self.run(sdk, rate);
                }
            }
        }

        /// Adds one passing run of `sdk` at `rate` and returns it to adjust.
        fn run(&mut self, sdk: &str, rate: u64) -> &mut CaseRecord {
            let mut case = self
                .measured
                .iter()
                .find(|(name, _)| *name == sdk)
                .map(|(_, case)| case.clone())
                .expect("a measured SDK");
            let started: DateTime<Utc> = case.started_at;
            let n = self.runs.len();
            case.started_at = started + Duration::hours(i64::try_from(n).expect("few runs"));
            let step = &mut case.record.as_mut().expect("a record").steps[0];
            step.params.insert("rate".to_owned(), rate.into());
            self.runs.push((format!("{sdk}-{rate}-{n}.json"), case));
            &mut self.runs.last_mut().expect("just pushed").1
        }

        /// Adds an INVALID run of `sdk` at `rate` whose driver saturated.
        fn saturates(&mut self, sdk: &str, rate: u64) {
            let case = self.run(sdk, rate);
            case.verdict = Verdict::Invalid;
            case.reasons = vec!["the driver used 7 cores".to_owned()];
            let record = case.record.as_mut().expect("a record");
            let reason = Reason::new("driver.saturated", "the driver used 7 cores");
            record.reasons.push(reason);
        }

        /// Adds a VALID run of `sdk` at `rate` that missed `goals`.
        fn misses(&mut self, sdk: &str, rate: u64, goals: &[&str]) -> &mut CaseRecord {
            let case = self.run(sdk, rate);
            let step = &mut case.record.as_mut().expect("a record").steps[0];
            for judgment in &mut step.criteria {
                if goals.contains(&judgment.criterion.as_str()) {
                    judgment.outcome = Some(Outcome::Missed);
                }
            }
            case
        }
    }

    /// A miss of the arrival goal alone blames neither the SDK nor the
    /// server, one beside an unsettled server goal names no limit, and a
    /// driver that saturated at the failing rate itself leaves the server's
    /// ceiling unknown although the server missed there too.
    ///
    /// # Panics
    ///
    /// Panics when a miss is blamed on what its run did not show.
    #[tokio::test(start_paused = true)]
    async fn a_miss_is_blamed_only_on_what_the_run_shows() {
        let mut saved = Saved::new().await;
        saved.passes(3_000, 2);
        saved.misses("python", 4_000, &["arrival-p99"]);
        let report = read(&saved.runs).expect("evidence");
        assert!(
            report.contains("python missed arrival-p99, delayed before the call started, by neither its SDK nor the server\nServer ceiling: unknown: no miss at 4000/s was the server's\n"),
            "{report}"
        );

        let unsettled = saved.misses("typescript", 4_000, &["invocation-p99"]);
        let step = &mut unsettled.record.as_mut().expect("a record").steps[0];
        for judgment in &mut step.criteria {
            if judgment.criterion == "server-http-p99" {
                judgment.outcome = Some(Outcome::Unsettled);
            }
        }
        let report = read(&saved.runs).expect("evidence");
        assert!(
            report.contains("typescript missed invocation-p99, its limit is unknown\n"),
            "{report}"
        );

        saved.misses("rust", 4_000, &["server-http-p99"]);
        let report = read(&saved.runs).expect("evidence");
        assert!(!report.contains("Server ceiling"), "{report}");
        saved.saturates("python", 4_000);
        let report = read(&saved.runs).expect("evidence");
        assert!(
            report.contains("rust missed server-http-p99, limited by the server"),
            "{report}"
        );
        assert!(
            report.contains("Server ceiling: unknown: the driver saturated first, at 4000/s\n"),
            "{report}"
        );
    }

    /// The rate confirmed on every SDK is bracketed by the next tested
    /// failure, naming its first missed goal and what limited it; a pass in
    /// between that lacks a repeat claims nothing and is listed.
    ///
    /// # Panics
    ///
    /// Panics when an unconfirmed pass or the wrong limit is reported.
    #[tokio::test(start_paused = true)]
    async fn a_confirmed_rate_is_bracketed_by_the_next_failure() {
        let mut saved = Saved::new().await;
        saved.passes(2_000, 2);
        saved.passes(3_000, 1);
        saved.run("rust", 3_000);
        saved.misses("python", 4_000, &["arrival-p99"]);
        saved.misses("rust", 4_000, &["invocation-p99", "server-http-p99"]);
        let report = read(&saved.runs).expect("evidence");
        for line in [
            "Highest confirmed on all three SDKs: 2000/s\n",
            "Not confirmed at 3000/s: python passed fewer than 2 times, typescript passed fewer than 2 times\n",
            "Next tested failure: 4000/s: rust missed invocation-p99, limited by the server; python missed arrival-p99, delayed before the call started, by neither its SDK nor the server\n",
            "| 4000/s | python | missed arrival-p99 | server 0.50 of ",
        ] {
            assert!(report.contains(line), "{line} in {report}");
        }
        assert!(!report.contains("unknown"), "{report}");

        let copy = saved.runs[1].clone();
        let mut copied = saved.runs[..3].to_vec();
        copied.push(copy);
        assert!(
            read(&copied)
                .expect("evidence")
                .contains("Highest confirmed on all three SDKs: none\n"),
            "the same run twice is not a repeat"
        );
    }

    /// One miss fails its rate although another run passed, and a pass above
    /// it does not raise the bracket.
    ///
    /// # Panics
    ///
    /// Panics when a pass hides a miss.
    #[tokio::test(start_paused = true)]
    async fn a_pass_never_outranks_a_miss() {
        let mut saved = Saved::new().await;
        saved.passes(2_000, 2);
        saved.passes(3_000, 2);
        saved.misses("typescript", 3_000, &["invocation-p99"]);
        saved.passes(4_000, 2);
        let report = read(&saved.runs).expect("evidence");
        assert!(
            report.contains(
                "SDKs: 2000/s\nNext tested failure: 3000/s: typescript missed invocation-p99, limited by its SDK\nServer ceiling: unknown: no miss at 3000/s was the server's\n"
            ),
            "{report}"
        );
    }

    /// A failing higher rate from another build, a Fast run and a mixed case
    /// are listed and close no bracket, and a driver that saturates first
    /// leaves the server's ceiling unknown even beside a later failure.
    ///
    /// # Panics
    ///
    /// Panics when unmatched evidence closes the bracket or a saturated
    /// driver is read as the server's limit.
    #[tokio::test(start_paused = true)]
    async fn unmatched_or_saturated_runs_leave_the_ceiling_unknown() {
        let mut saved = Saved::new().await;
        saved.passes(3_000, 2);
        let other = saved.misses("rust", 4_000, &["server-http-p99"]);
        other.record.as_mut().expect("a record").build["rustflags"] = "other".into();
        let fast = saved.misses("rust", 4_000, &["server-http-p99"]);
        fast.record
            .as_mut()
            .and_then(|record| record.lifecycle.as_mut())
            .expect("a lifecycle")
            .allowances = wyrd_capacity::experiment::Allowances::L1_FAST;
        let mixed = saved.misses("rust", 4_000, &["server-http-p99"]);
        mixed.case = crate::verification::MIXED.to_owned();
        let report = read(&saved.runs).expect("evidence");
        assert_eq!(report.matches("- not read: ").count(), 3, "{report}");
        assert!(
            report.contains("SDKs: 3000/s\nServer ceiling: unknown: no tested rate failed\n"),
            "{report}"
        );

        saved.saturates("python", 4_000);
        saved.misses("rust", 5_000, &["server-http-p99"]);
        let report = read(&saved.runs).expect("evidence");
        assert!(report.contains("SDKs: 3000/s\n"), "{report}");
        assert!(report.contains("python saturated its driver"), "{report}");
        assert!(
            report.contains("Server ceiling: unknown: the driver saturated first, at 4000/s\n"),
            "{report}"
        );
    }
}
