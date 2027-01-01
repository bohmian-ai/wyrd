//! The L1 sweep supervisor and the case process it starts.
//!
//! A sweep runs its resolved cases one at a time. Each case is a fresh
//! process of this binary (`capacity case ...`) under the repository
//! PostgreSQL wrapper (an engine case, which runs no server, without one),
//! with its own named Compose project and its own
//! temporary root for server storage and WAL, so no server, database,
//! storage, client, SDK or provider state outlives it. The case process runs
//! the engine plan of exactly that case through the shared runner on the
//! case clock ([`Level::case_timing`]), announces its teardown before it
//! stops any process, and keeps its engine record. The supervisor owns the
//! case deadline and the one teardown deadline, confirms every owned process,
//! container, volume and storage root is gone, keeps the [`CaseRecord`],
//! and records the outcome in the [`SweepRecord`]. A case whose cleanup
//! cannot be confirmed within its teardown allowance stops the sweep: every
//! later case is recorded NOT RUN.
//!
//! The shared cases ([`Case::shared`]) are the exception: one case process
//! loads their fixture once and runs every selected one of them in turn, so
//! the supervisor starts it once and splits its engine record into one case
//! record per case, each judged against that case's own allowances. A
//! shared case the process never started, such as every one after a failed
//! load, is recorded NOT RUN.

use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wyrd_capacity::experiment::{
    Allowances, Declaration, HISTORY_DIRECTORY, Level, Lifecycle, Mode, Options, Owned, Profiling,
    Record, StepKind, Timing, Verdict, run,
};
use wyrd_capacity::profile::{ProfileMode, SAMPLY, SYMBOLS};
use wyrd_capacity::release_server::HostLoad;

use crate::cases::{Case, Category, Clock, Selection};
use crate::flags;
use crate::levels::{self, Context};
use crate::summary::{
    self, CASE_PROTOCOL, CaseRecord, CaseStatus, Cleanup, PROTOCOL_VERSION, SUMMARY_FILE,
    SWEEP_FILE, SWEEP_PROTOCOL, SweepEntry, SweepMode, SweepRecord,
};
use crate::verification::reference::{self, SOLO, Store};
use crate::verification::{MIXED, REFERENCE_FLAG};

/// Where sweeps keep their records, under the repository root.
const SWEEPS: &str = "target/benchmarks/l1";

/// Where harness smoke sweeps keep their records.
const SMOKE_SWEEPS: &str = "target/benchmarks/smoke/l1";

/// The largest file history accepts: the pre-commit `check:file-size`
/// limit, 1 MiB.
const HISTORY_FILE_LIMIT: u64 = 1 << 20;

/// The committed file that holds the host fingerprint of the one Linux host
/// whose Verification sweeps enter history.
const HOST_FILE: &str = "benchmarks/verification-host";

/// The wrapper that owns each case's PostgreSQL.
const POSTGRES: &str = "scripts/postgres/with-test-postgres.sh";

/// The variable naming the Compose project the wrapper creates.
const PROJECT: &str = "WYRD_TEST_POSTGRES_PROJECT";

/// How often cleanup confirmation polls.
const POLL: Duration = Duration::from_millis(250);

/// One sweep: its resolved cases, mode and record directory.
#[derive(Debug, Clone)]
pub struct Sweep {
    /// The category.
    pub category: Category,
    /// The cases, in run order.
    pub cases: Vec<Case>,
    /// Whether `--cases` chose them.
    pub explicit: bool,
    /// The clock every case runs on.
    pub clock: Clock,
    /// The profile mode, when profiling.
    pub profile: Option<ProfileMode>,
    /// The mode.
    pub mode: SweepMode,
    /// Flags every case receives unchanged.
    pub forwarded: Vec<String>,
    /// The invocation, program name first.
    pub invocation: Vec<String>,
    /// The sweep's record directory.
    pub directory: PathBuf,
    /// The repository root.
    pub root: PathBuf,
    /// The sweep's start stamp, which names its Compose projects.
    pub stamp: String,
    /// The `capacity` program each case process runs: this binary.
    pub program: PathBuf,
    /// The Docker client that lists and removes each case's Compose
    /// resources.
    pub docker: PathBuf,
    /// Where the queue reference of this host, build and clock is kept, for
    /// a Verification sweep that measures or uses it.
    pub reference: Option<Store>,
}

impl Sweep {
    /// The sweep of `selection` from `invocation` at `root`, keeping its
    /// records in a new stamped directory; `smoke` runs the harness smoke. A
    /// profiled or paced sweep is diagnostic.
    #[must_use]
    pub fn new(selection: Selection, invocation: &[String], root: &Path, smoke: bool) -> Self {
        let stamp = Utc::now().format("%Y%m%dt%H%M%S%3fz").to_string();
        let paced = selection.forwarded.iter().any(|flag| flag == "--pace");
        let mode = if smoke {
            SweepMode::Smoke
        } else if paced || selection.profile.is_some() {
            SweepMode::Diagnostic
        } else {
            SweepMode::Standard
        };
        let base = if smoke { SMOKE_SWEEPS } else { SWEEPS };
        Self {
            directory: root.join(base).join(selection.category.name()).join(&stamp),
            category: selection.category,
            cases: selection.cases,
            explicit: selection.explicit,
            clock: selection.clock,
            profile: selection.profile,
            mode,
            forwarded: selection.forwarded,
            invocation: invocation.to_vec(),
            root: root.to_path_buf(),
            stamp,
            program: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("capacity")),
            docker: PathBuf::from("docker"),
            reference: None,
        }
    }

    /// Why `unit` cannot be offered its load: a mixed case without a saved
    /// queue reference. `None` for every other unit.
    fn unmeasured(&self, unit: &[Case]) -> Option<String> {
        if unit.iter().all(|case| case.id != MIXED) {
            return None;
        }
        match &self.reference {
            Some(store) => store.load().err(),
            None => Some("no queue reference is known to this sweep".to_owned()),
        }
    }

    /// Takes `record`, a VALID solo queued case kept as `name`, into the
    /// queue reference and prints what it changed. A run that may not
    /// calibrate changes nothing and stays VALID.
    fn calibrate(&self, record: &CaseRecord, name: &str) {
        if let Some(store) = &self.reference {
            let path = self.directory.join(name).display().to_string();
            match store.observe(record, &path) {
                Ok(changed) => eprintln!("queue reference: {changed}"),
                Err(refused) => eprintln!("queue reference: unchanged: {refused}"),
            }
        }
    }

    /// The file stem of the `n`th case (from 1): `NN-<family>-<id>`.
    #[must_use]
    pub fn name(n: usize, case: &Case) -> String {
        format!("{n:02}-{}-{}", case.family, case.id)
    }

    /// The sweep record with `entries` so far.
    fn record(&self, started_at: chrono::DateTime<Utc>, entries: Vec<SweepEntry>) -> SweepRecord {
        SweepRecord {
            protocol: SWEEP_PROTOCOL.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            category: self.category.name().to_owned(),
            invocation: self.invocation.clone(),
            mode: self.mode,
            profile: self.profile,
            explicit: self.explicit,
            clock: Some(self.clock),
            started_at,
            finished_at: Utc::now(),
            cases: entries,
        }
    }

    /// Runs every case through `launch` in order, one case process per
    /// unit ([`Case::units`]) with the run position of its first case,
    /// keeping each case record and the sweep record after every case, and
    /// returns the sweep record. `launch` returns one case record per case
    /// of its unit, in order. A shared case its process never started is
    /// NOT RUN with its record's reasons. A VALID solo queued case updates
    /// the queue reference before the next case starts; a mixed case without
    /// one is UNMEASURED and never launched. A case whose cleanup is not
    /// confirmed stops admission: every later case is NOT RUN with the
    /// reason. An interrupt does the same.
    pub async fn supervise<F, Fut>(
        &self,
        interrupt: &CancellationToken,
        mut launch: F,
    ) -> SweepRecord
    where
        F: FnMut(Vec<Case>, usize) -> Fut,
        Fut: Future<Output = Vec<CaseRecord>>,
    {
        let started_at = Utc::now();
        let mut entries: Vec<SweepEntry> = Vec::new();
        let mut stopped: Option<String> = None;
        let mut n = 1;
        for unit in Case::units(&self.cases) {
            let first = n;
            n += unit.len();
            if stopped.is_none() && interrupt.is_cancelled() {
                stopped = Some("the sweep was interrupted before it started".to_owned());
            }
            if let Some(reason) = &stopped {
                entries.extend(unit.iter().map(|case| SweepEntry {
                    selector: case.selector(),
                    family: case.family.to_owned(),
                    case: case.id.to_owned(),
                    status: CaseStatus::NotRun,
                    record: None,
                    reasons: vec![reason.clone()],
                    persist_seconds: None,
                }));
                continue;
            }
            if let Some(reason) = self.unmeasured(&unit) {
                eprintln!("l1 {}: UNMEASURED: {reason}", self.category.name());
                entries.extend(unit.iter().map(|case| SweepEntry {
                    selector: case.selector(),
                    family: case.family.to_owned(),
                    case: case.id.to_owned(),
                    status: CaseStatus::Unmeasured,
                    record: None,
                    reasons: vec![reason.clone()],
                    persist_seconds: None,
                }));
                continue;
            }
            let selectors: Vec<String> = unit.iter().map(Case::selector).collect();
            eprintln!(
                "l1 {}: case {first}/{} {}",
                self.category.name(),
                self.cases.len(),
                selectors.join(", ")
            );
            let records = launch(unit.clone(), first).await;
            for (offset, (case, record)) in unit.iter().zip(records).enumerate() {
                let kept = self.keep_case(
                    &format!("{}.json", Self::name(first + offset, case)),
                    &record,
                );
                let mut entry = summary::entry(
                    case,
                    &record,
                    kept,
                    case.allowances(self.clock).persist_seconds,
                );
                if case.shared()
                    && record
                        .record
                        .as_ref()
                        .is_some_and(|engine| !started(engine, case.id))
                {
                    entry.status = CaseStatus::NotRun;
                }
                eprintln!(
                    "l1 {}: {} {}",
                    self.category.name(),
                    case.selector(),
                    entry.status.label()
                );
                if case.id == SOLO
                    && entry.status == CaseStatus::Valid
                    && let Some(name) = &entry.record
                {
                    self.calibrate(&record, name);
                }
                if !record.cleanup.confirmed {
                    stopped = Some(format!(
                        "not started: cleanup of `{}` could not be confirmed within its teardown allowance",
                        case.selector()
                    ));
                }
                entries.push(entry);
                if let Err(error) = self.keep_sweep(&self.record(started_at, entries.clone())) {
                    eprintln!(
                        "l1 {}: the sweep record could not be kept: {error}",
                        self.category.name()
                    );
                }
            }
        }
        let record = self.record(started_at, entries);
        if let Err(error) = self.keep_sweep(&record) {
            eprintln!(
                "l1 {}: the sweep record could not be kept: {error}",
                self.category.name()
            );
        }
        record
    }

    /// Keeps `record` as `name` beside the sweep record without replacing
    /// an existing file, returning the name and the seconds it took.
    ///
    /// # Errors
    ///
    /// Returns why it could not be encoded, written, synced or linked.
    pub fn keep_case(&self, name: &str, record: &CaseRecord) -> Result<(String, f64), String> {
        let started = std::time::Instant::now();
        let bytes = serde_json::to_vec_pretty(record).map_err(|error| error.to_string())?;
        let path = self.directory.join(name);
        keep(&self.directory, &bytes)?
            .persist_noclobber(&path)
            .map_err(|error| format!("{}: {}", path.display(), error.error))?;
        Ok((name.to_owned(), started.elapsed().as_secs_f64()))
    }

    /// Atomically replaces the sweep record, returning its path.
    ///
    /// # Errors
    ///
    /// Returns why it could not be encoded, written, synced or renamed.
    pub fn keep_sweep(&self, record: &SweepRecord) -> Result<PathBuf, String> {
        let bytes = serde_json::to_vec_pretty(record).map_err(|error| error.to_string())?;
        let path = self.directory.join(SWEEP_FILE);
        keep(&self.directory, &bytes)?
            .persist(&path)
            .map_err(|error| format!("{}: {}", path.display(), error.error))?;
        Ok(path)
    }

    /// The commit of a sweep that may enter history, or why it may not:
    /// a standard routine sweep (no `--cases`, `--profile` or `--pace`)
    /// on the full clock, whose every case is VALID and was measured from
    /// the same clean commit in a `dist` build. A Verification sweep must
    /// also have run on the host its commit designates and submitted its
    /// mixed load by a queue reference it proves ([`Sweep::qualified`]).
    ///
    /// # Errors
    ///
    /// Returns why the sweep stays under `target/` only.
    pub fn historical(&self, record: &SweepRecord) -> Result<String, String> {
        if self.mode != SweepMode::Standard || self.explicit {
            return Err(format!(
                "a {} sweep{} is not routine",
                self.mode.label(),
                if self.explicit {
                    " chosen by --cases"
                } else {
                    ""
                }
            ));
        }
        if self.clock != Clock::Full {
            return Err(format!("a {} clock sweep stays local", self.clock.name()));
        }
        if record.exit_code() != 0 {
            return Err("not every case is VALID".to_owned());
        }
        let mut commits = std::collections::BTreeSet::new();
        for entry in &record.cases {
            let name = entry
                .record
                .as_deref()
                .ok_or_else(|| format!("{} kept no case record", entry.selector))?;
            let bytes = std::fs::read(self.directory.join(name))
                .map_err(|error| format!("{name}: {error}"))?;
            let case: CaseRecord =
                serde_json::from_slice(&bytes).map_err(|error| format!("{name}: {error}"))?;
            let engine = case
                .record
                .ok_or_else(|| format!("{name} holds no engine record"))?;
            if engine.dirty {
                return Err(format!("{name} was measured from a dirty tree"));
            }
            if engine.build["profile"] != "dist" {
                return Err(format!(
                    "{name} was measured from a `{}` build, not `dist`",
                    engine.build["profile"].as_str().unwrap_or("unnamed")
                ));
            }
            if self.category == Category::Verification {
                self.qualified(&entry.case, &engine)
                    .map_err(|reason| format!("{name} {reason}"))?;
            }
            commits.insert(engine.commit);
        }
        match commits.into_iter().collect::<Vec<_>>().as_slice() {
            [commit] => Ok(commit.chars().take(9).collect()),
            [] => Err("the sweep has no cases".to_owned()),
            several => Err(format!(
                "its cases were measured from several commits: {several:?}"
            )),
        }
    }

    /// Checks what only the Verification record of the sweep's `case` must
    /// prove to enter history: it measured that case and nothing else, it was
    /// measured on the Linux host [`HOST_FILE`] designates in the
    /// measured commit, and a mixed one proves the queued rate it was offered
    /// ([`reference::qualifies`]). The file is never read from the working
    /// tree, where anyone could designate this host after the run.
    ///
    /// # Errors
    ///
    /// Returns which of them it does not prove.
    fn qualified(&self, case: &str, engine: &Record) -> Result<(), String> {
        if !matches!(&engine.steps[..], [step] if step.id == case && !step.repetitions.is_empty()) {
            return Err(format!("does not hold the measured step of `{case}` alone"));
        }
        let commit = &engine.commit;
        if commit.is_empty() || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("names no measured commit: `{commit}`"));
        }
        let shown = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(["show", &format!("{commit}:{HOST_FILE}")])
            .output()
            .map_err(|error| format!("names no designated host: git: {error}"))?;
        let designated = String::from_utf8_lossy(&shown.stdout);
        if !shown.status.success() || designated.trim().is_empty() {
            return Err(format!(
                "names no designated host: commit {commit} holds no {HOST_FILE}"
            ));
        }
        if engine.host.os != "linux" || engine.host.fingerprint != designated.trim() {
            return Err(format!(
                "was measured on `{}`, not the designated Linux host `{}`",
                engine.host.fingerprint,
                designated.trim()
            ));
        }
        if case == MIXED {
            reference::qualifies(engine, self.clock)?;
        }
        Ok(())
    }

    /// Copies the sweep record, its case records and its [`SUMMARY_FILE`],
    /// never their artifact
    /// directories, to `l1/<category>/<stamp>-<sha9>/` under
    /// [`HISTORY_DIRECTORY`], returning that directory. Every file is
    /// checked against [`HISTORY_FILE_LIMIT`] before anything is copied.
    /// The destination is claimed by creating it, which fails atomically
    /// when it already exists, so an existing directory is never replaced;
    /// the case records are copied first and `sweep.json` last, so a
    /// directory without it is incomplete, and a failed copy removes the
    /// claim. Committing it stays manual.
    ///
    /// # Errors
    ///
    /// Returns an oversized file, an existing destination, or the
    /// directory or copy failure; history is then left unchanged.
    pub fn publish(&self, record: &SweepRecord, short: &str) -> Result<PathBuf, String> {
        let names: Vec<&str> = record
            .cases
            .iter()
            .filter_map(|entry| entry.record.as_deref())
            .chain([SUMMARY_FILE, SWEEP_FILE])
            .collect();
        for name in &names {
            let path = self.directory.join(name);
            let size = std::fs::metadata(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?
                .len();
            if size > HISTORY_FILE_LIMIT {
                return Err(format!(
                    "{name} is {size} bytes, over history's {HISTORY_FILE_LIMIT}-byte file limit"
                ));
            }
        }
        let parent = self
            .root
            .join(HISTORY_DIRECTORY)
            .join("l1")
            .join(self.category.name());
        let destination = parent.join(format!("{}-{short}", self.stamp));
        std::fs::create_dir_all(&parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
        std::fs::create_dir(&destination).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                format!("{} already exists", destination.display())
            } else {
                format!("{}: {error}", destination.display())
            }
        })?;
        let copied = names.iter().try_for_each(|name| {
            std::fs::copy(self.directory.join(name), destination.join(name))
                .map(drop)
                .map_err(|error| format!("{name}: {error}"))
        });
        if let Err(error) = copied {
            // The directory is this sweep's own claim, so removing it on
            // failure never touches another publisher's records.
            let _ = std::fs::remove_dir_all(&destination);
            return Err(error);
        }
        Ok(destination)
    }

    /// Runs `unit`, one case or the shared cases ([`Case::units`]) whose
    /// first is the `n`th, as one process, under the PostgreSQL wrapper
    /// unless the case runs no server ([`Case::hosted`]), and returns one case record per case: started only when its Compose
    /// project does not yet exist, stopped when it has not begun teardown
    /// by its envelope's cutoff (setup through drain: 510 s, 900 s for
    /// writes; a unit's setup once plus each case's warmup, measurement
    /// and drain), then confirmed gone (processes, containers, volumes and
    /// storage root). Teardown has one deadline, the teardown allowance
    /// from when it began (announced by the case before it stops a process,
    /// else the cutoff, an interrupt or the process ending) within the
    /// envelope less persistence. Process stop, wrapper disposal, any
    /// forced stop and confirmation all consume it; cleanup finished after
    /// it is recorded but never confirmed. Each shared case's record holds
    /// the engine record narrowed to its own step ([`narrowed`]).
    ///
    /// # Panics
    ///
    /// Panics when `unit` is empty, which [`Case::units`] never yields.
    pub async fn attempt(
        &self,
        unit: &[Case],
        n: usize,
        interrupt: &CancellationToken,
    ) -> Vec<CaseRecord> {
        let case = *unit.first().expect("a unit holds at least one case");
        let allowances = case.allowances(self.clock).for_steps(unit.len() as u64);
        let name = if case.shared() {
            format!("{n:02}-{}", case.family)
        } else {
            Self::name(n, &case)
        };
        let artifacts = self.directory.join(&name);
        let storage = artifacts.join("tmp");
        let record_path = artifacts.join("engine-record.json");
        let project = if case.hosted() {
            format!("wyrd-l1-{}-{n}", self.stamp)
        } else {
            String::new()
        };
        let started_at = Utc::now();
        let clock = Instant::now();
        let mut reasons: Vec<String> = Vec::new();
        let mut cleanup = Cleanup {
            project: project.clone(),
            storage_root: storage.display().to_string(),
            ..Cleanup::default()
        };
        let checked = clock + Duration::from_secs(allowances.setup_seconds);
        match compose_resources(&self.docker, &project, checked).await {
            Ok(found) => cleanup.preexisting = found,
            Err(error) => reasons.push(format!(
                "PostgreSQL ownership could not be checked: {error}"
            )),
        }
        if let Err(error) = std::fs::create_dir_all(&storage) {
            reasons.push(format!(
                "the case storage root could not be created: {error}"
            ));
        }
        if std::fs::read_dir(&storage).map_or(true, |mut entries| entries.next().is_some()) {
            cleanup
                .preexisting
                .push(format!("storage root {} is not empty", storage.display()));
        }
        if !cleanup.preexisting.is_empty() {
            reasons.push("the case's resources existed before it started".to_owned());
            cleanup.confirmed = false;
            return unit
                .iter()
                .map(|case| {
                    self.finished(*case, started_at, None, cleanup.clone(), reasons.clone())
                })
                .collect();
        }
        let selectors: Vec<String> = unit
            .iter()
            .map(|case| format!("{}/{}", case.family, case.id))
            .collect();
        let mut command = if case.hosted() {
            let mut wrapped = tokio::process::Command::new(self.root.join(POSTGRES));
            wrapped.arg("--").arg(&self.program).env(PROJECT, &project);
            wrapped
        } else {
            tokio::process::Command::new(&self.program)
        };
        command
            .current_dir(&self.root)
            .args(["case", self.category.name(), &selectors.join(",")])
            .arg("--record")
            .arg(&record_path)
            .arg("--artifacts")
            .arg(&artifacts)
            .args(["--started", &started_at.timestamp_millis().to_string()])
            .args(["--clock", self.clock.name()])
            .args(&self.forwarded)
            .env("TMPDIR", &storage)
            .process_group(0)
            .kill_on_drop(true);
        if let Some(profile) = self.profile {
            command.args(["--profile", profile.name()]);
        }
        if self.mode == SweepMode::Smoke {
            command.arg("--smoke");
        }
        if case.id == MIXED
            && let Some(store) = &self.reference
        {
            command.arg(REFERENCE_FLAG).arg(store.path());
        }
        let cutoff = clock
            + Duration::from_secs(
                allowances.total() - allowances.persist_seconds - allowances.teardown_seconds,
            );
        let envelope = clock + Duration::from_secs(allowances.total() - allowances.persist_seconds);
        let allowance = Duration::from_secs(allowances.teardown_seconds);
        let ends = |began: Instant| (began + allowance).min(envelope);
        let second = |at: Instant| at.saturating_duration_since(clock).as_secs_f64();
        let announced =
            |now: Instant| Lifecycle::teardown_began(&artifacts).map(|at| (clock + at).min(now));
        // Bounds cleanup work: the teardown deadline while it lasts, then the
        // envelope, for physical cleanup that can no longer confirm anything.
        let within = |deadline: Instant| {
            let now = Instant::now();
            if now < deadline {
                deadline
            } else {
                envelope.max(now)
            }
        };
        // When teardown began: set once, by the case's announcement, the
        // cutoff, an interrupt or the case process ending, whichever is first.
        let mut began: Option<Instant> = None;
        match command.spawn() {
            Err(error) => reasons.push(format!("the case process could not start: {error}")),
            Ok(mut child) => {
                let group = child.id();
                let status = loop {
                    let wake = began.map_or_else(|| cutoff.min(Instant::now() + POLL), ends);
                    tokio::select! {
                        status = child.wait() => break Some(status),
                        () = tokio::time::sleep_until(wake) => {
                            if let Some(began) = began {
                                reasons.push(format!(
                                    "the case's teardown did not finish within its {}s allowance, from {:.1}s to {:.1}s; it was stopped",
                                    allowances.teardown_seconds,
                                    second(began),
                                    second(ends(began))
                                ));
                                break None;
                            }
                            let now = Instant::now();
                            began = announced(now);
                            if began.is_none() && now >= cutoff {
                                reasons.push(format!(
                                    "the case did not begin teardown within its {}s deadline; it was stopped",
                                    second(cutoff).round()
                                ));
                                began = Some(now);
                                break None;
                            }
                        }
                        () = interrupt.cancelled() => {
                            reasons.push("the sweep was interrupted; the case was stopped".to_owned());
                            let now = Instant::now();
                            began = began.or_else(|| announced(now)).or(Some(now));
                            break None;
                        }
                    }
                };
                let status = if let Some(status) = status {
                    status.ok()
                } else {
                    let deadline = ends(began.unwrap_or_else(Instant::now));
                    stop(group, &mut child, within(deadline)).await
                };
                match status {
                    Some(status) if status.success() || status.code() == Some(2) => {}
                    Some(status) => reasons.push(format!("the case process exited with {status}")),
                    None => reasons.push("the case process could not be reaped".to_owned()),
                }
            }
        }
        let began = began
            .or_else(|| announced(Instant::now()))
            .unwrap_or_else(Instant::now);
        let deadline = ends(began);
        let record = match Record::read(&record_path) {
            Ok(record) => Some(record),
            Err(error) => {
                reasons.push(format!("the case process kept no engine record: {error}"));
                None
            }
        };
        let owned: Vec<Owned> = record
            .as_ref()
            .and_then(|record| record.lifecycle.as_ref())
            .map(|lifecycle| lifecycle.owned.clone())
            .unwrap_or_default();
        let surviving = confirm(&self.docker, &project, &owned, &storage, within(deadline)).await;
        let done = Instant::now();
        cleanup.seconds = done.saturating_duration_since(began).as_secs_f64();
        cleanup.confirmed = surviving.is_empty() && done < deadline;
        cleanup.surviving = surviving;
        let unconfirmed = (!cleanup.confirmed).then(|| {
            let left = if cleanup.surviving.is_empty() {
                format!("it finished at {:.1}s", second(done))
            } else {
                cleanup.surviving.join("; ")
            };
            format!(
                "cleanup was not confirmed within the {}s teardown allowance ending at {:.1}s: {left}",
                allowances.teardown_seconds,
                second(deadline)
            )
        });
        unit.iter()
            .map(|case| {
                let mut record = if case.shared() {
                    record
                        .as_ref()
                        .map(|record| narrowed(record, case, case.allowances(self.clock)))
                } else {
                    record.clone()
                };
                let mut reasons = reasons.clone();
                if let Some(lifecycle) =
                    record.as_mut().and_then(|record| record.lifecycle.as_mut())
                {
                    lifecycle.teardown_seconds = cleanup.seconds;
                    for overrun in lifecycle.overruns() {
                        if !record_has(&reasons, &overrun.message) {
                            reasons.push(overrun.message);
                        }
                    }
                } else if record.is_some() {
                    reasons.push("the engine record has no case lifecycle".to_owned());
                }
                reasons.extend(unconfirmed.clone());
                self.finished(*case, started_at, record, cleanup.clone(), reasons)
            })
            .collect()
    }

    /// The case record of `case` from what its attempt observed.
    fn finished(
        &self,
        case: Case,
        started_at: chrono::DateTime<Utc>,
        record: Option<Record>,
        cleanup: Cleanup,
        mut reasons: Vec<String>,
    ) -> CaseRecord {
        if let Some(record) = &record {
            let mut engine: Vec<String> = record
                .reasons
                .iter()
                .map(|reason| reason.message.clone())
                .collect();
            engine.append(&mut reasons);
            reasons = engine;
        }
        let mut unique = Vec::new();
        for reason in reasons {
            if !unique.contains(&reason) {
                unique.push(reason);
            }
        }
        CaseRecord {
            protocol: CASE_PROTOCOL.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            category: self.category.name().to_owned(),
            family: case.family.to_owned(),
            case: case.id.to_owned(),
            selector: case.selector(),
            mode: self.mode,
            profile: self.profile,
            started_at,
            timings: std::collections::BTreeMap::new(),
            record,
            verdict: if unique.is_empty() {
                Verdict::Valid
            } else {
                Verdict::Invalid
            },
            reasons: unique,
            cleanup,
        }
    }
}

/// The engine record of a shared case process as `case` saw it: only its
/// step and the criteria judging it, the run-level validity reasons that
/// concern no other step, and its lifecycle charged with its own windows
/// against its own `allowances` ([`Lifecycle::for_step`]), whose overruns the
/// supervisor judges in place of the run's whole-envelope ones. The verdict
/// is recomputed from what remains, so another case's failure never
/// invalidates this one.
fn narrowed(record: &Record, case: &Case, allowances: Allowances) -> Record {
    let mut record = record.clone();
    record.steps.retain(|step| step.id == case.id);
    record
        .criteria
        .criteria
        .retain(|criterion| criterion.steps.iter().any(|step| step == case.id));
    for criterion in &mut record.criteria.criteria {
        criterion.steps = vec![case.id.to_owned()];
    }
    record.validity.reasons.retain(|reason| {
        reason.code != OVERRUN && reason.step.as_deref().is_none_or(|step| step == case.id)
    });
    record.lifecycle = record
        .lifecycle
        .map(|lifecycle| lifecycle.for_step(case.id, allowances));
    record.reasons = record
        .validity
        .reasons
        .iter()
        .chain(record.steps.iter().flat_map(|step| &step.reasons))
        .cloned()
        .collect();
    record.verdict = Verdict::of(&record.reasons);
    record
}

/// The reason code of a lifecycle phase over its allowance
/// ([`Lifecycle::overruns`]).
const OVERRUN: &str = "phase.overrun";

/// Whether the shared case process that kept `record` started step `id`:
/// whether it charged any warmup or window of it. A record without a
/// lifecycle counts as started, so its absence is judged, never hidden.
fn started(record: &Record, id: &str) -> bool {
    record
        .lifecycle
        .as_ref()
        .is_none_or(|lifecycle| lifecycle.windows.iter().any(|window| window.step == id))
}

/// Whether `reasons` already holds `message`.
fn record_has(reasons: &[String], message: &str) -> bool {
    reasons.iter().any(|reason| reason == message)
}

/// A synced temporary file in `directory` holding `bytes`.
///
/// # Errors
///
/// Returns why the directory, write or sync failed.
pub(crate) fn keep(directory: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    let fail = |error: std::io::Error| format!("{}: {error}", directory.display());
    std::fs::create_dir_all(directory).map_err(fail)?;
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(fail)?;
    file.write_all(bytes).map_err(fail)?;
    file.write_all(b"\n").map_err(fail)?;
    file.as_file().sync_all().map_err(fail)?;
    Ok(file)
}

/// Stops the case process group `group` of `child` by `deadline`: TERM,
/// so the wrapper tears its PostgreSQL down, then KILL once half the time
/// left passes. Returns its exit status, or `None` when it could not be reaped
/// by `deadline`.
async fn stop(
    group: Option<u32>,
    child: &mut tokio::process::Child,
    deadline: Instant,
) -> Option<std::process::ExitStatus> {
    let signal = |name: &str| {
        if let Some(group) = group {
            let _ = std::process::Command::new("kill")
                .args(["-s", name, "--", &format!("-{group}")])
                .status();
        }
    };
    signal("TERM");
    let term = Instant::now() + deadline.saturating_duration_since(Instant::now()) / 2;
    if let Ok(status) = tokio::time::timeout_at(term, child.wait()).await {
        return status.ok();
    }
    signal("KILL");
    tokio::time::timeout_at(deadline, child.wait())
        .await
        .ok()
        .and_then(Result::ok)
}

/// The containers, volumes and networks Compose project `project` still
/// has, asked of `docker` by `deadline`. An empty `project` has none and
/// asks nothing.
///
/// # Errors
///
/// Returns why Docker could not be asked, or that it did not answer by
/// `deadline`; a timeout never reads as an empty project.
async fn compose_resources(
    docker: &Path,
    project: &str,
    deadline: Instant,
) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    if project.is_empty() {
        return Ok(found);
    }
    let label = format!("label=com.docker.compose.project={project}");
    for (what, args) in [
        (
            "container",
            vec!["ps", "--all", "--quiet", "--filter", label.as_str()],
        ),
        (
            "volume",
            vec!["volume", "ls", "--quiet", "--filter", label.as_str()],
        ),
        (
            "network",
            vec!["network", "ls", "--quiet", "--filter", label.as_str()],
        ),
    ] {
        let output = tokio::time::timeout_at(
            deadline,
            tokio::process::Command::new(docker)
                .args(&args)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| {
            format!(
                "docker {} did not answer within its allowance",
                args.join(" ")
            )
        })?
        .map_err(|error| format!("docker could not run: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "docker {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        found.extend(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| format!("{what} {} of project {project}", line.trim())),
        );
    }
    Ok(found)
}

/// What still exists of a finished case, polled until nothing does or
/// `deadline` passes: owned processes still running with their recorded
/// start, Compose containers and volumes of `project` (removed once if the
/// wrapper left them), and the storage root, which is removed. Every Docker
/// call is bounded by `deadline`, and an answer it did not give in time
/// survives. Whether an empty answer came within the teardown allowance is
/// the caller's judgment.
async fn confirm(
    docker: &Path,
    project: &str,
    owned: &[Owned],
    storage: &Path,
    deadline: Instant,
) -> Vec<String> {
    let mut removed = false;
    loop {
        let mut surviving: Vec<String> = owned
            .iter()
            .filter(|process| process.alive())
            .map(|process| format!("{} process {} still runs", process.role.name(), process.pid))
            .collect();
        match compose_resources(docker, project, deadline).await {
            Ok(found) if !found.is_empty() && !removed => {
                removed = true;
                let _ = tokio::time::timeout_at(
                    deadline,
                    tokio::process::Command::new(docker)
                        .args([
                            "compose",
                            "--project-name",
                            project,
                            "down",
                            "--volumes",
                            "--remove-orphans",
                        ])
                        .kill_on_drop(true)
                        .output(),
                )
                .await;
                surviving.extend(found);
            }
            Ok(found) => surviving.extend(found),
            Err(error) => {
                surviving.push(format!("PostgreSQL removal could not be checked: {error}"));
            }
        }
        if storage.exists() {
            if let Err(error) = std::fs::remove_dir_all(storage) {
                surviving.push(format!(
                    "storage root {} could not be removed: {error}",
                    storage.display()
                ));
            } else if storage.exists() {
                surviving.push(format!("storage root {} still exists", storage.display()));
            }
        }
        let now = Instant::now();
        if surviving.is_empty() || now >= deadline {
            return surviving;
        }
        tokio::time::sleep(POLL.min(deadline - now)).await;
    }
}

/// Narrows the engine's `declaration` to exactly case steps `ids`, in that
/// order: only those measured steps and the criteria that judge them, full
/// coverage of them, each step on the case clock of the per-case `phases`
/// (or the harness smoke clock when `smoke`) inside one envelope that
/// charges setup and teardown once and every other phase once per step
/// ([`Allowances::for_steps`]).
///
/// # Errors
///
/// Returns a message when the engine declares no measured step of one of
/// `ids`.
pub fn narrow(
    declaration: &mut Declaration,
    ids: &[&str],
    phases: Allowances,
    smoke: bool,
) -> Result<(), String> {
    declaration
        .steps
        .retain(|step| ids.contains(&step.id.as_str()) && step.kind == StepKind::Measured);
    if let Some(id) = ids
        .iter()
        .find(|id| !declaration.steps.iter().any(|step| step.id == **id))
    {
        return Err(format!(
            "the {} `{}` declaration has no measured step `{id}`",
            declaration.engine.name(),
            declaration.experiment
        ));
    }
    declaration
        .steps
        .sort_by_key(|step| ids.iter().position(|id| *id == step.id));
    declaration.criteria.retain(|criterion| {
        criterion
            .steps
            .iter()
            .any(|step| ids.contains(&step.as_str()))
    });
    for criterion in &mut declaration.criteria {
        criterion.steps.retain(|step| ids.contains(&step.as_str()));
    }
    declaration.selection = None;
    let timing = if smoke {
        Level::case_smoke_timing()
    } else {
        Level::case_timing(phases)
    };
    let envelope = timing.phases.unwrap_or(phases).for_steps(ids.len() as u64);
    declaration.timing = Timing {
        budget_seconds: envelope.total(),
        phases: Some(envelope),
        ..timing
    };
    declaration.mode = if smoke { Mode::Smoke } else { Mode::Full };
    Ok(())
}

/// Switches `capacity case` accepts.
const CASE_SWITCHES: [&str; 2] = ["--smoke", "--allow-dirty"];

/// Valued flags `capacity case` accepts; a category forwards only its own
/// ([`Category::valued`]), and the supervisor names the queue reference.
const CASE_VALUED: [&str; 7] = [
    "--clock",
    "--record",
    "--artifacts",
    "--started",
    "--pace",
    "--tenants",
    REFERENCE_FLAG,
];

/// `capacity case <category> <family/id[,family/id...]> --record <path>
/// --artifacts <dir> --started <unix-ms> --clock <fast|full> [--profile <mode>] [--smoke]
/// [--allow-dirty] [--pace <rate>] [--tenants <n>]
/// [--queue-reference <path>]`: runs exactly one
/// case's engine plan, or one plan over several shared cases of one family,
/// on the case clock, keeps its engine record at `--record`, and exits with
/// its verdict. Only the supervisor starts it, under the PostgreSQL
/// wrapper.
pub async fn case(arguments: &[String], root: &Path) -> u8 {
    match Box::pin(run_case(arguments, root)).await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("capacity case: {message}");
            2
        }
    }
}

/// The flags of a case process's `arguments` that its engine plan takes too:
/// the shared switches, the `profile` mode, `category`'s own valued flags and
/// the queue reference.
///
/// # Errors
///
/// Returns the refusal of a repeated or valueless flag.
fn forwarded(
    category: Category,
    arguments: &[String],
    profile: Option<ProfileMode>,
) -> Result<Vec<String>, String> {
    let mut forwarded: Vec<String> = CASE_SWITCHES
        .into_iter()
        .filter(|switch| arguments.iter().any(|argument| argument == switch))
        .map(str::to_owned)
        .collect();
    if let Some(mode) = profile {
        forwarded.extend(["--profile".to_owned(), mode.name().to_owned()]);
    }
    for flag in category.valued().iter().chain([&REFERENCE_FLAG]) {
        if let Some(value) = flags::value(arguments, flag)? {
            forwarded.extend([(*flag).to_owned(), value.to_owned()]);
        }
    }
    Ok(forwarded)
}

/// [`case`]'s work.
///
/// # Errors
///
/// Returns a message for a malformed command line, an undeclared case,
/// several cases that are not shared cases of one family, or a record that
/// cannot be kept.
async fn run_case(arguments: &[String], root: &Path) -> Result<u8, String> {
    let category = arguments
        .get(2)
        .and_then(|name| Category::parse(name))
        .ok_or("expected a category")?;
    let unit = arguments
        .get(3)
        .ok_or("expected a case selector")?
        .split(',')
        .map(|selector| category.case(selector))
        .collect::<Result<Vec<Case>, String>>()?;
    let [case, ..] = unit[..] else {
        return Err("expected a case selector".to_owned());
    };
    if unit.len() > 1
        && !unit
            .iter()
            .all(|other| other.shared() && other.family == case.family)
    {
        return Err("only shared cases of one family run in one case process".to_owned());
    }
    let rest: Vec<String> = arguments
        .iter()
        .take(1)
        .chain(arguments.iter().skip(4))
        .cloned()
        .collect();
    levels::known(&rest, &CASE_VALUED, &CASE_SWITCHES)?;
    let record_path =
        PathBuf::from(flags::value(&rest, "--record")?.ok_or("--record is required")?);
    let artifacts =
        PathBuf::from(flags::value(&rest, "--artifacts")?.ok_or("--artifacts is required")?);
    let started = flags::value(&rest, "--started")?
        .and_then(|millis| millis.parse::<i64>().ok())
        .and_then(chrono::DateTime::<Utc>::from_timestamp_millis)
        .ok_or("--started takes the case start in Unix milliseconds")?;
    let clock = flags::value(&rest, "--clock")?
        .and_then(Clock::parse)
        .ok_or("--clock takes fast or full")?;
    let smoke = rest.iter().any(|argument| argument == "--smoke");
    let profile = levels::profile(&rest)?;
    let plan_arguments = Case::plan_arguments(&unit, &forwarded(category, &rest, profile)?);
    crate::start_benchmark()?;
    let context = Context {
        level: Level::One,
        arguments: &plan_arguments,
        root,
    };
    let mut plan = crate::plan(category.engine(), &context)?;
    levels::select(&mut plan.declaration, &plan_arguments)?;
    let ids: Vec<&str> = unit.iter().map(|case| case.id).collect();
    narrow(&mut plan.declaration, &ids, case.allowances(clock), smoke)?;
    let interrupt = interrupt_on_stop(None);
    let options = Options {
        artifacts,
        profile: profile.map(|mode| Profiling {
            mode,
            program: PathBuf::from(SAMPLY),
            symbols: root.join(SYMBOLS),
        }),
        interrupt,
        setup_spent: (Utc::now() - started).to_std().unwrap_or_default(),
    };
    let record = run(
        plan.declaration.seal(),
        plan.workload.as_mut(),
        HostLoad::sample,
        &options,
    )
    .await;
    let bytes = serde_json::to_vec_pretty(&record).map_err(|error| error.to_string())?;
    if let Some(parent) = record_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(&record_path, bytes)
        .map_err(|error| format!("{}: {error}", record_path.display()))?;
    let selectors: Vec<String> = unit.iter().map(Case::selector).collect();
    eprintln!(
        "l1 {} {}: {}",
        category.name(),
        selectors.join(", "),
        record.verdict.label()
    );
    Ok(record.exit_code())
}

/// `capacity l1 <category> [--list-cases | --cases a,b] [--soak]
/// [--profile mode] [--allow-dirty]`: lists the category's cases, or runs its sweep, prints
/// the summary table and exits 0 when every case is VALID, else 2. A usage
/// error exits 2 before any build artifact is read or case launched.
pub async fn command(category: Category, arguments: &[String], root: &Path) -> u8 {
    let selection = match crate::cases::resolve(category, arguments) {
        Ok(crate::cases::Request::List) => {
            print!("{}", category.list());
            return 0;
        }
        Ok(crate::cases::Request::Sweep(selection)) => selection,
        Err(message) => {
            eprintln!("capacity l1 {}: {message}", category.name());
            return 2;
        }
    };
    if let Err(error) = wyrd_capacity::capacity::release_binary() {
        eprintln!(
            "capacity l1 {}: {error}; prepare the build first through `mise run benchmark:l1:{}`",
            category.name(),
            category.name()
        );
        return 2;
    }
    let mut invocation = vec!["l1".to_owned(), category.name().to_owned()];
    invocation.extend(arguments.iter().skip(1).cloned());
    let calibrated = selection
        .cases
        .iter()
        .any(|case| [SOLO, MIXED].contains(&case.id));
    let mut sweep = Sweep::new(selection, &invocation, root, false);
    if calibrated {
        match reference::store(root, sweep.clock) {
            Ok(store) => sweep.reference = Some(store),
            Err(message) => {
                eprintln!("capacity l1 {}: {message}", category.name());
                return 2;
            }
        }
    }
    let interrupt = interrupt_on_stop(Some(
        "interrupted: stopping the current case and starting no other",
    ));
    let record = sweep
        .supervise(&interrupt, |unit, n| {
            let sweep = &sweep;
            let interrupt = &interrupt;
            async move { sweep.attempt(&unit, n, interrupt).await }
        })
        .await;
    let code = print_summary(&sweep, &record);
    match sweep.historical(&record) {
        Err(reason) => {
            println!("history: not published: {reason}");
            code
        }
        Ok(short) => match sweep.publish(&record, &short) {
            Ok(directory) => {
                println!(
                    "history: {} (commit it on benchmark-records)",
                    directory.display()
                );
                code
            }
            Err(error) => {
                eprintln!(
                    "INVALID: the sweep could not enter history: {error}; its records stay under {}",
                    sweep.directory.display()
                );
                2
            }
        },
    }
}

/// Prints the sweep's summary table, rendered from the saved files as
/// `capacity report` renders them, saves the same table as
/// [`SUMMARY_FILE`] beside the sweep record, and returns the sweep's exit
/// code: 2 when the table cannot be saved, since a sweep without its
/// summary file is incomplete.
pub fn print_summary(sweep: &Sweep, record: &SweepRecord) -> u8 {
    let path = sweep.directory.join(SWEEP_FILE);
    let table = match summary::report(&path) {
        Ok(Some(table)) => table,
        Ok(None) | Err(_) => summary::render_sweep(record, &path.display().to_string(), &|name| {
            summary::read_case(&sweep.directory.join(name))
        }),
    };
    println!("{table}");
    let summary_path = sweep.directory.join(SUMMARY_FILE);
    if let Err(error) = std::fs::write(&summary_path, format!("{table}\n")) {
        eprintln!(
            "INVALID: the sweep could not save its summary: {}: {error}",
            summary_path.display()
        );
        return 2;
    }
    println!("summary: {}", summary_path.display());
    record.exit_code()
}

/// A token cancelled when this process is asked to stop, by Ctrl-C (SIGINT)
/// or SIGTERM, printing `notice` first when given.
///
/// Both signals take the same path, so a terminated sweep still stops its
/// case and confirms its cleanup (PostgreSQL and the storage root) instead
/// of exiting with the case's data on disk. Only SIGKILL skips cleanup.
fn interrupt_on_stop(notice: Option<&'static str>) -> CancellationToken {
    let interrupt = CancellationToken::new();
    let interrupted = interrupt.clone();
    tokio::spawn(async move {
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut terminate) => {
                    terminate.recv().await;
                }
                Err(error) => {
                    tracing::warn!(%error, "SIGTERM cannot be watched; only Ctrl-C interrupts");
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            Ok(()) = tokio::signal::ctrl_c() => {}
            () = terminate => {}
        }
        if let Some(notice) = notice {
            eprintln!("{notice}");
        }
        interrupted.cancel();
    });
    interrupt
}

#[cfg(test)]
pub mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chrono::Utc;
    use tokio_util::sync::CancellationToken;
    use wyrd_capacity::experiment::{Allowances, Lifecycle, Record, Verdict};
    use wyrd_capacity::profile::ProfileMode;

    use super::Sweep;
    use crate::cases::{Case, Category, Clock, Request, resolve};
    use crate::summary::{self, CASE_PROTOCOL, CaseRecord, CaseStatus, Cleanup, PROTOCOL_VERSION};

    /// A sweep of `rest` for `category` under a temporary root.
    fn sweep(category: Category, rest: &[&str], root: &std::path::Path) -> Sweep {
        let line: Vec<String> = std::iter::once("capacity")
            .chain(rest.iter().copied())
            .map(str::to_owned)
            .collect();
        let Ok(Request::Sweep(selection)) = resolve(category, &line) else {
            panic!("a sweep");
        };
        Sweep::new(selection, &line, root, true)
    }

    /// A case record of `case` with `verdict`, `reasons` and whether its
    /// cleanup was confirmed, and no engine record.
    fn attempted(case: &Case, verdict: Verdict, reasons: &[&str], confirmed: bool) -> CaseRecord {
        CaseRecord {
            protocol: CASE_PROTOCOL.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            category: case.category.name().to_owned(),
            family: case.family.to_owned(),
            case: case.id.to_owned(),
            selector: case.selector(),
            mode: summary::SweepMode::Smoke,
            profile: None,
            started_at: Utc::now(),
            record: None,
            timings: std::collections::BTreeMap::new(),
            cleanup: Cleanup {
                project: "p".to_owned(),
                confirmed,
                ..Cleanup::default()
            },
            verdict,
            reasons: reasons.iter().map(|reason| (*reason).to_owned()).collect(),
        }
    }

    /// An invalid case whose cleanup is confirmed lets the next case start;
    /// one whose cleanup is not confirmed stops the sweep and records every
    /// later case NOT RUN with the reason, without launching it.
    #[tokio::test]
    async fn unconfirmed_cleanup_stops_later_launches() {
        let root = tempfile::tempdir().expect("root");
        let sweep = sweep(
            Category::BifrostWrites,
            &[
                "--cases",
                "otlp-logs-c1,otlp-logs-c64,native-write-c1,native-write-c64",
            ],
            root.path(),
        );
        let launched = Arc::new(Mutex::new(Vec::new()));
        let record = sweep
            .supervise(&CancellationToken::new(), |unit, n| {
                let launched = Arc::clone(&launched);
                async move {
                    let case = unit[0];
                    launched.lock().expect("launched").push(case.id);
                    vec![match n {
                        1 => attempted(&case, Verdict::Invalid, &["setup failed"], true),
                        2 => attempted(&case, Verdict::Invalid, &["teardown hung"], false),
                        _ => attempted(&case, Verdict::Valid, &[], true),
                    }]
                }
            })
            .await;
        assert_eq!(
            *launched.lock().expect("launched"),
            ["otlp-logs-c1", "otlp-logs-c64"]
        );
        let statuses: Vec<CaseStatus> = record.cases.iter().map(|entry| entry.status).collect();
        assert_eq!(
            statuses,
            [
                CaseStatus::Invalid,
                CaseStatus::Invalid,
                CaseStatus::NotRun,
                CaseStatus::NotRun
            ]
        );
        assert_eq!(record.cases[0].reasons, ["setup failed"]);
        assert!(
            record.cases[2].reasons[0]
                .contains("cleanup of `otlp-logs-c64` could not be confirmed")
        );
        assert!(record.cases[2].record.is_none());
        assert_eq!(
            record.cases[1].record.as_deref(),
            Some("02-writes-parquet-otlp-logs-c64.json")
        );
        assert_eq!(record.exit_code(), 2);
        let saved =
            std::fs::read_to_string(sweep.directory.join(summary::SWEEP_FILE)).expect("saved");
        assert!(
            matches!(summary::parse(&saved), Ok(Some(summary::Saved::Sweep(saved))) if saved == record)
        );
        let table = summary::report(&sweep.directory.join(summary::SWEEP_FILE))
            .expect("reads")
            .expect("a protocol record");
        assert!(table.contains("| native-write-c1 | NOT RUN: not started: cleanup of `otlp-logs-c64` could not be confirmed within its teardown allowance | — | — | — | — | — | unavailable |"), "{table}");
        assert!(table.contains("| otlp-logs-c1 | INVALID: setup failed | — | — | — | — | — | 01-writes-parquet-otlp-logs-c1.json |"), "{table}");
    }

    /// An engine case runs its process without the PostgreSQL wrapper and
    /// never asks Docker for anything; a mixed case runs under the wrapper
    /// and is given its sweep's queue reference.
    ///
    /// # Panics
    ///
    /// Panics when an engine case starts or checks for a PostgreSQL project,
    /// or the mixed case is not told its reference.
    #[test]
    fn engine_cases_run_without_postgres() {
        let root = tempfile::tempdir().expect("root");
        let solo = paused(crate::tests::case_record(
            Category::Verification,
            super::SOLO,
            None,
            crate::tests::case_script("verifications", 30_000.0, 0.0, 300_000),
        ));
        let store = crate::verification::reference::tests::store(root.path(), &solo);
        store.observe(&solo, "solo.json").expect("eligible");
        let mut sweep = sweep(
            Category::Verification,
            &["--cases", "engine-verify-c1,mixed-verify-assert-r3000"],
            root.path(),
        );
        let logged = |name: &str| format!("echo \"$@\" >> '{}'", root.path().join(name).display());
        sweep.program = root.path().join("program");
        script(&sweep.program, &logged("ran"));
        script(&root.path().join(super::POSTGRES), &logged("wrapped"));
        sweep.docker = root.path().join("docker-stub");
        script(&sweep.docker, &logged("docker"));
        let reference = format!("{} {}", super::REFERENCE_FLAG, store.path().display());
        sweep.reference = Some(store);
        let cases = sweep.cases.clone();
        let read = |name: &str| std::fs::read_to_string(root.path().join(name)).unwrap_or_default();

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let attempt =
            |unit: &[Case], n| runtime.block_on(sweep.attempt(unit, n, &CancellationToken::new()));

        let engine = attempt(&cases[..1], 1);
        assert!(read("ran").starts_with("case verification engine-verify/engine-verify-c1 "));
        assert_eq!((read("wrapped"), read("docker")), Default::default());
        assert!(engine[0].cleanup.confirmed, "{:?}", engine[0].cleanup);
        assert!(summary::render_case(&engine[0]).contains("Ownership: no PostgreSQL,"));

        attempt(&cases[1..], 2);
        assert_eq!(read("ran").lines().count(), 1);
        assert!(read("wrapped").contains(&reference), "{}", read("wrapped"));
        assert!(read("docker").contains("wyrd-l1-"), "{}", read("docker"));
    }

    /// Every spelling of `--profile`, with the mode it asks for.
    pub const PROFILES: [(&[&str], Option<ProfileMode>); 5] = [
        (&[], None),
        (&["--profile", "cpu"], Some(ProfileMode::Cpu)),
        (&["--profile", "heap"], Some(ProfileMode::Heap)),
        (&["--profile", "both"], Some(ProfileMode::Both)),
        (&["--profile"], Some(ProfileMode::Both)),
    ];

    /// The engine plan's arguments that a case process of `selector` given
    /// `profile` builds.
    pub fn planned(category: Category, selector: &str, profile: &[&str]) -> Vec<String> {
        let case = category.case(selector).expect("registered");
        let given: Vec<String> = ["capacity", "--clock", "full"]
            .iter()
            .chain(profile)
            .map(|argument| (*argument).to_owned())
            .collect();
        let mode = crate::levels::profile(&given).expect("a mode");
        let flags = super::forwarded(category, &given, mode).expect("forwarded");
        Case::plan_arguments(&[case], &flags)
    }

    /// Runs `git` in `root` as a throwaway identity, without this user's
    /// signing or hooks, and returns what it printed.
    fn git(root: &std::path::Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(arguments)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    }

    /// Full records of every `--soak` Verification case, each measured
    /// clean from one `dist` build of `commit` on `host`, with latencies
    /// spread over as many histogram buckets as 90,000 calls fill, and the
    /// mixed one offered half the rate a confirmed reference of that host
    /// and build fixed.
    async fn soak_records(host: &str, commit: &str) -> Vec<CaseRecord> {
        let nanos: Vec<u64> = (0..90_000).map(|call| 200_000 + call * 220).collect();
        let latencies = wyrd_benchmark::Distribution::of_durations(&nanos).expect("durations");
        let mut records = Vec::new();
        for case in Category::Verification.sweep(true) {
            let latencies = latencies.clone();
            let mut record = crate::tests::case_record(
                Category::Verification,
                case.id,
                None,
                Box::new(move |_, _, repetition| {
                    for (work, count) in [
                        ("executions", 96_000.0),
                        ("verifications", 90_000.0),
                        ("queued_verifications", 15_000.0),
                    ] {
                        if repetition.metrics.contains_key(work) {
                            let count = wyrd_capacity::experiment::Reading::exact(count);
                            repetition.set(work, count);
                        }
                    }
                    if repetition.metrics.contains_key("queued_seconds") {
                        let seconds = wyrd_capacity::experiment::Reading::exact(repetition.seconds);
                        repetition.set("queued_seconds", seconds);
                    }
                    let ids: Vec<String> = repetition.metrics.keys().cloned().collect();
                    for (q, suffix) in [
                        (0.99, "_p99_ms"),
                        (0.99, "_p99_us"),
                        (0.95, "_p95_ms"),
                        (0.5, "_p50_ms"),
                    ] {
                        for id in ids.iter().filter(|id| id.ends_with(suffix)) {
                            repetition.set(
                                id,
                                wyrd_capacity::experiment::Reading::quantile(&latencies, q, 1e6),
                            );
                        }
                    }
                    if repetition.metrics.contains_key("queued_lateness_p99_ms") {
                        let prompt =
                            wyrd_capacity::experiment::Reading::quantile(&latencies, 0.99, 1e7);
                        repetition.set("queued_lateness_p99_ms", prompt);
                    }
                }),
            )
            .await;
            assert_eq!(
                record.verdict,
                Verdict::Valid,
                "{}: {:?}",
                case.id,
                record.reasons
            );
            let engine = record.record.as_mut().expect("a record");
            engine.dirty = false;
            commit.clone_into(&mut engine.commit);
            engine.build["profile"] = "dist".into();
            engine.host.os = "linux".to_owned();
            engine.host.fingerprint = host.to_owned();
            records.push(record);
        }
        let solo = records.iter().find(|record| record.case == super::SOLO);
        let reference =
            crate::verification::reference::tests::confirmed(solo.expect("the solo case"));
        let mixed = records
            .iter_mut()
            .find(|record| record.case == super::MIXED);
        let engine = mixed.and_then(|mixed| mixed.record.as_mut());
        let engine = engine.expect("the mixed case's record");
        engine.steps[0]
            .params
            .insert("submit_rate".to_owned(), reference.submit_rate().into());
        engine
            .controls
            .values
            .insert("queue_reference".to_owned(), reference.control());
        records
    }

    /// Verification history takes only a sweep measured on the Linux host its
    /// own commit designates, never one the working tree names, whose mixed
    /// case carries every run that confirmed its queued rate;
    /// every file of a full one fits the history limit and renders the same
    /// table from there, and a comparison leaves a provisional mixed case out. A mixed case without any reference is UNMEASURED,
    /// never launched, and keeps its sweep local.
    ///
    /// # Panics
    ///
    /// Panics when unqualified evidence enters history, a record outgrows
    /// it, or an unreferenced mixed case is launched.
    #[tokio::test(start_paused = true)]
    async fn verification_history_needs_the_designated_host_and_a_confirmed_reference() {
        const DESIGNATED: &str = "designated host, 16 CPU / 64 GiB, linux";
        let root = tempfile::tempdir().expect("root");
        git(root.path(), &["init", "--quiet"]);
        let commit = || {
            git(
                root.path(),
                &["commit", "--quiet", "--allow-empty", "--message", "one"],
            );
            git(root.path(), &["rev-parse", "HEAD"])
        };
        let designate = |host: &str| {
            let file = root.path().join(super::HOST_FILE);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("directory");
            std::fs::write(file, format!("{host}\n")).expect("designated");
        };
        let undesignated = commit();
        designate("another host, 16 CPU / 64 GiB, linux");
        git(root.path(), &["add", super::HOST_FILE]);
        let elsewhere = commit();
        designate(DESIGNATED);
        git(root.path(), &["add", super::HOST_FILE]);
        let here = commit();
        let records = soak_records(DESIGNATED, &here).await;
        let solo = records
            .iter()
            .find(|record| record.case == super::SOLO)
            .expect("the solo case");
        let mut sweep = sweep(Category::Verification, &["--soak"], root.path());
        sweep.mode = summary::SweepMode::Standard;
        let launch = |unit: Vec<Case>, _| {
            let record = records.iter().find(|record| record.case == unit[0].id);
            std::future::ready(vec![record.expect("measured").clone()])
        };

        let unreferenced = sweep.supervise(&CancellationToken::new(), launch).await;
        let mixed = unreferenced
            .cases
            .iter()
            .find(|entry| entry.case == super::MIXED)
            .expect("an entry");
        assert_eq!(
            (mixed.status, &mixed.record),
            (CaseStatus::Unmeasured, &None)
        );
        assert!(sweep.historical(&unreferenced).is_err());
        let table = summary::report(&sweep.directory.join(summary::SWEEP_FILE))
            .expect("reads")
            .expect("a sweep");
        assert!(
            table.contains("| mixed-verify-assert-r3000 | UNMEASURED"),
            "{table}"
        );

        // The solo case of this very sweep makes its mixed load known.
        let mut sweep = Sweep {
            stamp: "second".to_owned(),
            directory: root.path().join("second"),
            ..sweep
        };
        std::fs::create_dir_all(&sweep.directory).expect("directory");
        sweep.reference = Some(crate::verification::reference::tests::store(
            root.path(),
            solo,
        ));
        let swept = sweep.supervise(&CancellationToken::new(), launch).await;
        assert_eq!(swept.exit_code(), 0);
        assert_eq!(super::print_summary(&sweep, &swept), 0);
        let refused = |sweep: &Sweep| sweep.historical(&swept).expect_err("refused");
        let measured_from = |commit: &str| {
            for name in swept.cases.iter().filter_map(|entry| entry.record.as_ref()) {
                let file = sweep.directory.join(name);
                let bytes = std::fs::read(&file).expect("saved");
                let mut case: CaseRecord = serde_json::from_slice(&bytes).expect("a case");
                commit.clone_into(&mut case.record.as_mut().expect("a record").commit);
                std::fs::write(&file, serde_json::to_vec_pretty(&case).expect("json"))
                    .expect("changed");
            }
        };
        // The working tree designates this host all along.
        for (commit, why) in [
            (undesignated.as_str(), "no designated host"),
            (&elsewhere, "not the designated Linux host"),
            ("unknown", "no measured commit"),
            ("0123456789abcdef", "no designated host"),
        ] {
            measured_from(commit);
            let said = refused(&sweep);
            assert!(said.contains(why), "{commit}: {said}");
        }
        measured_from(&here);
        designate("another host, 16 CPU / 64 GiB, linux");
        assert_eq!(sweep.historical(&swept).as_deref(), Ok(&here[..9]));

        let name = swept
            .cases
            .iter()
            .find(|entry| entry.case == super::MIXED)
            .and_then(|entry| entry.record.clone())
            .expect("a mixed record");
        let file = sweep.directory.join(name);
        let saved = std::fs::read(&file).expect("saved");
        let original: serde_json::Value = serde_json::from_slice(&saved).expect("json");
        let runs = "/record/controls/values/queue_reference/reference";
        let source = original.pointer(&format!("{runs}/source")).expect("source");
        let (none, source) = (serde_json::Value::Null, source.clone());
        let another = "another host, build profile, clock or workload";
        let solo_steps = serde_json::json!(solo.record.as_ref().expect("a record").steps);
        let unmeasured = "does not hold the measured step";
        for (pointer, value, why) in [
            ("/record/host/os", "macos".into(), "designated Linux host"),
            ("/record/steps", serde_json::json!([]), unmeasured),
            ("/record/steps", solo_steps, unmeasured),
            ("/record/steps/0/id", super::SOLO.into(), unmeasured),
            (
                "/record/steps/0/repetitions",
                serde_json::json!([]),
                unmeasured,
            ),
            (
                "/record/controls/values/queue_reference",
                none.clone(),
                "no complete",
            ),
            (runs, none.clone(), "no complete"),
            (
                &format!("{runs}/source/commit"),
                none.clone(),
                "no complete",
            ),
            (
                &format!("{runs}/confirmed"),
                none.clone(),
                "no independent repeat",
            ),
            (&format!("{runs}/key/host/2"), "elsewhere".into(), another),
            (&format!("{runs}/key/profile"), "release".into(), another),
            (&format!("{runs}/key/clock"), "fast".into(), another),
            (
                &format!("{runs}/key/workload/workload_version"),
                "assert-0".into(),
                another,
            ),
            (&format!("{runs}/source/commit"), "".into(), "no source"),
            (&format!("{runs}/source/record"), "".into(), "no source"),
            (
                &format!("{runs}/source/build/profile"),
                none.clone(),
                "no source",
            ),
            (&format!("{runs}/source/dirty"), true.into(), "dirty tree"),
            (
                &format!("{runs}/variation/1/dirty"),
                true.into(),
                "dirty tree",
            ),
            (
                &format!("{runs}/confirmed/repeat/seconds"),
                0.0.into(),
                "no work",
            ),
            (
                &format!("{runs}/variation/1"),
                source.clone(),
                "do not confirm",
            ),
            (
                &format!("{runs}/variation"),
                serde_json::json!([]),
                "do not confirm",
            ),
            (
                &format!("{runs}/confirmed/repeat"),
                source,
                "do not confirm",
            ),
            (
                &format!("{runs}/confirmed/repeat/completions"),
                9_000.0.into(),
                "do not confirm",
            ),
            (
                &format!("{runs}/confirmed/repeat/build"),
                serde_json::json!({ "profile": "dist", "server": "rebuilt" }),
                "do not confirm",
            ),
            (
                &format!("{runs}/confirmed/tolerance"),
                0.5.into(),
                "do not confirm",
            ),
            (
                "/record/steps/0/params/submit_rate",
                400.0.into(),
                "half the rate",
            ),
            (
                "/record/controls/values/queue_reference/submit_rate",
                400.0.into(),
                "half the rate",
            ),
            (
                "/record/controls/values/queue_reference/solo_rate",
                none.clone(),
                "half the rate",
            ),
            (
                "/record/controls/values/queue_reference/status",
                "provisional".into(),
                "half the rate",
            ),
        ] {
            let mut other = original.clone();
            *other.pointer_mut(pointer).expect(pointer) = value;
            std::fs::write(&file, serde_json::to_vec(&other).expect("json")).expect("changed");
            let said = refused(&sweep);
            assert!(said.contains(why), "{pointer}: {said}");
        }
        std::fs::write(&file, &saved).expect("restored");

        let published = sweep.publish(&swept, &here[..9]).expect("every file fits");
        let rendered = |directory: &std::path::Path| {
            summary::report(&directory.join(summary::SWEEP_FILE))
                .expect("reads")
                .expect("a sweep")
                .replace(&directory.display().to_string(), "")
        };
        assert_eq!(rendered(&published), rendered(&sweep.directory));

        let compared = || {
            let [before, after] =
                [&published, &sweep.directory].map(|at| at.join(summary::SWEEP_FILE));
            summary::compare(&before, &after)
                .expect("comparable")
                .expect("two sweeps")
        };
        assert!(!compared().contains("Not compared"), "{}", compared());
        let mut provisional: serde_json::Value = serde_json::from_slice(&saved).expect("json");
        provisional["record"]["controls"]["values"]["queue_reference"]["status"] =
            "provisional".into();
        std::fs::write(&file, serde_json::to_vec(&provisional).expect("json")).expect("changed");
        assert!(
            compared().contains("\nNot compared: mixed-verify-assert-r3000: "),
            "{}",
            compared()
        );
        let table = rendered(&published);
        for line in [
            "| engine-verify-c64 | VALID | 3200.0 executions/s | 0.156 ms/execution | n/a: no server |",
            "| mixed-verify-assert-r3000 | VALID | 3000.0 verifications/s | 0.167 ms/verification (both streams) |",
            "- engine-scaling: 0.062 (Q64 / (16 × Q1))",
            "- mixed-verify-assert-r3000: queued stream 500.0 verifications/s of 500.0 verifications/s offered, on a confirmed reference;",
        ] {
            assert!(table.contains(line), "{line} in {table}");
        }
    }

    /// The engine record a Bifrost write case process keeps: 240 s of
    /// setup, 30 s of warmup, 90 s measured, `drain` seconds of drain and
    /// capture, `teardown` seconds stopping its processes, and no owned
    /// process still running.
    fn engine_record(drain: f64, teardown: f64) -> Record {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime");
        let case = runtime.block_on(crate::tests::case_record(
            Category::BifrostWrites,
            "native-write-c1",
            None,
            crate::tests::case_script("rows", 30_000.0, 0.0, 300_000),
        ));
        assert_eq!(case.verdict, Verdict::Valid, "{:?}", case.reasons);
        let mut record = case.record.expect("an engine record");
        let lifecycle = record.lifecycle.as_mut().expect("a lifecycle");
        lifecycle.allowances = Allowances::L1;
        lifecycle.setup_seconds = 240.0;
        lifecycle.warmup_seconds = 30.0;
        lifecycle.measurement_seconds = 90.0;
        lifecycle.drain_seconds = drain;
        lifecycle.teardown_seconds = teardown;
        lifecycle.owned.clear();
        record
    }

    /// Writes an executable `sh` script of `body` at `path`.
    fn script(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("executable");
    }

    /// A smoke sweep of `cases` under `root` whose PostgreSQL wrapper runs
    /// `wrapper` with `$record` and `$artifacts` naming the case's engine
    /// record and artifacts, and whose Docker client runs `docker`. Both
    /// may `gate NAME` to wait until a [`stepped`] test opens that gate,
    /// `passed NAME` to tell it they passed, and the wrapper may
    /// `announce SECOND` to announce the case's teardown as its runner does.
    fn faked(root: &std::path::Path, cases: &str, wrapper: &str, docker: &str) -> Sweep {
        let gates = root.join("gates");
        std::fs::create_dir_all(&gates).expect("gates");
        let helpers = format!(
            "gates='{}'\n\
             gate() {{ until [ -e \"$gates/$1\" ]; do sleep 0.01; done; }}\n\
             passed() {{ touch \"$gates/$1.passed\"; }}\n\
             announce() {{ echo \"$1\" > \"$artifacts/{teardown}.partial\" && mv \"$artifacts/{teardown}.partial\" \"$artifacts/{teardown}\"; }}\n",
            gates.display(),
            teardown = Lifecycle::TEARDOWN_FILE,
        );
        script(
            &root.join(super::POSTGRES),
            &format!(
                "{helpers}while [ $# -gt 0 ]; do case \"$1\" in --record) record=$2;; --artifacts) artifacts=$2;; esac; shift; done\n{wrapper}"
            ),
        );
        let docker_path = root.join("docker");
        script(&docker_path, &format!("{helpers}{docker}"));
        let mut sweep = sweep(Category::BifrostReads, &["--cases", cases], root);
        sweep.docker = docker_path;
        sweep
    }

    /// Runs `sweep` through its real case attempts, returning the sweep
    /// record and how many cases were launched.
    async fn attempted_sweep(sweep: &Sweep) -> (summary::SweepRecord, usize) {
        let interrupt = CancellationToken::new();
        let launched = Arc::new(Mutex::new(0));
        let record = sweep
            .supervise(&interrupt, |unit, n| {
                *launched.lock().expect("launched") += 1;
                let interrupt = &interrupt;
                async move { sweep.attempt(&unit, n, interrupt).await }
            })
            .await;
        let launched = *launched.lock().expect("launched");
        (record, launched)
    }

    /// Runs `sweep`'s real case attempts under `root` on the paused clock,
    /// held still while its processes and Docker calls run, so only
    /// `steps` move it: each moves the clock to its case second in poll
    /// advances, then, unless its gate is empty, opens that gate and waits
    /// until the fake wrapper or Docker client passed it. Returns the sweep
    /// record, how many cases launched and the case second the sweep
    /// returned at.
    async fn stepped(
        sweep: &Sweep,
        root: &std::path::Path,
        steps: &[(f64, &str)],
    ) -> (summary::SweepRecord, usize, f64) {
        let started = tokio::time::Instant::now();
        let (release, held) = std::sync::mpsc::channel::<()>();
        // While a blocking task runs, the paused clock never advances itself.
        let hold = tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(60)));
        let gates = root.join("gates");
        let drive = async {
            for &(second, gate) in steps {
                let at = started + Duration::from_secs_f64(second);
                while tokio::time::Instant::now() < at {
                    tokio::time::advance(super::POLL.min(at - tokio::time::Instant::now())).await;
                }
                if gate.is_empty() {
                    continue;
                }
                std::fs::write(gates.join(gate), "").expect("gate");
                let passed = gates.join(format!("{gate}.passed"));
                tokio::task::spawn_blocking(move || {
                    let waiting = std::time::Instant::now();
                    while !passed.exists() {
                        assert!(
                            waiting.elapsed() < Duration::from_secs(10),
                            "nothing passed {}",
                            passed.display()
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })
                .await
                .expect("the gate wait");
            }
        };
        let ((record, launched, returned), ()) = tokio::join!(
            async {
                let (record, launched) = attempted_sweep(sweep).await;
                let returned = started.elapsed().as_secs_f64();
                drop(release);
                (record, launched, returned)
            },
            drive
        );
        let _ = hold.await;
        (record, launched, returned)
    }

    /// Runs `future` to completion on a fresh paused-clock runtime.
    fn paused<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime")
            .block_on(future)
    }

    /// The saved case record of the first case of a Parquet point sweep.
    fn first_case(sweep: &Sweep) -> CaseRecord {
        summary::read_case(&sweep.directory.join("01-parquet-point-c1.json")).expect("case record")
    }

    /// A case that announces teardown at 500 s, after 240 s of setup, 30 s
    /// of warmup, 90 s measured and 140 s of drain, is in allowed teardown
    /// past the 510 s cutoff although it has no record yet: its process stop
    /// keeps the record only at 520 s and its PostgreSQL wrapper is gone at
    /// 530 s, inside the 560 s deadline set at 500 s. The case completes at
    /// 530 s VALID, with cleanup confirmed and 30 s of teardown charged.
    #[test]
    fn an_announced_teardown_runs_past_the_cutoff_before_its_record() {
        let root = tempfile::tempdir().expect("root");
        let fixture = root.path().join("fixture.json");
        let record = engine_record(140.0, 20.0);
        std::fs::write(&fixture, serde_json::to_vec(&record).expect("json")).expect("fixture");
        let sweep = faked(
            root.path(),
            "parquet/point-c1",
            &format!(
                "gate teardown; announce 500; passed teardown\n\
                 gate record; cp '{}' \"$record\"; passed record\n\
                 gate exit; passed exit",
                fixture.display()
            ),
            // The ownership probe's last call passes `probe`, so the clock
            // moves past its 240 s allowance only once Docker has answered.
            "[ \"$1\" = network ] && passed probe; exit 0",
        );
        let (record, launched, returned) = paused(stepped(
            &sweep,
            root.path(),
            &[
                (0.0, "probe"),
                (500.0, "teardown"),
                (520.0, "record"),
                (530.0, "exit"),
            ],
        ));
        assert_eq!(launched, 1);
        assert_eq!(
            record.cases[0].status,
            CaseStatus::Valid,
            "{:?}",
            record.cases[0].reasons
        );
        assert!((returned - 530.0).abs() < 0.01, "{returned}");
        let case = first_case(&sweep);
        assert!(case.cleanup.confirmed);
        assert!(
            (case.cleanup.seconds - 30.0).abs() < 0.01,
            "{}",
            case.cleanup.seconds
        );
        let teardown = case
            .record
            .as_ref()
            .and_then(|record| record.lifecycle.as_ref())
            .expect("lifecycle")
            .teardown_seconds;
        assert!((teardown - 30.0).abs() < 0.01, "{teardown}");
    }

    /// A process stop that outlives its teardown is an overrun, never a
    /// reason to extend it: teardown announced at 500 s ends at 560 s, so
    /// the case still stopping then is stopped at 560 s, INVALID naming the
    /// deadline, its cleanup unconfirmed, and the next case is NOT RUN.
    #[test]
    fn a_stop_past_its_teardown_deadline_is_stopped_at_it() {
        let root = tempfile::tempdir().expect("root");
        let sweep = faked(
            root.path(),
            "parquet/point-c1,parquet/point-c64",
            "trap 'exit 0' TERM\n\
             gate teardown; announce 500; passed teardown\n\
             gate never",
            "exit 0",
        );
        let (record, launched, returned) = paused(stepped(
            &sweep,
            root.path(),
            &[(500.0, "teardown"), (560.0, "")],
        ));
        assert_eq!(launched, 1);
        assert!((returned - 560.0).abs() < 0.01, "{returned}");
        assert_eq!(
            record
                .cases
                .iter()
                .map(|entry| entry.status)
                .collect::<Vec<_>>(),
            [CaseStatus::Invalid, CaseStatus::NotRun]
        );
        let case = first_case(&sweep);
        assert!(!case.cleanup.confirmed);
        assert!(
            (case.cleanup.seconds - 60.0).abs() < 0.01,
            "{}",
            case.cleanup.seconds
        );
        for expected in [
            "teardown did not finish within its 60s allowance, from 500.0s to 560.0s",
            "kept no engine record",
            "cleanup was not confirmed within the 60s teardown allowance ending at 560.0s",
        ] {
            assert!(
                case.reasons.iter().any(|reason| reason.contains(expected)),
                "{expected}: {:?}",
                case.reasons
            );
        }
    }

    /// Teardown that expires cannot be confirmed later: announced at 490 s
    /// with the record kept at 500 s, the PostgreSQL wrapper still runs at
    /// the 550 s deadline, is stopped then and is gone at 555 s with nothing
    /// left. That later absence is kept as evidence but confirms nothing:
    /// the case is INVALID with cleanup unconfirmed at 550 s, and the next
    /// case is NOT RUN without being launched.
    #[test]
    fn an_expired_teardown_cannot_confirm_later_cleanup() {
        let root = tempfile::tempdir().expect("root");
        let fixture = root.path().join("fixture.json");
        let record = engine_record(130.0, 10.0);
        std::fs::write(&fixture, serde_json::to_vec(&record).expect("json")).expect("fixture");
        let sweep = faked(
            root.path(),
            "parquet/point-c1,parquet/point-c64",
            &format!(
                "trap 'gate exit; passed exit; exit 0' TERM\n\
                 gate teardown; announce 490; passed teardown\n\
                 gate record; cp '{}' \"$record\"; passed record\n\
                 gate never",
                fixture.display()
            ),
            "exit 0",
        );
        let (record, launched, returned) = paused(stepped(
            &sweep,
            root.path(),
            &[(490.0, "teardown"), (500.0, "record"), (555.0, "exit")],
        ));
        assert_eq!(launched, 1);
        assert!((returned - 555.0).abs() < 0.01, "{returned}");
        assert_eq!(
            record
                .cases
                .iter()
                .map(|entry| entry.status)
                .collect::<Vec<_>>(),
            [CaseStatus::Invalid, CaseStatus::NotRun]
        );
        assert!(
            record.cases[1].reasons[0].contains("could not be confirmed"),
            "{:?}",
            record.cases[1].reasons
        );
        let case = first_case(&sweep);
        assert!(!case.cleanup.confirmed);
        assert!(
            case.cleanup.surviving.is_empty(),
            "{:?}",
            case.cleanup.surviving
        );
        assert!(
            (case.cleanup.seconds - 65.0).abs() < 0.01,
            "{}",
            case.cleanup.seconds
        );
        for expected in [
            "teardown did not finish within its 60s allowance, from 490.0s to 550.0s",
            "cleanup was not confirmed within the 60s teardown allowance ending at 550.0s: it finished at 555.0s",
            "teardown took 65.0s, over its 60s allowance",
        ] {
            assert!(
                case.reasons.iter().any(|reason| reason.contains(expected)),
                "{expected}: {:?}",
                case.reasons
            );
        }
    }

    /// A case INVALID for a drain overrun whose cleanup is confirmed inside
    /// its teardown allowance still lets the next case start: both cases
    /// launch, both are INVALID, and both cleanups are confirmed.
    #[test]
    fn timely_cleanup_after_an_invalid_case_starts_the_next() {
        let root = tempfile::tempdir().expect("root");
        let fixture = root.path().join("fixture.json");
        let record = engine_record(160.0, 10.0);
        std::fs::write(&fixture, serde_json::to_vec(&record).expect("json")).expect("fixture");
        let sweep = faked(
            root.path(),
            "parquet/point-c1,parquet/point-c64",
            &format!("announce 0; cp '{}' \"$record\"", fixture.display()),
            "exit 0",
        );
        let (record, launched, _) = paused(stepped(&sweep, root.path(), &[]));
        assert_eq!(launched, 2);
        assert_eq!(
            record
                .cases
                .iter()
                .map(|entry| entry.status)
                .collect::<Vec<_>>(),
            [CaseStatus::Invalid, CaseStatus::Invalid]
        );
        let case = first_case(&sweep);
        assert!(case.cleanup.confirmed, "{:?}", case.reasons);
        assert!(
            case.reasons
                .iter()
                .any(|reason| reason.contains("drain and capture took 160.0s")),
            "{:?}",
            case.reasons
        );
    }

    /// The `production` cases run as one case process, yet each row stands
    /// alone: a query whose check failed is INVALID on its own row while
    /// the one before it stays VALID, and a load that failed before any
    /// window leaves every row NOT RUN.
    ///
    /// # Panics
    ///
    /// Panics when the unit launches more than once or a row takes another
    /// case's status.
    #[test]
    fn shared_cases_judge_their_own_rows() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime");
        let case = runtime.block_on(crate::tests::case_record(
            Category::BifrostReads,
            "production/point-c1",
            None,
            crate::tests::case_script("queries", 300.0, 0.0, 1_000_000),
        ));
        assert_eq!(case.verdict, Verdict::Valid, "{:?}", case.reasons);
        let mut record = case.record.expect("an engine record");
        let mut step = record.steps[0].clone();
        step.id = "point-c64".to_owned();
        record.steps.push(step);
        let lifecycle = record.lifecycle.as_mut().expect("a lifecycle");
        lifecycle.owned.clear();
        let windows: Vec<_> = lifecycle
            .windows
            .iter()
            .cloned()
            .map(|mut window| {
                window.step = "point-c64".to_owned();
                window
            })
            .collect();
        lifecycle.windows.extend(windows);
        let mut wrong =
            wyrd_capacity::experiment::Reason::new("answer.wrong", "window 2: wrong answer");
        wrong.step = Some("point-c64".to_owned());
        record.validity.reasons.push(wrong);
        let mut unloaded = record.clone();
        unloaded
            .lifecycle
            .as_mut()
            .expect("a lifecycle")
            .windows
            .clear();

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        for (engine, expected) in [
            (record, [CaseStatus::Valid, CaseStatus::Invalid]),
            (unloaded, [CaseStatus::NotRun, CaseStatus::NotRun]),
        ] {
            let root = tempfile::tempdir().expect("root");
            let fixture = root.path().join("fixture.json");
            std::fs::write(&fixture, serde_json::to_vec(&engine).expect("json")).expect("fixture");
            let sweep = faked(
                root.path(),
                "production/point-c1,production/point-c64",
                &format!("cp '{}' \"$record\"", fixture.display()),
                "exit 0",
            );
            let (swept, launched) = runtime.block_on(attempted_sweep(&sweep));
            assert_eq!(launched, 1, "one load serves the unit");
            assert_eq!(
                swept
                    .cases
                    .iter()
                    .map(|entry| entry.status)
                    .collect::<Vec<_>>(),
                expected,
                "{:?}",
                swept
                    .cases
                    .iter()
                    .map(|entry| &entry.reasons)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// A case's kept window snapshots (timing, scan, counter and gauge) go
    /// from its process's artifacts into the saved case record, so after the
    /// temporary artifacts are removed `capacity report` still lists every
    /// window series with its original labels and the measured persistence
    /// time, and regenerates the same sweep table.
    #[test]
    fn saved_cases_keep_window_snapshots_and_persistence_time() {
        use wyrd_capacity::experiment::{Role, TimingEvidence};
        wyrd_benchmark::install().expect("the benchmark recorder installs");
        let before = wyrd_benchmark::snapshot();
        wyrd_benchmark::record_timing(
            &tracing::Span::none(),
            "bifrost.ingest",
            "success",
            Duration::from_micros(700),
            None,
        );
        wyrd_benchmark::record_scan(&tracing::Span::none(), "success", Some(42), Some(4_096));
        metrics::counter!("l1_saved_counter_total", "lane" => "kept").increment(3);
        metrics::gauge!("l1_saved_gauge", "lane" => "kept").set(7.0);
        let after = wyrd_benchmark::snapshot();
        let evidence = vec![TimingEvidence {
            window: "measured".to_owned(),
            role: Role::Server,
            before,
            after,
            reconciliation: Vec::new(),
        }];
        let root = tempfile::tempdir().expect("root");
        let artifacts = root.path().join("artifacts");
        let mut record = engine_record(130.0, 10.0);
        record.artifacts.directory = Some(artifacts.display().to_string());
        let step = record.steps[0].id.clone();
        let kept = artifacts
            .join("timings")
            .join(&step)
            .join("repetition-1.json");
        std::fs::create_dir_all(kept.parent().expect("parent")).expect("timings");
        std::fs::write(&kept, serde_json::to_vec(&evidence).expect("json")).expect("kept");
        let fixture = root.path().join("fixture.json");
        std::fs::write(&fixture, serde_json::to_vec(&record).expect("json")).expect("fixture");
        let sweep = faked(
            root.path(),
            "parquet/point-c1",
            &format!("cp '{}' \"$record\"", fixture.display()),
            "exit 0",
        );
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (swept, _) = runtime.block_on(attempted_sweep(&sweep));
        assert_eq!(
            swept.cases[0].status,
            CaseStatus::Valid,
            "{:?}",
            swept.cases[0].reasons
        );
        let persisted = swept.cases[0]
            .persist_seconds
            .expect("measured persistence");
        let sweep_file = sweep.directory.join(summary::SWEEP_FILE);
        let table = summary::report(&sweep_file)
            .expect("reads")
            .expect("a sweep");
        let case_file = sweep.directory.join("01-parquet-point-c1.json");
        let local = summary::report(&case_file).expect("reads").expect("a case");
        assert!(
            local.contains("    - timing bifrost.ingest success case"),
            "the local report loads the diagnostics beside it: {local}"
        );
        std::fs::remove_dir_all(&artifacts).expect("artifacts removed");
        assert_eq!(
            summary::report(&sweep_file)
                .expect("reads")
                .expect("a sweep"),
            table,
            "the same sweep table"
        );
        let full = summary::report(&case_file).expect("reads").expect("a case");
        assert!(
            full.contains(&format!("| persist and report | {persisted:.1} | 20 |")),
            "{full}"
        );
        assert!(
            !full.contains("timing bifrost.ingest"),
            "no diagnostics left: {full}"
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&case_file).expect("case file")).expect("json");
        assert!(
            saved.get("timings").is_none(),
            "the case record carries no snapshots"
        );

        // An older case record embedding its snapshots still renders them.
        let mut older = saved;
        older["timings"] = serde_json::json!({ step.clone(): [evidence.clone()] });
        std::fs::write(&case_file, serde_json::to_vec(&older).expect("json")).expect("older");
        let full = summary::report(&case_file).expect("reads").expect("a case");
        for line in [
            "  - repetition 1 server measured window (nearest-rank bucket bounds):",
            "    - timing bifrost.ingest success case",
            "    - scan success case",
            "l1_saved_counter_total{lane=kept}",
            "l1_saved_gauge{lane=kept}",
        ] {
            assert!(full.contains(line), "{line} in {full}");
        }
        let read = summary::read_case(&case_file).expect("case record");
        assert_eq!(
            read.record.as_ref().expect("record").steps[0].repetitions[0].timings,
            evidence
        );
    }

    /// A sweep saves its printed table as `summary.md`; a clean, standard,
    /// routine, all-VALID sweep publishes that summary, its sweep and
    /// case records, without artifact directories or diagnostics, under
    /// `benchmarks/history/l1/<category>/<stamp>-<sha9>/`, once; a sweep
    /// chosen by `--cases`, diagnostic, on the fast clock, with an INVALID case or
    /// measured dirty or from any build but `dist` never does; and a file
    /// over the 1 MiB limit leaves history unchanged.
    #[test]
    fn eligible_sweeps_publish_compact_records_to_history() {
        let root = tempfile::tempdir().expect("root");
        let mut record = engine_record(130.0, 10.0);
        record.dirty = false;
        record.commit = "0123456789abcdef".to_owned();
        record.build["profile"] = serde_json::json!("dist");
        let fixture = root.path().join("fixture.json");
        std::fs::write(&fixture, serde_json::to_vec(&record).expect("json")).expect("fixture");
        let mut sweep = faked(
            root.path(),
            "parquet/point-c1",
            &format!("cp '{}' \"$record\"", fixture.display()),
            "exit 0",
        );
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (swept, _) = runtime.block_on(attempted_sweep(&sweep));
        assert_eq!(super::print_summary(&sweep, &swept), 0);
        assert_eq!(
            std::fs::read_to_string(sweep.directory.join(summary::SUMMARY_FILE))
                .expect("summary saved"),
            format!(
                "{}\n",
                summary::report(&sweep.directory.join(summary::SWEEP_FILE))
                    .expect("reads")
                    .expect("a sweep")
            )
        );
        assert_eq!(
            swept.cases[0].status,
            CaseStatus::Valid,
            "{:?}",
            swept.cases[0].reasons
        );
        assert!(
            sweep.historical(&swept).is_err(),
            "a smoke sweep chosen by --cases stays local"
        );

        sweep.mode = summary::SweepMode::Standard;
        assert!(
            sweep
                .historical(&swept)
                .expect_err("explicit")
                .contains("--cases")
        );
        sweep.explicit = false;
        let short = sweep.historical(&swept).expect("eligible");
        assert_eq!(short, "012345678");
        let mut profiled = sweep.clone();
        profiled.mode = summary::SweepMode::Diagnostic;
        assert!(profiled.historical(&swept).is_err(), "profiled");
        let mut fast = sweep.clone();
        fast.clock = Clock::Fast;
        assert!(
            fast.historical(&swept)
                .expect_err("fast")
                .contains("fast clock")
        );
        let mut invalid = swept.clone();
        invalid.cases[0].status = CaseStatus::Invalid;
        assert!(sweep.historical(&invalid).is_err(), "INVALID");

        let case_file = sweep.directory.join("01-parquet-point-c1.json");
        let saved = std::fs::read(&case_file).expect("case file");
        let mut dirty: serde_json::Value = serde_json::from_slice(&saved).expect("json");
        dirty["record"]["dirty"] = serde_json::Value::Bool(true);
        std::fs::write(&case_file, serde_json::to_vec(&dirty).expect("json")).expect("dirty");
        assert!(
            sweep
                .historical(&swept)
                .expect_err("dirty")
                .contains("dirty")
        );
        for profile in [serde_json::json!("release"), serde_json::Value::Null] {
            let mut other: serde_json::Value = serde_json::from_slice(&saved).expect("json");
            other["record"]["build"]["profile"] = profile;
            std::fs::write(&case_file, serde_json::to_vec(&other).expect("json")).expect("other");
            let refused = sweep.historical(&swept).expect_err("not a dist build");
            assert!(refused.contains("not `dist`"), "{refused}");
        }
        std::fs::write(&case_file, &saved).expect("clean again");

        let history = root.path().join("benchmarks/history/l1/bifrost-reads");
        std::fs::File::create(&case_file)
            .and_then(|file| file.set_len(super::HISTORY_FILE_LIMIT + 1))
            .expect("oversized");
        assert!(
            sweep
                .publish(&swept, &short)
                .expect_err("oversized")
                .contains("file limit")
        );
        assert!(!history.exists(), "nothing published");
        std::fs::write(&case_file, &saved).expect("restored");

        let claimed = history.join(format!("{}-012345678", sweep.stamp));
        std::fs::create_dir_all(&claimed).expect("another publisher's empty directory");
        assert!(
            sweep
                .publish(&swept, &short)
                .expect_err("claimed")
                .contains("already exists")
        );
        assert_eq!(
            std::fs::read_dir(&claimed).expect("kept").count(),
            0,
            "never replaced"
        );
        std::fs::remove_dir(&claimed).expect("released");
        let published = sweep.publish(&swept, &short).expect("published");
        assert_eq!(
            published,
            history.join(format!("{}-012345678", sweep.stamp))
        );
        let mut names: Vec<String> = std::fs::read_dir(&published)
            .expect("published directory")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "01-parquet-point-c1.json",
                summary::SUMMARY_FILE,
                summary::SWEEP_FILE
            ]
        );
        assert_eq!(
            summary::report(&published.join(summary::SWEEP_FILE))
                .expect("reads")
                .expect("a sweep")
                .replace(&published.display().to_string(), ""),
            summary::report(&sweep.directory.join(summary::SWEEP_FILE))
                .expect("reads")
                .expect("a sweep")
                .replace(&sweep.directory.display().to_string(), ""),
            "history renders the same table"
        );
        assert!(
            sweep
                .publish(&swept, &short)
                .expect_err("once")
                .contains("already exists")
        );
    }

    /// A case process that never keeps a record and ignores TERM is
    /// stopped at the 510 s cutoff, which leaves teardown and persistence
    /// their allowances, and its stop, Docker removal and confirmation share
    /// one 60 s teardown allowance however long Docker hangs: the case is INVALID with its
    /// cleanup unconfirmed, the sweep is kept, and the next case is NOT RUN
    /// without being launched.
    #[tokio::test(start_paused = true)]
    async fn a_hung_case_is_stopped_at_its_cutoff_within_one_cleanup_allowance() {
        let root = tempfile::tempdir().expect("root");
        let sweep = faked(
            root.path(),
            "parquet/point-c1,parquet/point-c64",
            "trap '' TERM\nexec sleep 600",
            "exec sleep 600",
        );
        let started = tokio::time::Instant::now();
        let (record, launched) =
            tokio::time::timeout(Duration::from_secs(3_600), attempted_sweep(&sweep))
                .await
                .expect("the supervisor returns");
        let elapsed = started.elapsed().as_secs_f64();
        assert_eq!(launched, 1);
        assert!((510.0..=571.0).contains(&elapsed), "{elapsed}");
        let case = summary::read_case(&sweep.directory.join("01-parquet-point-c1.json"))
            .expect("case record");
        assert_eq!(case.verdict, Verdict::Invalid);
        assert!(!case.cleanup.confirmed);
        assert!(case.cleanup.seconds <= 60.5, "{}", case.cleanup.seconds);
        for expected in [
            "did not begin teardown within its 510s deadline",
            "kept no engine record",
            "cleanup was not confirmed",
        ] {
            assert!(
                case.reasons.iter().any(|reason| reason.contains(expected)),
                "{expected}: {:?}",
                case.reasons
            );
        }
        assert_eq!(
            record
                .cases
                .iter()
                .map(|entry| entry.status)
                .collect::<Vec<_>>(),
            [CaseStatus::Invalid, CaseStatus::NotRun]
        );
        assert!(sweep.directory.join(summary::SWEEP_FILE).exists());
    }

    /// Cleanup confirmation is bounded by what remains of the teardown
    /// allowance: with the wrapper gone at 559.5 s of a teardown that ends
    /// at 560 s, a Docker check that answers only after 2 s, or never
    /// answers, leaves cleanup unconfirmed, so the next case is NOT RUN and
    /// never launched.
    #[test]
    fn late_or_missing_cleanup_answers_stop_the_sweep() {
        for delay in ["2", "600"] {
            let root = tempfile::tempdir().expect("root");
            let fixture = root.path().join("fixture.json");
            let record = engine_record(140.0, 5.0);
            std::fs::write(&fixture, serde_json::to_vec(&record).expect("json")).expect("fixture");
            let sweep = faked(
                root.path(),
                "parquet/point-c1,parquet/point-c64",
                &format!(
                    "gate teardown; announce 500; cp '{}' \"$record\"; passed teardown\n\
                     gate exit; passed exit",
                    fixture.display()
                ),
                &format!("[ -e \"$gates/exit.passed\" ] && passed asked && sleep {delay}\nexit 0"),
            );
            let (record, launched, _) = paused(stepped(
                &sweep,
                root.path(),
                &[
                    (500.0, "teardown"),
                    (559.5, "exit"),
                    (559.5, "asked"),
                    (561.5, ""),
                ],
            ));
            assert_eq!(launched, 1, "delay {delay}");
            assert_eq!(
                record
                    .cases
                    .iter()
                    .map(|entry| entry.status)
                    .collect::<Vec<_>>(),
                [CaseStatus::Invalid, CaseStatus::NotRun],
                "delay {delay}"
            );
            let case = first_case(&sweep);
            assert!(!case.cleanup.confirmed, "delay {delay}");
            assert!(
                case.cleanup
                    .surviving
                    .iter()
                    .any(|item| item.contains("did not answer within its allowance")),
                "delay {delay}: {:?}",
                case.cleanup.surviving
            );
        }
    }

    /// An interrupt before a case starts records it and every later case
    /// NOT RUN.
    #[tokio::test]
    async fn an_interrupt_starts_no_further_case() {
        let root = tempfile::tempdir().expect("root");
        let sweep = sweep(Category::Gateway, &[], root.path());
        let interrupt = CancellationToken::new();
        interrupt.cancel();
        let record = sweep
            .supervise(&interrupt, |unit, _| async move {
                vec![attempted(&unit[0], Verdict::Valid, &[], true)]
            })
            .await;
        assert!(
            record
                .cases
                .iter()
                .all(|entry| entry.status == CaseStatus::NotRun)
        );
        assert_eq!(record.cases.len(), 5);
    }

    /// A record that cannot be kept is INVALID with no reference, and one
    /// kept after its persist allowance is INVALID with its reference: the
    /// case file, written VALID before that was known, is then reported
    /// INVALID for the overrun and refused by a comparison.
    #[test]
    fn persistence_failures_invalidate_the_row() {
        let case = Category::Gateway.sweep(false)[0];
        let valid = attempted(&case, Verdict::Valid, &[], true);
        let unsaved = summary::entry(&case, &valid, Err("disk full".to_owned()), 20);
        assert_eq!(unsaved.status, CaseStatus::Invalid);
        assert_eq!(unsaved.record, None);
        assert_eq!(unsaved.persist_seconds, None);
        assert_eq!(
            unsaved.reasons,
            ["the case record could not be kept: disk full"]
        );
        let late = summary::entry(
            &case,
            &valid,
            Ok(("01-overhead-x.json".to_owned(), 25.5)),
            20,
        );
        assert_eq!(late.status, CaseStatus::Invalid);
        assert_eq!(late.record.as_deref(), Some("01-overhead-x.json"));
        assert_eq!(late.persist_seconds, Some(25.5));
        assert_eq!(
            late.reasons,
            ["persisting the case record took 25.5s, over its 20s allowance"]
        );
        let kept = summary::entry(
            &case,
            &valid,
            Ok(("01-overhead-x.json".to_owned(), 0.1)),
            20,
        );
        assert_eq!(kept.status, CaseStatus::Valid);
        let root = tempfile::tempdir().expect("root");
        let sweep = sweep(Category::Gateway, &[], root.path());
        std::fs::create_dir_all(&sweep.directory).expect("directory");
        sweep.keep_case("01.json", &valid).expect("kept");
        let file = sweep.directory.join("01.json");
        let swept = |seconds: f64| {
            let entry = summary::entry(&case, &valid, Ok(("01.json".to_owned(), seconds)), 20);
            sweep
                .keep_sweep(&sweep.record(Utc::now(), vec![entry]))
                .expect("kept");
            summary::report(&file).expect("reads").expect("a case")
        };
        let report = swept(0.1);
        assert!(report.contains("\nVerdict: VALID\n"), "{report}");
        let report = swept(25.5);
        assert!(
            report.contains("\nVerdict: INVALID\n- persisting the case record took 25.5s, over its 20s allowance\n"),
            "{report}"
        );
        assert!(
            summary::compare(&file, &file)
                .expect_err("an INVALID case never compares")
                .contains("is INVALID")
        );
        assert!(
            sweep.keep_case("01.json", &valid).is_err(),
            "never overwritten"
        );
    }
}
