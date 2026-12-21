//! Unit and live supported-host coverage tests for [`super`].

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::*;

fn busy_spin_for(duration: Duration) {
    let deadline = Instant::now() + duration;
    let mut acc = 0_u64;
    while Instant::now() < deadline {
        for i in 0_u64..10_000 {
            acc = acc.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(i);
        }
        std::hint::black_box(acc);
    }
}

/// Ignored helper entry point spawned as a separate OS child process by
/// [`live_perf_covers_existing_new_migrated_and_background_workers`].
#[test]
#[ignore = "child process fixture driven over stdin/stdout"]
fn child_worker_target() {
    let (existing_tx, existing_rx) = std::sync::mpsc::channel::<u64>();
    let (existing_done_tx, existing_done_rx) = std::sync::mpsc::channel::<()>();
    let existing_thread = std::thread::spawn(move || {
        while let Ok(ms) = existing_rx.recv() {
            busy_spin_for(Duration::from_millis(ms));
            let _ = existing_done_tx.send(());
        }
    });

    // Two-stage worker handoff pair: worker A executes the first half of a
    // work unit and migrates the continuation over a channel to distinct OS
    // thread worker B to finish the remaining half.
    let (handoff_tx, handoff_rx) = std::sync::mpsc::channel::<(u64, u64)>();
    let (migrated_done_tx, migrated_done_rx) = std::sync::mpsc::channel::<u64>();
    let migrated_b = std::thread::spawn(move || {
        while let Ok((seed, rem_ms)) = handoff_rx.recv() {
            busy_spin_for(Duration::from_millis(rem_ms));
            let _ = migrated_done_tx.send(seed.wrapping_add(rem_ms));
        }
    });
    let (migrated_tx, migrated_rx) = std::sync::mpsc::channel::<u64>();
    let migrated_a = std::thread::spawn(move || {
        while let Ok(ms) = migrated_rx.recv() {
            let half = (ms / 2).max(1);
            let rem = ms.saturating_sub(half).max(1);
            busy_spin_for(Duration::from_millis(half));
            let _ = handoff_tx.send((half, rem));
        }
    });

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "ready");
    let _ = stdout.flush();

    for line in BufReader::new(stdin.lock()).lines() {
        let Ok(cmd) = line else {
            break;
        };
        let mut parts = cmd.split_whitespace();
        match parts.next() {
            Some("idle") => {
                let ms: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(30);
                std::thread::sleep(Duration::from_millis(ms));
            }
            Some("existing") => {
                let ms: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(60);
                let _ = existing_tx.send(ms);
                let _ = existing_done_rx.recv();
            }
            Some("new") => {
                let ms: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(60);
                let handle = std::thread::spawn(move || busy_spin_for(Duration::from_millis(ms)));
                let _ = handle.join();
            }
            Some("migrated") => {
                let ms: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(60);
                let _ = migrated_tx.send(ms);
                let _ = migrated_done_rx.recv();
            }
            Some("background") => {
                let ms: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(60);
                let stop = Arc::new(AtomicBool::new(false));
                let stop_worker = Arc::clone(&stop);
                let spinner = std::thread::spawn(move || {
                    while !stop_worker.load(Ordering::Relaxed) {
                        busy_spin_for(Duration::from_millis(5));
                    }
                });
                std::thread::sleep(Duration::from_millis(ms));
                stop.store(true, Ordering::Relaxed);
                let _ = spinner.join();
            }
            Some("quit") => {
                let _ = writeln!(stdout, "bye");
                let _ = stdout.flush();
                break;
            }
            _ => {}
        }
        let _ = writeln!(stdout, "done");
        let _ = stdout.flush();
    }

    drop(existing_tx);
    drop(migrated_tx);
    let _ = existing_thread.join();
    let _ = migrated_a.join();
    let _ = migrated_b.join();
}

#[test]
fn ack_decoder_handles_partial_reads_multiple_frames_and_trailing_nuls() {
    let mut dec = AckDecoder::default();
    assert_eq!(dec.push(b"a").expect("partial a"), 0);
    assert!(dec.has_pending());
    assert_eq!(dec.push(b"ck").expect("partial ck"), 0);
    assert_eq!(dec.push(b"\n").expect("newline completes"), 1);
    assert!(!dec.has_pending());
    assert_eq!(dec.push(b"\0\0").expect("trailing nuls ignored"), 0);
    assert_eq!(
        dec.push(b"\0ack\n\0ack\r\n\0\0ack\n")
            .expect("multi frame decodes"),
        3
    );
    assert_eq!(dec.push(b"\0").expect("final nul ignored"), 0);
    assert!(dec.push(b"nak\n").is_err(), "non-ack frame must fail");
    assert!(
        dec.push(b"xyz").is_err(),
        "non-prefix garbage must fail eagerly"
    );
}

#[test]
fn validate_probe_output_rejects_not_supported_even_with_zero_exit() {
    let fake_not_supported = BoundedOutput {
        success: true,
        exit_code: Some(0),
        stdout: String::new(),
        stderr: r#"{"counter-value":"<not supported>","unit":"","event":"LLC-loads:u","event-runtime":0,"pcnt-running":0.00}"#.to_owned(),
    };
    assert!(
        validate_probe_output(&fake_not_supported, &[CounterEvent::LlcLoads])
            .expect_err("exit 0 with <not supported> must fail")
            .contains("<not supported>")
    );

    let missing_event = BoundedOutput {
        success: true,
        exit_code: Some(0),
        stdout: String::new(),
        stderr: String::new(),
    };
    assert!(
        validate_probe_output(&missing_event, &[CounterEvent::Cycles])
            .expect_err("missing event line must fail")
            .contains("missing")
    );

    let valid = BoundedOutput {
        success: true,
        exit_code: Some(0),
        stdout: String::new(),
        stderr: r#"{"counter-value":"100","unit":"","event":"cycles:u","event-runtime":100,"pcnt-running":100.00}"#.to_owned(),
    };
    assert!(validate_probe_output(&valid, &[CounterEvent::Cycles]).is_ok());
}

#[test]
fn window_accumulator_fails_closed_on_uncounted_duplicate_incomplete_and_regressing_rows() {
    // 1. All <not counted> must NEVER coerce into Some(0) for a request window.
    let mut uncounted = WindowAccumulator::new(vec![CounterEvent::Cycles]);
    assert!(!uncounted.ingest_line("Events enabled").expect("en"));
    assert!(!uncounted.ingest_line("Events disabled").expect("dis"));
    assert!(
        uncounted
            .ingest_line(r#"{"interval":0.01,"counter-value":"<not counted>","unit":"","event":"cycles:u","event-runtime":0,"pcnt-running":100.0}"#)
            .expect("nc")
    );
    assert!(
        uncounted
            .clone()
            .finalize()
            .expect_err("uncounted required event must fail")
            .contains("not counted")
    );
    // Calibration keeps uncounted idle events as None instead of Some(0).
    let cal_delta = uncounted
        .finalize_empty_calibration()
        .expect("calibration envelope valid");
    assert_eq!(cal_delta.cycles, None);

    // 2. Repeated 'Events enabled' marker fails.
    let mut dup_en = WindowAccumulator::new(vec![CounterEvent::Cycles]);
    assert!(!dup_en.ingest_line("Events enabled").expect("en1"));
    assert!(dup_en.ingest_line("Events enabled").is_err());

    // 3. Duplicate event row within same interval fails.
    let mut dup_ev = WindowAccumulator::new(vec![CounterEvent::Cycles]);
    assert!(!dup_ev.ingest_line("Events enabled").expect("en"));
    assert!(
        !dup_ev
            .ingest_line(r#"{"interval":0.02,"counter-value":"10","unit":"","event":"cycles:u","event-runtime":10,"pcnt-running":100.0}"#)
            .expect("c1")
    );
    assert!(
        dup_ev
            .ingest_line(r#"{"interval":0.02,"counter-value":"20","unit":"","event":"cycles:u","event-runtime":10,"pcnt-running":100.0}"#)
            .is_err()
    );

    // 4. Regressing interval timestamp fails.
    let mut regress = WindowAccumulator::new(vec![CounterEvent::Cycles]);
    assert!(!regress.ingest_line("Events enabled").expect("en"));
    assert!(
        !regress
            .ingest_line(r#"{"interval":0.05,"counter-value":"10","unit":"","event":"cycles:u","event-runtime":10,"pcnt-running":100.0}"#)
            .expect("c1")
    );
    assert!(
        regress
            .ingest_line(r#"{"interval":0.04,"counter-value":"<not counted>","unit":"","event":"cycles:u","event-runtime":0,"pcnt-running":100.0}"#)
            .is_err()
    );

    // 5. Incomplete active tick (0.02) followed by a complete active tick (0.03)
    //    before disable still consumes the disabled boundary (0.04), then fails
    //    closed at finalization without coercing the missing counter to Some(0).
    let mut incomplete =
        WindowAccumulator::new(vec![CounterEvent::Cycles, CounterEvent::Instructions]);
    let feed = |acc: &mut WindowAccumulator, ts: &str, ev: &str, v: &str, rt: u64| {
        let l = format!(
            r#"{{"interval":{ts},"counter-value":"{v}","unit":"","event":"{ev}","event-runtime":{rt},"pcnt-running":100.0}}"#
        );
        acc.ingest_line(&l).expect("row")
    };
    assert!(!incomplete.ingest_line("Events enabled").expect("en"));
    for (ts, ev, v, rt) in [
        ("0.02", "cycles:u", "10", 10),
        ("0.03", "cycles:u", "20", 10),
        ("0.03", "instructions:u", "30", 10),
    ] {
        assert!(!feed(&mut incomplete, ts, ev, v, rt));
    }
    assert!(!incomplete.ingest_line("Events disabled").expect("dis"));
    assert!(!feed(
        &mut incomplete,
        "0.04",
        "cycles:u",
        "<not counted>",
        0
    ));
    assert!(feed(
        &mut incomplete,
        "0.04",
        "instructions:u",
        "<not counted>",
        0
    ));
    let (fin, cal) = (
        incomplete.clone().finalize(),
        incomplete.finalize_empty_calibration(),
    );
    assert!(fin.expect_err("fin").contains("instructions:u"));
    assert!(cal.expect_err("cal").contains("instructions:u"));

    // 6. Measured zero ("0.000000") IS preserved as Some(0).
    let mut measured_zero = WindowAccumulator::new(vec![CounterEvent::Cycles]);
    assert!(!measured_zero.ingest_line("Events enabled").expect("en"));
    assert!(
        !measured_zero
            .ingest_line(r#"{"interval":0.02,"counter-value":"0.000000","unit":"","event":"cycles:u","event-runtime":10,"pcnt-running":100.0}"#)
            .expect("zero")
    );
    assert!(!measured_zero.ingest_line("Events disabled").expect("dis"));
    assert!(
        measured_zero
            .ingest_line(r#"{"interval":0.03,"counter-value":"<not counted>","unit":"","event":"cycles:u","event-runtime":0,"pcnt-running":100.0}"#)
            .expect("nc")
    );
    let (zero_delta, _) = measured_zero.finalize().expect("measured zero is valid");
    assert_eq!(zero_delta.cycles, Some(0));
}

#[test]
fn derived_metrics_and_calibration_handle_missing_inputs_and_zero_denominators() {
    let delta = HardwareCounterDelta {
        cycles: Some(200),
        instructions: Some(500),
        branches: Some(100),
        branch_misses: Some(5),
        cache_references: Some(400),
        cache_misses: Some(20),
        task_clock_ns: Some(2_000_000),
        llc_loads: None,
        llc_load_misses: None,
    };
    let derived = DerivedHardwareMetrics::compute(&delta, 1_000_000, Some(100));
    assert!((derived.ipc.expect("ipc") - 2.5).abs() < 1e-12);
    assert!((derived.instructions_per_row.expect("ipr") - 5.0).abs() < 1e-12);
    assert!((derived.effective_cores.expect("cores") - 2.0).abs() < 1e-12);
    assert!((derived.branch_miss_rate.expect("bmr") - 0.05).abs() < 1e-12);
    assert!((derived.cache_miss_rate.expect("cmr") - 0.05).abs() < 1e-12);

    let zero_derived = DerivedHardwareMetrics::compute(&delta, 0, Some(0));
    assert_eq!(zero_derived.effective_cores, None);
    assert_eq!(zero_derived.instructions_per_row, None);
    let empty_derived =
        DerivedHardwareMetrics::compute(&HardwareCounterDelta::default(), 1_000, None);
    assert_eq!(empty_derived.ipc, None);
    assert_eq!(empty_derived.branch_miss_rate, None);
    assert_eq!(empty_derived.cache_miss_rate, None);

    let reference = HardwareCounterDelta {
        instructions: Some(250),
        cache_misses: Some(10),
        task_clock_ns: Some(1_000_000),
        ..HardwareCounterDelta::default()
    };
    let cmp = HardwareComparisonRatios::compute(&delta, 1_000_000, &reference, 1_000_000);
    assert!((cmp.ins_ratio.expect("ins_ratio") - 2.0).abs() < 1e-12);
    assert!((cmp.cm_ratio.expect("cm_ratio") - 2.0).abs() < 1e-12);
    assert!((cmp.candidate_effective_cores.expect("cand cores") - 2.0).abs() < 1e-12);
    assert!((cmp.ref_effective_cores.expect("ref cores") - 1.0).abs() < 1e-12);

    let cal = EmptyWindowCalibration {
        samples: 5,
        boundary_overhead_max_ns: Some(100_000),
        boundary_overhead_median_ns: Some(50_000),
        ..EmptyWindowCalibration::default()
    };
    let (short_pct, short_flag) = cal.assess_window(1_000_000);
    assert!(short_flag, "10% uncertainty must flag short request");
    assert!((short_pct.expect("pct") - 10.0).abs() < 1e-9);
    let (long_pct, long_flag) = cal.assess_window(10_000_000);
    assert!(!long_flag, "1% uncertainty must not flag");
    assert!((long_pct.expect("pct") - 1.0).abs() < 1e-9);
}

#[test]
fn surplus_ack_desync_and_lost_enable_ack_abort_session_immediately() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Fake collector that responds with TWO acks on the first `ping`.
    let surplus_script = dir.path().join("surplus_ack.sh");
    fs::write(
        &surplus_script,
        "#!/bin/sh\nread cmd\nprintf 'ack\\n\\0ack\\n\\0'\nsleep 1\n",
    )
    .expect("write surplus script");
    make_executable(&surplus_script);
    let surplus_cfg = CollectorConfig {
        perf_override: Some(surplus_script),
        startup_timeout: Duration::from_millis(500),
        shutdown_timeout: Duration::from_millis(200),
        ..CollectorConfig::default()
    };
    let surplus = HardwarePerfCollector::start_with_config(Some(std::process::id()), surplus_cfg);
    assert_eq!(surplus.status(), HardwareStatus::Failed);
    assert!(!surplus.has_active_session());
    let rep = surplus.finalize();
    assert!(
        rep.reason.as_deref().is_some_and(|r| r.contains("desync")),
        "expected desync failure, got {:?}",
        rep.reason
    );

    // Lost enable/disable ACK, missing disabled boundary, and malformed
    // protocol all permanently abort and never reuse the broken session.
    let no_cancel = || Arc::new(AtomicBool::new(false));
    for mode in [
        "lost_enable",
        "lost_disable",
        "missing_disabled",
        "malformed",
    ] {
        let log = dir.path().join(format!("{mode}.log"));
        let mut c = start_fake(dir.path(), mode, Some(&log), no_cancel());
        assert_eq!(c.status(), HardwareStatus::Complete, "{mode}");
        c.begin_window(0, 0, None).finish(true, None);
        assert!(!c.has_active_session(), "{mode} must abort");
        assert_eq!(c.status(), HardwareStatus::Failed, "{mode}");
        let before = count_cmd(&log, "enable");
        c.begin_window(1, 0, None).finish(true, None);
        assert_eq!(count_cmd(&log, "enable"), before, "{mode} reused session");
        let rep = c.finalize();
        assert_eq!(rep.status, HardwareStatus::Failed, "{mode}");
        assert_eq!(rep.repetitions.len(), 2);
        assert!(
            rep.repetitions
                .iter()
                .all(|r| r.status == HardwareStatus::Failed)
        );
    }

    // 129 attempts through one session: valid (111) -> missing instructions:u
    // -> 127 valid (777) preserves session, calibration, and unique identities.
    let mut rec = start_fake(dir.path(), "recover", None, no_cancel());
    for i in 0..129 {
        rec.begin_window(i / 3, i % 3, None).finish(true, None);
        if i == 1 {
            assert!(rec.has_active_session());
        }
    }
    let rep = rec.finalize();
    let r = &rep.repetitions;
    let ids: BTreeSet<&str> = r.iter().map(|x| x.repetition_id.as_str()).collect();
    assert_eq!(rep.status, HardwareStatus::Failed);
    assert!(reason_has(rep.reason.as_deref(), "instructions:u") && rep.calibration.is_some());
    let ok_count = r
        .iter()
        .filter(|x| x.status == HardwareStatus::Complete)
        .count();
    assert_eq!((r.len(), ids.len(), ok_count), (129, 129, 128));
    assert!(r.iter().all(|x| x.succeeded));
    assert_eq!(
        (r[0].counters.cycles, r[0].counters.instructions),
        (Some(111), Some(111))
    );
    assert_eq!(
        (r[1].status, &r[1].counters),
        (HardwareStatus::Failed, &HardwareCounterDelta::default())
    );
    assert!(reason_has(r[1].reason.as_deref(), "instructions:u"));
    assert_eq!(r[2].counters.cycles, Some(777));
    assert_eq!(r[128].counters.instructions, Some(777));
}

/// Verifies bounded shutdown with grandchild pipes, real repetition trace and
/// row-count/error publication, and permanent abort on active-window cancel.
#[tokio::test]
async fn active_window_cancellation_still_sends_disable_and_bounded_shutdown_ignores_grandchild_pipe()
 {
    use super::super::{ClickBenchRunner as Runner, QueryTiming};
    use arrow::{array::Int64Array, datatypes::*, record_batch::RecordBatch};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
    use wyrd_client::{WyrdClient, config::ClientConfig};
    use wyrd_spec::trace::TraceContext;
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Verify grandchild holding stdout/stderr pipes open cannot hang shutdown.
    let grandchild_script = dir.path().join("grandchild_pipe.sh");
    fs::write(&grandchild_script, "#!/bin/sh\nsleep 10 &\nsleep 10\n").expect("write script");
    make_executable(&grandchild_script);
    let gc_cfg = CollectorConfig {
        perf_override: Some(grandchild_script),
        startup_timeout: Duration::from_millis(150),
        shutdown_timeout: Duration::from_millis(150),
        ..CollectorConfig::default()
    };
    let started = Instant::now();
    let gc_collector = HardwarePerfCollector::start_with_config(Some(std::process::id()), gc_cfg);
    assert_eq!(gc_collector.status(), HardwareStatus::Failed);
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = gc_collector.finalize();

    // 2. Real repetition helper: default mode emits no trace, hardware-only
    //    emits matching outbound/manifest/hardware traces, row-count mismatch
    //    and request errors record succeeded=false, and cancel sends disable & aborts.
    let log = dir.path().join("cmds.log");
    let cancel = Arc::new(AtomicBool::new(false));
    let tok = tokio_util::sync::CancellationToken::new();
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let batch = |n| {
        let a = Arc::new(Int64Array::from(vec![1_i64; n]));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![a]).expect("b");
        (Arc::clone(&schema), vec![rb])
    };
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let mut cfg = ClientConfig::default();
    cfg.http.base_url = server.uri();
    cfg.credential = Some("t".into());
    let tp = WyrdClient::with_config(cfg).expect("client");

    let (mut def_t, mut timing, mut no_hw) = (QueryTiming::default(), QueryTiming::default(), None);
    let mut hw = Some(start_fake(
        dir.path(),
        "ok",
        Some(&log),
        Arc::clone(&cancel),
    ));
    for (t, slot, cases) in [
        (&mut def_t, &mut no_hw, &[Some(2_usize)][..]),
        (&mut timing, &mut hw, &[Some(2), Some(1), None, Some(2)][..]),
    ] {
        for (run_idx, &rows) in cases.iter().enumerate() {
            let out = rows.map(batch);
            Runner::run_repetition(
                (run_idx, false),
                (&tok, &cancel),
                t,
                (&mut None, slot),
                || async {
                    tp.request_raw(reqwest::Method::GET, "/q").await.expect("q");
                    out.ok_or("query boom")
                },
            )
            .await
            .expect("rep");
        }
    }
    let reqs = server.received_requests().await.expect("reqs");
    assert!(reqs[0].headers.get("traceparent").is_none());
    assert_eq!(Runner::manifest_repetitions(&[def_t])[0].trace_id, None);
    let manifest = Runner::manifest_repetitions(&[timing]);
    let mut collector = hw.take().expect("collector");
    collector.begin_window(1, 0, None).mark_request_start();
    let mut w_cancel = collector.begin_window(2, 0, None);
    w_cancel.mark_request_start();
    cancel.store(true, Ordering::Relaxed);
    w_cancel.finish(true, None);
    assert!(!collector.has_active_session());
    let enables_after_cancel = count_cmd(&log, "enable");
    collector.begin_window(3, 0, None).finish(true, None);
    assert_eq!(count_cmd(&log, "enable"), enables_after_cancel);

    let report = collector.finalize();
    let r = &report.repetitions;
    assert_eq!((report.status, r.len()), (HardwareStatus::Failed, 7));
    for ((rep, m), req) in r.iter().take(4).zip(&manifest).zip(&reqs[1..5]) {
        let mt = m.trace_id.as_deref().expect("manifest trace");
        let hdr = req.headers["traceparent"].to_str().expect("utf8");
        let parsed = TraceContext::parse_traceparent(hdr, String::new()).expect("tp");
        assert!(!mt.is_empty() && rep.trace_id.as_deref() == Some(mt) && parsed.trace_id == mt);
        assert_eq!(rep.status, HardwareStatus::Complete);
        assert!(rep.counters.cycles == Some(100) && rep.counters.instructions == Some(100));
    }
    assert!(r[0].succeeded && manifest[0].elapsed_secs.is_some());
    assert!(r[3].succeeded && manifest[3].elapsed_secs.is_some());
    for (i, err) in [(1, "row count changed"), (2, "query boom")] {
        assert!(!r[i].succeeded && manifest[i].elapsed_secs.is_none());
        assert!(reason_has(manifest[i].error.as_deref(), err));
    }
    assert!(r[4..7].iter().all(|x| x.status == HardwareStatus::Failed));
    assert!(reason_has(r[4].reason.as_deref(), "dropped"));
    assert!(reason_has(r[5].reason.as_deref(), "cancelled"));
    assert_eq!(r[0].repetition_id, "Q00-r0-s0");
    assert_eq!(r[4].repetition_id, "Q01-r0-s4");
    assert_eq!(r[5].repetition_id, "Q02-r0-s5");
    assert_eq!(count_cmd(&log, "enable"), count_cmd(&log, "disable"));
}

#[test]
fn missing_perf_and_missing_pid_degrade_cleanly_to_unavailable() {
    let no_pid = HardwarePerfCollector::start(None);
    assert_eq!(no_pid.status(), HardwareStatus::Unavailable);
    let report = no_pid.finalize();
    assert_eq!(report.status, HardwareStatus::Unavailable);
    assert_eq!(report.scope, HARDWARE_SCOPE);

    let cfg = CollectorConfig {
        perf_override: Some(PathBuf::from("/nonexistent/wyrd-missing-perf-binary")),
        ..CollectorConfig::default()
    };
    let missing = HardwarePerfCollector::start_with_config(Some(std::process::id()), cfg);
    assert_eq!(missing.status(), HardwareStatus::Failed);
    let rep = missing.finalize();
    assert_eq!(rep.status, HardwareStatus::Failed);
    assert!(rep.reason.is_some());
}

#[test]
fn live_perf_covers_existing_new_migrated_and_background_workers_on_child_process() {
    let caps = HardwareCapabilities::probe();
    if !caps.available {
        return;
    }

    let exe = std::env::current_exe().expect("current test binary");
    let mut target: Child = Command::new(exe)
        .args([
            "clickbench::hardware_perf::tests::child_worker_target",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child worker target");
    let target_pid = target.id();
    let mut target_in = target.stdin.take().expect("child stdin");
    let mut target_out = BufReader::new(target.stdout.take().expect("child stdout"));

    let mut ready_line = String::new();
    loop {
        ready_line.clear();
        let n = target_out.read_line(&mut ready_line).expect("read ready");
        assert!(n > 0, "child exited before printing ready");
        if ready_line.trim() == "ready" {
            break;
        }
    }

    let mut collector = HardwarePerfCollector::start(Some(target_pid));
    assert_eq!(
        collector.status(),
        HardwareStatus::Complete,
        "live perf collector should attach to separate child PID {target_pid}"
    );

    let mut run_cmd =
        |collector: &mut HardwarePerfCollector, query_id: usize, cmd: &str, trace_id: &str| {
            let mut win = collector.begin_window(query_id, 0, Some(trace_id.to_owned()));
            win.mark_request_start();
            writeln!(target_in, "{cmd}").expect("send cmd");
            target_in.flush().expect("flush cmd");
            let mut line = String::new();
            target_out.read_line(&mut line).expect("read done");
            assert_eq!(line.trim(), "done");
            win.mark_request_end();
            win.finish(true, None);
        };

    run_cmd(&mut collector, 0, "existing 60", "trace-existing");
    run_cmd(&mut collector, 1, "new 60", "trace-new-thread");
    run_cmd(&mut collector, 2, "migrated 60", "trace-migrated");
    run_cmd(&mut collector, 3, "background 60", "trace-background");

    let _ = writeln!(target_in, "quit");
    let _ = target_in.flush();
    drop(target_in);
    let _ = target.wait();

    let report = collector.finalize();
    assert_eq!(report.status, HardwareStatus::Complete);
    assert_eq!(report.repetitions.len(), 4);
    assert!(
        report.calibration.is_some(),
        "empty-window calibration must be recorded"
    );

    for rep in &report.repetitions {
        assert_eq!(
            rep.status,
            HardwareStatus::Complete,
            "rep={} reason={:?}",
            rep.repetition_id,
            rep.reason
        );
        let cycles = rep.counters.cycles.expect("cycles counted");
        let instructions = rep.counters.instructions.expect("instructions counted");
        assert!(
            cycles > 10_000_000,
            "{} expected substantial child cycles, got {cycles}",
            rep.repetition_id
        );
        assert!(
            instructions > 10_000_000,
            "{} expected substantial child instructions, got {instructions}",
            rep.repetition_id
        );
        assert!(
            rep.derived.ipc.is_some(),
            "{} expected IPC",
            rep.repetition_id
        );
        if !report.capabilities.llc_loads_supported {
            assert_eq!(rep.counters.llc_loads, None);
        }
        if !report.capabilities.llc_load_misses_supported {
            assert_eq!(rep.counters.llc_load_misses, None);
        }
    }

    let md = render_hardware_markdown(&report);
    assert!(md.contains(HARDWARE_SCOPE));
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_hardware_counters_json(dir.path(), &report).expect("write json");
    let roundtrip: HardwareCountersReport =
        serde_json::from_str(&fs::read_to_string(path).expect("read json")).expect("parse json");
    assert_eq!(roundtrip.scope, HARDWARE_SCOPE);
    assert_eq!(roundtrip.repetitions.len(), 4);
}

/// Spawns a collector backed by a fake `perf` transport configured for `mode`.
///
/// # Panics
///
/// Panics if writing or marking the temporary fake `perf` script executable fails.
fn start_fake(
    dir: &Path,
    mode: &str,
    log: Option<&Path>,
    cancel: Arc<AtomicBool>,
) -> HardwarePerfCollector {
    let script = dir.join(format!("{mode}.sh"));
    let log_expr = log.map_or("None".into(), |p| format!("{:?}", p.display().to_string()));
    let body = r#"#!/usr/bin/env python3
import sys, time
events, cal, mode, log_path = __EVENTS__, __CAL__, __MODE__, __LOG__
log = open(log_path, "a", buffering=1) if log_path else None
def ack(m=None):
    sys.stdout.buffer.write(b"ack\n\0"); sys.stdout.buffer.flush()
    if m: sys.stderr.write(m + "\n"); sys.stderr.flush()
def emit(ts, val=None, skip=None):
    for e in events:
        if e == skip: continue
        cv, rt = ("<not counted>", 0) if val is None else ((f"{val}.0" if e == "task-clock" else str(val)), 1000000)
        sys.stderr.write(f'{{"interval":{ts:.3f},"counter-value":"{cv}","unit":"{"msec" if e=="task-clock" else ""}","event":"{e}","event-runtime":{rt},"pcnt-running":100.0}}\n')
    sys.stderr.flush()
ts, n = 0.01, 0
for line in sys.stdin:
    cmd = line.strip()
    if log: log.write(cmd + "\n")
    if cmd == "ping": ack("Events disabled"); emit(ts); ts += 0.01
    elif cmd == "enable":
        n += 1
        if mode == "lost_enable" and n > cal: time.sleep(2); break
        ack("Events enabled")
        if n > cal:
            if mode == "malformed": sys.stderr.write("corrupt\n"); sys.stderr.flush()
            elif mode == "recover" and n == cal + 2: emit(ts, 222); ts += 0.01; emit(ts, 222, skip="instructions:u"); ts += 0.01
            else: emit(ts, 111 if (mode == "recover" and n == cal + 1) else 777 if mode == "recover" else 100); ts += 0.01
    elif cmd == "disable":
        if mode == "lost_disable" and n > cal: time.sleep(2); break
        ack("Events disabled")
        if not (mode == "missing_disabled" and n > cal): emit(ts); ts += 0.01
    elif cmd == "stop": ack(); break
"#
    .replace("__EVENTS__", &serde_json::to_string(REQUIRED_EVENTS).expect("events"))
    .replace("__CAL__", &CALIBRATION_SAMPLES.to_string())
    .replace("__MODE__", &format!("{mode:?}"))
    .replace("__LOG__", &log_expr);
    fs::write(&script, body).expect("write fake perf");
    make_executable(&script);
    let t = Duration::from_millis(150);
    let cfg = CollectorConfig {
        perf_override: Some(script),
        ack_timeout: t,
        drain_timeout: t,
        shutdown_timeout: t,
        cancel,
        ..CollectorConfig::default()
    };
    HardwarePerfCollector::start_with_config(Some(std::process::id()), cfg)
}

/// Returns `true` when `reason` is present and contains `needle`.
fn reason_has(reason: Option<&str>, needle: &str) -> bool {
    reason.is_some_and(|s| s.contains(needle))
}

/// Counts occurrences of `cmd` written to `log`.
///
/// # Panics
///
/// Panics if reading `log` fails.
fn count_cmd(log: &Path, cmd: &str) -> usize {
    let text = fs::read_to_string(log).expect("log");
    text.lines().filter(|l| *l == cmd).count()
}

fn make_executable(path: &Path) {
    let status = Command::new("chmod")
        .arg("+x")
        .arg(path)
        .status()
        .expect("chmod +x");
    assert!(status.success(), "chmod failed on {}", path.display());
}
