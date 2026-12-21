//! Persistent delayed-start `perf stat` hardware counter collector for ClickBench.
//!
//! Attaches strictly out-of-process to the serving PID reported by
//! `wyrd_capacity::release_server::LocalServer::pid` using `--control fd:0,1`
//! with `--delay=-1` and structured interval JSON output (`-j -I <ms>`).
//! Missing `perf` or unsupported PMU events degrade cleanly to unavailable
//! diagnostic evidence without failing portable builds or tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::work_diagnostics::{fmt_opt_f64, fmt_opt_u64};

/// Schema version for `hardware_counters.json`.
pub(crate) const HARDWARE_COUNTERS_SCHEMA_VERSION: u32 = 1;

/// Canonical scope string published in every hardware artifact and report.
pub(crate) const HARDWARE_SCOPE: &str = "server-process activity during the request window";

/// Required hardware and software events probed every diagnostic session.
pub(super) const REQUIRED_EVENTS: &[&str] = &[
    "cycles:u",
    "instructions:u",
    "branches:u",
    "branch-misses:u",
    "cache-references:u",
    "cache-misses:u",
    "task-clock",
];

/// Optional LLC events probed independently; unsupported events produce `None`.
pub(super) const OPTIONAL_LLC_EVENTS: &[&str] = &["LLC-loads:u", "LLC-load-misses:u"];

/// Default interval period in milliseconds for `perf stat -I`.
const DEFAULT_INTERVAL_MS: u64 = 10;

/// Number of empty windows measured during session-start calibration.
const CALIBRATION_SAMPLES: usize = 5;

/// Threshold above which `boundary_overhead_ns / wall_ns` flags a short request.
const SHORT_REQUEST_UNCERTAINTY_RATIO: f64 = 0.05;

/// Default timeout for capability probe commands.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout for `perf stat` startup readiness (`ping`) handshake.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout for individual control acknowledgements (`enable`/`disable`/`stop`).
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout waiting for a disabled-state interval flush observation.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Default graceful shutdown wait before killing and reaping `perf`.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll quantum used while checking deadlines and cancellation flags.
const POLL_STEP: Duration = Duration::from_millis(5);

/// Minimum `pcnt-running` considered unmultiplexed.
const UNMULTIPLEXED_PCNT_FLOOR: f64 = 99.99;

/// Availability status for a hardware diagnostic session or repetition.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HardwareStatus {
    /// All required events were reconstructed cleanly for the window.
    Complete,
    /// `perf` or required events were unavailable on this host.
    #[default]
    Unavailable,
    /// Collector failed, exited, timed out, cancelled, or emitted invalid output.
    Failed,
}

/// Host `perf` binary and event-support capabilities probed for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HardwareCapabilities {
    /// Whether `perf` was found and supports the required event set.
    pub(crate) available: bool,
    /// Path or command name resolved for `perf`.
    pub(crate) perf_path: Option<String>,
    /// Output of `perf --version`, if available.
    pub(crate) perf_version: Option<String>,
    /// Required events active for this session.
    pub(crate) required_events: Vec<String>,
    /// Whether `LLC-loads:u` is independently supported.
    pub(crate) llc_loads_supported: bool,
    /// Whether `LLC-load-misses:u` is independently supported.
    pub(crate) llc_load_misses_supported: bool,
    /// Effective event list passed to `perf stat -e`.
    pub(crate) enabled_events: Vec<String>,
    /// Reason when `available` is `false`.
    pub(crate) unavailable_reason: Option<String>,
}

impl HardwareCapabilities {
    /// Returns an unavailable capability record with `reason`.
    #[must_use]
    pub(super) fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            perf_path: None,
            perf_version: None,
            required_events: REQUIRED_EVENTS.iter().map(|s| (*s).to_owned()).collect(),
            llc_loads_supported: false,
            llc_load_misses_supported: false,
            enabled_events: Vec::new(),
            unavailable_reason: Some(reason.into()),
        }
    }

    /// Probes the current host for `/usr/bin/perf` (or `perf` on `PATH`),
    /// required events, and independent LLC event support by inspecting
    /// structured counter output rather than trusting exit status alone.
    #[must_use]
    pub(super) fn probe() -> Self {
        let Some(perf_path) = find_perf_binary() else {
            return Self::unavailable("perf executable not found (/usr/bin/perf or PATH)");
        };
        let perf_path_str = perf_path.display().to_string();
        let perf_version = match run_bounded_output(&perf_path, &["--version"], PROBE_TIMEOUT) {
            Ok(out) if out.success => {
                let text = out.stdout.trim().to_owned();
                if text.is_empty() { None } else { Some(text) }
            }
            Ok(out) => {
                return Self::unavailable(format!(
                    "perf --version failed (exit {:?}): {}",
                    out.exit_code,
                    first_non_empty_line(&out.stderr)
                ));
            }
            Err(err) => {
                return Self::unavailable(format!("failed to invoke {perf_path_str}: {err}"));
            }
        };

        let required_events: Vec<CounterEvent> = REQUIRED_EVENTS
            .iter()
            .filter_map(|e| CounterEvent::from_perf_name(e))
            .collect();
        let required_arg = REQUIRED_EVENTS.join(",");
        if let Err(reason) =
            probe_events_output(&perf_path, &required_arg, &required_events, PROBE_TIMEOUT)
        {
            return Self {
                available: false,
                perf_path: Some(perf_path_str),
                perf_version,
                required_events: REQUIRED_EVENTS.iter().map(|s| (*s).to_owned()).collect(),
                llc_loads_supported: false,
                llc_load_misses_supported: false,
                enabled_events: Vec::new(),
                unavailable_reason: Some(reason),
            };
        }

        let llc_loads_supported =
            CounterEvent::from_perf_name(OPTIONAL_LLC_EVENTS[0]).is_some_and(|ev| {
                probe_events_output(&perf_path, OPTIONAL_LLC_EVENTS[0], &[ev], PROBE_TIMEOUT)
                    .is_ok()
            });
        let llc_load_misses_supported = CounterEvent::from_perf_name(OPTIONAL_LLC_EVENTS[1])
            .is_some_and(|ev| {
                probe_events_output(&perf_path, OPTIONAL_LLC_EVENTS[1], &[ev], PROBE_TIMEOUT)
                    .is_ok()
            });

        let mut enabled_events: Vec<String> =
            REQUIRED_EVENTS.iter().map(|s| (*s).to_owned()).collect();
        if llc_loads_supported {
            enabled_events.push(OPTIONAL_LLC_EVENTS[0].to_owned());
        }
        if llc_load_misses_supported {
            enabled_events.push(OPTIONAL_LLC_EVENTS[1].to_owned());
        }

        Self {
            available: true,
            perf_path: Some(perf_path_str),
            perf_version,
            required_events: REQUIRED_EVENTS.iter().map(|s| (*s).to_owned()).collect(),
            llc_loads_supported,
            llc_load_misses_supported,
            enabled_events,
            unavailable_reason: None,
        }
    }
}

/// Validates structured `perf stat -j` probe output so exit code `0` with
/// `<not supported>` or missing event lines is rejected as unsupported.
///
/// # Errors
///
/// Returns an error when the probe command fails, times out, emits malformed
/// output, reports `<not supported>` for any expected event, or omits an
/// expected event.
pub(super) fn validate_probe_output(
    output: &BoundedOutput,
    expected_events: &[CounterEvent],
) -> Result<(), String> {
    if !output.success {
        return Err(format!(
            "perf event probe failed (exit {:?}): {}",
            output.exit_code,
            first_non_empty_line(&output.stderr)
        ));
    }
    let mut supported_seen = BTreeSet::new();
    for raw_line in output.stderr.lines().chain(output.stdout.lines()) {
        let line = raw_line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let parsed = parse_perf_json_line(line)?;
        let Some(event) = parsed.event else {
            continue;
        };
        if !expected_events.contains(&event) {
            continue;
        }
        match parsed.value {
            ParsedCounterValue::NotSupported => {
                return Err(format!(
                    "perf event '{}' reported <not supported>",
                    event.name()
                ));
            }
            ParsedCounterValue::Count(_) | ParsedCounterValue::NotCounted => {
                supported_seen.insert(event);
            }
        }
    }
    for event in expected_events {
        if !supported_seen.contains(event) {
            return Err(format!(
                "perf event '{}' missing from probe output",
                event.name()
            ));
        }
    }
    Ok(())
}

/// Raw counter deltas captured for one `enable`..`disable` window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HardwareCounterDelta {
    /// User-space CPU cycles (`cycles:u`).
    pub(crate) cycles: Option<u64>,
    /// User-space retired instructions (`instructions:u`).
    pub(crate) instructions: Option<u64>,
    /// User-space retired branches (`branches:u`).
    pub(crate) branches: Option<u64>,
    /// User-space branch mispredictions (`branch-misses:u`).
    pub(crate) branch_misses: Option<u64>,
    /// Generic cache references (`cache-references:u`).
    pub(crate) cache_references: Option<u64>,
    /// Generic cache misses (`cache-misses:u`).
    pub(crate) cache_misses: Option<u64>,
    /// Task clock converted to nanoseconds (`task-clock`).
    pub(crate) task_clock_ns: Option<u64>,
    /// Last-level cache loads (`LLC-loads:u`); `None` when unsupported.
    pub(crate) llc_loads: Option<u64>,
    /// Last-level cache load misses (`LLC-load-misses:u`); `None` when unsupported.
    pub(crate) llc_load_misses: Option<u64>,
}

/// Derived hardware efficiency metrics for one window.
///
/// Missing inputs, non-finite values, or zero denominators yield `None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct DerivedHardwareMetrics {
    /// Instructions per cycle (`instructions / cycles`).
    pub(crate) ipc: Option<f64>,
    /// Instructions per matching physical input row.
    pub(crate) instructions_per_row: Option<f64>,
    /// Effective active cores (`task_clock_ns / measured_wall_ns`).
    pub(crate) effective_cores: Option<f64>,
    /// Branch miss rate (`branch_misses / branches`).
    pub(crate) branch_miss_rate: Option<f64>,
    /// Generic cache miss rate (`cache_misses / cache_references`).
    pub(crate) cache_miss_rate: Option<f64>,
}

impl DerivedHardwareMetrics {
    /// Computes derived ratios strictly from `counters`, `measured_wall_ns`,
    /// and optional `matching_physical_input_rows`.
    #[must_use]
    pub(crate) fn compute(
        counters: &HardwareCounterDelta,
        measured_wall_ns: u64,
        matching_physical_input_rows: Option<u64>,
    ) -> Self {
        Self {
            ipc: ratio_u64(counters.instructions, counters.cycles),
            instructions_per_row: ratio_u64(counters.instructions, matching_physical_input_rows),
            effective_cores: ratio_u64(counters.task_clock_ns, Some(measured_wall_ns)),
            branch_miss_rate: ratio_u64(counters.branch_misses, counters.branches),
            cache_miss_rate: ratio_u64(counters.cache_misses, counters.cache_references),
        }
    }
}

/// Neutral comparison ratios between a candidate execution and a matched
/// reference execution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct HardwareComparisonRatios {
    /// Candidate instructions divided by reference instructions.
    pub(crate) ins_ratio: Option<f64>,
    /// Candidate generic cache misses divided by reference generic cache misses.
    pub(crate) cm_ratio: Option<f64>,
    /// Candidate effective cores (`task_clock_ns / wall_ns`).
    pub(crate) candidate_effective_cores: Option<f64>,
    /// Reference effective cores (`task_clock_ns / wall_ns`).
    pub(crate) ref_effective_cores: Option<f64>,
}

impl HardwareComparisonRatios {
    /// Computes neutral comparison ratios between candidate and reference
    /// counter deltas and wall times.
    #[must_use]
    pub(crate) fn compute(
        candidate: &HardwareCounterDelta,
        candidate_wall_ns: u64,
        reference: &HardwareCounterDelta,
        ref_wall_ns: u64,
    ) -> Self {
        Self {
            ins_ratio: ratio_u64(candidate.instructions, reference.instructions),
            cm_ratio: ratio_u64(candidate.cache_misses, reference.cache_misses),
            candidate_effective_cores: ratio_u64(candidate.task_clock_ns, Some(candidate_wall_ns)),
            ref_effective_cores: ratio_u64(reference.task_clock_ns, Some(ref_wall_ns)),
        }
    }
}

/// Empty-window overhead and variation measured at session start.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct EmptyWindowCalibration {
    /// Number of empty calibration windows executed.
    pub(crate) samples: usize,
    /// Minimum `enable` acknowledgement latency in nanoseconds.
    pub(crate) enable_ack_min_ns: Option<u64>,
    /// Median `enable` acknowledgement latency in nanoseconds.
    pub(crate) enable_ack_median_ns: Option<u64>,
    /// Maximum `enable` acknowledgement latency in nanoseconds.
    pub(crate) enable_ack_max_ns: Option<u64>,
    /// Minimum `disable` acknowledgement latency in nanoseconds.
    pub(crate) disable_ack_min_ns: Option<u64>,
    /// Median `disable` acknowledgement latency in nanoseconds.
    pub(crate) disable_ack_median_ns: Option<u64>,
    /// Maximum `disable` acknowledgement latency in nanoseconds.
    pub(crate) disable_ack_max_ns: Option<u64>,
    /// Median combined boundary acknowledgement latency (`enable + disable`).
    pub(crate) boundary_overhead_median_ns: Option<u64>,
    /// Maximum combined boundary acknowledgement latency (`enable + disable`).
    pub(crate) boundary_overhead_max_ns: Option<u64>,
    /// Median cycles measured during empty calibration windows (`None` if uncounted).
    pub(crate) empty_cycles_median: Option<u64>,
    /// Maximum cycles measured during empty calibration windows (`None` if uncounted).
    pub(crate) empty_cycles_max: Option<u64>,
    /// Median instructions measured during empty calibration windows (`None` if uncounted).
    pub(crate) empty_instructions_median: Option<u64>,
    /// Maximum instructions measured during empty calibration windows (`None` if uncounted).
    pub(crate) empty_instructions_max: Option<u64>,
    /// Median task-clock nanoseconds measured during empty calibration windows.
    pub(crate) empty_task_clock_ns_median: Option<u64>,
    /// Maximum task-clock nanoseconds measured during empty calibration windows.
    pub(crate) empty_task_clock_ns_max: Option<u64>,
}

impl EmptyWindowCalibration {
    /// Returns `(uncertainty_pct, short_request_flagged)` for a request lasting
    /// `wall_ns` nanoseconds using the measured boundary overhead.
    #[must_use]
    pub(crate) fn assess_window(&self, wall_ns: u64) -> (Option<f64>, bool) {
        let Some(overhead_ns) = self
            .boundary_overhead_max_ns
            .or(self.boundary_overhead_median_ns)
        else {
            return (None, false);
        };
        if wall_ns == 0 {
            return (None, true);
        }
        let ratio = overhead_ns as f64 / wall_ns as f64;
        if !ratio.is_finite() {
            return (None, true);
        }
        (
            Some(ratio * 100.0),
            ratio >= SHORT_REQUEST_UNCERTAINTY_RATIO,
        )
    }
}

/// Hardware counter record for one query repetition.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct HardwareRepetitionRecord {
    /// Monotonic zero-based invocation sequence number within this session.
    pub(crate) seq: usize,
    /// Zero-based ClickBench query index (`0..=42`).
    pub(crate) query_id: usize,
    /// Zero-based repetition index within the query.
    pub(crate) run_idx: usize,
    /// Stable unique diagnostic repetition identity (`Q{query_id:02}-r{run_idx}-s{seq}`).
    pub(crate) repetition_id: String,
    /// Optional caller trace id associated with this repetition.
    pub(crate) trace_id: Option<String>,
    /// Whether the measured query request returned `Ok`.
    pub(crate) succeeded: bool,
    /// Collection status for this repetition.
    pub(crate) status: HardwareStatus,
    /// Reason when `status` is not `Complete`.
    pub(crate) reason: Option<String>,
    /// Measured request wall time in nanoseconds (immediately before/after awaited call).
    pub(crate) wall_ns: u64,
    /// `enable` acknowledgement latency in nanoseconds.
    pub(crate) enable_ack_ns: Option<u64>,
    /// `disable` acknowledgement latency in nanoseconds.
    pub(crate) disable_ack_ns: Option<u64>,
    /// Estimated boundary uncertainty percentage relative to `wall_ns`.
    pub(crate) boundary_uncertainty_pct: Option<f64>,
    /// `true` when synchronization uncertainty materially affects this short request.
    pub(crate) short_request_flagged: bool,
    /// `true` when any event reported `pcnt-running < 99.99`.
    pub(crate) multiplexed: bool,
    /// Minimum `pcnt-running` observed across counted frames in this window.
    pub(crate) min_pcnt_running: Option<f64>,
    /// Matching physical input rows when independently supplied (`None` for
    /// standalone `--hardware` runs that do not collect work diagnostics).
    pub(crate) matching_physical_input_rows: Option<u64>,
    /// Counter deltas reconstructed for this window.
    pub(crate) counters: HardwareCounterDelta,
    /// Derived hardware metrics computed from `counters` and `wall_ns`.
    pub(crate) derived: DerivedHardwareMetrics,
    /// Neutral comparison ratios against a matched reference hardware report,
    /// populated when `--control-hardware` is provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) comparison: Option<HardwareComparisonRatios>,
}

/// Complete `hardware_counters.json` artifact emitted for a `--hardware` run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct HardwareCountersReport {
    /// Artifact schema version.
    pub(crate) schema_version: u32,
    /// Explicit measurement scope.
    pub(crate) scope: String,
    /// UTC timestamp when the report was generated.
    pub(crate) generated_at: String,
    /// Serving PID attached by the collector, when available.
    pub(crate) server_pid: Option<u32>,
    /// Overall session status.
    pub(crate) status: HardwareStatus,
    /// Reason when the session was unavailable or degraded.
    pub(crate) reason: Option<String>,
    /// Host `perf` capabilities probed at session start.
    pub(crate) capabilities: HardwareCapabilities,
    /// Interval print period in milliseconds used for `-I`.
    pub(crate) interval_ms: u64,
    /// Empty-window overhead calibration captured before query repetitions.
    pub(crate) calibration: Option<EmptyWindowCalibration>,
    /// Per-repetition hardware counter windows in execution order.
    pub(crate) repetitions: Vec<HardwareRepetitionRecord>,
}

impl HardwareCountersReport {
    /// Loads a matched reference `hardware_counters.json` file and populates
    /// neutral comparison ratios (`InsR`, `CmR`, matched effective cores) on
    /// matching `(query_id, run_idx)` repetitions where both sides are
    /// `Complete`.
    ///
    /// # Errors
    ///
    /// Returns an error if the reference file cannot be read or fails JSON
    /// deserialization.
    pub(crate) fn apply_reference_file(&mut self, reference_path: &Path) -> Result<(), String> {
        let raw = fs::read_to_string(reference_path)
            .map_err(|err| format!("read control hardware {}: {err}", reference_path.display()))?;
        let reference: Self = serde_json::from_str(&raw)
            .map_err(|err| format!("parse control hardware {}: {err}", reference_path.display()))?;
        for rep in &mut self.repetitions {
            if rep.status != HardwareStatus::Complete {
                continue;
            }
            if let Some(ref_rep) = reference.repetitions.iter().find(|r| {
                r.query_id == rep.query_id
                    && r.run_idx == rep.run_idx
                    && r.status == HardwareStatus::Complete
            }) {
                rep.comparison = Some(HardwareComparisonRatios::compute(
                    &rep.counters,
                    rep.wall_ns,
                    &ref_rep.counters,
                    ref_rep.wall_ns,
                ));
            }
        }
        Ok(())
    }
}

/// Drained `disable` acknowledgement latency and counter qualification outcome.
type DrainedWindow = (
    Option<u64>,
    Result<(HardwareCounterDelta, Option<f64>), String>,
);

/// RAII window guard returned by [`HardwarePerfCollector::begin_window`].
///
/// Disables collection immediately upon [`Self::disable`], [`Self::finish`], or
/// early drop (for example, when an awaited request future is cancelled).
pub(super) struct ActiveWindowGuard<'a> {
    collector: &'a mut HardwarePerfCollector,
    seq: usize,
    query_id: usize,
    run_idx: usize,
    trace_id: Option<String>,
    enable_ack_ns: Option<u64>,
    started: Option<Instant>,
    wall_ns: Option<u64>,
    /// Drained disable acknowledgement and counter result held until publish.
    drained: Option<DrainedWindow>,
    finished: bool,
}

impl ActiveWindowGuard<'_> {
    /// Marks request execution start immediately before awaiting the request.
    pub(super) fn mark_request_start(&mut self) {
        self.started = Some(Instant::now());
    }

    /// Marks request execution completion immediately after the request returns.
    pub(super) fn mark_request_end(&mut self) {
        if let Some(started) = self.started.take() {
            let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.wall_ns = Some(ns);
        }
    }

    /// Immediately captures request end if unset, sends `disable`, and drains
    /// the window counters before the caller finalizes `succeeded`.
    pub(super) fn disable(&mut self) {
        if self.wall_ns.is_none() {
            self.mark_request_end();
        }
        if self.drained.is_none() {
            self.drained = Some(self.collector.disable_and_drain());
        }
    }

    /// Disables collection if needed and publishes one repetition record.
    fn commit(&mut self, succeeded: bool, rows: Option<u64>, dropped_early: bool) {
        self.disable();
        let Some(drained) = self.drained.take() else {
            return;
        };
        self.finished = true;
        self.collector.record_window(
            WindowCloseInput {
                seq: self.seq,
                query_id: self.query_id,
                run_idx: self.run_idx,
                trace_id: self.trace_id.take(),
                enable_ack_ns: self.enable_ack_ns,
                wall_ns: self.wall_ns.unwrap_or(0),
                succeeded,
                matching_physical_input_rows: rows,
                dropped_early,
            },
            drained,
        );
    }

    /// Disables collection (if not already disabled) and publishes the
    /// repetition record with its final validated `succeeded` outcome.
    pub(super) fn finish(mut self, succeeded: bool, matching_physical_input_rows: Option<u64>) {
        self.commit(succeeded, matching_physical_input_rows, false);
    }
}

impl Drop for ActiveWindowGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.commit(false, None, true);
        }
    }
}

struct WindowCloseInput {
    seq: usize,
    query_id: usize,
    run_idx: usize,
    trace_id: Option<String>,
    enable_ack_ns: Option<u64>,
    wall_ns: u64,
    succeeded: bool,
    matching_physical_input_rows: Option<u64>,
    dropped_early: bool,
}

/// Streaming decoder for `perf stat --control` acknowledgement frames (`ack\n\0`).
///
/// Handles partial reads split across arbitrary byte boundaries, multiple
/// frames in a single chunk, and trailing NUL bytes.
#[derive(Debug, Default)]
pub(super) struct AckDecoder {
    buf: Vec<u8>,
}

impl AckDecoder {
    /// Feeds raw `bytes` from the acknowledgement pipe and returns the number of
    /// complete `ack` frames decoded.
    ///
    /// # Errors
    ///
    /// Returns an error if a completed frame is not `ack` or unexpected non-NUL
    /// garbage precedes a frame delimiter.
    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<usize, String> {
        self.buf.extend_from_slice(bytes);
        let mut acks = 0_usize;
        loop {
            while self.buf.first() == Some(&0) {
                self.buf.remove(0);
            }
            let Some(newline_pos) = self.buf.iter().position(|&b| b == b'\n') else {
                if !self.buf.is_empty() && !b"ack".starts_with(&self.buf) {
                    let bad = String::from_utf8_lossy(&self.buf).into_owned();
                    self.buf.clear();
                    return Err(format!("malformed perf control ack frame: {bad:?}"));
                }
                break;
            };
            let frame: Vec<u8> = self.buf.drain(..=newline_pos).collect();
            let content = &frame[..frame.len() - 1];
            let trimmed = strip_trailing_cr(content);
            if trimmed != b"ack" {
                return Err(format!(
                    "unexpected perf control ack frame: {:?}",
                    String::from_utf8_lossy(trimmed)
                ));
            }
            while self.buf.first() == Some(&0) {
                self.buf.remove(0);
            }
            acks += 1;
        }
        Ok(acks)
    }

    /// Returns `true` when unconsumed non-NUL bytes remain buffered after decoding.
    #[must_use]
    pub(super) const fn has_pending(&self) -> bool {
        !self.buf.is_empty()
    }
}

/// One parsed JSON line from `perf stat -j`.
#[derive(Debug, Deserialize)]
struct PerfJsonRow {
    #[serde(default)]
    interval: Option<f64>,
    #[serde(rename = "counter-value")]
    counter_value: String,
    #[serde(default)]
    unit: String,
    event: String,
    #[serde(default, rename = "event-runtime")]
    event_runtime: Option<u64>,
    #[serde(default, rename = "pcnt-running")]
    pcnt_running: Option<f64>,
}

/// Canonical event slot extracted from `perf stat` JSON output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CounterEvent {
    Cycles,
    Instructions,
    Branches,
    BranchMisses,
    CacheReferences,
    CacheMisses,
    TaskClock,
    LlcLoads,
    LlcLoadMisses,
}

impl CounterEvent {
    /// Maps a `perf stat` event name (including `task-clock:u`) to its slot.
    #[must_use]
    pub(super) fn from_perf_name(name: &str) -> Option<Self> {
        let trimmed = name.trim();
        let base = trimmed.strip_suffix(":u").unwrap_or(trimmed);
        match base {
            "cycles" | "cpu-cycles" => Some(Self::Cycles),
            "instructions" => Some(Self::Instructions),
            "branches" | "branch-instructions" => Some(Self::Branches),
            "branch-misses" => Some(Self::BranchMisses),
            "cache-references" => Some(Self::CacheReferences),
            "cache-misses" => Some(Self::CacheMisses),
            "task-clock" => Some(Self::TaskClock),
            "LLC-loads" => Some(Self::LlcLoads),
            "LLC-load-misses" => Some(Self::LlcLoadMisses),
            _ => None,
        }
    }

    /// Returns `true` for the mandatory 7-event session set.
    #[must_use]
    pub(super) const fn is_required(self) -> bool {
        !matches!(self, Self::LlcLoads | Self::LlcLoadMisses)
    }

    /// Returns the canonical event name.
    #[must_use]
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Cycles => "cycles:u",
            Self::Instructions => "instructions:u",
            Self::Branches => "branches:u",
            Self::BranchMisses => "branch-misses:u",
            Self::CacheReferences => "cache-references:u",
            Self::CacheMisses => "cache-misses:u",
            Self::TaskClock => "task-clock",
            Self::LlcLoads => "LLC-loads:u",
            Self::LlcLoadMisses => "LLC-load-misses:u",
        }
    }
}

/// Parsed value of one `perf stat -j` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParsedCounterValue {
    /// Measured count (or nanoseconds for `task-clock`).
    Count(u64),
    /// Event was disabled or received zero runtime (`<not counted>`).
    NotCounted,
    /// Event is unsupported on this host (`<not supported>`).
    NotSupported,
}

/// Lifecycle state of one interval accumulation window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowPhase {
    AwaitingEnable,
    Enabled,
    DisabledAfterEnable,
}

/// Activity flags observed within the current interval tick timestamp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TickActivity {
    #[default]
    Idle,
    Active,
}

/// Parsed fields of one JSON object emitted by `perf stat -j`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ParsedPerfLine {
    /// Interval timestamp in seconds (present in `-I` mode).
    pub(super) interval: Option<f64>,
    /// Recognized canonical event slot, if tracked.
    pub(super) event: Option<CounterEvent>,
    /// Parsed count, `<not counted>`, or `<not supported>`.
    pub(super) value: ParsedCounterValue,
    /// Event runtime in nanoseconds reported by `perf`.
    pub(super) event_runtime: Option<u64>,
    /// Running percentage reported by `perf` (`< 100` indicates multiplexing).
    pub(super) pcnt_running: Option<f64>,
}

/// Accumulates interval rows for one `enable..disable` window and fails closed
/// on repeated enable markers, regressing timestamps, duplicate events within
/// an interval, incomplete active intervals, or unmeasured required events.
#[derive(Debug, Clone)]
pub(super) struct WindowAccumulator {
    expected_events: Vec<CounterEvent>,
    phase: WindowPhase,
    pre_enable_disabled_seen: bool,
    sums: BTreeMap<CounterEvent, u64>,
    unsupported: BTreeSet<CounterEvent>,
    counted_seen: BTreeSet<CounterEvent>,
    last_interval: Option<f64>,
    current_tick_seen: BTreeSet<CounterEvent>,
    current_tick_counted: BTreeSet<CounterEvent>,
    current_tick_not_counted: BTreeSet<CounterEvent>,
    current_tick_activity: TickActivity,
    min_pcnt_running: Option<f64>,
    /// First incomplete active-tick error deferred until window finalization.
    incomplete_tick_error: Option<String>,
}

impl WindowAccumulator {
    /// Creates an accumulator expecting `expected_events` per interval tick.
    #[must_use]
    pub(super) fn new(expected_events: Vec<CounterEvent>) -> Self {
        Self {
            expected_events,
            phase: WindowPhase::AwaitingEnable,
            pre_enable_disabled_seen: false,
            sums: BTreeMap::new(),
            unsupported: BTreeSet::new(),
            counted_seen: BTreeSet::new(),
            last_interval: None,
            current_tick_seen: BTreeSet::new(),
            current_tick_counted: BTreeSet::new(),
            current_tick_not_counted: BTreeSet::new(),
            current_tick_activity: TickActivity::Idle,
            min_pcnt_running: None,
            incomplete_tick_error: None,
        }
    }

    /// Records the first missing or uncounted expected event in an active tick
    /// without aborting stream draining.
    fn record_incomplete_active_tick(&mut self) {
        if self.current_tick_activity != TickActivity::Active
            || self.incomplete_tick_error.is_some()
        {
            return;
        }
        for ev in &self.expected_events {
            if self.unsupported.contains(ev) {
                continue;
            }
            if !self.current_tick_counted.contains(ev) {
                self.incomplete_tick_error = Some(format!(
                    "incomplete active perf interval: event '{}' missing or uncounted",
                    ev.name()
                ));
                return;
            }
        }
    }

    fn reset_tick(&mut self) {
        self.current_tick_seen.clear();
        self.current_tick_counted.clear();
        self.current_tick_not_counted.clear();
        self.current_tick_activity = TickActivity::Idle;
    }

    /// Processes one stderr line from `perf stat -j -I`.
    ///
    /// Returns `Ok(true)` once `Events enabled`, `Events disabled`, and a full
    /// post-disable `<not counted>` observation tick have all been consumed.
    /// Incomplete active ticks are recorded locally so the stream still drains
    /// to a synchronized disabled boundary before rejection at finalization.
    ///
    /// # Errors
    ///
    /// Returns an error on malformed JSON, repeated enable/disable markers,
    /// regressing interval timestamps, or duplicate event rows inside one
    /// interval.
    pub(super) fn ingest_line(&mut self, raw_line: &str) -> Result<bool, String> {
        let line = raw_line.trim();
        if line.is_empty() {
            return Ok(false);
        }
        if line == "Events enabled" {
            if self.phase != WindowPhase::AwaitingEnable {
                return Err("unexpected repeated 'Events enabled' marker in window".to_owned());
            }
            self.phase = WindowPhase::Enabled;
            self.reset_tick();
            return Ok(false);
        }
        if line == "Events disabled" {
            match self.phase {
                WindowPhase::AwaitingEnable => {
                    if self.pre_enable_disabled_seen {
                        return Err(
                            "unexpected repeated 'Events disabled' marker before enable".to_owned()
                        );
                    }
                    self.pre_enable_disabled_seen = true;
                }
                WindowPhase::Enabled => {
                    self.record_incomplete_active_tick();
                    self.phase = WindowPhase::DisabledAfterEnable;
                    // Keep `current_tick_seen` intact until the interval timestamp
                    // advances so duplicate counted rows at the same timestamp
                    // across the disable marker cannot be summed twice.
                    self.current_tick_counted.clear();
                    self.current_tick_not_counted.clear();
                    self.current_tick_activity = TickActivity::Idle;
                }
                WindowPhase::DisabledAfterEnable => {
                    return Err("unexpected repeated 'Events disabled' marker in window".to_owned());
                }
            }
            return Ok(false);
        }
        if !line.starts_with('{') {
            return Err(format!("malformed perf stat output line: {line}"));
        }

        let parsed = parse_perf_json_line(line)?;
        let Some(interval) = parsed.interval else {
            return Err(format!(
                "perf interval JSON line missing 'interval': {line}"
            ));
        };
        let Some(event) = parsed.event else {
            return Ok(false);
        };
        match self.last_interval {
            Some(prev) if interval < prev => {
                return Err(format!(
                    "perf interval timestamp regressed from {prev} to {interval}"
                ));
            }
            Some(prev) if interval.to_bits() != prev.to_bits() => {
                if self.phase != WindowPhase::AwaitingEnable {
                    self.record_incomplete_active_tick();
                }
                self.last_interval = Some(interval);
                self.reset_tick();
            }
            None => {
                self.last_interval = Some(interval);
                self.reset_tick();
            }
            Some(_) => {}
        }

        if self.phase == WindowPhase::AwaitingEnable {
            return Ok(false);
        }
        if !self.current_tick_seen.insert(event) {
            return Err(format!(
                "duplicate perf event '{}' in interval {interval}",
                event.name()
            ));
        }

        match parsed.value {
            ParsedCounterValue::Count(delta) => {
                self.current_tick_activity = TickActivity::Active;
                self.current_tick_counted.insert(event);
                let entry = self.sums.entry(event).or_insert(0);
                *entry = entry.saturating_add(delta);
                self.counted_seen.insert(event);
                if let Some(pcnt) = parsed.pcnt_running
                    && pcnt.is_finite()
                {
                    self.min_pcnt_running =
                        Some(self.min_pcnt_running.map_or(pcnt, |prev| prev.min(pcnt)));
                }
            }
            ParsedCounterValue::NotSupported => {
                self.unsupported.insert(event);
                self.current_tick_not_counted.insert(event);
            }
            ParsedCounterValue::NotCounted => {
                if parsed.event_runtime.unwrap_or(0) > 0 {
                    self.current_tick_activity = TickActivity::Active;
                }
                self.current_tick_not_counted.insert(event);
            }
        }

        if self.phase == WindowPhase::DisabledAfterEnable
            && self.current_tick_is_complete_disabled()
        {
            return Ok(true);
        }
        Ok(false)
    }

    fn current_tick_is_complete_disabled(&self) -> bool {
        if self.current_tick_activity == TickActivity::Active {
            return false;
        }
        !self.expected_events.is_empty()
            && self
                .expected_events
                .iter()
                .all(|ev| self.current_tick_not_counted.contains(ev))
    }

    fn validate_envelope(&self) -> Result<(), String> {
        match self.phase {
            WindowPhase::AwaitingEnable => {
                return Err("perf window missing 'Events enabled' marker".to_owned());
            }
            WindowPhase::Enabled => {
                return Err("perf window missing 'Events disabled' marker".to_owned());
            }
            WindowPhase::DisabledAfterEnable => {}
        }
        if !self.current_tick_is_complete_disabled() {
            return Err("perf window missing post-disable '<not counted>' observation".to_owned());
        }
        for ev in &self.expected_events {
            if ev.is_required() && self.unsupported.contains(ev) {
                return Err(format!(
                    "required perf event '{}' reported <not supported>",
                    ev.name()
                ));
            }
        }
        if let Some(err) = &self.incomplete_tick_error {
            return Err(err.clone());
        }
        Ok(())
    }

    fn build_delta(&self) -> HardwareCounterDelta {
        let value_for = |ev: CounterEvent| -> Option<u64> {
            if !self.expected_events.contains(&ev)
                || self.unsupported.contains(&ev)
                || !self.counted_seen.contains(&ev)
            {
                return None;
            }
            self.sums.get(&ev).copied()
        };
        HardwareCounterDelta {
            cycles: value_for(CounterEvent::Cycles),
            instructions: value_for(CounterEvent::Instructions),
            branches: value_for(CounterEvent::Branches),
            branch_misses: value_for(CounterEvent::BranchMisses),
            cache_references: value_for(CounterEvent::CacheReferences),
            cache_misses: value_for(CounterEvent::CacheMisses),
            task_clock_ns: value_for(CounterEvent::TaskClock),
            llc_loads: value_for(CounterEvent::LlcLoads),
            llc_load_misses: value_for(CounterEvent::LlcLoadMisses),
        }
    }

    /// Finalizes a request measurement window, rejecting any window where a
    /// required event was never actually counted or an active interval was
    /// incomplete (never coerces `<not counted>` into `Some(0)`).
    ///
    /// # Errors
    ///
    /// Returns an error if the window envelope is incomplete, any active tick
    /// omitted an expected event, a required event was unsupported, or any
    /// required event had no measured count.
    pub(super) fn finalize(self) -> Result<(HardwareCounterDelta, Option<f64>), String> {
        self.validate_envelope()?;
        for ev in &self.expected_events {
            if ev.is_required() && !self.counted_seen.contains(ev) {
                return Err(format!(
                    "required perf event '{}' was not counted during window",
                    ev.name()
                ));
            }
        }
        Ok((self.build_delta(), self.min_pcnt_running))
    }

    /// Finalizes an empty-window calibration sample, keeping uncounted idle
    /// events honestly as `None` instead of coercing them to `Some(0)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the window envelope is incomplete, an active tick
    /// omitted an expected event, or a required event reported `<not supported>`.
    fn finalize_empty_calibration(self) -> Result<HardwareCounterDelta, String> {
        self.validate_envelope()?;
        Ok(self.build_delta())
    }
}

/// Parses one JSON object emitted by `perf stat -j`.
///
/// # Errors
///
/// Returns an error if JSON decoding fails or a numeric value is negative,
/// non-finite, overflows `u64`, or uses an unknown unit.
pub(super) fn parse_perf_json_line(line: &str) -> Result<ParsedPerfLine, String> {
    let row: PerfJsonRow =
        serde_json::from_str(line).map_err(|err| format!("parse perf JSON line: {err}: {line}"))?;
    if let Some(interval) = row.interval
        && (!interval.is_finite() || interval < 0.0)
    {
        return Err(format!("invalid perf interval timestamp: {interval}"));
    }
    let event = CounterEvent::from_perf_name(&row.event);
    let raw_val = row.counter_value.trim();
    let value = if raw_val == "<not counted>" {
        ParsedCounterValue::NotCounted
    } else if raw_val == "<not supported>" {
        ParsedCounterValue::NotSupported
    } else {
        let cleaned = raw_val.replace(',', "");
        let num: f64 = cleaned
            .parse()
            .map_err(|err| format!("invalid perf counter value {raw_val:?}: {err}"))?;
        if !num.is_finite() || num < 0.0 {
            return Err(format!("out-of-range perf counter value {raw_val:?}"));
        }
        let scaled = if matches!(event, Some(CounterEvent::TaskClock)) {
            match row.unit.trim() {
                "msec" => num * 1_000_000.0,
                "usec" => num * 1_000.0,
                "sec" => num * 1_000_000_000.0,
                "nsec" | "" => num,
                other => {
                    return Err(format!("unexpected task-clock unit {other:?}"));
                }
            }
        } else {
            num
        };
        if !scaled.is_finite() || scaled < 0.0 {
            return Err(format!("perf counter value out of range: {raw_val:?}"));
        }
        let rounded: u64 = format!("{scaled:.0}")
            .parse()
            .map_err(|err| format!("perf counter value overflows u64 ({raw_val:?}): {err}"))?;
        ParsedCounterValue::Count(rounded)
    };
    Ok(ParsedPerfLine {
        interval: row.interval,
        event,
        value,
        event_runtime: row.event_runtime,
        pcnt_running: row.pcnt_running,
    })
}

/// Configuration knobs for starting [`HardwarePerfCollector`].
#[derive(Debug, Clone)]
pub(super) struct CollectorConfig {
    /// Interval print period in milliseconds passed to `perf stat -I`.
    pub(super) interval_ms: u64,
    /// Timeout waiting for `ping` readiness acknowledgement.
    pub(super) startup_timeout: Duration,
    /// Timeout waiting for `enable`, `disable`, or `stop` acknowledgement.
    pub(super) ack_timeout: Duration,
    /// Timeout waiting for a disabled-state interval flush observation.
    pub(super) drain_timeout: Duration,
    /// Graceful shutdown timeout before killing and reaping `perf`.
    pub(super) shutdown_timeout: Duration,
    /// Optional cancellation flag checked during bounded waits.
    pub(super) cancel: Arc<AtomicBool>,
    /// Optional override for the `perf` executable path (primarily for tests).
    pub(super) perf_override: Option<PathBuf>,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            interval_ms: DEFAULT_INTERVAL_MS,
            startup_timeout: STARTUP_TIMEOUT,
            ack_timeout: CONTROL_ACK_TIMEOUT,
            drain_timeout: DRAIN_TIMEOUT,
            shutdown_timeout: SHUTDOWN_TIMEOUT,
            cancel: Arc::new(AtomicBool::new(false)),
            perf_override: None,
        }
    }
}

struct ReaderHandle {
    done_rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl ReaderHandle {
    fn wait_bounded(&mut self, timeout: Duration) {
        if self.done_rx.recv_timeout(timeout).is_ok()
            && let Some(handle) = self.join.take()
        {
            let _ = handle.join();
        } else {
            // Detach without blocking if a killed wrapper's descendant retains the pipe.
            self.join.take();
        }
    }
}

/// Internal running `perf stat` child session.
struct ActivePerfSession {
    child: Child,
    ctl_tx: Option<ChildStdin>,
    ack_rx: mpsc::Receiver<io::Result<Vec<u8>>>,
    err_rx: mpsc::Receiver<io::Result<String>>,
    ack_decoder: AckDecoder,
    ack_reader: ReaderHandle,
    err_reader: ReaderHandle,
    expected_events: Vec<CounterEvent>,
    config: CollectorConfig,
    disabled_confirmed: bool,
}

impl ActivePerfSession {
    fn spawn(
        perf_path: &Path,
        pid: u32,
        capabilities: &HardwareCapabilities,
        config: CollectorConfig,
    ) -> Result<Self, String> {
        let event_arg = capabilities.enabled_events.join(",");
        let expected_events: Vec<CounterEvent> = capabilities
            .enabled_events
            .iter()
            .filter_map(|name| CounterEvent::from_perf_name(name))
            .collect();
        let mut child = Command::new(perf_path)
            .args([
                "stat",
                "-p",
                &pid.to_string(),
                "--delay=-1",
                "--control",
                "fd:0,1",
                "-e",
                &event_arg,
                "-j",
                "-I",
                &config.interval_ms.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("spawn {} stat -p {pid}: {err}", perf_path.display()))?;

        let Some(ctl_tx) = child.stdin.take() else {
            kill_and_reap(&mut child);
            return Err("perf child stdin pipe unavailable".to_owned());
        };
        let Some(ack_pipe) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err("perf child stdout ack pipe unavailable".to_owned());
        };
        let Some(err_pipe) = child.stderr.take() else {
            kill_and_reap(&mut child);
            return Err("perf child stderr data pipe unavailable".to_owned());
        };

        let (ack_tx, ack_rx) = mpsc::channel();
        let (ack_done_tx, ack_done_rx) = mpsc::channel();
        let ack_join = match std::thread::Builder::new()
            .name("perf-ack-reader".to_owned())
            .spawn(move || {
                read_chunk_loop(ack_pipe, ack_tx);
                let _ = ack_done_tx.send(());
            }) {
            Ok(handle) => handle,
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(format!("spawn perf ack reader: {err}"));
            }
        };

        let (err_tx, err_rx) = mpsc::channel();
        let (err_done_tx, err_done_rx) = mpsc::channel();
        let err_join = match std::thread::Builder::new()
            .name("perf-err-reader".to_owned())
            .spawn(move || {
                read_line_loop(err_pipe, err_tx);
                let _ = err_done_tx.send(());
            }) {
            Ok(handle) => handle,
            Err(err) => {
                kill_and_reap(&mut child);
                let _ = ack_done_rx.recv_timeout(config.shutdown_timeout);
                return Err(format!("spawn perf stderr reader: {err}"));
            }
        };

        let mut session = Self {
            child,
            ctl_tx: Some(ctl_tx),
            ack_rx,
            err_rx,
            ack_decoder: AckDecoder::default(),
            ack_reader: ReaderHandle {
                done_rx: ack_done_rx,
                join: Some(ack_join),
            },
            err_reader: ReaderHandle {
                done_rx: err_done_rx,
                join: Some(err_join),
            },
            expected_events,
            config,
            disabled_confirmed: false,
        };

        if let Err(err) = session.send_and_wait_ack("ping", session.config.startup_timeout, true) {
            session.shutdown_and_reap();
            return Err(format!("perf startup ping failed: {err}"));
        }
        if let Err(err) = session.wait_for_disabled_observation(session.config.startup_timeout) {
            session.shutdown_and_reap();
            return Err(format!("perf initial disabled observation failed: {err}"));
        }
        Ok(session)
    }

    fn check_cancelled(&self) -> Result<(), String> {
        if self.config.cancel.load(Ordering::Relaxed) {
            Err("perf collector cancelled".to_owned())
        } else {
            Ok(())
        }
    }

    fn send_and_wait_ack(
        &mut self,
        command: &str,
        timeout: Duration,
        check_cancel: bool,
    ) -> Result<u64, String> {
        if check_cancel {
            self.check_cancelled()?;
        }
        // Drain any already-queued ack bytes/frames before sending so a late
        // surplus ACK from a previous command cannot satisfy this command.
        loop {
            match self.ack_rx.try_recv() {
                Ok(Ok(extra)) => {
                    let extra_count = self.ack_decoder.push(&extra)?;
                    if extra_count > 0 || self.ack_decoder.has_pending() {
                        return Err(format!(
                            "perf control protocol desync before {command:?}: unexpected queued ack frame or bytes"
                        ));
                    }
                }
                Ok(Err(err)) => {
                    return Err(format!("perf ack pipe error before {command:?}: {err}"));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(format!("perf ack pipe closed before {command:?}"));
                }
            }
        }
        if self.ack_decoder.has_pending() {
            return Err(format!(
                "perf control protocol desync before {command:?}: unexpected pending ack bytes"
            ));
        }
        let started = Instant::now();
        let ctl = self
            .ctl_tx
            .as_mut()
            .ok_or_else(|| "perf control pipe closed".to_owned())?;
        ctl.write_all(command.as_bytes())
            .and_then(|()| ctl.write_all(b"\n"))
            .and_then(|()| ctl.flush())
            .map_err(|err| format!("write perf control command {command:?}: {err}"))?;

        let deadline = started + timeout;
        loop {
            if check_cancel {
                self.check_cancelled()?;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timed out waiting for perf ack to {command:?} after {timeout:?}"
                ));
            }
            let wait = (deadline - now).min(POLL_STEP);
            match self.ack_rx.recv_timeout(wait) {
                Ok(Ok(chunk)) => {
                    let count = self.ack_decoder.push(&chunk)?;
                    if count > 1 {
                        return Err(format!(
                            "perf control protocol desync on {command:?}: received {count} ack frames for 1 command"
                        ));
                    }
                    if count == 1 {
                        // Reject immediately buffered surplus ack frames.
                        while let Ok(Ok(extra)) = self.ack_rx.try_recv() {
                            let extra_count = self.ack_decoder.push(&extra)?;
                            if extra_count > 0 || self.ack_decoder.has_pending() {
                                return Err(format!(
                                    "perf control protocol desync on {command:?}: surplus ack frame queued"
                                ));
                            }
                        }
                        if self.ack_decoder.has_pending() {
                            return Err(format!(
                                "perf control protocol desync on {command:?}: trailing non-NUL bytes after ack"
                            ));
                        }
                        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                        return Ok(ns);
                    }
                }
                Ok(Err(err)) => {
                    return Err(format!("read perf ack pipe for {command:?}: {err}"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(format!(
                            "perf exited unexpectedly while awaiting ack to {command:?} ({status})"
                        ));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let exit = self
                        .child
                        .try_wait()
                        .ok()
                        .flatten()
                        .map_or_else(|| "unknown".to_owned(), |s| s.to_string());
                    return Err(format!(
                        "perf ack pipe closed while awaiting {command:?} (exit={exit})"
                    ));
                }
            }
        }
    }

    fn wait_for_disabled_observation(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut last_interval: Option<f64> = None;
        let mut seen_not_counted = BTreeSet::new();
        let mut saw_counted = false;
        let mut saw_nonzero_runtime = false;

        loop {
            self.check_cancelled()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timed out waiting for perf disabled-state observation after {timeout:?}"
                ));
            }
            let wait = (deadline - now).min(POLL_STEP);
            match self.err_rx.recv_timeout(wait) {
                Ok(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty()
                        || trimmed == "Events disabled"
                        || trimmed == "Events enabled"
                    {
                        seen_not_counted.clear();
                        saw_counted = false;
                        saw_nonzero_runtime = false;
                        continue;
                    }
                    if !trimmed.starts_with('{') {
                        return Err(format!("malformed perf disabled-state line: {trimmed}"));
                    }
                    let parsed = parse_perf_json_line(trimmed)?;
                    let Some(interval) = parsed.interval else {
                        return Err(format!(
                            "perf disabled-state line missing 'interval': {trimmed}"
                        ));
                    };
                    let Some(event) = parsed.event else {
                        continue;
                    };
                    match last_interval {
                        Some(prev) if interval < prev => {
                            return Err(format!(
                                "perf disabled-state timestamp regressed from {prev} to {interval}"
                            ));
                        }
                        Some(prev) if interval.to_bits() != prev.to_bits() => {
                            last_interval = Some(interval);
                            seen_not_counted.clear();
                            saw_counted = false;
                            saw_nonzero_runtime = false;
                        }
                        None => {
                            last_interval = Some(interval);
                        }
                        Some(_) => {}
                    }
                    match parsed.value {
                        ParsedCounterValue::Count(_) => {
                            saw_counted = true;
                        }
                        ParsedCounterValue::NotCounted => {
                            if parsed.event_runtime.unwrap_or(0) > 0 {
                                saw_nonzero_runtime = true;
                            }
                            seen_not_counted.insert(event);
                        }
                        ParsedCounterValue::NotSupported => {
                            seen_not_counted.insert(event);
                        }
                    }
                    if !saw_counted
                        && !saw_nonzero_runtime
                        && !self.expected_events.is_empty()
                        && self
                            .expected_events
                            .iter()
                            .all(|ev| seen_not_counted.contains(ev))
                    {
                        self.disabled_confirmed = true;
                        return Ok(());
                    }
                }
                Ok(Err(err)) => return Err(format!("read perf stderr: {err}")),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(format!(
                            "perf exited unexpectedly while awaiting disabled state ({status})"
                        ));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let exit = self
                        .child
                        .try_wait()
                        .ok()
                        .flatten()
                        .map_or_else(|| "unknown".to_owned(), |s| s.to_string());
                    return Err(format!(
                        "perf stderr closed while awaiting disabled state (exit={exit})"
                    ));
                }
            }
        }
    }

    fn drain_accumulator(
        &mut self,
        timeout: Duration,
        check_cancel: bool,
    ) -> Result<WindowAccumulator, String> {
        let mut accumulator = WindowAccumulator::new(self.expected_events.clone());
        let deadline = Instant::now() + timeout;
        loop {
            if check_cancel {
                self.check_cancelled()?;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timed out draining perf window counter delta after {timeout:?}"
                ));
            }
            let wait = (deadline - now).min(POLL_STEP);
            match self.err_rx.recv_timeout(wait) {
                Ok(Ok(line)) => {
                    if accumulator.ingest_line(&line)? {
                        self.disabled_confirmed = true;
                        return Ok(accumulator);
                    }
                }
                Ok(Err(err)) => return Err(format!("read perf stderr during window drain: {err}")),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(format!(
                            "perf exited unexpectedly during window drain ({status})"
                        ));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let exit = self
                        .child
                        .try_wait()
                        .ok()
                        .flatten()
                        .map_or_else(|| "unknown".to_owned(), |s| s.to_string());
                    return Err(format!(
                        "perf stderr closed during window drain (exit={exit})"
                    ));
                }
            }
        }
    }

    fn shutdown_and_reap(&mut self) {
        if self.ctl_tx.is_some() && self.child.try_wait().ok().flatten().is_none() {
            let _ = self.send_and_wait_ack("stop", self.config.shutdown_timeout, false);
        }
        self.ctl_tx.take();

        let deadline = Instant::now() + self.config.shutdown_timeout;
        let mut exited = false;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) => std::thread::sleep(POLL_STEP),
                Err(_) => break,
            }
        }
        if !exited {
            kill_and_reap(&mut self.child);
        }
        self.ack_reader.wait_bounded(self.config.shutdown_timeout);
        self.err_reader.wait_bounded(self.config.shutdown_timeout);
    }
}

impl Drop for ActivePerfSession {
    fn drop(&mut self) {
        self.shutdown_and_reap();
    }
}

/// Persistent benchmark-owned `perf stat` collector attached to one server PID.
pub(super) struct HardwarePerfCollector {
    server_pid: Option<u32>,
    capabilities: HardwareCapabilities,
    interval_ms: u64,
    status: HardwareStatus,
    reason: Option<String>,
    calibration: Option<EmptyWindowCalibration>,
    session: Option<ActivePerfSession>,
    next_seq: usize,
    repetitions: Vec<HardwareRepetitionRecord>,
}

impl HardwarePerfCollector {
    /// Starts a persistent delayed-start `perf stat` collector attached to
    /// `server_pid` with default settings, running capability probing and
    /// empty-window calibration.
    ///
    /// Never fails portable builds or test runs when `perf` is missing: returns
    /// an unavailable collector whose finalized report documents the reason.
    #[cfg(test)]
    #[must_use]
    pub(super) fn start(server_pid: Option<u32>) -> Self {
        Self::start_with_config(server_pid, CollectorConfig::default())
    }

    /// Starts a persistent delayed-start `perf stat` collector attached to
    /// `server_pid` using the caller's cancellation token.
    #[must_use]
    pub(super) fn start_with_cancel(server_pid: Option<u32>, cancel: Arc<AtomicBool>) -> Self {
        Self::start_with_config(
            server_pid,
            CollectorConfig {
                cancel,
                ..CollectorConfig::default()
            },
        )
    }

    /// Starts a persistent collector with explicit [`CollectorConfig`].
    #[must_use]
    pub(super) fn start_with_config(server_pid: Option<u32>, config: CollectorConfig) -> Self {
        let interval_ms = config.interval_ms;
        let Some(pid) = server_pid else {
            return Self {
                server_pid: None,
                capabilities: HardwareCapabilities::unavailable("serving PID unavailable"),
                interval_ms,
                status: HardwareStatus::Unavailable,
                reason: Some("serving PID unavailable".to_owned()),
                calibration: None,
                session: None,
                next_seq: 0,
                repetitions: Vec::new(),
            };
        };

        let capabilities = if let Some(override_path) = &config.perf_override {
            HardwareCapabilities {
                available: true,
                perf_path: Some(override_path.display().to_string()),
                perf_version: None,
                required_events: REQUIRED_EVENTS.iter().map(|s| (*s).to_owned()).collect(),
                llc_loads_supported: false,
                llc_load_misses_supported: false,
                enabled_events: REQUIRED_EVENTS.iter().map(|s| (*s).to_owned()).collect(),
                unavailable_reason: None,
            }
        } else {
            HardwareCapabilities::probe()
        };

        if !capabilities.available {
            let reason = capabilities
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| "perf unavailable".to_owned());
            return Self {
                server_pid: Some(pid),
                capabilities,
                interval_ms,
                status: HardwareStatus::Unavailable,
                reason: Some(reason),
                calibration: None,
                session: None,
                next_seq: 0,
                repetitions: Vec::new(),
            };
        }

        let Some(perf_path_str) = capabilities.perf_path.as_deref() else {
            return Self {
                server_pid: Some(pid),
                capabilities,
                interval_ms,
                status: HardwareStatus::Unavailable,
                reason: Some("resolved perf path missing".to_owned()),
                calibration: None,
                session: None,
                next_seq: 0,
                repetitions: Vec::new(),
            };
        };
        let perf_path = PathBuf::from(perf_path_str);

        let mut session = match ActivePerfSession::spawn(&perf_path, pid, &capabilities, config) {
            Ok(session) => session,
            Err(err) => {
                return Self {
                    server_pid: Some(pid),
                    capabilities,
                    interval_ms,
                    status: HardwareStatus::Failed,
                    reason: Some(err),
                    calibration: None,
                    session: None,
                    next_seq: 0,
                    repetitions: Vec::new(),
                };
            }
        };

        let calibration = match run_empty_window_calibration(&mut session, CALIBRATION_SAMPLES) {
            Ok(cal) => Some(cal),
            Err(err) => {
                session.shutdown_and_reap();
                return Self {
                    server_pid: Some(pid),
                    capabilities,
                    interval_ms,
                    status: HardwareStatus::Failed,
                    reason: Some(format!("empty-window calibration failed: {err}")),
                    calibration: None,
                    session: None,
                    next_seq: 0,
                    repetitions: Vec::new(),
                };
            }
        };

        Self {
            server_pid: Some(pid),
            capabilities,
            interval_ms,
            status: HardwareStatus::Complete,
            reason: None,
            calibration,
            session: Some(session),
            next_seq: 0,
            repetitions: Vec::new(),
        }
    }

    /// Returns the collector's current session status.
    #[cfg(test)]
    #[must_use]
    pub(super) const fn status(&self) -> HardwareStatus {
        self.status
    }

    /// Returns `true` while an active `perf stat` child session is attached.
    #[cfg(test)]
    #[must_use]
    pub(super) const fn has_active_session(&self) -> bool {
        self.session.is_some()
    }

    /// Aborts, kills, and reaps the attached `perf stat` child immediately so
    /// subsequent repetitions never execute with collection still active.
    fn abort_session(&mut self, reason: String) {
        if let Some(mut session) = self.session.take() {
            session.shutdown_and_reap();
        }
        self.status = HardwareStatus::Failed;
        self.reason = Some(reason);
    }

    /// Allocates a unique repetition sequence id, confirms disabled state,
    /// enables collection, consumes the acknowledgement, and returns an RAII
    /// [`ActiveWindowGuard`].
    pub(super) fn begin_window(
        &mut self,
        query_id: usize,
        run_idx: usize,
        trace_id: Option<String>,
    ) -> ActiveWindowGuard<'_> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let mut enable_ack_ns = None;

        if let Some(session) = self.session.as_mut() {
            let prep_res = if session.disabled_confirmed {
                Ok(())
            } else {
                session.wait_for_disabled_observation(session.config.drain_timeout)
            };
            match prep_res {
                Ok(()) => {
                    session.disabled_confirmed = false;
                    match session.send_and_wait_ack("enable", session.config.ack_timeout, true) {
                        Ok(ns) => enable_ack_ns = Some(ns),
                        Err(err) => self.abort_session(err),
                    }
                }
                Err(err) => self.abort_session(err),
            }
        }

        ActiveWindowGuard {
            collector: self,
            seq,
            query_id,
            run_idx,
            trace_id,
            enable_ack_ns,
            started: None,
            wall_ns: None,
            drained: None,
            finished: false,
        }
    }

    /// Immediately disables collection and drains the window delta, aborting
    /// on transport failure or cancellation while preserving a synchronized
    /// session when only counter qualification fails.
    fn disable_and_drain(&mut self) -> DrainedWindow {
        let Some(session) = self.session.as_mut() else {
            let err = self
                .reason
                .clone()
                .unwrap_or_else(|| "perf session unavailable".to_owned());
            return (None, Err(err));
        };
        let disable_ack_ns =
            match session.send_and_wait_ack("disable", session.config.ack_timeout, false) {
                Ok(ns) => ns,
                Err(err) => {
                    self.abort_session(err.clone());
                    return (None, Err(err));
                }
            };
        let acc = match session.drain_accumulator(session.config.drain_timeout, false) {
            Ok(acc) => acc,
            Err(err) => {
                self.abort_session(err.clone());
                return (Some(disable_ack_ns), Err(err));
            }
        };
        if session.config.cancel.load(Ordering::Relaxed) {
            let err = "perf collector cancelled during active window".to_owned();
            self.abort_session(err.clone());
            return (Some(disable_ack_ns), Err(err));
        }
        (Some(disable_ack_ns), acc.finalize())
    }

    /// Publishes one repetition record from a previously drained window.
    fn record_window(&mut self, input: WindowCloseInput, (disable_ack_ns, outcome): DrainedWindow) {
        let outcome = if input.dropped_early && outcome.is_ok() {
            Err("window dropped before completion".to_owned())
        } else {
            outcome
        };

        let repetition_id = format!("Q{:02}-r{}-s{}", input.query_id, input.run_idx, input.seq);
        let (boundary_uncertainty_pct, short_request_flagged) = self
            .calibration
            .as_ref()
            .map_or((None, false), |cal| cal.assess_window(input.wall_ns));

        let record = match outcome {
            Ok((counters, min_pcnt_running)) => {
                let multiplexed =
                    min_pcnt_running.is_some_and(|pcnt| pcnt < UNMULTIPLEXED_PCNT_FLOOR);
                let derived = DerivedHardwareMetrics::compute(
                    &counters,
                    input.wall_ns,
                    input.matching_physical_input_rows,
                );
                HardwareRepetitionRecord {
                    seq: input.seq,
                    query_id: input.query_id,
                    run_idx: input.run_idx,
                    repetition_id,
                    trace_id: input.trace_id,
                    succeeded: input.succeeded,
                    status: HardwareStatus::Complete,
                    reason: None,
                    wall_ns: input.wall_ns,
                    enable_ack_ns: input.enable_ack_ns,
                    disable_ack_ns,
                    boundary_uncertainty_pct,
                    short_request_flagged,
                    multiplexed,
                    min_pcnt_running,
                    matching_physical_input_rows: input.matching_physical_input_rows,
                    counters,
                    derived,
                    comparison: None,
                }
            }
            Err(reason) => {
                let status = if self.status == HardwareStatus::Unavailable {
                    HardwareStatus::Unavailable
                } else {
                    HardwareStatus::Failed
                };
                HardwareRepetitionRecord {
                    seq: input.seq,
                    query_id: input.query_id,
                    run_idx: input.run_idx,
                    repetition_id,
                    trace_id: input.trace_id,
                    succeeded: input.succeeded,
                    status,
                    reason: Some(reason),
                    wall_ns: input.wall_ns,
                    enable_ack_ns: input.enable_ack_ns,
                    disable_ack_ns,
                    boundary_uncertainty_pct,
                    short_request_flagged,
                    multiplexed: false,
                    min_pcnt_running: None,
                    matching_physical_input_rows: input.matching_physical_input_rows,
                    counters: HardwareCounterDelta::default(),
                    derived: DerivedHardwareMetrics::default(),
                    comparison: None,
                }
            }
        };

        self.repetitions.push(record);
    }

    /// Gracefully stops and reaps `perf stat`, returning the final report with
    /// honest aggregate status and the first failure reason when any repetition
    /// failed.
    pub(super) fn finalize(mut self) -> HardwareCountersReport {
        if let Some(mut session) = self.session.take() {
            session.shutdown_and_reap();
        }
        let (status, reason) = match (
            self.status,
            self.repetitions
                .iter()
                .find(|r| r.status != HardwareStatus::Complete),
        ) {
            (HardwareStatus::Unavailable, _) => (HardwareStatus::Unavailable, self.reason),
            (_, Some(failed)) => (
                HardwareStatus::Failed,
                failed.reason.clone().or(self.reason),
            ),
            (status, None) => (status, self.reason),
        };
        HardwareCountersReport {
            schema_version: HARDWARE_COUNTERS_SCHEMA_VERSION,
            scope: HARDWARE_SCOPE.to_owned(),
            generated_at: Utc::now().to_rfc3339(),
            server_pid: self.server_pid,
            status,
            reason,
            capabilities: self.capabilities,
            interval_ms: self.interval_ms,
            calibration: self.calibration,
            repetitions: self.repetitions,
        }
    }
}

/// Runs `samples` back-to-back empty `enable`..`disable` windows to quantify
/// boundary synchronization overhead and idle counter variation.
fn run_empty_window_calibration(
    session: &mut ActivePerfSession,
    samples: usize,
) -> Result<EmptyWindowCalibration, String> {
    let mut enable_ns = Vec::with_capacity(samples);
    let mut disable_ns = Vec::with_capacity(samples);
    let mut combined_ns = Vec::with_capacity(samples);
    let mut empty_cycles = Vec::with_capacity(samples);
    let mut empty_instructions = Vec::with_capacity(samples);
    let mut empty_task_clock_ns = Vec::with_capacity(samples);

    for _ in 0..samples {
        if !session.disabled_confirmed {
            session.wait_for_disabled_observation(session.config.drain_timeout)?;
        }
        session.disabled_confirmed = false;
        let en = session.send_and_wait_ack("enable", session.config.ack_timeout, true)?;
        let dis = session.send_and_wait_ack("disable", session.config.ack_timeout, false)?;
        let delta = session
            .drain_accumulator(session.config.drain_timeout, false)?
            .finalize_empty_calibration()?;
        enable_ns.push(en);
        disable_ns.push(dis);
        combined_ns.push(en.saturating_add(dis));
        if let Some(v) = delta.cycles {
            empty_cycles.push(v);
        }
        if let Some(v) = delta.instructions {
            empty_instructions.push(v);
        }
        if let Some(v) = delta.task_clock_ns {
            empty_task_clock_ns.push(v);
        }
    }

    Ok(EmptyWindowCalibration {
        samples,
        enable_ack_min_ns: enable_ns.iter().copied().min(),
        enable_ack_median_ns: median_u64(&mut enable_ns),
        enable_ack_max_ns: enable_ns.iter().copied().max(),
        disable_ack_min_ns: disable_ns.iter().copied().min(),
        disable_ack_median_ns: median_u64(&mut disable_ns),
        disable_ack_max_ns: disable_ns.iter().copied().max(),
        boundary_overhead_median_ns: median_u64(&mut combined_ns),
        boundary_overhead_max_ns: combined_ns.iter().copied().max(),
        empty_cycles_median: median_u64(&mut empty_cycles),
        empty_cycles_max: empty_cycles.iter().copied().max(),
        empty_instructions_median: median_u64(&mut empty_instructions),
        empty_instructions_max: empty_instructions.iter().copied().max(),
        empty_task_clock_ns_median: median_u64(&mut empty_task_clock_ns),
        empty_task_clock_ns_max: empty_task_clock_ns.iter().copied().max(),
    })
}

/// Standard filename for the hardware counter artifact written under `profiles/`.
pub(crate) const HARDWARE_COUNTERS_FILENAME: &str = "hardware_counters.json";

/// Writes `hardware_counters.json` into `profiles_dir`.
///
/// # Errors
///
/// Returns an error if the directory cannot be created or JSON serialization or
/// file write fails.
pub(crate) fn write_hardware_counters_json(
    profiles_dir: &Path,
    report: &HardwareCountersReport,
) -> Result<PathBuf, String> {
    fs::create_dir_all(profiles_dir)
        .map_err(|err| format!("create profiles dir {}: {err}", profiles_dir.display()))?;
    let path = profiles_dir.join(HARDWARE_COUNTERS_FILENAME);
    let json = serde_json::to_string_pretty(report)
        .map_err(|err| format!("serialize {HARDWARE_COUNTERS_FILENAME}: {err}"))?;
    fs::write(&path, json).map_err(|err| format!("write {}: {err}", path.display()))?;
    Ok(path)
}

/// Renders the Markdown hardware diagnostics section appended to `summary.md`.
#[must_use]
pub(crate) fn render_hardware_markdown(report: &HardwareCountersReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\n## Hardware Counters\n");
    let _ = writeln!(out, "- **Scope:** {}", report.scope);
    let _ = writeln!(out, "- **Status:** `{:?}`", report.status);
    if let Some(pid) = report.server_pid {
        let _ = writeln!(out, "- **Server PID:** `{pid}`");
    }
    if let Some(ver) = &report.capabilities.perf_version {
        let _ = writeln!(out, "- **perf:** `{ver}`");
    }
    let _ = writeln!(
        out,
        "- **LLC events:** `LLC-loads:u`={}, `LLC-load-misses:u`={}",
        if report.capabilities.llc_loads_supported {
            "supported"
        } else {
            "unsupported (None)"
        },
        if report.capabilities.llc_load_misses_supported {
            "supported"
        } else {
            "unsupported (None)"
        },
    );
    if let Some(reason) = &report.reason {
        let _ = writeln!(out, "- **Note:** {reason}");
    }
    if let Some(cal) = &report.calibration {
        let fmt_us = |opt: Option<u64>| {
            opt.map_or_else(
                || "-".to_owned(),
                |ns| format!("{:.1} µs", ns as f64 / 1_000.0),
            )
        };
        let _ = writeln!(
            out,
            "- **Empty-window calibration ({} samples):** enable median/max = {}/{}, disable median/max = {}/{}, boundary median/max = {}/{}, empty cycles median/max = {}/{}, empty instructions median/max = {}/{}",
            cal.samples,
            fmt_us(cal.enable_ack_median_ns),
            fmt_us(cal.enable_ack_max_ns),
            fmt_us(cal.disable_ack_median_ns),
            fmt_us(cal.disable_ack_max_ns),
            fmt_us(cal.boundary_overhead_median_ns),
            fmt_us(cal.boundary_overhead_max_ns),
            fmt_opt_u64(cal.empty_cycles_median),
            fmt_opt_u64(cal.empty_cycles_max),
            fmt_opt_u64(cal.empty_instructions_median),
            fmt_opt_u64(cal.empty_instructions_max),
        );
    }

    if report.repetitions.is_empty() {
        return out;
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Rep | Status | Wall (ms) | Cycles | Instructions | IPC | Branch Miss % | Cache Miss % | Eff. Cores | LLC Loads | LLC Misses | Uncert % | Flags |"
    );
    let _ = writeln!(
        out,
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|"
    );

    for rep in &report.repetitions {
        let pct =
            |v: Option<f64>| v.map_or_else(|| "-".to_owned(), |x| format!("{:.2}%", x * 100.0));
        let mut flags = Vec::new();
        if rep.short_request_flagged {
            flags.push("short-window");
        }
        if rep.multiplexed {
            flags.push("multiplexed");
        }
        if !rep.succeeded {
            flags.push("query-error");
        }
        let flags_str = if flags.is_empty() {
            "-".to_owned()
        } else {
            flags.join(",")
        };
        let _ = writeln!(
            out,
            "| {} | {:?} | {:.2} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            rep.repetition_id,
            rep.status,
            rep.wall_ns as f64 / 1_000_000.0,
            fmt_opt_u64(rep.counters.cycles),
            fmt_opt_u64(rep.counters.instructions),
            fmt_opt_f64(rep.derived.ipc, 2),
            pct(rep.derived.branch_miss_rate),
            pct(rep.derived.cache_miss_rate),
            fmt_opt_f64(rep.derived.effective_cores, 2),
            fmt_opt_u64(rep.counters.llc_loads),
            fmt_opt_u64(rep.counters.llc_load_misses),
            rep.boundary_uncertainty_pct
                .map_or_else(|| "-".to_owned(), |p| format!("{p:.2}%")),
            flags_str,
        );
    }
    let has_cmp = report.repetitions.iter().any(|r| r.comparison.is_some());
    if has_cmp {
        let _ = writeln!(out, "\n### Hardware Comparison vs Control\n");
        let _ = writeln!(out, "| Rep | InsR | CmR | Cand Cores | Ref Cores |");
        let _ = writeln!(out, "|---|---:|---:|---:|---:|");
        for rep in &report.repetitions {
            if let Some(cmp) = &rep.comparison {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} |",
                    rep.repetition_id,
                    fmt_opt_f64(cmp.ins_ratio, 2),
                    fmt_opt_f64(cmp.cm_ratio, 2),
                    fmt_opt_f64(cmp.candidate_effective_cores, 2),
                    fmt_opt_f64(cmp.ref_effective_cores, 2),
                );
            }
        }
    }
    out
}

/// Computes `numerator / denominator`, returning `None` on missing inputs, zero
/// denominators, or non-finite results.
#[must_use]
fn ratio_u64(numerator: Option<u64>, denominator: Option<u64>) -> Option<f64> {
    let num = numerator?;
    let den = denominator?;
    if den == 0 {
        return None;
    }
    let val = num as f64 / den as f64;
    val.is_finite().then_some(val)
}

fn median_u64(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        Some(values[mid - 1].midpoint(values[mid]))
    } else {
        Some(values[mid])
    }
}

fn strip_trailing_cr(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no diagnostic output")
        .to_owned()
}

fn find_perf_binary() -> Option<PathBuf> {
    let default = PathBuf::from("/usr/bin/perf");
    if default.is_file() {
        return Some(default);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("perf");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn probe_events_output(
    perf_path: &Path,
    event_arg: &str,
    expected: &[CounterEvent],
    timeout: Duration,
) -> Result<(), String> {
    let output = run_bounded_output(
        perf_path,
        &["stat", "-j", "-e", event_arg, "--", "true"],
        timeout,
    )?;
    validate_probe_output(&output, expected)
}

pub(super) struct BoundedOutput {
    pub(super) success: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_pipe_collector(
    pipe: Option<impl Read + Send + 'static>,
    name: &str,
) -> Result<mpsc::Receiver<String>, String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = pipe {
                let _ = r.read_to_end(&mut buf);
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        })
        .map_err(|err| format!("spawn {name} thread: {err}"))?;
    Ok(rx)
}

fn run_bounded_output(
    program: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<BoundedOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("spawn {}: {err}", program.display()))?;

    let stdout_rx = match spawn_pipe_collector(child.stdout.take(), "perf-probe-stdout") {
        Ok(rx) => rx,
        Err(err) => {
            kill_and_reap(&mut child);
            return Err(err);
        }
    };
    let stderr_rx = match spawn_pipe_collector(child.stderr.take(), "perf-probe-stderr") {
        Ok(rx) => rx,
        Err(err) => {
            kill_and_reap(&mut child);
            return Err(err);
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_STEP),
            Ok(None) => {
                kill_and_reap(&mut child);
                return Err(format!("{} timed out after {timeout:?}", program.display()));
            }
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(format!("wait {}: {err}", program.display()));
            }
        }
    };

    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(SHUTDOWN_TIMEOUT);
    let stdout = stdout_rx.recv_timeout(remaining).unwrap_or_default();
    let stderr = stderr_rx.recv_timeout(SHUTDOWN_TIMEOUT).unwrap_or_default();
    Ok(BoundedOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

fn read_chunk_loop(mut reader: impl Read, tx: mpsc::Sender<io::Result<Vec<u8>>>) {
    let mut buf = [0_u8; 256];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.send(Ok(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                let _ = tx.send(Err(err));
                break;
            }
        }
    }
}

fn read_line_loop(reader: impl Read, tx: mpsc::Sender<io::Result<String>>) {
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        match buf_reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if tx.send(Ok(std::mem::take(&mut line))).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                let _ = tx.send(Err(err));
                break;
            }
        }
    }
}

#[cfg(test)]
#[path = "hardware_perf_tests.rs"]
mod tests;
