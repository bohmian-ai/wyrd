//! The plumbing every engine shares: the declaration base, flags, and the
//! record readers behind `report`, `compare` and `results`, which still
//! read earlier L1 and L2 experiment records; the L1 sweep and case process
//! live in [`crate::sweep`].
//!
//! An engine contributes only a [`Plan`]: its declaration (question, sweep,
//! controls, metrics, criteria, steps) and the [`Workload`] that drives its
//! production calls. This module fills the declaration's source, build, host,
//! and invocation, and reads `--steps`, `--allow-dirty`, `--profile`, and
//! `--smoke`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;
use wyrd_capacity::capacity::{
    binary_identity, release_binary, timer_resolution_ns, timing_declaration,
};
use wyrd_capacity::experiment::{
    Declaration, Engine, HISTORY_DIRECTORY, HostRecord, Invocation, LOCAL_DIRECTORY, Level, Mode,
    Record, SMOKE_DIRECTORY, Source, Validity, Workload,
};
use wyrd_capacity::profile::{ProfileMode, SymbolizedCapture};
use wyrd_capacity::release_server::Host;

use crate::flags;

/// Switches every engine plan accepts.
pub const SWITCHES: [&str; 3] = ["--profile", "--allow-dirty", "--smoke"];

/// Valued flags every engine plan accepts.
pub const VALUED: [&str; 1] = ["--steps"];

/// Where the declared server runs, as records keep it.
const STORAGE: &str = "file:// store in a temporary directory on the local filesystem";

/// What an engine's plan reads.
pub struct Context<'a> {
    /// The command line, program name first, without the command and engine.
    pub arguments: &'a [String],
    /// The repository root that holds `benchmarks/`.
    pub root: &'a Path,
}

impl Context<'_> {
    /// Refuses any argument that is neither a shared flag nor one of
    /// the engine's own `valued` flags and `switches`.
    ///
    /// # Errors
    ///
    /// Returns a message naming the first unknown argument.
    pub fn known(&self, valued: &[&str], switches: &[&str]) -> Result<(), String> {
        let valued: Vec<&str> = VALUED.iter().chain(valued).copied().collect();
        known(self.arguments, &valued, switches)
    }

    /// Whether `--smoke` asks for the plan's reduced functional smoke, so
    /// the engine declares its smoke-scale fixture.
    #[must_use]
    pub fn smoke(&self) -> bool {
        self.arguments.iter().any(|argument| argument == "--smoke")
    }

    /// Where `engine`'s `experiment` keeps its server logs and artifacts:
    /// under `target/benchmarks/`, or [`SMOKE_DIRECTORY`] for a smoke.
    #[must_use]
    pub fn output(&self, engine: Engine, experiment: &str) -> PathBuf {
        let history = if self.smoke() {
            SMOKE_DIRECTORY
        } else {
            LOCAL_DIRECTORY
        };
        self.root.join(history).join(engine.name()).join(experiment)
    }
}

/// One engine experiment ready to run.
pub struct Plan {
    /// The declaration, sealed by the case process before any work.
    pub declaration: Declaration,
    /// The engine's production workload.
    pub workload: Box<dyn Workload>,
}

/// The declaration every engine starts from, read from this host, this
/// checkout, and the built release server; see [`assemble`].
///
/// # Errors
///
/// Returns a message when the host or the release server cannot be read.
pub fn base(engine: Engine, context: &Context<'_>) -> Result<Declaration, String> {
    let host = Host::detect().map_err(|error| format!("cannot read the host: {error}"))?;
    let allow_dirty = context
        .arguments
        .iter()
        .any(|argument| argument == "--allow-dirty");
    let server = release_binary().map_err(|error| error.to_string())?;
    let driver = std::env::current_exe().map_err(|error| error.to_string())?;
    let compiler = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    let build = json!({
        "profile": server.parent().and_then(Path::file_name).map(|name| name.to_string_lossy()),
        "rustflags": "-C force-frame-pointers=yes",
        "debug": "line-tables-only",
        "compiler": compiler,
        "server": binary_identity(&server).map_err(|error| error.to_string())?,
        "driver": binary_identity(&driver).map_err(|error| error.to_string())?,
    });
    let config: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| name.starts_with("WYRD_"))
        .collect();
    let config: Vec<(&str, &str)> = config
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    Ok(assemble(
        engine,
        context,
        Source::detect(context.root, allow_dirty),
        build,
        HostRecord::new(&host, STORAGE),
        &config,
    ))
}

/// `engine`'s L1 declaration with the standard timing, the default
/// validity thresholds, the server timing method with this host's measured
/// timer resolution as the `timing` control, and the measured `source`,
/// `build`, `host`, and invocation with its `WYRD_*` `config`. The engine fills the experiment
/// id, question, sweep, controls, metrics, criteria, and steps;
/// a declaration it leaves incomplete is refused before any work.
pub fn assemble(
    engine: Engine,
    context: &Context<'_>,
    source: Source,
    build: serde_json::Value,
    host: HostRecord,
    config: &[(&str, &str)],
) -> Declaration {
    let mut command = vec!["l1".to_owned(), engine.name().to_owned()];
    command.extend(context.arguments.iter().skip(1).cloned());
    let mut timing = timing_declaration();
    timing["timer_resolution_ns"] = json!(timer_resolution_ns());
    Declaration {
        engine,
        experiment: String::new(),
        level: Level::One,
        question: String::new(),
        timing: Level::timing(),
        validity: Validity::default(),
        variables: BTreeMap::new(),
        controls: BTreeMap::from([("timing".to_owned(), timing)]),
        metrics: Vec::new(),
        criteria: Vec::new(),
        steps: Vec::new(),
        selection: None,
        source,
        build,
        command: Invocation::new(&command, config),
        host,
        mode: Mode::Full,
    }
}

/// Applies `--steps` to `declaration`: every named step must be declared;
/// a selection records omissions and never claims full coverage.
///
/// # Errors
///
/// Returns a message for a malformed list or an undeclared step.
pub fn select(declaration: &mut Declaration, arguments: &[String]) -> Result<(), String> {
    let declared: Vec<String> = declaration
        .steps
        .iter()
        .map(|step| step.id.clone())
        .collect();
    let expected = format!("step ids from {declared:?}");
    declaration.selection = flags::list(arguments, "--steps", &expected, |item| {
        declared.iter().find(|step| *step == item).cloned()
    })?;
    Ok(())
}

/// The profile mode `--profile` selects: `None` without it, [`ProfileMode::Both`]
/// when bare, else the `cpu`, `heap`, or `both` that follows it.
///
/// # Errors
///
/// Returns a message when `--profile` is given twice or followed by
/// anything but a mode or another flag.
pub fn profile(arguments: &[String]) -> Result<Option<ProfileMode>, String> {
    let mut found = None;
    for (index, argument) in arguments.iter().enumerate() {
        if argument != "--profile" {
            continue;
        }
        if found.is_some() {
            return Err("--profile is given twice".to_owned());
        }
        let mode = match arguments
            .get(index + 1)
            .filter(|next| !next.starts_with("--"))
        {
            None => ProfileMode::Both,
            Some(value) => ProfileMode::parse(value)
                .ok_or_else(|| format!("--profile takes cpu, heap, or both, got `{value}`"))?,
        };
        found = Some(mode);
    }
    Ok(found)
}

/// Refuses any argument that is neither a shared flag, with
/// `--profile`'s optional mode, nor one of `valued` and `switches`.
///
/// # Errors
///
/// Returns a message naming an invalid `--profile` or the first unknown
/// argument.
pub fn known(arguments: &[String], valued: &[&str], switches: &[&str]) -> Result<(), String> {
    let mode = profile(arguments)?.and_then(|_| {
        let index = arguments
            .iter()
            .position(|argument| argument == "--profile")?;
        arguments
            .get(index + 1)
            .filter(|next| !next.starts_with("--"))
            .map(|_| index + 1)
    });
    let rest: Vec<String> = arguments
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != mode)
        .map(|(_, argument)| argument.clone())
        .collect();
    let switches: Vec<&str> = SWITCHES.iter().chain(switches).copied().collect();
    flags::known(&rest, valued, &switches)
}

/// Reads a persisted record and returns its report: an L1 sweep record's
/// category table, an L1 case record's full report, or an experiment
/// record's report.
///
/// # Errors
///
/// Returns a message when the record is unreadable, malformed, or of an
/// unsupported protocol or schema version.
pub fn report(path: &Path) -> Result<String, String> {
    if crate::clickbench_compare::is_clickbench_result_json(path) {
        return crate::clickbench_compare::report_file(path);
    }
    if let Some(report) = crate::summary::report(path)? {
        return Ok(report);
    }
    Record::read_with_timings(path)
        .map(|record| record.render())
        .map_err(|error| error.to_string())
}

/// Reads two persisted records and returns the comparison of `before`
/// against `after`: [`crate::summary::compare`] of two L1 sweep or case
/// records, or [`Record::compare`] of two records of one experiment.
///
/// # Errors
///
/// Returns a message when a record is unreadable, malformed, or of an
/// unsupported schema version, or when the two do not compare.
pub fn compare(before: &Path, after: &Path) -> Result<String, String> {
    if let Some(comparison) = crate::summary::compare(before, after)? {
        return Ok(comparison);
    }
    let before = Record::read(before).map_err(|error| error.to_string())?;
    let after = Record::read(after).map_err(|error| error.to_string())?;
    before.compare(&after)
}

/// Functions each sampled thread group of a CPU capture spends its samples
/// in, from the capture's Samply sidecar: [`SymbolizedCapture::report`] of
/// the threads whose name contains `threads`, the top [`PROFILE_TOP`] each.
///
/// # Errors
///
/// Returns a message when the capture or its sidecar cannot be read.
pub fn cpu_report(capture: &Path, threads: &str) -> Result<String, String> {
    SymbolizedCapture::read(capture)
        .map(|read| read.report(threads, PROFILE_TOP))
        .map_err(|error| error.to_string())
}

/// Functions a `profile` report lists per thread group and ordering.
const PROFILE_TOP: usize = 40;

/// The results page; [`results`] replaces its [`RESULTS_SLOT`] with the
/// records it shows.
const RESULTS_PAGE: &str = include_str!("results.html");

/// The placeholder in [`RESULTS_PAGE`] the records replace.
const RESULTS_SLOT: &str = "/*RECORDS*/[]";

/// Writes one self-contained HTML page of every record in `root`'s
/// [`HISTORY_DIRECTORY`]`/<engine>/<experiment>/` to `out` and returns how
/// many it holds. The page renders each record and compares the runs of
/// one experiment in chronological order; it reads nothing else.
///
/// Each record is embedded as the recorder reads it. A file that does not
/// read as a current record is embedded as stored with the reason, so the
/// page shows it marked rather than hiding history.
///
/// # Errors
///
/// Returns a message when the history cannot be listed, a file cannot be
/// read or is not JSON, or the page cannot be written.
pub fn results(root: &Path, out: &Path) -> Result<usize, String> {
    let history = root.join(HISTORY_DIRECTORY);
    let mut paths = Vec::new();
    for engine in children(&history)? {
        for experiment in children(&engine)? {
            paths.extend(
                children(&experiment)?
                    .into_iter()
                    .filter(|path| path.extension().is_some_and(|ext| ext == "json")),
            );
        }
    }
    paths.sort();
    let entries = paths
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let (record, problem) = match Record::parse(&text) {
                Ok(record) => (
                    serde_json::to_value(record).map_err(|error| error.to_string())?,
                    None,
                ),
                Err(error) => (
                    serde_json::from_str(&text)
                        .map_err(|json| format!("{}: {json}", path.display()))?,
                    Some(error.to_string()),
                ),
            };
            let path = path.strip_prefix(root).unwrap_or(path);
            Ok(json!({ "path": path, "record": record, "problem": problem }))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let data = serde_json::to_string(&entries)
        .map_err(|error| error.to_string())?
        .replace('<', "\\u003c");
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    std::fs::write(out, RESULTS_PAGE.replacen(RESULTS_SLOT, &data, 1))
        .map_err(|error| format!("{}: {error}", out.display()))?;
    Ok(entries.len())
}

/// The entries of directory `path`, sorted; none when it does not exist.
///
/// # Errors
///
/// Returns a message when an existing directory cannot be listed.
fn children(path: &Path) -> Result<Vec<PathBuf>, String> {
    if !path.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = std::fs::read_dir(path)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<std::io::Result<Vec<_>>>()
        })
        .map_err(|error| format!("{}: {error}", path.display()))?;
    entries.sort();
    Ok(entries)
}
