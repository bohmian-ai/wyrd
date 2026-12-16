//! Failure atomicity, admission accounting, interruption bounds, and merge-ownership acceptance
//! tests (Scenario 3) for span-candidate search.

use arrow::array::FixedSizeBinaryArray;
use arrow::datatypes::{DataType, Field as ArrowField, Schema};
use arrow::record_batch::RecordBatch;
use tokio_util::sync::CancellationToken;

use super::search::{
    CandidateError, Field, Mode, PartKind, SearchRequest, observe_max_literal_window_bytes_for_test,
};
use super::search_acceptance::{
    Won, candidates, check, each, eligible, find, parts, request, stats, want, won,
};
use super::search_controls::{
    ESCAPED, ESCAPED_TEXT, FORMS, Form, LONG_HIT, Row, assert_admitted_before_growth, column,
    damaged_after_items, encode, history, long_text, message, observed, project, read_work, row,
    short_grants, single, text_part, text_work,
};
use super::{HistoryError, HistoryRegion, HistoryWork};
use crate::vortex::text::{BatchText, FieldStats, Predicate, SearchError, TextWork, WorkUnit};

/// Replace the named identifier column of `batch` with `array` of any width and nullability.
fn with_id_column(batch: &RecordBatch, name: &str, array: FixedSizeBinaryArray) -> RecordBatch {
    let schema = batch.schema();
    let index = schema.index_of(name).expect("identifier column");
    let mut fields: Vec<ArrowField> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    fields[index] = ArrowField::new(name, DataType::FixedSizeBinary(array.value_length()), true);
    let mut columns = batch.columns().to_vec();
    columns[index] = std::sync::Arc::new(array);
    RecordBatch::try_new(std::sync::Arc::new(Schema::new(fields)), columns)
        .expect("replaced column")
}

/// Remove the named column from `batch`.
fn without_column(batch: &RecordBatch, name: &str) -> RecordBatch {
    let index = batch.schema().index_of(name).expect("column");
    let keep: Vec<usize> = (0..batch.num_columns()).filter(|i| *i != index).collect();
    batch.project(&keep).expect("projection")
}

/// One span per distinct text: `count` spans whose only match is `a t<n>` in part `part`.
fn many(count: usize, marker: &str, part: usize) -> Vec<Row> {
    (0..count)
        .map(|n| {
            let mut texts = vec!["zz".to_owned(); 2];
            texts[part] = format!("a {marker}{n}");
            let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
            row(n, Some(parts(&texts)), None)
        })
        .collect()
}

/// Missing evidence, malformed inputs, invalid splits, and incompatible merges fail atomically
/// and leave the works reusable.
#[test]
fn reject_missing_evidence() {
    use Predicate::Any;
    let token = CancellationToken::new();
    let population = stats(1, 2);
    let any = || Any(&["a", "b"], 1);
    let rows = vec![
        row(0, Some(parts(&["a", "b"])), None),
        row(1, Some(parts(&["c", "a"])), None),
        row(2, Some(parts(&["b"])), None),
    ];
    let batch = project(&rows);
    for form in FORMS {
        let region = encode(&batch, form, &token);
        let (filtered, filter_text, _r) = find(&region, request(Mode::Filter(any())), &token);
        let (ranked, rank_text, _r2) =
            find(&region, request(Mode::Rank(any(), &population)), &token);
        assert_eq!(observed(&filter_text).scored_candidates, 0);
        assert!(observed(&rank_text).scored_candidates > 0);
        let plain: Vec<_> = won(&ranked)
            .into_iter()
            .map(|w| Won { score: None, ..w })
            .collect();
        check(
            &won(&filtered),
            &plain,
            "filter returns the ranked candidates unscored",
        );
        assert!(won(&filtered).iter().all(|w| w.score.is_none()));
        assert!(rank_text.held_bytes() > 0, "live result charges");
        drop((filtered, ranked));
        assert_eq!((filter_text.held_bytes(), rank_text.held_bytes()), (0, 0));

        let partial = FieldStats::try_new(3, 3, &[("b", 2)]).expect("population");
        let mut read = read_work(&token);
        let mut text = text_work(64 << 20, &token);
        let missing = region.search(request(Mode::Rank(any(), &partial)), &mut read, &mut text);
        assert!(matches!(
            missing,
            Err(CandidateError::Search(SearchError::Invalid { .. }))
        ));
        assert_eq!(text.held_bytes(), 0);

        let split_b = encode(&project(&[row(0, Some(parts(&["b"])), None)]), form, &token);
        let split_a = encode(&project(&[row(0, Some(parts(&["a"])), None)]), form, &token);
        let ok_b = split_b
            .search(request(Mode::Rank(any(), &partial)), &mut read, &mut text)
            .expect("split b has its key");
        let err_a = split_a.search(request(Mode::Rank(any(), &partial)), &mut read, &mut text);
        assert!(matches!(
            err_a,
            Err(CandidateError::Search(SearchError::Invalid { .. }))
        ));
        drop(ok_b);
        assert_eq!(text.held_bytes(), 0);

        let empty = region.search(request(Mode::Literal("")), &mut read, &mut text);
        assert!(matches!(
            empty,
            Err(CandidateError::Search(SearchError::Invalid { .. }))
        ));
        assert_eq!(text.held_bytes(), 0);
        let after = region
            .search(
                request(Mode::Rank(any(), &population)),
                &mut read,
                &mut text,
            )
            .expect("same works after refused requests");
        assert_eq!(after.len(), 3);
        drop(after);
        assert_eq!(text.held_bytes(), 0);
        assert_eq!(read.held_bytes(), 0);

        let (in_filter, in_text, _) = find(&region, request(Mode::Filter(any())), &token);
        let (out_filter, out_text, _) = find(
            &region,
            SearchRequest {
                field: Field::Output,
                ..request(Mode::Filter(any()))
            },
            &token,
        );
        let mut merge_work = text_work(64 << 20, &token);
        assert!(matches!(
            in_filter.merge(out_filter, &mut merge_work),
            Err(CandidateError::Search(SearchError::Invalid { .. }))
        ));
        assert_eq!(
            (
                in_text.held_bytes(),
                out_text.held_bytes(),
                merge_work.held_bytes()
            ),
            (0, 0, 0)
        );

        let (f_side, ft, _) = find(&region, request(Mode::Filter(any())), &token);
        let (r_side, rt, _) = find(&region, request(Mode::Rank(any(), &population)), &token);
        assert!(matches!(
            f_side.merge(r_side, &mut merge_work),
            Err(CandidateError::Search(SearchError::Invalid { .. }))
        ));
        assert_eq!(
            (ft.held_bytes(), rt.held_bytes(), merge_work.held_bytes()),
            (0, 0, 0)
        );

        let (f_side2, ft2, _) = find(&region, request(Mode::Filter(any())), &token);
        let (l_side, lt, _) = find(&region, request(Mode::Literal("a")), &token);
        assert!(matches!(
            f_side2.merge(l_side, &mut merge_work),
            Err(CandidateError::Search(SearchError::Invalid { .. }))
        ));
        assert_eq!(
            (ft2.held_bytes(), lt.held_bytes(), merge_work.held_bytes()),
            (0, 0, 0)
        );
    }

    let one = project(&rows[..1]);
    for (col_name, valid_width) in [("span_id", 8i32), ("trace_id", 16i32)] {
        for (label, replacement) in [
            ("absent", None),
            (
                "null",
                Some(
                    FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                        [None::<Vec<u8>>].into_iter(),
                        valid_width,
                    )
                    .expect("null"),
                ),
            ),
            (
                "wrong width",
                Some(FixedSizeBinaryArray::try_from_iter([[1u8; 4]].into_iter()).expect("narrow")),
            ),
        ] {
            let damaged = replacement.map_or_else(
                || without_column(&one, col_name),
                |array| with_id_column(&one, col_name, array),
            );
            for form in FORMS {
                let region = encode(&damaged, form, &token);
                let (mut read, mut text) = (read_work(&token), text_work(64 << 20, &token));
                let outcome = region.search(request(Mode::Filter(any())), &mut read, &mut text);
                assert!(
                    matches!(
                        outcome,
                        Err(CandidateError::History(HistoryError::Input { .. }))
                    ),
                    "{col_name} {label} {form:?}"
                );
                assert_eq!(text.held_bytes(), 0, "{col_name} {label} {form:?}");
            }
        }
    }
}

/// Every failure discards the whole partial result, releases what the call held and leaves the
/// works and region usable, on the producer's own failure paths as well as the consumer's.
#[test]
fn discard_results_on_failure() {
    use Predicate::{Any, Token};
    let live = CancellationToken::new();
    let user = Some("user");
    let population = stats(1, 2);
    let any = || Any(&["a", "b"], 1);
    let rows = vec![
        row(0, Some(parts(&["a", "b"])), None),
        row(1, Some(parts(&["c", "a"])), None),
        row(2, Some(parts(&["b"])), None),
    ];
    let batch = project(&rows);
    let rank = || request(Mode::Rank(any(), &population));

    let fallback = encode(&batch, Form::Fallback, &live);
    let (expected_rank, _er) = candidates(&rows, Form::Fallback, rank(), &live);
    let stop = CancellationToken::new();
    let mut read = read_work(&stop);
    read.cancel_at_canonical_row_for_test(0);
    let mut text = text_work(64 << 20, &stop);
    let cancelled = fallback.search(rank(), &mut read, &mut text);
    assert!(matches!(
        cancelled,
        Err(CandidateError::History(HistoryError::Cancelled { .. }))
    ));
    assert_eq!((text.held_bytes(), read.held_bytes()), (0, 0));
    let fresh = CancellationToken::new();
    let (retried, _keep) = candidates(&rows, Form::Fallback, rank(), &fresh);
    check(
        &won(&retried),
        &won(&expected_rank),
        "retry after canonical cancel",
    );

    let (damaged, intact_batch) = damaged_after_items(&live);
    let needles = || {
        [
            request(Mode::Filter(Token("needle"))),
            request(Mode::Literal("needle")),
        ]
    };
    let mut read = read_work(&live);
    let mut text = text_work(64 << 20, &live);
    for search in needles() {
        let literal = matches!(search.mode, Mode::Literal(_));
        let failed = damaged.search(search, &mut read, &mut text);
        assert!(
            matches!(
                failed,
                Err(CandidateError::History(HistoryError::Corrupt { .. }))
            ),
            "literal {literal}: a damaged row after valid items fails the whole search"
        );
        assert_eq!((text.held_bytes(), read.held_bytes()), (0, 0));
    }
    let intact = encode(&intact_batch, Form::Committed, &live);
    for search in needles() {
        let found = intact
            .search(search, &mut read, &mut text)
            .expect("an intact region on the same works");
        check(
            &won(&found),
            &each(
                3,
                Field::Input,
                user,
                PartKind::Text,
                (0, 0),
                Some(0..6),
                "needle",
            ),
            "after corruption",
        );
    }
    assert_eq!(text.held_bytes(), 0);

    let canonical = encode(&intact_batch, Form::Fallback, &live);
    for grant in short_grants(&canonical, &live) {
        let mut short = HistoryWork::observed_with(grant, 0, live.clone());
        let mut text = text_work(64 << 20, &live);
        let refused = canonical.search(
            request(Mode::Filter(Token("needle"))),
            &mut short,
            &mut text,
        );
        assert!(
            matches!(
                refused,
                Err(CandidateError::History(HistoryError::Resource { .. }))
            ),
            "grant {grant}"
        );
        assert_eq!(
            (text.held_bytes(), short.held_bytes()),
            (0, 0),
            "grant {grant}"
        );
        let mut funded = read_work(&live);
        let found = canonical
            .search(
                request(Mode::Filter(Token("needle"))),
                &mut funded,
                &mut text,
            )
            .expect("an adequately funded retry");
        assert_eq!(found.len(), 3);
    }

    let escaped = encode(
        &project(&[row(0, Some(ESCAPED.to_owned()), None)]),
        Form::Fallback,
        &live,
    );
    let mut read = read_work(&live);
    let mut text = text_work(64 << 20, &live);
    let found = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("escaped text");
    let loan = read.held_bytes();
    assert!(loan > 0);
    drop(found);
    let mut small = text_work(0, &live);
    let refused = escaped.search(
        request(Mode::Filter(Token("needle"))),
        &mut read,
        &mut small,
    );
    assert!(matches!(
        refused,
        Err(CandidateError::Search(SearchError::Resource { .. }))
    ));
    assert_eq!(small.held_bytes(), 0);
    assert_eq!(
        read.held_bytes(),
        0,
        "pre-scan compile refusal releases the prior escape loan"
    );

    let reacquired = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("re-acquire escape loan");
    assert_eq!(read.held_bytes(), loan);
    drop(reacquired);
    let mut small_lit = text_work(0, &live);
    let refused_lit = escaped.search(request(Mode::Literal("needle")), &mut read, &mut small_lit);
    assert!(matches!(
        refused_lit,
        Err(CandidateError::Search(SearchError::Resource { .. }))
    ));
    assert_eq!(small_lit.held_bytes(), 0);
    assert_eq!(
        read.held_bytes(),
        loan,
        "post-occurrences literal refusal preserves the active escape loan"
    );

    let mut denied_out = text_work(64 << 20, &live);
    denied_out.refuse_next_output_reservation_for_test();
    let refused_out = escaped.search(
        request(Mode::Filter(Token("needle"))),
        &mut read,
        &mut denied_out,
    );
    assert!(matches!(
        refused_out,
        Err(CandidateError::Search(SearchError::Resource { .. }))
    ));
    assert_eq!(denied_out.held_bytes(), 0);
    assert_eq!(
        read.held_bytes(),
        loan,
        "post-occurrences output refusal preserves the active escape loan"
    );

    let found = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("retry after the refusal");
    assert_eq!(found.len(), 1);
    drop(found);
    assert_eq!(text.held_bytes(), 0);

    let big = FieldStats::try_new(2100, 4200, &[("a", 2100)]).expect("population");
    let big_rows = many(2100, "t", 0);
    let ranked_many = || request(Mode::Rank(Token("a"), &big));
    for form in FORMS {
        let big_region = encode(&project(&big_rows), form, &live);
        let (uninterrupted, u_text, _u_read) = find(&big_region, ranked_many(), &live);
        let uninterrupted_scored = observed(&u_text).scored_candidates;
        let stop = CancellationToken::new();
        let mut read = read_work(&stop);
        let mut text = text_work(64 << 20, &stop);
        text.cancel_after_first_unit_for_test(WorkUnit::Candidates);
        let interrupted = big_region.search(ranked_many(), &mut read, &mut text);
        assert!(matches!(
            interrupted,
            Err(CandidateError::Search(SearchError::Cancelled { .. }))
        ));
        let probe = observed(&text);
        assert_eq!(probe.injected_after(WorkUnit::Candidates), Some(1));
        assert!(
            (1..=WorkUnit::Candidates.limit()).contains(&probe.scored_candidates),
            "scored_candidates={}",
            probe.scored_candidates
        );
        assert!(
            probe.scored_candidates < uninterrupted_scored,
            "{} >= {uninterrupted_scored}",
            probe.scored_candidates
        );
        assert!(
            probe
                .intervals_including_exit(WorkUnit::Candidates)
                .iter()
                .all(|n| *n <= WorkUnit::Candidates.limit())
        );
        assert_admitted_before_growth(probe);
        assert_eq!((text.held_bytes(), read.held_bytes()), (0, 0));
        let fresh = CancellationToken::new();
        let mut read = read_work(&fresh);
        let mut text = text_work(64 << 20, &fresh);
        let whole = big_region
            .search(ranked_many(), &mut read, &mut text)
            .expect("a new token reuses the region");
        check(
            &won(&whole),
            &won(&uninterrupted),
            "retry matches uninterrupted",
        );
    }

    let long = long_text();
    let late = want(
        0,
        Field::Input,
        user,
        PartKind::Text,
        (0, 0),
        Some(LONG_HIT..LONG_HIT + 6),
        &long,
    );
    for form in FORMS {
        let region = single(&long, form, &live);
        let literal = || request(Mode::Literal("needle"));
        let mut read = read_work(&live);
        let mut text = text_work(64 << 20, &live);
        let found = region
            .search(literal(), &mut read, &mut text)
            .expect("the whole scan completes");
        check(&won(&found), std::slice::from_ref(&late), "late hit");
        let whole = observed(&text).completed_units(WorkUnit::InputBytes);
        assert!(whole > LONG_HIT, "{form:?}: the scan was metered, {whole}");
        drop(found);
        assert_eq!(text.held_bytes(), 0);

        let mut expiring = text_work(64 << 20, &live);
        expiring.expire_after_first_unit_for_test(WorkUnit::InputBytes);
        let expired = region.search(literal(), &mut read, &mut expiring);
        assert!(
            matches!(
                expired,
                Err(CandidateError::Search(SearchError::Deadline { .. }))
            ),
            "{form:?}"
        );
        let probe = observed(&expiring);
        assert!(probe.injected_after(WorkUnit::InputBytes).is_some());
        let done = probe.completed_units(WorkUnit::InputBytes);
        assert!(done > 0 && done < whole, "{form:?}: {done} of {whole}");
        assert!(
            probe
                .intervals_including_exit(WorkUnit::InputBytes)
                .iter()
                .all(|n| *n <= WorkUnit::InputBytes.limit())
        );
        assert_admitted_before_growth(probe);
        assert_eq!((expiring.held_bytes(), read.held_bytes()), (0, 0));
        let mut retry = text_work(64 << 20, &live);
        let found = region
            .search(literal(), &mut read, &mut retry)
            .expect("a fresh work on the same region");
        check(&won(&found), std::slice::from_ref(&late), "retry");
    }
}

/// Measured memory cost of one search while its returned [`Candidates`] lives.
struct Cost {
    /// Highest `TextWork` held bytes observed during the search (setup + evaluation + result).
    peak: usize,
    /// Live `TextWork` held bytes remaining while the returned `Candidates` is alive.
    live: usize,
    /// Sum of winning `text` and `role` UTF-8 byte lengths retained in `Candidates`.
    retained: usize,
}

/// Search `rows` and measure the cost of the result while it is alive.
fn cost(rows: &[Row], form: Form, request: SearchRequest<'_>, token: &CancellationToken) -> Cost {
    let region = encode(&project(rows), form, token);
    let (found, text, _read) = find(&region, request, token);
    let probe = observed(&text);
    assert_admitted_before_growth(probe);
    Cost {
        peak: probe.peak_bytes,
        live: text.held_bytes(),
        retained: found
            .iter()
            .map(|c| c.text().len() + c.role().map_or(0, str::len))
            .sum(),
    }
}

/// Ten spans whose input repeats one eligible message `times` times.
fn multiplied(times: usize) -> Vec<Row> {
    let repeats = vec![message(Some("user"), vec![text_part("needle shared")]); times];
    (0..10)
        .map(|n| row(n, Some(history(&repeats)), None))
        .collect()
}

/// Ten spans each with one unique winning text of at least `pad` bytes.
fn padded(pad: usize) -> Vec<Row> {
    (0..10)
        .map(|n| {
            let text = format!("needle {n} {}", "x".repeat(pad));
            row(n, Some(parts(&[text.as_str()])), None)
        })
        .collect()
}

/// Refuse a search under `grant` before any growth and recover on the same read work.
fn refuse_then_recover<'r>(
    region: &HistoryRegion,
    request: impl Fn() -> SearchRequest<'r>,
    grant: usize,
    token: &CancellationToken,
) {
    let mut read = read_work(token);
    let mut work = text_work(grant, token);
    let result = region.search(request(), &mut read, &mut work);
    assert!(
        matches!(
            result,
            Err(CandidateError::Search(SearchError::Resource { .. }))
        ),
        "grant {grant}"
    );
    assert!(observed(&work).refusals > 0, "grant {grant}");
    assert_admitted_before_growth(observed(&work));
    assert_eq!(
        (work.held_bytes(), read.held_bytes()),
        (0, 0),
        "grant {grant}"
    );
    let mut ample = text_work(64 << 20, token);
    let found = region
        .search(request(), &mut read, &mut ample)
        .expect("the same read work after a refusal");
    assert_eq!(found.len(), 10);
}

/// Charge every byte a search holds, at the growth that causes it, before allocating.
#[test]
fn charge_every_candidate_growth() {
    use Predicate::Token;
    let token = CancellationToken::new();
    let population = FieldStats::try_new(100, 400, &[("needle", 10)]).expect("population");
    let ranked = || request(Mode::Rank(Token("needle"), &population));
    for form in FORMS {
        let few = cost(&multiplied(1), form, ranked(), &token);
        let many = cost(&multiplied(40), form, ranked(), &token);
        assert!(
            many.peak > few.peak,
            "{form:?}: occurrence associations must be admitted ({} <= {})",
            many.peak,
            few.peak
        );
        let region = encode(&project(&multiplied(40)), form, &token);
        for grant in [
            few.peak,
            usize::midpoint(few.peak, many.peak),
            many.peak - 1,
        ] {
            refuse_then_recover(&region, ranked, grant, &token);
        }

        let (short, long) = (
            cost(&padded(8), form, ranked(), &token),
            cost(&padded(4000), form, ranked(), &token),
        );
        assert!(long.retained >= short.retained + 10 * (4000 - 8));
        assert!(short.live >= short.retained, "{form:?}");
        assert!(
            long.live >= long.retained,
            "{form:?}: winner bytes are charged"
        );
        assert!(
            long.live + short.retained >= short.live + long.retained,
            "{form:?}: the live charge follows the unique winning payload"
        );
        assert!(long.peak > short.peak, "{form:?}");

        let region = encode(&project(&padded(4000)), form, &token);
        let (distinct, _) = eligible(&region, &token);
        let values: Vec<&str> = distinct.iter().map(String::as_str).collect();
        let direct = column(&values);
        let mut alone = text_work(64 << 20, &token);
        let bound = BatchText::bind(&direct, "text", Token("needle"), &mut alone).expect("bind");
        drop(
            bound
                .exact(Some(&population), &mut alone)
                .expect("evaluator alone"),
        );
        let (alone_peak, alone_growths) = (observed(&alone).peak_bytes, observed(&alone).growths);
        drop(bound);
        let (found, counted, _read) = find(&region, ranked(), &token);
        assert!(
            long.peak > alone_peak,
            "{form:?}: winner storage must be admitted above the evaluator's own need"
        );
        assert!(observed(&counted).growths > alone_growths, "{form:?}");
        drop(found);
        let grants = [
            0,
            long.peak / 8,
            long.peak / 4,
            long.peak / 2,
            alone_peak,
            usize::midpoint(alone_peak, long.peak),
            long.peak - 1,
        ];
        assert!(grants.iter().any(|g| *g >= alone_peak && *g < long.peak));
        for grant in grants {
            refuse_then_recover(&region, ranked, grant, &token);
        }

        let mut read = read_work(&token);
        let mut text = text_work(64 << 20, &token);
        let claim = text
            .reserve_for_test((64 << 20) - (long.peak - 1))
            .expect("leave one byte short");
        let held = text.held_bytes();
        text.reset_observations();
        let refused = region.search(ranked(), &mut read, &mut text);
        assert!(matches!(
            refused,
            Err(CandidateError::Search(SearchError::Resource { .. }))
        ));
        assert!(observed(&text).refusals > 0);
        assert_admitted_before_growth(observed(&text));
        assert_eq!(text.held_bytes(), held);
        drop(claim);
        let retried = region
            .search(ranked(), &mut read, &mut text)
            .expect("same works after release");
        assert_eq!(retried.len(), 10);
        drop(retried);
        assert_eq!((text.held_bytes(), read.held_bytes()), (0, 0));
    }

    let mut uncharged = text_work(1 << 20, &token);
    uncharged.exercise_uncharged_growth_for_test();
    assert_eq!(observed(&uncharged).unadmitted_growths, 1);

    let mut denied = text_work(64 << 20, &token);
    let region = encode(&project(&padded(8)), Form::Committed, &token);
    let mut read = read_work(&token);
    denied.refuse_next_output_reservation_for_test();
    let refused = region.search(ranked(), &mut read, &mut denied);
    assert!(matches!(
        refused,
        Err(CandidateError::Search(SearchError::Resource { .. }))
    ));
    assert!(observed(&denied).output_refusals > 0);
    assert_admitted_before_growth(observed(&denied));
    assert_eq!(denied.held_bytes(), 0);

    let mut lit_denied = text_work(64 << 20, &token);
    lit_denied.refuse_next_output_reservation_for_test();
    let lit_refused = region.search(request(Mode::Literal("needle")), &mut read, &mut lit_denied);
    assert!(matches!(
        lit_refused,
        Err(CandidateError::Search(SearchError::Resource { .. }))
    ));
    let lit_probe = observed(&lit_denied);
    assert!(
        lit_probe.completed_units(WorkUnit::InputBytes) > 0,
        "literal scan ran before candidate output reservation was refused"
    );
    assert_eq!(lit_probe.output_refusals, 1);
    assert_admitted_before_growth(lit_probe);
    assert_eq!(lit_denied.held_bytes(), 0);
    let lit_ok = region
        .search(request(Mode::Literal("needle")), &mut read, &mut lit_denied)
        .expect("literal retry after output refusal");
    assert_eq!(lit_ok.len(), 10);
    assert_eq!(lit_denied.scratch_held_bytes(), 0);
    assert_eq!(lit_denied.output_held_bytes(), lit_denied.held_bytes());
    assert!(lit_denied.output_held_bytes() > 0);
    drop(lit_ok);
    assert_eq!(lit_denied.held_bytes(), 0);

    for (mode_label, req) in [
        ("filter", request(Mode::Filter(Token("needle")))),
        ("rank", ranked()),
        ("literal", request(Mode::Literal("needle"))),
    ] {
        let (res, res_text, _res_read) = find(&region, req, &token);
        assert_eq!(res_text.scratch_held_bytes(), 0, "{mode_label}");
        assert_eq!(
            res_text.output_held_bytes(),
            res_text.held_bytes(),
            "{mode_label}"
        );
        assert!(res_text.output_held_bytes() > 0, "{mode_label}");
        drop(res);
        assert_eq!(res_text.held_bytes(), 0, "{mode_label}");
    }
}

/// A merge consumes both inputs: charges stay live with the result, an interruption keeps none,
/// and each side's history work is independent of the merge.
#[test]
fn merge_candidates_from_both_inputs() {
    use Predicate::Token;
    let live = CancellationToken::new();
    let big = FieldStats::try_new(2100, 4200, &[("a", 2100)]).expect("population");
    let rank = || request(Mode::Rank(Token("a"), &big));
    let winning = encode(&project(&many(2100, "t", 0)), Form::Committed, &live);
    let losing = encode(&project(&many(2100, "u", 1)), Form::Committed, &live);
    let expected: Vec<Won> = (0..2100)
        .map(|n| Won {
            score: Some((1.0 + 0.5 / 2100.5f64).ln()),
            ..want(
                n,
                Field::Input,
                Some("user"),
                PartKind::Text,
                (0, 0),
                Some(0..1),
                &format!("a t{n}"),
            )
        })
        .collect();
    let produce = |token: &CancellationToken| {
        let mut left = (read_work(token), text_work(64 << 20, token));
        let mut right = (read_work(token), text_work(64 << 20, token));
        let first = winning
            .search(rank(), &mut left.0, &mut left.1)
            .expect("left");
        let second = losing
            .search(rank(), &mut right.0, &mut right.1)
            .expect("right");
        assert!(
            left.1.held_bytes() > 0 && right.1.held_bytes() > 0,
            "live result charges"
        );
        (first, second, left, right)
    };

    let stop = CancellationToken::new();
    let (first, second, left, right) = produce(&stop);
    let mut worker = text_work(64 << 20, &stop);
    worker.cancel_after_first_unit_for_test(WorkUnit::Candidates);
    let broken = first.merge(second, &mut worker);
    assert!(matches!(
        broken,
        Err(CandidateError::Search(SearchError::Cancelled { .. }))
    ));
    let probe = observed(&worker);
    assert_eq!(probe.injected_after(WorkUnit::Candidates), Some(1));
    let done = probe.completed_units(WorkUnit::Candidates);
    assert!((1..=WorkUnit::Candidates.limit()).contains(&done), "{done}");
    assert!(
        probe
            .intervals_including_exit(WorkUnit::Candidates)
            .iter()
            .all(|n| *n <= WorkUnit::Candidates.limit())
    );
    assert_eq!(
        (
            worker.held_bytes(),
            left.1.held_bytes(),
            right.1.held_bytes()
        ),
        (0, 0, 0),
        "no pool keeps a partial result"
    );
    assert_eq!((left.0.held_bytes(), right.0.held_bytes()), (0, 0));

    let fresh = CancellationToken::new();
    let (first, second, left, right) = produce(&fresh);
    let mut worker = text_work(64 << 20, &fresh);
    let both = first
        .merge(second, &mut worker)
        .expect("merge on a new token");
    check(&won(&both), &expected, "merged winners");
    assert_eq!(
        observed(&worker).completed_units(WorkUnit::Candidates),
        4200,
        "every candidate of both inputs was metered"
    );
    assert_eq!(worker.scratch_held_bytes(), 0);
    assert_eq!(worker.output_held_bytes(), worker.held_bytes());
    assert!(
        left.1.held_bytes() + right.1.held_bytes() + worker.held_bytes() > 0,
        "the result's charges stay outstanding in some pool while it lives"
    );
    drop(both);
    assert_eq!(
        (
            worker.held_bytes(),
            left.1.held_bytes(),
            right.1.held_bytes()
        ),
        (0, 0, 0),
        "dropping the result releases every charge"
    );
    assert_eq!((left.0.held_bytes(), right.0.held_bytes()), (0, 0));

    let (first_ref, second_ref, left_ref, right_ref) = produce(&fresh);
    let mut merge_denied = text_work(64 << 20, &fresh);
    merge_denied.refuse_next_output_reservation_for_test();
    let merge_refused = first_ref.merge(second_ref, &mut merge_denied);
    assert!(matches!(
        merge_refused,
        Err(CandidateError::Search(SearchError::Resource { .. }))
    ));
    let merge_probe = observed(&merge_denied);
    assert_eq!(merge_probe.completed_units(WorkUnit::Candidates), 4200);
    assert_eq!(merge_probe.output_refusals, 1);
    assert_admitted_before_growth(merge_probe);
    assert_eq!(
        (
            merge_denied.held_bytes(),
            left_ref.1.held_bytes(),
            right_ref.1.held_bytes()
        ),
        (0, 0, 0)
    );
    let (first_retry, second_retry, _, _) = produce(&fresh);
    let merge_retried = first_retry
        .merge(second_retry, &mut merge_denied)
        .expect("merge retry after output refusal");
    check(&won(&merge_retried), &expected, "merge retry");
    drop(merge_retried);
    assert_eq!(merge_denied.held_bytes(), 0);

    let stop_left = CancellationToken::new();
    let empty_region = encode(
        &project(&[row(0, Some(parts(&["zz"])), None)]),
        Form::Committed,
        &stop_left,
    );
    let mut left_read = read_work(&stop_left);
    let mut left_text = text_work(64 << 20, &stop_left);
    let heavy_left = winning
        .search(rank(), &mut left_read, &mut left_text)
        .expect("left");
    let mut empty_read = read_work(&stop_left);
    let mut empty_text = text_work(64 << 20, &stop_left);
    let empty_right = empty_region
        .search(rank(), &mut empty_read, &mut empty_text)
        .expect("empty");
    let mut left_worker = text_work(64 << 20, &stop_left);
    left_worker.cancel_after_first_unit_for_test(WorkUnit::Candidates);
    let left_broken = heavy_left.merge(empty_right, &mut left_worker);
    assert!(matches!(
        left_broken,
        Err(CandidateError::Search(SearchError::Cancelled { .. }))
    ));
    let left_done = observed(&left_worker).completed_units(WorkUnit::Candidates);
    assert!(
        (1..=WorkUnit::Candidates.limit()).contains(&left_done),
        "{left_done}"
    );
    assert_eq!(
        (
            left_worker.held_bytes(),
            left_text.held_bytes(),
            empty_text.held_bytes()
        ),
        (0, 0, 0)
    );

    let stop_right = CancellationToken::new();
    let empty_left_region = encode(
        &project(&[row(0, Some(parts(&["zz"])), None)]),
        Form::Committed,
        &stop_right,
    );
    let mut empty_left_read = read_work(&stop_right);
    let mut empty_left_text = text_work(64 << 20, &stop_right);
    let empty_left = empty_left_region
        .search(rank(), &mut empty_left_read, &mut empty_left_text)
        .expect("empty left");
    let mut right_read = read_work(&stop_right);
    let mut right_text = text_work(64 << 20, &stop_right);
    let heavy_right = losing
        .search(rank(), &mut right_read, &mut right_text)
        .expect("heavy right");
    let mut right_worker = text_work(64 << 20, &stop_right);
    right_worker.cancel_after_first_unit_for_test(WorkUnit::Candidates);
    let right_broken = empty_left.merge(heavy_right, &mut right_worker);
    assert!(matches!(
        right_broken,
        Err(CandidateError::Search(SearchError::Cancelled { .. }))
    ));
    let right_done = observed(&right_worker).completed_units(WorkUnit::Candidates);
    assert!(
        (1..=WorkUnit::Candidates.limit()).contains(&right_done),
        "{right_done}"
    );
    assert_eq!(
        (
            right_worker.held_bytes(),
            empty_left_text.held_bytes(),
            right_text.held_bytes()
        ),
        (0, 0, 0)
    );
}

/// Repeated distinct text across many spans is still bounded during candidate reduction, and a
/// multi-byte UTF-8 scalar crossing the input-byte boundary never stalls literal scanning.
#[test]
fn bounded_work_in_reduction_and_multibyte_literal_scan() {
    use Predicate::Token;
    let live = CancellationToken::new();
    let repeated_rows: Vec<Row> = (0..2100)
        .map(|n| row(n, Some(parts(&["needle shared"])), None))
        .collect();
    let region = encode(&project(&repeated_rows), Form::Committed, &live);
    for mode_is_literal in [false, true] {
        let req = || {
            if mode_is_literal {
                request(Mode::Literal("needle"))
            } else {
                request(Mode::Filter(Token("needle")))
            }
        };
        let (uninterrupted, _ut, _ur) = find(&region, req(), &live);
        assert_eq!(uninterrupted.len(), 2100);

        let stop = CancellationToken::new();
        let mut read = read_work(&stop);
        let mut text = text_work(64 << 20, &stop);
        text.cancel_after_first_unit_for_test(WorkUnit::Candidates);
        let interrupted = region.search(req(), &mut read, &mut text);
        assert!(matches!(
            interrupted,
            Err(CandidateError::Search(SearchError::Cancelled { .. }))
        ));
        let probe = observed(&text);
        assert_eq!(probe.injected_after(WorkUnit::Candidates), Some(1));
        let done = probe.completed_units(WorkUnit::Candidates);
        assert!((1..=WorkUnit::Candidates.limit()).contains(&done), "{done}");
        assert_eq!((text.held_bytes(), read.held_bytes()), (0, 0));

        let fresh = CancellationToken::new();
        let (retried, _rt, _rr) = find(&region, req(), &fresh);
        check(
            &won(&retried),
            &won(&uninterrupted),
            "retry after reduction cancel",
        );
    }

    let boundary_padding = "a".repeat(WorkUnit::InputBytes.limit() - 2);
    let multibyte = format!("{boundary_padding}{}needle", "😀".repeat(20_000));
    let mb_region = single(&multibyte, Form::Committed, &live);
    let mut read = read_work(&live);
    let mut full_text = text_work(64 << 20, &live);
    let found = mb_region
        .search(request(Mode::Literal("needle")), &mut read, &mut full_text)
        .expect("multibyte literal scan completes");
    assert_eq!(found.len(), 1);
    let whole = observed(&full_text).completed_units(WorkUnit::InputBytes);
    assert_eq!(whole, "needle".len() + multibyte.len());
    drop(found);

    let mut expiring = text_work(64 << 20, &live);
    expiring.expire_after_first_unit_for_test(WorkUnit::InputBytes);
    let expired = mb_region.search(request(Mode::Literal("needle")), &mut read, &mut expiring);
    assert!(matches!(
        expired,
        Err(CandidateError::Search(SearchError::Deadline { .. }))
    ));
    let probe = observed(&expiring);
    let done = probe.completed_units(WorkUnit::InputBytes);
    assert!(done > 0 && done < whole, "{done} of {whole}");
    assert!(
        probe
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|n| *n <= WorkUnit::InputBytes.limit())
    );
    assert_eq!(expiring.held_bytes(), 0);
}

/// Early rejection on a reused `HistoryWork` releases any previous fallback escape loan while
/// earlier returned `Candidates` retain their own owned text and role bytes.
#[test]
fn early_rejection_releases_prior_escape_loan() {
    use Predicate::Token;
    let live = CancellationToken::new();
    let escaped = encode(
        &project(&[row(0, Some(ESCAPED.to_owned()), None)]),
        Form::Fallback,
        &live,
    );
    let one = project(&[row(0, Some(parts(&["needle"])), None)]);
    let no_span_id = encode(&without_column(&one, "span_id"), Form::Committed, &live);

    let mut read = read_work(&live);
    let mut text = text_work(64 << 20, &live);
    let prior = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("prior escaped search");
    assert!(read.held_bytes() > 0, "escaped fallback loan is held");

    assert!(matches!(
        escaped.search(request(Mode::Literal("")), &mut read, &mut text),
        Err(CandidateError::Search(SearchError::Invalid { .. }))
    ));
    assert_eq!(
        read.held_bytes(),
        0,
        "empty literal must release prior loan"
    );

    let prior2 = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("re-acquire loan");
    assert!(read.held_bytes() > 0);
    assert!(matches!(
        no_span_id.search(request(Mode::Filter(Token("needle"))), &mut read, &mut text),
        Err(CandidateError::History(HistoryError::Input { .. }))
    ));
    assert_eq!(read.held_bytes(), 0, "malformed ID must release prior loan");

    let prior3 = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("re-acquire loan");
    assert!(read.held_bytes() > 0);
    let cancelled_token = CancellationToken::new();
    cancelled_token.cancel();
    let mut cancelled_text = text_work(64 << 20, &cancelled_token);
    assert!(matches!(
        escaped.search(
            request(Mode::Filter(Token("needle"))),
            &mut read,
            &mut cancelled_text
        ),
        Err(CandidateError::Search(SearchError::Cancelled { .. }))
    ));
    assert_eq!(
        read.held_bytes(),
        0,
        "cancelled TextWork must release prior loan"
    );

    let prior4 = escaped
        .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
        .expect("re-acquire loan");
    assert!(read.held_bytes() > 0);
    let mut expired_text = TextWork::new(
        crate::resources::bounded_memory_pool(64 << 20),
        64 << 20,
        live.clone(),
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .expect("one second before now"),
    );
    assert!(matches!(
        escaped.search(
            request(Mode::Filter(Token("needle"))),
            &mut read,
            &mut expired_text
        ),
        Err(CandidateError::Search(SearchError::Deadline { .. }))
    ));
    assert_eq!(
        read.held_bytes(),
        0,
        "expired TextWork must release prior loan"
    );

    for kept in [&prior, &prior2, &prior3, &prior4] {
        let c = kept.iter().next().expect("winner");
        assert_eq!(c.role(), Some("user"));
        assert_eq!(c.text(), ESCAPED_TEXT);
    }
    drop((prior, prior2, prior3, prior4));
    assert_eq!(text.held_bytes(), 0);
}

/// Literal patterns larger than `WorkUnit::InputBytes.limit()` never re-scan uncounted overlap
/// across windows, interrupt within bounds in later intervals, and clean up all charges.
#[test]
fn long_literal_pattern_stays_within_input_byte_bound() {
    let live = CancellationToken::new();
    let needle = format!("{}z", "a".repeat(70_000));
    let hit_text = format!("{}{needle}", "a".repeat(140_000));
    let miss_text = "a".repeat(210_001);

    let hit_region = single(&hit_text, Form::Committed, &live);
    let miss_region = single(&miss_text, Form::Committed, &live);

    let mut read = read_work(&live);
    let mut text = text_work(64 << 20, &live);
    let ((found_hit, max_hit_window), (found_miss, max_miss_window)) = (
        observe_max_literal_window_bytes_for_test(|| {
            hit_region
                .search(request(Mode::Literal(&needle)), &mut read, &mut text)
                .expect("crossing hit")
        }),
        observe_max_literal_window_bytes_for_test(|| {
            miss_region
                .search(request(Mode::Literal(&needle)), &mut read, &mut text)
                .expect("crossing miss")
        }),
    );
    assert_eq!(found_hit.len(), 1);
    let winner = found_hit.iter().next().expect("winner");
    assert_eq!(winner.range(), Some(140_000..140_000 + needle.len()));
    assert_eq!(found_miss.len(), 0);
    assert!(
        (1..=WorkUnit::InputBytes.limit()).contains(&max_hit_window),
        "expected positive hit window in 1..={}, got {max_hit_window}",
        WorkUnit::InputBytes.limit()
    );
    assert!(
        (1..=WorkUnit::InputBytes.limit()).contains(&max_miss_window),
        "expected positive miss window in 1..={}, got {max_miss_window}",
        WorkUnit::InputBytes.limit()
    );
    let whole = observed(&text).completed_units(WorkUnit::InputBytes);
    assert!(whole > hit_text.len(), "{whole} <= {}", hit_text.len());
    drop((found_hit, found_miss));
    assert_eq!(text.held_bytes(), 0);

    // Arm deadline expiry inside prefix-table construction before any haystack window runs.
    let mut expiring = text_work(64 << 20, &live);
    expiring.expire_after_first_unit_for_test(WorkUnit::InputBytes);
    let (expired, max_build_window) = observe_max_literal_window_bytes_for_test(|| {
        hit_region.search(request(Mode::Literal(&needle)), &mut read, &mut expiring)
    });
    assert!(matches!(
        expired,
        Err(CandidateError::Search(SearchError::Deadline { .. }))
    ));
    assert_eq!(
        max_build_window, 0,
        "build interruption must not enter haystack scan"
    );
    let probe = observed(&expiring);
    let done = probe.completed_units(WorkUnit::InputBytes);
    assert!(
        (1..=WorkUnit::InputBytes.limit()).contains(&done) && done < needle.len(),
        "expected bounded prefix-build progress before haystack scan, got {done} (needle len {})",
        needle.len()
    );
    assert!(
        probe
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|n| *n <= WorkUnit::InputBytes.limit())
    );
    assert_eq!(expiring.held_bytes(), 0);

    let mut retry_text = text_work(64 << 20, &live);
    let retried = hit_region
        .search(request(Mode::Literal(&needle)), &mut read, &mut retry_text)
        .expect("retry after deadline");
    assert_eq!(retried.len(), 1);
    assert_eq!(
        retried.iter().next().expect("winner").range(),
        Some(140_000..140_000 + needle.len())
    );
    drop(retried);
    assert_eq!(retry_text.held_bytes(), 0);

    // Also prove deadline expiry inside `find_first` (after a 60 KiB pattern table finishes).
    let needle_60k = format!("{}z", "a".repeat(59_999));
    let hit_200k = format!("{}{needle_60k}", "a".repeat(140_000));
    let hit_200k_region = single(&hit_200k, Form::Committed, &live);
    let mut scan_expiring = text_work(64 << 20, &live);
    scan_expiring.expire_after_first_unit_for_test(WorkUnit::InputBytes);
    let (scan_expired, max_scan_window) = observe_max_literal_window_bytes_for_test(|| {
        hit_200k_region.search(
            request(Mode::Literal(&needle_60k)),
            &mut read,
            &mut scan_expiring,
        )
    });
    assert!(matches!(
        scan_expired,
        Err(CandidateError::Search(SearchError::Deadline { .. }))
    ));
    assert!(
        (1..=WorkUnit::InputBytes.limit()).contains(&max_scan_window),
        "expected positive haystack window in 1..={}, got {max_scan_window}",
        WorkUnit::InputBytes.limit()
    );
    let scan_probe = observed(&scan_expiring);
    let scan_done = scan_probe.completed_units(WorkUnit::InputBytes);
    assert!(
        scan_done > needle_60k.len() && scan_done < needle_60k.len() + hit_200k.len(),
        "expired inside find_first at {scan_done}"
    );
    assert!(
        scan_probe
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|n| *n <= WorkUnit::InputBytes.limit())
    );
    assert_eq!(scan_expiring.held_bytes(), 0);
}

/// Invalid lexical predicates (reversed proximity gaps and negative-only ranked queries) fail
/// before reading any history, leaving zero read activity and zero held bytes.
#[test]
fn invalid_lexical_predicates_fail_before_reading_history() {
    use Predicate::{Not, Proximity, Token};

    let live = CancellationToken::new();
    let batch = project(&[row(0, Some(ESCAPED.to_owned()), None)]);
    let fallback = encode(&batch, Form::Fallback, &live);
    let population = FieldStats::try_new(1, 1, &[("x", 1)]).expect("population");

    let cancelled = CancellationToken::new();
    cancelled.cancel();

    for (label, mode) in [
        (
            "invalid proximity",
            Mode::Filter(Proximity("failed order", 2, 1)),
        ),
        (
            "negative-only ranked",
            Mode::Rank(Not(Box::new(Token("x"))), &population),
        ),
    ] {
        // 0-grant fallback HistoryWork would fail with Resource if occurrences() ran.
        let mut zero_read = HistoryWork::observed_with(0, 0, live.clone());
        let mut text = text_work(64 << 20, &live);
        let outcome = fallback.search(
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: match &mode {
                    Mode::Filter(p) => Mode::Filter(p.clone()),
                    Mode::Rank(p, s) => Mode::Rank(p.clone(), s),
                    Mode::Literal(s) => Mode::Literal(s),
                },
            },
            &mut zero_read,
            &mut text,
        );
        assert!(
            matches!(
                outcome,
                Err(CandidateError::Search(SearchError::Invalid { .. }))
            ),
            "{label} zero-grant control"
        );
        assert_eq!(
            zero_read.observations().expect("read probe").peak_bytes,
            0,
            "{label}: history read must not run"
        );
        assert_eq!((zero_read.held_bytes(), text.held_bytes()), (0, 0));

        // Cancelled HistoryWork would fail with Cancelled if occurrences() ran.
        let mut cancelled_read = HistoryWork::observed_with(16 << 20, 0, cancelled.clone());
        let outcome = fallback.search(request(mode), &mut cancelled_read, &mut text);
        assert!(
            matches!(
                outcome,
                Err(CandidateError::Search(SearchError::Invalid { .. }))
            ),
            "{label} cancelled-read control"
        );
        assert_eq!(
            cancelled_read
                .observations()
                .expect("read probe")
                .peak_bytes,
            0,
            "{label}: cancelled history read must not run"
        );
        assert_eq!((cancelled_read.held_bytes(), text.held_bytes()), (0, 0));
    }
}
