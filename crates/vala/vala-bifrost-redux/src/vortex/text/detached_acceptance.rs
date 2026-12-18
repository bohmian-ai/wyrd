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
    PreparedText, ReopenedTextIndex, SearchError, SparseMatches, SparseSlotMatch, TextIndexHeader,
    TextIndexRanges, TextSection, TextWork, WorkUnit, observe_diagnostic_operations_for_test,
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

/// Verifies O(1) `ReopenedTextIndex::open`, sparse slot-evaluation work
/// proportional to matching postings rather than `row_count`, zero posting/position
/// reads for missing terms, lazy `doc_len` reads, and full `Predicate` parity
/// against both dense `ReopenedTextIndex` and `BatchText::exact`.
///
/// # Panics
///
/// Panics if `open` work scales with `row_count`, sparse evaluation scans dense
/// rows, missing terms decode postings, or any predicate disagrees with exact.
#[test]
fn detached_open_and_sparse_evaluation_complexity_controls() {
    let build_archive = |rows: usize, second_match: usize| -> (RecordBatch, Vec<u8>) {
        let texts: Vec<String> = (0..rows)
            .map(|row| {
                if row == 17 || row == second_match {
                    format!("filler{row} raretok rarefirst raresecond")
                } else if row == 18 {
                    format!("filler{row} rarefirst only")
                } else if row == second_match + 1 {
                    format!("filler{row} raresecond only")
                } else {
                    format!("filler{row} commona commonb")
                }
            })
            .collect();
        let opt_refs: Vec<Option<&str>> = texts.iter().map(|s| Some(s.as_str())).collect();
        let batch = custom(&opt_refs);
        let mut w = TextWork::bounded(64 << 20);
        let encoded = EncodedTextIndex::encode(&batch, "detail", 21, &mut w).expect("encode");
        let bytes = encoded.into_raw_bytes();
        assert_eq!(w.held_bytes(), 0);
        (batch, bytes)
    };

    let (small_batch, small_bytes) = build_archive(64, 53);
    let (large_batch, large_bytes) = build_archive(4_096, 3_901);

    // 1. ReopenedTextIndex::open() performs strictly O(1) work, zero heap allocations,
    //    and constant range reads as row_count grows 64x (64 -> 4,096).
    let mut open_stats = Vec::new();
    for bytes in [&small_bytes, &large_bytes] {
        let ranges = TextIndexRanges::from_archive(bytes).expect("ranges");
        let mut w = TextWork::observed(64 << 20);
        let (reopened, allocs) =
            count_thread_allocation_stats(|| ReopenedTextIndex::open(ranges, &mut w));
        let reopened = reopened.expect("open");
        let probe = w.observations().expect("open probe");
        assert_eq!(allocs.total_calls(), 0);
        assert_eq!(
            (
                probe.postings_read,
                probe.positions_read,
                probe.length_reads,
                probe.frequency_reads,
                probe.body_decodes,
                probe.dictionary_lookups,
                w.held_bytes(),
            ),
            (0, 0, 0, 0, 0, 0, 0)
        );
        open_stats.push((reopened.row_count(), probe.range_reads, probe.peak_bytes));
    }
    assert_eq!(open_stats[0].0, 64);
    assert_eq!(open_stats[1].0, 4_096);
    assert_eq!(open_stats[0].1, open_stats[1].1);
    assert_eq!(open_stats[0].2, open_stats[1].2);
    eprintln!(
        "complexity_open_o1: rows_64(range_reads={}, peak_bytes={}), rows_4096(range_reads={}, peak_bytes={})",
        open_stats[0].1, open_stats[0].2, open_stats[1].1, open_stats[1].2
    );

    // 2. Missing term performs zero posting/position/length/frequency reads and returns empty.
    let mut work = TextWork::observed(64 << 20);
    let large_reopened = ReopenedTextIndex::open_archive(&large_bytes, &mut work).expect("open");
    let absent_q = PreparedText::prepare(Token("absentterm"), true, &mut work).expect("q");
    let large_stats = FieldStats::try_new(
        4_096,
        4_096 * 4,
        &[
            ("raretok", 2),
            ("rarefirst", 3),
            ("raresecond", 3),
            ("commona", 4_092),
        ],
    )
    .expect("stats");

    for (stats_opt, need_evidence) in [(None, false), (Some(&large_stats), true)] {
        work.reset_observations();
        let mut out = None;
        let score_calls = count_scores_for_test(|| {
            out = Some(
                large_reopened
                    .evaluate_sparse(&absent_q, stats_opt, need_evidence, &mut work, |_, _| {
                        Ok(true)
                    })
                    .expect("sparse missing"),
            );
        });
        let out = out.expect("ran");
        assert!(out.is_empty());
        let p = work.observations().expect("missing probe");
        assert_eq!(score_calls, 0);
        assert_eq!(
            (
                p.postings_read,
                p.positions_read,
                p.length_reads,
                p.frequency_reads,
                p.body_decodes,
                p.scored_candidates,
            ),
            (0, 0, 0, 0, 0, 0)
        );
        drop(out);
    }
    drop(absent_q);
    assert_eq!(work.held_bytes(), 0);

    // 3. Rare term and phrase (2 matches in 64 vs 4,096 rows):
    //    - touches only matching posting/position blocks (0 dense scan, 0 body decodes)
    //    - peak scratch+output stays constant across 64 vs 4,096 rows
    //    - unrounded scores match dense ReopenedTextIndex and E1 exact bit-for-bit.
    let small_reopened = ReopenedTextIndex::open_archive(&small_bytes, &mut work).expect("open");
    let small_stats = FieldStats::try_new(
        64,
        64 * 4,
        &[("raretok", 2), ("rarefirst", 3), ("raresecond", 3)],
    )
    .expect("small stats");

    for (pred, scored, need_evidence, expected_pos_reads) in [
        (Token("raretok"), false, false, 0usize),
        (Phrase("rarefirst raresecond"), false, true, 4usize),
        (Token("raretok"), true, true, 2usize),
        (Phrase("rarefirst raresecond"), true, true, 4usize),
    ] {
        let mut peaks = Vec::new();
        for (batch, reopened, stats, second_slot) in [
            (&small_batch, &small_reopened, &small_stats, 53u32),
            (&large_batch, &large_reopened, &large_stats, 3_901u32),
        ] {
            let stats_opt = scored.then_some(stats);
            let prep = PreparedText::prepare(pred.clone(), scored, &mut work).expect("prep");
            let bound = BatchText::bind(batch, "detail", pred.clone(), &mut work).expect("bind");
            let exact = bound.exact(stats_opt, &mut work).expect("exact");
            let dense = reopened
                .matches(&prep, stats_opt, &mut work)
                .expect("dense matches");

            let mut sparse_work = TextWork::observed(64 << 20);
            let sparse_prep =
                PreparedText::prepare(pred.clone(), scored, &mut sparse_work).expect("prep");
            let sparse: SparseMatches = reopened
                .evaluate_sparse(
                    &sparse_prep,
                    stats_opt,
                    need_evidence,
                    &mut sparse_work,
                    |_, _| Ok(true),
                )
                .expect("sparse");
            let p = sparse_work.observations().expect("sparse probe");
            peaks.push(p.peak_bytes);

            assert_eq!(p.body_decodes, 0);
            assert_eq!(p.analyzed_rows, 0);
            assert_eq!(p.positions_read, expected_pos_reads);
            let hits: &[SparseSlotMatch] = sparse.as_slice();
            assert_eq!(hits.len(), 2);
            assert_eq!(hits[0].slot, 17);
            assert_eq!(hits[1].slot, second_slot);
            if scored {
                assert_eq!(p.scored_candidates, 2);
                assert_eq!(p.length_reads, 2);
            } else {
                assert_eq!(
                    (p.scored_candidates, p.length_reads, p.frequency_reads),
                    (0, 0, 0)
                );
            }
            for hit in hits {
                let row = hit.slot as usize;
                let expected_range = need_evidence
                    .then(|| exact.source_ranges(row).first().cloned())
                    .flatten();
                assert_eq!(hit.first_range, expected_range);
                let exact_score = exact.scores().and_then(|s| s[row]);
                let dense_score = dense.scores().and_then(|s| s[row]);
                assert_eq!(
                    hit.score.map(f64::to_bits),
                    exact_score.map(f64::to_bits),
                    "exact score bit parity failed on row {row}"
                );
                assert_eq!(
                    hit.score.map(f64::to_bits),
                    dense_score.map(f64::to_bits),
                    "dense score bit parity failed on row {row}"
                );
            }
            drop((sparse, sparse_prep));
            assert_eq!(sparse_work.held_bytes(), 0);
            drop((prep, bound, exact, dense));
        }
        assert_eq!(
            peaks[0], peaks[1],
            "sparse peak bytes grew with row_count for {pred:?}: {peaks:?}"
        );
        eprintln!(
            "complexity_sparse_2_of_n: pred={pred:?}, scored={scored}, need_evidence={need_evidence}, pos_reads={expected_pos_reads}, peak_64={}, peak_4096={}",
            peaks[0], peaks[1]
        );
    }
    assert_eq!(work.held_bytes(), 0);

    // 4. All supported Predicate kinds (including Wildcard/Fuzzy/All/Any/And/Or/Not)
    //    and lazy doc_len() agree with exact evaluation on mixed batches with nulls.
    let mixed = custom(&[
        Some("alpha beta"),
        None,
        Some(""),
        Some("alpha gamma delta"),
        Some("connected beta"),
        Some("delta"),
    ]);
    let mixed_bytes = EncodedTextIndex::encode(&mixed, "detail", 22, &mut work)
        .expect("encode mixed")
        .into_raw_bytes();
    let mixed_reopened = ReopenedTextIndex::open_archive(&mixed_bytes, &mut work).expect("open");
    assert_eq!(mixed_reopened.doc_len(0, &mut work).expect("len 0"), 2);
    assert_eq!(mixed_reopened.doc_len(1, &mut work).expect("len 1"), 0);
    assert_eq!(mixed_reopened.doc_len(2, &mut work).expect("len 2"), 0);
    assert_eq!(mixed_reopened.doc_len(3, &mut work).expect("len 3"), 3);
    assert!(matches!(
        mixed_reopened.doc_len(6, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    let no_len = TextIndexRanges::from_archive(&mixed_bytes)
        .expect("ranges")
        .with_lengths(None);
    let no_len_reopened = ReopenedTextIndex::open(no_len, &mut work).expect("open no_len");
    assert!(matches!(
        no_len_reopened.doc_len(0, &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    let mixed_stats = FieldStats::try_new(
        4,
        9,
        &[
            ("alpha", 2),
            ("beta", 2),
            ("gamma", 1),
            ("delta", 2),
            ("connected", 1),
        ],
    )
    .expect("mixed stats");

    for (pred, scored) in [
        (Token("alpha"), true),
        (Phrase("alpha beta"), true),
        (Proximity("alpha delta", 1, 1), true),
        (Any(&["alpha", "delta"], 1), true),
        (All(&["alpha", "gamma"]), true),
        (Prefix("conn"), true),
        (Like("%nnec%"), true),
        (Regex("c.nnect.*"), true),
        (Fuzzy("connection", 2), true),
        (And(Box::new(Token("alpha")), Box::new(Token("beta"))), true),
        (Or(Box::new(Token("beta")), Box::new(Token("gamma"))), true),
        (
            And(
                Box::new(Token("alpha")),
                Box::new(Not(Box::new(Token("gamma")))),
            ),
            true,
        ),
        (
            Or(
                Box::new(Token("gamma")),
                Box::new(Not(Box::new(Token("beta")))),
            ),
            true,
        ),
        (Not(Box::new(Token("beta"))), false),
    ] {
        let stats_opt = scored.then_some(&mixed_stats);
        let prep = PreparedText::prepare(pred.clone(), scored, &mut work).expect("prep");
        let bound = BatchText::bind(&mixed, "detail", pred.clone(), &mut work).expect("bind");
        let exact = bound.exact(stats_opt, &mut work).expect("exact");
        let sparse = mixed_reopened
            .evaluate_sparse(&prep, stats_opt, true, &mut work, |_, _| Ok(true))
            .expect("sparse");

        let expected_slots: Vec<u32> = exact
            .truth()
            .iter()
            .enumerate()
            .filter_map(|(i, t)| (*t == Some(true)).then_some(u32::try_from(i).ok()?))
            .collect();
        let actual_slots: Vec<u32> = sparse.iter().map(|h| h.slot).collect();
        assert_eq!(actual_slots, expected_slots, "slot mismatch for {pred:?}");
        for hit in sparse.iter() {
            let row = hit.slot as usize;
            assert_eq!(hit.first_range, exact.source_ranges(row).first().cloned());
            assert_eq!(
                hit.score.map(f64::to_bits),
                exact.scores().and_then(|s| s[row]).map(f64::to_bits)
            );
        }
        drop((prep, bound, exact, sparse));
    }
    assert_eq!(work.held_bytes(), 0);
}

/// Verifies deferred `FieldStats` consultation (skipping ineligible slots
/// before reading `Lengths`/`Frequencies`/`FieldStats` while still failing
/// when an eligible matching key lacks statistics) plus corruption, budget
/// refusal, and cancellation recovery on `evaluate_sparse`.
///
/// # Panics
///
/// Panics if ineligible slots consult `FieldStats`, missing eligible stats
/// succeed, or corruption/cancellation leaves partial output or held bytes.
#[test]
fn detached_sparse_deferred_field_stats_and_error_recovery() {
    // 1. Alpha / Beta / Gamma deferred FieldStats model:
    //    slot 0 = "alpha" (eligible), slot 1 = "beta" (ineligible: output-only),
    //    slot 2 = "gamma" (ineligible: hidden-only), slot 3 = "alpha beta" (ineligible unless enabled).
    let batch = custom(&[
        Some("alpha"),
        Some("beta"),
        Some("gamma"),
        Some("alpha beta"),
    ]);
    let mut work = TextWork::observed(64 << 20);
    let encoded = EncodedTextIndex::encode(&batch, "detail", 31, &mut work).expect("encode");
    let archive_bytes = encoded.into_raw_bytes();
    let reopened = ReopenedTextIndex::open_archive(&archive_bytes, &mut work).expect("open");

    let alpha_only_stats = FieldStats::try_new(1, 1, &[("alpha", 1)]).expect("alpha stats");
    let any_q = PreparedText::prepare(Any(&["alpha", "beta", "gamma"], 1), true, &mut work)
        .expect("prepare any");

    work.reset_observations();
    let mut sparse = None;
    let score_calls = count_scores_for_test(|| {
        sparse = Some(
            reopened
                .evaluate_sparse(
                    &any_q,
                    Some(&alpha_only_stats),
                    true,
                    &mut work,
                    |slot, _| Ok(slot == 0),
                )
                .expect("deferred stats sparse"),
        );
    });
    let sparse = sparse.expect("ran");
    assert_eq!(score_calls, 1);
    assert_eq!(sparse.len(), 1);
    assert_eq!(sparse[0].slot, 0);
    assert_eq!(sparse[0].first_range, Some(0..5));
    let p = work.observations().expect("probe");
    assert_eq!(
        (
            p.scored_candidates,
            p.length_reads,
            p.frequency_reads,
            p.body_decodes
        ),
        (1, 1, 1, 0)
    );

    let alpha_batch = custom(&[Some("alpha")]);
    let alpha_bound =
        BatchText::bind(&alpha_batch, "detail", Token("alpha"), &mut work).expect("bind alpha");
    let alpha_exact = alpha_bound
        .exact(Some(&alpha_only_stats), &mut work)
        .expect("exact alpha");
    assert_eq!(
        sparse[0].score.map(f64::to_bits),
        alpha_exact.scores().expect("scores")[0].map(f64::to_bits)
    );
    drop((alpha_bound, alpha_exact, sparse));

    // When an ineligible-only key becomes eligible (slot 1 or slot 3), missing FieldStats MUST fail.
    let before_missing_stats = work.held_bytes();
    for eligible_slot in [1u32, 3u32] {
        assert!(matches!(
            reopened.evaluate_sparse(
                &any_q,
                Some(&alpha_only_stats),
                true,
                &mut work,
                |slot, _| { Ok(slot == 0 || slot == eligible_slot) }
            ),
            Err(SearchError::Invalid { .. })
        ));
        assert_eq!(work.held_bytes(), before_missing_stats);
    }

    // 1b. When every matching slot is excluded by eligible(slot), missing optional
    //     Positions / Lengths / Frequencies sections must NOT error and must return empty.
    let no_opt_ranges = TextIndexRanges::from_archive(&archive_bytes)
        .expect("ranges")
        .with_positions(None)
        .with_lengths(None)
        .with_frequencies(None);
    let no_opt_reopened = ReopenedTextIndex::open(no_opt_ranges, &mut work).expect("open no opt");
    for pred in [
        Token("beta"),
        Phrase("alpha beta"),
        Any(&["alpha", "beta"], 1),
    ] {
        let q = PreparedText::prepare(pred, true, &mut work).expect("prep");
        let empty = no_opt_reopened
            .evaluate_sparse(&q, Some(&alpha_only_stats), true, &mut work, |_, _| {
                Ok(false)
            })
            .expect("all excluded returns empty without optional sections");
        assert!(empty.is_empty());
        drop((empty, q));
    }
    // Positive control: when an eligible slot matches, missing optional sections fail Corrupt.
    assert!(matches!(
        no_opt_reopened.evaluate_sparse(
            &any_q,
            Some(&alpha_only_stats),
            true,
            &mut work,
            |slot, _| { Ok(slot == 0) }
        ),
        Err(SearchError::Corrupt { .. })
    ));
    drop(any_q);
    assert_eq!(work.held_bytes(), 0);

    // 2. Corrupting a consumed posting or position entry fails terminally with
    //    released grants, while an unrelated corrupted posting leaves selective queries working.
    let corrupt_pos_batch = custom(&[Some("a b"), Some("c")]);
    let pos_encoded =
        EncodedTextIndex::encode(&corrupt_pos_batch, "detail", 32, &mut work).expect("encode");
    let max_len = pos_encoded.header().expect("hdr").max_doc_length();
    let bad_pos_bytes = pos_encoded.with_impossible_position_for_test(0, 0, max_len);
    drop(pos_encoded);
    assert_eq!(work.held_bytes(), 0);
    let bad_pos_reopened =
        ReopenedTextIndex::open_archive(&bad_pos_bytes, &mut work).expect("open bad pos");
    let ab_q = PreparedText::prepare(Phrase("a b"), false, &mut work).expect("ab q");
    assert!(matches!(
        bad_pos_reopened.evaluate_sparse(&ab_q, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop(ab_q);
    assert_eq!(work.held_bytes(), 0);

    // When the corrupt phrase row is ineligible, sparse evaluation skips its Positions block cleanly.
    let or_q = PreparedText::prepare(
        Or(Box::new(Phrase("a b")), Box::new(Token("c"))),
        false,
        &mut work,
    )
    .expect("or q");
    let ok_only_c = bad_pos_reopened
        .evaluate_sparse(&or_q, None, false, &mut work, |slot, _| Ok(slot == 1))
        .expect("ineligible bad pos skipped");
    assert_eq!(ok_only_c.len(), 1);
    assert_eq!(ok_only_c[0].slot, 1);
    drop((ok_only_c, or_q));

    // Flip a valid posting ID (1 -> 2, both non-null and < row_count) in a consumed Ids
    // block without updating its CRC32C: must fail terminally with Corrupt while an untouched
    // term block stays selective and succeeds.
    let ids_encoded = EncodedTextIndex::encode(
        &custom(&[
            Some("unused"),
            Some("alphabad"),
            Some("zebraok"),
            Some("tail"),
        ]),
        "detail",
        33,
        &mut work,
    )
    .expect("encode ids");
    let ids_range = ids_encoded
        .section_range(TextSection::Ids)
        .expect("ids range");
    let mut bad_ids_bytes = ids_encoded.into_raw_bytes();
    // Dictionary sorts: "alphabad" (term 0) first; [len=0x01, row=0x01, crc(4)] -> flip 1 -> 2.
    assert_eq!(
        bad_ids_bytes[ids_range.start..ids_range.start + 2],
        [0x01, 0x01]
    );
    bad_ids_bytes[ids_range.start + 1] = 0x02;
    let bad_ids_reopened =
        ReopenedTextIndex::open_archive(&bad_ids_bytes, &mut work).expect("open bad ids");
    let bad_q = PreparedText::prepare(Token("alphabad"), false, &mut work).expect("bad q");
    assert!(matches!(
        bad_ids_reopened.evaluate_sparse(&bad_q, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    let ok_q = PreparedText::prepare(Token("zebraok"), false, &mut work).expect("ok q");
    let ok_matches = bad_ids_reopened
        .evaluate_sparse(&ok_q, None, false, &mut work, |_, _| Ok(true))
        .expect("unrelated intact term stays selective");
    assert_eq!(ok_matches.len(), 1);
    assert_eq!(ok_matches[0].slot, 2);
    drop((bad_q, ok_q, ok_matches));
    assert_eq!(work.held_bytes(), 0);

    // Lazy per-page CRC32C isolation on Lengths & Frequencies (200 rows: page 0 vs page 1)
    // and Positions: corrupting page 0 leaves selective queries on page 1 succeeding while
    // queries touching page 0 fail Corrupt.
    let paged_texts: Vec<String> = (0..200)
        .map(|i| match i {
            0 => "pagezero".to_owned(),
            150 => "pageone".to_owned(),
            _ => format!("spacer{i}"),
        })
        .collect();
    let paged_refs: Vec<Option<&str>> = paged_texts.iter().map(|s| Some(s.as_str())).collect();
    let paged_encoded =
        EncodedTextIndex::encode(&custom(&paged_refs), "detail", 35, &mut work).expect("paged");
    let len_range = paged_encoded
        .section_range(TextSection::Lengths)
        .expect("len range");
    let freq_range = paged_encoded
        .section_range(TextSection::Frequencies)
        .expect("freq range");
    let pos_range = paged_encoded
        .section_range(TextSection::Positions)
        .expect("pos range");
    let paged_bytes = paged_encoded.into_raw_bytes();
    let paged_stats = FieldStats::try_new(
        200,
        200,
        &[("pagezero", 1), ("pageone", 1), ("spacer99", 1)],
    )
    .expect("paged stats");
    let p0_q = PreparedText::prepare(Token("pagezero"), true, &mut work).expect("p0");
    let p1_q = PreparedText::prepare(Token("pageone"), true, &mut work).expect("p1");
    let tail_q = PreparedText::prepare(Token("spacer99"), true, &mut work).expect("tail q");

    // Lengths is row-ordered: corrupting page 0 (rows 0..128) leaves row 150 (page 1) intact.
    let mut bad_len_p0 = paged_bytes.clone();
    bad_len_p0[len_range.start] ^= 0x01;
    let reopened_len_p0 =
        ReopenedTextIndex::open_archive(&bad_len_p0, &mut work).expect("open bad len p0");
    let p1_res = reopened_len_p0
        .evaluate_sparse(&p1_q, Some(&paged_stats), false, &mut work, |_, _| Ok(true))
        .expect("untouched lengths page 1 stays selective");
    assert_eq!(p1_res.len(), 1);
    assert_eq!(p1_res[0].slot, 150);
    drop(p1_res);
    assert!(matches!(
        reopened_len_p0
            .evaluate_sparse(&p0_q, Some(&paged_stats), false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));

    // Frequencies is posting-ordered: corrupting page 1 (entries 128..200) leaves entry 1
    // ("pagezero", page 0) intact while failing entry 199 ("spacer99", page 1).
    let mut bad_freq_p1 = paged_bytes.clone();
    bad_freq_p1[freq_range.end - 5] ^= 0x01;
    let reopened_freq_p1 =
        ReopenedTextIndex::open_archive(&bad_freq_p1, &mut work).expect("open bad freq p1");
    let p0_res = reopened_freq_p1
        .evaluate_sparse(&p0_q, Some(&paged_stats), false, &mut work, |_, _| Ok(true))
        .expect("untouched frequencies page 0 stays selective");
    assert_eq!(p0_res.len(), 1);
    assert_eq!(p0_res[0].slot, 0);
    drop(p0_res);
    assert!(matches!(
        reopened_freq_p1.evaluate_sparse(&tail_q, Some(&paged_stats), false, &mut work, |_, _| {
            Ok(true)
        }),
        Err(SearchError::Corrupt { .. })
    ));

    // Corrupt last Positions entry ("spacer99" / tail), leaving "pagezero" entry intact and
    // failing when reading the corrupted entry.
    let mut bad_tail_pos = paged_bytes;
    let last_byte = pos_range.end - 1;
    bad_tail_pos[last_byte] ^= 0xff;
    let reopened_pos_tampered =
        ReopenedTextIndex::open_archive(&bad_tail_pos, &mut work).expect("open bad tail pos");
    let p0_ev = reopened_pos_tampered
        .evaluate_sparse(&p0_q, None, true, &mut work, |_, _| Ok(true))
        .expect("unrelated positions entry stays intact");
    assert_eq!(p0_ev.len(), 1);
    assert!(matches!(
        reopened_pos_tampered.evaluate_sparse(&tail_q, None, true, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop((p0_ev, tail_q, p0_q, p1_q));
    assert_eq!(work.held_bytes(), 0);

    // Oversized analyzer_len in TextIndexHeader fails O(1) with Corrupt before UTF-8 scanning.
    let mut oversized_header = archive_bytes[..40].to_vec();
    oversized_header[36..40].copy_from_slice(&(1_048_576u32).to_le_bytes());
    oversized_header.resize(40 + 1_048_576, b'a');
    assert!(matches!(
        TextIndexHeader::parse(&oversized_header),
        Err(SearchError::Corrupt { .. })
    ));
    assert!(matches!(
        ReopenedTextIndex::open_archive(&oversized_header, &mut work),
        Err(SearchError::Corrupt { .. })
    ));

    // Oversized ID block payload length (> 128 * 5 = 640 bytes) fails immediately with Corrupt
    // before computing CRC32C or scanning trailing bytes.
    let single_encoded =
        EncodedTextIndex::encode(&custom(&[Some("solo")]), "detail", 36, &mut work)
            .expect("encode solo");
    let single_ranges = single_encoded.ranges().expect("single ranges");
    let mut oversized_ids = vec![0u8; 2 + 641 + 4];
    // LEB128 varint for 641: (641 & 0x7f) | 0x80 = 0x81, 641 >> 7 = 0x05.
    oversized_ids[0] = 0x81;
    oversized_ids[1] = 0x05;
    let mut patched_dict = single_ranges.dictionary.to_vec();
    // Dictionary layout: dict_bytes_len (4) | key_ends (4) | entry_starts (8) | ids_offsets (8) | key_bytes | page_crcs (4)
    // ids_term_offsets[1] is at byte offset 4 + 4 + 8 + 4 = 20.
    let len_u32 = u32::try_from(oversized_ids.len()).expect("u32 len");
    patched_dict[20..24].copy_from_slice(&len_u32.to_le_bytes());
    let dict_bytes_len = u32::from_le_bytes(patched_dict[0..4].try_into().unwrap()) as usize;
    let tables_end = 4 + (3 + 2) * 4;
    let crc = crate::vortex::text::format::dictionary_page_crc32c(
        &patched_dict[4..tables_end],
        &patched_dict[tables_end..tables_end + dict_bytes_len],
        1,
        0,
        &mut work,
    )
    .expect("crc");
    patched_dict[tables_end + dict_bytes_len..tables_end + dict_bytes_len + 4]
        .copy_from_slice(&crc.to_le_bytes());
    let table_crc = crate::vortex::text::format::dictionary_table_page_crc32c(
        &patched_dict[4..tables_end],
        1,
        0,
    )
    .expect("table crc");
    patched_dict[tables_end + dict_bytes_len + 4..tables_end + dict_bytes_len + 8]
        .copy_from_slice(&table_crc.to_le_bytes());
    let oversized_ids_ranges = single_ranges
        .with_dictionary(&patched_dict)
        .with_ids(&oversized_ids);
    let reopened_oversized_ids =
        ReopenedTextIndex::open(oversized_ids_ranges, &mut work).expect("open oversized ids");
    let solo_q = PreparedText::prepare(Token("solo"), false, &mut work).expect("solo q");
    assert!(matches!(
        reopened_oversized_ids.evaluate_sparse(&solo_q, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop((solo_q, single_encoded));
    assert_eq!(work.held_bytes(), 0);

    // 3. Output refusal, tight grant, and REQ-012 cancellation/deadline release all reservations.
    let tokens: Vec<String> = (0..10_000).map(|i| format!("dense t{i}")).collect();
    let vals: Vec<Option<&str>> = tokens.iter().map(|s| Some(s.as_str())).collect();
    let dense_bytes = EncodedTextIndex::encode(&custom(&vals), "detail", 34, &mut work)
        .expect("encode dense")
        .into_raw_bytes();
    let dense_stats =
        FieldStats::try_new(10_000, 20_000, &[("dense", 10_000)]).expect("dense stats");

    let mut refuse_work = TextWork::observed(64 << 20);
    let reopened_dense =
        ReopenedTextIndex::open_archive(&dense_bytes, &mut refuse_work).expect("open");
    let dense_q = PreparedText::prepare(Token("dense"), true, &mut refuse_work).expect("q");
    let compiled_bytes = refuse_work.held_bytes();
    let ok_res = reopened_dense
        .evaluate_sparse(
            &dense_q,
            Some(&dense_stats),
            false,
            &mut refuse_work,
            |_, _| Ok(true),
        )
        .expect("measure peak");
    let peak = refuse_work.observations().expect("peak").peak_bytes;
    drop(ok_res);
    assert_eq!(refuse_work.held_bytes(), compiled_bytes);

    let mut tight_work = TextWork::observed(peak - 1);
    let tight_reopened =
        ReopenedTextIndex::open_archive(&dense_bytes, &mut tight_work).expect("open");
    let tight_q = PreparedText::prepare(Token("dense"), true, &mut tight_work).expect("q");
    assert!(matches!(
        tight_reopened.evaluate_sparse(
            &tight_q,
            Some(&dense_stats),
            false,
            &mut tight_work,
            |_, _| { Ok(true) }
        ),
        Err(SearchError::Resource { .. })
    ));
    drop(tight_q);
    assert_eq!(tight_work.held_bytes(), 0);

    refuse_work.refuse_next_output_reservation_for_test();
    assert!(matches!(
        reopened_dense.evaluate_sparse(
            &dense_q,
            Some(&dense_stats),
            false,
            &mut refuse_work,
            |_, _| { Ok(true) }
        ),
        Err(SearchError::Resource { .. })
    ));
    drop(dense_q);
    assert_eq!(refuse_work.held_bytes(), 0);

    for deadline in [false, true] {
        for (unit, limit, pred, stats_opt) in [
            (WorkUnit::Postings, 8_192, Token("dense"), None),
            (WorkUnit::Terms, 1_024, Prefix("t"), None),
            (
                WorkUnit::Candidates,
                1_024,
                Token("dense"),
                Some(&dense_stats),
            ),
        ] {
            let mut w = TextWork::observed(64 << 20);
            let reopened = ReopenedTextIndex::open_archive(&dense_bytes, &mut w).expect("open");
            let q = PreparedText::prepare(pred, stats_opt.is_some(), &mut w).expect("q");
            let before = w.held_bytes();
            interrupt(&mut w, unit, deadline);
            let res = reopened
                .evaluate_sparse(&q, stats_opt, false, &mut w, |_, _| Ok(true))
                .map(|m| m.len());
            stopped(res, &w, before, unit, limit, deadline);
            drop(q);
            assert_eq!(w.held_bytes(), 0);
        }
    }
    assert_eq!(work.held_bytes(), 0);
}

/// Confirms cold [`ReopenedTextIndex::open_archive`] performs zero heap
/// allocations even before any tokenizer or analyzer has warmed process-local
/// Unicode verification state.
///
/// # Panics
///
/// Panics if building the synthetic archive fails, cold reopening fails, or any
/// heap allocation occurs during `ReopenedTextIndex::open_archive`.
#[test]
fn cold_detached_text_open_performs_zero_heap_allocations() {
    use crate::vortex::text::format::{
        BLOCK_CRC_BYTES, COVERAGE_COMPLETE, FIXED_HEADER_BYTES, INDEX_MAGIC, INDEX_VERSION,
        SECTION_DIR_BYTES, header_crc32c, section_block_crc32c,
    };

    let analyzer = ANALYZER_PROFILE.as_bytes();
    let analyzer_len = u32::try_from(analyzer.len()).expect("analyzer len");
    let mut header_prefix = Vec::with_capacity(FIXED_HEADER_BYTES + analyzer.len());
    header_prefix.extend_from_slice(INDEX_MAGIC);
    header_prefix.extend_from_slice(&INDEX_VERSION.to_le_bytes());
    header_prefix.extend_from_slice(&1i32.to_le_bytes());
    header_prefix.push(COVERAGE_COMPLETE);
    header_prefix.push(0); // has_nulls = false
    header_prefix.push(1); // length_width = 1
    header_prefix.push(1); // freq_width = 1
    header_prefix.extend_from_slice(&1u32.to_le_bytes()); // row_count = 1
    header_prefix.extend_from_slice(&0u32.to_le_bytes()); // term_count = 0
    header_prefix.extend_from_slice(&0u32.to_le_bytes()); // posting_count = 0
    header_prefix.extend_from_slice(&0u32.to_le_bytes()); // position_count = 0
    header_prefix.extend_from_slice(&0u32.to_le_bytes()); // max_doc_length = 0
    header_prefix.extend_from_slice(&analyzer_len.to_le_bytes());
    header_prefix.extend_from_slice(analyzer);
    let hdr_crc = header_crc32c(&header_prefix);

    let dir_end = u32::try_from(header_prefix.len() + BLOCK_CRC_BYTES + SECTION_DIR_BYTES)
        .expect("dir_end u32");
    let lengths_payload = [0u8];
    let lengths_crc = section_block_crc32c(TextSection::Lengths, 0, 0, &lengths_payload);
    let lengths_len = 5u32;

    let mut archive = Vec::with_capacity(dir_end as usize + lengths_len as usize);
    archive.extend_from_slice(&header_prefix);
    archive.extend_from_slice(&hdr_crc.to_le_bytes());
    // Section directory: Nulls(0), Lengths(5), Dictionary(0), Ids(0), Frequencies(0), Positions(0)
    archive.extend_from_slice(&dir_end.to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&dir_end.to_le_bytes());
    archive.extend_from_slice(&lengths_len.to_le_bytes());
    let after_lengths = dir_end + lengths_len;
    for _ in 0..4 {
        archive.extend_from_slice(&after_lengths.to_le_bytes());
        archive.extend_from_slice(&0u32.to_le_bytes());
    }
    archive.extend_from_slice(&lengths_payload);
    archive.extend_from_slice(&lengths_crc.to_le_bytes());

    let mut work = TextWork::bounded(1 << 20);
    let (res, stats) =
        count_thread_allocation_stats(|| ReopenedTextIndex::open_archive(&archive, &mut work));
    let reopened = res.expect("cold open succeeds");
    assert_eq!(reopened.row_count(), 1);
    assert_eq!(
        stats.alloc_calls, 0,
        "cold open must perform 0 heap allocations"
    );
    assert_eq!(
        stats.allocated_bytes, 0,
        "cold open must allocate 0 heap bytes"
    );
}

/// Verifies header CRC32C rejection, lazy per-page `Nulls` CRC32C integrity
/// (tolerating untouched pages while failing consumed pages including `NOT`),
/// offset-table CRC32C authentication before slicing `Dictionary` /
/// `Positions`, and bounded chunked CRC hashing under cancellation.
///
/// # Panics
///
/// Panics if any header/page/offset corruption escapes detection or any bounded
/// CRC cancellation releases incomplete reservations.
#[test]
fn header_nulls_and_offset_table_integrity_and_bounded_crc_controls() {
    use crate::vortex::text::format::NULLS_PAGE_BYTES;

    let mut work = TextWork::observed(64 << 20);

    // 1. Header CRC32C rejects tampered metadata in O(1).
    let small_batch = custom(&[Some("alpha"), Some("beta")]);
    let small_bytes = EncodedTextIndex::encode(&small_batch, "detail", 11, &mut work)
        .expect("encode")
        .into_raw_bytes();
    let mut bad_hdr = small_bytes.clone();
    bad_hdr[8] ^= 0x01; // Flip bit in field_id inside header.
    assert!(matches!(
        TextIndexHeader::parse(&bad_hdr),
        Err(SearchError::Corrupt { .. })
    ));
    assert!(matches!(
        ReopenedTextIndex::open_archive(&bad_hdr, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // 2. Lazy Nulls page CRC32C across multiple 64-byte pages (512 rows/page).
    let mut rows: Vec<Option<&str>> = Vec::with_capacity(1_024);
    for r in 0..1_024 {
        rows.push(match r {
            0 => Some("alpha"),
            1 | 1_023 => None,
            _ => Some("beta"),
        });
    }
    let nulls_batch = custom(&rows);
    let nulls_encoded =
        EncodedTextIndex::encode(&nulls_batch, "detail", 12, &mut work).expect("encode nulls");
    let nulls_range = nulls_encoded
        .section_range(TextSection::Nulls)
        .expect("nulls range");
    let nulls_bytes = nulls_encoded.into_raw_bytes();
    let mut bad_null_p1 = nulls_bytes.clone();
    // Flip a bit in Nulls page 1 (after page 0's 64 payload + 4 crc bytes), leaving page 0 intact.
    bad_null_p1[nulls_range.start + NULLS_PAGE_BYTES + 4 + 10] ^= 0x01;
    let reopened_p1 = ReopenedTextIndex::open_archive(&bad_null_p1, &mut work).expect("open p1");
    let q_alpha = PreparedText::prepare(Token("alpha"), false, &mut work).expect("q alpha");
    // Row 0 is on intact Nulls page 0 -> sparse filter succeeds without reading page 1.
    let alpha_hits = reopened_p1
        .evaluate_sparse(&q_alpha, None, false, &mut work, |_, _| Ok(true))
        .expect("intact nulls page 0 succeeds");
    assert_eq!(alpha_hits.len(), 1);
    assert_eq!(alpha_hits[0].slot, 0);
    drop((alpha_hits, q_alpha));
    // `NOT beta` inspects Nulls across all rows including corrupt Nulls page 1 -> must fail Corrupt!
    let q_not_beta =
        PreparedText::prepare(Not(Box::new(Token("beta"))), false, &mut work).expect("q not beta");
    assert!(matches!(
        reopened_p1.evaluate_sparse(&q_not_beta, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop(q_not_beta);
    assert_eq!(work.held_bytes(), 0);

    // Bitflip in Nulls page 0 fails `NOT beta` when checking row 1.
    let mut bad_null_p0 = nulls_bytes;
    bad_null_p0[nulls_range.start] ^= 0x02;
    let reopened_p0 = ReopenedTextIndex::open_archive(&bad_null_p0, &mut work).expect("open p0");
    let q_not_beta2 = PreparedText::prepare(Not(Box::new(Token("beta"))), false, &mut work)
        .expect("q not beta 2");
    assert!(matches!(
        reopened_p0.evaluate_sparse(&q_not_beta2, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop(q_not_beta2);
    assert_eq!(work.held_bytes(), 0);

    // 3. Dictionary & Positions offset-table corruption caught BEFORE slicing variable data.
    let phrase_batch = custom(&[
        Some("alpha phrase anchor"),
        Some("beta middle token"),
        Some("gamma tail token"),
    ]);
    let phrase_encoded =
        EncodedTextIndex::encode(&phrase_batch, "detail", 13, &mut work).expect("encode phrase");
    let dict_range = phrase_encoded
        .section_range(TextSection::Dictionary)
        .expect("dict range");
    let pos_range = phrase_encoded
        .section_range(TextSection::Positions)
        .expect("pos range");
    let phrase_bytes = phrase_encoded.into_raw_bytes();
    let mut bad_dict_tbl = phrase_bytes.clone();
    // Tamper key_ends[0] (offset 4 in Dictionary section) without updating table CRC32C.
    bad_dict_tbl[dict_range.start + 4] ^= 0x01;
    let reopened_bad_tbl =
        ReopenedTextIndex::open_archive(&bad_dict_tbl, &mut work).expect("open bad dict tbl");
    let q_term = PreparedText::prepare(Token("alpha"), false, &mut work).expect("q term");
    assert!(matches!(
        reopened_bad_tbl.evaluate_sparse(&q_term, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop(q_term);
    assert_eq!(work.held_bytes(), 0);

    let mut bad_pos_off = phrase_bytes;
    // Tamper Positions offsets[1] (offset 4 in Positions section) without updating offset CRC32C.
    bad_pos_off[pos_range.start + 4] ^= 0x01;
    let reopened_bad_pos =
        ReopenedTextIndex::open_archive(&bad_pos_off, &mut work).expect("open bad pos");
    let q_phrase = PreparedText::prepare(Phrase("alpha phrase"), false, &mut work).expect("q phr");
    assert!(matches!(
        reopened_bad_pos.evaluate_sparse(&q_phrase, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));
    drop(q_phrase);
    assert_eq!(work.held_bytes(), 0);

    // 4. Bounded chunked CRC verification observes interruption within <= 64 KiB on > 80 KiB
    // Positions stream.
    let big_body = "p q ".repeat(25_000);
    let big_batch = custom(&[Some(&big_body)]);
    let big_bytes = EncodedTextIndex::encode(&big_batch, "detail", 14, &mut work)
        .expect("encode big")
        .into_raw_bytes();
    assert_eq!(work.held_bytes(), 0);

    let mut cancel_work = TextWork::observed(64 << 20);
    let reopened_big = ReopenedTextIndex::open_archive(&big_bytes, &mut cancel_work).expect("open");
    let q_big = PreparedText::prepare(Phrase("p q"), false, &mut cancel_work).expect("q big");
    interrupt(&mut cancel_work, WorkUnit::InputBytes, false);
    let err = reopened_big
        .evaluate_sparse(&q_big, None, false, &mut cancel_work, |_, _| Ok(true))
        .expect_err("must cancel inside bounded chunked CRC hashing");
    assert!(matches!(err, SearchError::Cancelled { .. }));
    let obs = cancel_work.observations().expect("obs");
    assert!(
        obs.completed_units(WorkUnit::InputBytes) > 0,
        "chunked CRC hashing must meter InputBytes"
    );
    assert!(
        obs.intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|&d| d <= WorkUnit::InputBytes.limit())
    );
    drop(q_big);
    assert_eq!(cancel_work.held_bytes(), 0);
}

/// Verifies cumulative `WorkUnit::InputBytes` accounting and bounded cancellation independently
/// across variable-length dictionary page CRC hashing, chunked dictionary key UTF-8 validation,
/// and `Ids` posting block CRC verification without query-preparation noise.
///
/// # Panics
///
/// Panics if CRC metering and dictionary-key UTF-8 validation fail to charge exact independent
/// byte counts, fail to cancel independently within `WorkUnit::InputBytes`, fail to accumulate
/// across repeated short reads, or leak held reservations.
#[test]
fn variable_length_crc_and_dictionary_key_utf8_observe_cumulative_and_large_cancellation() {
    use crate::vortex::text::format::{
        DictionaryView, dictionary_page_crc32c, validate_utf8_chunked,
    };

    let mut build_work = TextWork::observed(64 << 20);
    // Single dictionary token spanning ~90 KiB (> 64 KiB InputBytes limit) exercises both
    // variable-length dictionary page CRC chunking and chunked dictionary-key UTF-8 validation.
    let long_term = "k".repeat(90_000);
    let long_batch = custom(&[Some(&long_term)]);
    let long_encoded =
        EncodedTextIndex::encode(&long_batch, "detail", 7, &mut build_work).expect("encode long");
    assert!(
        build_work
            .observations()
            .expect("build obs")
            .completed_units(WorkUnit::InputBytes)
            >= 90_000
    );
    let long_ranges = long_encoded.ranges().expect("long ranges");
    let long_hdr = long_encoded.header().expect("long header");
    let long_dict = DictionaryView::open(
        long_ranges.dictionary,
        long_hdr.term_count(),
        long_hdr.posting_count(),
        long_ranges.ids.len(),
    )
    .expect("long dict view");
    let dict_bytes_len =
        u32::from_le_bytes(long_ranges.dictionary[0..4].try_into().unwrap()) as usize;
    let tables_end = 4 + (3 * (long_hdr.term_count() as usize) + 2) * 4;

    // 1. Isolate dictionary page CRC metering alone vs full term_key_inner (CRC + UTF-8 check).
    let mut crc_only_work = TextWork::observed(64 << 20);
    let crc_val = dictionary_page_crc32c(
        &long_ranges.dictionary[4..tables_end],
        &long_ranges.dictionary[tables_end..tables_end + dict_bytes_len],
        long_hdr.term_count() as usize,
        0,
        &mut crc_only_work,
    )
    .expect("crc only");
    assert_ne!(crc_val, 0);
    assert_eq!(
        crc_only_work
            .observations()
            .expect("crc obs")
            .completed_units(WorkUnit::InputBytes),
        long_term.len()
    );

    let mut key_and_crc_work = TextWork::observed(64 << 20);
    let key_str = long_dict
        .term_key_inner(0, &mut key_and_crc_work)
        .expect("term key inner");
    assert_eq!(key_str.as_str(), long_term.as_str());
    assert_eq!(
        key_and_crc_work
            .observations()
            .expect("key+crc obs")
            .completed_units(WorkUnit::InputBytes),
        2 * long_term.len(),
        "term_key_inner must meter BOTH dictionary page CRC and chunked key UTF-8 validation"
    );

    // 2. Isolate validate_utf8_chunked cancellation & exact count independently of CRC hashing.
    let mut cancel_utf8_work = TextWork::observed(64 << 20);
    cancel_utf8_work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
    let utf8_err = validate_utf8_chunked(long_term.as_bytes(), &mut cancel_utf8_work)
        .expect_err("large dictionary key UTF-8 validation must cancel within InputBytes");
    assert!(matches!(utf8_err, SearchError::Cancelled { .. }));
    let utf8_obs = cancel_utf8_work.observations().expect("utf8 obs");
    assert!(utf8_obs.completed_units(WorkUnit::InputBytes) > 0);
    assert!(
        utf8_obs
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|&d| d <= WorkUnit::InputBytes.limit())
    );
    assert_eq!(cancel_utf8_work.held_bytes(), 0);

    // 3. Cancellation during dictionary page CRC hashing inside evaluate_sparse.
    let mut prep_work = TextWork::bounded(64 << 20);
    let q_long = PreparedText::prepare(Token(&long_term), false, &mut prep_work).expect("q long");
    let long_bytes = long_encoded.into_raw_bytes();
    drop(build_work);

    let mut cancel_dict_work = TextWork::observed(64 << 20);
    let reopened_long =
        ReopenedTextIndex::open_archive(&long_bytes, &mut cancel_dict_work).expect("open long");
    cancel_dict_work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
    let dict_err = reopened_long
        .evaluate_sparse(&q_long, None, false, &mut cancel_dict_work, |_, _| Ok(true))
        .expect_err("large dictionary page CRC + UTF-8 check must cancel within InputBytes");
    assert!(matches!(dict_err, SearchError::Cancelled { .. }));
    let dict_obs = cancel_dict_work.observations().expect("dict obs");
    assert!(dict_obs.completed_units(WorkUnit::InputBytes) > 0);
    assert!(
        dict_obs
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|&d| d <= WorkUnit::InputBytes.limit())
    );
    assert_eq!(cancel_dict_work.held_bytes(), 0);
    drop(q_long);

    // 4. Repeated short dictionary reads + Ids block CRCs accumulate InputBytes past 64 KiB
    // WITHOUT any PreparedText::prepare calls on `cum_work`.
    let terms: Vec<String> = (0..180)
        .map(|i| format!("term{i:03}{}", "x".repeat(480)))
        .collect();
    let docs: Vec<Option<&str>> = terms.iter().map(|s| Some(s.as_str())).collect();
    let many_batch = custom(&docs);
    let mut many_build_work = TextWork::bounded(64 << 20);
    let many_encoded = EncodedTextIndex::encode(&many_batch, "detail", 8, &mut many_build_work)
        .expect("encode multi-term batch");
    let many_bytes = many_encoded.into_raw_bytes();
    assert_eq!(many_build_work.held_bytes(), 0);

    let queries: Vec<PreparedText> = terms
        .iter()
        .take(160)
        .map(|t| PreparedText::prepare(Token(t), false, &mut prep_work).expect("prepare"))
        .collect();

    let mut cum_work = TextWork::observed(64 << 20);
    let reopened_many = ReopenedTextIndex::open_archive(&many_bytes, &mut cum_work).expect("open");
    for q in &queries {
        let matched = reopened_many
            .evaluate_sparse(q, None, false, &mut cum_work, |_, _| Ok(true))
            .expect("sparse match");
        assert_eq!(matched.len(), 1);
        drop(matched);
    }
    let cum_obs = cum_work.observations().expect("cum obs");
    assert!(
        cum_obs.completed_units(WorkUnit::InputBytes) > WorkUnit::InputBytes.limit(),
        "repeated short dictionary CRC/UTF-8 and Ids CRC reads must accumulate past 64 KiB: {:?}",
        cum_obs.completed_units(WorkUnit::InputBytes)
    );
    assert!(
        cum_obs
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|&d| d <= WorkUnit::InputBytes.limit())
    );
    drop(queries);
    assert_eq!(prep_work.held_bytes(), 0);
    assert_eq!(cum_work.held_bytes(), 0);
}
