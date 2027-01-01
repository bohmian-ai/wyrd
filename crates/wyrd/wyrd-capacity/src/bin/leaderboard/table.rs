//! The two public tables, computed from saved records alone.
//!
//! Records of one method, workload, rate, build, deployment and hardware
//! share a board; any difference makes a separate one. On a board the buffered table ranks gateways by
//! mean added time to the complete answer and the streaming table by mean
//! added time to first content: the gateway's mean less the mean of the
//! provider-only control of the same run. Percentiles stand beside the
//! control's and are never subtracted. A gateway with any fault, or whose
//! control has one, is listed unranked with every reason.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::fmt::Write as _;

use crate::memory::Memory;
use crate::record::{Kind, Order, Record, Run, STABLE_MS, mean, percentile};
use crate::{Mode, Path};

/// Smallest difference in mean added time one pass can settle,
/// milliseconds: the provider's and driver's timers tick at 1 ms.
const SETTLED_MS: f64 = 0.25;

/// Standard errors two means must differ by for one pass to settle them.
const SETTLED_ERRORS: f64 = 3.0;

/// How a table's rows are ordered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Sort {
    /// By rank, unranked last.
    #[default]
    Rank,
    /// By peak stack memory, unavailable last.
    Memory,
}

/// One gateway's place in one mode.
struct Entry<'a> {
    /// The gateway.
    path: Path,
    /// Its mean added time in each pass that measured it, milliseconds.
    added: Vec<f64>,
    /// Standard error of its first pass's added time, milliseconds.
    error: f64,
    /// Why it has no rank; empty when it has one.
    unranked: Vec<String>,
    /// Gateways no pass separates it from.
    tied: Vec<Path>,
    /// Its first pass's peak stack memory, MiB, or why it has none.
    memory: Result<f64, String>,
    /// Its first pass's load and that pass's control, when both ran.
    runs: Option<(&'a Run, &'a Run)>,
}

/// Renders both tables of every board in `records`.
#[must_use]
pub fn render(records: &[Record], sort: Sort) -> String {
    let mut boards: Vec<(&Record, Vec<&Record>)> = Vec::new();
    for record in records {
        match boards
            .iter_mut()
            .find(|(first, _)| first.comparable(record))
        {
            Some((_, passes)) => passes.push(record),
            None => boards.push((record, vec![record])),
        }
    }
    let mut text = String::new();
    for (first, passes) in boards {
        let _ = writeln!(text, "# Gateway leaderboard · {}\n", board(first));
        for pass in &passes {
            let _ = writeln!(text, "{}", provenance(pass));
        }
        for mode in Mode::ALL {
            let _ = writeln!(text, "\n{}", table(&passes, mode, sort));
        }
    }
    text
}

/// What the board of `record` measured.
fn board(record: &Record) -> String {
    let workload = &record.workload;
    format!(
        "method {} · workload {} · {} requests/s · {} s warmup + {} s measured",
        record.method,
        workload.sha256.get(..12).unwrap_or("unknown"),
        workload.rate,
        workload.warmup_seconds,
        workload.measured_seconds
    )
}

/// One line naming where a pass came from, and what it may not claim.
fn provenance(record: &Record) -> String {
    let (kind, limits) = match record.kind {
        Kind::Smoke => (
            "LOCAL SMOKE, UNRANKED",
            " It proves the workflow only and supports no percentile, throughput or efficiency claim.",
        ),
        Kind::Pilot => ("PILOT, RANKINGS HIDDEN", ""),
        Kind::Official => ("Official", ""),
    };
    let order = record.order();
    let commit = record.source.commit.get(..12).unwrap_or("unknown commit");
    format!(
        "{kind}: {order} order, {}, {commit}{}, {} build with features {}, {:.0} s elapsed with {} s of scheduled \
         traffic.{limits}",
        record.machines.gateway.host.fingerprint,
        if record.source.dirty { " (dirty)" } else { "" },
        record.profile,
        record.features,
        record.elapsed_seconds,
        record.traffic_seconds,
    )
}

/// The `mode` table of one board's `passes`.
fn table(passes: &[&Record], mode: Mode, sort: Sort) -> String {
    let hidden = passes.iter().any(|pass| pass.kind == Kind::Pilot);
    let entries = ranked(passes, mode, sort);
    let (title, headline) = match mode {
        Mode::Buffered => ("Buffered", "complete answer"),
        Mode::Streaming => ("Streaming", "first content"),
    };
    let mut text = format!("## {title}: mean added time to {headline}\n\n");
    let mut columns = vec![
        "Rank",
        "Gateway",
        "Added mean, ms",
        "p50 (control), ms",
        "p99 (control), ms",
    ];
    if mode == Mode::Streaming {
        columns.extend([
            "Completion p50 (control), ms",
            "Completion p99 (control), ms",
        ]);
    }
    columns.extend(["CPU, cores", "Logged", "Peak stack PSS, MiB", "Errors"]);
    let _ = writeln!(text, "| {} |", columns.join(" | "));
    let _ = writeln!(text, "|{}", "---|".repeat(columns.len()));
    let mut reasons = String::new();
    let mut place = 0;
    for entry in &entries {
        let rank = if !entry.unranked.is_empty() {
            "unranked".to_owned()
        } else if sort == Sort::Memory {
            "see rank order".to_owned()
        } else {
            place += 1;
            if entry.tied.is_empty() {
                place.to_string()
            } else {
                "inconclusive".to_owned()
            }
        };
        let mut cells = vec![rank, entry.path.to_string()];
        let time = |value: f64| {
            if hidden {
                "hidden".to_owned()
            } else {
                format!("{value:.2}")
            }
        };
        cells.push(if entry.added.is_empty() {
            "n/a".to_owned()
        } else {
            time(mean(&entry.added))
        });
        if let Some((run, control)) = entry.runs {
            let beside = |of: fn(&Run) -> Vec<f64>, quantile: f64| {
                let [run, control] = [run, control].map(|side| match of(side) {
                    times if times.is_empty() => "n/a".to_owned(),
                    times => time(percentile(&times, quantile)),
                });
                format!("{run} ({control})")
            };
            cells.extend([0.5, 0.99].map(|quantile| beside(Run::headline_ms, quantile)));
            if mode == Mode::Streaming {
                cells.extend([0.5, 0.99].map(|quantile| beside(Run::completion_ms, quantile)));
            }
            cells.push(
                run.stack_cores
                    .map_or_else(|| "n/a".to_owned(), |cores| format!("{cores:.2}")),
            );
            cells.push(format!("{:.0}%", run.logged() * 100.0));
            cells.push(
                entry
                    .memory
                    .as_ref()
                    .map_or_else(|_| "unavailable".to_owned(), |mib| format!("{mib:.0}")),
            );
            let errors = run.calls.iter().filter(|call| call.error.is_some()).count() as u64;
            cells.push((errors + run.missed + run.capped).to_string());
        }
        cells.resize(columns.len(), "n/a".to_owned());
        let _ = writeln!(text, "| {} |", cells.join(" | "));
        for reason in &entry.unranked {
            let _ = writeln!(reasons, "- {}: {reason}", entry.path);
        }
        if !entry.tied.is_empty() {
            let tied: Vec<String> = entry.tied.iter().map(ToString::to_string).collect();
            let _ = writeln!(
                reasons,
                "- {}: too close to {} to call without an agreeing pass in reversed order",
                entry.path,
                tied.join(" and ")
            );
        }
        if let Err(why) = &entry.memory {
            let _ = writeln!(reasons, "- {}: memory unavailable: {why}", entry.path);
        }
    }
    if !reasons.is_empty() {
        let _ = write!(text, "\n{reasons}");
    }
    text
}

/// Every gateway on the board in table order.
fn ranked<'a>(passes: &[&'a Record], mode: Mode, sort: Sort) -> Vec<Entry<'a>> {
    let mut entries: Vec<Entry<'_>> = Path::ALL
        .into_iter()
        .filter(|path| *path != Path::Control)
        .map(|path| entry(passes, path, mode))
        .collect();
    settle(&mut entries, confirmed(passes));
    match sort {
        Sort::Rank => entries.sort_by(|left, right| {
            let key = |entry: &Entry<'_>| !entry.unranked.is_empty();
            key(left).cmp(&key(right)).then_with(|| {
                if key(left) {
                    left.path.cmp(&right.path)
                } else {
                    mean(&left.added).total_cmp(&mean(&right.added))
                }
            })
        }),
        Sort::Memory => entries.sort_by(|left, right| {
            let key = |entry: &Entry<'_>| entry.memory.clone().unwrap_or(f64::INFINITY);
            key(left).total_cmp(&key(right))
        }),
    }
    entries
}

/// `path`'s peak stack memory in `run`, MiB, or why there is no figure: a
/// collector never proven on its host qualifies none.
///
/// # Errors
///
/// Returns why the figure is withheld.
fn memory(pass: &Record, path: Path, run: &Run) -> Result<f64, String> {
    match (&run.memory, pass.path(path).map(|ran| &ran.memory_check)) {
        (Memory::Unavailable(why), _) => Err(why.clone()),
        (Memory::Peak(peak), Some(Ok(_))) => Ok(peak.highest_mib),
        (Memory::Peak(_), _) => Err("the collector was not proven on this host".to_owned()),
    }
}

/// Whether the board's comparable `passes` hold two distinct ones that
/// actually visited their paths in opposite orders.
fn confirmed(passes: &[&Record]) -> bool {
    passes.iter().any(|forward| {
        forward.order() == Order::Forward
            && passes
                .iter()
                .any(|pass| pass.order() == Order::Reversed && pass.id != forward.id)
    })
}

/// `path`'s times on the board and every reason it cannot rank.
fn entry<'a>(passes: &[&'a Record], path: Path, mode: Mode) -> Entry<'a> {
    let mut entry = Entry {
        path,
        added: Vec::new(),
        error: 0.0,
        unranked: Vec::new(),
        tied: Vec::new(),
        memory: Err("nothing was measured".to_owned()),
        runs: None,
    };
    for pass in passes {
        let mut reasons = pass.ineligible();
        let strict = pass.kind != Kind::Smoke;
        for (role, prefix) in [(path, ""), (Path::Control, "the matching control: ")] {
            let Some(record) = pass.path(role) else {
                reasons.push(format!("{prefix}was skipped"));
                continue;
            };
            let mut found: Vec<String> = record
                .faults(mode, &pass.workload)
                .iter()
                .map(ToString::to_string)
                .collect();
            if strict && let Some(run) = record.run(mode) {
                found.extend(run.fixture_faults(&pass.workload, &pass.machines));
                if run.drift_ms().abs() > STABLE_MS {
                    found.push("its times never settled".to_owned());
                }
            }
            reasons.extend(found.into_iter().map(|fault| format!("{prefix}{fault}")));
        }
        for reason in reasons {
            if !entry.unranked.contains(&reason) {
                entry.unranked.push(reason);
            }
        }
        let run = |path: Path| pass.path(path).and_then(|record| record.run(mode));
        if let (Some(run), Some(control)) = (run(path), run(Path::Control)) {
            let (times, baseline) = (run.headline_ms(), control.headline_ms());
            if !times.is_empty() && !baseline.is_empty() {
                entry.added.push(mean(&times) - mean(&baseline));
            }
            if entry.runs.is_none() {
                entry.error = (variance(&times) / times.len() as f64
                    + variance(&baseline) / baseline.len() as f64)
                    .sqrt();
                entry.runs = Some((run, control));
                entry.memory = memory(pass, path, run);
            }
        }
    }
    entry
}

/// Marks each pair of ranked entries no pass separates: a single order
/// whose difference is within noise, or two orders that disagree.
fn settle(entries: &mut [Entry<'_>], confirmed: bool) {
    for left in 0..entries.len() {
        for right in left + 1..entries.len() {
            let (one, other) = (&entries[left], &entries[right]);
            if !one.unranked.is_empty() || !other.unranked.is_empty() {
                continue;
            }
            let gaps: Vec<f64> = one
                .added
                .iter()
                .zip(&other.added)
                .map(|(one, other)| one - other)
                .collect();
            let noise = (SETTLED_ERRORS * one.error.hypot(other.error)).max(SETTLED_MS);
            let agree = gaps.iter().all(|gap| *gap > 0.0) || gaps.iter().all(|gap| *gap < 0.0);
            let separated = if confirmed {
                agree
            } else {
                agree && gaps.iter().all(|gap| gap.abs() > noise)
            };
            if !separated {
                let (one, other) = (one.path, other.path);
                entries[left].tied.push(other);
                entries[right].tied.push(one);
            }
        }
    }
}

/// The sample variance of `values`.
fn variance(values: &[f64]) -> f64 {
    let centre = mean(values);
    let squares: f64 = values.iter().map(|value| (value - centre).powi(2)).sum();
    squares / (values.len().max(2) - 1) as f64
}
