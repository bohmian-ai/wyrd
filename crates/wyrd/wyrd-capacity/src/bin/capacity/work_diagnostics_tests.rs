//! Unit tests for ClickBench CPU diagnostic query-work capture boundaries.

use std::collections::BTreeSet;
use std::path::PathBuf;

use wyrd_capacity::profile::{ProfileMode, ProfileNote};
use wyrd_capacity::release_server::Host;

use super::{
    ClickBenchConfig, ClickBenchRunMode, LoadMetrics, QueryTiming, ReportContext,
    build_result_json, clickbench_server_env, render_summary_markdown,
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
        profile,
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
        run_rows: vec![None, None, None],
        sample_col_names: None,
    }]
}

/// Verifies that [`clickbench_server_env`] enables
/// `WYRD_ORACLE_WORK_DIAGNOSTICS=1` if and only if CPU profiling is active
/// (`ProfileMode::Cpu` or `ProfileMode::Both`), leaving it unset for
/// unprofiled and heap-only runs regardless of `--tuned`.
#[test]
fn work_diagnostics_env_enabled_only_for_cpu_profile() {
    let cpu_default = clickbench_server_env(false, Some(ProfileMode::Cpu));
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

    let cpu_tuned = clickbench_server_env(true, Some(ProfileMode::Cpu));
    assert!(
        cpu_tuned.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")),
        "tuned CPU diagnostic launch must set {ORACLE_WORK_DIAGNOSTICS_ENV}=1; got {cpu_tuned:?}"
    );

    let both_default = clickbench_server_env(false, Some(ProfileMode::Both));
    assert!(
        both_default.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")),
        "combined CPU+heap diagnostic launch must set {ORACLE_WORK_DIAGNOSTICS_ENV}=1; got {both_default:?}"
    );

    for (label, env) in [
        ("unprofiled default", clickbench_server_env(false, None)),
        ("unprofiled tuned", clickbench_server_env(true, None)),
        (
            "heap-only default",
            clickbench_server_env(false, Some(ProfileMode::Heap)),
        ),
        (
            "heap-only tuned",
            clickbench_server_env(true, Some(ProfileMode::Heap)),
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
        format!(
            "2026-12-09T18:56:51.100000Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={} prepared_tiles_consumed=7 generic_decode_spans=0",
            trace_run_1.trace_id
        ),
        format!(
            "2026-12-09T18:56:51.250000Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={} prepared_tiles_consumed=2 generic_decode_spans=1",
            trace_run_0.trace_id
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
#[test]
fn work_diagnostics_classifies_missing_partial_and_not_applicable_without_zero_coercion() {
    use super::render_summary_markdown_with_diagnostics;
    use super::work_diagnostics::{EvidenceStatus, WorkDiagnosticsCollector};

    let mut collector = WorkDiagnosticsCollector::new();
    let trace_complete = "0123456789abcdef0123456789abcdef".to_owned();
    let trace_partial_remote = "fedcba9876543210fedcba9876543210".to_owned();
    let trace_missing = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned();
    let trace_unmatched = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned();

    collector.register_repetition(0, 0, trace_complete.clone());
    collector.register_repetition(0, 1, trace_partial_remote.clone());
    collector.register_repetition(0, 2, trace_missing.clone());
    collector.register_not_applicable(1, 0, "query skipped before execution");

    let log_lines = [
        // Complete record in ProfileFamily profile="..." format.
        format!(
            "2026-12-09T18:56:51.010Z DEBUG vala_bifrost_redux::oracle::profile: Oracle query profile trace_id={trace_complete} profile=\"Oracle.cut_read=100ns FusedScanExec.prepared_tiles_consumed=5 FusedScanExec.generic_decode_spans=0\""
        ),
        // Partial record: remote worker contribution missing (JSON format).
        format!(
            "{{\"message\":\"Oracle query work diagnostics\",\"fields\":{{\"trace_id\":\"{trace_partial_remote}\",\"prepared_tiles_consumed\":3,\"remote_contribution_missing\":true}}}}"
        ),
        // Unmatched trace ID: must NOT be assigned to trace_missing by arrival order.
        format!(
            "2026-12-09T18:56:51.050Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_unmatched} prepared_tiles_consumed=99 generic_decode_spans=4"
        ),
    ];

    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();

    assert_eq!(report.unmatched_profile_records, 1);
    assert_eq!(report.repetitions.len(), 4);

    // 0: Complete
    assert_eq!(report.repetitions[0].status, EvidenceStatus::Complete);
    assert_eq!(
        report.repetitions[0].counts.prepared_tiles_consumed,
        Some(5)
    );
    assert_eq!(report.repetitions[0].counts.generic_decode_spans, Some(0));

    // 1: Partial (remote contribution missing, generic_decode_spans stays None — never 0)
    assert_eq!(report.repetitions[1].status, EvidenceStatus::Partial);
    assert_eq!(
        report.repetitions[1].counts.prepared_tiles_consumed,
        Some(3)
    );
    assert_eq!(report.repetitions[1].counts.generic_decode_spans, None);

    // 2: Unavailable (trace_missing never matched; unmatched record does not leak into it)
    assert_eq!(report.repetitions[2].status, EvidenceStatus::Unavailable);
    assert_eq!(report.repetitions[2].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[2].counts.generic_decode_spans, None);

    // 3: NotApplicable
    assert_eq!(report.repetitions[3].status, EvidenceStatus::NotApplicable);
    assert_eq!(report.repetitions[3].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[3].counts.generic_decode_spans, None);

    // Summary markdown renders '-' for missing counts and includes statuses on CPU profile runs.
    let load = sample_load_metrics();
    let host = sample_host();
    let timings = sample_timings();
    let profile_note = ProfileNote::default();
    let cpu_cfg = sample_config(Some(ProfileMode::Cpu));
    let md = render_summary_markdown_with_diagnostics(
        &ReportContext {
            host: &host,
            commit: "deadbeef",
            dirty: false,
            config: &cpu_cfg,
            load: &load,
            timings: &timings,
            profile_note: &profile_note,
            verified: true,
            failures: &[],
        },
        Some(&report),
    );
    assert!(md.contains("### Work Diagnostics"), "summary:\n{md}");
    assert!(
        md.contains("| Q00 | 1 | `complete` | 5 | 0 |"),
        "summary:\n{md}"
    );
    assert!(
        md.contains("| Q00 | 2 | `partial` | 3 | - |"),
        "summary:\n{md}"
    );
    assert!(
        md.contains("| Q00 | 3 | `unavailable` | - | - |"),
        "summary:\n{md}"
    );
    assert!(
        md.contains("| Q01 | 1 | `not_applicable` | - | - |"),
        "summary:\n{md}"
    );
    assert!(
        md.contains("Unmatched settled profile records:** 1"),
        "summary:\n{md}"
    );
}

/// Verifies that all 11 Phase 3 REQ-011 work-diagnostic counters parse from
/// plain `INFO` lines, JSON lines, and `profile="..."` operator blobs, join
/// strictly by `trace_id`, round-trip through `work_diagnostics.json`, render
/// in `summary.md`, and keep omitted counters as `None` (never coerced to `0`).
#[test]
fn work_diagnostics_parses_joins_and_renders_all_eleven_phase3_counters() {
    use super::work_diagnostics::{
        EvidenceStatus, WorkCounts, WorkDiagnosticsCollector, WorkDiagnosticsReport,
        render_work_diagnostics_markdown, write_work_diagnostics_json,
    };

    let mut collector = WorkDiagnosticsCollector::new();
    let trace_text = "11111111111111111111111111111111".to_owned();
    let trace_json = "22222222222222222222222222222222".to_owned();
    let trace_blob = "33333333333333333333333333333333".to_owned();
    let trace_partial = "44444444444444444444444444444444".to_owned();

    collector.register_repetition(12, 0, trace_text.clone());
    collector.register_repetition(18, 0, trace_json.clone());
    collector.register_repetition(23, 0, trace_blob.clone());
    collector.register_repetition(31, 0, trace_partial.clone());

    // Emit records out of registration order to confirm strict trace_id joins.
    let log_lines = [
        // 1. JSON log line with all 11 counters.
        format!(
            "{{\"target\":\"vala_bifrost_redux::oracle::profile\",\"fields\":{{\"message\":\"Oracle query work diagnostics\",\"trace_id\":\"{trace_json}\",\"prepared_tiles_consumed\":10,\"generic_decode_spans\":0,\"code_domain_rows\":1000,\"deferred_materializations\":25,\"full_string_fallback_rows\":0,\"fused_distinct_rider_rows\":500,\"two_pass_admitted_keys\":12,\"two_pass_eliminated_rows\":4000,\"two_pass_declined\":0,\"topk_payload_rows_gathered\":10,\"unordered_limit_locked_groups\":0}}}}"
        ),
        // 2. Profile blob accumulating across two operators for all 11 counters.
        format!(
            "2026-12-09T20:10:00.000Z DEBUG vala_bifrost_redux::oracle::profile: Oracle query profile trace_id={trace_blob} profile=\"ScanA.prepared_tiles_consumed=2 ScanB.prepared_tiles_consumed=3 ScanA.generic_decode_spans=1 ScanA.code_domain_rows=50 ScanB.code_domain_rows=70 ScanA.deferred_materializations=4 ScanA.full_string_fallback_rows=6 ScanA.fused_distinct_rider_rows=8 ScanA.two_pass_admitted_keys=9 ScanA.two_pass_eliminated_rows=11 ScanA.two_pass_declined=1 ScanA.topk_payload_rows_gathered=13 ScanA.unordered_limit_locked_groups=14\""
        ),
        // 3. Partial record carrying only one Phase 3 counter (no baseline prepared/generic).
        format!(
            "2026-12-09T20:10:00.050Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_partial} two_pass_declined=1"
        ),
        // 4. Plain tracing::info! line matching QueryProfile::drop emission format.
        format!(
            "2026-12-09T20:10:00.100Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_text} prepared_tiles_consumed=7 generic_decode_spans=1 code_domain_rows=350 deferred_materializations=10 full_string_fallback_rows=6 fused_distinct_rider_rows=30 two_pass_admitted_keys=14 two_pass_eliminated_rows=100 two_pass_declined=2 topk_payload_rows_gathered=5 unordered_limit_locked_groups=10"
        ),
    ];

    collector.ingest_log_lines(log_lines.iter().map(String::as_str));
    let report = collector.finalize();
    assert_eq!(report.unmatched_profile_records, 0);
    assert_eq!(report.repetitions.len(), 4);

    assert_eq!(report.repetitions[0].status, EvidenceStatus::Complete);
    assert_eq!(
        report.repetitions[0].counts,
        WorkCounts {
            prepared_tiles_consumed: Some(7),
            generic_decode_spans: Some(1),
            code_domain_rows: Some(350),
            deferred_materializations: Some(10),
            full_string_fallback_rows: Some(6),
            fused_distinct_rider_rows: Some(30),
            two_pass_admitted_keys: Some(14),
            two_pass_eliminated_rows: Some(100),
            two_pass_declined: Some(2),
            topk_payload_rows_gathered: Some(5),
            unordered_limit_locked_groups: Some(10),
            extra: std::collections::BTreeMap::new(),
        }
    );

    assert_eq!(report.repetitions[1].status, EvidenceStatus::Complete);
    assert_eq!(
        report.repetitions[1].counts,
        WorkCounts {
            prepared_tiles_consumed: Some(10),
            generic_decode_spans: Some(0),
            code_domain_rows: Some(1000),
            deferred_materializations: Some(25),
            full_string_fallback_rows: Some(0),
            fused_distinct_rider_rows: Some(500),
            two_pass_admitted_keys: Some(12),
            two_pass_eliminated_rows: Some(4000),
            two_pass_declined: Some(0),
            topk_payload_rows_gathered: Some(10),
            unordered_limit_locked_groups: Some(0),
            extra: std::collections::BTreeMap::new(),
        }
    );

    assert_eq!(report.repetitions[2].status, EvidenceStatus::Complete);
    assert_eq!(
        report.repetitions[2].counts,
        WorkCounts {
            prepared_tiles_consumed: Some(5),
            generic_decode_spans: Some(1),
            code_domain_rows: Some(120),
            deferred_materializations: Some(4),
            full_string_fallback_rows: Some(6),
            fused_distinct_rider_rows: Some(8),
            two_pass_admitted_keys: Some(9),
            two_pass_eliminated_rows: Some(11),
            two_pass_declined: Some(1),
            topk_payload_rows_gathered: Some(13),
            unordered_limit_locked_groups: Some(14),
            extra: std::collections::BTreeMap::new(),
        }
    );

    // Partial record keeps omitted counters as None (never coerced to 0).
    assert_eq!(report.repetitions[3].status, EvidenceStatus::Partial);
    assert_eq!(report.repetitions[3].counts.two_pass_declined, Some(1));
    assert_eq!(report.repetitions[3].counts.prepared_tiles_consumed, None);
    assert_eq!(report.repetitions[3].counts.generic_decode_spans, None);
    assert_eq!(report.repetitions[3].counts.code_domain_rows, None);
    assert_eq!(
        report.repetitions[3].counts.unordered_limit_locked_groups,
        None
    );

    // Verify JSON round-trip preserves all 11 fields and explicit None values.
    let dir = tempfile::tempdir().expect("tempdir for work_diagnostics.json");
    let json_path =
        write_work_diagnostics_json(dir.path(), &report).expect("write work_diagnostics.json");
    let parsed: WorkDiagnosticsReport =
        serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read artifact"))
            .expect("parse work_diagnostics.json");
    assert_eq!(parsed, report);

    // Verify Markdown renders all 11 columns and uses '-' for missing values.
    let md = render_work_diagnostics_markdown(Some(&report));
    assert!(
        md.contains("| Q12 | 1 | `complete` | 7 | 1 | 350 | 10 | 6 | 30 | 14 | 100 | 2 | 5 | 10 |"),
        "markdown:\n{md}"
    );
    assert!(
        md.contains(
            "| Q18 | 1 | `complete` | 10 | 0 | 1000 | 25 | 0 | 500 | 12 | 4000 | 0 | 10 | 0 |"
        ),
        "markdown:\n{md}"
    );
    assert!(
        md.contains("| Q31 | 1 | `partial` | - | - | - | - | - | - | - | - | 1 | - | - |"),
        "markdown:\n{md}"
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
            "2026-12-09T20:15:00.001Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_partial_text} evidence_status=partial prepared_tiles_consumed=4 generic_decode_spans=1"
        ),
        // 2. Plain-text unavailable appearing BEFORE numeric zero counters: must stay Unavailable with None counts.
        format!(
            "2026-12-09T20:15:00.002Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_unavailable_before_zeros} evidence_status=unavailable prepared_tiles_consumed=0 generic_decode_spans=0"
        ),
        // 3. Plain-text unavailable omitting numeric counters (canonical QueryProfile::drop emission).
        format!(
            "2026-12-09T20:15:00.003Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_unavailable_omitted} evidence_status=unavailable"
        ),
        // 4. JSON partial with baseline counters present: must stay Partial (never Complete).
        format!(
            "{{\"target\":\"vala_bifrost_redux::oracle::profile\",\"fields\":{{\"message\":\"Oracle query work diagnostics\",\"trace_id\":\"{trace_partial_json}\",\"evidence_status\":\"partial\",\"prepared_tiles_consumed\":3,\"generic_decode_spans\":0}}}}"
        ),
        // 5. Multi-line merge for same trace_id: DEBUG profile line with zeros followed by INFO unavailable.
        format!(
            "2026-12-09T20:15:00.004Z DEBUG vala_bifrost_redux::oracle::profile: Oracle query profile trace_id={trace_unavailable_merged} profile=\"FusedScalarAggregateExec.prepared_tiles_consumed=0 FusedScalarAggregateExec.generic_decode_spans=0\""
        ),
        format!(
            "2026-12-09T20:15:00.005Z  INFO vala_bifrost_redux::oracle::profile: Oracle query work diagnostics trace_id={trace_unavailable_merged} evidence_status=unavailable"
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
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::work_diagnostics::{
        EvidenceStatus, WorkDiagnosticsCollector, generate_trace_context,
    };

    /// Shared in-memory `MakeWriter` capturing `tracing_subscriber::fmt` lines.
    #[derive(Clone, Default)]
    struct SharedBufWriter(Arc<Mutex<Vec<u8>>>);

    struct GuardWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for GuardWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buf lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBufWriter {
        type Writer = GuardWriter;

        fn make_writer(&'a self) -> Self::Writer {
            GuardWriter(Arc::clone(&self.0))
        }
    }

    let emit_query_profile_events =
        |trace_run_0: &str, trace_run_1: &str, trace_partial: &str, trace_unavailable: &str| {
            // Emit run 1 BEFORE run 0 (reversed settlement order).
            tracing::info!(
                target: "vala_bifrost_redux::oracle::profile",
                trace_id = %trace_run_1,
                evidence_status = %"complete",
                prepared_tiles_consumed = 7_u64,
                generic_decode_spans = 0_u64,
                code_domain_rows = 420_u64,
                deferred_materializations = 12_u64,
                full_string_fallback_rows = 0_u64,
                fused_distinct_rider_rows = 80_u64,
                two_pass_admitted_keys = 10_u64,
                two_pass_eliminated_rows = 500_u64,
                two_pass_declined = 0_u64,
                topk_payload_rows_gathered = 5_u64,
                unordered_limit_locked_groups = 0_u64,
                "Oracle query work diagnostics"
            );
            tracing::info!(
                target: "vala_bifrost_redux::oracle::profile",
                trace_id = %trace_run_0,
                evidence_status = %"complete",
                prepared_tiles_consumed = 2_u64,
                generic_decode_spans = 1_u64,
                code_domain_rows = 110_u64,
                deferred_materializations = 3_u64,
                full_string_fallback_rows = 4_u64,
                fused_distinct_rider_rows = 15_u64,
                two_pass_admitted_keys = 6_u64,
                two_pass_eliminated_rows = 40_u64,
                two_pass_declined = 1_u64,
                topk_payload_rows_gathered = 2_u64,
                unordered_limit_locked_groups = 9_u64,
                "Oracle query work diagnostics"
            );
            tracing::info!(
                target: "vala_bifrost_redux::oracle::profile",
                trace_id = %trace_partial,
                evidence_status = %"partial",
                prepared_tiles_consumed = 3_u64,
                generic_decode_spans = 0_u64,
                code_domain_rows = 0_u64,
                deferred_materializations = 0_u64,
                full_string_fallback_rows = 0_u64,
                fused_distinct_rider_rows = 0_u64,
                two_pass_admitted_keys = 0_u64,
                two_pass_eliminated_rows = 0_u64,
                two_pass_declined = 0_u64,
                topk_payload_rows_gathered = 0_u64,
                unordered_limit_locked_groups = 0_u64,
                "Oracle query work diagnostics"
            );
            tracing::info!(
                target: "vala_bifrost_redux::oracle::profile",
                trace_id = %trace_unavailable,
                evidence_status = %"unavailable",
                "Oracle query work diagnostics"
            );
        };

    let trace_run_0 = generate_trace_context().trace_id;
    let trace_run_1 = generate_trace_context().trace_id;
    let trace_partial = generate_trace_context().trace_id;
    let trace_unavailable = generate_trace_context().trace_id;

    let buf = SharedBufWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(buf.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        emit_query_profile_events(
            &trace_run_0,
            &trace_run_1,
            &trace_partial,
            &trace_unavailable,
        );
    });

    let captured = String::from_utf8(buf.0.lock().expect("buf lock").clone())
        .expect("captured tracing output is UTF-8");
    assert!(
        !captured.trim().is_empty(),
        "tracing_subscriber must capture emitted QueryProfile lines"
    );

    let mut collector = WorkDiagnosticsCollector::new();
    collector.register_repetition(0, 0, trace_run_0.clone());
    collector.register_repetition(0, 1, trace_run_1.clone());
    collector.register_repetition(1, 0, trace_partial.clone());
    collector.register_repetition(1, 1, trace_unavailable.clone());
    collector.ingest_log_lines(captured.lines());
    let report = collector.finalize();

    assert_eq!(report.unmatched_profile_records, 0, "captured:\n{captured}");
    assert_eq!(report.repetitions.len(), 4);

    // Run 0 received its own counts despite settling AFTER run 1.
    assert_eq!(report.repetitions[0].status, EvidenceStatus::Complete);
    assert_eq!(
        report.repetitions[0].counts.prepared_tiles_consumed,
        Some(2)
    );
    assert_eq!(report.repetitions[0].counts.generic_decode_spans, Some(1));
    assert_eq!(report.repetitions[0].counts.code_domain_rows, Some(110));
    assert_eq!(
        report.repetitions[0].counts.unordered_limit_locked_groups,
        Some(9)
    );

    // Run 1 received its own counts despite settling BEFORE run 0.
    assert_eq!(report.repetitions[1].status, EvidenceStatus::Complete);
    assert_eq!(
        report.repetitions[1].counts.prepared_tiles_consumed,
        Some(7)
    );
    assert_eq!(report.repetitions[1].counts.generic_decode_spans, Some(0));
    assert_eq!(report.repetitions[1].counts.code_domain_rows, Some(420));
    assert_eq!(
        report.repetitions[1].counts.topk_payload_rows_gathered,
        Some(5)
    );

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
