//! In-memory text acceptance through projected logs and custom Arrow fields.

#[path = "detached_acceptance.rs"]
mod detached_acceptance;
#[path = "detached_regressions.rs"]
mod detached_regressions;

use super::{BatchText, FieldStats, Predicate, SearchError, TextWork, WorkUnit};
use arrow::array::{ArrayRef, StringArray};
use arrow::record_batch::RecordBatch;
use std::sync::Arc;
use wyrd_tonic::otlp::common::v1::{AnyValue, any_value::Value};
use wyrd_tonic::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};

/// Supply a custom field beside a decoy at a different column ordinal.
fn custom(values: &[Option<&str>]) -> RecordBatch {
    let other: ArrayRef = Arc::new(StringArray::from(vec!["decoy"; values.len()]));
    let text: ArrayRef = Arc::new(StringArray::from(values.to_vec()));
    RecordBatch::try_from_iter([("body_text", other), ("detail", text)])
        .expect("equal-length columns")
}

/// Check operation-local reservation events against independent capacity changes.
fn charged(work: &TextWork) {
    let probe = work.observations().expect("operation");
    assert!(probe.growths > 0 && probe.admissions > 0);
    assert_eq!(probe.unadmitted_growths, 0);
    assert!(probe.peak_bytes <= work.grant_bytes());
}

/// Keep nulls distinct from tokenless values and prove both real evaluators consumed the field.
fn assert_matches(
    batch: &RecordBatch,
    field: &str,
    predicate: Predicate<'_>,
    expected: &[Option<bool>],
) {
    let mut work = TextWork::observed(32 << 20);
    let bound = BatchText::bind(batch, field, predicate, &mut work).expect("valid predicate");
    work.reset_observations();
    let exact = bound.exact(None, &mut work).expect("exact evaluation");
    assert_eq!(exact.truth(), expected);
    let scan = work.observations().expect("exact probe");
    assert!(scan.analyzed_bytes > 0 && scan.body_decodes > 0 && scan.analyzed_rows > 0);
    assert_eq!(scan.dictionary_lookups, 0);
    assert_eq!(scan.scored_candidates, 0);
    assert!(exact.scores().is_none());
    charged(&work);
    work.reset_observations();
    let postings = bound.build(&mut work).expect("index admission");
    charged(&work);
    work.reset_observations();
    let indexed = bound
        .indexed(&postings, None, &mut work)
        .expect("posting evaluation");
    assert_eq!(indexed.truth(), expected);
    assert_eq!(indexed.matches(), exact.matches());
    assert!(indexed.scores().is_none());
    let read = work.observations().expect("reader probe");
    assert!(read.dictionary_lookups > 0);
    assert_eq!(read.scored_candidates, 0);
    assert_eq!(read.body_decodes, 0);
    charged(&work);
    drop((indexed, exact, postings, bound));
    assert_eq!(work.held_bytes(), 0);
}

/// Project identical ranking and phrase fixtures through the log owner.
fn logs(values: &[&str]) -> RecordBatch {
    let records = values
        .iter()
        .map(|&text| LogRecord {
            time_unix_nano: 1_700_000_000_000_000_000,
            body: Some(AnyValue {
                value: Some(Value::StringValue(text.into())),
            }),
            ..Default::default()
        })
        .collect();
    let source = ResourceLogs {
        scope_logs: vec![ScopeLogs {
            log_records: records,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (logs, outcome) = crate::tables::logs::project_resource_logs(&[source], None, 1 << 20)
        .expect("projected logs");
    assert_eq!(
        (outcome.accepted_records, outcome.rejected_records),
        (i64::try_from(values.len()).expect("small fixture"), 0)
    );
    logs
}

/// Check the producer, both evaluators, original offsets and evidence of positional reads.
#[test]
fn log_and_custom_phrase() {
    let logs = logs(&["PAYMENT_FAILED", "failed payment", "payment", "failed"]);
    assert_matches(
        &logs,
        "body_text",
        Predicate::Phrase("payment failed"),
        &[Some(true), Some(false), Some(false), Some(false)],
    );
    let batch = custom(&[
        Some("Straße_PAY-MENT/01.02"),
        Some("STRASSE pay ment 01 02"),
        None,
        Some("..."),
    ]);
    let mut work = TextWork::observed(1 << 20);
    let query = BatchText::bind(
        &batch,
        "detail",
        Predicate::Phrase("strasse pay ment 01 02"),
        &mut work,
    )
    .expect("phrase");
    let exact = query.exact(None, &mut work).expect("exact");
    assert_eq!(exact.truth(), &[Some(true), Some(true), None, Some(false)]);
    assert_eq!(exact.positions(0), &[0, 1, 2, 3, 4]);
    assert_eq!(
        exact.source_ranges(0),
        &[0..7, 8..11, 12..16, 17..19, 20..22]
    );
    let mut index = query.build(&mut work).expect("postings");
    work.reset_observations();
    let found = query.indexed(&index, None, &mut work).expect("indexed");
    assert_eq!(found.matches(), exact.matches());
    assert!(work.observations().expect("reader probe").positions_read > 0);
    drop((found, exact));
    let before = work.held_bytes();
    assert!(before > 0);
    index.invalidate_position_for_test(0, 0);
    assert!(matches!(
        query.indexed(&index, None, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), before);
    drop((query, index));
    assert_eq!(work.held_bytes(), 0);
}

/// Exercise Unicode, ordered predicates, pattern expansion, minima and invalid input.
#[test]
fn predicate_matrix() {
    use Predicate::{All, Any, Fuzzy, Like, Phrase, Prefix, Proximity, Regex, Token};
    let yes = Some(true);
    let no = Some(false);
    for (query, hit, miss) in [
        (Token("café"), "cafe\u{301}", "cafe"),
        (Token("i"), "I", "İ"),
        (Token("can't"), "can’t", "cant"),
        (Token("error"), "error", "errors"),
        (Token("in"), "in", "inside"),
        (Token("card"), "card", "creditCard"),
        (All(&["order", "failed"]), "failed order", "failed"),
        (Any(&["a", "A", "b"], 2), "a b", "a a"),
        (Phrase("error error"), "error.error", "error"),
        (
            Proximity("failed order", 2, 2),
            "failed to place order",
            "failed a order",
        ),
        (Prefix("conn"), "connection", "disconnect"),
        (Regex("c.che"), "cache", "caches"),
        (Like("%nnec%"), "connected", "convert"),
        (Like("_x"), "éx", "abx"),
        (Fuzzy("ab", 1), "ac", "ba"),
        (Fuzzy("connection", 2), "kxnnection", "kxxnection"),
    ] {
        assert_matches(
            &custom(&[Some(hit), Some(miss), None, Some("")]),
            "detail",
            query,
            &[yes, no, None, no],
        );
    }
    let long = "x".repeat(70_000);
    assert_matches(
        &custom(&[Some(&long), Some(&long[..65536])]),
        "detail",
        Token(&long),
        &[yes, no],
    );
    let terms: Vec<_> = (0..2051).map(|i| format!("seed t{i:04}")).collect();
    let mut values: Vec<_> = terms.iter().map(|text| Some(text.as_str())).collect();
    values.extend([Some("seed other"), None]);
    let field = custom(&values);
    let mut work = TextWork::observed(64 << 20);
    let seed = BatchText::bind(&field, "detail", Token("seed"), &mut work).expect("seed");
    let index = seed.build(&mut work).expect("whole field");
    drop(seed);
    for (predicate, first) in [(Token("t2050"), 2050), (Prefix("t"), 0)] {
        let query = BatchText::bind(&field, "detail", predicate, &mut work).expect("new query");
        let exact = query.exact(None, &mut work).expect("complete scan");
        for capacity in [None, Some(8)] {
            work.limit_expansion_terms_for_test(capacity);
            work.reset_observations();
            if first == 0 && capacity.is_some() {
                let baseline = work.held_bytes();
                let competing = work
                    .reserve_for_test(work.grant_bytes() - baseline)
                    .expect("occupy remaining budget");
                assert_eq!(work.held_bytes(), work.grant_bytes());
                work.reset_observations();
                assert!(matches!(
                    query.indexed(&index, None, &mut work),
                    Err(SearchError::Resource { .. })
                ));
                let failed = work.observations().expect("exhaustion");
                assert!(failed.refusals > 0);
                assert_eq!((failed.growths, failed.unadmitted_growths), (0, 0));
                drop(competing);
                assert_eq!(work.held_bytes(), baseline);
                work.reset_observations();
            }
            let result = query
                .indexed(&index, None, &mut work)
                .expect("complete expansion");
            charged(&work);
            assert_eq!(result.truth(), exact.truth());
            assert_eq!(result.matches(), exact.matches());
            assert_eq!(result.truth().len(), values.len());
            for (row, value) in values.iter().enumerate() {
                let hit = (first..terms.len()).contains(&row);
                assert_eq!(result.truth()[row], value.map(|_| hit));
                if hit {
                    assert_eq!(result.positions(row), &[1]);
                    assert_eq!(result.source_ranges(row), std::slice::from_ref(&(5..10)));
                }
            }
            let probe = work.observations().expect("reused reader");
            assert!(probe.positions_read > 0 && probe.postings_read > 0);
            assert_eq!((probe.body_decodes, probe.analyzed_rows), (0, 0));
            if first == 0 && capacity.is_some() {
                assert!(probe.expansion_terms >= terms.len());
                assert!(probe.expansion_batches > 1 && probe.max_buffered_terms <= 8);
            }
        }
    }
    drop(index);
    assert_eq!(work.held_bytes(), 0);
    let batch = custom(&[Some("x")]);
    for bad in [
        Token(""),
        Token("a b"),
        Phrase("..."),
        Regex("["),
        Fuzzy("a", 0),
        Fuzzy("a", 3),
        Proximity("a b", 2, 1),
        Any(&["a", "A"], 2),
    ] {
        let mut work = TextWork::observed(1 << 20);
        assert!(matches!(
            BatchText::bind(&batch, "detail", bad, &mut work),
            Err(SearchError::Invalid { .. })
        ));
        assert_eq!(work.observations().expect("bind probe").analyzed_rows, 0);
        assert_eq!(work.held_bytes(), 0);
    }
}

/// Check each reader independently with and without scoring on the same field.
fn ranking(
    batch: &RecordBatch,
    field: &str,
    predicate: Predicate<'_>,
    stats: &FieldStats,
    truth: &[Option<bool>],
    expected: &[Option<f64>],
    positions: &[&[u32]],
) {
    let mut work = TextWork::observed(16 << 20);
    let bound = BatchText::bind(batch, field, predicate, &mut work).expect("bind");
    let index = bound.build(&mut work).expect("field");
    for scoring in [None, Some(stats)] {
        work.reset_observations();
        let exact = bound.exact(scoring, &mut work).expect("exact");
        let scan = work.observations().expect("scan");
        assert!(scan.body_decodes > 0);
        assert_eq!(scan.scored_candidates > 0, scoring.is_some());
        work.reset_observations();
        let indexed = bound.indexed(&index, scoring, &mut work).expect("indexed");
        let read = work.observations().expect("reader");
        assert!(read.postings_read > 0);
        assert_eq!(read.body_decodes, 0);
        assert_eq!(read.scored_candidates > 0, scoring.is_some());
        assert_eq!(indexed.matches(), exact.matches());
        for result in [&exact, &indexed] {
            assert_eq!(result.truth(), truth);
            for (row, expected_positions) in positions.iter().enumerate() {
                assert_eq!(result.positions(row), *expected_positions);
            }
            if scoring.is_none() {
                assert!(result.scores().is_none());
                continue;
            }
            let scores = result.scores().expect("requested scores");
            assert_eq!(scores.len(), expected.len());
            for (actual, wanted) in scores.iter().zip(expected) {
                match wanted {
                    Some(score) => assert!((actual.expect("matched") - score).abs() < 1e-12),
                    None => assert_eq!(*actual, None),
                }
            }
        }
    }
    drop((bound, index));
    assert_eq!(work.held_bytes(), 0);
}

/// Change supplied rarity without changing input. Only satisfied positive branches score.
#[test]
fn supplied_statistics() {
    use Predicate::{And, Not, Or, Prefix, Token};
    let yes = Some(true);
    let no = Some(false);
    let values = ["a c", "b c", "d d"];
    let batch = custom(&[Some("a c"), Some("b c"), Some("d d"), None]);
    let projected = logs(&values);
    for (n, expected) in [(3, 1.6_f64.ln()), (9, 4_f64.ln())] {
        let stats = FieldStats::try_new(n, n * 2, &[("a", 1), ("b", 1), ("c", 2)])
            .expect("authorized population");
        for (input, field) in [(&projected, "body_text"), (&batch, "detail")] {
            let expr = Or(
                Box::new(And(Box::new(Token("a")), Box::new(Token("b")))),
                Box::new(Token("c")),
            );
            let rows = input.num_rows();
            let evidence: &[&[u32]] = &[&[1], &[1], &[], &[]];
            ranking(
                input,
                field,
                expr,
                &stats,
                &[yes, yes, no, None][..rows],
                &[Some(expected), Some(expected), None, None][..rows],
                &evidence[..rows],
            );
        }
    }
    let mixed = Or(Box::new(Token("a")), Box::new(Not(Box::new(Token("b")))));
    let stats = FieldStats::try_new(3, 6, &[("a", 1), ("b", 1)]).expect("population");
    ranking(
        &batch,
        "detail",
        mixed,
        &stats,
        &[yes, no, yes, None],
        &[Some((4_f64 / 1.5).ln()), None, Some(0.0), None],
        &[&[0], &[], &[], &[]],
    );

    // Average length two. Repeated aa wins over the weaker ab expansion.
    let varied = ["ab aa", "aa aa ab x", "ab", "x"];
    let stats = FieldStats::try_new(4, 8, &[("aa", 2), ("ab", 3)]).expect("population");
    let aa = 2_f64.ln();
    let ab = (5_f64 / 3.5).ln();
    ranking(
        &logs(&varied),
        "body_text",
        Or(Box::new(Prefix("a")), Box::new(Token("aa"))),
        &stats,
        &[yes, yes, yes, no],
        &[Some(aa), Some(aa * 4.4 / 4.1), Some(ab * 2.2 / 1.75), None],
        &[&[0, 1], &[0, 1, 2], &[0], &[]],
    );
    let tie = custom(&[Some("ab aa"), Some("ab aa aa"), Some("x")]);
    let stats = FieldStats::try_new(3, 6, &[("aa", 2), ("ab", 2)]).expect("tie population");
    let idf = 1.6_f64.ln();
    for (term, extra) in [("aa", 0.0), ("ab", 1.0)] {
        ranking(
            &tie,
            "detail",
            Or(Box::new(Prefix("a")), Box::new(Token(term))),
            &stats,
            &[yes, yes, no],
            &[
                Some(idf * (1.0 + extra)),
                Some(idf * (4.4 / 3.65 + extra * 2.2 / 2.65)),
                None,
            ],
            &[&[0, 1], &[0, 1, 2], &[]],
        );
    }
}

/// Arm a real cancellation or advance the deadline clock after work begins.
fn interrupt(work: &mut TextWork, unit: WorkUnit, deadline: bool) {
    work.reset_observations();
    if deadline {
        work.expire_after_first_unit_for_test(unit);
    } else {
        work.cancel_after_first_unit_for_test(unit);
    }
}

/// Observe the whole interrupted operation through its last unit, even without a final poll.
fn stopped<T>(
    result: Result<T, SearchError>,
    work: &TextWork,
    before: usize,
    unit: WorkUnit,
    limit: usize,
    deadline: bool,
) {
    match result {
        Err(SearchError::Deadline { .. }) if deadline => (),
        Err(SearchError::Cancelled { .. }) if !deadline => (),
        _ => panic!("expected the armed interruption"),
    }
    let probe = work.observations().expect("progress probe");
    assert_eq!(probe.injected_after(unit), Some(1));
    assert!(probe.polls > 0);
    let intervals = probe.intervals_including_exit(unit);
    assert!(intervals.iter().all(|n| *n <= limit));
    let total = intervals.iter().sum::<usize>();
    assert!(total > 0 && total <= limit + 1);
    assert_eq!(total, probe.completed_units(unit));
    assert_eq!(probe.unadmitted_growths, 0);
    assert_eq!(work.held_bytes(), before);
}

/// Require measured progress through each work limit and release after interruption.
#[test]
fn bounded_work() {
    let tokens: Vec<_> = (0..10_000).map(|i| format!("dense t{i}")).collect();
    let values: Vec<_> = tokens.iter().map(|value| Some(value.as_str())).collect();
    let batch = custom(&values);
    let long = "x".repeat(140_000);
    let big = custom(&[Some(&long)]);
    let stats = FieldStats::try_new(10_000, 20_000, &[("dense", 10_000)]).expect("population");
    for (unit, limit) in [
        (WorkUnit::InputBytes, 65_536),
        (WorkUnit::Postings, 8192),
        (WorkUnit::Terms, 1024),
        (WorkUnit::Candidates, 1024),
    ] {
        for deadline in [false, true] {
            let mut work = TextWork::observed(64 << 20);
            let field = if unit == WorkUnit::InputBytes {
                &big
            } else {
                &batch
            };
            if unit == WorkUnit::InputBytes {
                let query = BatchText::bind(field, "detail", Predicate::Token("dense"), &mut work)
                    .expect("binding");
                let before = work.held_bytes();
                interrupt(&mut work, unit, deadline);
                stopped(query.build(&mut work), &work, before, unit, limit, deadline);
                drop(query);
                assert_eq!(work.held_bytes(), 0);
                work = TextWork::observed(64 << 20);
            }
            let expr = if unit == WorkUnit::Terms {
                Predicate::Prefix("t")
            } else {
                Predicate::Token("dense")
            };
            let query = BatchText::bind(field, "detail", expr, &mut work).expect("binding");
            work.reset_observations();
            let index = query.build(&mut work).expect("build");
            charged(&work);
            let before = work.held_bytes();
            assert!(before > 0);
            interrupt(&mut work, unit, deadline);
            let result = match unit {
                WorkUnit::InputBytes => query.exact(None, &mut work),
                WorkUnit::Candidates => query.indexed(&index, Some(&stats), &mut work),
                _ => query.indexed(&index, None, &mut work),
            };
            stopped(result, &work, before, unit, limit, deadline);
            drop((index, query));
            assert_eq!(work.held_bytes(), 0);
        }
    }
    let mut control = TextWork::observed(1024);
    control.exercise_uncharged_growth_for_test();
    assert!(
        control
            .observations()
            .expect("capacity control")
            .unadmitted_growths
            > 0
    );
    let mut denied = TextWork::observed(0);
    let result = BatchText::bind(&batch, "detail", Predicate::Regex("dense.*"), &mut denied);
    assert!(matches!(result, Err(SearchError::Resource { .. })));
    let probe = denied.observations().expect("admission probe");
    assert!(probe.refusals > 0);
    assert_eq!(
        (probe.growths, probe.peak_bytes, denied.held_bytes()),
        (0, 0, 0)
    );

    let mut work = TextWork::observed(64 << 20);
    let query = BatchText::bind(&batch, "detail", Predicate::Regex("dense.*"), &mut work)
        .expect("admitted compile");
    charged(&work);
    let index = query.build(&mut work).expect("admitted index");
    let before = work.held_bytes();
    assert!(before > 0);
    work.reset_observations();
    work.refuse_next_output_reservation_for_test();
    assert!(matches!(
        query.indexed(&index, None, &mut work),
        Err(SearchError::Resource { .. })
    ));
    let probe = work.observations().expect("output refusal");
    assert!(probe.output_refusals > 0);
    assert_eq!((probe.refused_growths, probe.unadmitted_growths), (0, 0));
    assert_eq!(work.held_bytes(), before);
    work.reset_observations();
    let found = query
        .indexed(&index, None, &mut work)
        .expect("same grant recovers");
    charged(&work);
    assert_eq!(found.truth(), vec![Some(true); values.len()]);
    assert!(work.held_bytes() > before);
    drop((found, index, query));
    assert_eq!(work.held_bytes(), 0);

    // Equal-width scans consume identical chunks despite very different hit counts.
    let mut samples = Vec::new();
    for hits in [1, 16_384] {
        let mut data = vec![Some("other"); 16_384];
        data[..hits].fill(Some("dense"));
        let field = custom(&data);
        let mut work = TextWork::observed(64 << 20);
        let query =
            BatchText::bind(&field, "detail", Predicate::Token("dense"), &mut work).expect("bind");
        work.reset_observations();
        let found = query.exact(None, &mut work).expect("scan");
        assert_eq!(
            found.truth().iter().filter(|v| **v == Some(true)).count(),
            hits
        );
        let probe = work.observations().expect("actual work checks");
        assert_eq!(probe.analyzed_bytes, 16_384 * 5);
        assert!(probe.chunks > 0 && probe.polls > 0 && probe.polls < 16_384);
        samples.push((probe.chunks, probe.polls, probe.synchronizations));
        drop((found, query));
        assert_eq!(work.held_bytes(), 0);
    }
    assert_eq!(samples[0], samples[1]);

    // Each term occurs once per pair. Vary overlap inside each posting block.
    let mut indexed_samples = Vec::new();
    for stride in [2, 8] {
        let mut rows = Vec::new();
        for pair in 0..8192 {
            if pair % stride == 0 {
                rows.extend([Some("a b"), Some("x y")]);
            } else {
                rows.extend([Some("a y"), Some("x b")]);
            }
        }
        let field = custom(&rows);
        let mut work = TextWork::observed(64 << 20);
        let query = BatchText::bind(&field, "detail", Predicate::All(&["a", "b"]), &mut work)
            .expect("bind");
        let index = query.build(&mut work).expect("build");
        work.reset_observations();
        let result = query
            .indexed(&index, None, &mut work)
            .expect("intersection");
        assert_eq!(
            result.truth().iter().filter(|v| **v == Some(true)).count(),
            8192 / stride
        );
        let probe = work.observations().expect("posting checks");
        assert!(probe.postings_read > 0 && probe.chunks > 0 && probe.polls > 0);
        assert_eq!(probe.body_decodes, 0);
        indexed_samples.push((probe.chunks, probe.polls, probe.synchronizations));
        drop((result, index, query));
        assert_eq!(work.held_bytes(), 0);
    }
    assert_eq!(indexed_samples[0], indexed_samples[1]);
}

/// Validate all coordinates without heap allocation, including noninitial IDs.
fn consecutive(ids: &[u32], next: &mut usize) -> bool {
    if ids.is_empty() {
        return false;
    }
    for id in ids {
        if usize::try_from(*id).expect("row fits") != *next {
            return false;
        }
        *next += 1;
    }
    true
}

/// Charge reader and scratch setup once, then count allocations while decoding actual postings.
#[test]
fn posting_decode_cost() {
    use crate::oracle::fused::test_support::count_thread_allocations;
    let (_, positive) = count_thread_allocations(|| std::hint::black_box(vec![1u8; 128]));
    assert!(positive > 0);
    assert!(consecutive(&[1024, 1025, 1026, 1027], &mut 1024));
    assert!(!consecutive(&[1024, 1025, 1025, 1027], &mut 1024));
    let control = super::observe_diagnostic_operations_for_test(
        super::exercise_diagnostic_operations_for_test,
    );
    assert!(control.updates > 0 && control.locks > 0 && control.clock_reads > 0);
    for rows in [8193, 32769] {
        let batch = custom(&vec![Some("dense"); rows]);
        for enabled in [true, false] {
            let mut work = if enabled {
                TextWork::observed(64 << 20)
            } else {
                TextWork::bounded(64 << 20)
            };
            let query = BatchText::bind(&batch, "detail", Predicate::Token("dense"), &mut work)
                .expect("bind");
            let index = query.build(&mut work).expect("postings");
            let mut reader = index.reader("dense", &mut work).expect("admitted reader");
            let mut total = 0;
            let mut blocks = 0;
            let mut calls = 0;
            let diagnostics = super::observe_diagnostic_operations_for_test(|| {
                let ((), allocations) = count_thread_allocations(|| {
                    while let Some(ids) = reader.next_block().expect("decode") {
                        assert!(consecutive(ids, &mut total));
                        blocks += 1;
                    }
                });
                calls = allocations;
            });
            assert_eq!(total, rows);
            assert!(blocks > 1);
            drop(reader);
            if enabled {
                assert!(diagnostics.updates > 0);
                assert!(work.observations().is_some());
            } else {
                assert_eq!(calls, 0);
                assert_eq!(
                    (
                        diagnostics.updates,
                        diagnostics.locks,
                        diagnostics.clock_reads
                    ),
                    (0, 0, 0)
                );
                assert!(work.observations().is_none());
            }
            drop((index, query));
            assert_eq!(work.held_bytes(), 0);
        }
    }
}
