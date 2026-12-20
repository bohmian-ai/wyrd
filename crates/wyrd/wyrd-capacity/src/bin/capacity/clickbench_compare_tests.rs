//! Unit, negative-control, and real producer-to-reader round-trip tests for
//! native ClickBench reporting, provenance validation, independent diagnostic
//! winner pairing, complete-only aggregation, stage-specific reuse-regime
//! enforcement, per-query confirmation gating, and full Q00–Q42 rendering.

use std::fs;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::clickbench::hardware_perf::{
    DerivedHardwareMetrics, HARDWARE_COUNTERS_SCHEMA_VERSION, HARDWARE_SCOPE, HardwareCapabilities,
    HardwareCounterDelta, HardwareCountersReport, HardwareRepetitionRecord, HardwareStatus as HS,
    write_hardware_counters_json,
};
use crate::clickbench::modes::{
    ALLOCATIONS_SCHEMA_VERSION, ClickBenchAllocationsArtifact as AllocArt, ClickBenchMode as Mode,
    ClickBenchRunManifest as Manifest, RUN_MANIFEST_SCHEMA_VERSION,
    RepetitionManifestEntry as MRep, load_owning_manifest, sha256_hex, workload_slug,
    write_allocations_artifact, write_run_manifest,
};
use crate::clickbench::report::{ReportContext, build_result_json};
use crate::clickbench::work_diagnostics::{
    EvidenceStatus as ES, RepetitionWorkEvidence as RWE, WORK_DIAGNOSTICS_SCHEMA_VERSION_V2,
    WorkDiagnosticsReport, load_work_diagnostics_json, write_work_diagnostics_json,
};
use crate::clickbench::work_reports::{
    ExactRequestedAllocationsFamily as F3, FourMemoryFamiliesReport, GovernedResourcesFamily as F2,
    ProcessResidencyFamily as F1, SampledHeapFamily as F4,
};
use crate::clickbench::{ClickBenchConfig, LoadMetrics, QueryTiming};
use wyrd_capacity::profile::ProfileNote;
use wyrd_capacity::release_server::Host;

fn write_json(path: &Path, value: &serde_json::Value) -> String {
    let text = serde_json::to_string_pretty(value).expect("serialize");
    fs::write(path, &text).expect("write");
    sha256_hex(text.as_bytes())
}

fn assert_err<T: std::fmt::Debug>(res: Result<T, String>, needle: &str, ctx: &str) {
    let err = res.expect_err(ctx);
    assert!(err.contains(needle), "{ctx}: {err}");
}

fn uniform_matrix(r1: f64, r2: f64, r3: f64) -> Vec<Vec<Option<f64>>> {
    vec![vec![Some(r1), Some(r2), Some(r3)]; TOTAL_QUERIES]
}

fn mrep(q: usize, r: usize, tid: &str, secs: Option<f64>, err: &str) -> MRep {
    MRep {
        query_id: q,
        repetition: r,
        trace_id: (!tid.is_empty()).then(|| tid.to_owned()),
        elapsed_secs: secs,
        cancelled: false,
        error: (!err.is_empty()).then(|| err.to_owned()),
    }
}

fn reps3(q: usize, pfx: &str, secs: [f64; 3]) -> [MRep; 3] {
    [1, 2, 3].map(|r| {
        let tid = (!pfx.is_empty()).then(|| format!("{pfx}-{q}-{r}"));
        mrep(q, r, tid.as_deref().unwrap_or(""), Some(secs[r - 1]), "")
    })
}

fn write_run(
    root: &Path,
    id: &str,
    mode: Mode,
    base: &[Vec<Option<f64>>],
    reps: Option<Vec<MRep>>,
) -> (PathBuf, String, Manifest) {
    let dir = root.join(id);
    fs::create_dir_all(dir.join("profiles")).expect("mkdir");
    let mut mat = base.to_vec();
    for e in reps.iter().flatten() {
        if e.repetition >= 1
            && let Some(row) = mat.get_mut(e.query_id)
            && let Some(slot) = row.get_mut(e.repetition - 1)
        {
            *slot = e.elapsed_secs;
        }
    }
    let timings: Vec<_> = mat
        .iter()
        .enumerate()
        .map(|(qid, run_secs)| QueryTiming {
            query_id: qid,
            sql: format!("SELECT {qid}"),
            run_secs: run_secs.clone(),
            rows: Some(1),
            ..Default::default()
        })
        .collect();
    let def_reps = crate::clickbench::ClickBenchRunner::manifest_repetitions(&timings);
    let load = LoadMetrics {
        storage_format: "vortex".into(),
        ..Default::default()
    };
    let cfg = ClickBenchConfig {
        files: 100,
        runs: 3,
        mode,
        reuse_regime: Some(ReuseRegime::Disabled),
        ..Default::default()
    };
    let host = Host {
        cpu_model: "T".into(),
        cpus: 16,
        memory_bytes: 32_u64 << 30,
        os: "Linux",
        os_version: "6".into(),
        arch: "x86_64",
    };
    let note = ProfileNote::default();
    let doc = build_result_json(&ReportContext {
        host: &host,
        commit: "abc1234",
        dirty: false,
        config: &cfg,
        load: &load,
        timings: &timings,
        profile_note: &note,
        verified: true,
        failures: &[],
    });
    let path = dir.join("result.json");
    let sha = write_json(&path, &serde_json::to_value(&doc).expect("res"));
    let manifest: Manifest = serde_json::from_value(json!({
        "schema_version": RUN_MANIFEST_SCHEMA_VERSION, "run_id": id, "commit": "abc1234",
        "dirty": false, "workload": "hits-f100-r3-default-all", "mode": mode,
        "official_latency_eligible": mode.official_latency_eligible(), "reuse_regime": "disabled",
        "files": 100, "runs": 3, "execution_scope": "full", "tuned": false,
        "server_vcpus": 16, "server_memory_gib": 32, "result_sha256": sha,
        "repetitions": reps.unwrap_or(def_reps)
    }))
    .expect("manifest");
    write_run_manifest(&dir, &manifest).expect("manifest");
    (path, sha, manifest)
}

fn hw_rec(
    q: usize,
    idx: usize,
    tid: &str,
    ok: bool,
    st: HS,
    [ins, cyc, cm, rows]: [Option<u64>; 4],
) -> HardwareRepetitionRecord {
    let wall_ns = 11_000_000;
    let counters = HardwareCounterDelta {
        instructions: ins,
        cycles: cyc,
        cache_misses: cm,
        ..Default::default()
    };
    HardwareRepetitionRecord {
        seq: idx,
        query_id: q,
        run_idx: idx,
        repetition_id: format!("Q{q:02}-r{idx}"),
        trace_id: (!tid.is_empty()).then(|| tid.to_owned()),
        succeeded: ok,
        status: st,
        reason: (st != HS::Complete).then(|| "missing instructions:u".into()),
        wall_ns,
        matching_physical_input_rows: rows,
        derived: DerivedHardwareMetrics::compute(&counters, wall_ns, rows),
        counters,
        ..Default::default()
    }
}

fn write_hw(dir: &Path, repetitions: Vec<HardwareRepetitionRecord>) -> PathBuf {
    let rep = HardwareCountersReport {
        schema_version: HARDWARE_COUNTERS_SCHEMA_VERSION,
        scope: HARDWARE_SCOPE.into(),
        status: HS::Complete,
        capabilities: HardwareCapabilities {
            available: true,
            ..Default::default()
        },
        repetitions,
        ..Default::default()
    };
    write_hardware_counters_json(&dir.join("profiles"), &rep).expect("hw")
}

fn make_alloc(m: &Manifest, valid: bool) -> AllocArt {
    let win = serde_json::from_value(json!({
        "epoch": 1, "attribution": "process_wide", "alloc_calls": 500, "alloc_zeroed_calls": 10,
        "realloc_calls": 5, "dealloc_calls": 500, "failed_alloc_calls": 0, "failed_realloc_calls": 0,
        "requested_bytes": 1_048_576, "freed_bytes": 1_047_552, "live_added_bytes": 1_048_576,
        "live_removed_bytes": 1_047_552, "start_live_bytes": 0, "end_live_bytes": 1024,
        "peak_live_bytes": 262_144, "underflow_calls": u64::from(!valid),
        "underflow_bytes": if valid { 0 } else { 4096 }, "overflow": false,
        "live_bytes_valid": valid, "valid": valid
    }))
    .expect("win");
    let f1 = F1::from_measurements("mi", Some(200), Some(100), None, None, None);
    let f2 = F2::from_measurements("gov", Some(64), Some(0), Some(0), None);
    let f3 = F3::from_window("cnt", &win);
    AllocArt {
        schema_version: ALLOCATIONS_SCHEMA_VERSION,
        provenance: m.artifact_provenance(),
        allocation_window: Some(win),
        allocation_error: None,
        memory_families: FourMemoryFamiliesReport {
            process_residency_and_arenas: f1,
            governed_resources: f2,
            exact_requested_allocations: f3,
            sampled_heap: F4::unavailable("n/a"),
        },
        repetitions: m.repetitions.clone(),
    }
}

fn write_work_run(
    root: &Path,
    name: &str,
    mat: &[Vec<Option<f64>>],
    reps: Vec<MRep>,
    ev: Vec<RWE>,
    rid: Option<&str>,
) -> PathBuf {
    let (_, _, wm) = write_run(root, name, Mode::Diagnostics, mat, Some(reps));
    let mut rep = WorkDiagnosticsReport {
        schema_version: WORK_DIAGNOSTICS_SCHEMA_VERSION_V2,
        run_id: rid.map(str::to_owned),
        repetitions: ev,
        ..Default::default()
    };
    if rid.is_none() {
        rep.apply_manifest_identity(&wm, Some(1_000_000))
            .expect("id");
    }
    write_work_diagnostics_json(&root.join(name).join("profiles"), &rep).expect("work")
}

fn ref_queries() -> serde_json::Value {
    serde_json::Value::Array(
        (0..TOTAL_QUERIES)
            .map(|q| json!({
                "query": format!("Q{q:02}"), "times_ms": [20.0, 10.0, 11.0],
                "cold_ms": 20.0, "best_hot_ms": 10.0, "counter_repetition": 2,
                "instructions": 1_000_000_u64, "cache_misses": if q == 1 { 0_u64 } else { 500_u64 }
            }))
            .collect(),
    )
}

fn payload_sha256(val: &serde_json::Value) -> String {
    sha256_hex(&serde_json::to_vec(&canonicalize_json(val)).expect("canonical"))
}

fn write_ref(path: &Path, queries: &serde_json::Value, regime: &str) -> String {
    let sha = payload_sha256(queries);
    let doc = json!({
        "provenance": {
            "workload": "clickbench", "mode": "reference", "reuse_regime": regime,
            "files": 100, "runs": 3, "server_vcpus": 16, "server_memory_gib": 32,
            "execution_scope": "full", "sha256": sha
        },
        "queries": queries
    });
    write_json(path, &doc)
}

#[test]
fn qualified_hot_rep_and_regression_classification_rules() {
    use RegressionStatus as S;
    let tie = select_qualified_hot_rep(&[Some(0.050), Some(0.020), Some(0.020)]).expect("tie");
    assert_eq!(tie.repetition, 2);
    assert!((tie.latency_ms - 20.0).abs() < 1e-6 && tie.spread_ms.abs() < 1e-6);
    let r3 = select_qualified_hot_rep(&[Some(0.050), Some(0.025), Some(0.019)]).expect("r3");
    assert_eq!(r3.repetition, 3);
    for case in [
        &[Some(0.05), None, None][..],
        &[Some(0.05), Some(0.02), None],
        &[None, Some(0.02), Some(0.019)],
        &[Some(0.05), Some(0.02)],
        &[Some(0.05), Some(f64::NAN), Some(0.019)],
        &[Some(0.05), Some(-0.001), Some(0.019)],
    ] {
        assert!(select_qualified_hot_rep(case).is_err());
    }
    let (c1, c2) = (Some((12.0, Some(90.0), 0.5)), Some((0.5, Some(2.0), 0.5)));
    let (c3, c4) = (
        Some((13.0, Some(55.0), 14.0)),
        Some((14.0, Some(58.0), 1.5)),
    );
    for (d, pct, sp, conf, exp) in [
        (2.0, 15.0, 3.0, c1, S::FlaggedWithinSpread),
        (12.0, 50.0, 1.0, None, S::FlaggedAwaitingConfirmation),
        (12.0, 50.0, 1.0, c2, S::FlaggedAwaitingConfirmation),
        (12.0, 50.0, 1.0, c3, S::FlaggedAwaitingConfirmation),
        (12.0, 50.0, 1.0, c4, S::ConfirmedRegression),
    ] {
        let got = classify_regression(Some(d), Some(pct), Some(sp), conf);
        assert_eq!(got, exp);
    }
    assert!(latency_ms_to_ns(0, f64::MAX).is_err() && latency_ms_to_ns(0, -1.0).is_err());
    assert!(parse_query_id("QQ01", TOTAL_QUERIES).is_err());
    assert!(parse_query_id("qQ01", TOTAL_QUERIES).is_err());
}

/// Real producer-to-reader round trip using separate official (NO trace_id),
/// confirmation, work, allocation, and native hardware artifacts produced by
/// the actual typed serialization helpers under `<run>/profiles/` layouts.
#[test]
fn producer_to_reader_round_trip_pairs_independent_winners_and_confirms_per_query() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let mut cand_m = uniform_matrix(0.030, 0.012, 0.012);
    cand_m[2] = vec![Some(0.050), Some(0.027), Some(0.028)];
    cand_m[4] = vec![Some(0.050), Some(0.024), Some(0.025)];
    let ctrl_m = uniform_matrix(0.030, 0.012, 0.013);
    let mut conf_m = uniform_matrix(0.030, 0.012, 0.012);
    conf_m[2] = vec![Some(0.050), Some(0.028), Some(0.029)];

    let (cp, csha, _) = write_run(root, "cand", Mode::Default, &cand_m, None);
    let (kp, ksha, _) = write_run(root, "ctrl", Mode::Default, &ctrl_m, None);
    let (fp, fsha, _) = write_run(root, "conf", Mode::Default, &conf_m, None);
    let rp = root.join("reference.json");
    let rsha = write_ref(&rp, &ref_queries(), "disabled");

    let (mut wm_reps, mut w_ev) = (Vec::new(), Vec::new());
    for q in 0..TOTAL_QUERIES {
        for (idx, el, sc, seg, h, ds) in [
            (0, 0.030, 1, 10, 100, 2),
            (1, 0.015, if q == 0 { 99 } else { 1 }, 2, 20, 1),
            (2, if q == 0 { 0.010 } else { 0.020 }, 0, 3, 30, 2),
        ] {
            let tid = format!("wt-{q}-{idx}");
            wm_reps.push(mrep(q, idx + 1, &tid, Some(el), ""));
            let counts = WorkCounts {
                scans_built: Some(sc),
                files_opened: Some(3),
                bytes_read: Some(4096),
                segments_scanned: Some(seg),
                hashes_computed: Some(h),
                dict_slices_materialized: Some(ds),
                ..Default::default()
            };
            w_ev.push(RWE {
                query_id: q,
                run_idx: idx,
                trace_id: Some(tid),
                status: ES::Complete,
                counts,
                ..Default::default()
            });
        }
    }
    let wp = write_work_run(root, "work", &ctrl_m, wm_reps, w_ev, None);
    let (_, _, am) = write_run(root, "alloc", Mode::Allocations, &ctrl_m, None);
    let a_dir = root.join("alloc/profiles");
    let ap = write_allocations_artifact(&a_dir, &make_alloc(&am, true)).expect("alloc");

    let mut hm: Vec<_> = [
        (0, "hw", [0.030, 0.011, 0.012]),
        (3, "", [0.030, 0.011, 0.012]),
        (5, "hw", [0.030, 0.010, 0.015]),
        (6, "hw", [0.030, 0.011, 0.012]),
        (7, "hw", [0.030, 0.011, 0.012]),
    ]
    .into_iter()
    .flat_map(|(q, pfx, s)| reps3(q, pfx, s))
    .collect();
    hm.extend([
        mrep(8, 1, "hw-8-1", Some(0.030), ""),
        mrep(8, 2, "", Some(0.011), ""),
        mrep(8, 3, "hw-8-3", Some(0.012), ""),
    ]);
    let (_, _, hw_m) = write_run(root, "hw", Mode::Hardware, &ctrl_m, Some(hm));
    assert!(hw_m.repetition_from_run_idx(0, usize::MAX).is_err());
    let (ok, fail, no) = (HS::Complete, HS::Failed, None);
    let (m1, m2, m3) = (Some(1_000_000), Some(2_000_000), Some(3_000_000));
    let (m25, half) = (Some(2_500_000), Some(500_000));
    let mut hw_rows = vec![
        hw_rec(0, 0, "hw-0-1", true, ok, [m3, no, Some(500), no]),
        hw_rec(0, 1, "hw-0-2", true, ok, [m2, m1, Some(250), Some(1000)]),
        hw_rec(0, 2, "hw-0-3", true, ok, [m25, no, Some(300), no]),
        hw_rec(5, 0, "hw-5-1", true, ok, [m1, no, no, no]),
        hw_rec(5, 1, "hw-5-2", false, ok, [m1, no, no, no]),
        hw_rec(5, 2, "hw-5-3", true, ok, [m1, no, no, no]),
        hw_rec(6, 0, "hw-6-1", true, ok, [no, no, Some(1), no]),
        hw_rec(6, 1, "hw-6-2", true, ok, [no, no, Some(0), no]),
        hw_rec(6, 2, "hw-6-3", true, ok, [no, no, Some(5), no]),
        hw_rec(7, 0, "hw-7-1", true, ok, [m1, no, no, no]),
        hw_rec(7, 1, "hw-7-2", true, fail, [no, no, no, no]),
        hw_rec(7, 2, "hw-7-3", true, ok, [m1, no, no, no]),
        hw_rec(8, 0, "hw-8-1", true, ok, [m1, no, no, no]),
        hw_rec(8, 1, "", true, fail, [no, no, no, no]),
        hw_rec(8, 2, "hw-8-3", true, ok, [m1, no, no, no]),
    ];
    for idx in 0..3 {
        hw_rows.push(hw_rec(3, idx, "", true, ok, [half, no, Some(100), no]));
    }
    let hp = write_hw(&root.join("hw"), hw_rows);

    let sha = ExpectedChecksums {
        candidate: Some(csha),
        control: Some(ksha),
        confirm_candidate: Some(fsha),
        reference: Some(rsha),
        ..Default::default()
    };
    let req = CompareRequest {
        candidate: cp,
        control: kp,
        reference: rp,
        work: Some(wp),
        allocations: Some(ap),
        hardware: Some(hp),
        confirm_candidate: Some(fp),
        expected_sha256: sha,
        ..Default::default()
    };
    let md = compare_clickbench(&req).expect("round-trip");
    assert!(md.contains("| Query | Cold | Hot | Ref | Δms | Δ% | InsR | CmR | BiC | RefC | IPC | Instructions/row | Work | Allocation | Evidence |"));
    for q in 0..TOTAL_QUERIES {
        assert!(md.contains(&format!("| Q{q:02} |")), "missing Q{q:02}");
    }
    let row = |q: &str| md.lines().find(|l| l.starts_with(q)).expect(q);
    let q0 = row("| Q00 |");
    assert!(q0.contains("sc=0 f=3 b=4096") && q0.contains("work=complete/own-winner(r3)"));
    assert!(
        q0.contains("hw=own-winner(r2)")
            && q0.contains("| 2.00 | 0.50 | 250 | 500 | 2.00 | 2000.00 |")
    );
    assert!(row("| Q01 |").contains("| 0 |"));
    assert!(row("| Q03 |").contains("hw=unavailable(missing-rep-id/complete)"));
    assert!(row("| Q05 |").contains("hw=unavailable(incomplete-hw-reps)"));
    assert!(row("| Q06 |").contains("| - | 0.00 | 0 | 500 | - | - |"));
    let hw_fail = "hw=unavailable(incomplete-hw-reps/failed:missing instructions:u)";
    assert!(row("| Q07 |").contains(hw_fail) && row("| Q08 |").contains(hw_fail));
    assert!(md.contains("| Cold (rep 1) | 43/43 | 430 | 4300 | 86 |"));
    assert!(md.contains("| Warm (reps 2..N) | 86/86 | 215 | 2150 | 129 |"));
    assert!(md.contains("| Successful calls (process-wide) | 515 | complete |"));
    assert!(md.contains("| Shutdown settled bytes | 0 | verified_zero=true |"));
    assert!(md.contains("| 1 | Q02 |") && md.contains("CONFIRMED_REGRESSION"));
    assert!(md.contains("FLAGGED_UNCONFIRMED"));
}

#[test]
fn negative_controls_reject_invalid_artifacts_and_preserve_honest_degradation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let mut bad_m = uniform_matrix(0.030, 0.012, 0.012);
    bad_m[5] = vec![Some(0.030), None, None];
    let good_m = uniform_matrix(0.030, 0.012, 0.013);
    let (cp, _, _) = write_run(root, "cand", Mode::Default, &bad_m, None);
    let (kp, _, _) = write_run(root, "ctrl", Mode::Default, &good_m, None);
    let rp = root.join("ref.json");
    write_ref(&rp, &ref_queries(), "disabled");
    let req0 = CompareRequest {
        candidate: cp.clone(),
        control: kp,
        reference: rp,
        ..Default::default()
    };
    let inc = compare_clickbench(&req0).expect_err("incomplete");
    assert!(inc.contains("Q05") && inc.contains("cold fallback rejected"));

    let (_, _, cand_m) = write_run(root, "cand", Mode::Default, &good_m, None);
    let set_q = |m: &mut Manifest, qs: Vec<usize>| {
        m.workload = workload_slug(100, 3, false, Some(&qs));
        m.queries = Some(qs);
    };
    let bad_man = |needle: &str, f: &dyn Fn(&mut Manifest)| {
        let mut man = cand_m.clone();
        f(&mut man);
        write_run_manifest(&root.join("cand"), &man).expect("m");
        assert_err(compare_clickbench(&req0), needle, needle);
    };
    let fail_slot = |err: Option<&str>, can: bool| {
        bad_man("failed/cancelled/untimed", &|m| {
            let s = &mut m.repetitions[1];
            (s.elapsed_secs, s.error, s.cancelled) = (None, err.map(str::to_owned), can);
        });
    };
    bad_man("schema_version", &|m| m.schema_version = 99);
    bad_man("wyrd metadata disagrees", &|m| m.commit = "other".into());
    bad_man("wyrd metadata disagrees", &|m| m.dirty = true);
    bad_man("duplicate query subset", &|m| set_q(m, vec![0, 0]));
    bad_man("outside query subset", &|m| set_q(m, vec![0]));
    fail_slot(Some("e"), false);
    fail_slot(None, true);
    fail_slot(None, false);
    bad_man("timing mismatch", &|m| {
        m.repetitions[1].elapsed_secs = Some(0.999);
    });
    write_run_manifest(&root.join("cand"), &cand_m).expect("restore");

    let bare = root.join("bare.json");
    write_json(&bare, &ref_queries());
    let bare_res = load_reference(&bare, Some(ReuseRegime::Disabled), None);
    assert_err(bare_res, "provenance-wrapped object", "bare");
    let sib = load_owning_manifest(&root.join("cand/other.json"), None, None, "other");
    assert!(sib.expect("ok").is_none());

    let (en, ly, inc_r) = (
        root.join("en.json"),
        root.join("ly.json"),
        root.join("inc.json"),
    );
    write_ref(&en, &ref_queries(), "enabled");
    let mut lying_q = ref_queries();
    lying_q[0]["best_hot_ms"] = json!(1.0);
    write_ref(&ly, &lying_q, "disabled");
    let inc_doc = json!({ "provenance": { "reuse_regime": "disabled" }, "queries": ref_queries() });
    write_json(&inc_r, &inc_doc);
    let self_ref = req0.reference.clone();
    for (name, ref_p, conf, needle) in [
        ("stage1-enabled", en, None, "incompatible with stage-1"),
        ("lying-best-hot", ly, None, "disagrees"),
        ("missing-meta", inc_r, None, "workload mismatch"),
        ("self-confirm", self_ref, Some(cp), "self-confirmation"),
    ] {
        let req = CompareRequest {
            reference: ref_p,
            confirm_candidate: conf,
            ..req0.clone()
        };
        assert_err(compare_clickbench(&req), needle, name);
    }

    let mk_work = |name: &str, reps, rid: &str, tid: &str| {
        let ev = RWE {
            trace_id: (!tid.is_empty()).then(|| tid.to_owned()),
            status: ES::Complete,
            run_id: Some(rid.to_owned()),
            repetition: Some(1),
            elapsed_secs: Some(0.01),
            ..Default::default()
        };
        write_work_run(root, name, &good_m, reps, vec![ev], Some(rid))
    };
    let chk_w = |p: PathBuf, needle: &str, tag: &str| {
        assert_err(load_work_artifact(&p, None), needle, tag);
    };
    let comb = root.join("work_and_memory_report.json");
    let cdoc = json!({ "schema_version": 1, "provenance": {}, "completeness": {}, "cold": {}, "warm": {}, "memory_families": {} });
    write_json(&comb, &cdoc);
    let t_ok = vec![mrep(0, 1, "t1", Some(0.01), "")];
    let t_dup = vec![
        mrep(0, 1, "t1", Some(0.01), ""),
        mrep(0, 1, "t2", Some(0.02), ""),
    ];
    let t_fail = vec![mrep(0, 1, "t1", None, "boom")];
    chk_w(comb, "work_diagnostics.json", "combined");
    for (n, reps, rid, tid, need) in [
        ("wfor", t_ok.clone(), "foreign", "t1", "run_id"),
        ("wdup", t_dup, "wdup", "t1", "duplicate slot"),
        ("wnot", t_ok.clone(), "wnot", "", "trace_id"),
        ("wft", t_fail, "wft", "t1", "failed/cancelled/untimed"),
    ] {
        chk_w(mk_work(n, reps, rid, tid), need, n);
    }
    let tamp = mk_work("wtamp", t_ok.clone(), "wtamp", "t1");
    fs::write(root.join("wtamp/result.json"), b"{\"tampered\":true}").expect("tamper");
    chk_w(tamp, "SHA-256", "tampered");
    let shad = mk_work("wshad", t_ok.clone(), "wshad", "t1");
    let sd = root.join("wshad");
    fs::copy(
        sd.join("run_manifest.json"),
        sd.join("profiles/run_manifest.json"),
    )
    .expect("shadow");
    chk_w(shad, "shadow", "shadow-manifest");
    let ev1 = vec![RWE {
        trace_id: Some("t1".into()),
        status: ES::Complete,
        ..Default::default()
    }];
    let ep_p = write_work_run(root, "wbadep", &good_m, t_ok, ev1, None);
    let base_doc = load_work_diagnostics_json(&ep_p).expect("l");
    for (commit, dirty, tag) in [(Some("other"), None, "commit"), (None, Some(true), "dirty")] {
        let mut doc = base_doc.clone();
        let ep = doc.execution_provenance.as_mut().expect("ep");
        if let Some(v) = commit {
            ep.commit = Some(v.into());
        }
        if let Some(v) = dirty {
            ep.dirty = Some(v);
        }
        let p = write_work_diagnostics_json(&root.join("wbadep/profiles"), &doc).expect("w");
        chk_w(p, "disagrees", tag);
    }

    let h1 = vec![mrep(0, 1, "h1", Some(0.01), "")];
    write_run(root, "hwdup", Mode::Hardware, &good_m, Some(h1));
    let dup_rows = vec![
        hw_rec(0, 0, "h1", true, HS::Complete, [Some(10), None, None, None]),
        hw_rec(0, 0, "", true, HS::Complete, [Some(10), None, None, None]),
    ];
    let hw_dup = write_hw(&root.join("hwdup"), dup_rows);
    assert_err(load_hardware(&hw_dup, None), "duplicate slot", "dup");

    let (_, _, bam) = write_run(root, "badalloc", Mode::Allocations, &good_m, None);
    let bdir = root.join("badalloc/profiles");
    let eff = |art: &AllocArt| {
        art.memory_families
            .exact_requested_allocations
            .effective_status(art.allocation_window.as_ref())
    };
    let valid_alloc = make_alloc(&bam, true);
    assert_eq!(eff(&valid_alloc), ES::Complete);
    for idx in 0..12 {
        let mut art = valid_alloc.clone();
        let fam = &mut art.memory_families.exact_requested_allocations;
        match idx {
            0 => art.allocation_window = None,
            1 => art.allocation_window.as_mut().expect("w").valid = false,
            2 => art.allocation_window.as_mut().expect("w").live_bytes_valid = false,
            3 => art.allocation_window.as_mut().expect("w").overflow = true,
            4 => art.allocation_window.as_mut().expect("w").underflow_calls = 1,
            5 => art.allocation_window.as_mut().expect("w").underflow_bytes = 1,
            6 => fam.valid = None,
            7 => fam.overflow = None,
            8 => fam.successful_calls = None,
            9 => fam.requested_bytes = None,
            10 => fam.live_balance_bytes = None,
            _ => fam.peak_live_bytes = None,
        }
        assert_ne!(eff(&art), ES::Complete, "alloc mut {idx}");
    }
    let bad_al = |needle: &str, f: fn(&mut AllocArt)| {
        let mut art = valid_alloc.clone();
        f(&mut art);
        let p = write_allocations_artifact(&bdir, &art).expect("w");
        assert_err(load_allocations_artifact(&p, None), needle, needle);
    };
    bad_al("run_id", |a| a.provenance.run_id = None);
    bad_al("disagrees", |a| a.provenance.commit = Some("other".into()));
    bad_al("schema_version", |a| a.schema_version = 99);
    bad_al("repetitions", |a| {
        a.repetitions.pop();
    });
    let bad_alloc = make_alloc(&bam, false);
    let bap = write_allocations_artifact(&bdir, &bad_alloc).expect("bad");

    let wf_reps = vec![
        mrep(0, 1, "f1", Some(0.03), ""),
        mrep(0, 2, "f2", None, "e"),
        mrep(0, 3, "f3", Some(0.02), ""),
    ];
    let counts = WorkCounts {
        segments_scanned: Some(7),
        ..Default::default()
    };
    let wf_ev = [(0, "f1"), (1, "f2"), (2, "f3")]
        .map(|(run_idx, tid)| RWE {
            run_idx,
            trace_id: Some(tid.into()),
            status: ES::Complete,
            counts: counts.clone(),
            ..Default::default()
        })
        .into();
    let wfp = write_work_run(root, "wfail", &good_m, wf_reps, wf_ev, None);
    let mut unm_q = ref_queries();
    unm_q[0]
        .as_object_mut()
        .expect("obj")
        .remove("counter_repetition");
    unm_q[1]["counter_repetition"] = json!(3);
    let unm_ref = root.join("unm.json");
    write_ref(&unm_ref, &unm_q, "disabled");
    let hm: Vec<_> = (0..2)
        .flat_map(|q| reps3(q, "hu", [0.03, 0.01, 0.02]))
        .collect();
    write_run(root, "hwu", Mode::Hardware, &good_m, Some(hm));
    let hu_c = [Some(2_000_000), None, Some(250), None];
    let hu_rows: Vec<_> = (0..2)
        .flat_map(|q| {
            (0..3)
                .map(move |i| hw_rec(q, i, &format!("hu-{q}-{}", i + 1), true, HS::Complete, hu_c))
        })
        .collect();
    let hwp = write_hw(&root.join("hwu"), hu_rows);

    let part_req = CompareRequest {
        reference: unm_ref,
        work: Some(wfp),
        allocations: Some(bap),
        hardware: Some(hwp),
        ..req0
    };
    let md = compare_clickbench(&part_req).expect("partial");
    let q00 = md.lines().find(|l| l.starts_with("| Q00 |")).expect("Q00");
    let q01 = md.lines().find(|l| l.starts_with("| Q01 |")).expect("Q01");
    assert!(q00.contains("work=unavailable(incomplete-work-reps)"));
    assert!(q00.contains("| partial/invalid |") && q00.contains("| - | - | 250 | 500 |"));
    assert!(q00.contains("ref-hw=unmatched-rep") && q01.contains("ref-hw=unmatched-rep"));
    assert!(q01.contains("| - | - | 250 | 0 |"));
    assert!(md.contains("| Valid / Overflow | false / false | partial |"));
    assert!(md.contains("| Warm (reps 2..N) | 2/86 | incomplete (1/86) |"));

    let lhs = json!({ "b": 1, "a": { "z": true, "y": [1, 2] } });
    let rhs = json!({ "a": { "y": [1, 2], "z": true }, "b": 1 });
    assert_eq!(payload_sha256(&lhs), payload_sha256(&rhs));
    let pwork = |secs, seg| PairedWorkRep {
        status: ES::Complete,
        request_succeeded: true,
        elapsed_secs: Some(secs),
        counts: WorkCounts {
            segments_scanned: seg,
            ..Default::default()
        },
    };
    let rk = |r: &str, rep, t: &str| RepetitionKey {
        run_id: r.into(),
        query_id: 0,
        repetition: rep,
        trace_id: t.into(),
    };
    let mixed = BTreeMap::from([
        (rk("r1", 1, "t1"), pwork(0.03, None)),
        (rk("r1", 2, "t2"), pwork(0.01, None)),
        (rk("r2", 3, "t3"), pwork(0.02, None)),
    ]);
    let mix_err = select_diagnostic_winner(&mixed, 0, None, |w| w.elapsed_secs, "e", "i").err();
    assert_eq!(mix_err, Some("mixed-run-id"));
    let slots: BTreeSet<(usize, usize)> = [(0, 1), (1, 1)].into_iter().collect();
    let rv = pwork(0.01, Some(5));
    let by_slot = BTreeMap::from([((0, 1), &rv)]);
    let dup_s = format_complete_sum_by_slot(&by_slot, &slots, 1, |c| c.segments_scanned);
    let inc_s = format_complete_sum_by_slot(&by_slot, &slots, 0, |c| c.segments_scanned);
    assert_eq!(dup_s, "invalid (1 duplicate slot(s))");
    assert_eq!(inc_s, "incomplete (1/2)");
}
