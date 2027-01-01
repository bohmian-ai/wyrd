//! What a saved record may claim, one fault at a time, and the client and
//! provider against each other over loopback.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser as _;
use uuid::Uuid;
use wyrd_capacity::experiment::{self, HostRecord, Source};

use super::agent::Logged;
use super::client::{Client, Endpoint, Loaded};
use super::corpus::{ANSWER_TOKENS, CALLERS, Corpus, INPUT_TOKENS, QUESTIONS};
use super::memory::{Memory, Peak};
use super::pilot::{Decision, decide};
use super::provider::{MODEL, Provider};
use super::record::{
    CLOCK, Call, Denial, Followed, Kind, Log, METHOD, Machine, Machines, PathRecord, Product,
    RETRY_RATE, Receipt, Record, Refused, Run, STARTING_RATE, Workload, caller, workload,
};
use super::table::{Sort, render};
use super::{Arguments, Mode, Path, file, reconciled, timed_logs, unchanged, unissued};

/// One injected defect.
type Mutation = fn(&mut Record);

/// Nanoseconds the synthetic control takes to answer whole.
const CONTROL_NS: u64 = 1_181_000_000;

/// Nanoseconds `path` adds to the control's times.
fn added(path: Path) -> u64 {
    match path {
        Path::Control => 0,
        Path::Wyrd => 2_000_000,
        Path::LiteLlm => 20_000_000,
        Path::MaximBifrost => 4_000_000,
        Path::Kong => 8_000_000,
    }
}

/// A Linux host `name` of the published gateway size.
fn machine(name: &str) -> Machine {
    Machine {
        name: name.to_owned(),
        host: HostRecord {
            os: "linux".to_owned(),
            os_version: "6.12".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_model: "test".to_owned(),
            logical_cpus: 16,
            memory_bytes: 31 << 30,
            storage: "local".to_owned(),
            fingerprint: "linux test host".to_owned(),
        },
        binary_sha256: "ab".repeat(32),
    }
}

/// A faultless load of `workload` on `path`.
fn run(path: Path, mode: Mode, workload: &Workload) -> Run {
    let [warmup, measured] = workload.calls();
    let calls: Vec<Call> = (0..warmup + measured)
        .map(|index| {
            let done_ns = CONTROL_NS + added(path) + index % 3 * 10_000;
            let (question_index, caller) = Corpus::sequence(index);
            Call {
                id: Uuid::new_v4(),
                scheduled_index: index,
                question_index,
                caller,
                warmup: index < warmup,
                late_ns: 100_000,
                first_ns: match mode {
                    Mode::Buffered => done_ns,
                    Mode::Streaming => done_ns - 980_000_000,
                },
                done_ns,
                error: None,
            }
        })
        .collect();
    Run {
        mode,
        scheduled: warmup + measured,
        missed: 0,
        capped: 0,
        peak_in_flight: 3,
        receipts: calls
            .iter()
            .map(|call| Receipt {
                id: Some(call.id),
                mode,
                credential: true,
                caller_secret: false,
                question_index: Some(call.question_index),
                late_ns: 500_000,
            })
            .collect(),
        logs: match path {
            Path::Control => Vec::new(),
            _ => calls.iter().map(log).collect(),
        },
        logged_seconds: (path != Path::Control).then_some(1.5),
        calls,
        driver_cores: 0.5,
        provider_cores: 0.5,
        stack_cores: (path != Path::Control).then_some(1.25),
        memory: match path {
            Path::Control => Memory::Unavailable("nothing is deployed".to_owned()),
            _ => Memory::Peak(Peak {
                source: "/proc/<pid>/smaps_rollup Pss".to_owned(),
                interval_ms: 500,
                samples: 60,
                processes: 9,
                opening_mib: 400.0,
                // The fastest holds the most.
                highest_mib: 900.0 - added(path) as f64 / 1e5,
                sample_ms: 3.0,
            }),
        },
    }
}

/// The record a gateway owes `call`.
fn log(call: &Call) -> Log {
    Log {
        id: Some(call.id),
        caller: caller(call.caller),
        model: MODEL.to_owned(),
        succeeded: true,
        input_tokens: INPUT_TOKENS,
        output_tokens: ANSWER_TOKENS,
        duration_ms: (call.done_ns - call.late_ns) as f64 / 1e6,
        body: false,
        secret: false,
    }
}

/// A faultless record of `kind` at `rate` on the approved clock, in which
/// every path holds.
fn record(kind: Kind, rate: f64) -> Record {
    let workload = workload(&Corpus::new(), rate, CLOCK);
    let paths = Path::ALL
        .into_iter()
        .map(|path| PathRecord {
            path,
            product: Product {
                version: format!("{path} 1.0"),
                configuration: BTreeMap::from([("config".to_owned(), "0a".to_owned())]),
                ..Product::default()
            },
            denials: [(Refused::InvalidKey, 401), (Refused::NoModelAccess, 403)]
                .into_iter()
                .filter(|_| path != Path::Control)
                .map(|(refused, status)| Denial {
                    refused,
                    status,
                    receipts: 0,
                })
                .collect(),
            runs: Mode::ALL.map(|mode| run(path, mode, &workload)).into(),
            memory_check: Ok([64.0, 32.0]),
            left_behind: Some(Vec::new()),
            failure: None,
        })
        .collect();
    Record {
        id: Uuid::now_v7(),
        method: METHOD,
        kind,
        command: "mise run benchmark:gateway:leaderboard".to_owned(),
        started_at: chrono::Utc::now(),
        elapsed_seconds: 600.0,
        traffic_seconds: 400,
        source: Source::from_diff("c".repeat(40), &[], false),
        profile: "dist".to_owned(),
        features: "cloud".to_owned(),
        machines: Machines {
            driver: machine("driver"),
            gateway: machine("gateway"),
            provider: machine("provider"),
            zone: Some("zone-a".to_owned()),
        },
        workload,
        pilot: (kind == Kind::Official || rate < STARTING_RATE).then(|| Followed {
            sha256: "ef".repeat(32),
            rate,
        }),
        paths,
    }
}

/// `path` in `record`.
fn path(record: &mut Record, path: Path) -> &mut PathRecord {
    record
        .paths
        .iter_mut()
        .find(|ran| ran.path == path)
        .unwrap()
}

/// Wyrd's buffered load in `record`, which a fault is injected into.
fn wyrd(record: &mut Record) -> &mut Run {
    &mut path(record, Path::Wyrd).runs[0]
}

/// The first cell of `gateway`'s row in the `mode` table of `text`.
fn rank(text: &str, mode: Mode, gateway: Path) -> String {
    cells(text, mode, gateway)[0].clone()
}

/// The cells of `gateway`'s row in the `mode` table of `text`.
fn cells(text: &str, mode: Mode, gateway: Path) -> Vec<String> {
    let title = match mode {
        Mode::Buffered => "## Buffered",
        Mode::Streaming => "## Streaming",
    };
    let table = text.split(title).nth(1).unwrap();
    let row = table
        .lines()
        .find(|line| line.starts_with("| ") && line.contains(&format!(" {gateway} ")))
        .unwrap();
    row.trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

/// A faultless official record survives its JSON form and ranks every
/// gateway by its mean less the control's, with the control's percentiles
/// beside the gateway's own; memory sorts separately.
///
/// # Panics
///
/// Panics when a figure or order is wrong.
#[test]
fn gateways_rank_by_mean_added_time() {
    let saved = serde_json::to_vec(&record(Kind::Official, RETRY_RATE)).unwrap();
    let records: Vec<Record> = vec![serde_json::from_slice(&saved).unwrap()];
    let text = render(&records, Sort::Rank);
    let order = [Path::Wyrd, Path::MaximBifrost, Path::Kong, Path::LiteLlm];
    for mode in Mode::ALL {
        for (place, gateway) in (1..).zip(order) {
            let cells = cells(&text, mode, gateway);
            assert_eq!(cells[0], place.to_string(), "{text}");
            assert_eq!(cells[2], format!("{:.2}", added(gateway) as f64 / 1e6));
        }
    }
    assert_eq!(
        cells(&text, Mode::Streaming, Path::Kong)[3..],
        [
            "209.01 (201.01)",
            "209.02 (201.02)",
            "1189.01 (1181.01)",
            "1189.02 (1181.02)",
            "1.25",
            "100%",
            "820",
            "0"
        ]
    );
    let by_memory = render(&records, Sort::Memory);
    let position = |gateway: Path| by_memory.find(&format!("| {gateway} |")).unwrap();
    assert!(
        position(Path::LiteLlm) < position(Path::Wyrd),
        "{by_memory}"
    );
}

/// Every single fault of a gateway's own run, made in Wyrd's, and the reason
/// the tables must give for it.
const FAULTS: &[(Mutation, &str)] = &[
    (
        |record| _ = wyrd(record).logs.pop(),
        "an answered call has no log",
    ),
    (
        |record| {
            let logs = &mut wyrd(record).logs;
            logs.push(logs[0].clone());
        },
        "a call is logged more than once",
    ),
    (
        |record| wyrd(record).logs[0].body = true,
        "a log holds a message body",
    ),
    (
        |record| wyrd(record).logs[0].secret = true,
        "a log holds a key",
    ),
    (
        |record| wyrd(record).logs[0].output_tokens -= 1,
        "a caller's token totals are wrong",
    ),
    (
        |record| {
            let log = &mut wyrd(record).logs[0];
            log.caller = "outsider".to_owned();
        },
        "a log names the wrong caller",
    ),
    (
        |record| wyrd(record).logs[0].model = "other-model".to_owned(),
        "a log names the wrong model",
    ),
    (
        |record| wyrd(record).logs[0].succeeded = false,
        "a log records the wrong outcome",
    ),
    (
        |record| wyrd(record).logs[0].duration_ms = 3.0,
        "a log's duration is wrong",
    ),
    (
        |record| wyrd(record).logs[0].id = None,
        "a log records a call nobody made",
    ),
    (
        |record| wyrd(record).logged_seconds = None,
        "logs were never complete after the load ended",
    ),
    (
        |record| wyrd(record).logged_seconds = Some(60.5),
        "logs were not complete within 60 s of the load ending",
    ),
    (
        |record| wyrd(record).receipts[0].caller_secret = true,
        "a caller's key reached the provider",
    ),
    (
        |record| wyrd(record).receipts[0].credential = false,
        "the provider received a call without its credential",
    ),
    (
        |record| wyrd(record).receipts[0].question_index = None,
        "the provider received a changed request",
    ),
    (
        |record| wyrd(record).receipts[0].question_index = Some(7),
        "the provider received another question than the call asked",
    ),
    (
        |record| wyrd(record).calls[0].question_index = 7,
        "a call left the scheduled sequence of questions and callers",
    ),
    (
        |record| wyrd(record).calls[0].scheduled_index = 20,
        "a call has no place of its own in the schedule",
    ),
    (
        |record| _ = wyrd(record).receipts.pop(),
        "the provider never received a call",
    ),
    (
        |record| {
            let receipts = &mut wyrd(record).receipts;
            receipts.push(receipts[0].clone());
        },
        "the provider received a call more than once",
    ),
    (
        |record| wyrd(record).calls[0].error = Some("status 500".to_owned()),
        "a call failed: status 500",
    ),
    (
        |record| {
            let run = wyrd(record);
            let dropped = run.calls.pop().unwrap().id;
            run.receipts.retain(|receipt| receipt.id != Some(dropped));
            run.logs.retain(|log| log.id != Some(dropped));
            run.capped = 1;
        },
        "3999 of 4000 scheduled calls were sent (0 missed, 1 over the in-flight limit)",
    ),
    (
        |record| path(record, Path::Wyrd).denials[0].status = 200,
        "an invalid key was not refused",
    ),
    (
        |record| path(record, Path::Wyrd).denials[1].receipts = 1,
        "a key without model access was not refused",
    ),
    (
        |record| {
            path(record, Path::Wyrd).product.unsupported = vec!["streamed usage".to_owned()];
        },
        "unsupported: streamed usage",
    ),
    (
        |record| {
            path(record, Path::Wyrd).left_behind = Some(vec!["volume data".to_owned()]);
        },
        "teardown left volume data",
    ),
    (
        |record| path(record, Path::Wyrd).failure = Some("refused".to_owned()),
        "the path stopped early: refused",
    ),
    (
        |record| {
            for call in &mut wyrd(record).calls[1_000..2_000] {
                call.done_ns += 30_000_000;
            }
        },
        "its times never settled",
    ),
    (
        |record| {
            for call in &mut wyrd(record).calls {
                call.late_ns = 6_000_000;
            }
        },
        "3000 of 3000 sends were not within 5 ms of schedule",
    ),
    (
        |record| _ = path(record, Path::Wyrd).runs.remove(0),
        "no buffered run",
    ),
];

/// Each single fault in Wyrd's observations unranks Wyrd with its reason
/// and leaves every other gateway ranked.
///
/// # Panics
///
/// Panics when a fault still ranks, hides its reason or spreads.
#[test]
fn one_fault_unranks_its_gateway_and_says_why() {
    for (mutate, reason) in FAULTS {
        let mut record = record(Kind::Official, RETRY_RATE);
        mutate(&mut record);
        let text = render(&[record], Sort::Rank);
        assert_eq!(
            rank(&text, Mode::Buffered, Path::Wyrd),
            "unranked",
            "{reason}"
        );
        assert!(
            text.contains(&format!("- Wyrd: {reason}")),
            "{reason}: {text}"
        );
        assert_eq!(rank(&text, Mode::Buffered, Path::MaximBifrost), "1");
    }
}

/// A fault of the control or of the whole run unranks every gateway.
///
/// # Panics
///
/// Panics when any gateway still ranks or the reason is hidden.
#[test]
fn a_fault_of_the_control_or_run_unranks_everything() {
    let faults: &[(Mutation, &str)] = &[
        (
            |record| record.paths.retain(|ran| ran.path != Path::Control),
            "the matching control: was skipped",
        ),
        (
            |record| _ = path(record, Path::Control).runs.remove(0),
            "the matching control: no buffered run",
        ),
        (
            |record| {
                path(record, Path::Control).runs[0].calls[9].error = Some("timed out".to_owned());
            },
            "the matching control: a call failed: timed out",
        ),
        (
            |record| {
                // A control offered less than its gateways.
                let run = &mut path(record, Path::Control).runs[0];
                run.calls.truncate(20);
                run.receipts.truncate(20);
                run.scheduled = 20;
            },
            "the matching control: 20 of 4000 scheduled calls were sent",
        ),
        (
            |record| {
                // A control asked the same questions in another order.
                let run = &mut path(record, Path::Control).runs[0];
                for (call, receipt) in run.calls.iter_mut().zip(&mut run.receipts) {
                    call.question_index = (call.question_index + 1) % QUESTIONS;
                    receipt.question_index = Some(call.question_index);
                }
            },
            "the matching control: a call left the scheduled sequence",
        ),
        (|record| record.pilot = None, "no pilot validated this rate"),
        (
            |record| {
                record.workload.rate = 150.0;
                record.pilot.as_mut().unwrap().rate = 150.0;
            },
            "no pilot validated this rate",
        ),
        (
            |record| record.workload.measured_seconds = 3,
            "its clock is not 10 s of warmup and 30 s measured",
        ),
        (|record| record.method += 1, "measured by method 2, not 1"),
        (
            |record| record.machines.provider.host.logical_cpus = 4,
            "the provider host has 4 CPUs, fewer than the 8 it needs",
        ),
        (
            |record| record.pilot.as_mut().unwrap().rate = 5.0,
            "no pilot validated this rate",
        ),
        (
            |record| record.kind = Kind::Smoke,
            "smoke: local proof of the workflow",
        ),
        (
            |record| record.kind = Kind::Pilot,
            "pilot: rankings are hidden",
        ),
        (
            |record| record.profile = "release-fast".to_owned(),
            "Wyrd was built with the release-fast profile",
        ),
        (
            |record| record.source.dirty = true,
            "the source is not one clean commit",
        ),
        (
            |record| record.machines.provider = record.machines.driver.clone(),
            "driver, gateway and provider must be separate hosts",
        ),
    ];
    for (mutate, reason) in faults {
        let mut record = record(Kind::Official, RETRY_RATE);
        mutate(&mut record);
        let text = render(&[record], Sort::Rank);
        for gateway in &Path::ALL[1..] {
            assert_eq!(
                rank(&text, Mode::Buffered, *gateway),
                "unranked",
                "{reason}"
            );
            assert!(
                text.contains(&format!("- {gateway}: {reason}")),
                "{reason}: {text}"
            );
        }
    }
}

/// A pilot's tables show that it ran but none of its times.
///
/// # Panics
///
/// Panics when a pilot's time is printed.
#[test]
fn a_pilot_hides_its_times() {
    let text = render(&[record(Kind::Pilot, STARTING_RATE)], Sort::Rank);
    for mode in Mode::ALL {
        let cells = cells(&text, mode, Path::Kong);
        assert_eq!(
            cells[2..5],
            ["hidden", "hidden (hidden)", "hidden (hidden)"]
        );
    }
    assert!(!text.contains("1189") && !text.contains("209."), "{text}");
}

/// Records of another method, workload, rate, build, deployment or hardware
/// each get their own board.
///
/// # Panics
///
/// Panics when unlike records share a board or like ones do not.
#[test]
fn unlike_records_never_share_a_board() {
    let boards = |records: &[Record]| {
        render(records, Sort::Rank)
            .matches("# Gateway leaderboard")
            .count()
    };
    let base = record(Kind::Official, RETRY_RATE);
    assert_eq!(boards(&[base.clone(), base.clone()]), 1);
    let changes: [Mutation; 8] = [
        |record| record.method += 1,
        |record| record.workload.sha256 = "0".repeat(64),
        |record| record.workload.rate = 5.0,
        |record| record.workload.measured_seconds += 1,
        |record| record.source.commit = "d".repeat(40),
        |record| path(record, Path::Kong).product.version = "2.0".to_owned(),
        |record| record.machines.gateway.host.cpu_model = "another".to_owned(),
        |record| record.machines.provider.binary_sha256 = "cd".repeat(32),
    ];
    for change in changes {
        let mut other = base.clone();
        change(&mut other);
        assert_eq!(boards(&[base.clone(), other]), 2);
    }
}

/// Two gateways within noise are inconclusive until two distinct comparable
/// passes that really ran in opposite orders agree on which is faster.
///
/// # Panics
///
/// Panics when a close result ranks early or an agreed one never does.
#[test]
fn a_close_result_needs_an_agreeing_reversed_pass() {
    let close = |reversed: bool, kong_over_bifrost_us: i64| {
        let mut record = record(Kind::Official, RETRY_RATE);
        let shift = kong_over_bifrost_us * 1_000
            - i64::try_from(added(Path::Kong) - added(Path::MaximBifrost)).unwrap();
        for call in &mut path(&mut record, Path::Kong).runs[0].calls {
            call.done_ns = call.done_ns.saturating_add_signed(shift);
        }
        if reversed {
            record.paths.reverse();
        }
        record
    };
    let ranks = |records: &[Record]| {
        let text = render(records, Sort::Rank);
        [Path::Wyrd, Path::MaximBifrost, Path::Kong]
            .map(|gateway| rank(&text, Mode::Buffered, gateway))
    };
    let unsettled = ["1", "inconclusive", "inconclusive"];
    assert_eq!(ranks(&[close(false, 100)]), unsettled);
    assert_eq!(ranks(&[close(false, 100), close(false, 100)]), unsettled);
    assert_eq!(ranks(&[close(false, 100), close(true, -100)]), unsettled);
    assert_eq!(
        ranks(&[close(false, 100), close(true, 90)]),
        ["1", "2", "3"]
    );
    let forward = close(false, 100);
    let unconfirming: [fn(&mut Record, &Record); 4] = [
        |reversed, forward| reversed.id = forward.id,
        |reversed, _| reversed.paths.swap(1, 2),
        |reversed, _| {
            let services = &mut path(reversed, Path::Wyrd).product.services;
            services.insert("wyrd-server (native)".to_owned(), "0b".to_owned());
        },
        |reversed, _| reversed.machines.gateway.host.memory_bytes -= 1,
    ];
    for (index, spoil) in unconfirming.into_iter().enumerate() {
        let mut reversed = close(true, 90);
        spoil(&mut reversed, &forward);
        assert_eq!(ranks(&[forward.clone(), reversed]), unsettled, "{index}");
    }
}

/// A memory figure from a collector never proven on its host, or from an
/// incomplete window, is withheld without unranking latency.
///
/// # Panics
///
/// Panics when an unproven figure is shown or latency loses its rank.
#[test]
fn unproven_memory_is_withheld() {
    let mutations: [(Mutation, &str); 2] = [
        (
            |record| path(record, Path::Wyrd).memory_check = Err("miscounted".to_owned()),
            "the collector was not proven on this host",
        ),
        (
            |record| {
                wyrd(record).memory = Memory::Unavailable("1 of 60 samples".to_owned());
            },
            "1 of 60 samples",
        ),
    ];
    for (mutate, reason) in mutations {
        let mut record = record(Kind::Official, RETRY_RATE);
        mutate(&mut record);
        let text = render(&[record], Sort::Rank);
        let cells = cells(&text, Mode::Buffered, Path::Wyrd);
        assert_eq!((cells[0].as_str(), cells[7].as_str()), ("1", "unavailable"));
        assert!(text.contains(&format!("- Wyrd: memory unavailable: {reason}")));
    }
}

/// A clean pilot freezes its rate. Only a gateway short of capacity halves
/// it, once for every path. Anything else wrong must be repaired first, even
/// in the very run that also ran out of capacity, and a second shortfall
/// ends the attempt.
///
/// # Panics
///
/// Panics when a pilot decides otherwise.
#[test]
fn a_pilot_decides_one_common_rate() {
    let [first, second] = [STARTING_RATE, RETRY_RATE].map(|rate| record(Kind::Pilot, rate));
    let decided = |pilot: &Record, mutations: &[Mutation]| {
        let mut record = pilot.clone();
        for mutate in mutations {
            mutate(&mut record);
        }
        decide(&record)
    };
    for (pilot, rate) in [(&first, STARTING_RATE), (&second, RETRY_RATE)] {
        assert_eq!(decided(pilot, &[]), Decision::Freeze { rate });
    }
    let capacity: [Mutation; 4] = [
        |record| {
            let run = &mut path(record, Path::Kong).runs[0];
            run.calls[300].error = Some("status 503".to_owned());
            run.logs.remove(300);
        },
        |record| {
            let run = &mut path(record, Path::LiteLlm).runs[1];
            run.calls[300].error = Some("timed out".to_owned());
        },
        |record| {
            let calls = &mut path(record, Path::LiteLlm).runs[0].calls;
            let slowing = calls.len() * 3 / 4;
            for call in &mut calls[slowing..] {
                call.done_ns += 400_000_000;
            }
        },
        |record| path(record, Path::MaximBifrost).runs[1].logged_seconds = Some(75.0),
    ];
    for overload in capacity {
        let decision = decided(&first, &[overload]);
        assert!(
            matches!(&decision, Decision::Retry { rate, reasons }
                if (rate - RETRY_RATE).abs() < f64::EPSILON && reasons.len() == 1),
            "{decision:?}"
        );
        assert!(matches!(
            decided(&second, &[overload]),
            Decision::Stop { .. }
        ));
    }
    let repairs: [Mutation; 13] = [
        |record| record.kind = Kind::Smoke,
        |record| record.method += 1,
        |record| record.workload.rate = 150.0,
        |record| record.workload.measured_seconds = 3,
        |record| record.machines.gateway.host.logical_cpus = 8,
        |record| path(record, Path::Kong).runs[0].missed = 1,
        |record| {
            // Warmup too short: the window opened slow.
            for call in &mut path(record, Path::Kong).runs[0].calls[2_000..4_000] {
                call.done_ns += 40_000_000;
            }
        },
        |record| _ = path(record, Path::Kong).runs[0].logs.pop(),
        |record| path(record, Path::Kong).runs[0].logs[9].body = true,
        |record| path(record, Path::Kong).runs[0].receipts[9].caller_secret = true,
        |record| path(record, Path::Kong).runs[0].logged_seconds = None,
        |record| {
            // A plain failure proves no lack of capacity.
            let run = &mut path(record, Path::Kong).runs[0];
            run.calls[9].error = Some("status 500".to_owned());
            run.logs[9].succeeded = false;
        },
        |record| path(record, Path::Control).runs[0].calls[3].error = Some("timed out".to_owned()),
    ];
    for (index, fault) in repairs.into_iter().enumerate() {
        for mutations in [&[fault][..], &[capacity[0], fault]] {
            let decision = decided(&first, mutations);
            assert!(
                matches!(decision, Decision::Repair { .. }),
                "{index}: {decision:?}"
            );
        }
    }
}

/// A pilot whose buffered run failed to reconcile has no streaming run, and
/// is judged by why: late logs are a shortfall, lost ones a fault.
///
/// # Panics
///
/// Panics when the missing run hides or changes the reason.
#[test]
fn a_run_stopped_between_modes_is_judged_by_its_cause() {
    let stopped = |logged_seconds: Option<f64>| {
        let mut record = record(Kind::Pilot, STARTING_RATE);
        let kong = path(&mut record, Path::Kong);
        kong.runs.truncate(1);
        kong.runs[0].logged_seconds = logged_seconds;
        decide(&record)
    };
    let missing = "Kong AI Gateway, streaming: no streaming run: the buffered run before it did \
                   not reconcile";
    assert!(matches!(
        stopped(Some(75.0)),
        Decision::Retry { reasons, .. } if reasons.len() == 2 && reasons[1] == missing
    ));
    assert!(matches!(
        stopped(None),
        Decision::Repair { reasons } if reasons.len() == 2 && reasons[1] == missing
    ));
    assert!(matches!(
        stopped(Some(1.5)),
        Decision::Repair { reasons } if reasons == ["Kong AI Gateway, streaming: no streaming run"]
    ));
}

/// Logs are on time when the driver holds them exactly 60 s after the load
/// stopped, and late a nanosecond after. The time the command takes to reach
/// the agent counts, though the agent never sees it.
///
/// # Panics
///
/// Panics when either boundary moves or a delivery delay goes uncounted.
#[tokio::test(start_paused = true)]
async fn logs_are_due_on_one_clock_through_delivery() {
    let millis = Duration::from_millis;
    let on_time = [millis(59_800), millis(150), millis(50)];
    let barely_late = [
        millis(59_800),
        millis(150) + Duration::from_nanos(1),
        millis(50),
    ];
    let delivered_late = [millis(59_800), millis(300), millis(50)];
    for ([before, delivery, work], seconds, late) in [
        (on_time, 60.0, false),
        (barely_late, 60.000_000_001, true),
        (delivered_late, 60.15, true),
    ] {
        let mut record = record(Kind::Pilot, STARTING_RATE);
        let workload = record.workload.clone();
        let run = &mut path(&mut record, Path::Kong).runs[0];
        let logs = run.logs.clone();

        let stopped = tokio::time::Instant::now();
        tokio::time::advance(before).await;
        let (logged_seconds, logs) = timed_logs(stopped, async {
            tokio::time::advance(delivery).await;
            tokio::time::advance(work).await;
            Ok(Logged {
                complete: true,
                logs,
            })
        })
        .await
        .unwrap();
        run.logged_seconds = logged_seconds;
        run.logs = logs;

        assert_eq!(run.logged_seconds, Some(seconds));
        let faults: Vec<String> = run
            .faults(Path::Kong, &workload)
            .iter()
            .map(ToString::to_string)
            .collect();
        let owed = late.then(|| {
            format!("logs were not complete within 60 s of the load ending, but after {seconds} s")
        });
        assert_eq!(faults, Vec::from_iter(owed));
    }
}

/// The approved schedule holds with exactly 1% of its 6,000 measured sends,
/// or answers, over 5 ms late, and not with one more. A nanosecond past 5 ms
/// is late, and the warmup's 2,000 calls never count.
///
/// # Panics
///
/// Panics when either boundary moves.
#[test]
fn one_send_in_a_hundred_may_be_late() {
    let workload = workload(&Corpus::new(), STARTING_RATE, CLOCK);
    assert_eq!(workload.calls(), [2_000, 6_000]);
    let machines = record(Kind::Pilot, RETRY_RATE).machines;
    let on_time = run(Path::Kong, Mode::Buffered, &workload);
    let holds = |late: usize, ns: u64| {
        let [mut sends, mut releases] = [on_time.clone(), on_time.clone()];
        for call in &mut sends.calls[..2_000 + late] {
            call.late_ns = ns;
        }
        for receipt in &mut releases.receipts[..2_000 + late] {
            receipt.late_ns = ns;
        }
        [sends, releases].map(|run| run.fixture_faults(&workload, &machines).is_empty())
    };
    assert_eq!(holds(6_000, 5_000_000), [true; 2]);
    for late in [5_000_001, 5_000_999] {
        assert_eq!(holds(60, late), [true; 2], "{late}");
        assert_eq!(holds(61, late), [false; 2], "{late}");
    }
}

/// The driver and provider must leave a fifth of the cores their hosts
/// really have for them unused, up to the eight they can use.
///
/// # Panics
///
/// Panics when an exhausted or too small host passes.
#[test]
fn the_driver_and_provider_keep_cores_to_spare() {
    let Record {
        mut machines,
        workload,
        ..
    } = record(Kind::Pilot, RETRY_RATE);
    let mut busy = run(Path::Kong, Mode::Buffered, &workload);
    for (cpus, cores, held) in [
        (16, 6.4, true),
        (16, 6.5, false),
        (4, 3.2, true),
        (4, 3.3, false),
    ] {
        machines.driver.host.logical_cpus = cpus;
        machines.provider.host.logical_cpus = cpus;
        (busy.driver_cores, busy.provider_cores) = (cores, 0.5);
        assert_eq!(busy.fixture_faults(&workload, &machines).is_empty(), held);
        (busy.driver_cores, busy.provider_cores) = (0.5, cores);
        assert_eq!(busy.fixture_faults(&workload, &machines).is_empty(), held);
    }
    assert_eq!(
        machines.unfit(),
        [
            "the driver host has 4 CPUs, fewer than the 8 it needs",
            "the provider host has 4 CPUs, fewer than the 8 it needs"
        ]
    );
}

/// A run after a pilot refuses a product whose configuration changed, other
/// questions, another clock and another method; only the rate may differ. No
/// argument tunes one product or the rate.
///
/// # Panics
///
/// Panics when a retuned product or per-product argument is accepted.
#[test]
fn no_product_is_retuned_after_the_pilot() {
    let piloted = record(Kind::Pilot, STARTING_RATE);
    let ran = piloted.path(Path::Kong).unwrap();
    assert!(unchanged(&piloted, ran, &piloted.workload).is_ok());
    let mut retuned = ran.clone();
    retuned
        .product
        .configuration
        .insert("config".to_owned(), "0b".to_owned());
    assert!(unchanged(&piloted, &retuned, &piloted.workload).is_err());
    let offered = |change: fn(&mut Workload)| {
        let mut workload = piloted.workload.clone();
        change(&mut workload);
        unchanged(&piloted, ran, &workload).is_ok()
    };
    assert!(offered(|workload| workload.rate = RETRY_RATE));
    assert!(!offered(|workload| workload.sha256 = "0".repeat(64)));
    assert!(!offered(|workload| workload.warmup_seconds = 1));
    let mut outdated = piloted.clone();
    outdated.method += 1;
    assert!(unchanged(&outdated, ran, &piloted.workload).is_err());

    let accepted = |arguments: &str| {
        Arguments::try_parse_from(format!("leaderboard {arguments}").split_whitespace()).is_ok()
    };
    let hosts = "--gateway-host g --provider-host p --zone z";
    assert!(accepted("--smoke"));
    assert!(accepted(&format!("--pilot {hosts}")));
    assert!(accepted(&format!(
        "--official pilot.json {hosts} --reversed"
    )));
    assert!(accepted("--report a.json b.json --sort memory"));
    for refused in [
        "",
        "--pilot",
        "--official pilot.json",
        "--smoke --pilot",
        "--smoke --rate 200",
        "--smoke --path wyrd",
        "--smoke --after pilot.json",
        "--official pilot.json --after pilot.json --gateway-host g --provider-host p --zone z",
    ] {
        assert!(!accepted(refused), "{refused}");
    }
}

/// A leaderboard record is refused by the experiment reader behind benchmark
/// history, `capacity report` and `capacity compare`.
///
/// # Panics
///
/// Panics when it accepts one.
#[test]
fn the_experiment_reader_refuses_a_leaderboard_record() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("record.json");
    let record = record(Kind::Official, RETRY_RATE);
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(experiment::Record::read_with_timings(&path).is_err());
    assert!(experiment::Record::read(&path).is_err());
}

/// A log belongs to the mode that sent its call, and one nobody sent is
/// kept in both.
///
/// # Panics
///
/// Panics when a log is lost or filed under the wrong mode.
#[test]
fn logs_are_filed_under_their_own_mode() {
    let workload = workload(&Corpus::new(), 2.0, [1, 1]);
    let mut runs = Mode::ALL.map(|mode| run(Path::Wyrd, mode, &workload));
    let mut logs: Vec<Log> = runs
        .iter_mut()
        .flat_map(|run| std::mem::take(&mut run.logs))
        .collect();
    let mut stray = logs[0].clone();
    stray.id = Some(Uuid::new_v4());
    logs.push(stray);
    file(logs, &mut runs);
    for run in &runs {
        assert_eq!(run.logs.len(), 5);
        assert!((run.logged() - 1.0).abs() < f64::EPSILON);
    }
}

/// A gateway's buffered run reconciles only once its records account for
/// every call; until then streaming is never started. Records are judged
/// again after streaming, so a late duplicate is still seen.
///
/// # Panics
///
/// Panics when an unaccounted run passes or a duplicate is lost.
#[test]
fn a_mode_must_reconcile_before_the_next() {
    let whole = record(Kind::Smoke, 2.0);
    let ran = whole.path(Path::Kong).unwrap();
    let mut buffered = ran.clone();
    buffered.runs.truncate(1);
    let logs = std::mem::take(&mut buffered.runs[0].logs);
    assert!(!reconciled(
        &mut buffered.clone(),
        logs[1..].to_vec(),
        &whole.workload
    ));
    assert!(reconciled(&mut buffered, logs.clone(), &whole.workload));

    let mut both = ran.clone();
    let mut all = [logs, both.runs[1].logs.clone()].concat();
    all.push(all[0].clone());
    assert!(reconciled(&mut both, all, &whole.workload));
    let faults = both.faults(Mode::Buffered, &whole.workload);
    assert!(
        faults
            .iter()
            .any(|fault| fault.to_string() == "a call is logged more than once")
    );
}

/// A key nobody issued keeps the form of the one it imitates, whatever its
/// characters or length.
///
/// # Panics
///
/// Panics when the key keeps its ending or changes its form.
#[test]
fn an_unissued_key_keeps_its_form() {
    let key = format!("sk-bf-é{}", "a".repeat(32));
    let invalid = unissued(&key);
    assert_ne!(invalid, key);
    assert_eq!(invalid.chars().count(), key.chars().count());
    assert!(invalid.starts_with("sk-bf-éaaaa"));
    assert_eq!(unissued("é").chars().count(), 16);
}

/// An endpoint straight to a provider on `port`.
fn endpoint(port: u16, key: &str) -> Endpoint {
    Endpoint {
        port,
        key_header: "authorization".to_owned(),
        key_prefix: "Bearer ".to_owned(),
        id_header: "x-request-id".to_owned(),
        model: MODEL.to_owned(),
        callers: vec![key.to_owned(); CALLERS],
        outsider: String::new(),
    }
}

/// Both modes' answers arrive on the provider's clock and validate, every
/// call leaves one exact receipt, and a send the driver delayed is timed
/// from its schedule.
///
/// # Panics
///
/// Panics when an answer, receipt or time is wrong.
#[tokio::test]
async fn a_load_is_timed_from_its_schedule() {
    /// How long the driver is stalled as the measured window opens.
    const STALL: Duration = Duration::from_millis(50);
    let corpus = Arc::new(Corpus::new());
    let provider = Provider::serve(Arc::clone(&corpus), "127.0.0.1:0", "sk-provider")
        .await
        .unwrap();
    let client = Client::new(
        "127.0.0.1",
        endpoint(provider.address().port(), "sk-provider"),
        Arc::clone(&corpus),
    )
    .unwrap();
    let workload = workload(&corpus, 4.0, [1, 1]);
    for mode in Mode::ALL {
        let stall = async { std::thread::sleep(STALL) };
        let Loaded {
            driven,
            calls,
            stopped,
        } = client.load(mode, &workload, stall).await;
        // Sending ended on schedule, long before the last answer.
        assert!(stopped.elapsed() > Duration::from_millis(900));
        assert_eq!((driven.scheduled, driven.sent), (8, 8));
        assert!(
            calls.iter().all(|call| call.error.is_none()),
            "{mode}: {calls:?}"
        );
        assert_eq!(calls.iter().filter(|call| call.warmup).count(), 4);
        let delayed = calls.iter().max_by_key(|call| call.late_ns).unwrap();
        let stalled = u64::try_from(STALL.as_nanos()).unwrap();
        assert!(delayed.late_ns >= stalled, "{delayed:?}");
        assert!(delayed.done_ns >= 1_180_000_000 + stalled, "{delayed:?}");
        for call in &calls {
            let first = if mode == Mode::Streaming {
                200_000_000
            } else {
                1_180_000_000
            };
            assert!(call.first_ns >= first && call.done_ns >= 1_180_000_000);
            assert!(mode == Mode::Buffered || call.done_ns - call.first_ns > 900_000_000);
        }
        let receipts = provider.receipts();
        assert_eq!(receipts.len(), calls.len());
        for (index, call) in (0..).zip(&calls) {
            assert_eq!(call.scheduled_index, index);
            let receipt = receipts
                .iter()
                .find(|receipt| receipt.id == Some(call.id))
                .unwrap();
            assert!(receipt.credential && !receipt.caller_secret);
            assert_eq!(receipt.question_index, Some(call.question_index));
            assert_eq!(receipt.mode, mode);
        }
    }
}

/// A call without the provider credential is refused yet receipted, and a
/// caller's key that reaches the provider is seen.
///
/// # Panics
///
/// Panics when the call is answered or the leak goes unseen.
#[tokio::test]
async fn the_provider_sees_a_leaked_caller_key() {
    let corpus = Arc::new(Corpus::new());
    let provider = Provider::serve(Arc::clone(&corpus), "127.0.0.1:0", "sk-provider")
        .await
        .unwrap();
    provider.watch(vec!["sk-caller".to_owned()]);
    let client = Client::new(
        "127.0.0.1",
        endpoint(provider.address().port(), "sk-caller"),
        corpus,
    )
    .unwrap();
    assert_eq!(client.status("sk-caller").await.unwrap(), 401);
    let receipts = provider.receipts();
    assert!(receipts.len() == 1 && receipts[0].caller_secret && !receipts[0].credential);
    assert!(provider.receipts().is_empty(), "a take empties the ledger");
}
