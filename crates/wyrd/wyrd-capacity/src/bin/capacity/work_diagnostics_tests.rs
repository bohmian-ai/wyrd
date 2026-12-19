//! Unit tests for ClickBench CPU diagnostic query-work capture boundaries.

use std::collections::BTreeSet;
use std::path::PathBuf;

use wyrd_capacity::profile::{ProfileMode, ProfileNote};
use wyrd_capacity::release_server::Host;

use super::{
    ClickBenchConfig, ClickBenchMode, ClickBenchRunMode, ClickBenchRunner, LoadMetrics,
    QueryTiming, ReportContext, build_result_json, clickbench_server_env, publish_and_qualify,
    render_diagnostics_console_table, render_summary_markdown,
};

/// Environment variable that opts a launched `wyrd-server` into Oracle
/// query-work diagnostic collection during CPU-profiled ClickBench runs.
const ORACLE_WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

fn sample_load_metrics() -> LoadMetrics {
    LoadMetrics {
        load_time_secs: 12.5,
        rows_loaded: 100_000,
        rows_per_sec: 8_000.0,
        data_size_bytes: 64 * 1024 * 1024,
        published_objects: 2,
        live_vortex_bytes: 64 * 1024 * 1024,
        live_vortex_objects: 2,
        live_parquet_bytes: 0,
        live_parquet_objects: 0,
        total_disk_bytes: 64 * 1024 * 1024,
        total_vortex_bytes: 64 * 1024 * 1024,
        total_vortex_objects: 2,
        storage_format: "vortex".to_owned(),
    }
}

fn sample_config(profile: Option<ProfileMode>) -> ClickBenchConfig {
    let mode = match profile {
        None => ClickBenchMode::Default,
        Some(ProfileMode::Cpu) => ClickBenchMode::ProfileCpu,
        Some(ProfileMode::Heap) => ClickBenchMode::ProfileHeap,
        Some(ProfileMode::Both) => ClickBenchMode::Diagnostics,
    };
    ClickBenchConfig {
        files: 5,
        queries: Some(vec![0]),
        runs: 3,
        data_dir: PathBuf::from("/tmp/hits"),
        keep_state: None,
        reuse_state: None,
        run_mode: ClickBenchRunMode::Full,
        verify: true,
        tuned: false,
        allow_dirty: false,
        mode,
        run_id: None,
        reuse_regime: None,
        control_diagnostics: None,
    }
}

fn sample_host() -> Host {
    Host {
        cpu_model: "Test CPU".to_owned(),
        cpus: 16,
        memory_bytes: 32 * (1 << 30),
        os: "Linux",
        os_version: "6.0".to_owned(),
        arch: "x86_64",
    }
}

fn sample_timings() -> Vec<QueryTiming> {
    vec![QueryTiming {
        query_id: 0,
        sql: "SELECT COUNT(*) FROM bifrost.datasets.hits".to_owned(),
        run_secs: vec![Some(0.015), Some(0.004), Some(0.003)],
        rows: Some(1),
        error: None,
        rss: None,
        run_trace_ids: vec![None, None, None],
        run_cancelled: vec![false, false, false],
        run_errors: vec![None, None, None],
        run_rows: vec![None, None, None],
        sample_col_names: None,
    }]
}

/// Registers each `(query_id, run_idx, trace_id)` repetition, ingests
/// `lines`, and returns the finalized report.
fn collect_report(
    repetitions: &[(usize, usize, &str)],
    lines: &[String],
) -> super::work_diagnostics::WorkDiagnosticsReport {
    let mut collector = super::work_diagnostics::WorkDiagnosticsCollector::new();
    for &(query_id, run_idx, trace_id) in repetitions {
        collector.register_repetition(query_id, run_idx, trace_id.to_owned());
    }
    collector.ingest_log_lines(lines.iter().map(String::as_str));
    collector.finalize()
}

/// Every mandatory producer counter a settled `QueryProfile::drop` record
/// carries: the eleven work counters, six substrate counters, and four stage
/// timings.
const MANDATORY_COUNTERS: [&str; 21] = [
    "prepared_tiles_consumed",
    "generic_decode_spans",
    "code_domain_rows",
    "deferred_materializations",
    "full_string_fallback_rows",
    "fused_distinct_rider_rows",
    "two_pass_admitted_keys",
    "two_pass_eliminated_rows",
    "two_pass_declined",
    "topk_payload_rows_gathered",
    "unordered_limit_locked_groups",
    "scans_built",
    "files_opened",
    "segments_scanned",
    "bytes_read",
    "hashes_computed",
    "dict_slices_materialized",
    "scan_schedule_ns",
    "decode_ns",
    "ingest_ns",
    "merge_ns",
];

/// Returns the settled record `line` completed with an explicit zero for
/// every mandatory counter neither it nor the `supplied` profile line names,
/// as `name=0` on a text line or `"name":0` inside a JSON line's `fields`.
fn fill_mandatory(line: &str, supplied: &str) -> String {
    let named = |name: &str| {
        [line, supplied]
            .iter()
            .any(|text| text.contains(&format!("{name}=")) || text.contains(&format!("\"{name}\"")))
    };
    let (mut filled, json) = match line.strip_suffix("}}") {
        Some(body) => (body.to_owned(), true),
        None => (line.to_owned(), false),
    };
    for name in MANDATORY_COUNTERS.into_iter().filter(|name| !named(name)) {
        let field = if json {
            format!(",\"{name}\":0")
        } else {
            format!(" {name}=0")
        };
        filled.push_str(&field);
    }
    if json {
        filled.push_str("}}");
    }
    filled
}

/// Returns the settled `evidence_status=complete` record for `trace_id`,
/// logged at `timestamp`, that the `supplied` profile line completes.
fn settled_complete(timestamp: &str, trace_id: &str, supplied: &str) -> String {
    fill_mandatory(
        &format!(
            "{timestamp}  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_id} evidence_status=complete"
        ),
        supplied,
    )
}

/// Calls `f` with a verified, clean report context for `timings` under
/// `profile`.
fn with_report_context<R>(
    timings: &[QueryTiming],
    profile: Option<ProfileMode>,
    f: impl FnOnce(&ReportContext<'_>) -> R,
) -> R {
    let (load, host) = (sample_load_metrics(), sample_host());
    let (config, profile_note) = (sample_config(profile), ProfileNote::default());
    f(&ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &config,
        load: &load,
        timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    })
}

/// In-memory `tracing_subscriber::fmt` writer shared with the test.
#[derive(Clone, Default)]
struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLog {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

/// Returns the plain-text `tracing_subscriber::fmt` lines `emit` logs.
///
/// # Panics
///
/// Panics when the capture lock is poisoned or the output is not UTF-8.
fn capture_tracing(emit: impl FnOnce()) -> Vec<String> {
    let log = CapturedLog::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, emit);
    let captured = log.0.lock().expect("log lock").clone();
    let text = String::from_utf8(captured).expect("captured tracing output is UTF-8");
    text.lines().map(str::to_owned).collect()
}

/// Emits the `QueryProfile::drop` settled record for `trace_id` with
/// `status`, the eleven work counters `work` in summary column order, and
/// every substrate counter and stage timing at zero.
fn emit_settled_profile(trace_id: &str, status: &str, work: [u64; 11]) {
    tracing::info!(
        target: "bifrost_oracle::oracle::profile",
        trace_id = %trace_id,
        evidence_status = %status,
        prepared_tiles_consumed = work[0],
        generic_decode_spans = work[1],
        code_domain_rows = work[2],
        deferred_materializations = work[3],
        full_string_fallback_rows = work[4],
        fused_distinct_rider_rows = work[5],
        two_pass_admitted_keys = work[6],
        two_pass_eliminated_rows = work[7],
        two_pass_declined = work[8],
        topk_payload_rows_gathered = work[9],
        unordered_limit_locked_groups = work[10],
        scans_built = 0_u64,
        files_opened = 0_u64,
        segments_scanned = 0_u64,
        bytes_read = 0_u64,
        hashes_computed = 0_u64,
        dict_slices_materialized = 0_u64,
        scan_schedule_ns = 0_u64,
        decode_ns = 0_u64,
        ingest_ns = 0_u64,
        merge_ns = 0_u64,
        "Oracle query work diagnostics"
    );
}

/// Asserts `report` survives a `work_diagnostics.json` write and re-read.
///
/// # Panics
///
/// Panics when the artifact cannot be written, read, or parsed, or parses
/// to a different report.
fn assert_json_round_trip(report: &super::work_diagnostics::WorkDiagnosticsReport) {
    let dir = tempfile::tempdir().expect("tempdir for work_diagnostics.json");
    let json_path = super::work_diagnostics::write_work_diagnostics_json(dir.path(), report)
        .expect("write work_diagnostics.json");
    let parsed: super::work_diagnostics::WorkDiagnosticsReport =
        serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read artifact"))
            .expect("parse work_diagnostics.json");
    assert_eq!(&parsed, report);
}

/// Asserts `text` contains every one of `rows`.
///
/// # Panics
///
/// Panics naming the first row `text` lacks.
fn assert_contains_rows(text: &str, rows: &[&str]) {
    for row in rows {
        assert!(text.contains(row), "missing {row:?} in:\n{text}");
    }
}

/// Renders the CPU-profiled run summary carrying `report`'s work
/// diagnostics.
fn cpu_summary_markdown(report: &super::work_diagnostics::WorkDiagnosticsReport) -> String {
    let (load, host, timings) = (sample_load_metrics(), sample_host(), sample_timings());
    let (profile_note, config) = (
        ProfileNote::default(),
        sample_config(Some(ProfileMode::Cpu)),
    );
    super::render_summary_markdown_with_diagnostics(
        &ReportContext {
            host: &host,
            commit: "deadbeef",
            dirty: false,
            config: &config,
            load: &load,
            timings: &timings,
            profile_note: &profile_note,
            verified: true,
            failures: &[],
        },
        Some(report),
    )
}

/// Builds complete-record counts carrying the eleven work-diagnostic counters in
/// summary column order, every substrate counter and stage timing explicitly
/// `0`, and RSS unknown.
fn phase3_counts(values: [u64; 11]) -> super::work_diagnostics::WorkCounts {
    let [
        prepared_tiles_consumed,
        generic_decode_spans,
        code_domain_rows,
        deferred_materializations,
        full_string_fallback_rows,
        fused_distinct_rider_rows,
        two_pass_admitted_keys,
        two_pass_eliminated_rows,
        two_pass_declined,
        topk_payload_rows_gathered,
        unordered_limit_locked_groups,
    ] = values.map(Some);
    super::work_diagnostics::WorkCounts {
        prepared_tiles_consumed,
        generic_decode_spans,
        code_domain_rows,
        deferred_materializations,
        full_string_fallback_rows,
        fused_distinct_rider_rows,
        two_pass_admitted_keys,
        two_pass_eliminated_rows,
        two_pass_declined,
        topk_payload_rows_gathered,
        unordered_limit_locked_groups,
        scans_built: Some(0),
        files_opened: Some(0),
        segments_scanned: Some(0),
        bytes_read: Some(0),
        hashes_computed: Some(0),
        dict_slices_materialized: Some(0),
        scan_schedule_ns: Some(0),
        decode_ns: Some(0),
        ingest_ns: Some(0),
        merge_ns: Some(0),
        ..Default::default()
    }
}

/// Returns `counts`' six substrate counters and four stage timings in
/// console column order.
const fn substrate_counts(counts: &super::work_diagnostics::WorkCounts) -> [Option<u64>; 10] {
    [
        counts.scans_built,
        counts.files_opened,
        counts.segments_scanned,
        counts.bytes_read,
        counts.hashes_computed,
        counts.dict_slices_materialized,
        counts.scan_schedule_ns,
        counts.decode_ns,
        counts.ingest_ns,
        counts.merge_ns,
    ]
}

/// Builds a one-row timing for `query_id` running `sql` once per entry of
/// `run_secs`.
fn query_timing(query_id: usize, sql: &str, run_secs: Vec<Option<f64>>) -> QueryTiming {
    QueryTiming {
        query_id,
        sql: sql.to_owned(),
        run_rows: vec![None; run_secs.len()],
        run_trace_ids: vec![None; run_secs.len()],
        run_cancelled: vec![false; run_secs.len()],
        run_errors: vec![None; run_secs.len()],
        run_secs,
        rows: Some(1),
        error: None,
        rss: None,
        sample_col_names: None,
    }
}

/// Verifies that [`clickbench_server_env`] enables
/// `WYRD_ORACLE_WORK_DIAGNOSTICS=1` if and only if work diagnostics are active
/// (`ClickBenchMode::Diagnostics` or `ClickBenchMode::ProfileCpu`), leaving it
/// unset for unprofiled, heap-only, allocation-only, and hardware runs.
#[test]
fn work_diagnostics_env_enabled_only_for_cpu_profile() {
    let cpu_default = clickbench_server_env(false, ClickBenchMode::ProfileCpu);
    assert!(
        cpu_default.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")),
        "CPU diagnostic launch must set {ORACLE_WORK_DIAGNOSTICS_ENV}=1; got {cpu_default:?}"
    );
    assert!(
        !cpu_default
            .iter()
            .any(|(k, _)| *k == "WYRD_METRICS_BENCHMARK_SNAPSHOT"),
        "CPU-only diagnostic launch must not enable benchmark snapshot endpoint; got {cpu_default:?}"
    );

    let cpu_tuned = clickbench_server_env(true, ClickBenchMode::ProfileCpu);
    assert!(
        cpu_tuned.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")),
        "tuned CPU diagnostic launch must set {ORACLE_WORK_DIAGNOSTICS_ENV}=1; got {cpu_tuned:?}"
    );

    let diag_only = clickbench_server_env(false, ClickBenchMode::Diagnostics);
    assert!(
        diag_only.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")),
        "--diagnostics launch must set {ORACLE_WORK_DIAGNOSTICS_ENV}=1; got {diag_only:?}"
    );
    assert!(
        !diag_only
            .iter()
            .any(|(k, _)| *k == "WYRD_METRICS_BENCHMARK_SNAPSHOT"),
        "--diagnostics alone must not enable benchmark snapshot endpoint; got {diag_only:?}"
    );

    for (label, env) in [
        (
            "unprofiled default",
            clickbench_server_env(false, ClickBenchMode::Default),
        ),
        (
            "unprofiled tuned",
            clickbench_server_env(true, ClickBenchMode::Default),
        ),
        (
            "heap-only default",
            clickbench_server_env(false, ClickBenchMode::ProfileHeap),
        ),
        (
            "heap-only tuned",
            clickbench_server_env(true, ClickBenchMode::ProfileHeap),
        ),
        (
            "allocations default",
            clickbench_server_env(false, ClickBenchMode::Allocations),
        ),
        (
            "hardware default",
            clickbench_server_env(false, ClickBenchMode::Hardware),
        ),
    ] {
        assert!(
            !env.iter().any(|(k, _)| *k == ORACLE_WORK_DIAGNOSTICS_ENV),
            "{label} run must leave {ORACLE_WORK_DIAGNOSTICS_ENV} unset; got {env:?}"
        );
    }
}

/// Verifies that enabling CPU diagnostic profiling leaves the official
/// `result.json` schema (both top-level keys and `wyrd` metadata keys)
/// unchanged so diagnostic work records stay beside CPU profile artifacts.
#[test]
fn work_diagnostics_preserves_official_result_json_schema() {
    let load = sample_load_metrics();
    let host = sample_host();
    let timings = sample_timings();
    let profile_note = ProfileNote::default();

    let unprofiled_cfg = sample_config(None);
    let unprofiled_ctx = ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &unprofiled_cfg,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    };
    let unprofiled_val =
        serde_json::to_value(build_result_json(&unprofiled_ctx)).expect("serialize unprofiled");

    let cpu_cfg = sample_config(Some(ProfileMode::Cpu));
    let cpu_ctx = ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &cpu_cfg,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    };
    let cpu_val = serde_json::to_value(build_result_json(&cpu_ctx)).expect("serialize cpu");

    let top_keys_unprofiled: BTreeSet<&str> = unprofiled_val
        .as_object()
        .expect("top-level object")
        .keys()
        .map(String::as_str)
        .collect();
    let top_keys_cpu: BTreeSet<&str> = cpu_val
        .as_object()
        .expect("top-level object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        top_keys_cpu, top_keys_unprofiled,
        "CPU diagnostic profiling must not add or remove top-level result.json keys"
    );

    let expected_top: BTreeSet<&str> = [
        "system",
        "date",
        "machine",
        "cluster_size",
        "comment",
        "tags",
        "load_time",
        "data_size",
        "result",
        "wyrd",
    ]
    .into_iter()
    .collect();
    assert_eq!(top_keys_cpu, expected_top);

    let wyrd_keys_unprofiled: BTreeSet<&str> = unprofiled_val["wyrd"]
        .as_object()
        .expect("wyrd metadata object")
        .keys()
        .map(String::as_str)
        .collect();
    let wyrd_keys_cpu: BTreeSet<&str> = cpu_val["wyrd"]
        .as_object()
        .expect("wyrd metadata object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        wyrd_keys_cpu, wyrd_keys_unprofiled,
        "CPU diagnostic profiling must not add work-count fields to result.json wyrd metadata"
    );
}

/// Verifies that [`render_summary_markdown`] includes a work-diagnostics
/// section when CPU diagnostic profiling is active and omits it on unprofiled
/// or heap-only runs.
#[test]
fn work_diagnostics_summary_shows_work_section_only_on_cpu_profile() {
    let load = sample_load_metrics();
    let host = sample_host();
    let timings = sample_timings();
    let profile_note = ProfileNote::default();

    let unprofiled_cfg = sample_config(None);
    let unprofiled_md = render_summary_markdown(&ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &unprofiled_cfg,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    });
    assert!(
        !unprofiled_md
            .to_ascii_lowercase()
            .contains("work diagnostics"),
        "unprofiled summary must not include a work diagnostics section"
    );

    let heap_cfg = sample_config(Some(ProfileMode::Heap));
    let heap_md = render_summary_markdown(&ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &heap_cfg,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    });
    assert!(
        !heap_md.to_ascii_lowercase().contains("work diagnostics"),
        "heap-only summary must not include a work diagnostics section"
    );

    let cpu_cfg = sample_config(Some(ProfileMode::Cpu));
    let cpu_md = render_summary_markdown(&ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &cpu_cfg,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    });
    assert!(
        cpu_md.to_ascii_lowercase().contains("work diagnostics"),
        "CPU diagnostic summary must include a Work Diagnostics section; got:\n{cpu_md}"
    );
}

/// Verifies that two identical SQL repetitions under distinct trace IDs with
/// distinct known work counts are correlated strictly by `trace_id` (never
/// arrival order) even when the first repetition's settled profile arrives
/// AFTER the second repetition's profile and after response delivery.
#[test]
fn work_diagnostics_joins_delayed_out_of_order_profiles_by_trace_id() {
    use super::work_diagnostics::{
        EvidenceStatus, WorkDiagnosticsCollector, generate_trace_context,
        write_work_diagnostics_json,
    };

    let mut collector = WorkDiagnosticsCollector::new();
    // Same ClickBench query (Q00), two repetitions with distinct trace IDs.
    let trace_run_0 = generate_trace_context();
    let trace_run_1 = generate_trace_context();
    collector.register_repetition(0, 0, trace_run_0.trace_id.clone());
    collector.register_repetition(0, 1, trace_run_1.trace_id.clone());
    assert_ne!(
        trace_run_0.trace_id, trace_run_1.trace_id,
        "each repetition must receive a unique trace_id"
    );

    // Simulate server.log where run 1 settles FIRST (7 prepared tiles, 0 generic spans)
    // and run 0 settles AFTER run 1 and after response delivery (2 prepared tiles, 1 generic span).
    let log_lines = [
        "2026-12-09T18:56:51.000001Z  INFO wyrd_server: unrelated startup line".to_owned(),
        fill_mandatory(
            &format!(
                "2026-12-09T18:56:51.100000Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={} prepared_tiles_consumed=7 generic_decode_spans=0",
                trace_run_1.trace_id
            ),
            "",
        ),
        fill_mandatory(
            &format!(
                "2026-12-09T18:56:51.250000Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={} prepared_tiles_consumed=2 generic_decode_spans=1",
                trace_run_0.trace_id
            ),
            "",
        ),
    ];

    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();

    assert_eq!(report.unmatched_profile_records, 0);
    assert_eq!(report.repetitions.len(), 2);

    let rep0 = &report.repetitions[0];
    assert_eq!(rep0.query_id, 0);
    assert_eq!(rep0.run_idx, 0);
    assert_eq!(
        rep0.trace_id.as_deref(),
        Some(trace_run_0.trace_id.as_str())
    );
    assert_eq!(rep0.status, EvidenceStatus::Complete);
    assert_eq!(rep0.counts.prepared_tiles_consumed, Some(2));
    assert_eq!(rep0.counts.generic_decode_spans, Some(1));

    let rep1 = &report.repetitions[1];
    assert_eq!(rep1.query_id, 0);
    assert_eq!(rep1.run_idx, 1);
    assert_eq!(
        rep1.trace_id.as_deref(),
        Some(trace_run_1.trace_id.as_str())
    );
    assert_eq!(rep1.status, EvidenceStatus::Complete);
    assert_eq!(rep1.counts.prepared_tiles_consumed, Some(7));
    assert_eq!(rep1.counts.generic_decode_spans, Some(0));

    // Verify work_diagnostics.json persistence beside CPU profile artifacts.
    let dir = tempfile::tempdir().expect("tempdir for work_diagnostics.json");
    let json_path =
        write_work_diagnostics_json(dir.path(), &report).expect("write work_diagnostics.json");
    assert_eq!(json_path, dir.path().join("work_diagnostics.json"));
    let parsed: super::work_diagnostics::WorkDiagnosticsReport =
        serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read artifact"))
            .expect("parse work_diagnostics.json");
    assert_eq!(parsed, report);
}

/// Verifies that missing/unmatched trace IDs, missing remote worker
/// contributions, and non-applicable repetitions produce explicit
/// `Unavailable`, `Partial`, and `NotApplicable` statuses with `None` counts
/// rather than coercing missing evidence to `0`.
///
/// # Panics
///
/// Panics when a repetition's status or counts differ from its evidence, an
/// unmatched record leaks into a repetition, or the summary omits a row.
#[test]
fn work_diagnostics_classifies_missing_partial_and_not_applicable_without_zero_coercion() {
    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsCollector};

    let mut collector = WorkDiagnosticsCollector::new();
    let trace_complete = "0123456789abcdef0123456789abcdef";
    let trace_partial_remote = "fedcba9876543210fedcba9876543210";
    let trace_unmatched = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    collector.register_repetition(0, 0, trace_complete.to_owned());
    collector.register_repetition(0, 1, trace_partial_remote.to_owned());
    collector.register_repetition(0, 2, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned());
    collector.register_not_applicable(1, 0, "query skipped before execution");

    // Supplementary counters in ProfileFamily profile="..." format.
    let supplied = format!(
        "2026-12-09T18:56:51.010Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={trace_complete} profile=\"Oracle.cut_read=100ns FusedScanExec.prepared_tiles_consumed=5 FusedScanExec.generic_decode_spans=0\""
    );
    let log_lines = [
        supplied.clone(),
        settled_complete("2026-12-09T18:56:51.011Z", trace_complete, &supplied),
        // Partial record: remote worker contribution missing (JSON format).
        format!(
            "{{\"message\":\"Oracle query work diagnostics\",\"fields\":{{\"trace_id\":\"{trace_partial_remote}\",\"prepared_tiles_consumed\":3,\"remote_contribution_missing\":true}}}}"
        ),
        // Unmatched trace ID: must NOT be assigned to the missing trace by arrival order.
        format!(
            "2026-12-09T18:56:51.050Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_unmatched} prepared_tiles_consumed=99 generic_decode_spans=4"
        ),
    ];
    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();
    assert_eq!(report.unmatched_profile_records, 1);
    assert_eq!(report.repetitions.len(), 4);

    // Complete, Partial (generic_decode_spans stays None, never 0),
    // Unavailable (the unmatched record does not leak in), NotApplicable.
    let expected = [
        (EvidenceStatus::Complete, Some(5), Some(0)),
        (EvidenceStatus::Partial, Some(3), None),
        (EvidenceStatus::Unavailable, None, None),
        (EvidenceStatus::NotApplicable, None, None),
    ];
    for (repetition, (status, prepared, generic)) in report.repetitions.iter().zip(expected) {
        assert_eq!(repetition.status, status);
        assert_eq!(repetition.counts.prepared_tiles_consumed, prepared);
        assert_eq!(repetition.counts.generic_decode_spans, generic);
    }

    // Summary markdown renders '-' for missing counts and includes statuses on CPU profile runs.
    assert_contains_rows(
        &cpu_summary_markdown(&report),
        &[
            "### Work Diagnostics",
            "| Q00 | 1 | `complete` | 5 | 0 |",
            "| Q00 | 2 | `partial` | 3 | - |",
            "| Q00 | 3 | `unavailable` | - | - |",
            "| Q01 | 1 | `not_applicable` | - | - |",
            "Unmatched settled profile records:** 1",
        ],
    );
}

/// Verifies that all 11 execution work-diagnostic counters parse from
/// plain `INFO` lines, JSON lines, and `profile="..."` operator blobs, join
/// strictly by `trace_id`, round-trip through `work_diagnostics.json`, render
/// in `summary.md`, and keep omitted counters as `None` (never coerced to `0`).
///
/// # Panics
///
/// Panics when a counter parses, joins, or renders wrongly, an omitted
/// counter reads as `0`, or the report does not round-trip.
#[test]
fn work_diagnostics_parses_joins_and_renders_all_eleven_phase3_counters() {
    use super::work_diagnostics::{EvidenceStatus, WorkCounts, render_work_diagnostics_markdown};

    let trace_text = "11111111111111111111111111111111";
    let trace_json = "22222222222222222222222222222222";
    let trace_blob = "33333333333333333333333333333333";
    let trace_partial = "44444444444444444444444444444444";
    // Out-of-order records join by trace_id; the blob sums two operators.
    let blob = format!(
        "2026-12-09T20:10:00.000Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={trace_blob} profile=\"ScanA.prepared_tiles_consumed=2 ScanB.prepared_tiles_consumed=3 ScanA.generic_decode_spans=1 ScanA.code_domain_rows=50 ScanB.code_domain_rows=70 ScanA.deferred_materializations=4 ScanA.full_string_fallback_rows=6 ScanA.fused_distinct_rider_rows=8 ScanA.two_pass_admitted_keys=9 ScanA.two_pass_eliminated_rows=11 ScanA.two_pass_declined=1 ScanA.topk_payload_rows_gathered=13 ScanA.unordered_limit_locked_groups=14\""
    );
    let log_lines = [
        // 1. JSON log line with all 11 counters.
        fill_mandatory(
            &format!(
                "{{\"target\":\"bifrost_oracle::oracle::profile\",\"fields\":{{\"message\":\"Oracle query work diagnostics\",\"trace_id\":\"{trace_json}\",\"prepared_tiles_consumed\":10,\"generic_decode_spans\":0,\"code_domain_rows\":1000,\"deferred_materializations\":25,\"full_string_fallback_rows\":0,\"fused_distinct_rider_rows\":500,\"two_pass_admitted_keys\":12,\"two_pass_eliminated_rows\":4000,\"two_pass_declined\":0,\"topk_payload_rows_gathered\":10,\"unordered_limit_locked_groups\":0}}}}"
            ),
            "",
        ),
        blob.clone(),
        settled_complete("2026-12-09T20:10:00.001Z", trace_blob, &blob),
        // 3. Partial record carrying only one work counter (no baseline prepared/generic).
        format!(
            "2026-12-09T20:10:00.050Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_partial} two_pass_declined=1"
        ),
        // 4. Plain tracing::info! line matching QueryProfile::drop emission format.
        fill_mandatory(
            &format!(
                "2026-12-09T20:10:00.100Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_text} prepared_tiles_consumed=7 generic_decode_spans=1 code_domain_rows=350 deferred_materializations=10 full_string_fallback_rows=6 fused_distinct_rider_rows=30 two_pass_admitted_keys=14 two_pass_eliminated_rows=100 two_pass_declined=2 topk_payload_rows_gathered=5 unordered_limit_locked_groups=10"
            ),
            "",
        ),
    ];
    let report = collect_report(
        &[
            (12, 0, trace_text),
            (18, 0, trace_json),
            (23, 0, trace_blob),
            (31, 0, trace_partial),
        ],
        &log_lines,
    );
    assert_eq!(report.unmatched_profile_records, 0);
    assert_eq!(report.repetitions.len(), 4);

    let complete = [
        [7, 1, 350, 10, 6, 30, 14, 100, 2, 5, 10],
        [10, 0, 1000, 25, 0, 500, 12, 4000, 0, 10, 0],
        [5, 1, 120, 4, 6, 8, 9, 11, 1, 13, 14],
    ];
    for (repetition, values) in report.repetitions.iter().zip(complete) {
        assert_eq!(repetition.status, EvidenceStatus::Complete);
        assert_eq!(repetition.counts, phase3_counts(values));
    }
    // Partial record keeps omitted counters as None (never coerced to 0).
    assert_eq!(report.repetitions[3].status, EvidenceStatus::Partial);
    assert_eq!(
        report.repetitions[3].counts,
        WorkCounts {
            two_pass_declined: Some(1),
            ..WorkCounts::default()
        }
    );

    assert_json_round_trip(&report);
    // Markdown renders all 11 columns and uses '-' for missing values.
    assert_contains_rows(
        &render_work_diagnostics_markdown(Some(&report)),
        &[
            "| Q12 | 1 | `complete` | 7 | 1 | 350 | 10 | 6 | 30 | 14 | 100 | 2 | 5 | 10 |",
            "| Q18 | 1 | `complete` | 10 | 0 | 1000 | 25 | 0 | 500 | 12 | 4000 | 0 | 10 | 0 |",
            "| Q31 | 1 | `partial` | - | - | - | - | - | - | - | - | 1 | - | - |",
        ],
    );
}

/// Verifies that `WorkDiagnosticsCollector` parses and honors explicit
/// `evidence_status=partial` and `evidence_status=unavailable` on settled
/// `QueryProfile` log lines (in both plain-text and JSON formats, regardless
/// of field order or secondary profile lines sharing the same `trace_id`) and
/// never upgrades `"partial"` or `"unavailable"` to `EvidenceStatus::Complete`.
#[test]
fn work_diagnostics_honors_settled_partial_and_unavailable_evidence_status() {
    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsCollector};

    let mut collector = WorkDiagnosticsCollector::new();
    let trace_partial_text = "10101010101010101010101010101010".to_owned();
    let trace_unavailable_before_zeros = "20202020202020202020202020202020".to_owned();
    let trace_unavailable_omitted = "30303030303030303030303030303030".to_owned();
    let trace_partial_json = "40404040404040404040404040404040".to_owned();
    let trace_unavailable_merged = "50505050505050505050505050505050".to_owned();

    collector.register_repetition(0, 0, trace_partial_text.clone());
    collector.register_repetition(0, 1, trace_unavailable_before_zeros.clone());
    collector.register_repetition(0, 2, trace_unavailable_omitted.clone());
    collector.register_repetition(1, 0, trace_partial_json.clone());
    collector.register_repetition(1, 1, trace_unavailable_merged.clone());

    let log_lines = [
        // 1. Plain-text partial with all baseline counters present: must stay Partial (never Complete).
        format!(
            "2026-12-09T20:15:00.001Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_partial_text} evidence_status=partial prepared_tiles_consumed=4 generic_decode_spans=1"
        ),
        // 2. Plain-text unavailable appearing BEFORE numeric zero counters: must stay Unavailable with None counts.
        format!(
            "2026-12-09T20:15:00.002Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_unavailable_before_zeros} evidence_status=unavailable prepared_tiles_consumed=0 generic_decode_spans=0"
        ),
        // 3. Plain-text unavailable omitting numeric counters (canonical QueryProfile::drop emission).
        format!(
            "2026-12-09T20:15:00.003Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_unavailable_omitted} evidence_status=unavailable"
        ),
        // 4. JSON partial with baseline counters present: must stay Partial (never Complete).
        format!(
            "{{\"target\":\"bifrost_oracle::oracle::profile\",\"fields\":{{\"message\":\"Oracle query work diagnostics\",\"trace_id\":\"{trace_partial_json}\",\"evidence_status\":\"partial\",\"prepared_tiles_consumed\":3,\"generic_decode_spans\":0}}}}"
        ),
        // 5. Multi-line merge for same trace_id: DEBUG profile line with zeros followed by INFO unavailable.
        format!(
            "2026-12-09T20:15:00.004Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={trace_unavailable_merged} profile=\"FusedScalarAggregateExec.prepared_tiles_consumed=0 FusedScalarAggregateExec.generic_decode_spans=0\""
        ),
        format!(
            "2026-12-09T20:15:00.005Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_unavailable_merged} evidence_status=unavailable"
        ),
    ];

    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();
    assert_eq!(report.unmatched_profile_records, 0);
    assert_eq!(report.repetitions.len(), 5);

    // 0: Partial (never Complete)
    assert_eq!(report.repetitions[0].status, EvidenceStatus::Partial);
    assert_eq!(
        report.repetitions[0].counts.prepared_tiles_consumed,
        Some(4)
    );
    assert_eq!(report.repetitions[0].counts.generic_decode_spans, Some(1));

    // 1: Unavailable with None counts (never Complete, never Some(0))
    assert_eq!(report.repetitions[1].status, EvidenceStatus::Unavailable);
    assert_eq!(report.repetitions[1].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[1].counts.generic_decode_spans, None);

    // 2: Unavailable with None counts
    assert_eq!(report.repetitions[2].status, EvidenceStatus::Unavailable);
    assert_eq!(report.repetitions[2].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[2].counts.generic_decode_spans, None);

    // 3: JSON Partial (never Complete)
    assert_eq!(report.repetitions[3].status, EvidenceStatus::Partial);
    assert_eq!(
        report.repetitions[3].counts.prepared_tiles_consumed,
        Some(3)
    );
    assert_eq!(report.repetitions[3].counts.generic_decode_spans, Some(0));

    // 4: Merged DEBUG zeros + INFO unavailable stays Unavailable with None counts
    assert_eq!(report.repetitions[4].status, EvidenceStatus::Unavailable);
    assert_eq!(report.repetitions[4].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[4].counts.generic_decode_spans, None);
}

/// Captures real `tracing_subscriber::fmt` output emitted with the exact
/// `QueryProfile::drop` `tracing::info!` schema for two traced executions with
/// distinct `trace_id`s and distinct known work counts delivered in REVERSED
/// order (plus partial and unavailable executions), and feeds those captured
/// lines directly into [`WorkDiagnosticsCollector::ingest_log_lines`].
#[test]
fn work_diagnostics_correlates_real_tracing_subscriber_output_out_of_order() {
    use super::work_diagnostics::{EvidenceStatus, generate_trace_context};

    const RUN_0: [u64; 11] = [2, 1, 110, 3, 4, 15, 6, 40, 1, 2, 9];
    const RUN_1: [u64; 11] = [7, 0, 420, 12, 0, 80, 10, 500, 0, 5, 0];
    let [run_0, run_1, partial, unavailable] =
        std::array::from_fn(|_| generate_trace_context().trace_id);
    let captured = capture_tracing(|| {
        // Run 1 settles BEFORE run 0 (reversed settlement order).
        emit_settled_profile(&run_1, "complete", RUN_1);
        emit_settled_profile(&run_0, "complete", RUN_0);
        emit_settled_profile(&partial, "partial", [3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        tracing::info!(
            target: "bifrost_oracle::oracle::profile",
            trace_id = %unavailable,
            evidence_status = %"unavailable",
            "Oracle query work diagnostics"
        );
    });
    assert_eq!(captured.len(), 4, "captured: {captured:?}");

    let report = collect_report(
        &[
            (0, 0, &run_0),
            (0, 1, &run_1),
            (1, 0, &partial),
            (1, 1, &unavailable),
        ],
        &captured,
    );
    assert_eq!(
        report.unmatched_profile_records, 0,
        "captured: {captured:?}"
    );
    assert_eq!(report.repetitions.len(), 4);
    // Each run receives its own counts whatever the settlement order.
    for (repetition, work) in report.repetitions.iter().zip([RUN_0, RUN_1]) {
        assert_eq!(repetition.status, EvidenceStatus::Complete);
        assert_eq!(repetition.counts, phase3_counts(work));
    }
    // Partial remote capture stays Partial (never Complete).
    assert_eq!(report.repetitions[2].status, EvidenceStatus::Partial);
    assert_eq!(
        report.repetitions[2].counts.prepared_tiles_consumed,
        Some(3)
    );
    // Unavailable stays Unavailable with None counts (never Complete or 0).
    assert_eq!(report.repetitions[3].status, EvidenceStatus::Unavailable);
    assert_eq!(report.repetitions[3].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[3].counts.generic_decode_spans, None);
}

/// Verifies round-trip parsing, multi-operator accumulation, JSON
/// serialization, and console rendering for the 6 substrate counters and 4
/// per-stage nanosecond timings.
///
/// # Panics
///
/// Panics when a substrate counter or stage timing parses or aggregates
/// wrongly, the report does not round-trip, or the console table omits a row.
#[test]
fn work_diagnostics_round_trips_and_aggregates_substrate_counters_and_stage_timings() {
    use super::work_diagnostics::EvidenceStatus;

    let trace_info = "aaaa1111aaaa1111aaaa1111aaaa1111";
    let trace_json = "bbbb2222bbbb2222bbbb2222bbbb2222";
    let trace_blob = "cccc3333cccc3333cccc3333cccc3333";
    // 3. ProfileFamily DEBUG blob with `ns` suffixes and multi-operator accumulation.
    let blob = format!(
        "2026-12-10T22:40:00.003Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={trace_blob} profile=\"ScanA.prepared_tiles_consumed=1 ScanA.generic_decode_spans=0 ScanA.scans_built=1 ScanB.scans_built=2 ScanA.files_opened=3 ScanB.files_opened=4 ScanA.segments_scanned=10 ScanB.segments_scanned=15 ScanA.bytes_read=1000 ScanB.bytes_read=2500 ScanA.hashes_computed=40 ScanB.hashes_computed=60 ScanA.dict_slices_materialized=2 ScanB.dict_slices_materialized=1 Oracle.scan_schedule_ns=100000ns Oracle.decode_ns=200000ns Oracle.ingest_ns=300000ns Oracle.merge_ns=400000ns\""
    );
    let log_lines = [
        // 1. Plain INFO work diagnostics line carrying substrate counters + stage ns.
        fill_mandatory(
            &format!(
                "2026-12-10T22:40:00.001Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_info} evidence_status=complete prepared_tiles_consumed=4 generic_decode_spans=0 scans_built=2 files_opened=6 segments_scanned=48 bytes_read=1048576 hashes_computed=12000 dict_slices_materialized=3 scan_schedule_ns=150000 decode_ns=1200000 ingest_ns=450000 merge_ns=200000"
            ),
            "",
        ),
        // 2. JSON log line carrying substrate counters + stage ns.
        fill_mandatory(
            &format!(
                "{{\"target\":\"bifrost_oracle::oracle::profile\",\"fields\":{{\"message\":\"Oracle query work diagnostics\",\"trace_id\":\"{trace_json}\",\"evidence_status\":\"complete\",\"prepared_tiles_consumed\":5,\"generic_decode_spans\":0,\"scans_built\":3,\"files_opened\":8,\"segments_scanned\":64,\"bytes_read\":2097152,\"hashes_computed\":25000,\"dict_slices_materialized\":5,\"scan_schedule_ns\":250000,\"decode_ns\":1800000,\"ingest_ns\":600000,\"merge_ns\":350000}}}}"
            ),
            "",
        ),
        blob.clone(),
        settled_complete("2026-12-10T22:40:00.004Z", trace_blob, &blob),
    ];
    let report = collect_report(
        &[(0, 0, trace_info), (0, 1, trace_json), (1, 0, trace_blob)],
        &log_lines,
    );
    assert_eq!(report.unmatched_profile_records, 0);
    assert_eq!(report.repetitions.len(), 3);

    let expected = [
        [
            2, 6, 48, 1_048_576, 12_000, 3, 150_000, 1_200_000, 450_000, 200_000,
        ],
        [
            3, 8, 64, 2_097_152, 25_000, 5, 250_000, 1_800_000, 600_000, 350_000,
        ],
        // The blob sums ScanA and ScanB and strips `ns` suffixes.
        [3, 7, 25, 3500, 100, 3, 100_000, 200_000, 300_000, 400_000],
    ];
    for (repetition, values) in report.repetitions.iter().zip(expected) {
        assert_eq!(repetition.status, EvidenceStatus::Complete);
        assert_eq!(substrate_counts(&repetition.counts), values.map(Some));
    }
    assert_json_round_trip(&report);

    // Console diagnostics table pairs best hot latency with substrate/stage stats.
    let timings = [
        query_timing(
            0,
            "SELECT COUNT(*) FROM bifrost.datasets.hits",
            vec![Some(0.015), Some(0.003)],
        ),
        query_timing(
            1,
            "SELECT COUNT(*) FROM bifrost.datasets.hits WHERE AdvEngineID <> 0",
            vec![Some(0.005)],
        ),
    ];
    assert_contains_rows(
        &render_diagnostics_console_table(&timings, &report),
        &[
            "### Query Substrate Diagnostics",
            // Q00's best hot run is run_idx=1; Q01 has only cold run 0 (no cold fallback).
            "| Q00 | 3.0 | 3 | 8 | 64 | 2097152 | 25000 | 5 | 0.25 | 1.80 | 0.60 | 0.35 |",
            "| Q01 | - | - | - | - | - | - | - | - | - | - | - |",
        ],
    );
}

/// Verifies that counts JSON omitting the substrate counters and stage
/// timings keeps each one unknown instead of defaulting it to `0`.
///
/// # Panics
///
/// Panics when the JSON fails to parse or an omitted field is not `None`.
#[test]
fn work_diagnostics_keeps_omitted_substrate_counters_unknown() {
    let legacy_json = r#"{
        "prepared_tiles_consumed": 7,
        "generic_decode_spans": 1,
        "code_domain_rows": null,
        "deferred_materializations": null,
        "full_string_fallback_rows": null,
        "fused_distinct_rider_rows": null,
        "two_pass_admitted_keys": null,
        "two_pass_eliminated_rows": null,
        "two_pass_declined": null,
        "topk_payload_rows_gathered": null,
        "unordered_limit_locked_groups": null
    }"#;
    let legacy: super::work_diagnostics::WorkCounts =
        serde_json::from_str(legacy_json).expect("legacy JSON parses");
    assert_eq!(legacy.prepared_tiles_consumed, Some(7));
    assert_eq!(legacy.generic_decode_spans, Some(1));
    assert_eq!(substrate_counts(&legacy), [None; 10]);
}

/// Verifies that unmatched and explicitly unavailable repetitions keep all 21
/// producer counters unknown (`null` in `work_diagnostics.json`) while a
/// complete all-zero record keeps explicit `Some(0)` and matches its
/// repetition whatever the log arrival order.
///
/// # Panics
///
/// Panics when an unknown counter becomes `0`, serializes as non-`null`, or
/// the complete match depends on log order.
///
/// # Errors
///
/// Returns an error when the report fails to serialize to JSON.
#[test]
fn work_diagnostics_keeps_unavailable_counters_null_and_matches_any_order()
-> Result<(), serde_json::Error> {
    use super::work_diagnostics::{EvidenceStatus, WorkCounts};

    let (complete, unavailable, unmatched) = (
        "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2",
        "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3",
    );
    let repetitions = [(0, 0, complete), (0, 1, unavailable), (0, 2, unmatched)];
    let mut lines = vec![
        settled_complete("2026-12-18T20:00:00.000Z", complete, ""),
        format!(
            "2026-12-18T20:00:00.001Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={unavailable} evidence_status=unavailable"
        ),
    ];
    let forward = collect_report(&repetitions, &lines);
    lines.reverse();
    let reversed = collect_report(&repetitions, &lines);
    assert_eq!(
        serde_json::to_value(&forward)?,
        serde_json::to_value(&reversed)?
    );

    assert_eq!(forward.repetitions[0].status, EvidenceStatus::Complete);
    assert_eq!(forward.repetitions[0].counts.scans_built, Some(0));
    let json = serde_json::to_value(&forward)?;
    for idx in [1, 2] {
        assert_eq!(forward.repetitions[idx].status, EvidenceStatus::Unavailable);
        assert_eq!(forward.repetitions[idx].counts, WorkCounts::default());
        let counts = &json["repetitions"][idx]["counts"];
        for key in MANDATORY_COUNTERS {
            assert_eq!(
                counts.get(key),
                Some(&serde_json::Value::Null),
                "{key} must be an explicit JSON null"
            );
        }
    }
    Ok(())
}

/// Verifies that `--diagnostics` parses independently of `--profile`, defaults
/// to `false`, enables work diagnostics in summary rendering, and does not
/// alter `result.json` schema.
#[test]
fn work_diagnostics_cli_flag_is_opt_in_and_independent_of_profile() {
    let default_runner =
        ClickBenchRunner::parse_args(&[], std::path::Path::new(".")).expect("default parses");
    assert_eq!(default_runner.config.mode, ClickBenchMode::Default);
    assert!(!default_runner.config.work_diagnostics_enabled());

    let diag_args = vec!["--diagnostics".to_owned()];
    let diag_runner = ClickBenchRunner::parse_args(&diag_args, std::path::Path::new("."))
        .expect("--diagnostics parses");
    assert_eq!(diag_runner.config.mode, ClickBenchMode::Diagnostics);
    assert!(diag_runner.config.work_diagnostics_enabled());

    let load = sample_load_metrics();
    let host = sample_host();
    let timings = sample_timings();
    let profile_note = ProfileNote::default();
    let mut cfg = sample_config(None);
    cfg.mode = ClickBenchMode::Diagnostics;
    let md = render_summary_markdown(&ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &cfg,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    });
    assert!(
        md.to_ascii_lowercase().contains("work diagnostics"),
        "--diagnostics summary must include Work Diagnostics section:\n{md}"
    );
}

/// Verifies that merging two settled records for the same `trace_id` detects
/// explicit `0` vs non-zero conflicts (marking the repetition `Partial`),
/// while still filling in genuinely omitted fields cleanly; and verifies that
/// [`render_diagnostics_console_table`] never pairs a different repetition's
/// counters beside the fastest run's latency when the fastest run is unavailable.
///
/// # Panics
///
/// Panics if a settled record is not merged or rendered as expected.
#[test]
fn work_diagnostics_detects_explicit_zero_conflict_and_never_substitutes_mismatched_run() {
    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsCollector};

    let mut collector = WorkDiagnosticsCollector::new();
    let trace_conflict = "dddd4444dddd4444dddd4444dddd4444".to_owned();
    let trace_fill = "eeee5555eeee5555eeee5555eeee5555".to_owned();
    let trace_cold = "ffff6666ffff6666ffff6666ffff6666".to_owned();
    let trace_hot_missing = "77778888777788887777888877778888".to_owned();

    collector.register_repetition(0, 0, trace_conflict.clone());
    collector.register_repetition(1, 0, trace_fill.clone());
    collector.register_repetition(2, 0, trace_cold.clone());
    collector.register_repetition(2, 1, trace_hot_missing);

    let fill_supplied = format!(
        "2026-12-10T22:55:00.004Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={trace_fill} profile=\"Oracle.scans_built=4 Oracle.decode_ns=500000ns\""
    );
    let log_lines = [
        // 1. Conflict: record A explicitly reports scans_built=0, record B reports scans_built=100.
        format!(
            "2026-12-10T22:55:00.001Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_conflict} evidence_status=complete prepared_tiles_consumed=2 generic_decode_spans=0 scans_built=0"
        ),
        format!(
            "2026-12-10T22:55:00.002Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={trace_conflict} profile=\"Oracle.scans_built=100\""
        ),
        // 2. Clean fill: record A omits scans_built, record B supplies scans_built=4 -> Complete.
        fill_mandatory(
            &format!(
                "2026-12-10T22:55:00.003Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_fill} evidence_status=complete prepared_tiles_consumed=2 generic_decode_spans=0"
            ),
            &fill_supplied,
        ),
        fill_supplied.clone(),
        // 3. Q02 run 0 (cold) has complete diagnostics, while run 1 (hot, fastest) has none.
        format!(
            "2026-12-10T22:55:00.005Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_cold} evidence_status=complete prepared_tiles_consumed=1 generic_decode_spans=0 scans_built=9 files_opened=12 segments_scanned=30 bytes_read=8192 hashes_computed=400 dict_slices_materialized=2 scan_schedule_ns=100000 decode_ns=200000 ingest_ns=300000 merge_ns=400000"
        ),
    ];

    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();

    // Explicit 0 vs 100 must mark Partial with conflict reason.
    assert_eq!(report.repetitions[0].status, EvidenceStatus::Partial);
    assert!(
        report.repetitions[0]
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("conflicting")),
        "expected conflict reason, got {:?}",
        report.repetitions[0].reason
    );

    // Omitted field filled by secondary record stays Complete.
    assert_eq!(report.repetitions[1].status, EvidenceStatus::Complete);
    assert_eq!(report.repetitions[1].counts.scans_built, Some(4));
    assert_eq!(report.repetitions[1].counts.decode_ns, Some(500_000));

    // Console table for Q02 must NOT display cold run 0's counters beside hot run 1's 2.0ms.
    let timings = [query_timing(
        2,
        "SELECT COUNT(*) FROM bifrost.datasets.hits",
        vec![Some(0.020), Some(0.002)],
    )];
    let table = render_diagnostics_console_table(&timings, &report);
    assert!(
        table.contains("| Q02 | 2.0 | - | - | - | - | - | - | - | - | - | - |"),
        "unavailable fastest run must render '-' rather than substituting cold run counters:\n{table}"
    );
}

/// One registered ClickBench repetition: query, run, `trace_id`, and the
/// current and peak RSS its settled record reports.
type Registered = (usize, usize, String, u64, u64);

/// Registers all 43 ClickBench queries x 3 repetitions on `collector`,
/// returning each registration and the per-query timings.
fn register_clickbench_runs(
    collector: &mut super::work_diagnostics::WorkDiagnosticsCollector,
) -> (Vec<Registered>, Vec<QueryTiming>) {
    let mut registered = Vec::with_capacity(43 * 3);
    let timings = (0..43_usize)
        .map(|query_id| {
            for run_idx in 0..3_usize {
                let trace_id = super::work_diagnostics::generate_trace_context().trace_id;
                let curr_rss = 1_000_000_000_u64 + ((query_id * 3 + run_idx) as u64) * 1_048_576;
                collector.register_repetition(query_id, run_idx, trace_id.clone());
                registered.push((
                    query_id,
                    run_idx,
                    trace_id,
                    curr_rss,
                    curr_rss + 64 * 1_048_576,
                ));
            }
            let run_secs = vec![Some(0.050), Some(0.010), Some(0.008)];
            query_timing(query_id, &format!("SELECT {query_id}"), run_secs)
        })
        .collect();
    (registered, timings)
}

/// Prepared tiles the settled record for `query_id` run `run_idx` reports.
const fn expected_tiles(query_id: usize, run_idx: usize) -> u64 {
    (query_id as u64) * 10 + (run_idx as u64) + 1
}

/// Renders `registered`'s settled record in the tracing shape `idx` selects:
/// ANSI-styled, behind an enclosing span's `trace_id`, or plain.
fn settled_query_line(idx: usize, registered: &Registered) -> String {
    let (query_id, run_idx, trace_id, curr_rss, peak_rss) = registered;
    let tiles = expected_tiles(*query_id, *run_idx);
    let fields = format!(
        "evidence_status=complete prepared_tiles_consumed={tiles} generic_decode_spans=0 scans_built=2 files_opened=4 segments_scanned=8 bytes_read=4096 hashes_computed=16 dict_slices_materialized=1 scan_schedule_ns=1000 decode_ns=2000 ingest_ns=3000 merge_ns=4000 current_rss_bytes={curr_rss} peak_rss_bytes={peak_rss}"
    );
    let line = match idx % 3 {
        0 => format!(
            "\x1b[2m2026-12-10T23:00:01.000Z\x1b[0m \x1b[32m INFO\x1b[0m bifrost_oracle::oracle::profile: Oracle query work diagnostics \x1b[3mtrace_id\x1b[0m={trace_id} {fields}"
        ),
        1 => format!(
            "2026-12-10T23:00:01.001Z  INFO outer_span{{trace_id=00000000000000000000000000000001}}:bifrost.oracle.stream{{query_class=\"analytical\"}}: bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_id} {fields}"
        ),
        _ => format!(
            "2026-12-10T23:00:01.002Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace_id} {fields}"
        ),
    };
    fill_mandatory(&line, "")
}

/// Verifies that all 43 ClickBench queries x 3 repetitions (129 settled
/// records) plus an ignored harness probe, a failed repetition with trace ID,
/// ANSI-formatted log lines, enclosing-span `trace_id` shadowing, and unrelated
/// `bifrost.oracle.stream` log events correlate cleanly with 0 unmatched or
/// dropped records and propagate per-query `current_rss_bytes`/`peak_rss_bytes`
/// into both `work_diagnostics.json` and ClickBench `result.json`.
#[test]
fn work_diagnostics_matches_all_settled_query_records() {
    use super::work_diagnostics::{
        EvidenceStatus, WorkDiagnosticsCollector, generate_trace_context,
    };

    let mut collector = WorkDiagnosticsCollector::new();
    let (registered, mut timings) = register_clickbench_runs(&mut collector);
    // Register an ignored post-query harness probe and a failed extra repetition.
    let probe_trace = generate_trace_context().trace_id;
    collector.register_ignored_trace_id(probe_trace.clone());
    let failed_trace = generate_trace_context().trace_id;
    collector.register_not_applicable_with_trace(
        42,
        3,
        Some(failed_trace.clone()),
        "query failed: timeout",
    );

    // Emit settled records out-of-order (interleaving reverse order, ANSI
    // escapes, enclosing span trace_id, and unrelated stream log lines).
    let mut log_lines = vec![
        "2026-12-10T23:00:00.000Z  INFO bifrost.oracle.stream{query_class=\"interactive\"}: bifrost_oracle::oracle: query stream opened trace_id=99999999999999999999999999999999"
            .to_owned(),
        format!(
            "2026-12-10T23:00:00.001Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={probe_trace} evidence_status=complete prepared_tiles_consumed=1 generic_decode_spans=0 scans_built=1 current_rss_bytes=900000000 peak_rss_bytes=950000000"
        ),
        format!(
            "2026-12-10T23:00:00.002Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={failed_trace} evidence_status=unavailable current_rss_bytes=910000000 peak_rss_bytes=950000000"
        ),
    ];
    log_lines.extend(
        registered
            .iter()
            .enumerate()
            .rev()
            .map(|(idx, r)| settled_query_line(idx, r)),
    );
    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();
    assert_eq!(
        report.unmatched_profile_records, 0,
        "all 43x3 settled records + probe + failed attempt must match with 0 unmatched"
    );
    assert_eq!(report.repetitions.len(), 43 * 3 + 1);
    for (query_id, run_idx, trace_id, curr_rss, peak_rss) in &registered {
        let rep = report
            .repetition_for_query(*query_id, *run_idx)
            .expect("repetition present");
        assert_eq!(rep.status, EvidenceStatus::Complete);
        assert_eq!(rep.trace_id.as_deref(), Some(trace_id.as_str()));
        let tiles = expected_tiles(*query_id, *run_idx);
        assert_eq!(rep.counts.prepared_tiles_consumed, Some(tiles));
        assert_eq!(rep.counts.current_rss_bytes, Some(*curr_rss));
        assert_eq!(rep.counts.peak_rss_bytes, Some(*peak_rss));
    }
    assert_json_round_trip(&report);

    // Merge RSS into timings and verify ClickBench result.json records per-query
    // and whole-run server RSS/HWM.
    super::merge_work_diagnostics_rss(&mut timings, &report);
    let result_json = with_report_context(&timings, None, build_result_json);
    assert_eq!(result_json.wyrd.query_rss.len(), 43);
    let last = registered.last().expect("last registered");
    assert_eq!(result_json.wyrd.server_current_rss_bytes, Some(last.3));
    assert_eq!(result_json.wyrd.server_peak_rss_bytes, Some(last.4));
    for (query_id, q_rss) in result_json.wyrd.query_rss.iter().enumerate() {
        let q_rss = q_rss.as_ref().expect("per-query RSS recorded");
        let run2 = &registered[query_id * 3 + 2];
        assert_eq!(q_rss.current_rss_bytes, Some(run2.3));
        assert_eq!(q_rss.peak_rss_bytes, Some(run2.4));
    }
}

/// Only evidence settled once with every mandatory producer counter for one
/// registered trace completes a repetition: missing, duplicate,
/// supplementary-only, shared-trace, and truncated evidence never does, and a
/// truncated record names the counters it lacks.
///
/// # Panics
/// Panics when incomplete evidence classifies as complete.
#[test]
fn reset_1a_profile_requires_complete_trace() {
    use super::work_diagnostics::{
        EvidenceStatus, WorkDiagnosticsCollector, generate_trace_context,
    };

    let settled = |trace: &str| {
        fill_mandatory(
            &format!(
                "2026-12-10T23:00:01.000Z  INFO bifrost_oracle::oracle::profile: Oracle query work diagnostics trace_id={trace} evidence_status=complete prepared_tiles_consumed=1 generic_decode_spans=0 scans_built=2"
            ),
            "",
        )
    };
    let [clean, missing, duplicate, supplementary, shared, truncated] =
        std::array::from_fn(|_| generate_trace_context().trace_id);
    let mut collector = WorkDiagnosticsCollector::new();
    collector.register_repetition(0, 0, clean.clone());
    collector.register_repetition(1, 0, missing);
    collector.register_repetition(2, 0, duplicate.clone());
    collector.register_repetition(3, 0, supplementary.clone());
    collector.register_repetition(4, 0, shared.clone());
    collector.register_repetition(4, 1, shared.clone());
    collector.register_repetition(5, 0, truncated.clone());
    let truncated_line = settled(&truncated)
        .replace(" two_pass_declined=0", "")
        .replace(" merge_ns=0", "");
    let lines = [
        settled(&clean),
        settled(&duplicate),
        settled(&duplicate),
        format!(
            "2026-12-10T23:00:01.000Z DEBUG bifrost_oracle::oracle::profile: Oracle query profile trace_id={supplementary} profile=\"FusedScanExec.prepared_tiles_consumed=1 FusedScanExec.generic_decode_spans=0\""
        ),
        settled(&shared),
        truncated_line,
    ];
    collector.ingest_log_lines(lines.iter().map(String::as_str));
    let report = collector.finalize();

    let status = |query, run| report.repetition_for_query(query, run).map(|r| r.status);
    assert_eq!(status(0, 0), Some(EvidenceStatus::Complete));
    assert_eq!(status(1, 0), Some(EvidenceStatus::Unavailable));
    for (query, run) in [(2, 0), (3, 0), (4, 0), (4, 1), (5, 0)] {
        assert_eq!(
            status(query, run),
            Some(EvidenceStatus::Partial),
            "Q{query} run {run} must not complete"
        );
    }
    let reason = report
        .repetition_for_query(5, 0)
        .and_then(|r| r.reason.as_deref());
    assert_eq!(
        reason,
        Some("settled profile omitted mandatory producer counters: two_pass_declined, merge_ns")
    );
    assert_eq!(report.unmatched_profile_records, 0);
}

/// Incomplete work diagnostics fail qualification only after `result.json`
/// and `summary.md` are flushed: a truncated record and an absent server log
/// both fail, while complete evidence qualifies.
///
/// # Errors
/// Returns an error when the scratch directory or artifact read fails.
///
/// # Panics
/// Panics when incomplete diagnostics qualify or their evidence is missing.
#[test]
fn reset_1a_incomplete_diagnostics_fail_after_artifacts() -> Result<(), Box<dyn std::error::Error>>
{
    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsCollector};

    let (trace, timings) = ("0123456789abcdef0123456789abcdef", sample_timings());
    let complete = settled_complete("2026-12-10T23:00:01.000Z", trace, "");
    let truncated = collect_report(&[(0, 0, trace)], &[complete.replace(" decode_ns=0", "")]);
    let mut absent_log = WorkDiagnosticsCollector::new();
    absent_log.register_repetition(0, 0, trace.to_owned());
    let absent_log = absent_log.finalize();
    assert_eq!(
        absent_log.repetitions[0].status,
        EvidenceStatus::Unavailable
    );

    let out = tempfile::tempdir()?;
    let (result, summary) = with_report_context(&timings, Some(ProfileMode::Cpu), |ctx| {
        (build_result_json(ctx), render_summary_markdown(ctx))
    });
    let work_path = out.path().join("work_diagnostics.json");
    let qualify = |report: &super::work_diagnostics::WorkDiagnosticsReport| {
        let work = Some((work_path.as_path(), report));
        publish_and_qualify(out.path(), &result, &summary, "", work, None, false)
    };
    for (report, missing) in [(&truncated, "decode_ns"), (&absent_log, "")] {
        std::fs::remove_file(out.path().join("result.json")).ok();
        let error = qualify(report)
            .err()
            .ok_or("incomplete diagnostics must not qualify")?;
        assert!(
            error.starts_with("work diagnostics incomplete: "),
            "{error}"
        );
        assert!(error.contains(missing), "{error}");
        let flushed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.path().join("result.json"))?)?;
        assert_eq!(flushed, serde_json::to_value(&result)?);
        assert_eq!(
            std::fs::read_to_string(out.path().join("summary.md"))?,
            summary
        );
    }
    let complete = collect_report(&[(0, 0, trace)], &[complete]);
    assert_eq!(qualify(&complete), Ok(0));
    Ok(())
}

/// A failed server stop fails qualification only after `result.json` and
/// `summary.md` are flushed; a clean stop qualifies.
///
/// # Errors
/// Returns an error when the scratch directory or artifact read fails.
///
/// # Panics
/// Panics when a dirty teardown qualifies or its evidence is missing.
#[test]
fn reset_1a_external_residual_failure() -> Result<(), Box<dyn std::error::Error>> {
    let out = tempfile::tempdir()?;
    let (load, host, timings) = (sample_load_metrics(), sample_host(), sample_timings());
    let (config, profile_note) = (sample_config(None), ProfileNote::default());
    let ctx = ReportContext {
        host: &host,
        commit: "deadbeef",
        dirty: false,
        config: &config,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    };
    let (result, summary) = (build_result_json(&ctx), render_summary_markdown(&ctx));
    let residual = "wyrd-server exited with exit status: 1".to_owned();

    let dirty = publish_and_qualify(
        out.path(),
        &result,
        &summary,
        "",
        None,
        Some(residual),
        false,
    );
    let error = dirty.err().ok_or("a dirty teardown must not qualify")?;
    assert!(error.contains("exit status: 1"), "{error}");
    let flushed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path().join("result.json"))?)?;
    assert_eq!(flushed, serde_json::to_value(&result)?);
    assert_eq!(
        std::fs::read_to_string(out.path().join("summary.md"))?,
        summary
    );

    assert_eq!(
        publish_and_qualify(out.path(), &result, &summary, "", None, None, false),
        Ok(0)
    );
    Ok(())
}

/// Verifies cold (rep 1) vs warm (reps 2..=N) separation, deterministic
/// tie-breaking in favor of repetition 2 on equal best-hot latency, declared
/// median/mean latency reductions, and strict provenance preservation.
///
/// # Panics
///
/// Panics if cold/warm rows mix, ties pick a later repetition, or reductions
/// differ from the declared formulas.
#[test]
fn cold_warm_separation_and_rep2_tie_breaking() {
    use super::work_diagnostics::{EvidenceStatus, RepetitionWorkEvidence, WorkDiagnosticsReport};
    use super::work_reports::{
        FourMemoryFamiliesReport, ReportProvenance, build_work_and_memory_report, compute_mean,
        compute_median, render_work_and_memory_markdown, select_best_hot_rep,
    };

    // Tie between rep 2 (idx 1, 10 ms) and rep 3 (idx 2, 10 ms), rep 4 is 16 ms.
    assert_eq!(
        select_best_hot_rep(&[Some(0.001), Some(0.010), Some(0.010), Some(0.016)]),
        Some((1, 0.010)),
        "cold rep 1 must be excluded and ties among warm reps must select rep 2 (idx 1)"
    );
    assert_eq!(select_best_hot_rep(&[Some(0.005)]), None);
    assert_eq!(compute_median(&[10.0, 16.0]), Some(13.0));
    assert_eq!(compute_median(&[10.0, 10.0, 16.0]), Some(10.0));
    assert_eq!(compute_mean(&[10.0, 10.0, 16.0]), Some(12.0));
    assert_eq!(compute_median(&[]), None);
    assert_eq!(compute_mean(&[]), None);

    let report = WorkDiagnosticsReport {
        schema_version: 1,
        unmatched_profile_records: 0,
        source_provenance: Some("server.log".to_owned()),
        execution_provenance: None,
        repetitions: vec![
            RepetitionWorkEvidence {
                query_id: 7,
                run_idx: 0,
                trace_id: Some("t0".to_owned()),
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: phase3_counts([99, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                reason: None,
                source_provenance: Some("cold.log".to_owned()),
            },
            RepetitionWorkEvidence {
                query_id: 7,
                run_idx: 1,
                trace_id: Some("t1".to_owned()),
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: phase3_counts([22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                reason: None,
                source_provenance: None,
            },
            RepetitionWorkEvidence {
                query_id: 7,
                run_idx: 2,
                trace_id: Some("t2".to_owned()),
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: phase3_counts([33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                reason: None,
                source_provenance: None,
            },
            RepetitionWorkEvidence {
                query_id: 7,
                run_idx: 3,
                trace_id: Some("t3".to_owned()),
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: phase3_counts([44, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                reason: None,
                source_provenance: None,
            },
        ],
    };
    let timings = [query_timing(
        7,
        "SELECT 7",
        vec![Some(0.050), Some(0.010), Some(0.010), Some(0.016)],
    )];
    let mem = FourMemoryFamiliesReport::from_work_diagnostics(&report);
    let prov = ReportProvenance {
        candidate_source: "server.log".to_owned(),
        work_schema_version: 1,
        commit: Some("deadbeef".to_owned()),
        dirty: Some(false),
        capture_mode: "diagnostics".to_owned(),
        control_source: None,
    };
    let wm = build_work_and_memory_report(&timings, &report, mem, prov, None);

    assert_eq!(wm.cold.len(), 1);
    assert_eq!(wm.cold[0].run_idx, 0);
    assert_eq!(wm.cold[0].counts.prepared_tiles_consumed, Some(99));
    assert_eq!(wm.cold[0].source_provenance, "cold.log");

    assert_eq!(wm.warm.len(), 1);
    let warm_q7 = &wm.warm[0];
    assert_eq!(warm_q7.repetitions.len(), 3);
    assert_eq!(
        warm_q7
            .repetitions
            .iter()
            .map(|r| r.run_idx)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    let red = &warm_q7.reductions;
    assert_eq!(red.best_hot_run_idx, Some(1), "tie must pick rep 2");
    assert_eq!(red.best_hot_latency_ms, Some(10.0));
    assert_eq!(red.median_hot_latency_ms, Some(10.0));
    assert_eq!(red.mean_hot_latency_ms, Some(12.0));
    assert_eq!(
        red.best_hot_counts
            .as_ref()
            .and_then(|c| c.prepared_tiles_consumed),
        Some(22),
        "best_hot_counts must come strictly from rep 2 (22), never rep 3 (33) or cold (99)"
    );
    assert_eq!(
        red.median_counts.get("prepared_tiles_consumed"),
        Some(&33.0)
    );
    assert_eq!(red.mean_counts.get("prepared_tiles_consumed"), Some(&33.0));

    let md = render_work_and_memory_markdown(&wm);
    assert_contains_rows(
        &md,
        &[
            "### Cold Work (Repetition 1)",
            "| Q07 | 1 | `complete` | 50.0 | 99 |",
            "### Warm Work (Repetitions 2..N)",
            "| Q07 | 2 | `complete` | 10.0 | 22 |",
            "| Q07 | 3 | `complete` | 10.0 | 33 |",
            "| Q07 | 4 | `complete` | 16.0 | 44 |",
            "#### Warm Reductions",
            "| Q07 | 2 | 10.0 | 10.0 | 12.0 | `complete` | 22 |",
        ],
    );
}

/// Verifies all four independent memory measurement families remain strictly
/// separated, current committed bytes are never substituted for cumulative
/// commitment, unavailable exact allocations never coerce to `0`, and shutdown
/// settlement verifies explicit `0 B`.
///
/// # Panics
///
/// Panics if any family conflates metrics, drops unavailable status, or fails
/// JSON round-trip.
#[test]
fn four_memory_families_are_independent_and_honest() {
    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsReport};
    use super::work_reports::{
        ClickBenchWorkAndMemoryReport, ExactRequestedAllocationsFamily, FourMemoryFamiliesReport,
        GovernedResourcesFamily, ProcessResidencyFamily, ReportProvenance, SampledHeapFamily,
        build_work_and_memory_report, render_work_and_memory_markdown, write_work_and_memory_json,
    };

    // Current committed snapshot (5 GiB) must NEVER fill cumulative_committed_bytes.
    let f1_partial = ProcessResidencyFamily::from_measurements(
        "mimalloc mi_process_info",
        Some(8 << 30),
        Some(4 << 30),
        Some(10 << 30),
        Some(5 << 30),
        None,
    );
    assert_eq!(f1_partial.status, EvidenceStatus::Partial);
    assert_eq!(f1_partial.cumulative_committed_bytes, None);
    assert!(
        f1_partial
            .cumulative_committed_note
            .as_deref()
            .is_some_and(|n| n.contains("never substituted"))
    );

    // Real cumulative allocator stat marks Family 1 Complete.
    let f1_complete = ProcessResidencyFamily::from_measurements(
        "mimalloc mi_process_info + mi_stats",
        Some(8 << 30),
        Some(4 << 30),
        Some(16 << 30),
        Some(5 << 30),
        Some(32 << 30),
    );
    assert_eq!(f1_complete.status, EvidenceStatus::Complete);
    assert_eq!(f1_complete.cumulative_committed_bytes, Some(32 << 30));

    let f2 = GovernedResourcesFamily::from_measurements(
        "memory_pool",
        Some(6 << 30),
        Some(512 << 20),
        Some(0),
        None,
    );
    assert_eq!(f2.status, EvidenceStatus::Complete);
    assert_eq!(f2.shutdown_verified_zero, Some(true));

    let f2_nonzero = GovernedResourcesFamily::from_measurements(
        "memory_pool",
        Some(6 << 30),
        Some(512 << 20),
        Some(128),
        None,
    );
    assert_eq!(f2_nonzero.shutdown_verified_zero, Some(false));

    let f3_unavail = ExactRequestedAllocationsFamily::unavailable("reference lacks hooks");
    assert_eq!(f3_unavail.status, EvidenceStatus::Unavailable);
    assert_eq!(f3_unavail.successful_calls, None);
    assert_eq!(f3_unavail.requested_bytes, None);
    assert_eq!(f3_unavail.live_balance_bytes, None);
    assert_eq!(f3_unavail.peak_live_bytes, None);

    let f3_overflow = ExactRequestedAllocationsFamily::from_snapshot(
        "CountingMiMalloc",
        Some(100),
        Some(2048),
        Some(512),
        Some(1024),
        false,
        true,
    );
    assert_eq!(f3_overflow.status, EvidenceStatus::Partial);

    let f4 = SampledHeapFamily::captured(
        "wyrd-benchmark heap sampler",
        Some("profiles/queries-heap.pb".to_owned()),
        "Top frame: decode_dictionary (attribution only)",
        Some(42),
        vec!["decode_dictionary".to_owned()],
    );
    assert_eq!(f4.usage, "attribution_only");

    let diag = WorkDiagnosticsReport {
        schema_version: 2,
        repetitions: Vec::new(),
        unmatched_profile_records: 0,
        source_provenance: Some("server.log".to_owned()),
        execution_provenance: None,
    };
    let wm = build_work_and_memory_report(
        &[],
        &diag,
        FourMemoryFamiliesReport {
            process_residency_and_arenas: f1_partial,
            governed_resources: f2,
            exact_requested_allocations: f3_unavail,
            sampled_heap: f4,
        },
        ReportProvenance {
            candidate_source: "server.log".to_owned(),
            work_schema_version: 2,
            commit: None,
            dirty: None,
            capture_mode: "diagnostics".to_owned(),
            control_source: None,
        },
        None,
    );

    let md = render_work_and_memory_markdown(&wm);
    assert_contains_rows(
        &md,
        &[
            "### Memory Measurement Families",
            "| Process residency & allocator arenas | `partial` |",
            "cumulative committed: unavailable",
            "| Governed resources | `complete` |",
            "shutdown settlement: 0 B (verified zero)",
            "| Exact requested allocations | `unavailable` |",
            "reference lacks hooks",
            "| Sampled heap | `complete` |",
            "Attribution only",
        ],
    );
    assert!(
        !md.contains("cumulative committed: 5.00 GiB"),
        "current committed snapshot must never render as cumulative committed:\n{md}"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_work_and_memory_json(dir.path(), &wm).expect("write report");
    let parsed: ClickBenchWorkAndMemoryReport =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read report"))
            .expect("parse report");
    assert_eq!(parsed, wm);
    let raw_val = serde_json::to_value(&wm).expect("serialize value");
    assert!(
        raw_val["memory_families"].get("total_bytes").is_none(),
        "four independent memory families must never expose a summed total"
    );
}

/// Verifies schema v2 `profile_v2` JSON parsing (all 11 observation families,
/// cache owners, `evidence_completeness: "inapplicable"`, missing vs zero,
/// max-folding for `max_chain`/`active_workers`/`peak_retained_bytes`), and
/// `load_work_diagnostics_json` accepting v1 & v2 while rejecting unknown
/// versions.
///
/// # Panics
///
/// Panics when v2 parsing, merging, or schema validation behaves incorrectly.
#[test]
fn parses_v2_counter_families_and_preserves_missing_vs_zero() {
    use super::work_diagnostics::{
        EvidenceStatus, WorkCounts, load_work_diagnostics_json, parse_settled_profile_line,
    };

    let trace_a = "12121212121212121212121212121212";
    let trace_b = "34343434343434343434343434343434";
    let line_v2 = format!(
        r#"{{"target":"bifrost_oracle::oracle::profile","fields":{{"message":"Oracle query work diagnostics","trace_id":"{trace_a}","evidence_completeness":"partial","profile_v2":{{"sources":{{"acquisitions":4,"rebinds":0}},"decode":{{"decoded_values":1024,"fallback_rows":0}},"dictionary":{{"code_lookups":256}},"payload":{{"gathered_rows":10}},"spill":{{"events":0}},"recovery":{{"execution_retries":1}},"hashing":{{"lookups":500,"max_chain":3}},"arrow":{{"cast_batches":2}},"metadata":{{"answered_granules":8}},"conditions":{{"known_all":3}},"execution":{{"physical_input_rows":10000,"active_workers":4}},"caches":{{"range":{{"hits":12,"misses":2,"peak_retained_bytes":4096}}}}}}}}}}"#
    );
    let line_v2_merge = format!(
        r#"{{"target":"bifrost_oracle::oracle::profile","fields":{{"message":"Oracle query profile","trace_id":"{trace_a}","profile_v2":{{"hashing":{{"max_chain":9}},"execution":{{"active_workers":8}},"caches":{{"range":{{"peak_retained_bytes":8192}}}}}}}}}}"#
    );
    let line_inapp = format!(
        r#"{{"target":"bifrost_oracle::oracle::profile","fields":{{"message":"Oracle query work diagnostics","trace_id":"{trace_b}","evidence_completeness":"inapplicable"}}}}"#
    );

    assert!(parse_settled_profile_line(&line_v2).is_some());
    assert!(parse_settled_profile_line(&line_inapp).is_some());

    let report = collect_report(
        &[(0, 0, trace_a), (1, 0, trace_b)],
        &[line_v2, line_v2_merge, line_inapp],
    );
    let rep_a = &report.repetitions[0];
    assert_eq!(rep_a.status, EvidenceStatus::Partial);
    let v2 = rep_a.counts.v2.as_ref().expect("v2 parsed");
    assert_eq!(v2.sources.as_ref().and_then(|s| s.acquisitions), Some(4));
    assert_eq!(v2.sources.as_ref().and_then(|s| s.rebinds), Some(0));
    assert_eq!(
        v2.sources.as_ref().and_then(|s| s.stream_builds),
        None,
        "omitted v2 counter must remain None (never 0)"
    );
    assert_eq!(v2.decode.as_ref().and_then(|d| d.fallback_rows), Some(0));
    assert_eq!(v2.hashing.as_ref().and_then(|h| h.max_chain), Some(9));
    assert_eq!(
        v2.execution.as_ref().and_then(|e| e.active_workers),
        Some(8)
    );
    assert_eq!(
        v2.caches.get("range").and_then(|c| c.peak_retained_bytes),
        Some(8192)
    );
    assert_eq!(
        report.repetitions[1].status,
        EvidenceStatus::Unavailable,
        "inapplicable without counters must not become complete"
    );

    // Omitted v1 fields deserialize cleanly as None via #[serde(default)].
    let minimal_counts: WorkCounts =
        serde_json::from_str(r#"{"prepared_tiles_consumed":0}"#).expect("minimal counts parse");
    assert_eq!(minimal_counts.prepared_tiles_consumed, Some(0));
    assert_eq!(minimal_counts.scans_built, None);

    // load_work_diagnostics_json accepts v1 & v2, rejects v99.
    let dir = tempfile::tempdir().expect("tempdir");
    let v2_path = dir.path().join("v2.json");
    let v2_json = serde_json::json!({
        "schema_version": 2,
        "unmatched_profile_records": 0,
        "repetitions": [{
            "query_id": 0,
            "run_idx": 0,
            "status": "inapplicable",
            "counts": { "scans_built": 0 }
        }]
    });
    std::fs::write(&v2_path, serde_json::to_string(&v2_json).expect("json")).expect("write");
    let loaded = load_work_diagnostics_json(&v2_path).expect("v2 artifact loads");
    assert_eq!(loaded.schema_version, 2);
    assert_eq!(loaded.repetitions[0].status, EvidenceStatus::NotApplicable);
    assert_eq!(loaded.repetitions[0].counts.scans_built, Some(0));
    assert_eq!(loaded.repetitions[0].counts.files_opened, None);

    let bad_path = dir.path().join("bad.json");
    std::fs::write(
        &bad_path,
        r#"{"schema_version":99,"repetitions":[],"unmatched_profile_records":0}"#,
    )
    .expect("write");
    assert!(load_work_diagnostics_json(&bad_path).is_err());
}

/// Verifies exact cold/warm work deltas against a matched diagnostic control
/// artifact (including negative/zero/positive deltas, `0` denominator handling,
/// missing-vs-zero separation, v2 dotted counters, and `--control-diagnostics`
/// CLI parsing).
///
/// # Panics
///
/// Panics if any delta, ratio, missing marker, or CLI parse check fails.
#[test]
fn computes_work_deltas_and_parses_control_flag() {
    use super::work_diagnostics::{
        DecodeWorkCounts, EvidenceStatus, RepetitionWorkEvidence, WorkCountsV2,
        WorkDiagnosticsReport,
    };
    use super::work_reports::{
        CounterDelta, WorkPhase, compute_work_deltas, render_work_and_memory_markdown,
    };
    use super::work_reports::{
        FourMemoryFamiliesReport, ReportProvenance, build_work_and_memory_report,
    };

    assert_eq!(
        CounterDelta::between(Some(0), Some(5)),
        CounterDelta {
            control: Some(0),
            candidate: Some(5),
            delta: Some(5),
            ratio: None,
        }
    );
    assert_eq!(
        CounterDelta::between(None, Some(0)).delta,
        None,
        "missing control must never coerce to 0"
    );
    assert_eq!(CounterDelta::between(Some(10), Some(7)).delta, Some(-3));

    let mut ctrl_counts = phase3_counts([10, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    ctrl_counts.bytes_read = Some(1000);
    ctrl_counts.scans_built = None;
    ctrl_counts.v2 = Some(WorkCountsV2 {
        decode: Some(DecodeWorkCounts {
            decoded_values: Some(500),
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut cand_counts = phase3_counts([6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    cand_counts.bytes_read = Some(1400);
    cand_counts.scans_built = Some(3);
    cand_counts.v2 = Some(WorkCountsV2 {
        decode: Some(DecodeWorkCounts {
            decoded_values: Some(300),
            ..Default::default()
        }),
        ..Default::default()
    });

    let matching_prov = |commit: &str| {
        Some(super::work_diagnostics::ExecutionProvenance {
            workload: "clickbench".to_owned(),
            files: 1,
            queries: Some(vec![0]),
            runs: 2,
            tuned: false,
            capture_mode: "diagnostics".to_owned(),
            dataset_rows: Some(1_000),
            commit: Some(commit.to_owned()),
            dirty: Some(false),
        })
    };
    let control = WorkDiagnosticsReport {
        schema_version: 2,
        unmatched_profile_records: 0,
        source_provenance: Some("control.json".to_owned()),
        execution_provenance: matching_prov("ctrl-sha"),
        repetitions: vec![
            RepetitionWorkEvidence {
                query_id: 0,
                run_idx: 0,
                trace_id: None,
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: ctrl_counts.clone(),
                reason: None,
                source_provenance: None,
            },
            RepetitionWorkEvidence {
                query_id: 0,
                run_idx: 1,
                trace_id: None,
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: ctrl_counts,
                reason: None,
                source_provenance: None,
            },
        ],
    };
    let candidate = WorkDiagnosticsReport {
        schema_version: 2,
        unmatched_profile_records: 0,
        source_provenance: Some("candidate.json".to_owned()),
        execution_provenance: matching_prov("cand-sha"),
        repetitions: vec![
            RepetitionWorkEvidence {
                query_id: 0,
                run_idx: 0,
                trace_id: None,
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: cand_counts.clone(),
                reason: None,
                source_provenance: None,
            },
            RepetitionWorkEvidence {
                query_id: 0,
                run_idx: 1,
                trace_id: None,
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: cand_counts,
                reason: None,
                source_provenance: None,
            },
        ],
    };
    let timings = [query_timing(0, "SELECT 0", vec![Some(0.020), Some(0.005)])];
    let deltas = compute_work_deltas(
        &candidate,
        &control,
        &timings,
        Some(&timings),
        "candidate.json",
        "control.json",
    );
    assert_eq!(deltas.deltas.len(), 2);
    let cold_d = &deltas.deltas[0];
    assert_eq!(cold_d.phase, WorkPhase::Cold);
    assert_eq!(cold_d.counters["prepared_tiles_consumed"].delta, Some(-4));
    assert_eq!(cold_d.counters["generic_decode_spans"].delta, Some(0));
    assert_eq!(cold_d.counters["bytes_read"].delta, Some(400));
    assert_eq!(cold_d.counters["scans_built"].delta, None);
    assert_eq!(cold_d.counters["decode.decoded_values"].delta, Some(-200));

    let wm = build_work_and_memory_report(
        &timings,
        &candidate,
        FourMemoryFamiliesReport::from_work_diagnostics(&candidate),
        ReportProvenance {
            candidate_source: "candidate.json".to_owned(),
            work_schema_version: 2,
            commit: None,
            dirty: None,
            capture_mode: "diagnostics".to_owned(),
            control_source: Some("control.json".to_owned()),
        },
        Some((&control, "control.json")),
    );
    let md = render_work_and_memory_markdown(&wm);
    assert_contains_rows(
        &md,
        &[
            "### Work Deltas (vs Matched Control)",
            "| Q00 | `cold` | `complete` | -4 | 0 | - | 0 | 0 | +400 | 0 |",
            "| Q00 | `warm_best_hot` | `complete` | -4 | 0 | - | 0 | 0 | +400 | 0 |",
            "### Evidence Completeness & Source Provenance",
        ],
    );

    let args = vec![
        "--diagnostics".to_owned(),
        "--control-diagnostics".to_owned(),
        "/tmp/control.json".to_owned(),
    ];
    let runner = ClickBenchRunner::parse_args(&args, std::path::Path::new("."))
        .expect("--control-diagnostics parses");
    assert_eq!(
        runner.config.control_diagnostics,
        Some(PathBuf::from("/tmp/control.json"))
    );
    assert!(
        ClickBenchRunner::parse_args(
            &["--control-diagnostics".to_owned()],
            std::path::Path::new(".")
        )
        .is_err()
    );
}

/// Verifies real runtime memory evidence populates all four independent memory
/// families from `BenchmarkSnapshot`, `AllocationWindowSnapshot`,
/// `ProfileNote`, and explicit `server.log` shutdown settlement lines without
/// fabricating `0 B` or substituting current committed for cumulative.
///
/// # Panics
///
/// Panics if any family drops real runtime evidence, marks unverified shutdown
/// as zero, or reports invalid allocation windows as complete.
#[test]
fn runtime_evidence_populates_four_memory_families_and_verifies_shutdown_zero() {
    use std::collections::BTreeMap;
    use wyrd_benchmark::allocation::{AllocationAttribution, AllocationWindowSnapshot};
    use wyrd_benchmark::{BenchmarkSnapshot, MetricSnapshot, MetricValue};
    use wyrd_capacity::profile::ProfileNote;

    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsReport};
    use super::work_reports::{
        FourMemoryFamiliesReport, RuntimeMemoryCapture, parse_shutdown_settlement_log,
    };

    let gauge = |kind: &str, value: f64, peak: f64| MetricSnapshot {
        name: "bifrost_oracle_local_bytes".to_owned(),
        labels: BTreeMap::from([("kind".to_owned(), kind.to_owned())]),
        rejected: 0,
        value: MetricValue::Gauge { value, peak },
    };
    let snapshot = BenchmarkSnapshot {
        process: "proc-1".to_owned(),
        pid: 42,
        taken_ns: 1_000,
        method: wyrd_benchmark::Method::current(),
        series: Vec::new(),
        scans: Vec::new(),
        metrics: vec![
            gauge("allocator_committed", 256.0, 512.0),
            gauge("root_reserved", 128.0, 1024.0),
            gauge("query_used", 64.0, 512.0),
            gauge("parked", 16.0, 64.0),
            gauge("cached", 32.0, 128.0),
            gauge("pinned", 8.0, 16.0),
        ],
        dropped: 0,
        invalid_labels: 0,
    };
    let win = AllocationWindowSnapshot {
        epoch: 1,
        attribution: AllocationAttribution::ProcessWide,
        alloc_calls: 10,
        alloc_zeroed_calls: 2,
        realloc_calls: 3,
        dealloc_calls: 12,
        failed_alloc_calls: 0,
        failed_realloc_calls: 0,
        requested_bytes: 4096,
        freed_bytes: 3072,
        live_added_bytes: 4096,
        live_removed_bytes: 3072,
        start_live_bytes: 100,
        end_live_bytes: 1124,
        peak_live_bytes: 2048,
        underflow_calls: 0,
        underflow_bytes: 0,
        overflow: false,
        live_bytes_valid: true,
        valid: true,
    };
    let capture = RuntimeMemoryCapture {
        snapshot: Some(snapshot),
        allocation_window: Some(Ok(win)),
        heap_enabled: true,
        profile_note: Some(ProfileNote {
            captures: vec!["profiles/heap-server-queries.pb.gz".to_owned()],
            ..ProfileNote::default()
        }),
    };
    let diag = WorkDiagnosticsReport {
        schema_version: 2,
        repetitions: Vec::new(),
        unmatched_profile_records: 0,
        source_provenance: None,
        execution_provenance: None,
    };
    let clean_log = r#"{"fields":{"message":"Oracle shutdown settlement released every byte","remaining_bytes":0,"allocator_committed_bytes":256,"root_reserved_bytes":0}}"#;
    let mem = FourMemoryFamiliesReport::from_runtime_evidence(
        &diag,
        &[],
        Some(&capture),
        Some(clean_log),
    );
    assert_eq!(
        mem.process_residency_and_arenas.current_committed_bytes,
        Some(256)
    );
    assert_eq!(
        mem.process_residency_and_arenas.peak_committed_bytes,
        Some(512)
    );
    assert_eq!(
        mem.process_residency_and_arenas.cumulative_committed_bytes,
        None
    );
    assert_eq!(mem.governed_resources.status, EvidenceStatus::Complete);
    assert_eq!(mem.governed_resources.reservation_peak_bytes, Some(1024));
    assert_eq!(mem.governed_resources.retained_balance_bytes, Some(120));
    assert_eq!(mem.governed_resources.shutdown_settled_bytes, Some(0));
    assert_eq!(mem.governed_resources.shutdown_verified_zero, Some(true));
    assert_eq!(
        mem.exact_requested_allocations.status,
        EvidenceStatus::Complete
    );
    assert_eq!(mem.exact_requested_allocations.successful_calls, Some(15));
    assert_eq!(mem.exact_requested_allocations.requested_bytes, Some(4096));
    assert_eq!(mem.sampled_heap.status, EvidenceStatus::Complete);
    assert_eq!(
        mem.sampled_heap.profile_artifact.as_deref(),
        Some("profiles/heap-server-queries.pb.gz")
    );

    // Absent warning must never fabricate 0 B settlement.
    let unverified =
        FourMemoryFamiliesReport::from_runtime_evidence(&diag, &[], None, Some("INFO ok"));
    assert_eq!(unverified.governed_resources.shutdown_settled_bytes, None);
    assert_eq!(unverified.governed_resources.shutdown_verified_zero, None);

    // Underflowed allocation window stays Partial, never Complete.
    let mut bad_win = win;
    bad_win.underflow_calls = 1;
    let bad_cap = RuntimeMemoryCapture {
        allocation_window: Some(Ok(bad_win)),
        ..RuntimeMemoryCapture::default()
    };
    let bad_mem = FourMemoryFamiliesReport::from_runtime_evidence(&diag, &[], Some(&bad_cap), None);
    assert_eq!(
        bad_mem.exact_requested_allocations.status,
        EvidenceStatus::Partial
    );

    // Non-zero residual log parses exact byte total and reports verified_zero = false.
    let residual_log = "WARN Oracle shutdown settlement retained bytes after=Ok(OracleSettlementSample { root_reserved_bytes: 100, cached_bytes: 20, pinned_bytes: 5, allocator_committed_bytes: 3 })";
    let obs = parse_shutdown_settlement_log(residual_log).expect("residual parsed");
    assert_eq!(obs.settled_bytes, Some(128));
    let fatal_log = "ERROR Oracle shutdown retained admission, resource, or peer state active_queries=0 queued_queries=0 reserved_memory_bytes=77 peer_running=0";
    assert_eq!(
        parse_shutdown_settlement_log(fatal_log).and_then(|o| o.settled_bytes),
        Some(77)
    );
}

/// Verifies `compute_work_deltas` fails closed on missing or mismatched
/// execution provenance and never selects a warm comparison when all warm
/// timings failed on either side.
///
/// # Panics
///
/// Panics if incompatible runs emit deltas or failed warm timings produce a
/// warm delta row.
#[test]
fn control_deltas_enforce_provenance_and_reject_all_failed_warm() {
    use super::work_diagnostics::{
        EvidenceStatus, ExecutionProvenance, RepetitionWorkEvidence, WorkCounts,
        WorkDiagnosticsReport,
    };
    use super::work_reports::{ControlCompatibility, WorkPhase, compute_work_deltas};

    let make_prov = |files: usize, tuned: bool| ExecutionProvenance {
        workload: "clickbench".to_owned(),
        files,
        queries: Some(vec![0]),
        runs: 3,
        tuned,
        capture_mode: "diagnostics".to_owned(),
        dataset_rows: Some(1_000),
        commit: None,
        dirty: None,
    };
    let make_report = |prov: Option<ExecutionProvenance>| WorkDiagnosticsReport {
        schema_version: 2,
        unmatched_profile_records: 0,
        source_provenance: None,
        execution_provenance: prov,
        repetitions: vec![
            RepetitionWorkEvidence {
                query_id: 0,
                run_idx: 0,
                trace_id: None,
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: WorkCounts {
                    scans_built: Some(2),
                    ..Default::default()
                },
                reason: None,
                source_provenance: None,
            },
            RepetitionWorkEvidence {
                query_id: 0,
                run_idx: 1,
                trace_id: None,
                status: EvidenceStatus::Complete,
                terminal_outcome: None,
                counts: WorkCounts {
                    scans_built: Some(1),
                    ..Default::default()
                },
                reason: None,
                source_provenance: None,
            },
        ],
    };

    let ok_timings = [query_timing(
        0,
        "SELECT 0",
        vec![Some(0.1), Some(0.05), Some(0.04)],
    )];
    let unverified = compute_work_deltas(
        &make_report(Some(make_prov(1, false))),
        &make_report(None),
        &ok_timings,
        Some(&ok_timings),
        "cand",
        "ctrl",
    );
    assert!(matches!(
        unverified.compatibility,
        ControlCompatibility::Unverified { .. }
    ));
    assert!(unverified.deltas.is_empty());

    let incompatible = compute_work_deltas(
        &make_report(Some(make_prov(1, true))),
        &make_report(Some(make_prov(2, false))),
        &ok_timings,
        Some(&ok_timings),
        "cand",
        "ctrl",
    );
    assert!(matches!(
        incompatible.compatibility,
        ControlCompatibility::Incompatible { .. }
    ));
    assert!(incompatible.deltas.is_empty());

    // All candidate warm timings failed -> only Cold delta emitted, never WarmBestHot.
    let failed_warm = [query_timing(0, "SELECT 0", vec![Some(0.1), None, None])];
    let cand_failed = compute_work_deltas(
        &make_report(Some(make_prov(1, false))),
        &make_report(Some(make_prov(1, false))),
        &failed_warm,
        Some(&ok_timings),
        "cand",
        "ctrl",
    );
    assert_eq!(cand_failed.compatibility, ControlCompatibility::Compatible);
    assert_eq!(cand_failed.deltas.len(), 1);
    assert_eq!(cand_failed.deltas[0].phase, WorkPhase::Cold);

    // All control warm timings failed -> only Cold delta emitted, never WarmBestHot.
    let ctrl_failed = compute_work_deltas(
        &make_report(Some(make_prov(1, false))),
        &make_report(Some(make_prov(1, false))),
        &ok_timings,
        Some(&failed_warm),
        "cand",
        "ctrl",
    );
    assert_eq!(ctrl_failed.deltas.len(), 1);
    assert_eq!(ctrl_failed.deltas[0].phase, WorkPhase::Cold);
}

/// Verifies `terminal_outcome` is preserved through JSON, plain-text fmt,
/// `profile_v2`, `Unavailable` records, and monotonic multi-record merges.
///
/// # Panics
///
/// Panics if any parser or merge path drops or downgrades `terminal_outcome`.
#[test]
fn terminal_outcome_preserved_across_json_text_unavailable_and_merge() {
    use super::work_diagnostics::{EvidenceStatus, TerminalOutcome, parse_settled_profile_line};

    let t_json = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let t_text = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let t_merge = "cccccccccccccccccccccccccccccccc";
    let line_json_unavail = format!(
        r#"{{"target":"bifrost_oracle::oracle::profile","fields":{{"message":"Oracle query work diagnostics","trace_id":"{t_json}","evidence_status":"unavailable","terminal_outcome":"Failed","profile_v2":{{"terminal_outcome":"failed"}}}}}}"#
    );
    let line_text = format!(
        r#"INFO bifrost_oracle::oracle::profile: message="Oracle query work diagnostics" trace_id={t_text} evidence_status=partial terminal_outcome=Cancelled scans_built=1"#
    );
    let line_merge_ok = format!(
        r#"{{"target":"bifrost_oracle::oracle::profile","fields":{{"message":"Oracle query work diagnostics","trace_id":"{t_merge}","evidence_status":"partial","terminal_outcome":"Succeeded","scans_built":1}}}}"#
    );
    let line_merge_fail = format!(
        r#"{{"target":"bifrost_oracle::oracle::profile","fields":{{"message":"Oracle query profile","trace_id":"{t_merge}","terminal_outcome":"Failed"}}}}"#
    );

    assert_eq!(
        parse_settled_profile_line(&line_json_unavail).and_then(|r| r.terminal_outcome),
        Some(TerminalOutcome::Failed)
    );
    let report = collect_report(
        &[(0, 0, t_json), (1, 0, t_text), (2, 0, t_merge)],
        &[line_json_unavail, line_text, line_merge_ok, line_merge_fail],
    );
    assert_eq!(report.repetitions[0].status, EvidenceStatus::Unavailable);
    assert_eq!(
        report.repetitions[0].terminal_outcome,
        Some(TerminalOutcome::Failed)
    );
    assert_eq!(
        report.repetitions[1].terminal_outcome,
        Some(TerminalOutcome::Cancelled)
    );
    assert_eq!(
        report.repetitions[2].terminal_outcome,
        Some(TerminalOutcome::Failed)
    );
}
