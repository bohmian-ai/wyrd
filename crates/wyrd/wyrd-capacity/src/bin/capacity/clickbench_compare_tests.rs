//! Unit, negative-control, and real producer-to-reader round-trip tests for
//! native ClickBench reporting, provenance validation, independent diagnostic
//! winner pairing, complete-only aggregation, stage-specific reuse-regime
//! enforcement, per-query confirmation gating, and full Q00–Q42 rendering.

use std::fs;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::clickbench::modes::{
    ALLOCATIONS_SCHEMA_VERSION, ClickBenchAllocationsArtifact, ClickBenchArtifactProvenance,
    ClickBenchRunManifest, RUN_MANIFEST_SCHEMA_VERSION, RepetitionManifestEntry, sha256_hex,
    write_allocations_artifact, write_run_manifest, write_work_diagnostics_artifact,
};
use crate::clickbench::work_reports::{
    ExactRequestedAllocationsFamily, FourMemoryFamiliesReport, GovernedResourcesFamily,
    ProcessResidencyFamily, SampledHeapFamily,
};

use crate::clickbench::report::{ReportContext, build_result_json};
use crate::clickbench::{ClickBenchConfig, ClickBenchRunMode, LoadMetrics, QueryTiming};
use wyrd_capacity::profile::ProfileNote;
use wyrd_capacity::release_server::Host;

fn write_json(path: &Path, value: &serde_json::Value) -> String {
    let text = serde_json::to_string_pretty(value).expect("serialize json");
    fs::write(path, &text).expect("write json");
    sha256_hex(text.as_bytes())
}

fn build_official_result_via_producer(
    matrix: &[Vec<Option<f64>>],
    files: usize,
    vcpus: usize,
    mem_gib: u64,
    mode: ClickBenchMode,
) -> (serde_json::Value, Vec<RepetitionManifestEntry>) {
    let timings: Vec<QueryTiming> = matrix
        .iter()
        .enumerate()
        .map(|(qid, reps)| QueryTiming {
            query_id: qid,
            sql: format!("SELECT {qid}"),
            run_secs: reps.clone(),
            rows: Some(1),
            error: None,
            rss: None,
            run_trace_ids: vec![None; reps.len()],
            run_cancelled: vec![false; reps.len()],
            run_errors: vec![None; reps.len()],
            run_rows: vec![None; reps.len()],
            sample_col_names: None,
        })
        .collect();
    let repetitions: Vec<RepetitionManifestEntry> = timings
        .iter()
        .flat_map(|t| {
            t.run_secs
                .iter()
                .enumerate()
                .map(|(idx, &elapsed_secs)| RepetitionManifestEntry {
                    query_id: t.query_id,
                    repetition: idx + 1,
                    trace_id: None,
                    elapsed_secs,
                    cancelled: false,
                    error: None,
                })
        })
        .collect();
    let load = LoadMetrics {
        load_time_secs: 12.5,
        rows_loaded: 1_000_000,
        rows_per_sec: 80_000.0,
        data_size_bytes: 536_870_912,
        published_objects: 4,
        live_vortex_bytes: 536_870_912,
        live_vortex_objects: 4,
        live_parquet_bytes: 0,
        live_parquet_objects: 0,
        total_disk_bytes: 1_073_741_824,
        total_vortex_bytes: 1_073_741_824,
        total_vortex_objects: 4,
        storage_format: "vortex".to_owned(),
    };
    let config = ClickBenchConfig {
        files,
        queries: None,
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
        reuse_regime: Some(ReuseRegime::Disabled),
        control_diagnostics: None,
        control_hardware: None,
    };
    let host = Host {
        cpu_model: "Test CPU".to_owned(),
        cpus: vcpus,
        memory_bytes: mem_gib << 30,
        os: "Linux",
        os_version: "6.0".to_owned(),
        arch: "x86_64",
    };
    let profile_note = ProfileNote::default();
    let doc = build_result_json(&ReportContext {
        host: &host,
        commit: "abc1234",
        dirty: false,
        config: &config,
        load: &load,
        timings: &timings,
        profile_note: &profile_note,
        verified: true,
        failures: &[],
    });
    (
        serde_json::to_value(&doc).expect("serialize producer result"),
        repetitions,
    )
}

fn uniform_matrix(cold_s: f64, rep2_s: f64, rep3_s: f64) -> Vec<Vec<Option<f64>>> {
    (0..TOTAL_QUERIES)
        .map(|_| vec![Some(cold_s), Some(rep2_s), Some(rep3_s)])
        .collect()
}

fn official_manifest(
    dir: &Path,
    run_id: &str,
    result_sha256: &str,
    mode: ClickBenchMode,
    reuse_regime: ReuseRegime,
    repetitions: Vec<RepetitionManifestEntry>,
) -> PathBuf {
    let manifest = ClickBenchRunManifest {
        schema_version: RUN_MANIFEST_SCHEMA_VERSION,
        run_id: run_id.to_owned(),
        commit: "abc1234".to_owned(),
        dirty: false,
        workload: "hits-f100-r3-default-all".to_owned(),
        mode,
        official_latency_eligible: mode.official_latency_eligible(),
        reuse_regime: Some(reuse_regime),
        files: 100,
        runs: 3,
        queries: None,
        execution_scope: "full".to_owned(),
        tuned: false,
        server_vcpus: 16,
        server_memory_gib: 32,
        result_sha256: result_sha256.to_owned(),
        repetitions,
    };
    write_run_manifest(dir, &manifest).expect("write manifest")
}

fn full_provenance(
    run_id: &str,
    mode: &str,
    reuse_regime: ReuseRegime,
) -> ClickBenchArtifactProvenance {
    ClickBenchArtifactProvenance {
        workload: Some("clickbench".to_owned()),
        run_id: Some(run_id.to_owned()),
        mode: Some(mode.to_owned()),
        reuse_regime: Some(reuse_regime),
        files: Some(100),
        runs: Some(3),
        queries: None,
        execution_scope: Some("full".to_owned()),
        tuned: Some(false),
        server_vcpus: Some(16),
        server_memory_gib: Some(32),
        commit: Some("abc1234".to_owned()),
        dirty: Some(false),
        sha256: None,
    }
}

fn reference_queries() -> serde_json::Value {
    serde_json::Value::Array(
        (0..TOTAL_QUERIES)
            .map(|qid| {
                json!({
                    "query": format!("Q{qid:02}"),
                    "times_ms": [20.0, 10.0, 11.0],
                    "cold_ms": 20.0,
                    "best_hot_ms": 10.0,
                    "instructions": 1_000_000_u64,
                    "cache_misses": if qid == 1 { Some(0_u64) } else { Some(500_u64) },
                    "rss_mb": 1024.0,
                    "hwm_mb": 2048.0
                })
            })
            .collect(),
    )
}

fn payload_sha256(val: &serde_json::Value) -> String {
    let canonical = canonicalize_json(val);
    sha256_hex(&serde_json::to_vec(&canonical).expect("canonical serialize"))
}

fn write_reference_envelope(
    path: &Path,
    queries: &serde_json::Value,
    reuse_regime: &str,
) -> String {
    let digest = payload_sha256(queries);
    write_json(
        path,
        &json!({
            "provenance": {
                "workload": "clickbench",
                "mode": "reference",
                "reuse_regime": reuse_regime,
                "files": 100,
                "runs": 3,
                "server_vcpus": 16,
                "server_memory_gib": 32,
                "execution_scope": "full",
                "sha256": digest
            },
            "queries": queries
        }),
    )
}

#[test]
fn qualified_hot_rep_requires_three_reps_and_breaks_ties_to_rep2() {
    let tie = select_qualified_hot_rep(&[Some(0.050), Some(0.020), Some(0.020)]).expect("tie ok");
    assert_eq!(tie.repetition, 2);
    assert!((tie.latency_ms - 20.0).abs() < 1e-6);
    assert!((tie.spread_ms - 0.0).abs() < 1e-6);

    let rep3 = select_qualified_hot_rep(&[Some(0.050), Some(0.025), Some(0.019)]).expect("rep3");
    assert_eq!(rep3.repetition, 3);
    assert!((rep3.latency_ms - 19.0).abs() < 1e-6);

    assert!(select_qualified_hot_rep(&[Some(0.050), None, None]).is_err());
    assert!(select_qualified_hot_rep(&[Some(0.050), Some(0.020), None]).is_err());
    assert!(select_qualified_hot_rep(&[None, Some(0.020), Some(0.019)]).is_err());
    assert!(select_qualified_hot_rep(&[Some(0.050), Some(0.020)]).is_err());
    assert!(select_qualified_hot_rep(&[Some(0.050), Some(f64::NAN), Some(0.019)]).is_err());
    assert!(select_qualified_hot_rep(&[Some(0.050), Some(-0.001), Some(0.019)]).is_err());
}

#[test]
fn regression_classification_requires_per_query_confirmation_beyond_combined_spread() {
    // Within spread.
    assert_eq!(
        classify_regression(
            Some(2.0),
            Some(15.0),
            Some(3.0),
            Some((12.0, Some(90.0), 0.5))
        ),
        RegressionStatus::FlaggedWithinSpread
    );
    // Beyond initial spread, no confirmation artifact.
    assert_eq!(
        classify_regression(Some(12.0), Some(50.0), Some(1.0), None),
        RegressionStatus::FlaggedAwaitingConfirmation
    );
    // Confirmation run did NOT regress -> stays unconfirmed.
    assert_eq!(
        classify_regression(
            Some(12.0),
            Some(50.0),
            Some(1.0),
            Some((0.5, Some(2.0), 0.5))
        ),
        RegressionStatus::FlaggedAwaitingConfirmation
    );
    // Confirmation run regressed, but combined spread swallows delta.
    assert_eq!(
        classify_regression(
            Some(12.0),
            Some(50.0),
            Some(1.0),
            Some((13.0, Some(55.0), 14.0))
        ),
        RegressionStatus::FlaggedAwaitingConfirmation
    );
    // Confirmation run regressed beyond combined spread.
    assert_eq!(
        classify_regression(
            Some(12.0),
            Some(50.0),
            Some(1.0),
            Some((14.0, Some(58.0), 1.5))
        ),
        RegressionStatus::ConfirmedRegression
    );
}

/// Real producer-to-reader round trip using separate official (NO trace_id),
/// confirmation, work, allocation, and hardware artifacts produced by the
/// actual serialization helpers.
#[test]
fn producer_to_reader_round_trip_pairs_independent_winners_and_confirms_per_query() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cand_dir = dir.path().join("cand");
    let ctrl_dir = dir.path().join("ctrl");
    let conf_dir = dir.path().join("confirm");
    let work_dir = dir.path().join("work");
    let alloc_dir = dir.path().join("alloc");
    for d in [&cand_dir, &ctrl_dir, &conf_dir, &work_dir, &alloc_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }

    // Official candidate: Q02 regresses +15 ms (confirmed); Q04 regresses +12 ms (NOT confirmed).
    let mut cand_m = uniform_matrix(0.030, 0.012, 0.012);
    cand_m[2] = vec![Some(0.050), Some(0.027), Some(0.028)];
    cand_m[4] = vec![Some(0.050), Some(0.024), Some(0.025)];
    let ctrl_m = uniform_matrix(0.030, 0.012, 0.013);
    let mut conf_m = uniform_matrix(0.030, 0.012, 0.012);
    conf_m[2] = vec![Some(0.050), Some(0.028), Some(0.029)];

    let cand_path = cand_dir.join("result.json");
    let ctrl_path = ctrl_dir.join("result.json");
    let conf_path = conf_dir.join("result.json");
    let (cand_doc, cand_reps) =
        build_official_result_via_producer(&cand_m, 100, 16, 32, ClickBenchMode::Default);
    let (ctrl_doc, ctrl_reps) =
        build_official_result_via_producer(&ctrl_m, 100, 16, 32, ClickBenchMode::Default);
    let (conf_doc, conf_reps) =
        build_official_result_via_producer(&conf_m, 100, 16, 32, ClickBenchMode::Default);
    let cand_sha = write_json(&cand_path, &cand_doc);
    let ctrl_sha = write_json(&ctrl_path, &ctrl_doc);
    let conf_sha = write_json(&conf_path, &conf_doc);
    official_manifest(
        &cand_dir,
        "official-cand",
        &cand_sha,
        ClickBenchMode::Default,
        ReuseRegime::Disabled,
        cand_reps,
    );
    official_manifest(
        &ctrl_dir,
        "official-ctrl",
        &ctrl_sha,
        ClickBenchMode::Default,
        ReuseRegime::Disabled,
        ctrl_reps,
    );
    official_manifest(
        &conf_dir,
        "official-conf",
        &conf_sha,
        ClickBenchMode::Default,
        ReuseRegime::Disabled,
        conf_reps,
    );

    let ref_path = dir.path().join("reference.json");
    let ref_sha = write_reference_envelope(&ref_path, &reference_queries(), "disabled");

    let work_prov = full_provenance("diag-work-run", "diagnostics", ReuseRegime::Disabled);
    let mut work_rep_json = Vec::with_capacity(TOTAL_QUERIES * 3);
    let mut work_reps = Vec::with_capacity(TOTAL_QUERIES * 3);
    for qid in 0..TOTAL_QUERIES {
        for (run_idx, elapsed, scans, segs, hashes, dicts) in [
            (0_usize, 0.030_f64, 1_u64, 10_u64, 100_u64, 2_u64),
            (
                1_usize,
                0.015_f64,
                if qid == 0 { 99 } else { 1 },
                2_u64,
                20_u64,
                1_u64,
            ),
            (
                2_usize,
                if qid == 0 { 0.010_f64 } else { 0.020_f64 },
                0_u64,
                3_u64,
                30_u64,
                2_u64,
            ),
        ] {
            let tid = format!("wt-{qid}-{run_idx}");
            work_rep_json.push(json!({
                "query_id": qid,
                "run_idx": run_idx,
                "trace_id": tid,
                "status": "complete",
                "counts": {
                    "scans_built": scans,
                    "files_opened": 3,
                    "bytes_read": 4096,
                    "segments_scanned": segs,
                    "hashes_computed": hashes,
                    "dict_slices_materialized": dicts
                }
            }));
            work_reps.push(RepetitionManifestEntry {
                query_id: qid,
                repetition: run_idx + 1,
                trace_id: Some(tid),
                elapsed_secs: Some(elapsed),
                cancelled: false,
                error: None,
            });
        }
    }
    let mut work_json = json!({
        "schema_version": 2,
        "unmatched_profile_records": 0,
        "repetitions": work_rep_json
    });
    let work_path = write_work_diagnostics_artifact(
        &work_dir.join("work_diagnostics.json"),
        &mut work_json,
        &work_prov,
        &work_reps,
    )
    .expect("write work artifact");

    // Separate --allocations artifact produced via real writer.
    let alloc_artifact = ClickBenchAllocationsArtifact {
        schema_version: ALLOCATIONS_SCHEMA_VERSION,
        provenance: full_provenance("alloc-run", "allocations", ReuseRegime::Disabled),
        allocation_window: Some(wyrd_benchmark::allocation::AllocationWindowSnapshot {
            epoch: 1,
            attribution: wyrd_benchmark::allocation::AllocationAttribution::ProcessWide,
            alloc_calls: 500,
            alloc_zeroed_calls: 10,
            realloc_calls: 5,
            dealloc_calls: 500,
            failed_alloc_calls: 0,
            failed_realloc_calls: 0,
            requested_bytes: 1_048_576,
            freed_bytes: 1_047_552,
            live_added_bytes: 1_048_576,
            live_removed_bytes: 1_047_552,
            start_live_bytes: 0,
            end_live_bytes: 1024,
            peak_live_bytes: 262_144,
            underflow_calls: 0,
            underflow_bytes: 0,
            overflow: false,
            live_bytes_valid: true,
            valid: true,
        }),
        allocation_error: None,
        memory_families: FourMemoryFamiliesReport {
            process_residency_and_arenas: ProcessResidencyFamily::from_measurements(
                "mimalloc",
                Some(209_715_200),
                Some(104_857_600),
                None,
                None,
                None,
            ),
            governed_resources: GovernedResourcesFamily::from_measurements(
                "governed",
                Some(67_108_864),
                Some(0),
                Some(0),
                None,
            ),
            exact_requested_allocations: ExactRequestedAllocationsFamily::from_snapshot(
                "CountingMiMalloc",
                Some(515),
                Some(1_048_576),
                Some(1024),
                Some(262_144),
                true,
                false,
            ),
            sampled_heap: SampledHeapFamily::unavailable("not requested"),
        },
        repetitions: vec![],
    };
    let alloc_path = write_allocations_artifact(&alloc_dir, &alloc_artifact).expect("write allocs");

    // Separate hardware artifact with canonical payload sha256.
    // Q00 has all 3 paired reps (rep 2 beats rep 3); Q03 lacks timing-rep identity.
    let hw_queries = json!([
        { "query": "Q00", "run_id": "hw-run", "repetition": 1, "trace_id": "hw-0-1", "wall_ms": 30.0, "instructions": 3_000_000, "cache_misses": 500 },
        { "query": "Q00", "run_id": "hw-run", "repetition": 2, "trace_id": "hw-0-2", "wall_ms": 11.0, "rows": 1000, "instructions": 2_000_000, "cycles": 1_000_000, "ipc": 2.0, "cache_misses": 250 },
        { "query": "Q00", "run_id": "hw-run", "repetition": 3, "trace_id": "hw-0-3", "wall_ms": 12.0, "instructions": 2_500_000, "cache_misses": 300 },
        { "query": "Q03", "instructions": 500_000, "cache_misses": 100 }
    ]);
    let hw_path = dir.path().join("hardware.json");
    write_json(
        &hw_path,
        &json!({
            "provenance": {
                "workload": "clickbench",
                "run_id": "hw-run",
                "mode": "hardware",
                "tuned": false,
                "reuse_regime": "disabled",
                "files": 100,
                "runs": 3,
                "server_vcpus": 16,
                "server_memory_gib": 32,
                "execution_scope": "full",
                "sha256": payload_sha256(&hw_queries)
            },
            "queries": hw_queries
        }),
    );

    let req = CompareRequest {
        candidate: cand_path,
        control: ctrl_path,
        reference: ref_path,
        stage: ComparisonStage::Stage1,
        work: Some(work_path),
        allocations: Some(alloc_path),
        hardware: Some(hw_path),
        confirm_candidate: Some(conf_path),
        candidate_manifest: None,
        control_manifest: None,
        confirm_candidate_manifest: None,
        candidate_regime: None,
        control_regime: None,
        confirm_candidate_regime: None,
        reference_regime: None,
        expected_sha256: ExpectedChecksums {
            candidate: Some(cand_sha),
            control: Some(ctrl_sha),
            confirm_candidate: Some(conf_sha),
            reference: Some(ref_sha),
            ..ExpectedChecksums::default()
        },
    };

    let md = compare_clickbench(&req).expect("round-trip comparison succeeds");
    // All 43 queries and exact header present.
    assert!(md.contains("| Query | Cold | Hot | Ref | Δms | Δ% | InsR | CmR | BiC | RefC | IPC | Instructions/row | Work | Allocation | Evidence |"));
    for qid in 0..TOTAL_QUERIES {
        assert!(md.contains(&format!("| Q{qid:02} |")), "missing Q{qid:02}");
    }
    // Q00 picks work run's own winner (rep 3, `sc=0`) and hw run's own winner (rep 2, `2.00`).
    let q00 = md.lines().find(|l| l.starts_with("| Q00 |")).expect("Q00");
    assert!(
        q00.contains("sc=0 f=3 b=4096"),
        "Q00 work winner mismatch: {q00}"
    );
    assert!(q00.contains("work=complete/own-winner(r3)"), "{q00}");
    assert!(q00.contains("hw=own-winner(r2)"), "{q00}");
    assert!(q00.contains("2.00"), "{q00}");
    // Q01 RefC Some(0) distinct from None.
    let q01 = md.lines().find(|l| l.starts_with("| Q01 |")).expect("Q01");
    assert!(q01.contains("| 0 |"), "{q01}");
    // Q03 missing timing-rep identity stays unavailable.
    let q03 = md.lines().find(|l| l.starts_with("| Q03 |")).expect("Q03");
    assert!(q03.contains("hw=unavailable(missing-rep-id)"), "{q03}");
    // Cold and warm work separated with COMPLETE totals across all 43 queries (43 cold / 86 warm).
    assert!(md.contains("| Cold (rep 1) | 43/43 | 430 | 4300 | 86 |"));
    assert!(md.contains("| Warm (reps 2..N) | 86/86 | 215 | 2150 | 129 |"));
    // Allocation accounting consumed directly from allocations.json.
    assert!(md.contains("| Successful calls (process-wide) | 515 | complete |"));
    assert!(md.contains("| Shutdown settled bytes | 0 | verified_zero=true |"));
    // Per-query confirmation: Q02 CONFIRMED_REGRESSION, Q04 FLAGGED_UNCONFIRMED.
    assert!(md.contains("| 1 | Q02 |"));
    assert!(md.contains("CONFIRMED_REGRESSION"));
    assert!(md.contains("FLAGGED_UNCONFIRMED"));
}

#[test]
fn negative_controls_reject_incomplete_duplicates_tampered_payload_and_missing_provenance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cand_dir = dir.path().join("cand");
    let ctrl_dir = dir.path().join("ctrl");
    fs::create_dir_all(&cand_dir).expect("mkdir");
    fs::create_dir_all(&ctrl_dir).expect("mkdir");

    // Incomplete candidate (< 3 successful reps) MUST reject comparison.
    let mut bad_m = uniform_matrix(0.030, 0.012, 0.012);
    bad_m[5] = vec![Some(0.030), None, None];
    let cand_path = cand_dir.join("result.json");
    let ctrl_path = ctrl_dir.join("result.json");
    let (bad_doc, bad_reps) =
        build_official_result_via_producer(&bad_m, 100, 16, 32, ClickBenchMode::Default);
    let (ctrl_doc, ctrl_reps) = build_official_result_via_producer(
        &uniform_matrix(0.030, 0.012, 0.013),
        100,
        16,
        32,
        ClickBenchMode::Default,
    );
    let bad_sha = write_json(&cand_path, &bad_doc);
    let ctrl_sha = write_json(&ctrl_path, &ctrl_doc);
    official_manifest(
        &cand_dir,
        "bad",
        &bad_sha,
        ClickBenchMode::Default,
        ReuseRegime::Disabled,
        bad_reps,
    );
    official_manifest(
        &ctrl_dir,
        "ctrl",
        &ctrl_sha,
        ClickBenchMode::Default,
        ReuseRegime::Disabled,
        ctrl_reps,
    );

    let ref_path = dir.path().join("ref.json");
    write_reference_envelope(&ref_path, &reference_queries(), "disabled");
    let req = CompareRequest {
        candidate: cand_path.clone(),
        control: ctrl_path.clone(),
        reference: ref_path.clone(),
        stage: ComparisonStage::Stage1,
        work: None,
        allocations: None,
        hardware: None,
        confirm_candidate: None,
        candidate_manifest: None,
        control_manifest: None,
        confirm_candidate_manifest: None,
        candidate_regime: None,
        control_regime: None,
        confirm_candidate_regime: None,
        reference_regime: None,
        expected_sha256: ExpectedChecksums::default(),
    };
    let inc_err = compare_clickbench(&req).expect_err("incomplete run must fail comparison");
    assert!(
        inc_err.contains("Q05") && inc_err.contains("cold fallback rejected"),
        "{inc_err}"
    );

    // Restore complete candidate, verify bad reference best_hot_ms rejected.
    let (good_doc, good_reps) = build_official_result_via_producer(
        &uniform_matrix(0.030, 0.012, 0.012),
        100,
        16,
        32,
        ClickBenchMode::Default,
    );
    let good_sha = write_json(&cand_path, &good_doc);
    official_manifest(
        &cand_dir,
        "good",
        &good_sha,
        ClickBenchMode::Default,
        ReuseRegime::Disabled,
        good_reps,
    );
    let mut lying_ref = reference_queries();
    lying_ref[0]["best_hot_ms"] = json!(1.0);
    let lying_ref_path = dir.path().join("lying_ref.json");
    write_reference_envelope(&lying_ref_path, &lying_ref, "disabled");
    let mut lying_req = req.clone();
    lying_req.reference = lying_ref_path;
    assert!(
        compare_clickbench(&lying_req)
            .expect_err("lying best_hot_ms rejected")
            .contains("disagrees")
    );

    // Duplicate work repetition keys rejected.
    let dup_work = dir.path().join("dup_work.json");
    write_json(
        &dup_work,
        &json!({
            "run_id": "w1",
            "execution_provenance": { "workload": "clickbench", "reuse_regime": "disabled", "files": 100, "runs": 3, "tuned": false, "capture_mode": "diagnostics", "server_vcpus": 16, "server_memory_gib": 32, "execution_scope": "full" },
            "repetitions": [
                { "query_id": 0, "run_idx": 1, "trace_id": "t1", "status": "complete", "elapsed_secs": 0.01, "counts": {} },
                { "query_id": 0, "run_idx": 1, "trace_id": "t1", "status": "complete", "elapsed_secs": 0.02, "counts": {} }
            ]
        }),
    );
    assert!(
        load_work_artifact(&dup_work, None)
            .expect_err("dup rejected")
            .contains("duplicate")
    );

    // Tampered hardware payload rejected by envelope sha256.
    let bad_hw = dir.path().join("bad_hw.json");
    write_json(
        &bad_hw,
        &json!({
            "provenance": { "workload": "clickbench", "mode": "hardware", "reuse_regime": "disabled", "files": 100, "runs": 3, "server_vcpus": 16, "server_memory_gib": 32, "execution_scope": "full", "sha256": "0".repeat(64) },
            "queries": [{ "query": "Q00" }]
        }),
    );
    assert!(
        load_hardware(&bad_hw, None)
            .expect_err("bad hw payload sha rejected")
            .contains("SHA-256")
    );

    // Missing required metadata in reference envelope fails closed.
    let incomplete_ref = dir.path().join("inc_ref.json");
    write_json(
        &incomplete_ref,
        &json!({
            "provenance": { "reuse_regime": "disabled" },
            "queries": reference_queries()
        }),
    );
    // Self-confirmation (confirm run_id == candidate run_id) MUST fail.
    let mut self_conf = req.clone();
    self_conf.confirm_candidate = Some(cand_path.clone());
    let self_err = compare_clickbench(&self_conf).expect_err("self-confirmation rejected");
    assert!(self_err.contains("self-confirmation"), "{self_err}");

    let mut missing_meta_req = req;
    missing_meta_req.reference = incomplete_ref;
    let meta_err = compare_clickbench(&missing_meta_req).expect_err("missing ref provenance fails");
    assert!(
        meta_err.contains("workload mismatch") && meta_err.contains("runs mismatch"),
        "{meta_err}"
    );

    // Canonical JSON key reordering produces identical SHA-256 hash.
    let a = json!({ "b": 1, "a": { "z": true, "y": [1, 2] } });
    let b = json!({ "a": { "y": [1, 2], "z": true }, "b": 1 });
    assert_eq!(payload_sha256(&a), payload_sha256(&b));

    // Mixed run_id inside a diagnostic winner rejects with mixed-run-id.
    let mut mixed = BTreeMap::new();
    for (rid, rep, tid, secs) in [
        ("r1", 1, "t1", 0.03),
        ("r1", 2, "t2", 0.01),
        ("r2", 3, "t3", 0.02),
    ] {
        mixed.insert(
            RepetitionKey {
                run_id: rid.to_owned(),
                query_id: 0,
                repetition: rep,
                trace_id: tid.to_owned(),
            },
            PairedWorkRep {
                status: "complete".to_owned(),
                elapsed_secs: Some(secs),
                counts: WorkCounts::default(),
            },
        );
    }
    assert_eq!(
        select_diagnostic_winner(&mixed, 0, None, |w| w.elapsed_secs, "empty", "inc").err(),
        Some("mixed-run-id")
    );

    // Duplicate (query_id, repetition) slot with distinct trace_id must flag invalid.
    let expected_slots: BTreeSet<(usize, usize)> = [(0, 1), (1, 1)].into_iter().collect();
    let mut by_slot = BTreeMap::new();
    let rep_val = PairedWorkRep {
        status: "complete".to_owned(),
        elapsed_secs: Some(0.01),
        counts: WorkCounts {
            segments_scanned: Some(5),
            ..WorkCounts::default()
        },
    };
    by_slot.insert((0, 1), &rep_val);
    assert_eq!(
        format_complete_sum_by_slot(&by_slot, &expected_slots, 1, |c| c.segments_scanned),
        "invalid (1 duplicate slot(s))"
    );
    assert_eq!(
        format_complete_sum_by_slot(&by_slot, &expected_slots, 0, |c| c.segments_scanned),
        "incomplete (1/2)"
    );
}
