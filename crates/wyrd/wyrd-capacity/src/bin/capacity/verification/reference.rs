//! The queue reference: the one saved solo queued rate that fixes how fast
//! a mixed case submits, so every later build faces the same load.
//!
//! One file holds the reference of each matching host, build profile, clock
//! and workload ([`Key`]). The first eligible solo run becomes its source and
//! its rate never changes again. It starts provisional. Two further runs of
//! the unchanged build, neither the source nor the repeat they judge, fix how
//! far such runs vary; the next run of that build confirms the source when it
//! sustains the source's rate within that variation. A slower run joins no
//! tolerance, so it can never qualify itself or the next one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use wyrd_capacity::experiment::{Declaration, Level, Mode, Record, Verdict};

use crate::cases::Clock;
use crate::summary::{CaseRecord, SweepMode};

/// Where references are kept, under the repository root.
const DIRECTORY: &str = "target/benchmarks/queue-references";

/// The solo case a reference is measured by.
pub const SOLO: &str = "queued-verify-assert-d64";

/// The share of the solo rate a mixed case submits at.
const SHARE: f64 = 0.5;

/// The declared controls that are the solo case's workload: the fixture, its
/// version and the server limits it ran under.
const WORKLOAD: [&str; 3] = ["workload_version", "assert", "limits"];

/// What a reference is valid for. A run of any other key neither sets nor
/// confirms it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Key {
    /// The host: its OS, architecture and hardware fingerprint.
    host: [String; 3],
    /// The Cargo profile of the measured binaries.
    profile: Option<String>,
    /// The clock the solo case ran on.
    clock: Clock,
    /// Its [`WORKLOAD`] controls.
    workload: BTreeMap<String, Value>,
}

impl Key {
    /// The key of what `declaration` runs on `clock`.
    #[must_use]
    pub fn declared(declaration: &Declaration, clock: Clock) -> Self {
        Self::new(
            &declaration.host,
            &declaration.build,
            &declaration.controls,
            clock,
        )
    }

    /// The key of what `record` ran on `clock`.
    pub(super) fn recorded(record: &Record, clock: Clock) -> Self {
        Self::new(&record.host, &record.build, &record.controls.values, clock)
    }

    /// The key of `host`, `build` and `controls` on `clock`.
    fn new(
        host: &wyrd_capacity::experiment::HostRecord,
        build: &Value,
        controls: &BTreeMap<String, Value>,
        clock: Clock,
    ) -> Self {
        Self {
            host: [host.os.clone(), host.arch.clone(), host.fingerprint.clone()],
            profile: build["profile"].as_str().map(str::to_owned),
            clock,
            workload: WORKLOAD
                .iter()
                .filter_map(|name| {
                    controls
                        .get(*name)
                        .map(|value| ((*name).to_owned(), value.clone()))
                })
                .collect(),
        }
    }

    /// The file under `root` that keeps this key's reference.
    #[must_use]
    pub fn path(&self, root: &Path) -> PathBuf {
        let digest = Sha256::digest(json!(self).to_string().as_bytes());
        root.join(DIRECTORY)
            .join(format!("{}.json", hex::encode(&digest[..8])))
    }
}

/// One eligible solo run: its work, its time and the build that did it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Solo {
    /// The case record it was read from.
    pub record: String,
    /// When the case started, which identifies the run.
    pub started_at: DateTime<Utc>,
    /// The measured commit.
    pub commit: String,
    /// Whether the measured tree was dirty.
    pub dirty: bool,
    /// The record's build: settings and binary identities.
    pub build: Value,
    /// Unique durable completions credited in the measured windows.
    pub completions: f64,
    /// Those windows' summed seconds.
    pub seconds: f64,
}

impl Solo {
    /// The solo run `case`, kept as `name`, measured on `clock`.
    ///
    /// # Errors
    ///
    /// Returns why the case may not calibrate: another case, a diagnostic,
    /// profiled, smoke or INVALID one, or one without a full set of counted
    /// windows.
    fn of(case: &CaseRecord, name: &str) -> Result<Self, String> {
        if case.case != SOLO {
            return Err(format!("`{}` is not `{SOLO}`", case.selector));
        }
        if case.mode != SweepMode::Standard || case.profile.is_some() {
            return Err(format!("a {} run never calibrates", case.mode.label()));
        }
        let record = case.record.as_ref().ok_or("it kept no engine record")?;
        if record.mode != Mode::Full {
            return Err("a smoke run never calibrates".to_owned());
        }
        if case.verdict != Verdict::Valid || record.verdict != Verdict::Valid {
            return Err("it is INVALID".to_owned());
        }
        let windows = record
            .steps
            .iter()
            .find(|step| step.id == SOLO)
            .map(|step| step.repetitions.as_slice())
            .unwrap_or_default();
        if windows.len() != record.controls.timing.repetitions as usize {
            return Err(format!("it measured {} windows", windows.len()));
        }
        let completions = windows
            .iter()
            .map(|window| window.reading("verifications").value)
            .sum::<Option<f64>>()
            .filter(|completions| *completions > 0.0)
            .ok_or("a window counted no durable completions")?;
        let seconds: f64 = windows.iter().map(|window| window.seconds).sum();
        if seconds <= 0.0 {
            return Err("its windows have no measured seconds".to_owned());
        }
        Ok(Self {
            record: name.to_owned(),
            started_at: case.started_at,
            commit: record.commit.clone(),
            dirty: record.dirty,
            build: record.build.clone(),
            completions,
            seconds,
        })
    }

    /// Durable completions per second over every window together.
    fn rate(&self) -> f64 {
        self.completions / self.seconds
    }
}

/// What confirmed a reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Confirmation {
    /// The repeat that sustained the source's rate.
    pub repeat: Solo,
    /// The share below the source's rate it was allowed, from the two runs
    /// that fixed the variation.
    pub tolerance: f64,
}

/// One key's saved queue reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reference {
    /// What it is valid for.
    key: Key,
    /// The run whose rate it fixed.
    source: Solo,
    /// The first two later runs of the source's build, whose spread is the
    /// measured run-to-run variation.
    variation: Vec<Solo>,
    /// The repeat that confirmed it; provisional without one.
    confirmed: Option<Confirmation>,
}

impl Reference {
    /// A provisional reference for `key` with `source`'s rate.
    const fn new(key: Key, source: Solo) -> Self {
        Self {
            key,
            source,
            variation: Vec::new(),
            confirmed: None,
        }
    }

    /// Queued submissions per second a mixed case offers.
    #[must_use]
    pub fn submit_rate(&self) -> f64 {
        self.source.rate() * SHARE
    }

    /// The runs it rests on: source, variation, then the confirming repeat.
    fn runs(&self) -> impl Iterator<Item = &Solo> {
        std::iter::once(&self.source)
            .chain(&self.variation)
            .chain(self.confirmed.iter().map(|confirmed| &confirmed.repeat))
    }

    /// The `queue_reference` control a mixed record carries: the source run
    /// with its counted work, the rate it fixed, whether it is confirmed, and
    /// the whole `reference`, so the record proves its rate by itself
    /// ([`qualifies`]).
    #[must_use]
    pub fn control(&self) -> Value {
        json!({
            "status": if self.confirmed.is_some() { "confirmed" } else { "provisional" },
            "solo_rate": self.source.rate(),
            "submit_rate": self.submit_rate(),
            "completions": self.source.completions,
            "seconds": self.source.seconds,
            "source": self.source.record,
            "source_started_at": self.source.started_at,
            "source_commit": self.source.commit,
            "dirty": self.runs().any(|run| run.dirty),
            "reference": self,
        })
    }

    /// Takes a later eligible `solo` run into account and says what it
    /// changed. The rate never changes, whatever the run measured.
    fn observe(&mut self, solo: Solo) -> String {
        let known = std::iter::once(&self.source).chain(&self.variation);
        if self.confirmed.is_some() {
            return "the confirmed reference stays as it is".to_owned();
        }
        if known
            .into_iter()
            .any(|run| run.started_at == solo.started_at)
        {
            return "the run is already part of the reference".to_owned();
        }
        if solo.build != self.source.build {
            return "the build changed, so the run cannot confirm the reference".to_owned();
        }
        let [first, second] = &self.variation[..] else {
            self.variation.push(solo);
            return format!(
                "run {} of 2 that measure the run-to-run variation",
                self.variation.len()
            );
        };
        let (first, second) = (first.rate(), second.rate());
        let (low, high) = (first.min(second), first.max(second));
        let tolerance = (high - low) / high;
        let floor = self.source.rate() * (1.0 - tolerance);
        let rate = solo.rate();
        if rate < floor {
            return format!(
                "the repeat sustained {rate:.1} completions/s, under the {floor:.1} the measured variation allows"
            );
        }
        self.confirmed = Some(Confirmation {
            repeat: solo,
            tolerance,
        });
        format!("confirmed by {rate:.1} completions/s")
    }
}

/// Whether two rates are the same: equal but for the last digits a saved
/// record's JSON may round.
fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}

/// Checks that the mixed `record`, measured on `clock`, proves the queued
/// rate it offered: it carries the whole reference, of its own host, build
/// profile, clock and workload; each run of it names its record, a clean
/// commit, its build profile and its counted work; replaying those runs
/// confirms it again, by the same repeat within the same variation; and its
/// step submitted at half the source's rate, as its control says.
///
/// # Errors
///
/// Returns the first of these it does not prove.
pub fn qualifies(record: &Record, clock: Clock) -> Result<(), String> {
    let control = record
        .controls
        .values
        .get("queue_reference")
        .ok_or("names no queue reference")?;
    let reference: Reference = serde_json::from_value(control["reference"].clone())
        .map_err(|error| format!("carries no complete queue reference: {error}"))?;
    let Some(confirmed) = &reference.confirmed else {
        return Err("offered a queued rate no independent repeat confirmed".to_owned());
    };
    if reference.key != Key::recorded(record, clock) {
        return Err(
            "offered a queued rate of another host, build profile, clock or workload".to_owned(),
        );
    }
    for run in reference.runs() {
        let named = !run.record.is_empty()
            && !run.commit.is_empty()
            && run.build["profile"].as_str() == reference.key.profile.as_deref();
        if !named {
            return Err("offered a queued rate whose runs name no source and build".to_owned());
        }
        if run.dirty {
            return Err("offered a queued rate measured from a dirty tree".to_owned());
        }
        if !(run.rate().is_finite() && run.completions > 0.0 && run.seconds > 0.0) {
            return Err("offered a queued rate whose runs counted no work".to_owned());
        }
    }
    let mut replayed = Reference::new(reference.key.clone(), reference.source.clone());
    for run in reference.runs().skip(1) {
        replayed.observe(run.clone());
    }
    let again = replayed.variation == reference.variation
        && replayed.confirmed.is_some_and(|again| {
            again.repeat == confirmed.repeat && same(again.tolerance, confirmed.tolerance)
        });
    if !again {
        return Err("offered a queued rate its own runs do not confirm".to_owned());
    }
    let offered = record
        .steps
        .iter()
        .find(|step| step.id == super::MIXED)
        .and_then(|step| step.params.get("submit_rate"));
    let rates = [
        (offered, reference.submit_rate()),
        (control.get("submit_rate"), reference.submit_rate()),
        (control.get("solo_rate"), reference.source.rate()),
    ];
    let matched = rates.into_iter().all(|(said, rate)| {
        said.and_then(Value::as_f64)
            .is_some_and(|said| same(said, rate))
    });
    if !matched || control["status"] != "confirmed" || control["dirty"] != false {
        return Err("did not offer half the rate of the reference it names".to_owned());
    }
    Ok(())
}

/// Where one sweep's key keeps its reference.
#[derive(Debug, Clone)]
pub struct Store {
    /// The key every run must have.
    key: Key,
    /// The file.
    path: PathBuf,
}

impl Store {
    /// The store of `key` under `root`.
    #[must_use]
    pub fn new(root: &Path, key: Key) -> Self {
        Self {
            path: key.path(root),
            key,
        }
    }

    /// The reference file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The saved reference.
    ///
    /// # Errors
    ///
    /// Returns why a mixed case has no rate: none was saved for this host,
    /// build profile, clock and workload, or the file is unreadable or
    /// another key's.
    pub fn load(&self) -> Result<Reference, String> {
        load(&self.path, &self.key)
    }

    /// Takes `case`, kept as `name`, into account, saves the reference and
    /// says what the run changed.
    ///
    /// # Errors
    ///
    /// Returns why the run may not calibrate ([`Solo::of`]), that it ran
    /// under another key, or that the reference could not be read or saved;
    /// a saved reference is then unchanged.
    pub fn observe(&self, case: &CaseRecord, name: &str) -> Result<String, String> {
        let solo = Solo::of(case, name)?;
        let record = case.record.as_ref().ok_or("it kept no engine record")?;
        if Key::recorded(record, self.key.clock) != self.key {
            return Err("it ran on another host, build profile, clock or workload".to_owned());
        }
        let (reference, changed) = if self.path.exists() {
            let mut reference = self.load()?;
            let changed = reference.observe(solo);
            (reference, changed)
        } else {
            let changed = format!(
                "a new provisional reference at {:.1} completions/s",
                solo.rate()
            );
            (Reference::new(self.key.clone(), solo), changed)
        };
        let bytes = serde_json::to_vec_pretty(&reference).map_err(|error| error.to_string())?;
        let directory = self.path.parent().unwrap_or(Path::new("."));
        crate::sweep::keep(directory, &bytes)?
            .persist(&self.path)
            .map_err(|error| format!("{}: {}", self.path.display(), error.error))?;
        Ok(changed)
    }
}

/// The reference at `path`, which must be `key`'s.
///
/// # Errors
///
/// Returns why there is none: no file, an unreadable one, or one saved for
/// another host, build profile, clock or workload.
fn load(path: &Path, key: &Key) -> Result<Reference, String> {
    if !path.exists() {
        return Err(format!(
            "no saved queue reference matches this host, build profile, clock and workload; run `{SOLO}` first"
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let reference: Reference =
        serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    if reference.key != *key {
        return Err(format!(
            "{} was measured on another host, build profile, clock or workload",
            path.display()
        ));
    }
    Ok(reference)
}

/// The store of the sweep at `root` on `clock`: the key is what the solo
/// case would declare here now.
///
/// # Errors
///
/// Returns why the host, build or declaration could not be read.
pub fn store(root: &Path, clock: Clock) -> Result<Store, String> {
    let arguments = ["capacity", "--steps", SOLO].map(str::to_owned);
    let context = crate::levels::Context {
        level: Level::One,
        arguments: &arguments,
        root,
    };
    let base = crate::levels::base(wyrd_capacity::experiment::Engine::Verification, &context)?;
    let declaration = super::declare(Level::One, &arguments, base)?;
    Ok(Store::new(root, Key::declared(&declaration, clock)))
}

/// The reference a mixed case's `--queue-reference` names, which must match
/// what `declaration` runs, on the clock the file was saved for.
///
/// # Errors
///
/// Returns why it is no reference for this run.
pub fn named(path: &Path, declaration: &Declaration) -> Result<Reference, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let reference: Reference =
        serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    load(path, &Key::declared(declaration, reference.key.clock))
}

#[cfg(test)]
pub mod tests {
    use chrono::Duration;
    use serde_json::json;
    use wyrd_capacity::experiment::{Level, Verdict};
    use wyrd_capacity::profile::ProfileMode;

    use super::{Clock, Key, Reference, SOLO, Solo, Store};
    use crate::cases::Category;
    use crate::summary::{CaseRecord, SweepMode};
    use crate::tests::{case_record, case_script};

    /// A provisional reference whose solo run completed `rate` a second.
    pub fn reference(rate: f64) -> Reference {
        let arguments = ["capacity", "--steps", SOLO].map(str::to_owned);
        let declaration = crate::verification::declare(
            Level::One,
            &arguments,
            crate::verification::tests::base(Level::One),
        )
        .expect("the solo case declares");
        let source = Solo {
            record: "solo.json".to_owned(),
            started_at: chrono::Utc::now(),
            commit: "0123".to_owned(),
            dirty: false,
            build: json!({ "profile": "dist" }),
            completions: rate * 30.0,
            seconds: 30.0,
        };
        Reference::new(Key::declared(&declaration, Clock::Full), source)
    }

    /// The store under `root` that the solo `case` calibrates, empty.
    pub fn store(root: &std::path::Path, case: &CaseRecord) -> Store {
        let record = case.record.as_ref().expect("a record");
        Store::new(root, Key::recorded(record, Clock::Full))
    }

    /// The confirmed reference the solo `case` sources at 1,000 completions
    /// a second, repeated three times within 2%, as a store saves and loads
    /// it.
    pub fn confirmed(case: &CaseRecord) -> Reference {
        let root = tempfile::tempdir().expect("root");
        let store = store(root.path(), case);
        for (hours, rate) in (0..).zip([1_000.0, 1_000.0, 980.0, 985.0]) {
            let mut run = case.clone();
            run.started_at += Duration::hours(hours);
            let step = &mut run.record.as_mut().expect("a record").steps[0];
            for window in &mut step.repetitions {
                let work = wyrd_capacity::experiment::Reading::exact(rate * window.seconds);
                window.set("verifications", work);
            }
            store
                .observe(&run, &format!("solo-{hours}.json"))
                .expect("eligible");
        }
        store.load().expect("saved")
    }

    /// Solo runs of one build against one store.
    struct Runs {
        /// A measured solo case.
        measured: CaseRecord,
        /// The store.
        store: Store,
        /// Its root.
        root: tempfile::TempDir,
        /// How many runs were made.
        made: i64,
    }

    impl Runs {
        /// Measures the solo case once through the shared runner.
        async fn new() -> Self {
            let measured = case_record(
                Category::Verification,
                SOLO,
                None,
                case_script("verifications", 30_000.0, 0.0, 300_000),
            )
            .await;
            assert_eq!(measured.verdict, Verdict::Valid, "{:?}", measured.reasons);
            let root = tempfile::tempdir().expect("root");
            let store = store(root.path(), &measured);
            Self {
                measured,
                store,
                root,
                made: 0,
            }
        }

        /// The next independent run, whose windows completed `work` in
        /// `seconds` each.
        fn run(&mut self, windows: [(f64, f64); 3]) -> CaseRecord {
            self.made += 1;
            let mut case = self.measured.clone();
            case.started_at += Duration::hours(self.made);
            let step = &mut case.record.as_mut().expect("a record").steps[0];
            for (window, (work, seconds)) in step.repetitions.iter_mut().zip(windows) {
                window.set(
                    "verifications",
                    wyrd_capacity::experiment::Reading::exact(work),
                );
                window.seconds = seconds;
            }
            case
        }

        /// Observes a run completing `rate` a second and returns what the
        /// reference says then: its status and submission rate.
        fn observe(&mut self, rate: f64) -> (String, f64) {
            let case = self.run([(rate * 30.0, 30.0); 3]);
            self.store.observe(&case, "solo.json").expect("eligible");
            self.saved()
        }

        /// The saved reference's status and submission rate.
        fn saved(&self) -> (String, f64) {
            let reference = self.store.load().expect("a saved reference");
            let status = reference.control()["status"]
                .as_str()
                .expect("a status")
                .to_owned();
            (status, reference.submit_rate())
        }
    }

    /// The rate offered is half the summed completions over the summed
    /// seconds, never a mean of window rates, and the record control keeps
    /// the source, its counts and both rates.
    ///
    /// # Panics
    ///
    /// Panics when unequal windows are averaged.
    #[tokio::test(start_paused = true)]
    async fn half_the_pooled_solo_rate_is_offered() {
        let mut runs = Runs::new().await;
        assert!(runs.store.load().expect_err("none yet").contains(SOLO));
        let case = runs.run([(900.0, 10.0), (100.0, 20.0), (200.0, 30.0)]);
        runs.store.observe(&case, "solo.json").expect("eligible");
        assert_eq!(runs.saved(), ("provisional".to_owned(), 10.0));
        let control = runs.store.load().expect("saved").control();
        assert_eq!(control["solo_rate"], 20.0);
        assert_eq!(control["completions"], 1_200.0);
        assert_eq!(control["seconds"], 60.0);
        assert_eq!(control["source"], "solo.json");
    }

    /// A repeat confirms the source only inside the variation two earlier
    /// runs fixed: a slow one never does, however often it repeats, and a
    /// later slower build leaves the confirmed rate as it is.
    ///
    /// # Panics
    ///
    /// Panics when a slow repeat widens its own tolerance or a later run
    /// changes the rate.
    #[tokio::test(start_paused = true)]
    async fn only_an_independent_repeat_confirms_the_rate() {
        let provisional = ("provisional".to_owned(), 500.0);
        let mut runs = Runs::new().await;
        assert_eq!(runs.observe(1_000.0), provisional, "the source");
        assert_eq!(runs.observe(1_000.0), provisional, "variation, first");
        assert_eq!(runs.observe(980.0), provisional, "variation, second");
        assert_eq!(runs.observe(900.0), provisional, "under 2% variation");
        assert_eq!(
            runs.observe(900.0),
            provisional,
            "a slow run sets no tolerance"
        );

        let mut changed = runs.run([(30_000.0, 30.0); 3]);
        changed.record.as_mut().expect("a record").build["server"] = json!("rebuilt");
        let said = runs.store.observe(&changed, "solo.json").expect("eligible");
        assert!(said.contains("build changed"), "{said}");
        assert_eq!(runs.saved(), provisional);

        assert_eq!(runs.observe(985.0), ("confirmed".to_owned(), 500.0));
        changed.started_at += Duration::hours(1);
        runs.store.observe(&changed, "solo.json").expect("eligible");
        assert_eq!(runs.observe(400.0), ("confirmed".to_owned(), 500.0));
    }

    /// The same run observed again is no repeat.
    ///
    /// # Panics
    ///
    /// Panics when one run counts twice.
    #[tokio::test(start_paused = true)]
    async fn one_run_counts_once() {
        let mut runs = Runs::new().await;
        let case = runs.run([(30_000.0, 30.0); 3]);
        for _ in 0..5 {
            runs.store.observe(&case, "solo.json").expect("eligible");
        }
        assert_eq!(runs.saved().0, "provisional");
        assert_eq!(runs.store.load().expect("saved").variation, []);
    }

    /// A diagnostic, smoke, INVALID or other case never calibrates, nor does
    /// a run from another host, build profile or workload; a reference saved
    /// for another key is refused by the run it is named to.
    ///
    /// # Panics
    ///
    /// Panics when an ineligible run sets or reads a rate.
    #[tokio::test(start_paused = true)]
    async fn ineligible_and_mismatched_runs_set_no_rate() {
        type Change = fn(&mut CaseRecord);
        let mut runs = Runs::new().await;
        let clean = runs.run([(30_000.0, 30.0); 3]);
        let changes: [(&str, Change); 8] = [
            ("diagnostic", |case| case.mode = SweepMode::Diagnostic),
            ("profiled", |case| case.profile = Some(ProfileMode::Cpu)),
            ("smoke", |case| case.mode = SweepMode::Smoke),
            ("INVALID", |case| case.verdict = Verdict::Invalid),
            ("other case", |case| {
                case.case = "queued-verify-assert-d32".to_owned();
            }),
            ("other host", |case| {
                let record = case.record.as_mut().expect("a record");
                record.host.os = "macos".to_owned();
            }),
            ("other profile", |case| {
                case.record.as_mut().expect("a record").build["profile"] = json!("debug");
            }),
            ("other workload", |case| {
                let record = case.record.as_mut().expect("a record");
                record
                    .controls
                    .values
                    .insert("workload_version".to_owned(), json!("assert-0"));
            }),
        ];
        for (what, change) in changes {
            let mut case = clean.clone();
            change(&mut case);
            assert!(runs.store.observe(&case, "solo.json").is_err(), "{what}");
            assert!(runs.store.load().is_err(), "{what} saved a reference");
        }
        runs.store.observe(&clean, "solo.json").expect("eligible");

        let record = clean.record.as_ref().expect("a record");
        let other = Store::new(runs.root.path(), Key::recorded(record, Clock::Fast));
        assert_ne!(other.path(), runs.store.path(), "each clock has its own");
        std::fs::copy(runs.store.path(), other.path()).expect("misplaced");
        assert!(
            other
                .load()
                .expect_err("another key")
                .contains("another host")
        );
    }
}
