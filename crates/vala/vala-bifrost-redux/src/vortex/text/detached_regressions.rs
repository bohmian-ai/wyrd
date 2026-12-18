//! Focused regression tests for detached file-local text index integrity,
//! selective corruption refusal, null-row rejection, and prefix work bounds.

use crate::oracle::fused::test_support::count_thread_allocation_stats;
use crate::vortex::text::format::{observe_dictionary_key_reads_for_test, section_block_crc32c};
use crate::vortex::text::{
    BatchText, EncodedTextIndex, FieldStats,
    Predicate::{self, And, Or, Phrase, Prefix, Token},
    PreparedText, ReopenedTextIndex, SearchError, TextIndexRanges, TextSection, TextWork, WorkUnit,
};

use super::{custom, interrupt, stopped};

/// Returns the byte range `(start, end)` of concatenated UTF-8 term keys
/// inside `TextSection::Dictionary`, before detaching raw archive bytes.
///
/// # Panics
///
/// Panics if the header or dictionary section range is invalid.
fn dictionary_key_bounds(encoded: &EncodedTextIndex) -> (usize, usize) {
    let header = encoded.header().expect("valid header");
    let terms = header.term_count() as usize;
    let dict_range = encoded
        .section_range(TextSection::Dictionary)
        .expect("dictionary range");
    let raw = encoded.as_bytes();
    let dict_bytes_len = u32::from_le_bytes(
        raw[dict_range.start..dict_range.start + 4]
            .try_into()
            .expect("dict len"),
    ) as usize;
    let key_bytes_start = dict_range.start + 4 + (3 * terms + 2) * 4;
    (key_bytes_start, key_bytes_start + dict_bytes_len)
}

/// Clones `raw_bytes` and mutates the dictionary key slice `[start..end]`.
///
/// # Panics
///
/// Panics if `key_bounds` is out of range for `raw_bytes` or `key_bounds.0 > key_bounds.1`.
fn mutate_dictionary_keys(
    raw_bytes: &[u8],
    key_bounds: (usize, usize),
    transform: impl FnOnce(&mut [u8]),
) -> Vec<u8> {
    let mut bytes = raw_bytes.to_vec();
    transform(&mut bytes[key_bounds.0..key_bounds.1]);
    bytes
}

/// Builds a balanced `Predicate::Or` tree over `predicates`.
///
/// # Panics
///
/// Panics if `predicates` is empty.
fn balanced_or(predicates: Vec<Predicate<'_>>) -> Predicate<'_> {
    assert!(!predicates.is_empty(), "need at least one predicate");
    let mut nodes = predicates;
    while nodes.len() > 1 {
        let mut next = Vec::with_capacity(nodes.len().div_ceil(2));
        let mut iter = nodes.into_iter();
        while let Some(left) = iter.next() {
            if let Some(right) = iter.next() {
                next.push(Or(Box::new(left), Box::new(right)));
            } else {
                next.push(left);
            }
        }
        nodes = next;
    }
    nodes.pop().expect("non-empty balanced tree")
}

/// Verifies that dictionary lookup and prefix expansion reject duplicate keys,
/// reversed keys, and invalid UTF-8 keys with [`SearchError::Corrupt`], never
/// fall back to exact row scanning, and release all grants.
///
/// # Panics
///
/// Panics if any tampered archive succeeds, leaks grants, or falls back.
#[test]
fn detached_dictionary_rejects_duplicate_reversed_and_invalid_utf8_keys() {
    let mut work = TextWork::observed(32 << 20);
    let small_batch = custom(&[Some("a"), Some("b")]);
    let small_encoded =
        EncodedTextIndex::encode(&small_batch, "detail", 11, &mut work).expect("encode small");
    let small_key_bounds = dictionary_key_bounds(&small_encoded);
    let small_bytes = small_encoded.into_raw_bytes();

    let small_cases: [(&str, [u8; 2]); 3] = [
        ("duplicate_small", *b"aa"),
        ("reversed_small", *b"ba"),
        ("invalid_utf8_small", [0xff, b'b']),
    ];

    for (label, replacement) in small_cases {
        let mutated = mutate_dictionary_keys(&small_bytes, small_key_bounds, |keys| {
            assert_eq!(keys.len(), 2, "{label}: unexpected key buffer width");
            keys.copy_from_slice(&replacement);
        });
        let ranges = TextIndexRanges::from_archive(&mutated).expect("header/ranges open");
        let reopened = ReopenedTextIndex::open(ranges, &mut work).expect("lazy reopen");

        for pred in [Token("a"), Token("b"), Prefix("a"), Prefix("b")] {
            let q = PreparedText::prepare(pred.clone(), false, &mut work).expect("prepare");
            assert!(
                matches!(
                    reopened.count(&q, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: count should reject corrupt dictionary"
            );
            assert!(
                matches!(
                    reopened.matches(&q, None, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: matches should reject corrupt dictionary"
            );
            let bound = BatchText::bind(&small_batch, "detail", pred, &mut work).expect("bind");
            work.reset_observations();
            assert!(
                matches!(
                    bound.evaluate_detached(11, Some(ranges), None, true, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: evaluate_detached must not fall back on corrupt dictionary"
            );
            assert_eq!(
                work.observations().expect("obs").body_decodes,
                0,
                "{label}: corrupt dictionary must decode zero bodies"
            );
            drop((q, bound));
        }
    }

    let wide_batch = custom(&[Some("a"), Some("b"), Some("c"), Some("d"), Some("e")]);
    let wide_encoded =
        EncodedTextIndex::encode(&wide_batch, "detail", 11, &mut work).expect("encode wide");
    let wide_key_bounds = dictionary_key_bounds(&wide_encoded);
    let wide_bytes = wide_encoded.into_raw_bytes();
    let wide_cases: [(&str, [u8; 5]); 3] = [
        ("duplicate_mid", *b"abbde"),
        ("reversed_mid", *b"abdce"),
        ("invalid_utf8_mid", [b'a', b'b', 0xff, b'd', b'e']),
    ];

    for (label, replacement) in wide_cases {
        let mutated = mutate_dictionary_keys(&wide_bytes, wide_key_bounds, |keys| {
            assert_eq!(keys.len(), 5, "{label}: unexpected wide key buffer width");
            keys.copy_from_slice(&replacement);
        });
        let ranges = TextIndexRanges::from_archive(&mutated).expect("header/ranges open");
        let reopened = ReopenedTextIndex::open(ranges, &mut work).expect("lazy reopen");

        for pred in [Token("c"), Token("b"), Prefix("b")] {
            let q = PreparedText::prepare(pred, false, &mut work).expect("prepare");
            assert!(
                matches!(
                    reopened.count(&q, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: wide lookup must reject corrupt dictionary"
            );
            drop(q);
        }
    }

    // 15-key non-adjacent inversions:
    // a) "abklmfghijklmno": probe 7 ("h") sets an upper bound contradicted by probe 3 ("l").
    // b) "abcgjfghijklmno": probe 7 ("h", neighbors 6="g", 8="i") and probe 3 ("g", neighbors 2="c", 4="j")
    //    contradict across their inward neighbors while each local neighborhood stays ordered.
    let fifteen_terms: Vec<Option<&str>> = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o",
    ]
    .into_iter()
    .map(Some)
    .collect();
    let fifteen_batch = custom(&fifteen_terms);
    let fifteen_encoded =
        EncodedTextIndex::encode(&fifteen_batch, "detail", 11, &mut work).expect("encode 15");
    let fifteen_bounds = dictionary_key_bounds(&fifteen_encoded);
    let fifteen_bytes = fifteen_encoded.into_raw_bytes();
    for (label, replacement) in [
        ("midpoint_inversion", b"abklmfghijklmno"),
        ("neighbor_inversion", b"abcgjfghijklmno"),
    ] {
        let non_adjacent = mutate_dictionary_keys(&fifteen_bytes, fifteen_bounds, |keys| {
            assert_eq!(keys, b"abcdefghijklmno");
            keys.copy_from_slice(replacement);
        });
        let non_adjacent_ranges =
            TextIndexRanges::from_archive(&non_adjacent).expect("header/ranges open");
        let non_adjacent_reopened =
            ReopenedTextIndex::open(non_adjacent_ranges, &mut work).expect("lazy reopen");
        for pred in [Token("f"), Prefix("f")] {
            let q = PreparedText::prepare(pred.clone(), false, &mut work).expect("prepare");
            assert!(
                matches!(
                    non_adjacent_reopened.count(&q, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: non-adjacent inversion must fail count with Corrupt"
            );
            assert!(
                matches!(
                    non_adjacent_reopened.matches(&q, None, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: non-adjacent inversion must fail matches with Corrupt"
            );
            let bound = BatchText::bind(&fifteen_batch, "detail", pred, &mut work).expect("bind");
            work.reset_observations();
            assert!(
                matches!(
                    bound.evaluate_detached(11, Some(non_adjacent_ranges), None, true, &mut work),
                    Err(SearchError::Corrupt { .. })
                ),
                "{label}: non-adjacent inversion must not fall back on evaluate_detached"
            );
            assert_eq!(work.observations().expect("obs").body_decodes, 0);
            drop((q, bound));
        }
    }

    // Valid adjacent/overlapping binary-search probe control on the intact 15-key dictionary:
    // repeated observations of shared immutable ordinals must succeed cleanly.
    let intact_ranges = TextIndexRanges::from_archive(&fifteen_bytes).expect("intact ranges");
    let intact_reopened = ReopenedTextIndex::open(intact_ranges, &mut work).expect("intact open");
    for (row, term) in [(0, "a"), (1, "b"), (5, "f"), (6, "g"), (7, "h"), (14, "o")] {
        for pred in [Token(term), Prefix(term)] {
            let q = PreparedText::prepare(pred.clone(), false, &mut work).expect("prepare");
            assert_eq!(intact_reopened.count(&q, &mut work).expect("count"), 1);
            let ans = intact_reopened
                .matches(&q, None, &mut work)
                .expect("matches");
            assert_eq!(ans.truth()[row], Some(true));
            let bound = BatchText::bind(&fifteen_batch, "detail", pred, &mut work).expect("bind");
            let eval = bound
                .evaluate_detached(11, Some(intact_ranges), None, false, &mut work)
                .expect("evaluate_detached");
            assert_eq!(eval.truth()[row], Some(true));
            drop((q, ans, bound, eval));
        }
    }
    assert_eq!(work.held_bytes(), 0);
}

/// Verifies that an impossible `(position, source_range)` coordinate below the
/// archive's global `max_doc_length` fails with [`SearchError::Corrupt`] even
/// when `Lengths` and `Frequencies` are omitted, without falling back.
///
/// # Panics
///
/// Panics if the tampered phrase evaluates or leaks grants.
#[test]
fn detached_phrase_rejects_impossible_position_below_global_max() {
    let batch = custom(&[Some("a b"), Some("x y z")]);
    let mut work = TextWork::observed(32 << 20);
    let encoded = EncodedTextIndex::encode(&batch, "detail", 12, &mut work).expect("encode");
    assert_eq!(encoded.header().expect("hdr").max_doc_length(), 3);

    // Row 0 ("a b") has token "a" at pos=0, span=0..1 and "b" at pos=1, span=2..3.
    // 1) Mutate "a" to pos=2 (< max_doc_length=3), violating source_start < position.
    // 2) Mutate "b" to pos=0 (< max_doc_length=3), creating distinct consumed terms at ordinal 0.
    for (target_pos, impossible_pos) in [(0u32, 2u32), (1u32, 0u32)] {
        let corrupted = encoded.with_impossible_position_for_test(0, target_pos, impossible_pos);
        let ranges_no_stats = TextIndexRanges::from_archive(&corrupted)
            .expect("readable ranges")
            .with_lengths(None)
            .with_frequencies(None);
        let reopened = ReopenedTextIndex::open(ranges_no_stats, &mut work).expect("open");
        let phrase_q = PreparedText::prepare(Phrase("a b"), false, &mut work).expect("phrase q");

        assert!(
            matches!(
                reopened.count(&phrase_q, &mut work),
                Err(SearchError::Corrupt { .. })
            ),
            "pos {target_pos}->{impossible_pos}: count must fail with Corrupt"
        );
        assert!(
            matches!(
                reopened.matches(&phrase_q, None, &mut work),
                Err(SearchError::Corrupt { .. })
            ),
            "pos {target_pos}->{impossible_pos}: matches must fail with Corrupt"
        );

        let bound = BatchText::bind(&batch, "detail", Phrase("a b"), &mut work).expect("bind");
        work.reset_observations();
        assert!(
            matches!(
                bound.evaluate_detached(12, Some(ranges_no_stats), None, true, &mut work),
                Err(SearchError::Corrupt { .. })
            ),
            "pos {target_pos}->{impossible_pos}: evaluate_detached must fail without fallback"
        );
        let probe = work.observations().expect("probe");
        assert_eq!(
            (
                probe.body_decodes,
                probe.length_reads,
                probe.frequency_reads
            ),
            (0, 0, 0)
        );

        // Positive control: a non-phrase count omitting Positions succeeds cleanly.
        let tok_q = PreparedText::prepare(Token("x"), false, &mut work).expect("tok q");
        let tok_reopen = ReopenedTextIndex::open(ranges_no_stats.with_positions(None), &mut work)
            .expect("open tok");
        assert_eq!(tok_reopen.count(&tok_q, &mut work).expect("tok count"), 1);

        drop((phrase_q, bound, tok_q));
    }

    // Valid repeated-term phrase ("a a") and overlapping multi-clause controls pass.
    let repeated_batch = custom(&[Some("a a"), Some("a")]);
    let repeated_bytes = EncodedTextIndex::encode(&repeated_batch, "detail", 12, &mut work)
        .expect("encode repeated")
        .into_raw_bytes();
    let repeated_reopened =
        ReopenedTextIndex::open_archive(&repeated_bytes, &mut work).expect("open repeated");
    let repeated_q = PreparedText::prepare(Phrase("a a"), false, &mut work).expect("repeated q");
    assert_eq!(
        repeated_reopened
            .count(&repeated_q, &mut work)
            .expect("repeated count"),
        1
    );
    drop(repeated_q);

    let overlap_batch = custom(&[Some("a b a"), Some("b a")]);
    let overlap_bytes = EncodedTextIndex::encode(&overlap_batch, "detail", 12, &mut work)
        .expect("encode overlap")
        .into_raw_bytes();
    let overlap_reopened =
        ReopenedTextIndex::open_archive(&overlap_bytes, &mut work).expect("open overlap");
    for pred in [
        Or(Box::new(Phrase("a b")), Box::new(Phrase("b a"))),
        And(Box::new(Phrase("a b")), Box::new(Token("a"))),
    ] {
        let q = PreparedText::prepare(pred, false, &mut work).expect("overlap q");
        let ans = overlap_reopened
            .matches(&q, None, &mut work)
            .expect("overlap matches");
        assert!(!ans.truth().is_empty());
        drop((q, ans));
    }

    drop(encoded);
    assert_eq!(work.held_bytes(), 0);
}

/// Verifies that [`DetachedPostingReader`] rejects a posting row ID marked null
/// in `Nulls` before yielding the block, releases scratch grants, becomes
/// terminal, and streams valid sparse non-null rows without heap allocations.
///
/// # Panics
///
/// Panics if a null row ID is yielded, grants leak, or valid sparse blocks allocate.
#[test]
fn detached_posting_reader_rejects_null_row_id() {
    let mut work = TextWork::observed(32 << 20);
    let batch = custom(&[None, Some("a")]);
    let encoded = EncodedTextIndex::encode(&batch, "detail", 13, &mut work).expect("encode");
    let ids_range = encoded
        .section_range(TextSection::Ids)
        .expect("ids section");
    let mut corrupted = encoded.into_raw_bytes();
    assert_eq!(
        corrupted[ids_range.start..ids_range.start + 2],
        [0x01, 0x01]
    );
    // Point term "a" at null row 0 and re-sign the block CRC32C so null-row rejection runs.
    corrupted[ids_range.start + 1] = 0x00;
    let resigned_crc = section_block_crc32c(TextSection::Ids, 0, 0, &[0x00]);
    corrupted[ids_range.start + 2..ids_range.end].copy_from_slice(&resigned_crc.to_le_bytes());

    let bad_ranges = TextIndexRanges::from_archive(&corrupted).expect("ranges");
    let reopened = ReopenedTextIndex::open(bad_ranges, &mut work).expect("open");
    let mut reader = reopened
        .posting_reader("a", &mut work)
        .expect("posting reader");
    assert!(matches!(
        reader.next_block(),
        Err(SearchError::Corrupt { .. })
    ));
    assert!(reader.next_block().expect("terminal after error").is_none());
    drop(reader);
    assert_eq!(work.held_bytes(), 0);

    let q = PreparedText::prepare(Token("a"), false, &mut work).expect("q");
    assert!(matches!(
        reopened.count(&q, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    assert!(matches!(
        reopened.matches(&q, None, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    let bound = BatchText::bind(&batch, "detail", Token("a"), &mut work).expect("bind");
    work.reset_observations();
    assert!(matches!(
        bound.evaluate_detached(13, Some(bad_ranges), None, true, &mut work),
        Err(SearchError::Corrupt { .. })
    ));
    assert_eq!(work.observations().expect("obs").body_decodes, 0);
    drop((q, bound));
    assert_eq!(work.held_bytes(), 0);

    // Positive sparse control: non-null rows with gaps stream accurately with zero allocations.
    let sparse = custom(&[
        None,
        Some("a"),
        None,
        None,
        Some("a"),
        Some("b"),
        None,
        Some("a"),
    ]);
    let sparse_bytes = EncodedTextIndex::encode(&sparse, "detail", 13, &mut work)
        .expect("sparse encode")
        .into_raw_bytes();
    let sparse_reopened = ReopenedTextIndex::open_archive(&sparse_bytes, &mut work).expect("open");
    let mut sparse_reader = sparse_reopened
        .posting_reader("a", &mut work)
        .expect("sparse reader");
    let expected = [1u32, 4, 7];
    let mut seen = 0usize;
    let ((), stats) = count_thread_allocation_stats(|| {
        while let Some(block) = sparse_reader.next_block().expect("sparse block") {
            for &id in block {
                assert_eq!(id, expected[seen]);
                seen += 1;
            }
        }
    });
    assert_eq!(seen, expected.len());
    assert_eq!(stats.total_calls(), 0);
    drop(sparse_reader);
    assert_eq!(work.held_bytes(), 0);
}

/// Asserts that every poll interval of raw dictionary key reads stays at or
/// below `1_024` and that total key reads reach `min_total`.
///
/// # Panics
///
/// Panics if any interval exceeds `1_024` or total reads fall below `min_total`.
fn assert_key_read_intervals(intervals: &[usize], min_total: usize, label: &str) {
    let total: usize = intervals.iter().sum();
    assert!(
        total >= min_total,
        "{label}: expected at least {min_total} dictionary key reads, got {total} ({intervals:?})"
    );
    assert!(
        intervals.iter().all(|&n| n <= 1_024),
        "{label}: raw dictionary key reads exceeded 1,024 in an interval: {intervals:?}"
    );
}

/// Verifies `WorkUnit::Terms` metering and bounded interruption across both
/// matching prefix scans and repeated absent-prefix binary searches in a
/// 10,002-key dictionary (`10,001` numbered terms plus `dense`), asserting that
/// per-poll raw dictionary key accesses stay at or below `1,024` during both
/// interrupted runs and complete traversals, plus disabled-diagnostics parity,
/// constrained buffering, and clean reuse.
///
/// # Panics
///
/// Panics if any poll interval exceeds `1_024`, interruption contracts fail,
/// grants leak, or constrained expansion disagrees with exact evaluation.
#[test]
fn detached_prefix_expansion_enforces_terms_work_bound() {
    let tokens: Vec<String> = (0..=10_000).map(|i| format!("dense t{i:05}")).collect();
    let values: Vec<Option<&str>> = tokens.iter().map(|s| Some(s.as_str())).collect();
    let batch = custom(&values);
    let mut work = TextWork::observed(64 << 20);
    let encoded = EncodedTextIndex::encode(&batch, "detail", 14, &mut work).expect("encode");
    let archive_bytes = encoded.into_raw_bytes();
    let dense_stats =
        FieldStats::try_new(10_001, 20_002, &[("dense", 10_001)]).expect("dense stats");

    let absent_terms: Vec<String> = (0..14).map(|i| format!("zzz{i:02}")).collect();
    let absent_pred = balanced_or(absent_terms.iter().map(|s| Prefix(s.as_str())).collect());

    // Positive baseline: 14 absent prefixes sorting past "t10000" exceed 1,024 actual key reads.
    let reopened_base = ReopenedTextIndex::open_archive(&archive_bytes, &mut work).expect("open");
    let absent_q = PreparedText::prepare(absent_pred.clone(), false, &mut work).expect("absent q");
    work.reset_observations();
    let (absent_res, baseline_intervals) =
        observe_dictionary_key_reads_for_test(|| reopened_base.count(&absent_q, &mut work));
    assert_eq!(absent_res.expect("count"), 0);
    assert_key_read_intervals(&baseline_intervals, 1_025, "complete 14 absent prefixes");
    drop(absent_q);
    assert_eq!(work.held_bytes(), 0);

    // Complete uninterrupted traversal of matching Prefix("t") with both
    // observed and disabled diagnostics: every poll interval stays <= 1,024.
    for observed in [true, false] {
        let mut w = if observed {
            TextWork::observed(64 << 20)
        } else {
            TextWork::bounded(64 << 20)
        };
        assert_eq!(w.observations().is_some(), observed);
        let reopened_full = ReopenedTextIndex::open_archive(&archive_bytes, &mut w).expect("open");
        let full_q = PreparedText::prepare(Prefix("t"), false, &mut w).expect("q");
        let (full_res, full_intervals) =
            observe_dictionary_key_reads_for_test(|| reopened_full.count(&full_q, &mut w));
        assert_eq!(full_res.expect("count"), 10_001);
        assert_key_read_intervals(
            &full_intervals,
            10_001,
            if observed {
                "complete Prefix(\"t\") observed"
            } else {
                "complete Prefix(\"t\") disabled diagnostics"
            },
        );
        drop(full_q);
        assert_eq!(w.held_bytes(), 0);
    }

    for deadline in [false, true] {
        // Matching prefix across count, filter, and score: raw dictionary reads <= 1,024.
        for with_stats in [false, true] {
            for op in 0..2 {
                let mut w = TextWork::observed(64 << 20);
                let reopened =
                    ReopenedTextIndex::open_archive(&archive_bytes, &mut w).expect("open");
                let q = PreparedText::prepare(Prefix("t"), with_stats, &mut w).expect("q");
                let before = w.held_bytes();
                interrupt(&mut w, WorkUnit::Terms, deadline);
                let intervals = if with_stats {
                    let (res, iv) = observe_dictionary_key_reads_for_test(|| {
                        reopened.score(&q, &dense_stats, &mut w)
                    });
                    stopped(res, &w, before, WorkUnit::Terms, 1_024, deadline);
                    iv
                } else if op == 0 {
                    let (res, iv) =
                        observe_dictionary_key_reads_for_test(|| reopened.count(&q, &mut w));
                    stopped(res, &w, before, WorkUnit::Terms, 1_024, deadline);
                    iv
                } else {
                    let (res, iv) =
                        observe_dictionary_key_reads_for_test(|| reopened.filter(&q, &mut w));
                    stopped(res, &w, before, WorkUnit::Terms, 1_024, deadline);
                    iv
                };
                assert_key_read_intervals(&intervals, 1, "interrupted Prefix(\"t\")");
                drop(q);
                assert_eq!(w.held_bytes(), 0);
            }
        }

        // 14 absent prefixes sorting beyond every dictionary key under binary search:
        // must interrupt and keep actual raw dictionary key accesses <= 1,024.
        let mut w = TextWork::observed(64 << 20);
        let reopened = ReopenedTextIndex::open_archive(&archive_bytes, &mut w).expect("open");
        let q = PreparedText::prepare(absent_pred.clone(), false, &mut w).expect("absent q");
        let before = w.held_bytes();
        interrupt(&mut w, WorkUnit::Terms, deadline);
        let (res, intervals) = observe_dictionary_key_reads_for_test(|| reopened.count(&q, &mut w));
        stopped(res, &w, before, WorkUnit::Terms, 1_024, deadline);
        assert_key_read_intervals(&intervals, 1, "interrupted 14 absent prefixes");
        drop(q);
        assert_eq!(w.held_bytes(), 0);
    }

    // Constrained buffering (capacity = 8) still yields exact cardinality on reuse.
    let mut recovery = TextWork::observed(64 << 20);
    recovery.limit_expansion_terms_for_test(Some(8));
    let reopened = ReopenedTextIndex::open_archive(&archive_bytes, &mut recovery).expect("open");
    let narrowed_q = PreparedText::prepare(Prefix("t000"), false, &mut recovery).expect("q");
    let (narrowed_res, narrowed_intervals) =
        observe_dictionary_key_reads_for_test(|| reopened.count(&narrowed_q, &mut recovery));
    assert_eq!(narrowed_res.expect("count"), 100);
    assert_key_read_intervals(&narrowed_intervals, 100, "constrained Prefix(\"t000\")");
    let bound = BatchText::bind(&batch, "detail", Prefix("t000"), &mut recovery).expect("bind");
    let exact = bound.exact(None, &mut recovery).expect("exact");
    let exact_count = exact.truth().iter().filter(|t| **t == Some(true)).count() as u64;
    assert_eq!(exact_count, 100);
    drop((narrowed_q, bound, exact));
    assert_eq!(recovery.held_bytes(), 0);
}

/// Flips one bit in a dictionary page key and verifies lazy per-page CRC32C fails
/// [`SearchError::Corrupt`] on the damaged page while leaving higher pages isolated.
///
/// # Panics
///
/// Panics if tampering succeeds, leaks held bytes, or breaks untouched page isolation.
#[test]
fn detached_dictionary_page_crc32c_detects_bitflip_and_isolates_pages() {
    let mut work = TextWork::observed(32 << 20);
    // Build > 192 distinct terms (4 dictionary pages of 64 terms: 0..64, 64..128, 128..192, 192..220).
    let mut owned_terms: Vec<String> = Vec::with_capacity(220);
    owned_terms.push("alpha".to_owned());
    for i in 1..220 {
        owned_terms.push(format!("k{i:04}"));
    }
    let refs: Vec<Option<&str>> = owned_terms.iter().map(|s| Some(s.as_str())).collect();
    let batch = custom(&refs);
    let encoded = EncodedTextIndex::encode(&batch, "detail", 41, &mut work).expect("encode");
    let key_bounds = dictionary_key_bounds(&encoded);
    let raw = encoded.into_raw_bytes();

    // Flip 1 bit in "alpha" (page 0: 'a' -> 'c', making "alphc" valid UTF-8 and still < "k0001")!
    let mut bad_p0 = raw.clone();
    let alpha_pos = bad_p0[key_bounds.0..key_bounds.1]
        .windows(5)
        .position(|w| w == b"alpha")
        .expect("alpha key bytes");
    bad_p0[key_bounds.0 + alpha_pos + 4] ^= 0x02;

    let reopened =
        ReopenedTextIndex::open_archive(&bad_p0, &mut work).expect("O(1) open ignores key bytes");
    let q_alpha = PreparedText::prepare(Token("alpha"), false, &mut work).expect("prep alpha");
    assert!(matches!(
        reopened.evaluate_sparse(&q_alpha, None, false, &mut work, |_, _| Ok(true)),
        Err(SearchError::Corrupt { .. })
    ));

    // Querying a term on untouched pages 2..3 ("k0195") does not touch page 0 and succeeds cleanly.
    let q_high = PreparedText::prepare(Token("k0195"), false, &mut work).expect("prep k0195");
    let ok = reopened
        .evaluate_sparse(&q_high, None, false, &mut work, |_, _| Ok(true))
        .expect("untouched dictionary pages remain isolated");
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].slot, 195);
    drop((ok, q_alpha, q_high));
    assert_eq!(work.held_bytes(), 0);
}
