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
