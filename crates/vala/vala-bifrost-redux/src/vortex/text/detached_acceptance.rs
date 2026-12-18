//! Acceptance tests for detached file-local text posting indexes.
//!
//! Exercises encoding in final row order, independent range reopening without
//! builder state or original body access, exact parity, selective range reads,
//! incompatible-index exact recovery, BM25 scoring from `Lengths`/`Frequencies`,
//! refusal before bytes escape, impossible-position & damaged-range corruption
//! handling, and REQ-012 bounded-work interruption and grant release.

use arrow::array::StringArray;
use arrow::record_batch::RecordBatch;

use crate::oracle::fused::test_support::count_thread_allocation_stats;
use crate::vortex::text::stats::count_scores_for_test;
use crate::vortex::text::{
    ANALYZER_PROFILE, Answer, BatchText, EncodedTextIndex, FieldStats,
    Predicate::{
        self, All, And, Any, Fuzzy, Like, Not, Or, Phrase, Prefix, Proximity, Regex, Token,
    },
    PreparedText, ReopenedTextIndex, SearchError, TextIndexHeader, TextIndexRanges, TextWork,
    WorkUnit, observe_diagnostic_operations_for_test,
};

use super::{charged, custom, interrupt, logs, stopped};

/// Builds a batch containing both null, tokenless, duplicate, and reordered rows
/// across multiple 128-row posting blocks with a short tail and gaps.
fn reordered_block_boundary_batch() -> RecordBatch {
    let mut rows: Vec<Option<&str>> = Vec::with_capacity(300);
    for i in 0..300 {
        let value = match i {
            0 | 129 => Some("PAYMENT_FAILED duplicate row"),
            5 => None,
            6 => Some(""),
            7 => Some("..."),
            10 | 200 => Some("payment"),
            11 | 201 => Some("failed"),
            127 => Some("prefix payment_failed suffix"),
            128 => Some("PAYMENT-FAILED across block boundary"),
            299 => Some("tail PAYMENT/FAILED"),
            _ if i % 2 == 0 => Some("payment settled"),
            _ => Some("unrelated log line"),
        };
        rows.push(value);
    }
    custom(&rows)
}

/// Drops `batch`, `query`, and `encoded` while detaching raw archive bytes,
/// confirming all operation charges return to zero before reopening.
///
/// # Panics
///
/// Panics if binding, exact evaluation, encoding, or grant-release assertions fail.
fn encode_and_detach(batch: RecordBatch, field: &str, field_id: i32) -> (Vec<u8>, Answer) {
    let mut exact_work = TextWork::observed(64 << 20);
    let exact_query = BatchText::bind(
        &batch,
        field,
        Predicate::Phrase("payment failed"),
        &mut exact_work,
    )
    .expect("bind");
    let exact = exact_query.exact(None, &mut exact_work).expect("exact");
    drop(exact_query);

    let mut work = TextWork::observed(64 << 20);
    let query = BatchText::bind(
        &batch,
        field,
        Predicate::Phrase("payment failed"),
        &mut work,
    )
    .expect("bind");
    work.reset_observations();
    let encoded = query.encode_detached(field_id, &mut work).expect("encode");
    charged(&work);
    let bytes = encoded.into_raw_bytes();
    drop(query);
    drop(batch);
    assert_eq!(work.held_bytes(), 0);
    (bytes, exact)
}

/// Verifies find and count on detached immutable ranges across real logs,
/// custom UTF-8 columns, reordered rows, nulls, tokenless rows, duplicates,
/// short tails, gaps, block boundaries, cross-row near misses, selective range
/// reads, zero-allocation block decoding, and incompatible-index exact recovery.
///
/// # Panics
///
/// Panics if any encoding, reopening, parity, or probe assertion fails.
#[test]
fn detached_find_and_count_matches_exact_with_selective_reads() {
    // 1. Real projected OTLP logs + custom batch with decoy column.
    let log_batch = logs(&["PAYMENT_FAILED", "failed payment", "payment", "failed"]);
    let (log_bytes, log_exact) = encode_and_detach(log_batch.clone(), "body_text", 38);

    let mut work = TextWork::observed(64 << 20);
    let log_reopened = ReopenedTextIndex::open_archive(&log_bytes, &mut work).expect("open logs");
    assert_eq!(log_reopened.field_id(), 38);
    assert_eq!(log_reopened.analyzer(), ANALYZER_PROFILE);

    // Term count using ONLY header + dictionary + ids (no frequencies, lengths, positions).
    let log_ranges = TextIndexRanges::from_archive(&log_bytes)
        .expect("ranges")
        .with_frequencies(None)
        .with_lengths(None)
        .with_positions(None);
    let log_count_reader = ReopenedTextIndex::open(log_ranges, &mut work).expect("open count");
    let payment_q =
        PreparedText::prepare(Predicate::Token("payment"), false, &mut work).expect("q");
    work.reset_observations();
    assert_eq!(
        log_count_reader
            .count(&payment_q, &mut work)
            .expect("count"),
        3
    );
    let count_probe = work.observations().expect("count probe");
    assert!(count_probe.dictionary_lookups > 0);
    assert!(count_probe.postings_read > 0);
    assert!(count_probe.range_reads > 0);
    assert_eq!(
        (
            count_probe.body_decodes,
            count_probe.analyzed_rows,
            count_probe.positions_read,
            count_probe.frequency_reads,
            count_probe.length_reads,
            count_probe.scored_candidates,
        ),
        (0, 0, 0, 0, 0, 0)
    );

    // Matching phrase using ONLY header + dictionary + ids + positions (no frequencies/lengths).
    let phrase_ranges = TextIndexRanges::from_archive(&log_bytes)
        .expect("ranges")
        .with_frequencies(None)
        .with_lengths(None);
    let log_phrase_reader = ReopenedTextIndex::open(phrase_ranges, &mut work).expect("open phrase");
    let phrase_q =
        PreparedText::prepare(Predicate::Phrase("payment failed"), false, &mut work).expect("q");
    work.reset_observations();
    let detached_phrase = log_phrase_reader
        .matches(&phrase_q, None, &mut work)
        .expect("phrase matches");
    assert_eq!(
        detached_phrase.truth(),
        &[Some(true), Some(false), Some(false), Some(false)]
    );
    assert_eq!(detached_phrase.matches(), log_exact.matches());
    assert_eq!(detached_phrase.positions(0), &[0, 1]);
    assert_eq!(detached_phrase.source_ranges(0), &[0..7, 8..14]);
    let phrase_probe = work.observations().expect("phrase probe");
    assert!(phrase_probe.positions_read > 0);
    assert!(phrase_probe.postings_read > 0);
    assert!(phrase_probe.dictionary_lookups > 0);
    assert_eq!(
        (
            phrase_probe.body_decodes,
            phrase_probe.frequency_reads,
            phrase_probe.length_reads,
            phrase_probe.scored_candidates,
        ),
        (0, 0, 0, 0)
    );

    // Forced exact evaluation on the same rows produces identical answers with positive body decodes.
    let bound_logs = BatchText::bind(
        &log_batch,
        "body_text",
        Predicate::Phrase("payment failed"),
        &mut work,
    )
    .expect("bind");
    work.reset_observations();
    let forced_exact = bound_logs.exact(None, &mut work).expect("forced exact");
    assert_eq!(forced_exact.matches(), detached_phrase.matches());
    let exact_probe = work.observations().expect("exact probe");
    assert!(exact_probe.body_decodes > 0 && exact_probe.analyzed_rows > 0);
    assert_eq!(
        (
            exact_probe.dictionary_lookups,
            exact_probe.postings_read,
            exact_probe.positions_read,
        ),
        (0, 0, 0)
    );

    // Compatible BatchText::count_detached on projected logs with selective ranges.
    let bound_tok_count =
        BatchText::bind(&log_batch, "body_text", Token("payment"), &mut work).expect("bind tok");
    work.reset_observations();
    let detached_tok_count = bound_tok_count
        .count_detached(38, Some(log_ranges), &mut work)
        .expect("count_detached tok");
    let detached_tok_probe = work.observations().expect("tok count_detached probe");
    assert!(detached_tok_probe.dictionary_lookups > 0);
    assert!(detached_tok_probe.postings_read > 0);
    assert!(detached_tok_probe.range_reads > 0);
    assert_eq!(
        (
            detached_tok_probe.body_decodes,
            detached_tok_probe.analyzed_rows,
            detached_tok_probe.positions_read,
            detached_tok_probe.frequency_reads,
            detached_tok_probe.length_reads,
            detached_tok_probe.scored_candidates,
        ),
        (0, 0, 0, 0, 0, 0)
    );
    work.reset_observations();
    let exact_tok_answer = bound_tok_count.exact(None, &mut work).expect("exact tok");
    let exact_tok_count = exact_tok_answer
        .truth()
        .iter()
        .filter(|truth| **truth == Some(true))
        .count() as u64;
    assert_eq!(detached_tok_count, 3);
    assert_eq!(detached_tok_count, exact_tok_count);
    assert!(work.observations().expect("exact tok probe").body_decodes > 0);

    for (phrase, expected) in [
        ("payment failed", 1u64),
        ("failed payment", 1u64),
        ("payment payment", 0u64),
    ] {
        let bound_phrase_count =
            BatchText::bind(&log_batch, "body_text", Phrase(phrase), &mut work)
                .expect("bind phrase");
        work.reset_observations();
        let detached_count = bound_phrase_count
            .count_detached(38, Some(phrase_ranges), &mut work)
            .expect("count_detached phrase");
        let probe = work.observations().expect("phrase count_detached probe");
        assert!(probe.dictionary_lookups > 0);
        assert!(probe.postings_read > 0);
        assert!(probe.positions_read > 0);
        assert_eq!(
            (
                probe.body_decodes,
                probe.frequency_reads,
                probe.length_reads,
                probe.scored_candidates,
            ),
            (0, 0, 0, 0)
        );
        work.reset_observations();
        let exact_phrase = bound_phrase_count
            .exact(None, &mut work)
            .expect("exact phrase");
        let exact_count = exact_phrase
            .truth()
            .iter()
            .filter(|truth| **truth == Some(true))
            .count() as u64;
        assert_eq!(detached_count, expected);
        assert_eq!(detached_count, exact_count);
        assert!(
            work.observations()
                .expect("exact phrase probe")
                .body_decodes
                > 0
        );
        drop((bound_phrase_count, exact_phrase));
    }

    drop((
        bound_tok_count,
        exact_tok_answer,
        bound_logs,
        forced_exact,
        detached_phrase,
        phrase_q,
        payment_q,
        log_exact,
    ));
    assert_eq!(work.held_bytes(), 0);

    // Empty, all-null, and all-tokenless batches reopen and evaluate cleanly.
    for edge_rows in [
        Vec::<Option<&str>>::new(),
        vec![None, None],
        vec![Some(""), Some("...")],
    ] {
        let edge_batch = custom(&edge_rows);
        let (edge_bytes, edge_exact) = encode_and_detach(edge_batch.clone(), "detail", 4);
        let edge_reopened = ReopenedTextIndex::open_archive(&edge_bytes, &mut work).expect("open");
        let q = PreparedText::prepare(Predicate::Token("payment"), false, &mut work).expect("q");
        let edge_detached = edge_reopened.matches(&q, None, &mut work).expect("matches");
        assert_eq!(edge_detached.matches(), edge_exact.matches());
        assert_eq!(edge_reopened.count(&q, &mut work).expect("count"), 0);
        drop((q, edge_detached, edge_exact));
    }

    // Explicit final-order permutation of rows shifts coordinates identically to exact.
    let unsorted = [
        Some("failed"),
        None,
        Some("PAYMENT_FAILED"),
        Some("payment"),
    ];
    let final_order = [
        unsorted[2],
        unsorted[0],
        unsorted[3],
        unsorted[1],
        unsorted[2],
    ];
    let reordered_batch = custom(&final_order);
    let (reordered_bytes, reordered_exact) =
        encode_and_detach(reordered_batch.clone(), "detail", 6);
    let reordered_reopened =
        ReopenedTextIndex::open_archive(&reordered_bytes, &mut work).expect("reopen reordered");
    let pq =
        PreparedText::prepare(Predicate::Phrase("payment failed"), false, &mut work).expect("pq");
    let reordered_detached = reordered_reopened
        .matches(&pq, None, &mut work)
        .expect("matches");
    assert_eq!(reordered_detached.matches(), reordered_exact.matches());
    assert_eq!(
        reordered_detached.truth(),
        &[Some(true), Some(false), Some(false), None, Some(true)]
    );
    drop((pq, reordered_detached, reordered_exact));
    assert_eq!(work.held_bytes(), 0);

    // 2. Reordered rows, nulls, tokenless, duplicates, short tail, gaps, block-boundary phrase,
    //    and false match across rows.
    let block_batch = reordered_block_boundary_batch();
    let (block_bytes, block_exact) = encode_and_detach(block_batch.clone(), "detail", 7);
    let reopened = ReopenedTextIndex::open_archive(&block_bytes, &mut work).expect("reopen");
    let phrase_q =
        PreparedText::prepare(Predicate::Phrase("payment failed"), false, &mut work).expect("q");
    work.reset_observations();
    let detached = reopened
        .matches(&phrase_q, None, &mut work)
        .expect("matches");
    assert_eq!(detached.matches(), block_exact.matches());
    assert_eq!(detached.truth()[5], None);
    assert_eq!(detached.truth()[6], Some(false));
    assert_eq!(detached.truth()[7], Some(false));
    assert_eq!(detached.truth()[10], Some(false));
    assert_eq!(detached.truth()[11], Some(false));
    assert_eq!(detached.truth()[200], Some(false));
    assert_eq!(detached.truth()[201], Some(false));
    assert_eq!(detached.truth()[0], Some(true));
    assert_eq!(detached.truth()[127], Some(true));
    assert_eq!(detached.truth()[128], Some(true));
    assert_eq!(detached.truth()[129], Some(true));
    assert_eq!(detached.truth()[299], Some(true));
    assert_eq!(detached.positions(128), &[0, 1]);
    assert_eq!(detached.source_ranges(128), &[0..7, 8..14]);
    let p_probe = work.observations().expect("block phrase probe");
    assert!(p_probe.positions_read > 0);
    assert_eq!(
        (
            p_probe.body_decodes,
            p_probe.frequency_reads,
            p_probe.length_reads,
        ),
        (0, 0, 0)
    );

    // Count on "payment" across 300 rows (spans 2+ blocks with short tail and gaps).
    let count_ranges = TextIndexRanges::from_archive(&block_bytes)
        .expect("ranges")
        .with_frequencies(None)
        .with_lengths(None)
        .with_positions(None);
    let count_reader = ReopenedTextIndex::open(count_ranges, &mut work).expect("count reader");
    let tok_q = PreparedText::prepare(Predicate::Token("payment"), false, &mut work).expect("tok");
    work.reset_observations();
    let expected_payment_count = block_batch
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("string col")
        .iter()
        .filter(|v| v.is_some_and(|s| s.to_ascii_lowercase().contains("payment")))
        .count() as u64;
    assert_eq!(
        count_reader.count(&tok_q, &mut work).expect("count"),
        expected_payment_count
    );
    let tok_probe = work.observations().expect("tok probe");
    assert!(tok_probe.postings_read > 128);
    assert_eq!(
        (
            tok_probe.positions_read,
            tok_probe.frequency_reads,
            tok_probe.length_reads,
            tok_probe.body_decodes,
        ),
        (0, 0, 0, 0)
    );
    drop((detached, block_exact, phrase_q, tok_q));
    assert_eq!(work.held_bytes(), 0);

    // 3. E1 predicate matrix parity: case expansion, accents, long tokens, wildcard, fuzzy, Boolean.
    let expansion_batch = custom(&[
        Some("Straße_PAY-MENT/01.02"),
        Some("STRASSE pay ment 01 02"),
        None,
        Some("..."),
        Some("cafe\u{301} I İ can’t connected éx ac kxnnection"),
    ]);
    let (exp_bytes, _) = encode_and_detach(expansion_batch.clone(), "detail", 9);
    let exp_reopened = ReopenedTextIndex::open_archive(&exp_bytes, &mut work).expect("exp");
    for predicate in [
        Phrase("strasse pay ment 01 02"),
        Token("café"),
        Token("i"),
        Token("İ"),
        Token("can't"),
        Prefix("conn"),
        Like("%nnec%"),
        Like("_x"),
        Regex("c.nnect.*"),
        Fuzzy("ab", 1),
        Fuzzy("connection", 2),
        All(&["strasse", "01", "02"]),
        Any(&["strasse", "STRASSE", "01"], 2),
        Proximity("strasse ment", 2, 2),
        And(
            Box::new(Token("strasse")),
            Box::new(Not(Box::new(Token("missing")))),
        ),
        Or(Box::new(Token("café")), Box::new(Token("02"))),
    ] {
        let bound = BatchText::bind(&expansion_batch, "detail", predicate.clone(), &mut work)
            .expect("bind");
        let exact = bound.exact(None, &mut work).expect("exact");
        let prep = PreparedText::prepare(predicate, false, &mut work).expect("prep");
        work.reset_observations();
        let indexed = exp_reopened
            .matches(&prep, None, &mut work)
            .expect("matches");
        assert_eq!(indexed.matches(), exact.matches());
        let probe = work.observations().expect("probe");
        assert_eq!(probe.body_decodes, 0);
        drop((bound, exact, prep, indexed));
    }

    // Long token (> 64 KiB) parity.
    let long = "x".repeat(70_000);
    let long_batch = custom(&[Some(&long), Some(&long[..65_536]), None]);
    let long_encoded =
        EncodedTextIndex::encode(&long_batch, "detail", 11, &mut work).expect("encode long");
    let long_bytes = long_encoded.into_raw_bytes();
    let long_reopened = ReopenedTextIndex::open_archive(&long_bytes, &mut work).expect("reopen");
    let long_q = PreparedText::prepare(Token(&long), false, &mut work).expect("long q");
    let long_bound = BatchText::bind(&long_batch, "detail", Token(&long), &mut work).expect("bind");
    let long_exact = long_bound.exact(None, &mut work).expect("exact");
    let long_idx = long_reopened
        .matches(&long_q, None, &mut work)
        .expect("matches");
    assert_eq!(long_idx.matches(), long_exact.matches());
    assert_eq!(long_idx.truth(), &[Some(true), Some(false), None]);
    drop((long_bound, long_exact, long_q, long_idx));
    assert_eq!(work.held_bytes(), 0);

    // 4. DetachedPostingReader::next_block zero-allocation & zero-diagnostic control.
    let dense = custom(&vec![Some("dense"); 8_320]);
    let dense_bytes = EncodedTextIndex::encode(&dense, "detail", 12, &mut work)
        .expect("dense")
        .into_raw_bytes();
    for enabled in [true, false] {
        let mut w = if enabled {
            TextWork::observed(64 << 20)
        } else {
            TextWork::bounded(64 << 20)
        };
        let reader_ranges = TextIndexRanges::from_archive(&dense_bytes)
            .expect("ranges")
            .with_frequencies(None)
            .with_lengths(None)
            .with_positions(None);
        let reopened_dense = ReopenedTextIndex::open(reader_ranges, &mut w).expect("open");
        let mut reader = reopened_dense
            .posting_reader("dense", &mut w)
            .expect("posting reader");
        let mut next_row = 0u32;
        let mut blocks = 0usize;
        let mut allocs = 0usize;
        let diag = observe_diagnostic_operations_for_test(|| {
            let ((), stats) = count_thread_allocation_stats(|| {
                while let Some(ids) = reader.next_block().expect("next block") {
                    assert!(!ids.is_empty());
                    for &id in ids {
                        assert_eq!(id, next_row);
                        next_row += 1;
                    }
                    blocks += 1;
                }
            });
            allocs = stats.total_calls();
        });
        assert_eq!(next_row, 8_320);
        assert!(blocks > 1);
        drop(reader);
        assert_eq!(w.held_bytes(), 0);
        if enabled {
            assert!(diag.updates > 0);
        } else {
            assert_eq!(allocs, 0);
            assert_eq!((diag.updates, diag.locks, diag.clock_reads), (0, 0, 0));
        }
    }

    // 5. Intact postings for incompatible field ID or analyzer revision lacking a known match ->
    //    exact evaluation runs and recovers identical coordinates as the exact control.
    let canonical = custom(&[Some("PAYMENT_FAILED"), Some("healthy")]);
    let unrelated = custom(&[Some("healthy"), Some("healthy")]);
    let wrong_field_bytes = EncodedTextIndex::encode(&unrelated, "detail", 99, &mut work)
        .expect("wrong field")
        .into_raw_bytes();
    let wrong_analyzer_bytes = EncodedTextIndex::encode_with_analyzer_for_test(
        &unrelated,
        "detail",
        7,
        "wyrd-text-0/legacy",
        &mut work,
    )
    .expect("wrong analyzer")
    .into_raw_bytes();

    let bound_canon = BatchText::bind(
        &canonical,
        "detail",
        Predicate::Phrase("payment failed"),
        &mut work,
    )
    .expect("bind");
    let exact_ctrl = bound_canon.exact(None, &mut work).expect("exact ctrl");

    for bad_bytes in [&wrong_field_bytes, &wrong_analyzer_bytes] {
        let ranges = TextIndexRanges::from_archive(bad_bytes).expect("intact ranges");
        work.reset_observations();
        let recovered = bound_canon
            .evaluate_detached(7, Some(ranges), None, true, &mut work)
            .expect("exact recovery");
        assert_eq!(recovered.matches(), exact_ctrl.matches());
        assert_eq!(recovered.truth(), &[Some(true), Some(false)]);
        assert_eq!(recovered.positions(0), &[0, 1]);
        assert_eq!(recovered.source_ranges(0), &[0..7, 8..14]);
        let probe = work.observations().expect("recovery probe");
        assert!(probe.body_decodes > 0 && probe.analyzed_rows > 0);
        assert_eq!((probe.postings_read, probe.positions_read), (0, 0));

        work.reset_observations();
        let count = bound_canon
            .count_detached(7, Some(ranges), &mut work)
            .expect("count recovery");
        assert_eq!(count, 1);
        let c_probe = work.observations().expect("count recovery probe");
        assert!(c_probe.body_decodes > 0);
        assert_eq!((c_probe.postings_read, c_probe.positions_read), (0, 0));
    }
    drop((bound_canon, exact_ctrl));
    assert_eq!(work.held_bytes(), 0);
}

/// Verifies BM25 scoring from `Lengths` and `Frequencies` ranges, unrounded
/// exact parity and rarity sensitivity, zero scoring on filters, refusal before
/// bytes escape, impossible consumed position in a readable `Positions` range,
/// separately damaged required ranges, and REQ-012 bounded-work interruption
/// and cleanup.
///
/// # Panics
///
/// Panics if any scoring, corruption, bounded-work, or grant-release check fails.
#[test]
fn detached_scoring_corruption_and_bounded_work_recovery() {
    // 1. Scoring reads Frequencies + Lengths without Positions (for non-phrase) and matches E1.
    let batch = custom(&[Some("a c"), Some("b c"), Some("d d"), None]);
    let mut work = TextWork::observed(32 << 20);
    let encoded_bytes = EncodedTextIndex::encode(&batch, "detail", 5, &mut work)
        .expect("encode")
        .into_raw_bytes();
    let no_pos_ranges = TextIndexRanges::from_archive(&encoded_bytes)
        .expect("ranges")
        .with_positions(None);
    let reopened_scored =
        ReopenedTextIndex::open(no_pos_ranges, &mut work).expect("open without positions");

    let expr = Or(
        Box::new(And(Box::new(Token("a")), Box::new(Token("b")))),
        Box::new(Token("c")),
    );
    let bound = BatchText::bind(&batch, "detail", expr.clone(), &mut work).expect("bind");
    let query = PreparedText::prepare(expr, true, &mut work).expect("prepare");

    for (n, expected_score) in [(3_u64, 1.6_f64.ln()), (9_u64, 4.0_f64.ln())] {
        let stats = FieldStats::try_new(n, n * 2, &[("a", 1), ("b", 1), ("c", 2)]).expect("stats");
        let exact = bound.exact(Some(&stats), &mut work).expect("exact");
        work.reset_observations();
        let mut detached = None;
        let score_calls = count_scores_for_test(|| {
            detached = Some(
                reopened_scored
                    .score(&query, &stats, &mut work)
                    .expect("detached score"),
            );
        });
        let detached = detached.expect("ran");
        let probe = work.observations().expect("scored probe");
        assert!(score_calls > 0);
        assert!(probe.frequency_reads > 0);
        assert!(probe.length_reads > 0);
        assert!(probe.scored_candidates > 0);
        assert_eq!((probe.positions_read, probe.body_decodes), (0, 0));
        assert_eq!(detached.truth(), exact.truth());
        let d_scores = detached.scores().expect("d scores");
        let e_scores = exact.scores().expect("e scores");
        assert_eq!(d_scores.len(), e_scores.len());
        for (a, b) in d_scores.iter().zip(e_scores) {
            match (a, b) {
                (Some(da), Some(eb)) => {
                    assert!((da - eb).abs() < 1e-12);
                    assert!((da - expected_score).abs() < 1e-12);
                }
                (None, None) => {}
                _ => panic!("score mismatch: {a:?} vs {b:?}"),
            }
        }
    }

    // Filter-only execution on the same bytes performs zero scoring and zero length/frequency reads.
    let filter_ranges = TextIndexRanges::from_archive(&encoded_bytes)
        .expect("ranges")
        .with_frequencies(None)
        .with_lengths(None)
        .with_positions(None);
    let reopened_filter = ReopenedTextIndex::open(filter_ranges, &mut work).expect("open filter");
    work.reset_observations();
    let mut filtered = None;
    let filter_score_calls = count_scores_for_test(|| {
        filtered = Some(
            reopened_filter
                .filter(&query, &mut work)
                .expect("detached filter"),
        );
    });
    let filtered = filtered.expect("ran");
    assert!(filtered.scores().is_none());
    assert_eq!(
        filtered.truth(),
        &[Some(true), Some(true), Some(false), None]
    );
    let f_probe = work.observations().expect("filter probe");
    assert_eq!(filter_score_calls, 0);
    assert_eq!(
        (
            f_probe.scored_candidates,
            f_probe.length_reads,
            f_probe.frequency_reads,
            f_probe.positions_read,
            f_probe.body_decodes,
        ),
        (0, 0, 0, 0, 0)
    );

    // Empty-sum scoring (`a OR NOT b`) and strongest-expansion tie-breaking (`Prefix("a") OR Token("aa")`).
    let varied = logs(&["ab aa", "aa aa ab x", "ab", "x"]);
    let varied_bytes = EncodedTextIndex::encode(&varied, "body_text", 38, &mut work)
        .expect("varied")
        .into_raw_bytes();
    let varied_reopened = ReopenedTextIndex::open_archive(&varied_bytes, &mut work).expect("open");
    let varied_stats = FieldStats::try_new(4, 8, &[("aa", 2), ("ab", 3), ("x", 2)]).expect("stats");
    for pred in [
        Or(Box::new(Prefix("a")), Box::new(Token("aa"))),
        Or(Box::new(Token("aa")), Box::new(Not(Box::new(Token("x"))))),
    ] {
        let b = BatchText::bind(&varied, "body_text", pred.clone(), &mut work).expect("bind");
        let ex = b.exact(Some(&varied_stats), &mut work).expect("exact");
        let pq = PreparedText::prepare(pred, true, &mut work).expect("pq");
        let sc = varied_reopened
            .score(&pq, &varied_stats, &mut work)
            .expect("score");
        assert_eq!(sc.truth(), ex.truth());
        for (a, b) in sc
            .scores()
            .expect("sc")
            .iter()
            .zip(ex.scores().expect("ex"))
        {
            match (a, b) {
                (Some(sa), Some(sb)) => assert!((sa - sb).abs() < 1e-12),
                (None, None) => {}
                _ => panic!("score mismatch"),
            }
        }
        drop((b, ex, pq, sc));
    }

    // Scored phrase reads Positions + Frequencies + Lengths and matches E1 exact.
    let phrase_batch = custom(&[Some("Straße_PAY-MENT/01.02"), Some("other")]);
    let phrase_bytes = EncodedTextIndex::encode(&phrase_batch, "detail", 1, &mut work)
        .expect("encode phrase")
        .into_raw_bytes();
    let phrase_stats = FieldStats::try_new(2, 6, &[("strasse", 1), ("pay", 1)]).expect("stats");
    let phrase_bound = BatchText::bind(
        &phrase_batch,
        "detail",
        Predicate::Phrase("strasse pay"),
        &mut work,
    )
    .expect("bind");
    let phrase_exact = phrase_bound
        .exact(Some(&phrase_stats), &mut work)
        .expect("exact");
    let phrase_reopened = ReopenedTextIndex::open_archive(&phrase_bytes, &mut work).expect("open");
    let phrase_q =
        PreparedText::prepare(Predicate::Phrase("strasse pay"), true, &mut work).expect("pq");
    work.reset_observations();
    let phrase_scored = phrase_reopened
        .matches(&phrase_q, Some(&phrase_stats), &mut work)
        .expect("scored phrase");
    assert_eq!(phrase_scored.matches(), phrase_exact.matches());
    for (a, b) in phrase_scored
        .scores()
        .expect("sc")
        .iter()
        .zip(phrase_exact.scores().expect("ex"))
    {
        match (a, b) {
            (Some(sa), Some(sb)) => assert!((sa - sb).abs() < 1e-12),
            (None, None) => {}
            _ => panic!("score mismatch"),
        }
    }
    let sp = work.observations().expect("scored phrase probe");
    assert!(sp.positions_read > 0 && sp.frequency_reads > 0 && sp.length_reads > 0);
    assert_eq!(sp.body_decodes, 0);

    drop((
        bound,
        query,
        filtered,
        phrase_bound,
        phrase_exact,
        phrase_q,
        phrase_scored,
    ));
    assert_eq!(work.held_bytes(), 0);

    // 2. Refuse scratch and finalization before bytes escape; verify no partial coverage.
    let mut zero_work = TextWork::observed(0);
    assert!(matches!(
        EncodedTextIndex::encode(&batch, "detail", 5, &mut zero_work),
        Err(SearchError::Resource { .. })
    ));
    let zero_probe = zero_work.observations().expect("zero probe");
    assert!(zero_probe.refusals > 0);
    assert_eq!((zero_probe.output_refusals, zero_probe.growths), (0, 0));
    assert_eq!(zero_work.held_bytes(), 0);

    let mut out_refuse_work = TextWork::observed(32 << 20);
    out_refuse_work.refuse_next_output_reservation_for_test();
    assert!(matches!(
        EncodedTextIndex::encode(&batch, "detail", 5, &mut out_refuse_work),
        Err(SearchError::Resource { .. })
    ));
    let out_probe = out_refuse_work.observations().expect("out probe");
    assert!(out_probe.output_refusals > 0);
    assert_eq!(
        (out_probe.refused_growths, out_probe.unadmitted_growths),
        (0, 0)
    );
    assert_eq!(out_refuse_work.held_bytes(), 0);

    // Tight grant 1 byte below peak required for encode succeeds at peak and fails at peak - 1.
    let mut measure_work = TextWork::observed(32 << 20);
    let ok_encoded = EncodedTextIndex::encode(&batch, "detail", 5, &mut measure_work).expect("ok");
    let peak = measure_work.observations().expect("peak").peak_bytes;
    drop(ok_encoded);
    assert_eq!(measure_work.held_bytes(), 0);
    let mut short_work = TextWork::observed(peak - 1);
    assert!(matches!(
        EncodedTextIndex::encode(&batch, "detail", 5, &mut short_work),
        Err(SearchError::Resource { .. })
    ));
    assert_eq!(short_work.held_bytes(), 0);

    // Non-complete coverage byte in header must be rejected as corrupt.
    let mut partial_header = encoded_bytes.clone();
    partial_header[12] = 0;
    assert!(matches!(
        TextIndexHeader::parse(&partial_header),
        Err(SearchError::Corrupt { .. })
    ));

    // 3. Impossible consumed position in readable Positions range of a positive phrase.
    let pos_batch = custom(&[
        Some("Straße_PAY-MENT/01.02"),
        Some("STRASSE pay ment 01 02"),
        None,
        Some("..."),
    ]);
    let pos_encoded =
        EncodedTextIndex::encode(&pos_batch, "detail", 7, &mut work).expect("encode pos_batch");
    let max_len = pos_encoded.header().expect("hdr").max_doc_length();

    for impossible_pos in [u32::MAX, max_len] {
        let corrupted = pos_encoded.with_impossible_position_for_test(0, 0, impossible_pos);
        // Enclosing Positions range remains structurally openable; phrase read fails with Corrupt.
        let reopened_bad =
            ReopenedTextIndex::open_archive(&corrupted, &mut work).expect("archive still readable");
        let phrase_q = PreparedText::prepare(
            Predicate::Phrase("strasse pay ment 01 02"),
            false,
            &mut work,
        )
        .expect("q");
        assert!(matches!(
            reopened_bad.matches(&phrase_q, None, &mut work),
            Err(SearchError::Corrupt { .. })
        ));
        assert!(matches!(
            reopened_bad.count(&phrase_q, &mut work),
            Err(SearchError::Corrupt { .. })
        ));

        // Even with canonical fallback available, corruption NEVER falls back.
        let bound_pos = BatchText::bind(
            &pos_batch,
            "detail",
            Predicate::Phrase("strasse pay ment 01 02"),
            &mut work,
        )
        .expect("bind");
        let bad_ranges = TextIndexRanges::from_archive(&corrupted).expect("readable ranges");
        assert!(matches!(
            bound_pos.evaluate_detached(7, Some(bad_ranges), None, true, &mut work),
            Err(SearchError::Corrupt { .. })
        ));

        // Positive control: a non-phrase term count with positions omitted still succeeds.
        let tok_q = PreparedText::prepare(Predicate::Token("01"), false, &mut work).expect("tok");
        let no_pos = bad_ranges.with_positions(None);
        let ok_reopen = ReopenedTextIndex::open(no_pos, &mut work).expect("open");
        assert_eq!(ok_reopen.count(&tok_q, &mut work).expect("tok count"), 2);
        drop((phrase_q, bound_pos, tok_q));
    }
    drop(pos_encoded);
    assert_eq!(work.held_bytes(), 0);

    // 4. Separately damage each required range and verify Corrupt + full release + no fallback.
    let base_ranges = TextIndexRanges::from_archive(&encoded_bytes).expect("base ranges");
    let tok_q = PreparedText::prepare(Predicate::Token("c"), true, &mut work).expect("tok q");
    let stats_c = FieldStats::try_new(3, 6, &[("c", 2)]).expect("stats");
    let bound_c =
        BatchText::bind(&batch, "detail", Predicate::Token("c"), &mut work).expect("bind");

    let trunc_ids = &base_ranges.ids[..base_ranges.ids.len().saturating_sub(1)];
    assert!(matches!(
        ReopenedTextIndex::open(base_ranges.with_ids(trunc_ids), &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    let trunc_dict = &base_ranges.dictionary[..base_ranges.dictionary.len().saturating_sub(1)];
    assert!(matches!(
        ReopenedTextIndex::open(base_ranges.with_dictionary(trunc_dict), &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    let trunc_nulls = &base_ranges.nulls.expect("nulls")[..0];
    assert!(matches!(
        ReopenedTextIndex::open(base_ranges.with_nulls(Some(trunc_nulls)), &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    let trunc_pos = &base_ranges.positions.expect("pos")[..1];
    let bad_pos_ranges = base_ranges.with_positions(Some(trunc_pos));
    let reopened_bad_pos = ReopenedTextIndex::open(bad_pos_ranges, &mut work).expect("open");
    assert!(matches!(
        reopened_bad_pos.matches(&tok_q, None, &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    let trunc_len = &base_ranges.lengths.expect("len")[..1];
    let reopened_bad_len =
        ReopenedTextIndex::open(base_ranges.with_lengths(Some(trunc_len)), &mut work)
            .expect("open");
    assert!(matches!(
        reopened_bad_len.score(&tok_q, &stats_c, &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    let trunc_freq = &base_ranges.frequencies.expect("freq")[..1];
    let bad_freq_ranges = base_ranges.with_frequencies(Some(trunc_freq));
    let reopened_bad_freq = ReopenedTextIndex::open(bad_freq_ranges, &mut work).expect("open");
    assert!(matches!(
        reopened_bad_freq.score(&tok_q, &stats_c, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    assert!(matches!(
        bound_c.evaluate_detached(5, Some(bad_freq_ranges), Some(&stats_c), false, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    drop((tok_q, bound_c));
    assert_eq!(work.held_bytes(), 0);

    // 5. REQ-012 cancellation & deadline during long input (>64 KiB) and dense postings (>8,192).
    let long = "x".repeat(140_000);
    let long_batch = custom(&[Some(&long)]);
    let tokens: Vec<_> = (0..10_000).map(|i| format!("dense t{i}")).collect();
    let dense_vals: Vec<_> = tokens.iter().map(|s| Some(s.as_str())).collect();
    let dense_batch = custom(&dense_vals);
    let dense_bytes = EncodedTextIndex::encode(&dense_batch, "detail", 1, &mut work)
        .expect("dense encode")
        .into_raw_bytes();
    let dense_stats =
        FieldStats::try_new(10_000, 20_000, &[("dense", 10_000)]).expect("dense stats");

    for deadline in [false, true] {
        // Long input (> 64 KiB) during detached encoding.
        let mut w = TextWork::observed(64 << 20);
        interrupt(&mut w, WorkUnit::InputBytes, deadline);
        stopped(
            EncodedTextIndex::encode(&long_batch, "detail", 1, &mut w),
            &w,
            0,
            WorkUnit::InputBytes,
            65_536,
            deadline,
        );

        // Dense posting traversal (> 8,192 postings) on ReopenedTextIndex::count & DetachedPostingReader.
        let mut w = TextWork::observed(64 << 20);
        let reopened_dense = ReopenedTextIndex::open_archive(&dense_bytes, &mut w).expect("open");
        let dense_q = PreparedText::prepare(Token("dense"), false, &mut w).expect("q");
        let before = w.held_bytes();
        interrupt(&mut w, WorkUnit::Postings, deadline);
        stopped(
            reopened_dense.count(&dense_q, &mut w),
            &w,
            before,
            WorkUnit::Postings,
            8_192,
            deadline,
        );
        drop(dense_q);
        assert_eq!(w.held_bytes(), 0);

        let mut w = TextWork::observed(64 << 20);
        let reopened_dense = ReopenedTextIndex::open_archive(&dense_bytes, &mut w).expect("open");
        interrupt(&mut w, WorkUnit::Postings, deadline);
        let mut reader = reopened_dense
            .posting_reader("dense", &mut w)
            .expect("reader");
        let mut err = None;
        while let Some(block) = match reader.next_block() {
            Ok(b) => b,
            Err(e) => {
                err = Some(e);
                None
            }
        } {
            assert!(!block.is_empty());
        }
        drop(reader);
        stopped(
            err.map_or(Ok(()), Err),
            &w,
            0,
            WorkUnit::Postings,
            8_192,
            deadline,
        );

        // Terms expansion (> 1,024 terms) and Candidates scoring (> 1,024 candidates).
        for (unit, limit, pred, stats_opt) in [
            (WorkUnit::Terms, 1_024, Prefix("t"), None),
            (
                WorkUnit::Candidates,
                1_024,
                Token("dense"),
                Some(&dense_stats),
            ),
        ] {
            let mut w = TextWork::observed(64 << 20);
            let reopened_dense =
                ReopenedTextIndex::open_archive(&dense_bytes, &mut w).expect("open");
            let q = PreparedText::prepare(pred, stats_opt.is_some(), &mut w).expect("q");
            let before = w.held_bytes();
            interrupt(&mut w, unit, deadline);
            let res = match stats_opt {
                Some(s) => reopened_dense.score(&q, s, &mut w),
                None => reopened_dense.filter(&q, &mut w),
            };
            stopped(res, &w, before, unit, limit, deadline);
            drop(q);
            assert_eq!(w.held_bytes(), 0);
        }
    }

    // Subsequent work succeeds cleanly after cancellation/refusal.
    let mut recovery_work = TextWork::observed(64 << 20);
    let reopened_dense =
        ReopenedTextIndex::open_archive(&dense_bytes, &mut recovery_work).expect("open");
    let ok_q = PreparedText::prepare(Token("dense"), true, &mut recovery_work).expect("q");
    assert_eq!(
        reopened_dense
            .count(&ok_q, &mut recovery_work)
            .expect("count"),
        10_000
    );
    let ok_scored = reopened_dense
        .score(&ok_q, &dense_stats, &mut recovery_work)
        .expect("scored");
    assert_eq!(ok_scored.truth().len(), 10_000);
    drop((ok_q, ok_scored));
    assert_eq!(recovery_work.held_bytes(), 0);
}
