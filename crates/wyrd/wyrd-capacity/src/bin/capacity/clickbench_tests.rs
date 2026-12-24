//! Unit tests for ClickBench runner parsing, exclusive measurement modes,
//! immutable artifact pathing, request timing capture order, cancellation, and
//! bulk partition streaming.

use super::*;
use arrow::array::{BinaryArray, Int16Array, Int64Array, UInt16Array};

#[test]
fn bundled_fixture_has_all_43_queries_targeting_hits() {
    let queries = bundled_queries().expect("43 queries load");
    assert_eq!(queries.len(), 43);
    for (idx, sql) in queries.iter().enumerate() {
        assert!(
            sql.contains("FROM hits"),
            "Q{idx} should reference `FROM hits`: {sql}"
        );
        let rewritten = rewrite_hits_sql(sql);
        assert!(
            rewritten.contains("FROM bifrost.datasets.hits"),
            "Q{idx} rewrite failed: {rewritten}"
        );
    }
}

#[test]
fn schema_normalization_converts_clickbench_types_for_iceberg() {
    let raw = Schema::new(vec![
        Field::new("WatchID", DataType::Int64, false),
        Field::new("EventDate", DataType::UInt16, false),
        Field::new("AdvEngineID", DataType::Int16, false),
        Field::new("URL", DataType::Binary, false),
    ]);
    let normalized = Arc::new(normalize_hits_schema(&raw));
    assert!(
        normalized.fields().iter().all(|f| !f.is_nullable()),
        "ClickBench hits columns must be NOT NULL"
    );
    assert_eq!(normalized.field(0).data_type(), &DataType::Int64);
    assert_eq!(normalized.field(1).data_type(), &DataType::Date32);
    assert_eq!(normalized.field(2).data_type(), &DataType::Int32);
    assert_eq!(normalized.field(3).data_type(), &DataType::Utf8);

    let batch = RecordBatch::try_new(
        Arc::new(raw),
        vec![
            Arc::new(Int64Array::from(vec![1_i64, 2])),
            Arc::new(UInt16Array::from(vec![15_887_u16, 15_888])),
            Arc::new(Int16Array::from(vec![0_i16, 7])),
            Arc::new(BinaryArray::from_vec(vec![
                b"https://example.com",
                b"bad\xffutf8",
            ])),
        ],
    )
    .expect("raw batch builds");

    let out = normalize_hits_batch(&batch, &normalized).expect("batch normalizes");
    assert_eq!(out.num_rows(), 2);
    let urls = out
        .column(3)
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("URL is Utf8");
    assert_eq!(urls.value(0), "https://example.com");
    assert!(urls.value(1).starts_with("bad"));
}

#[test]
fn parse_args_supports_flags_and_rejects_invalid_values() {
    let args: Vec<String> = [
        "--files",
        "1",
        "--queries",
        "0,Q20,q42",
        "--runs",
        "2",
        "--verify",
        "--profile",
        "cpu",
        "--allow-dirty",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();
    let runner = ClickBenchRunner::parse_args(&args, Path::new(".")).expect("args parse");
    assert_eq!(runner.config.files, 1);
    assert_eq!(runner.config.queries, Some(vec![0, 20, 42]));
    assert_eq!(runner.config.runs, 2);
    assert!(runner.config.verify);
    assert_eq!(runner.config.mode, ClickBenchMode::ProfileCpu);
    assert!(!runner.config.mode.official_latency_eligible());
    assert!(runner.config.allow_dirty);

    let bad_files = vec!["--files".to_owned(), "0".to_owned()];
    assert!(ClickBenchRunner::parse_args(&bad_files, Path::new(".")).is_err());

    let bad_query = vec!["--queries".to_owned(), "43".to_owned()];
    assert!(ClickBenchRunner::parse_args(&bad_query, Path::new(".")).is_err());

    let load_only_ok: Vec<String> = ["--keep-state", "/tmp/cb-state", "--load-only"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    let load_only_runner =
        ClickBenchRunner::parse_args(&load_only_ok, Path::new(".")).expect("load-only parses");
    assert_eq!(
        load_only_runner.config.run_mode,
        ClickBenchRunMode::LoadOnly
    );
    assert_eq!(
        load_only_runner.config.keep_state,
        Some(PathBuf::from("/tmp/cb-state"))
    );

    let load_only_without_keep = vec!["--load-only".to_owned()];
    assert!(ClickBenchRunner::parse_args(&load_only_without_keep, Path::new(".")).is_err());

    let load_only_with_reuse: Vec<String> = ["--reuse-state", "/tmp/cb-state", "--load-only"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        ClickBenchRunner::parse_args(&load_only_with_reuse, Path::new(".")).err(),
        Some("--load-only and --reuse-state cannot be used together".to_owned())
    );
}

/// Verifies every exclusive ClickBench mode parses cleanly, reports exact
/// official-latency eligibility, and rejects `--profile both`, bare
/// `--profile`, conflicting mode combinations, and query diagnostics in
/// `--load-only` mode.
#[test]
fn exclusive_measurement_modes_reject_both_conflicts_and_load_only_diagnostics() {
    let parse = |items: &[&str]| {
        let args: Vec<String> = items.iter().map(|s| (*s).to_owned()).collect();
        ClickBenchRunner::parse_args(&args, Path::new("."))
    };

    assert_eq!(
        parse(&[]).expect("default").config.mode,
        ClickBenchMode::Default
    );
    assert!(
        parse(&[])
            .expect("default")
            .config
            .mode
            .official_latency_eligible()
    );

    for (flags, expected) in [
        (&["--diagnostics"][..], ClickBenchMode::Diagnostics),
        (&["--profile", "cpu"][..], ClickBenchMode::ProfileCpu),
        (&["--profile", "heap"][..], ClickBenchMode::ProfileHeap),
        (&["--allocations"][..], ClickBenchMode::Allocations),
        (&["--hardware"][..], ClickBenchMode::Hardware),
    ] {
        let runner = parse(flags).expect("single mode parses");
        assert_eq!(runner.config.mode, expected);
        assert!(!runner.config.mode.official_latency_eligible());
    }

    // Reject `--profile both` and bare `--profile`.
    let both_err = parse(&["--profile", "both"]).expect_err("profile both rejected");
    assert!(both_err.contains("both"), "{both_err}");
    let bare_err = parse(&["--profile"]).expect_err("bare profile rejected");
    assert!(bare_err.contains("explicit mode"), "{bare_err}");

    // Reject conflicting mode combinations.
    for combo in [
        &["--diagnostics", "--profile", "cpu"][..],
        &["--diagnostics", "--profile", "heap"][..],
        &["--diagnostics", "--allocations"][..],
        &["--diagnostics", "--hardware"][..],
        &["--profile", "cpu", "--profile", "heap"][..],
        &["--profile", "cpu", "--allocations"][..],
        &["--profile", "cpu", "--hardware"][..],
        &["--profile", "heap", "--allocations"][..],
        &["--profile", "heap", "--hardware"][..],
        &["--allocations", "--hardware"][..],
    ] {
        let err = parse(combo).expect_err("conflicting modes must fail");
        assert!(
            err.contains("conflicting"),
            "expected conflict error for {combo:?}: {err}"
        );
    }

    // Reject query diagnostics in `--load-only` mode.
    for diag_flags in [
        &["--keep-state", "/tmp/cb", "--load-only", "--diagnostics"][..],
        &["--keep-state", "/tmp/cb", "--load-only", "--profile", "cpu"][..],
        &[
            "--keep-state",
            "/tmp/cb",
            "--load-only",
            "--profile",
            "heap",
        ][..],
        &["--keep-state", "/tmp/cb", "--load-only", "--allocations"][..],
        &["--keep-state", "/tmp/cb", "--load-only", "--hardware"][..],
        &[
            "--keep-state",
            "/tmp/cb",
            "--load-only",
            "--control-diagnostics",
            "/tmp/ctrl.json",
        ][..],
    ] {
        let err = parse(diag_flags).expect_err("load-only diagnostics must fail");
        assert!(err.contains("--load-only"), "{err}");
    }

    // Reject `--control-diagnostics` outside work-diagnostics modes.
    assert!(parse(&["--control-diagnostics", "/tmp/ctrl.json"]).is_err());
    assert!(
        parse(&[
            "--profile",
            "heap",
            "--control-diagnostics",
            "/tmp/ctrl.json"
        ])
        .is_err()
    );
    assert!(parse(&["--diagnostics", "--control-diagnostics", "/tmp/ctrl.json"]).is_ok());
    assert!(
        parse(&[
            "--profile",
            "cpu",
            "--control-diagnostics",
            "/tmp/ctrl.json"
        ])
        .is_ok()
    );
}

/// Verifies immutable artifact pathing separates runs by run identity,
/// revision, workload, and mode, refuses overwrites on repeated identical
/// run IDs, and guarantees default generated run IDs are unique across
/// repeated invocations.
#[test]
fn immutable_artifact_paths_separate_modes_and_refuse_overwrite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workload = workload_slug(100, 3, false, None);
    let default_dir = immutable_run_dir(
        dir.path(),
        "run-1",
        "abc123",
        false,
        &workload,
        ClickBenchMode::Default,
    );
    let diag_dir = immutable_run_dir(
        dir.path(),
        "run-1",
        "abc123",
        false,
        &workload,
        ClickBenchMode::Diagnostics,
    );
    let dirty_dir = immutable_run_dir(
        dir.path(),
        "run-1",
        "abc123",
        true,
        &workload,
        ClickBenchMode::Default,
    );
    let subset_dir = immutable_run_dir(
        dir.path(),
        "run-1",
        "abc123",
        false,
        &workload_slug(100, 3, false, Some(&[0, 1])),
        ClickBenchMode::Default,
    );
    assert_ne!(default_dir, diag_dir);
    assert_ne!(default_dir, dirty_dir);
    assert_ne!(default_dir, subset_dir);
    assert!(default_dir.ends_with("run-1/abc123/hits-f100-r3-default-all/default"));
    assert!(diag_dir.ends_with("run-1/abc123/hits-f100-r3-default-all/diagnostics"));

    create_immutable_run_dir(&default_dir).expect("initial create succeeds");
    let err = create_immutable_run_dir(&default_dir)
        .expect_err("second create with same immutable identity must fail");
    assert!(err.contains("refusing to overwrite"), "{err}");

    let r1 = default_run_id();
    let r2 = default_run_id();
    assert_ne!(r1, r2, "repeated invocations must receive unique run IDs");

    assert!(validate_run_id("../escape").is_err());
    assert!(validate_run_id("a/b").is_err());
    assert!(validate_run_id("").is_err());
    assert_eq!(
        validate_run_id("run_2026-12-19.1").expect("valid"),
        "run_2026-12-19.1"
    );
}

/// Verifies completion timing is captured BEFORE diagnostic registration,
/// unsuccessful requests never invoke success registration, and cancellation
/// returns `TimedOutcome::Cancelled` without invoking registration.
#[tokio::test]
async fn time_request_captures_elapsed_before_registration_and_handles_errors_and_cancel() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let registered = AtomicBool::new(false);
    let cancel = tokio_util::sync::CancellationToken::new();
    let outcome = time_request_before_processing(
        &cancel,
        || async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok::<_, &'static str>(42_u64)
        },
        || {
            registered.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(80));
        },
    )
    .await;
    assert!(registered.load(Ordering::SeqCst));
    match outcome {
        TimedOutcome::Completed {
            elapsed_secs,
            result: Ok(42),
        } => {
            assert!(
                elapsed_secs < 0.06,
                "elapsed ({elapsed_secs:.3}s) must be captured before post-response registration sleep"
            );
        }
        _ => panic!("expected Completed Ok(42)"),
    }

    let err_registered = AtomicBool::new(false);
    let err_outcome = time_request_before_processing(
        &cancel,
        || async { Err::<u64, _>("boom") },
        || {
            err_registered.store(true, Ordering::SeqCst);
        },
    )
    .await;
    assert!(!err_registered.load(Ordering::SeqCst));
    assert!(matches!(
        err_outcome,
        TimedOutcome::Completed {
            result: Err("boom"),
            ..
        }
    ));

    let cancel_registered = AtomicBool::new(false);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let cancel_outcome = time_request_before_processing(
        &cancelled,
        || async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok::<_, &'static str>(1_u64)
        },
        || {
            cancel_registered.store(true, Ordering::SeqCst);
        },
    )
    .await;
    assert!(!cancel_registered.load(Ordering::SeqCst));
    assert!(matches!(cancel_outcome, TimedOutcome::Cancelled));
}

/// Verifies that [`stream_bulk_partitions_sequential`] emits batches
/// strictly file-by-file without interleaving rows from later files before
/// earlier files finish.
///
/// # Panics
///
/// Panics if writing temporary Parquet fixtures or reading emitted batches
/// fails.
#[test]
fn stream_bulk_partitions_sequential_emits_strictly_file_by_file() {
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;

    let dir = tempfile::tempdir().expect("tempdir");
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let mut paths = Vec::new();
    for file_idx in 0_i64..3 {
        let path = dir.path().join(format!("part_{file_idx}.parquet"));
        let file = File::create(&path).expect("create parquet");
        let mut writer = ArrowWriter::try_new(file, Arc::clone(&schema), None).expect("writer");
        let values: Vec<i64> = (0..64).map(|r| file_idx * 1000 + r).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(values))],
        )
        .expect("batch");
        writer.write(&batch).expect("write");
        writer.close().expect("close");
        paths.push(path);
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let rows = stream_bulk_partitions_sequential(&paths, &schema, &tx, Instant::now())
        .expect("sequential stream succeeds");
    drop(tx);
    assert_eq!(rows, 3 * 64);

    let mut emitted: Vec<i64> = Vec::new();
    while let Ok(item) = rx.try_recv() {
        let batch = item.expect("batch ok");
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64Array");
        emitted.extend(col.values().iter().copied());
    }
    let expected: Vec<i64> = (0_i64..3)
        .flat_map(|f| (0..64).map(move |r| f * 1000 + r))
        .collect();
    assert_eq!(
        emitted, expected,
        "bulk partitions must emit strictly file-by-file in order"
    );
}

/// Verifies that [`bulk_prefetch_concurrency_for_cpus`] scales
/// proportionally with configured CPU count without an arbitrary upper cap
/// while respecting the minimum floor of 4 and `total_files` bound.
#[test]
fn bulk_prefetch_concurrency_scales_proportionally_with_cpu() {
    assert_eq!(bulk_prefetch_concurrency_for_cpus(4, 100), 4);
    assert_eq!(bulk_prefetch_concurrency_for_cpus(8, 100), 4);
    assert_eq!(bulk_prefetch_concurrency_for_cpus(16, 100), 8);
    assert_eq!(bulk_prefetch_concurrency_for_cpus(32, 100), 16);
    assert_eq!(bulk_prefetch_concurrency_for_cpus(64, 100), 32);
    assert_eq!(bulk_prefetch_concurrency_for_cpus(32, 3), 3);
    assert_eq!(bulk_prefetch_concurrency_for_cpus(32, 0), 1);
    assert_eq!(MAX_BULK_BATCH_BYTES, 64 * 1024 * 1024);
}

#[test]
fn canary_families_expand_to_exact_v2_queries_and_reject_unknown_or_conflict() {
    let cases = [
        ("F1", vec![2, 3, 29, 0]),
        ("f2", vec![4, 5, 8, 2]),
        ("F3", vec![10, 13, 18, 33, 7]),
        ("F4", vec![20, 19, 21, 1]),
        ("f5", vec![23, 24, 26, 20]),
        ("F6", vec![28, 27, 37, 39, 33]),
    ];
    for (family, expected_queries) in cases {
        let args = vec!["--family".to_owned(), family.to_owned()];
        let runner = ClickBenchRunner::parse_args(&args, Path::new(".")).expect("family parses");
        assert_eq!(
            runner.config.queries,
            Some(expected_queries),
            "unexpected expansion for family {family}"
        );
    }

    let bad_family = vec!["--family".to_owned(), "F7".to_owned()];
    assert!(
        ClickBenchRunner::parse_args(&bad_family, Path::new("."))
            .expect_err("unknown family must fail")
            .contains("unknown canary family")
    );

    let conflict: Vec<String> = ["--family", "F1", "--queries", "0,1"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        ClickBenchRunner::parse_args(&conflict, Path::new(".")).err(),
        Some("--family and --queries cannot be used together".to_owned())
    );

    let missing_val = vec!["--family".to_owned()];
    assert!(ClickBenchRunner::parse_args(&missing_val, Path::new(".")).is_err());
}

#[test]
fn best_run_idx_never_falls_back_to_cold_and_breaks_ties_to_rep2() {
    let make = |run_secs: Vec<Option<f64>>| QueryTiming {
        restart_ready_ms: None,
        query_id: 0,
        sql: "SELECT 1".to_owned(),
        run_secs,
        rows: Some(1),
        error: None,
        rss: None,
        run_trace_ids: vec![],
        run_cancelled: vec![],
        run_errors: vec![],
        run_rows: vec![],
        sample_col_names: None,
    };
    assert_eq!(make(vec![Some(0.05), None, None]).best_run_idx(), None);
    assert_eq!(
        make(vec![Some(0.05), Some(0.02), Some(0.02)]).best_run_idx(),
        Some(1)
    );
    assert_eq!(
        make(vec![Some(0.05), Some(0.02), Some(0.01)]).best_run_idx(),
        Some(2)
    );
}

#[tokio::test]
async fn runner_run_with_cancel_returns_error_when_cancelled() {
    let runner = ClickBenchRunner::parse_args(&["--allow-dirty".to_owned()], Path::new("."))
        .expect("args parse");
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let err = runner
        .run_with_cancel(cancel)
        .await
        .expect_err("cancelled runner must fail");
    assert!(err.contains("cancelled"), "{err}");
}

#[tokio::test]
async fn run_queries_with_cancel_stops_between_queries_and_returns_error() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut executed = Vec::new();
    let err = modes::run_queries_with_cancel(&[0, 1, 2], &cancel, &mut executed, |exec, qid| {
        let cancel = cancel.clone();
        Box::pin(async move {
            exec.push(qid);
            if qid == 0 {
                cancel.cancel();
            }
            Ok(())
        })
    })
    .await
    .expect_err("cancellation after Q00 must fail before Q01");
    assert_eq!(
        executed,
        vec![0],
        "Q01 and Q02 must not execute after cancel"
    );
    assert!(err.contains("Q01") && err.contains("cancelled"), "{err}");
}

/// Verifies a full canonical `QueryProfileV2`-shaped JSON payload (as emitted
/// by `bifrost-oracle` settled diagnostics) round-trips losslessly through
/// `parse_settled_profile_line`, `WorkDiagnosticsCollector`, and
/// `write_work_diagnostics_json` / `load_work_diagnostics_json`, including
/// preserving `CacheOwnerProfile.evidence == Complete` across single and
/// multi-record merges, `ArrowProfile.rows`, `TerminalOutcome`, explicit
/// zeros, and absent `None` fields.
///
/// # Panics
///
/// Panics if any field is dropped, renamed, downgraded, coerced to zero, or
/// altered across the wire round trip.
#[test]
fn canonical_work_contribution_round_trips_losslessly_through_work_diagnostics() {
    use std::collections::BTreeMap;

    use wyrd_spec::vala::profile::{
        ArrowProfile, CacheOwner, CacheOwnerProfile, ConditionsProfile, DecodeProfile,
        DictionaryProfile, EvidenceCompleteness, ExecutionProfile, HashingProfile,
        LegacyWorkCounters, MetadataProfile, PayloadProfile, RecoveryProfile, SourcesProfile,
        SpillProfile, SubstrateCounters, TerminalOutcome, WORK_DIAGNOSTICS_MESSAGE,
        WorkContribution,
    };

    use super::work_diagnostics::{
        EvidenceStatus, WorkDiagnosticsCollector, load_work_diagnostics_json,
        write_work_diagnostics_json,
    };

    let mut caches = BTreeMap::new();
    caches.insert(
        CacheOwner::Range,
        CacheOwnerProfile {
            evidence: EvidenceCompleteness::Complete,
            lookups: Some(12),
            hits: Some(10),
            misses: Some(2),
            admissions: Some(2),
            refusals: Some(0),
            rebuilds: Some(0),
            evictions: Some(1),
            retained_start_bytes: Some(0),
            retained_end_bytes: Some(4096),
            peak_retained_bytes: Some(8192),
        },
    );
    caches.insert(
        CacheOwner::Footer,
        CacheOwnerProfile {
            evidence: EvidenceCompleteness::Partial,
            lookups: Some(4),
            hits: Some(0),
            misses: None,
            admissions: Some(1),
            refusals: None,
            rebuilds: Some(0),
            evictions: None,
            retained_start_bytes: None,
            retained_end_bytes: Some(512),
            peak_retained_bytes: Some(1024),
        },
    );
    let contribution = WorkContribution {
        evidence_status: EvidenceCompleteness::Complete,
        terminal_outcome: TerminalOutcome::Failed,
        legacy_work: LegacyWorkCounters::default(),
        substrate: SubstrateCounters::default(),
        sources: SourcesProfile {
            acquisitions: Some(3),
            rebinds: Some(0),
            stream_builds: Some(2),
            stream_reopens: None,
            cursor_resets: Some(1),
        },
        decode: DecodeProfile {
            restart_resolutions: Some(5),
            restart_revisits: Some(0),
            decoded_values: Some(1024),
            decompressed_bytes: Some(65536),
            fallback_rows: None,
            preparation_refusals: Some(0),
            scalar_packed_executions: Some(0),
        },
        dictionary: DictionaryProfile {
            evaluated_entries: Some(128),
            expansions: Some(0),
            materialized_bytes: Some(2048),
            code_lookups: Some(512),
            reconstructions: None,
            length_builds: Some(1),
        },
        payload: PayloadProfile {
            requested_rows: Some(100),
            gathered_rows: Some(90),
            materialized_bytes: Some(9000),
            winners: Some(10),
            gather_batches: Some(0),
            payload_reads: Some(2),
        },
        spill: SpillProfile {
            events: Some(0),
            bytes_written: None,
            bytes_read: Some(0),
            partitions: Some(1),
        },
        recovery: RecoveryProfile {
            replay_rows: Some(7),
            replay_bytes: Some(700),
            subdivisions: Some(0),
            execution_retries: Some(1),
            admission_retries: None,
        },
        hashing: HashingProfile {
            lookups: Some(400),
            probe_steps: Some(420),
            max_chain: Some(4),
            routing_collisions: Some(0),
            key_image_comparisons: Some(15),
            rehash_rows: None,
        },
        arrow: ArrowProfile {
            cast_batches: Some(3),
            rows: Some(4096),
            physical_input_bytes: Some(0),
            physical_output_bytes: None,
        },
        metadata: MetadataProfile {
            answered_granules: Some(8),
            declined_granules: Some(0),
            answered_rows: Some(8192),
            residual_scanned_rows: None,
            zone_reads: Some(4),
            surviving_granules: Some(12),
        },
        conditions: ConditionsProfile {
            known_none: Some(1),
            known_all: Some(2),
            known_mixed: Some(3),
            unknown: Some(0),
            reused_rows: None,
        },
        execution: ExecutionProfile {
            physical_input_rows: Some(10000),
            selected_rows: Some(500),
            emitted_rows: Some(100),
            active_workers: Some(4),
            useful_overlap: Some(0),
            ordered_claims: Some(6),
            emitted_pairs: Some(120),
            emitted_pair_bytes: Some(1920),
            pool_growths: Some(1),
            copied_bytes: Some(0),
            owner_splits: Some(0),
        },
        caches,
    };

    let trace_id = "abcdef0123456789abcdef0123456789";
    let mut profile_v2 = wyrd_spec::vala::profile::QueryProfileV2::new(Some(trace_id.to_owned()));
    profile_v2
        .fold_contribution("local-0", &contribution)
        .expect("fold real QueryProfileV2");
    assert_eq!(
        profile_v2
            .caches
            .get(&CacheOwner::Range)
            .map(|c| c.evidence),
        Some(EvidenceCompleteness::Complete)
    );
    assert_eq!(
        profile_v2
            .caches
            .get(&CacheOwner::Footer)
            .map(|c| c.evidence),
        Some(EvidenceCompleteness::Partial)
    );
    let wire_v2 = serde_json::to_string(&profile_v2).expect("serialize real QueryProfileV2");

    let log_line = serde_json::json!({
        "target": "bifrost_oracle::oracle::profile",
        "fields": {
            "message": WORK_DIAGNOSTICS_MESSAGE,
            "trace_id": trace_id,
            "evidence_status": "complete",
            "terminal_outcome": "failed",
            "prepared_tiles_consumed": 1,
            "generic_decode_spans": 0,
            "code_domain_rows": 100,
            "deferred_materializations": 0,
            "full_string_fallback_rows": 0,
            "fused_distinct_rider_rows": 0,
            "two_pass_admitted_keys": 0,
            "two_pass_eliminated_rows": 0,
            "two_pass_declined": 0,
            "topk_payload_rows_gathered": 0,
            "unordered_limit_locked_groups": 0,
            "scans_built": 1,
            "files_opened": 1,
            "segments_scanned": 2,
            "bytes_read": 1024,
            "hashes_computed": 50,
            "dict_slices_materialized": 0,
            "scan_schedule_ns": 100,
            "decode_ns": 200,
            "ingest_ns": 300,
            "merge_ns": 400,
            "profile_v2": wire_v2,
        }
    })
    .to_string();
    let merge_line = serde_json::json!({
        "target": "bifrost_oracle::oracle::profile",
        "fields": {
            "message": "Oracle query profile",
            "trace_id": trace_id,
            "profile_v2": {
                "caches": {
                    "opened_file": {
                        "evidence": "complete",
                        "lookups": 2,
                        "hits": 2,
                        "misses": 0,
                    }
                }
            }
        }
    })
    .to_string();

    let mut collector = WorkDiagnosticsCollector::new();
    collector.register_repetition(0, 0, trace_id.to_owned());
    collector.ingest_log_lines([log_line.as_str(), merge_line.as_str()]);
    let report = collector.finalize();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_work_diagnostics_json(dir.path(), &report).expect("write artifact");
    let loaded = load_work_diagnostics_json(&path).expect("reload artifact");
    let rep = &loaded.repetitions[0];
    assert_eq!(rep.status, EvidenceStatus::Complete);
    assert_eq!(rep.terminal_outcome, Some(TerminalOutcome::Failed));

    let v2 = rep.counts.v2.as_ref().expect("v2 present after reload");
    assert_eq!(v2.terminal_outcome, Some(TerminalOutcome::Failed));
    assert_eq!(v2.sources, Some(contribution.sources));
    assert_eq!(v2.decode, Some(contribution.decode));
    assert_eq!(v2.dictionary, Some(contribution.dictionary));
    assert_eq!(v2.payload, Some(contribution.payload));
    assert_eq!(v2.spill, Some(contribution.spill));
    assert_eq!(v2.recovery, Some(contribution.recovery));
    assert_eq!(v2.hashing, Some(contribution.hashing));
    assert_eq!(v2.arrow, Some(contribution.arrow));
    assert_eq!(v2.arrow.as_ref().and_then(|a| a.rows), Some(4096));
    assert_eq!(
        v2.arrow.as_ref().and_then(|a| a.physical_input_bytes),
        Some(0)
    );
    assert_eq!(
        v2.arrow.as_ref().and_then(|a| a.physical_output_bytes),
        None
    );
    assert_eq!(v2.metadata, Some(contribution.metadata));
    assert_eq!(v2.conditions, Some(contribution.conditions));
    assert_eq!(v2.execution, Some(contribution.execution));
    assert_eq!(
        v2.caches.get(&CacheOwner::Range).map(|c| c.evidence),
        Some(EvidenceCompleteness::Complete)
    );
    assert_eq!(
        v2.caches.get(&CacheOwner::Footer).map(|c| c.evidence),
        Some(EvidenceCompleteness::Partial)
    );
    assert_eq!(
        v2.caches.get(&CacheOwner::OpenedFile).map(|c| c.evidence),
        Some(EvidenceCompleteness::Complete),
        "first Complete cache observation merged from a second record must stay Complete"
    );
    assert!(
        v2.named_counters()
            .iter()
            .any(|(name, value)| name == "arrow.rows" && *value == Some(4096))
    );
}

#[test]
fn cold_per_query_parses_and_rejects_single_pid_profiler_or_load_only() {
    let parse = |items: &[&str]| {
        let args: Vec<String> = items.iter().map(|s| (*s).to_owned()).collect();
        ClickBenchRunner::parse_args(&args, Path::new("."))
    };

    assert_eq!(
        parse(&[]).expect("official default").config.cold_isolation,
        ColdRunIsolation::PerQueryRestart
    );
    assert_eq!(
        parse(&["--shared-server"])
            .expect("explicit shared-server")
            .config
            .cold_isolation,
        ColdRunIsolation::SharedServer
    );
    assert_eq!(
        parse(&["--diagnostics"])
            .expect("diagnostics default")
            .config
            .cold_isolation,
        ColdRunIsolation::SharedServer
    );
    assert_eq!(
        parse(&["--cold-per-query"])
            .expect("default+cold")
            .config
            .cold_isolation,
        ColdRunIsolation::PerQueryRestart
    );
    assert_eq!(
        parse(&["--cold-per-query", "--diagnostics"])
            .expect("diagnostics+cold")
            .config
            .cold_isolation,
        ColdRunIsolation::PerQueryRestart
    );
    assert!(parse(&["--cold-per-query", "--shared-server"]).is_err());
    assert!(parse(&["--cold-per-query", "--profile", "cpu"]).is_err());
    assert!(parse(&["--cold-per-query", "--profile", "heap"]).is_err());
    assert!(parse(&["--cold-per-query", "--allocations"]).is_err());
    assert!(parse(&["--cold-per-query", "--hardware"]).is_err());
    assert!(parse(&["--cold-per-query", "--load-only", "--keep-state", "/tmp/x"]).is_err());
    assert!(parse(&["--load-only", "--keep-state", "/tmp/x"]).is_ok());
}

/// Recursively sums `spill_count` across all nodes in a `DataFusion` physical plan.
fn sum_spill_count(plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>) -> usize {
    let own = plan.metrics().and_then(|m| m.spill_count()).unwrap_or(0);
    own + plan
        .children()
        .into_iter()
        .map(sum_spill_count)
        .sum::<usize>()
}

/// Verifies the bounded `DataFusion` verifier:
/// 1. Executes a wide grouping/sorting query under a tight spill-capable pool.
/// 2. Rejects any missing captured repetition (never silently skips `None` or
///    short `run_rows`).
/// 3. Rejects value mismatches naming both query ID and 1-based run index.
#[tokio::test]
async fn bounded_verifier_spills_and_rejects_missing_or_mismatched_runs() {
    use arrow::array::Int32Array;
    use parquet::arrow::ArrowWriter;

    let dir = tempfile::tempdir().expect("tempdir");
    let spill_dir = dir.path().join("spill");
    fs::create_dir_all(&spill_dir).expect("spill dir");
    let pq_path = dir.path().join("hits_mini.parquet");

    let n = 4_096_usize;
    let raw_schema = Arc::new(Schema::new(vec![
        Field::new("EventDate", DataType::UInt16, false),
        Field::new("UserID", DataType::Int64, false),
        Field::new("AdvEngineID", DataType::Int32, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&raw_schema),
        vec![
            Arc::new(UInt16Array::from(
                (0..n)
                    .map(|i| 15_888 + u16::try_from(i % 29).expect("u16"))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                (0..n)
                    .map(|i| i64::try_from(i).expect("i64"))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int32Array::from(
                (0..n)
                    .map(|i| i32::try_from(i % 7).expect("i32"))
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("batch");
    let file = File::create(&pq_path).expect("create parquet");
    let mut writer = ArrowWriter::try_new(file, raw_schema, None).expect("parquet writer");
    writer.write(&batch).expect("write batch");
    writer.close().expect("close parquet");

    // 1. Tight 4 MiB spill-capable verifier executes Q0 (`SELECT COUNT(*) FROM hits`)
    //    and a bounded sort/group query without OOM.
    let ctx = report::build_bounded_verifier_context(4 * 1024 * 1024, 2, Some(&spill_dir))
        .expect("bounded verifier ctx");
    let (budget_bytes, budget_parts) =
        report::verifier_resource_budget(16, 32 * 1024 * 1024 * 1024);
    assert_eq!(budget_bytes, 6 * 1024 * 1024 * 1024);
    assert_eq!(budget_parts, 4);

    let ok_rows = vec![vec![n.to_string()]];
    let ok_timing = QueryTiming {
        restart_ready_ms: None,
        query_id: 0,
        sql: "SELECT COUNT(*) FROM hits;".to_owned(),
        run_secs: vec![Some(0.01), Some(0.01), Some(0.01)],
        run_trace_ids: vec![None; 3],
        run_cancelled: vec![false; 3],
        run_errors: vec![None; 3],
        rows: Some(1),
        sample_col_names: Some(vec!["count(*)".to_owned()]),
        run_rows: vec![
            Some(ok_rows.clone()),
            Some(ok_rows.clone()),
            Some(ok_rows.clone()),
        ],
        error: None,
        rss: None,
    };
    let verified = report::verify_timings_against_datafusion(
        &ctx,
        std::slice::from_ref(&pq_path),
        std::slice::from_ref(&ok_timing),
        &[0],
        3,
    )
    .await
    .expect("valid 3-run verification passes");
    assert_eq!(verified, 3);

    // 2. Missing expected query ID must fail qualification.
    let ctx_missing_q =
        report::build_bounded_verifier_context(4 * 1024 * 1024, 2, Some(&spill_dir)).expect("ctx");
    let missing_q_err = report::verify_timings_against_datafusion(
        &ctx_missing_q,
        std::slice::from_ref(&pq_path),
        std::slice::from_ref(&ok_timing),
        &[0, 1],
        3,
    )
    .await
    .expect_err("missing expected query must fail");
    assert!(
        missing_q_err.contains("missing"),
        "expected missing query message: {missing_q_err}"
    );

    // 3. Duplicate query ID must fail qualification.
    let ctx_dup_q =
        report::build_bounded_verifier_context(4 * 1024 * 1024, 2, Some(&spill_dir)).expect("ctx");
    let dup_q_err = report::verify_timings_against_datafusion(
        &ctx_dup_q,
        std::slice::from_ref(&pq_path),
        &[ok_timing.clone(), ok_timing.clone()],
        &[0],
        3,
    )
    .await
    .expect_err("duplicate query must fail");
    assert!(
        dup_q_err.contains("duplicate"),
        "expected duplicate query message: {dup_q_err}"
    );

    // 4. Missing repetition (None in slot 2) must fail qualification.
    let mut missing_timing = ok_timing.clone();
    missing_timing.run_rows[1] = None;
    let ctx_missing =
        report::build_bounded_verifier_context(4 * 1024 * 1024, 2, Some(&spill_dir)).expect("ctx");
    let missing_err = report::verify_timings_against_datafusion(
        &ctx_missing,
        std::slice::from_ref(&pq_path),
        &[missing_timing],
        &[0],
        3,
    )
    .await
    .expect_err("missing repetition must fail");
    assert!(
        missing_err.contains("Q0") && missing_err.contains("run 2"),
        "expected Q0 run 2 in error: {missing_err}"
    );

    // 5. Value mismatch on run 3 must fail naming Q0 and run 3.
    let mut bad_timing = ok_timing;
    bad_timing.run_rows[2] = Some(vec![vec!["999999".to_owned()]]);
    let ctx_bad =
        report::build_bounded_verifier_context(4 * 1024 * 1024, 2, Some(&spill_dir)).expect("ctx");
    let bad_err = report::verify_timings_against_datafusion(
        &ctx_bad,
        std::slice::from_ref(&pq_path),
        &[bad_timing],
        &[0],
        3,
    )
    .await
    .expect_err("value mismatch must fail");
    assert!(
        bad_err.contains("Q0") && bad_err.contains("run 3"),
        "expected Q0 run 3 in error: {bad_err}"
    );

    // 6. Prove real spilling occurs under a tight 512 KiB FairSpillPool on a
    //    high-cardinality sort/aggregation plan by inspecting `spill_count`.
    let tight_ctx =
        report::build_bounded_verifier_context(512 * 1024, 1, Some(&spill_dir)).expect("tight");
    tight_ctx
        .register_parquet(
            "hits_spill",
            pq_path.to_string_lossy().as_ref(),
            datafusion::prelude::ParquetReadOptions::default(),
        )
        .await
        .expect("register spill parquet");
    let spill_plan = tight_ctx
        .sql(
            r#"SELECT a."UserID" * 10000 + b."UserID" AS k, COUNT(*) FROM hits_spill a CROSS JOIN (SELECT "UserID" FROM hits_spill LIMIT 32) b GROUP BY 1 ORDER BY 1"#,
        )
        .await
        .expect("plan spill query")
        .create_physical_plan()
        .await
        .expect("physical spill plan");
    let spill_batches =
        datafusion::physical_plan::collect(Arc::clone(&spill_plan), tight_ctx.task_ctx())
            .await
            .expect("exec spill query");
    let total_rows: usize = spill_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, n * 32);
    assert!(
        sum_spill_count(&spill_plan) > 0,
        "tight bounded verifier context must actually spill to disk (spill_count == 0)"
    );
}

/// Verifies Q31 and Q32 end-to-end through `verify_timings_against_datafusion`
/// against real Parquet input containing one `WatchID` paired with 50 distinct
/// `ClientIP`s, mixed frequencies (`c = 3`, `c = 2`, tied `c = 1`), and rows
/// with empty vs non-empty `SearchPhrase`:
/// - confirms `fetch_watch_id_group_reference` bounds cardinality strictly to
///   captured `(WatchID, ClientIP)` pairs rather than all `ClientIP`s sharing a
///   `WatchID`;
/// - accepts valid alternate tied `c = 1` winners on both Q31 and Q32;
/// - rejects swapped intact groups (ordering alone), fabricated keys, duplicate
///   keys, wrong aggregates, mismatched row counts, and empty-`SearchPhrase`
///   rows injected into Q31.
#[tokio::test]
async fn q31_q32_watch_id_verifier_validates_tied_groups_without_boundary_pool_oom() {
    use arrow::array::{Int32Array, StringArray};
    use parquet::arrow::ArrowWriter;

    let dir = tempfile::tempdir().expect("tempdir");
    let spill_dir = dir.path().join("spill");
    fs::create_dir_all(&spill_dir).expect("spill dir");
    let pq_path = dir.path().join("hits_q31_q32.parquet");

    let mut watch_ids = Vec::new();
    let mut client_ips = Vec::new();
    let mut is_refresh = Vec::new();
    let mut res_width = Vec::new();
    let mut search_phrase = Vec::new();
    let mut push_row = |wid: i64, cip: i32, refr: i32, rw: i32, sp: &str| {
        watch_ids.push(wid);
        client_ips.push(cip);
        is_refresh.push(refr);
        res_width.push(rw);
        search_phrase.push(sp.to_owned());
    };

    // High-frequency non-boundary groups (non-empty SearchPhrase -> in both Q31 and Q32):
    // (10, 1): c = 3, sum(IsRefresh) = 1, avg(ResolutionWidth) = 1600.0
    push_row(10, 1, 1, 1200, "alpha");
    push_row(10, 1, 0, 1600, "alpha");
    push_row(10, 1, 0, 2000, "alpha");
    // (20, 2): c = 2, sum(IsRefresh) = 1, avg(ResolutionWidth) = 1400.0
    push_row(20, 2, 1, 1200, "beta");
    push_row(20, 2, 0, 1600, "beta");
    // Group with EMPTY SearchPhrase (c = 4 in Q32, MUST be excluded in Q31!):
    for _ in 0..4 {
        push_row(5, 5, 0, 1024, "");
    }
    // Singleton EMPTY SearchPhrase group (c = 1, sum = 0, avg = 1024.0): injecting
    // this exact group into Q31's c = 1 tie slot MUST fail ONLY because of Q31's
    // `SearchPhrase <> ''` filter (removing the filter would falsely pass it).
    push_row(6, 6, 0, 1024, "");
    // Single WatchID = 999 paired with 50 distinct ClientIPs (1..=50), all c = 1
    // with non-empty SearchPhrase. Filtering only by WatchID would return 50 groups;
    // pair-filtering must return strictly <= captured pairs.
    for cip in 1..=50_i32 {
        push_row(999, cip, cip % 2, 1000 + cip * 10, "gamma");
    }

    let row_count = watch_ids.len();
    let raw_schema = Arc::new(Schema::new(vec![
        Field::new("EventDate", DataType::UInt16, false),
        Field::new("WatchID", DataType::Int64, false),
        Field::new("ClientIP", DataType::Int32, false),
        Field::new("IsRefresh", DataType::Int32, false),
        Field::new("ResolutionWidth", DataType::Int32, false),
        Field::new("SearchPhrase", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&raw_schema),
        vec![
            Arc::new(UInt16Array::from(vec![15_888_u16; row_count])),
            Arc::new(Int64Array::from(watch_ids)),
            Arc::new(Int32Array::from(client_ips)),
            Arc::new(Int32Array::from(is_refresh)),
            Arc::new(Int32Array::from(res_width)),
            Arc::new(StringArray::from(search_phrase)),
        ],
    )
    .expect("batch");
    let file = File::create(&pq_path).expect("create parquet");
    let mut writer = ArrowWriter::try_new(file, raw_schema, None).expect("parquet writer");
    writer.write(&batch).expect("write batch");
    writer.close().expect("close parquet");

    let q31_sql = r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits WHERE "SearchPhrase" <> '' GROUP BY "WatchID", "ClientIP" ORDER BY c DESC LIMIT 10;"#;
    let q32_sql = r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits GROUP BY "WatchID", "ClientIP" ORDER BY c DESC LIMIT 10;"#;

    let make_row = |wid: i64, cip: i32, c: i64, sum_r: i64, avg_w: f64| -> Vec<String> {
        vec![
            wid.to_string(),
            cip.to_string(),
            c.to_string(),
            sum_r.to_string(),
            format!("{avg_w:.1}"),
        ]
    };
    let tied_row = |cip: i32| -> Vec<String> {
        make_row(999, cip, 1, i64::from(cip % 2), f64::from(1000 + cip * 10))
    };

    // Valid Q31: (10,1) c=3, (20,2) c=2, plus 8 alternate tied (999, 41..=48) c=1 groups.
    let mut valid_q31 = vec![make_row(10, 1, 3, 1, 1600.0), make_row(20, 2, 2, 1, 1400.0)];
    for cip in 41..=48 {
        valid_q31.push(tied_row(cip));
    }
    // Valid Q32: (5,5) c=4 (empty SearchPhrase included), (10,1) c=3, (20,2) c=2, plus 7 tied.
    let mut valid_q32 = vec![
        make_row(5, 5, 4, 0, 1024.0),
        make_row(10, 1, 3, 1, 1600.0),
        make_row(20, 2, 2, 1, 1400.0),
    ];
    for cip in 31..=37 {
        valid_q32.push(tied_row(cip));
    }

    let make_timing = |qid: usize, sql: &str, rows: Vec<Vec<String>>| QueryTiming {
        restart_ready_ms: None,
        query_id: qid,
        sql: sql.to_owned(),
        run_secs: vec![Some(0.01)],
        run_trace_ids: vec![None],
        run_cancelled: vec![false],
        run_errors: vec![None],
        rows: Some(rows.len()),
        sample_col_names: Some(vec![
            "WatchID".to_owned(),
            "ClientIP".to_owned(),
            "c".to_owned(),
            "sum(hits.IsRefresh)".to_owned(),
            "avg(hits.ResolutionWidth)".to_owned(),
        ]),
        run_rows: vec![Some(rows)],
        error: None,
        rss: None,
    };

    // 1. Direct cardinality check: pair-filtered reference query returns strictly 10
    //    groups (not all 50 ClientIPs sharing WatchID = 999!).
    let ref_ctx =
        report::build_bounded_verifier_context(8 * 1024 * 1024, 2, Some(&spill_dir)).expect("ctx");
    ref_ctx
        .register_parquet(
            "hits",
            pq_path.to_string_lossy().as_ref(),
            datafusion::prelude::ParquetReadOptions::default(),
        )
        .await
        .expect("register parquet");
    let ref_map = report::fetch_watch_id_group_reference(&ref_ctx, 31, &[(0, &valid_q31)], 10)
        .await
        .expect("reference query succeeds");
    assert_eq!(
        ref_map.len(),
        10,
        "reference map must be bounded strictly to the 10 captured (WatchID, ClientIP) pairs, not all 50 ClientIPs of WatchID 999"
    );

    // 2. End-to-end verification through `verify_timings_against_datafusion` passes
    //    for both Q31 and Q32 with alternate tied winners.
    let ok_ctx =
        report::build_bounded_verifier_context(8 * 1024 * 1024, 2, Some(&spill_dir)).expect("ctx");
    let ok_timings = vec![
        make_timing(31, q31_sql, valid_q31.clone()),
        make_timing(32, q32_sql, valid_q32.clone()),
    ];
    let verified = report::verify_timings_against_datafusion(
        &ok_ctx,
        std::slice::from_ref(&pq_path),
        &ok_timings,
        &[31, 32],
        1,
    )
    .await
    .expect("valid Q31 and Q32 tied winners must pass end-to-end verification");
    assert_eq!(verified, 2);

    // Helper to assert an altered timing fails end-to-end verification.
    let assert_rejected =
        |qid: usize, sql: &'static str, rows: Vec<Vec<String>>, label: &'static str| {
            let pq = pq_path.clone();
            let spill = spill_dir.clone();
            async move {
                let ctx = report::build_bounded_verifier_context(8 * 1024 * 1024, 2, Some(&spill))
                    .expect("ctx");
                let timing = make_timing(qid, sql, rows);
                assert!(
                    report::verify_timings_against_datafusion(&ctx, &[pq], &[timing], &[qid], 1)
                        .await
                        .is_err(),
                    "expected rejection for {label}"
                );
            }
        };

    // 3. Swapped intact valid groups (c=2 before c=3) -> rejects on ordering alone.
    let mut swapped = valid_q31.clone();
    swapped.swap(0, 1);
    assert_rejected(31, q31_sql, swapped, "swapped intact groups out of order").await;

    // 4. Singleton empty-SearchPhrase group (6,6) with exact c=1 aggregates injected
    //    into Q31's c=1 tie slot -> fails ONLY because Q31's reference query filters
    //    `SearchPhrase <> ''`.
    let mut empty_sp_in_q31 = valid_q31.clone();
    empty_sp_in_q31[9] = make_row(6, 6, 1, 0, 1024.0);
    assert_rejected(
        31,
        q31_sql,
        empty_sp_in_q31,
        "singleton empty SearchPhrase row in Q31",
    )
    .await;

    // 5. Duplicate (WatchID, ClientIP) key -> rejected.
    let mut dup_key = valid_q32.clone();
    dup_key[9] = dup_key[8].clone();
    assert_rejected(32, q32_sql, dup_key, "duplicate (WatchID, ClientIP)").await;

    // 6. Fabricated (WatchID, ClientIP) key -> rejected.
    let mut fab_key = valid_q32.clone();
    fab_key[9] = make_row(999, 9999, 1, 0, 1000.0);
    assert_rejected(32, q32_sql, fab_key, "fabricated (WatchID, ClientIP)").await;

    // 7. Wrong aggregate value -> rejected.
    let mut bad_agg = valid_q32.clone();
    bad_agg[3][4] = "9999.0".to_owned();
    assert_rejected(32, q32_sql, bad_agg, "wrong AVG aggregate").await;

    // 8. Short captured row count with matching outer `timing.rows = Some(10)` so
    //    `fetch_watch_id_group_reference`'s own row-count guard executes and rejects.
    let mut short_rows = valid_q32.clone();
    short_rows.pop();
    {
        let ctx = report::build_bounded_verifier_context(8 * 1024 * 1024, 2, Some(&spill_dir))
            .expect("ctx");
        let mut timing = make_timing(32, q32_sql, short_rows);
        timing.rows = Some(10);
        let err = report::verify_timings_against_datafusion(
            &ctx,
            std::slice::from_ref(&pq_path),
            &[timing],
            &[32],
            1,
        )
        .await
        .expect_err("short captured rows must fail inside fetch_watch_id_group_reference");
        assert_eq!(
            err,
            "verification mismatch on Q32 run 1: Bifrost returned 9 rows, DataFusion returned 10 rows",
            "short-row error must come from fetch_watch_id_group_reference"
        );
    }

    // 9. Malformed column count (4 columns instead of 5) with `timing.rows = Some(10)`
    //    must be rejected inside `fetch_watch_id_group_reference` before building SQL.
    let mut bad_cols = valid_q32;
    bad_cols[9].pop();
    {
        let ctx = report::build_bounded_verifier_context(8 * 1024 * 1024, 2, Some(&spill_dir))
            .expect("ctx");
        let mut timing = make_timing(32, q32_sql, bad_cols);
        timing.rows = Some(10);
        let err = report::verify_timings_against_datafusion(
            &ctx,
            std::slice::from_ref(&pq_path),
            &[timing],
            &[32],
            1,
        )
        .await
        .expect_err("malformed column count must fail inside fetch_watch_id_group_reference");
        assert_eq!(
            err, "verification mismatch on Q32 run 1 row 9: expected 5 columns, got 4",
            "malformed-column error must come from fetch_watch_id_group_reference"
        );
    }
}
