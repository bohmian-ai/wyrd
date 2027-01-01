//! What a leaderboard run saves, and what its raw observations prove.
//!
//! A [`Record`] keeps each side's own account of every call: the client's
//! timings, the provider's receipts and the gateway's persisted logs. No
//! conclusion is stored. [`PathRecord::faults`] joins the three accounts by
//! request id whenever a record is read, so a table can only ever show what
//! the saved observations support.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wyrd_capacity::experiment::{DRIVER_CORES, HostRecord, Source};

use crate::corpus::{ANSWER_TOKENS, Corpus, INPUT_TOKENS};
use crate::memory::Memory;
use crate::{Mode, Path, client, provider};

/// Version of the measuring method. Records of different versions never
/// share a table.
pub const METHOD: u32 = 1;

/// Longest a gateway may take after load stops to persist every call.
pub const LOGGED_WITHIN_SECONDS: f64 = 60.0;

/// The warmup and measured seconds of every pilot and official run.
pub const CLOCK: [u64; 2] = [10, 30];

/// Requests per second the first pilot offers every path.
pub const STARTING_RATE: f64 = 200.0;

/// Requests per second of the one pilot allowed after capacity fell short.
pub const RETRY_RATE: f64 = STARTING_RATE / 2.0;

/// Lateness past which a send or release is off schedule, nanoseconds.
pub const ON_TIME_NS: u64 = 5_000_000;

/// Most sends, or releases, in a hundred that may be off schedule.
const LATE_IN_A_HUNDRED: u64 = 1;

/// Largest fraction of its CPUs the driver or provider may use.
pub const HEADROOM: f64 = 0.8;

/// Largest difference between the first and last third of a measured
/// window's mean for its warmup to count as stable, milliseconds.
pub const STABLE_MS: f64 = 5.0;

/// How far a gateway's own duration may fall outside the provider's and
/// client's, milliseconds: each rounds and starts its clock separately.
const CLOCK_SLACK_MS: f64 = 20.0;

/// Why a run was made, which decides whether it may ever rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The local proof that the workflow works.
    Smoke,
    /// The Linux run that validates one common rate.
    Pilot,
    /// A Linux run at a validated rate.
    Official,
}

/// One machine of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    /// Its network name.
    pub name: String,
    /// Its hardware and operating system.
    pub host: HostRecord,
    /// SHA-256 of the `leaderboard` binary it ran.
    pub binary_sha256: String,
}

/// The three roles of a run; a smoke plays all three on one machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Machines {
    /// Sends the calls.
    pub driver: Machine,
    /// Runs the gateway and its services.
    pub gateway: Machine,
    /// Runs the simulated provider.
    pub provider: Machine,
    /// The zone the operator says all three share.
    pub zone: Option<String>,
}

/// The requests every path is given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workload {
    /// SHA-256 of the messages and answers saved beside the record.
    pub sha256: String,
    /// Tokenizer the counts are stated in.
    pub tokenizer: String,
    /// Input tokens per call.
    pub input_tokens: u64,
    /// Answer tokens per call.
    pub answer_tokens: u64,
    /// Distinct questions replayed.
    pub questions: usize,
    /// Callers rotated through.
    pub callers: usize,
    /// Smallest and largest message content of a request, bytes.
    pub content_bytes: [usize; 2],
    /// Requests offered per second to every path.
    pub rate: f64,
    /// Discarded warmup, seconds.
    pub warmup_seconds: u64,
    /// Measured window, seconds.
    pub measured_seconds: u64,
}

impl Workload {
    /// Calls scheduled in the warmup and in the measured window.
    #[must_use]
    pub fn calls(&self) -> [u64; 2] {
        [self.warmup_seconds, self.measured_seconds].map(|seconds| {
            num_traits::ToPrimitive::to_u64(&(self.rate * seconds as f64).round()).unwrap_or(0)
        })
    }
}

/// One whole run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// This pass's own id, which no other pass shares.
    pub id: Uuid,
    /// Version of the method that measured it.
    pub method: u32,
    /// Why it was made.
    pub kind: Kind,
    /// The command that reproduces it.
    pub command: String,
    /// When it started.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Seconds from start until the record and both tables were written.
    pub elapsed_seconds: f64,
    /// Seconds of scheduled traffic within that.
    pub traffic_seconds: u64,
    /// The source that built the driver and Wyrd.
    pub source: Source,
    /// The Cargo profile that built both.
    pub profile: String,
    /// The Cargo features that built Wyrd.
    pub features: String,
    /// The machines.
    pub machines: Machines,
    /// The requests.
    pub workload: Workload,
    /// The earlier pilot this run follows.
    pub pilot: Option<Followed>,
    /// Every path, in the order it ran.
    pub paths: Vec<PathRecord>,
}

/// The order a run visited its paths in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Every path, in the order of [`Path::ALL`].
    Forward,
    /// Every path, in the opposite order.
    Reversed,
    /// Anything else, such as a run that stopped early.
    Irregular,
}

impl std::fmt::Display for Order {
    /// Writes the order's lowercase name.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Forward => "forward",
            Self::Reversed => "reversed",
            Self::Irregular => "irregular",
        })
    }
}

/// The pilot a run follows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Followed {
    /// SHA-256 of its saved record.
    pub sha256: String,
    /// The requests per second it allowed next.
    pub rate: f64,
}

/// One path's whole stay: started once, denied twice, loaded in both modes
/// and removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathRecord {
    /// The path.
    pub path: Path,
    /// What was deployed.
    pub product: Product,
    /// The rejected calls made before any allowed one.
    pub denials: Vec<Denial>,
    /// Each mode, in the order it ran.
    pub runs: Vec<Run>,
    /// The increases the memory collector measured in its own proof on the
    /// gateway host before this run, MiB, or why it had none.
    pub memory_check: std::result::Result<[f64; 2], String>,
    /// What teardown left behind; empty once everything is confirmed gone,
    /// `None` when nobody looked.
    pub left_behind: Option<Vec<String>>,
    /// Why the path could not be run to its end.
    pub failure: Option<String>,
}

/// A deployed product.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Product {
    /// The exact build or release.
    pub version: String,
    /// Each service and its pinned image, or the native binary's SHA-256.
    pub services: BTreeMap<String, String>,
    /// Each configuration file and its SHA-256, before secrets were filled
    /// in.
    pub configuration: BTreeMap<String, String>,
    /// Parts of the workload the product cannot do.
    pub unsupported: Vec<String>,
    /// How its records are written, what a crash can lose, and other work
    /// it must do.
    pub disclosures: Vec<String>,
}

/// Which key a denied call presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refused {
    /// A key the gateway never issued.
    InvalidKey,
    /// A working key with no access to the model.
    NoModelAccess,
}

/// One call that must stop at the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Denial {
    /// What was wrong with its key.
    pub refused: Refused,
    /// The status it was answered with.
    pub status: u16,
    /// Calls the provider had received by then.
    pub receipts: usize,
}

/// One mode's load on one path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    /// The mode.
    pub mode: Mode,
    /// Calls the schedule placed, warmup included.
    pub scheduled: u64,
    /// Arrivals the driver woke too late to send.
    pub missed: u64,
    /// Arrivals dropped because every slot was in use.
    pub capped: u64,
    /// Most calls in flight at once.
    pub peak_in_flight: usize,
    /// The client's account of every sent call.
    pub calls: Vec<Call>,
    /// The provider's account of every received call.
    pub receipts: Vec<Receipt>,
    /// The gateway's persisted account of every call.
    pub logs: Vec<Log>,
    /// Seconds on the driver's clock from the scheduled end of sending until
    /// it held the log of every answered call, however late; `None` when
    /// some were never logged.
    pub logged_seconds: Option<f64>,
    /// Mean cores the driver used while measuring.
    pub driver_cores: f64,
    /// Mean cores the provider used while measuring.
    pub provider_cores: f64,
    /// Mean cores the gateway and its services used while measuring.
    pub stack_cores: Option<f64>,
    /// The stack's memory while measuring.
    pub memory: Memory,
}

/// The client's account of one call. Times run from its scheduled send, in
/// nanoseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    /// Its request id.
    pub id: Uuid,
    /// Its place in the schedule, warmup included.
    pub scheduled_index: u64,
    /// The question it asked.
    pub question_index: usize,
    /// The caller that made it.
    pub caller: usize,
    /// Whether the discarded warmup sent it.
    pub warmup: bool,
    /// How late it was sent.
    pub late_ns: u64,
    /// When its first content arrived.
    pub first_ns: u64,
    /// When its answer was complete.
    pub done_ns: u64,
    /// Why its answer was not usable.
    pub error: Option<String>,
}

/// The provider's account of one received call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// The request id its messages spell.
    pub id: Option<Uuid>,
    /// The mode it asked for.
    pub mode: Mode,
    /// Whether it carried the provider credential.
    pub credential: bool,
    /// Whether any header or the body held a caller's key.
    pub caller_secret: bool,
    /// The question its model and messages were exactly, when they were any.
    pub question_index: Option<usize>,
    /// The most any part of its answer was released late, nanoseconds.
    pub late_ns: u64,
}

/// The gateway's persisted account of one call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Log {
    /// Its request id, when the record holds one.
    pub id: Option<Uuid>,
    /// The caller it is attributed to.
    pub caller: String,
    /// The model it names.
    pub model: String,
    /// Whether it records a success.
    pub succeeded: bool,
    /// Input tokens it accounts.
    pub input_tokens: u64,
    /// Output tokens it accounts.
    pub output_tokens: u64,
    /// How long it says the call took, milliseconds.
    pub duration_ms: f64,
    /// Whether any field quotes a message or an answer.
    pub body: bool,
    /// Whether any field holds a caller's or the provider's key.
    pub secret: bool,
}

impl Run {
    /// The measured calls.
    pub fn measured(&self) -> impl Iterator<Item = &Call> {
        self.calls.iter().filter(|call| !call.warmup)
    }

    /// The measured calls' headline time in milliseconds: the whole answer
    /// when buffered, first content when streaming.
    #[must_use]
    pub fn headline_ms(&self) -> Vec<f64> {
        self.measured()
            .filter(|call| call.error.is_none())
            .map(|call| {
                let ns = match self.mode {
                    Mode::Buffered => call.done_ns,
                    Mode::Streaming => call.first_ns,
                };
                ns as f64 / 1e6
            })
            .collect()
    }

    /// The measured calls' time to a complete answer, milliseconds.
    #[must_use]
    pub fn completion_ms(&self) -> Vec<f64> {
        self.measured()
            .filter(|call| call.error.is_none())
            .map(|call| call.done_ns as f64 / 1e6)
            .collect()
    }

    /// The fraction of answered calls logged exactly once.
    #[must_use]
    pub fn logged(&self) -> f64 {
        let mut logged: BTreeMap<Uuid, u64> = BTreeMap::new();
        for id in self.logs.iter().filter_map(|log| log.id) {
            *logged.entry(id).or_default() += 1;
        }
        let answered: Vec<&Call> = self
            .calls
            .iter()
            .filter(|call| call.error.is_none())
            .collect();
        let once = answered
            .iter()
            .filter(|call| logged.get(&call.id) == Some(&1))
            .count();
        once as f64 / answered.len().max(1) as f64
    }

    /// What kept the driver or provider from offering the measured window of
    /// `workload` on `machines` with room to spare. These are the fixture's
    /// faults, never the product's. A measured call that was never sent
    /// counts as late.
    #[must_use]
    pub fn fixture_faults(&self, workload: &Workload, machines: &Machines) -> Vec<String> {
        let mut faults = Vec::new();
        let owed = workload.calls()[1];
        let measured: BTreeSet<Uuid> = self.measured().map(|call| call.id).collect();
        let too_many = |late: u64| late * 100 > owed * LATE_IN_A_HUNDRED;
        let on_time = self
            .measured()
            .filter(|call| call.late_ns <= ON_TIME_NS)
            .count() as u64;
        let late = owed.saturating_sub(on_time);
        if too_many(late) {
            faults.push(format!(
                "{late} of {owed} sends were not within 5 ms of schedule"
            ));
        }
        let late = self
            .receipts
            .iter()
            .filter(|receipt| receipt.id.is_some_and(|id| measured.contains(&id)))
            .filter(|receipt| receipt.late_ns > ON_TIME_NS)
            .count() as u64;
        if too_many(late) {
            faults.push(format!(
                "the provider released {late} of {owed} answers over 5 ms late"
            ));
        }
        for (role, cores, machine) in [
            ("driver", self.driver_cores, &machines.driver),
            ("provider", self.provider_cores, &machines.provider),
        ] {
            let usable = machine.usable_cores();
            if cores > HEADROOM * usable as f64 {
                faults.push(format!(
                    "the {role} used {cores:.1} of the {usable} cores it can"
                ));
            }
        }
        faults
    }

    /// How much the headline mean moved between the first and last third of
    /// the measured window, milliseconds.
    #[must_use]
    pub fn drift_ms(&self) -> f64 {
        let times = self.headline_ms();
        let third = times.len() / 3;
        if third == 0 {
            return 0.0;
        }
        mean(&times[times.len() - third..]) - mean(&times[..third])
    }

    /// What is wrong with this load's calls and receipts, and with its logs
    /// when it went through a gateway.
    #[must_use]
    pub fn faults(&self, path: Path, workload: &Workload) -> Vec<Fault> {
        let mut faults = Faults::default();
        let calls = self.judge_calls(workload, &mut faults);
        self.judge_receipts(&calls, &mut faults);
        if path != Path::Control {
            self.judge_logs(&calls, workload, &mut faults);
        }
        faults.named()
    }

    /// Holds the sent calls to the schedule of `workload` and returns them by
    /// request id. Every path, the control included, is held to the one
    /// sequence [`Corpus::sequence`] fixes, so a gateway and a control that
    /// both hold asked the same questions as the same callers in the same
    /// order.
    fn judge_calls(&self, workload: &Workload, faults: &mut Faults) -> BTreeMap<Uuid, &Call> {
        let [warmup, measured] = workload.calls();
        let owed = warmup + measured;
        if self.scheduled != owed || self.calls.len() as u64 != owed {
            faults.add(format!(
                "{} of {owed} scheduled calls were sent ({} missed, {} over the in-flight limit)",
                self.calls.len(),
                self.missed,
                self.capped
            ));
        }
        let mut calls: BTreeMap<Uuid, &Call> = BTreeMap::new();
        let mut places = BTreeSet::new();
        for call in &self.calls {
            if calls.insert(call.id, call).is_some() {
                faults.add("a request id was sent twice");
            }
            let index = call.scheduled_index;
            if index >= owed || !places.insert(index) || call.warmup != (index < warmup) {
                faults.add("a call has no place of its own in the schedule");
            }
            if (call.question_index, call.caller) != Corpus::sequence(index) {
                faults.add("a call left the scheduled sequence of questions and callers");
            }
            if let Some(error) = &call.error {
                let fault = format!("a call failed: {error}");
                if call.turned_away() {
                    faults.strained(fault);
                } else {
                    faults.add(fault);
                }
            }
        }
        calls
    }

    /// Joins the provider's receipts to `calls`.
    fn judge_receipts(&self, calls: &BTreeMap<Uuid, &Call>, faults: &mut Faults) {
        let mut received: BTreeMap<Uuid, u64> = BTreeMap::new();
        for receipt in &self.receipts {
            if !receipt.credential {
                faults.add("the provider received a call without its credential");
            }
            if receipt.caller_secret {
                faults.add("a caller's key reached the provider");
            }
            if receipt.question_index.is_none() || receipt.mode != self.mode {
                faults.add("the provider received a changed request");
            }
            let Some(call) = receipt.id.and_then(|id| calls.get(&id)) else {
                faults.add("the provider received a call nobody scheduled");
                continue;
            };
            *received.entry(call.id).or_default() += 1;
            if receipt
                .question_index
                .is_some_and(|question| question != call.question_index)
            {
                faults.add("the provider received another question than the call asked");
            }
        }
        for (id, call) in calls {
            match received.get(id) {
                Some(1) => {}
                None if call.turned_away() => {
                    faults.strained("the provider never received a call");
                }
                None => faults.add("the provider never received a call"),
                Some(_) => faults.add("the provider received a call more than once"),
            }
        }
    }

    /// Joins the gateway's logs to `calls`, and compares each caller's
    /// token totals with what it was answered. A gateway may have answered
    /// and accounted a call whose client had already given up on it.
    fn judge_logs(&self, calls: &BTreeMap<Uuid, &Call>, workload: &Workload, faults: &mut Faults) {
        let mut logged: BTreeMap<Uuid, u64> = BTreeMap::new();
        let mut accounted: BTreeMap<&str, [u64; 2]> = BTreeMap::new();
        for log in &self.logs {
            if log.body {
                faults.add("a log holds a message body");
            }
            if log.secret {
                faults.add("a log holds a key");
            }
            let Some(call) = log.id.and_then(|id| calls.get(&id)) else {
                if log.succeeded {
                    faults.add("a log records a call nobody made");
                }
                continue;
            };
            *logged.entry(call.id).or_default() += 1;
            log.judge(call, faults);
            if !call.timed_out() {
                let totals = accounted.entry(&log.caller).or_default();
                totals[0] += log.input_tokens;
                totals[1] += log.output_tokens;
            }
        }
        let mut answered: BTreeMap<String, u64> = BTreeMap::new();
        for call in calls.values() {
            let times = logged.get(&call.id).copied().unwrap_or_default();
            if times > 1 {
                faults.add("a call is logged more than once");
            }
            if call.error.is_none() {
                *answered.entry(caller(call.caller)).or_default() += 1;
                if times == 0 {
                    faults.add("an answered call has no log");
                }
            }
        }
        for (caller, calls) in &answered {
            let owed = [
                calls * workload.input_tokens,
                calls * workload.answer_tokens,
            ];
            if accounted.get(caller.as_str()) != Some(&owed) {
                faults.add("a caller's token totals are wrong");
            }
        }
        match self.logged_seconds {
            Some(seconds) if seconds <= LOGGED_WITHIN_SECONDS => {}
            Some(seconds) => faults.strained(format!(
                "logs were not complete within 60 s of the load ending, but after {seconds} s"
            )),
            None => faults.add("logs were never complete after the load ended"),
        }
    }
}

impl Call {
    /// Whether the client gave up waiting for its answer.
    fn timed_out(&self) -> bool {
        self.error.as_deref() == Some(client::TIMED_OUT)
    }

    /// Whether it failed the way a path out of capacity fails a call: too
    /// slow to answer, or refused as too much or as unavailable. Any other
    /// failure, a plain 500 included, proves no such thing.
    fn turned_away(&self) -> bool {
        self.timed_out() || matches!(self.error.as_deref(), Some("status 429" | "status 503"))
    }
}

impl Log {
    /// Holds this record to `call`, which it accounts for.
    fn judge(&self, call: &Call, faults: &mut Faults) {
        if self.caller != caller(call.caller) {
            faults.add("a log names the wrong caller");
        }
        if self.model != provider::MODEL {
            faults.add("a log names the wrong model");
        }
        if self.succeeded != call.error.is_none() && !call.timed_out() {
            faults.add("a log records the wrong outcome");
        }
        let taken = call.done_ns.saturating_sub(call.late_ns) as f64 / 1e6;
        let floor = provider::COMPLETE.as_secs_f64() * 1e3;
        if call.error.is_none()
            && !(floor - CLOCK_SLACK_MS..=taken + CLOCK_SLACK_MS).contains(&self.duration_ms)
        {
            faults.add(format!(
                "a log's duration is wrong ({:.0} ms for a {taken:.0} ms call)",
                self.duration_ms
            ));
        }
    }
}

/// The name caller `index` is configured under on every gateway.
#[must_use]
pub fn caller(index: usize) -> String {
    format!("caller-{index}")
}

/// One thing wrong with a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// What it is, with how often when more than once.
    what: String,
    /// Whether running out of capacity fully explains it. Every other fault
    /// is one of parity, logging, configuration or implementation.
    pub capacity: bool,
}

impl std::fmt::Display for Fault {
    /// Writes what is wrong.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.what)
    }
}

/// Distinct faults, each with whether capacity explains it, and how often
/// each occurred.
#[derive(Default)]
struct Faults(BTreeMap<(String, bool), u64>);

impl Faults {
    /// Counts one occurrence of `fault`, which capacity does not explain.
    fn add(&mut self, fault: impl Into<String>) {
        *self.0.entry((fault.into(), false)).or_default() += 1;
    }

    /// Counts one occurrence of `fault`, which a path out of capacity
    /// causes.
    fn strained(&mut self, fault: impl Into<String>) {
        *self.0.entry((fault.into(), true)).or_default() += 1;
    }

    /// Every fault, with its count when it occurred more than once.
    fn named(self) -> Vec<Fault> {
        self.0
            .into_iter()
            .map(|((what, capacity), count)| Fault {
                what: match count {
                    1 => what,
                    _ => format!("{what} (×{count})"),
                },
                capacity,
            })
            .collect()
    }
}

impl PathRecord {
    /// The load in `mode`.
    #[must_use]
    pub fn run(&self, mode: Mode) -> Option<&Run> {
        self.runs.iter().find(|run| run.mode == mode)
    }

    /// Everything the saved observations show went wrong on this path in
    /// `mode`: an incomplete run, a denied call that got through, a call,
    /// receipt or log out of place, or cleanup nobody confirmed. Empty only
    /// when the path did all the work the comparison requires.
    #[must_use]
    pub fn faults(&self, mode: Mode, workload: &Workload) -> Vec<Fault> {
        let mut faults = Faults::default();
        if let Some(failure) = &self.failure {
            faults.add(format!("the path stopped early: {failure}"));
        }
        for feature in &self.product.unsupported {
            faults.add(format!("unsupported: {feature}"));
        }
        if self.path != Path::Control {
            for (refused, status, fault) in [
                (Refused::InvalidKey, 401, "an invalid key was not refused"),
                (
                    Refused::NoModelAccess,
                    403,
                    "a key without model access was not refused",
                ),
            ] {
                let held = self.denials.iter().any(|denial| {
                    denial.refused == refused && denial.status == status && denial.receipts == 0
                });
                if !held {
                    faults.add(fault);
                }
            }
        }
        match self.left_behind.as_deref() {
            Some([]) => {}
            Some(left) => faults.add(format!("teardown left {}", left.join(", "))),
            None => faults.add("teardown was not confirmed"),
        }
        let ran = self.run(mode);
        if ran.is_none() {
            self.never_ran(mode, workload, &mut faults);
        }
        let mut faults = faults.named();
        faults.extend(
            ran.into_iter()
                .flat_map(|run| run.faults(self.path, workload)),
        );
        faults
    }

    /// Adds why there is no run in `mode`. Streaming never starts on a
    /// gateway whose buffered run does not reconcile, so then it is missing
    /// for capacity alone exactly when that run failed for capacity alone.
    fn never_ran(&self, mode: Mode, workload: &Workload, faults: &mut Faults) {
        let unreconciled = self
            .run(Mode::Buffered)
            .filter(|_| mode == Mode::Streaming && self.failure.is_none())
            .map(|run| run.faults(self.path, workload))
            .filter(|held| !held.is_empty());
        match unreconciled {
            Some(held) => {
                let fault = "no streaming run: the buffered run before it did not reconcile";
                if held.iter().all(|fault| fault.capacity) {
                    faults.strained(fault);
                } else {
                    faults.add(fault);
                }
            }
            None => faults.add(format!("no {mode} run")),
        }
    }
}

impl Record {
    /// The path's record, when it ran.
    #[must_use]
    pub fn path(&self, path: Path) -> Option<&PathRecord> {
        self.paths.iter().find(|record| record.path == path)
    }

    /// Every fault of the run, each naming its path and mode, with a path
    /// that never ran among them; empty when the whole comparison held.
    #[must_use]
    pub fn faults(&self) -> Vec<String> {
        let mut faults = BTreeSet::new();
        for path in Path::ALL {
            for mode in Mode::ALL {
                let found = self.path(path).map_or_else(
                    || vec!["was skipped".to_owned()],
                    |record| {
                        let faults = record.faults(mode, &self.workload);
                        faults.iter().map(ToString::to_string).collect()
                    },
                );
                faults.extend(
                    found
                        .into_iter()
                        .map(|fault| format!("{path}, {mode}: {fault}")),
                );
            }
        }
        faults.into_iter().collect()
    }

    /// The order its recorded paths actually ran in.
    #[must_use]
    pub fn order(&self) -> Order {
        let ran: Vec<Path> = self.paths.iter().map(|path| path.path).collect();
        if ran == Path::ALL {
            Order::Forward
        } else if ran.iter().rev().eq(&Path::ALL) {
            Order::Reversed
        } else {
            Order::Irregular
        }
    }

    /// Whether `other` measured the same thing: the same method, workload,
    /// rate and clock, on the same builds, deployments and hardware. Only
    /// then may their times stand on one board or confirm each other.
    #[must_use]
    pub fn comparable(&self, other: &Self) -> bool {
        /// What one machine contributes: its hardware and driver build.
        fn hosts(machines: &Machines) -> [(&HostRecord, &str); 3] {
            [&machines.driver, &machines.gateway, &machines.provider]
                .map(|machine| (&machine.host, machine.binary_sha256.as_str()))
        }
        let product = |record: &Self, path| record.path(path).map(|ran| ran.product.clone());
        self.method == other.method
            && self.kind == other.kind
            && self.workload == other.workload
            && self.source == other.source
            && self.profile == other.profile
            && self.features == other.features
            && hosts(&self.machines) == hosts(&other.machines)
            && Path::ALL
                .into_iter()
                .all(|path| product(self, path) == product(other, path))
    }

    /// What about its method, clock or rate was never approved. The first
    /// pilot runs at [`STARTING_RATE`] and only a retry at [`RETRY_RATE`];
    /// an official run takes the rate its pilot froze.
    fn unapproved(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.method != METHOD {
            reasons.push(format!("measured by method {}, not {METHOD}", self.method));
        }
        let workload = &self.workload;
        if [workload.warmup_seconds, workload.measured_seconds] != CLOCK {
            reasons.push("its clock is not 10 s of warmup and 30 s measured".to_owned());
        }
        let followed = self.pilot.as_ref().map(|pilot| pilot.rate);
        let retried = followed == Some(RETRY_RATE) && workload.rate == RETRY_RATE;
        let approved = match self.kind {
            // Never held to a rate: it never ranks.
            Kind::Smoke => true,
            Kind::Pilot => retried || (followed.is_none() && workload.rate == STARTING_RATE),
            Kind::Official => {
                retried || (followed == Some(STARTING_RATE) && workload.rate == STARTING_RATE)
            }
        };
        if !approved {
            reasons.push("no pilot validated this rate".to_owned());
        }
        reasons
    }

    /// Why this run's setup may never rank, whatever it measured.
    #[must_use]
    pub fn ineligible(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        match self.kind {
            Kind::Smoke => reasons.push("smoke: local proof of the workflow".to_owned()),
            Kind::Pilot => reasons.push("pilot: rankings are hidden".to_owned()),
            Kind::Official => {}
        }
        if self.kind != Kind::Smoke {
            reasons.extend(self.unapproved());
            reasons.extend(self.machines.unfit());
            if self.source.commit.is_empty() || self.source.dirty {
                reasons.push("the source is not one clean commit".to_owned());
            }
            if self.profile != "dist" {
                reasons.push(format!("Wyrd was built with the {} profile", self.profile));
            }
        }
        reasons
    }
}

impl Machine {
    /// Cores the `leaderboard` process can use here: its worker threads, or
    /// the host's CPUs when there are fewer.
    fn usable_cores(&self) -> usize {
        usize::from(DRIVER_CORES).min(self.host.logical_cpus)
    }
}

impl Machines {
    /// What keeps these machines from hosting a pilot or official run.
    #[must_use]
    pub fn unfit(&self) -> Vec<String> {
        /// The gateway host's CPUs.
        const CPUS: usize = 16;
        /// The least memory a 32 GiB machine reports once its firmware and
        /// kernel took their share.
        const MEMORY_BYTES: std::ops::RangeInclusive<u64> = (30 << 30)..=(32 << 30);
        let all = [&self.driver, &self.gateway, &self.provider];
        let mut unfit = Vec::new();
        if all.iter().any(|machine| machine.host.os != "linux") {
            unfit.push("every host must run Linux".to_owned());
        }
        if all
            .iter()
            .map(|machine| &machine.name)
            .collect::<BTreeSet<_>>()
            .len()
            != all.len()
        {
            unfit.push("driver, gateway and provider must be separate hosts".to_owned());
        }
        if self.zone.is_none() {
            unfit.push("the hosts' common zone is not recorded".to_owned());
        }
        let gateway = &self.gateway.host;
        if gateway.logical_cpus != CPUS || !MEMORY_BYTES.contains(&gateway.memory_bytes) {
            unfit.push(format!(
                "the gateway host has {} CPUs and {} GiB, not 16 and 32",
                gateway.logical_cpus,
                gateway.memory_bytes >> 30
            ));
        }
        for (role, machine) in [("driver", &self.driver), ("provider", &self.provider)] {
            if machine.host.logical_cpus < usize::from(DRIVER_CORES) {
                unfit.push(format!(
                    "the {role} host has {} CPUs, fewer than the {DRIVER_CORES} it needs",
                    machine.host.logical_cpus
                ));
            }
        }
        if all
            .iter()
            .any(|machine| machine.binary_sha256 != self.driver.binary_sha256)
        {
            unfit.push("the hosts ran different leaderboard binaries".to_owned());
        }
        unfit
    }
}

/// The mean of `values`, zero when there are none.
#[must_use]
pub fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

/// The value at `quantile` of `values` by nearest rank, zero when there are
/// none.
#[must_use]
pub fn percentile(values: &[f64], quantile: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (quantile * sorted.len() as f64).ceil();
    let index = num_traits::ToPrimitive::to_usize(&rank).unwrap_or(1).max(1) - 1;
    sorted.get(index).copied().unwrap_or_default()
}

/// The workload `corpus` offers at `rate`.
pub fn workload(
    corpus: &Corpus,
    rate: f64,
    [warmup_seconds, measured_seconds]: [u64; 2],
) -> Workload {
    use crate::corpus::{CALLERS, QUESTIONS, TOKENIZER};
    let sizes: Vec<usize> = (0..QUESTIONS)
        .flat_map(|question| [Uuid::nil(), Uuid::max()].map(|id| corpus.messages(question, id)))
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| message["content"].as_str())
                .map(str::len)
                .sum()
        })
        .collect();
    Workload {
        sha256: corpus.hash(),
        tokenizer: TOKENIZER.to_owned(),
        input_tokens: INPUT_TOKENS,
        answer_tokens: ANSWER_TOKENS,
        questions: QUESTIONS,
        callers: CALLERS,
        content_bytes: [
            sizes.iter().copied().min().unwrap_or_default(),
            sizes.iter().copied().max().unwrap_or_default(),
        ],
        rate,
        warmup_seconds,
        measured_seconds,
    }
}
