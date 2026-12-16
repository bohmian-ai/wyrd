//! Span-candidate acceptance journeys over the actual history reader and text evaluator.
//!
//! Destination: `crates/vala/vala-bifrost-redux/src/vortex/variant/history/search_acceptance.rs`,
//! declared as `#[cfg(test)] mod search_acceptance;` after `mod search;` in `history/mod.rs`.
//! Fixtures, forms, work builders and probes come from the installed `search_controls` module.
//! Install this file unchanged. It does not compile until `search.rs` exists.

use std::collections::BTreeSet;
use std::ops::Range;

use arrow::array::FixedSizeBinaryArray;
use arrow::datatypes::{DataType, Field as ArrowField, Schema};
use arrow::record_batch::RecordBatch;
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use super::search::{CandidateError, Candidates, Field, Mode, PartKind, SearchRequest};
use super::search_controls::{
    ESCAPED, ESCAPED_TEXT, FORMS, Form, INPUT, LONG_HIT, OUTPUT, Row,
    assert_admitted_before_growth, column, damaged_after_items, encode, history, long_text,
    message, observed, project, read_work, row, row_in, shared_history, short_grants, single,
    span_id, text_part, text_work, tie_history, tool_part, trace_id,
};
use super::{HistoryError, HistoryRegion, HistoryWork};
use crate::vortex::text::{BatchText, FieldStats, Predicate, SearchError, TextWork, WorkUnit};

/// Replace the `span_id` column of `batch` with `array` of any width and nullability.
fn with_span_ids(batch: &RecordBatch, array: FixedSizeBinaryArray) -> RecordBatch {
    let schema = batch.schema();
    let index = schema.index_of("span_id").expect("span id column");
    let mut fields: Vec<ArrowField> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    fields[index] = ArrowField::new(
        "span_id",
        DataType::FixedSizeBinary(array.value_length()),
        true,
    );
    let mut columns = batch.columns().to_vec();
    columns[index] = std::sync::Arc::new(array);
    RecordBatch::try_new(std::sync::Arc::new(Schema::new(fields)), columns)
        .expect("replaced column")
}

/// One winning candidate in comparable form.
#[derive(Debug, Clone, PartialEq)]
struct Won {
    trace: [u8; 16],
    span: [u8; 8],
    field: Field,
    role: Option<String>,
    kind: PartKind,
    message: usize,
    part: usize,
    range: Option<Range<usize>>,
    text: String,
    score: Option<f64>,
}

/// The order in which winners are compared: by trace and span pair, then field.
fn pair(w: &Won) -> ([u8; 16], [u8; 8], bool) {
    (w.trace, w.span, matches!(w.field, Field::Output))
}

/// The candidates ordered by trace and span pair.
fn won(candidates: &Candidates) -> Vec<Won> {
    let mut all: Vec<Won> = candidates
        .iter()
        .map(|c| Won {
            trace: *c.trace_id(),
            span: *c.span_id(),
            field: c.field(),
            role: c.role().map(str::to_owned),
            kind: c.kind(),
            message: c.message(),
            part: c.part(),
            range: c.range(),
            text: c.text().to_owned(),
            score: c.score(),
        })
        .collect();
    all.sort_by_key(pair);
    all
}

/// The winner of span `n` of trace zero, unscored.
fn want(
    n: usize,
    field: Field,
    role: Option<&str>,
    kind: PartKind,
    at: (usize, usize),
    range: Option<Range<usize>>,
    text: &str,
) -> Won {
    Won {
        trace: trace_id(0),
        span: span_id(n),
        field,
        role: role.map(str::to_owned),
        kind,
        message: at.0,
        part: at.1,
        range,
        text: text.to_owned(),
        score: None,
    }
}

/// `winner` moved to trace number `trace`.
fn in_trace(trace: usize, winner: Won) -> Won {
    Won {
        trace: trace_id(trace),
        ..winner
    }
}

/// `want` for spans `0..count`.
fn each(
    count: usize,
    field: Field,
    role: Option<&str>,
    kind: PartKind,
    at: (usize, usize),
    range: Option<Range<usize>>,
    text: &str,
) -> Vec<Won> {
    (0..count)
        .map(|n| want(n, field, role, kind, at, range.clone(), text))
        .collect()
}

/// `won` with the score of every entry set.
fn scored(mut wanted: Vec<Won>, score: f64) -> Vec<Won> {
    for w in &mut wanted {
        w.score = Some(score);
    }
    wanted
}

/// Compare winners exactly regardless of order, scores to binary64 rounding.
fn check(actual: &[Won], expected: &[Won], label: &str) {
    assert_eq!(actual.len(), expected.len(), "{label}: {actual:?}");
    let (mut actual, mut expected) = (actual.to_vec(), expected.to_vec());
    actual.sort_by_key(pair);
    expected.sort_by_key(pair);
    for (a, e) in actual.iter().zip(&expected) {
        let (mut a, mut e) = (a.clone(), e.clone());
        match (a.score.take(), e.score.take()) {
            (None, None) => {}
            (Some(x), Some(y)) => assert!((x - y).abs() < 1e-12, "{label}: score {x} != {y}"),
            (x, y) => panic!("{label}: score {x:?} != {y:?}"),
        }
        assert_eq!(a, e, "{label}");
    }
}

/// Term score under three documents, three tokens and one-token values with frequency `df`.
fn ln_score(df: f64) -> f64 {
    (4.0 / (df + 0.5)).ln()
}

/// A request over the input history with no role or kind restriction.
const fn request(mode: Mode<'_>) -> SearchRequest<'_> {
    SearchRequest {
        field: Field::Input,
        roles: &[],
        kinds: &[],
        mode,
    }
}

/// Search with fresh works over `token`, returning everything that must stay alive.
fn find<'r>(
    region: &HistoryRegion,
    request: SearchRequest<'r>,
    token: &CancellationToken,
) -> (Candidates, TextWork, HistoryWork) {
    let mut read = read_work(token);
    let mut text = text_work(64 << 20, token);
    let found = region
        .search(request, &mut read, &mut text)
        .expect("search");
    (found, text, read)
}

/// Statistics of three one-token values with the given document frequencies.
fn stats(a: u64, b: u64) -> FieldStats {
    FieldStats::try_new(3, 3, &[("a", a), ("b", b)]).expect("population")
}

/// A history of one user message with the given text parts.
fn parts(texts: &[&str]) -> Option<String> {
    history(&[message(
        Some("user"),
        texts.iter().map(|t| text_part(t)).collect(),
    )])
}

/// The history every one of the ten spans repeats.
fn captured() -> Vec<Json> {
    vec![
        message(Some("user"), vec![text_part("needle first")]),
        message(
            Some("assistant"),
            vec![text_part("no match here"), text_part("needle second")],
        ),
        message(
            Some("tool"),
            vec![tool_part(
                json!([{"type": "text", "content": "needle nested"}]),
            )],
        ),
        message(Some("user"), vec![text_part("red"), text_part("fox")]),
        message(Some("user"), vec![tool_part(json!("decoy needle"))]),
        message(None, vec![text_part("needle orphan")]),
    ]
}

/// Spans `0..count` repeating `captured`, span 4 with a third hit appended, and an output each.
fn repeated(count: usize, extra: Vec<Row>) -> Vec<Row> {
    let mut rows: Vec<Row> = (0..count)
        .map(|n| {
            let mut messages = captured();
            if n == 4 {
                messages.push(message(Some("user"), vec![text_part("needle third")]));
            }
            let output = history(&[message(Some("assistant"), vec![text_part("needle answer")])]);
            row(n, history(&messages), output)
        })
        .collect();
    rows.extend(extra);
    rows
}

/// Distinct eligible texts and how many occurrences carry them, counted from the actual reader
/// for one field, role restriction and kind restriction, independently of any search.
fn census(
    region: &HistoryRegion,
    token: &CancellationToken,
    field: Field,
    roles: &[&str],
    kinds: &[PartKind],
) -> (BTreeSet<String>, usize) {
    let name = match field {
        Field::Input => INPUT,
        Field::Output => OUTPUT,
    };
    let kind_name = |kind: &PartKind| match kind {
        PartKind::Text => "text",
        PartKind::ToolResponse => "tool_call_response",
    };
    let mut read = read_work(token);
    let mut distinct = BTreeSet::new();
    let mut occurrences = 0;
    for item in region.occurrences(&mut read).expect("read") {
        let o = item.expect("occurrence");
        let kind = if kinds.is_empty() {
            o.kind == "text"
        } else {
            kinds.iter().any(|k| kind_name(k) == o.kind)
        };
        let role = roles.is_empty() || o.role.is_some_and(|r| roles.contains(&r));
        if o.field == name && kind && role {
            occurrences += 1;
            distinct.insert(o.text.to_owned());
        }
    }
    (distinct, occurrences)
}

/// Distinct eligible default texts of the input history and how many occurrences carry them.
fn eligible(region: &HistoryRegion, token: &CancellationToken) -> (BTreeSet<String>, usize) {
    census(region, token, Field::Input, &[], &[])
}

/// Evaluations the text evaluator performed for one default search, with the reader's counts.
fn evaluations(
    rows: Vec<Row>,
    form: Form,
    predicate: Predicate<'_>,
    token: &CancellationToken,
) -> (usize, usize, usize, usize) {
    let region = encode(&project(&rows), form, token);
    let (distinct, occurrences) = eligible(&region, token);
    let (found, text, _read) = find(&region, request(Mode::Filter(predicate)), token);
    let probe = observed(&text);
    assert_eq!(probe.analyzed_rows, probe.body_decodes);
    assert!(probe.analyzed_rows > 0, "no evaluation was observed");
    assert_eq!(
        distinct.len(),
        probe.analyzed_rows,
        "one evaluation per distinct text"
    );
    (
        probe.analyzed_rows,
        occurrences,
        found.len(),
        distinct.len(),
    )
}

/// Find the winning evidence of each span from a repeated history, in both stored forms.
#[test]
fn find_eligible_occurrence() {
    use Predicate::{All, Phrase, Token};
    let token = CancellationToken::new();
    let batch = project(&repeated(10, Vec::new()));
    let (user, assistant, tool) = (Some("user"), Some("assistant"), Some("tool"));
    let ten =
        |role, kind, at, range, text: &str| each(10, Field::Input, role, kind, at, range, text);
    let first = ten(user, PartKind::Text, (0, 0), Some(0..6), "needle first");
    for form in FORMS {
        let region = encode(&batch, form, &token);
        let cases: Vec<(&str, SearchRequest<'_>, Vec<Won>)> = vec![
            (
                "filter",
                request(Mode::Filter(Token("needle"))),
                first.clone(),
            ),
            ("literal", request(Mode::Literal("needle")), first.clone()),
            (
                "literal second",
                request(Mode::Literal("second")),
                ten(
                    assistant,
                    PartKind::Text,
                    (1, 1),
                    Some(7..13),
                    "needle second",
                ),
            ),
            (
                "assistant role",
                SearchRequest {
                    roles: &["assistant"],
                    ..request(Mode::Filter(Token("needle")))
                },
                ten(
                    assistant,
                    PartKind::Text,
                    (1, 1),
                    Some(0..6),
                    "needle second",
                ),
            ),
            (
                "tool result excluded",
                request(Mode::Filter(Token("nested"))),
                Vec::new(),
            ),
            (
                "tool result selected",
                SearchRequest {
                    kinds: &[PartKind::ToolResponse],
                    ..request(Mode::Filter(Token("nested")))
                },
                ten(
                    tool,
                    PartKind::ToolResponse,
                    (2, 0),
                    Some(7..13),
                    "needle nested",
                ),
            ),
            (
                "tool result literal",
                SearchRequest {
                    kinds: &[PartKind::ToolResponse],
                    ..request(Mode::Literal("nested"))
                },
                ten(
                    tool,
                    PartKind::ToolResponse,
                    (2, 0),
                    Some(7..13),
                    "needle nested",
                ),
            ),
            (
                "tool result in a user message excluded",
                request(Mode::Filter(Token("decoy"))),
                Vec::new(),
            ),
            (
                "tool result in a user message selected",
                SearchRequest {
                    roles: &["user"],
                    kinds: &[PartKind::ToolResponse],
                    ..request(Mode::Filter(Token("decoy")))
                },
                ten(
                    user,
                    PartKind::ToolResponse,
                    (4, 0),
                    Some(0..5),
                    "decoy needle",
                ),
            ),
            (
                "tool role does not match the recorded role",
                SearchRequest {
                    roles: &["tool"],
                    kinds: &[PartKind::ToolResponse],
                    ..request(Mode::Filter(Token("decoy")))
                },
                Vec::new(),
            ),
            (
                "missing role",
                request(Mode::Filter(Token("orphan"))),
                ten(None, PartKind::Text, (5, 0), Some(7..13), "needle orphan"),
            ),
            (
                "missing role under a user restriction",
                SearchRequest {
                    roles: &["user"],
                    ..request(Mode::Filter(Token("orphan")))
                },
                Vec::new(),
            ),
            (
                "missing role under an assistant restriction",
                SearchRequest {
                    roles: &["assistant"],
                    ..request(Mode::Filter(Token("orphan")))
                },
                Vec::new(),
            ),
            (
                "phrase across parts",
                request(Mode::Filter(Phrase("red fox"))),
                Vec::new(),
            ),
            (
                "all terms across parts",
                request(Mode::Filter(All(&["red", "fox"]))),
                Vec::new(),
            ),
            (
                "first part",
                request(Mode::Filter(Token("red"))),
                ten(user, PartKind::Text, (3, 0), Some(0..3), "red"),
            ),
            (
                "second part",
                request(Mode::Filter(Token("fox"))),
                ten(user, PartKind::Text, (3, 1), Some(0..3), "fox"),
            ),
            (
                "phrase within a part",
                request(Mode::Filter(Phrase("needle first"))),
                ten(user, PartKind::Text, (0, 0), Some(0..6), "needle first"),
            ),
            (
                "text and tool results",
                SearchRequest {
                    kinds: &[PartKind::Text, PartKind::ToolResponse],
                    ..request(Mode::Filter(Token("needle")))
                },
                first.clone(),
            ),
            (
                "output history",
                SearchRequest {
                    field: Field::Output,
                    ..request(Mode::Filter(Token("needle")))
                },
                ten(
                    assistant,
                    PartKind::Text,
                    (0, 0),
                    Some(0..6),
                    "needle answer",
                )
                .into_iter()
                .map(|w| Won {
                    field: Field::Output,
                    ..w
                })
                .collect(),
            ),
            (
                "third hit of one span",
                request(Mode::Filter(Token("third"))),
                vec![want(
                    4,
                    Field::Input,
                    user,
                    PartKind::Text,
                    (6, 0),
                    Some(7..12),
                    "needle third",
                )],
            ),
        ];
        for (label, request, expected) in cases {
            let literal = matches!(request.mode, Mode::Literal(_));
            let (found, text, read) = find(&region, request, &token);
            check(&won(&found), &expected, &format!("{form:?} {label}"));
            let probe = observed(&text);
            assert_eq!(probe.scored_candidates, 0, "{label}");
            if literal {
                assert_eq!(
                    probe.analyzed_rows, 0,
                    "{label}: literal mode analyzes nothing"
                );
            } else {
                assert!(probe.analyzed_rows > 0, "{label}: no evaluation observed");
            }
            assert_admitted_before_growth(probe);
            assert_eq!(read.held_bytes(), 0);
            drop(found);
            assert_eq!(text.held_bytes(), 0, "{label}");
        }
    }
}

/// Count evaluations per distinct text, never per occurrence or per equal key.
#[test]
fn evaluate_each_distinct_text_once() {
    let token = CancellationToken::new();
    let strasse = |n, text| {
        row(
            n,
            history(&[message(Some("user"), vec![text_part(text)])]),
            None,
        )
    };
    for form in FORMS {
        let small = evaluations(
            repeated(10, Vec::new()),
            form,
            Predicate::Token("needle"),
            &token,
        );
        let large = evaluations(
            repeated(40, Vec::new()),
            form,
            Predicate::Token("needle"),
            &token,
        );
        assert_eq!((small.0, large.0), (7, 7), "{form:?}");
        assert_eq!((small.1, large.1), (61, 241), "{form:?}");
        assert_eq!((small.2, large.2), (10, 40), "{form:?}");

        let alike = vec![strasse(10, "Straße"), strasse(11, "Straße")];
        let both = vec![
            strasse(10, "Straße"),
            strasse(11, "STRASSE"),
            strasse(12, "Straße"),
        ];
        let one = evaluations(
            repeated(10, alike),
            form,
            Predicate::Token("strasse"),
            &token,
        );
        let two = evaluations(
            repeated(10, both),
            form,
            Predicate::Token("strasse"),
            &token,
        );
        assert_eq!((one.0, one.2), (8, 2), "{form:?}");
        assert_eq!(
            (two.0, two.2),
            (9, 3),
            "{form:?}: a byte-distinct text with an equal key"
        );
    }
}

/// Return text and ranges that outlive the read work, including the loan of escaped fallback text.
///
/// The stored JSON holds `\u00e9 needle`, so only the canonical form needs a decoded buffer, which
/// the read work lends until it is reused or dropped. Every winner must keep its decoded text and
/// byte range through both ends of that lifetime.
#[test]
fn retain_winning_text() {
    use Predicate::Token;
    let token = CancellationToken::new();
    let rows: Vec<Row> = (0..10)
        .map(|n| row(n, Some(ESCAPED.to_owned()), None))
        .collect();
    let batch = project(&rows);
    let plain_rows = [row(0, parts(&["plain needle"]), None)];
    let user = Some("user");
    let lexical = each(
        10,
        Field::Input,
        user,
        PartKind::Text,
        (0, 0),
        Some(3..9),
        ESCAPED_TEXT,
    );
    let literal = each(
        10,
        Field::Input,
        user,
        PartKind::Text,
        (0, 0),
        Some(0..2),
        ESCAPED_TEXT,
    );
    for form in FORMS {
        let region = encode(&batch, form, &token);
        let plain = encode(&project(&plain_rows), form, &token);
        let mut read = read_work(&token);
        let mut text = text_work(64 << 20, &token);
        let first = region
            .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
            .expect("first");
        check(&won(&first), &lexical, "first");
        match form {
            Form::Fallback => assert!(
                read.held_bytes() > 0,
                "the decoded text is lent until the read work is reused or dropped"
            ),
            Form::Committed => assert_eq!(read.held_bytes(), 0, "committed text is never lent"),
        }

        let unrelated = plain
            .search(request(Mode::Filter(Token("needle"))), &mut read, &mut text)
            .expect("plain input on the same read work");
        assert_eq!(unrelated.len(), 1);
        assert_eq!(read.held_bytes(), 0, "reusing the work released the loan");
        check(&won(&first), &lexical, "after reuse with plain input");

        let reused = region
            .search(request(Mode::Literal("\u{e9}")), &mut read, &mut text)
            .expect("literal on the same read work");
        check(&won(&reused), &literal, "literal");
        if form == Form::Fallback {
            assert!(read.held_bytes() > 0, "the loan is lent again");
        }
        check(&won(&first), &lexical, "after the loan was lent again");
        for c in first.iter() {
            assert_eq!(&c.text()[c.range().expect("positive range")], "needle");
        }
        for c in reused.iter() {
            assert_eq!(&c.text()[c.range().expect("literal range")], "\u{e9}");
        }

        let pool = read.grant_for_test();
        drop(read);
        assert_eq!(pool.reserved(), 0, "dropping the work released the loan");
        check(&won(&first), &lexical, "after the read work dropped");
        check(
            &won(&reused),
            &literal,
            "literal after the read work dropped",
        );
        drop((first, unrelated, reused));
        assert_eq!(text.held_bytes(), 0);
    }
}

/// Merge partial winners of one span, in either arrival order.
fn merged(first: Candidates, second: Candidates, token: &CancellationToken) -> Vec<Won> {
    let mut text = text_work(64 << 20, token);
    let combined = first.merge(second, &mut text).expect("merge");
    let winners = won(&combined);
    drop(combined);
    assert_eq!(text.held_bytes(), 0);
    winners
}

/// Everything a search result's works and region need to stay alive.
type Kept = (TextWork, HistoryWork, HistoryRegion);

/// Search one projected span batch with `mode` and return its candidates.
fn candidates(
    rows: &[Row],
    form: Form,
    request: SearchRequest<'_>,
    token: &CancellationToken,
) -> (Candidates, Kept) {
    let region = encode(&project(rows), form, token);
    let (found, text, read) = find(&region, request, token);
    (found, (text, read, region))
}

/// Rank by the authorized field population, never by the history that happens to be present.
#[test]
fn score_without_history_bias() {
    use Predicate::{Any, Not, Or, Token};
    let token = CancellationToken::new();
    let any = || Any(&["a", "b"], 1);
    let one = |input, output| vec![row(0, input, output)];
    let user = Some("user");
    let at = |part, range: Range<usize>, text: &str, score| {
        scored(
            vec![want(
                0,
                Field::Input,
                user,
                PartKind::Text,
                (0, part),
                Some(range),
                text,
            )],
            score,
        )
    };
    for form in FORMS {
        for (population, winner, score) in [
            ((1, 2), (0, "a"), ln_score(1.0)),
            ((2, 1), (1, "b"), ln_score(1.0)),
            ((2, 2), (0, "a"), ln_score(2.0)),
        ] {
            let population = stats(population.0, population.1);
            let ranked = || request(Mode::Rank(any(), &population));
            let expected = at(winner.0, 0..1, winner.1, score);
            let (whole, _keep) = candidates(&one(parts(&["a", "b"]), None), form, ranked(), &token);
            check(&won(&whole), &expected, "unsplit");
            let (losing, _l) = candidates(&one(parts(&["zz", "b"]), None), form, ranked(), &token);
            let (winning, _w) = candidates(&one(parts(&["a", "zz"]), None), form, ranked(), &token);
            let (again_losing, _al) =
                candidates(&one(parts(&["zz", "b"]), None), form, ranked(), &token);
            let (again_winning, _aw) =
                candidates(&one(parts(&["a", "zz"]), None), form, ranked(), &token);
            check(&merged(losing, winning, &token), &expected, "split");
            check(
                &merged(again_winning, again_losing, &token),
                &expected,
                "split, reversed",
            );
        }

        let population = stats(1, 2);
        let repeated: Vec<Row> = (0..5).map(|n| row(n, parts(&["a", "b"]), None)).collect();
        let (found, text) = candidates(
            &repeated,
            form,
            request(Mode::Rank(any(), &population)),
            &token,
        );
        let expected: Vec<Won> = (0..5)
            .flat_map(|n| {
                scored(
                    vec![want(
                        n,
                        Field::Input,
                        user,
                        PartKind::Text,
                        (0, 0),
                        Some(0..1),
                        "a",
                    )],
                    ln_score(1.0),
                )
            })
            .collect();
        check(&won(&found), &expected, "repeated occurrence");
        drop(text);

        let loud = history(&[
            message(Some("assistant"), vec![text_part("a a a")]),
            message(user, vec![text_part("a"), text_part("b")]),
            message(user, vec![tool_part(json!("a a a a"))]),
        ]);
        let region = encode(&project(&one(loud, None)), form, &token);
        let (open, _t, _r) = find(&region, request(Mode::Rank(any(), &population)), &token);
        let loudest = won(&open);
        assert_eq!(
            (loudest[0].role.as_deref(), loudest[0].message),
            (Some("assistant"), 0)
        );
        assert!(
            loudest[0].score.expect("scored") > ln_score(1.0),
            "the control must outscore"
        );
        let restricted = SearchRequest {
            roles: &["user"],
            ..request(Mode::Rank(any(), &population))
        };
        let (found, _t, _r) = find(&region, restricted, &token);
        check(
            &won(&found),
            &at(0, 0..1, "a", ln_score(1.0))
                .into_iter()
                .map(|w| Won { message: 1, ..w })
                .collect::<Vec<_>>(),
            "ineligible high scorers",
        );

        let sharp = FieldStats::try_new(3, 3, &[("strasse", 1)]).expect("population");
        let equal = |first, second| {
            let region = encode(&project(&one(parts(&[first, second]), None)), form, &token);
            let (found, _t, _r) = find(
                &region,
                request(Mode::Rank(Token("strasse"), &sharp)),
                &token,
            );
            won(&found)
        };
        check(
            &equal("Straße", "STRASSE"),
            &at(0, 0..7, "Straße", ln_score(1.0)),
            "first of equal keys",
        );
        check(
            &equal("STRASSE", "Straße"),
            &at(0, 0..7, "STRASSE", ln_score(1.0)),
            "reversed equal keys",
        );
        let two = vec![
            row(0, parts(&["Straße"]), None),
            row(1, parts(&["STRASSE"]), None),
        ];
        let (found, _keep) = candidates(
            &two,
            form,
            request(Mode::Rank(Token("strasse"), &sharp)),
            &token,
        );
        let spans: Vec<_> = won(&found).into_iter().map(|w| (w.span, w.text)).collect();
        assert_eq!(
            spans,
            [
                (span_id(0), "Straße".to_owned()),
                (span_id(1), "STRASSE".to_owned())
            ]
        );

        let both = vec![row(0, parts(&["a", "b"]), parts(&["a", "b"]))];
        let (input, output) = (stats(1, 2), stats(2, 1));
        let region = encode(&project(&both), form, &token);
        let (found_input, _t, _r) = find(&region, request(Mode::Rank(any(), &input)), &token);
        let output_request = |s| SearchRequest {
            field: Field::Output,
            ..request(Mode::Rank(any(), s))
        };
        let (found_output, _t2, _r2) = find(&region, output_request(&output), &token);
        let (swapped, _t3, _r3) = find(&region, output_request(&input), &token);
        let field = |won: Vec<Won>, field| -> Vec<Won> {
            won.into_iter().map(|w| Won { field, ..w }).collect()
        };
        check(
            &won(&found_input),
            &at(0, 0..1, "a", ln_score(1.0)),
            "input population",
        );
        check(
            &won(&found_output),
            &field(at(1, 0..1, "b", ln_score(1.0)), Field::Output),
            "output population",
        );
        check(
            &won(&swapped),
            &field(at(0, 0..1, "a", ln_score(1.0)), Field::Output),
            "population follows the request",
        );

        let negative = Or(Box::new(Token("a")), Box::new(Not(Box::new(Token("b")))));
        let rows = vec![
            row(0, parts(&["c"]), None),
            row(1, parts(&["c", "a"]), None),
            row(2, parts(&["b"]), None),
        ];
        let (found, text) = candidates(
            &rows,
            form,
            request(Mode::Rank(negative.clone(), &population)),
            &token,
        );
        let expected = vec![
            Won {
                score: Some(0.0),
                range: None,
                ..want(0, Field::Input, user, PartKind::Text, (0, 0), None, "c")
            },
            Won {
                score: Some(ln_score(1.0)),
                ..want(
                    1,
                    Field::Input,
                    user,
                    PartKind::Text,
                    (0, 1),
                    Some(0..1),
                    "a",
                )
            },
        ];
        check(&won(&found), &expected, "satisfied negative branch only");
        drop(text);

        let alpha = FieldStats::try_new(3, 6, &[("alpha", 1)]).expect("population");
        let both_kinds = &[PartKind::Text, PartKind::ToolResponse];
        let ties = |mode| SearchRequest {
            kinds: both_kinds,
            ..request(mode)
        };
        let tie_win = want(
            0,
            Field::Input,
            user,
            PartKind::ToolResponse,
            (1, 0),
            Some(2..7),
            "x alpha",
        );
        for (label, mode, score) in [
            (
                "tie rank",
                Mode::Rank(Token("alpha"), &alpha),
                Some(ln_score(1.0)),
            ),
            ("tie filter", Mode::Filter(Token("alpha")), None),
            ("tie literal", Mode::Literal("alpha"), None),
        ] {
            let region = encode(&project(&one(tie_history(), None)), form, &token);
            let (found, _t, _r) = find(&region, ties(mode), &token);
            check(
                &won(&found),
                &[Won {
                    score,
                    ..tie_win.clone()
                }],
                label,
            );
        }
        let side = |first: &str, second: &str, third: &str| {
            history(&[
                message(Some("assistant"), vec![text_part("pad pad")]),
                message(
                    user,
                    vec![tool_part(json!([
                        {"type": "text", "content": first}, {"type": "text", "content": second}
                    ]))],
                ),
                message(user, vec![text_part(third)]),
            ])
        };
        let ranked = || ties(Mode::Rank(Token("alpha"), &alpha));
        let (left, _a) = candidates(
            &one(side("x alpha", "alpha y", "pad z"), None),
            form,
            ranked(),
            &token,
        );
        let (right, _b) = candidates(
            &one(side("pp qq", "rr ss", "alpha z"), None),
            form,
            ranked(),
            &token,
        );
        let (left2, _c) = candidates(
            &one(side("x alpha", "alpha y", "pad z"), None),
            form,
            ranked(),
            &token,
        );
        let (right2, _d) = candidates(
            &one(side("pp qq", "rr ss", "alpha z"), None),
            form,
            ranked(),
            &token,
        );
        let expected = [Won {
            score: Some(ln_score(1.0)),
            ..tie_win.clone()
        }];
        check(&merged(left, right, &token), &expected, "tie across inputs");
        check(
            &merged(right2, left2, &token),
            &expected,
            "tie across inputs, reversed",
        );
    }
}

/// One span per distinct text: `count` spans whose only match is `a t<n>` in part `part`.
fn many(count: usize, marker: &str, part: usize) -> Vec<Row> {
    (0..count)
        .map(|n| {
            let mut texts = vec!["zz".to_owned(); 2];
            texts[part] = format!("a {marker}{n}");
            let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
            row(n, parts(&texts), None)
        })
        .collect()
}

/// Missing evidence and invalid requests are typed errors that leave the works reusable.
#[test]
fn reject_missing_evidence() {
    use Predicate::Any;
    let token = CancellationToken::new();
    let population = stats(1, 2);
    let any = || Any(&["a", "b"], 1);
    let rows = vec![
        row(0, parts(&["a", "b"]), None),
        row(1, parts(&["c", "a"]), None),
        row(2, parts(&["b"]), None),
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
    }

    let one = project(&rows[..1]);
    for (label, spans) in [
        ("absent", None),
        (
            "null",
            Some(
                arrow::array::FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    [None::<Vec<u8>>].into_iter(),
                    8,
                )
                .expect("null"),
            ),
        ),
        (
            "wrong width",
            Some(
                arrow::array::FixedSizeBinaryArray::try_from_iter([[1u8; 4]].into_iter())
                    .expect("narrow"),
            ),
        ),
    ] {
        let damaged = spans.map_or_else(
            || {
                let index = one.schema().index_of("span_id").expect("column");
                let keep: Vec<usize> = (0..one.num_columns()).filter(|i| *i != index).collect();
                one.project(&keep).expect("projection")
            },
            |array| with_span_ids(&one, array),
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
                "{label} {form:?}"
            );
            assert_eq!(text.held_bytes(), 0, "{label} {form:?}");
        }
    }
}

/// Track which trace and span pair each candidate belongs to; a span identifier alone is not one.
#[test]
fn keep_trace_and_span_pairs() {
    use Predicate::{Any, Token};
    let token = CancellationToken::new();
    let user = Some("user");
    let (first, second) = (0, 1);
    let content = |order: &[usize]| -> Vec<Row> {
        let rows = [
            row_in(first, 0, parts(&["needle alpha"]), None),
            row_in(second, 0, parts(&["zz", "needle beta"]), None),
            row_in(first, 1, parts(&["needle gamma"]), None),
        ];
        let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
        order
            .iter()
            .map(|i| rows[*i].take().expect("each row once"))
            .collect()
    };
    let population = FieldStats::try_new(3, 6, &[("needle", 1)]).expect("population");
    let expected = |range: Option<Range<usize>>, score: Option<f64>| {
        let at = |trace, n, part, text: &str| {
            in_trace(
                trace,
                Won {
                    score,
                    ..want(
                        n,
                        Field::Input,
                        user,
                        PartKind::Text,
                        (0, part),
                        range.clone(),
                        text,
                    )
                },
            )
        };
        vec![
            at(first, 0, 0, "needle alpha"),
            at(second, 0, 1, "needle beta"),
            at(first, 1, 0, "needle gamma"),
        ]
    };
    for form in FORMS {
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let rows = content(&order);
            for (label, mode, score) in [
                ("filter", Mode::Filter(Token("needle")), None),
                ("literal", Mode::Literal("needle"), None),
                (
                    "rank",
                    Mode::Rank(Token("needle"), &population),
                    Some(ln_score(1.0)),
                ),
            ] {
                let (found, _keep) = candidates(&rows, form, request(mode), &token);
                check(
                    &won(&found),
                    &expected(Some(0..6), score),
                    &format!("{form:?} {order:?} {label}"),
                );
            }
        }

        let any = || Any(&["a", "b"], 1);
        let split = stats(1, 2);
        let ranked = || request(Mode::Rank(any(), &split));
        let before = || {
            vec![
                row_in(first, 0, parts(&["zz", "b"]), None),
                row_in(second, 0, parts(&["zz", "zz", "a"]), None),
                row_in(first, 1, parts(&["b"]), None),
            ]
        };
        let after = || {
            vec![
                row_in(first, 0, parts(&["a", "zz"]), None),
                row_in(second, 0, parts(&["b", "zz", "zz"]), None),
            ]
        };
        let at = |trace, n, part, range: Range<usize>, text: &str, score| Won {
            score: Some(score),
            ..in_trace(
                trace,
                want(
                    n,
                    Field::Input,
                    user,
                    PartKind::Text,
                    (0, part),
                    Some(range),
                    text,
                ),
            )
        };
        let winners = [
            at(first, 0, 0, 0..1, "a", ln_score(1.0)),
            at(second, 0, 2, 0..1, "a", ln_score(1.0)),
            at(first, 1, 0, 0..1, "b", ln_score(2.0)),
        ];
        let (left, _l) = candidates(&before(), form, ranked(), &token);
        let (right, _r) = candidates(&after(), form, ranked(), &token);
        check(
            &merged(left, right, &token),
            &winners,
            &format!("{form:?} partial inputs"),
        );
        let (left, _l) = candidates(&before(), form, ranked(), &token);
        let (right, _r) = candidates(&after(), form, ranked(), &token);
        check(
            &merged(right, left, &token),
            &winners,
            &format!("{form:?} partial inputs, reversed"),
        );
    }
}

/// Judge every occurrence by its own role and kind even when its decoded bytes are shared.
#[test]
fn judge_each_occurrence_of_shared_text() {
    use Predicate::Token;
    let token = CancellationToken::new();
    let rows: Vec<Row> = (0..3).map(|n| row(n, shared_history(), None)).collect();
    let batch = project(&rows);
    let population = FieldStats::try_new(3, 6, &[("needle", 1)]).expect("population");
    const TOOL: &[PartKind] = &[PartKind::ToolResponse];
    const BOTH: &[PartKind] = &[PartKind::Text, PartKind::ToolResponse];
    let (text, tool) = (PartKind::Text, PartKind::ToolResponse);
    let cases: Vec<(&str, &[&str], &[PartKind], Option<(&str, PartKind, usize)>)> = vec![
        ("default", &[], &[], Some(("assistant", text, 0))),
        ("user", &["user"], &[], Some(("user", text, 1))),
        (
            "assistant",
            &["assistant"],
            &[],
            Some(("assistant", text, 0)),
        ),
        ("tool text", &["tool"], &[], Some(("tool", text, 3))),
        ("any response", &[], TOOL, Some(("user", tool, 2))),
        ("user response", &["user"], TOOL, Some(("user", tool, 2))),
        ("tool response", &["tool"], TOOL, Some(("tool", tool, 4))),
        ("assistant response", &["assistant"], TOOL, None),
        ("both kinds", &[], BOTH, Some(("assistant", text, 0))),
        ("user, both kinds", &["user"], BOTH, Some(("user", text, 1))),
    ];
    for form in FORMS {
        let region = encode(&batch, form, &token);
        for (label, roles, kinds, winner) in &cases {
            let (distinct, occurrences) = census(&region, &token, Field::Input, roles, kinds);
            if winner.is_some() {
                assert_eq!(distinct.len(), 1, "{label}: one decoded text");
                assert!(
                    occurrences > 3,
                    "{label}: the text is repeated in every span"
                );
            }
            for (mode_label, mode, score) in [
                ("filter", Mode::Filter(Token("needle")), None),
                ("literal", Mode::Literal("needle"), None),
                (
                    "rank",
                    Mode::Rank(Token("needle"), &population),
                    Some(ln_score(1.0)),
                ),
            ] {
                let literal = matches!(mode, Mode::Literal(_));
                let ranked = score.is_some();
                let request = SearchRequest {
                    roles,
                    kinds,
                    ..request(mode)
                };
                let expected: Vec<Won> = winner
                    .iter()
                    .flat_map(|&(role, kind, message)| {
                        (0..3).map(move |n| Won {
                            score,
                            ..want(
                                n,
                                Field::Input,
                                Some(role),
                                kind,
                                (message, 0),
                                Some(7..13),
                                "shared needle",
                            )
                        })
                    })
                    .collect();
                let (found, work, read) = find(&region, request, &token);
                let label = format!("{form:?} {label} {mode_label}");
                check(&won(&found), &expected, &label);
                let probe = observed(&work);
                let evaluated = if literal { 0 } else { distinct.len() };
                assert_eq!(probe.analyzed_rows, evaluated, "{label}: one evaluation");
                let scored = if ranked { distinct.len() } else { 0 };
                assert_eq!(probe.scored_candidates, scored, "{label}: one scoring");
                assert_admitted_before_growth(probe);
                assert_eq!(read.held_bytes(), 0, "{label}");
                drop(found);
                assert_eq!(work.held_bytes(), 0, "{label}");
            }
        }
    }
}

/// Literal mode is a case-sensitive substring search of decoded bytes, inside words and per part.
#[test]
fn find_literal_bytes_exactly() {
    let token = CancellationToken::new();
    let user = Some("user");
    let cases: Vec<(&[&str], &str, Option<(usize, Range<usize>)>)> = vec![
        (&["NEEDLE xneedley zneedle"], "needle", Some((0, 8..14))),
        (&["NEEDLE"], "needle", None),
        (&["xneedley"], "needle", Some((0, 1..7))),
        (&["needle needle"], "needle", Some((0, 0..6))),
        (&["pad", "zneedle needle"], "needle", Some((1, 1..7))),
        (&["Stra\u{df}e STRASSE"], "strasse", None),
        (&["Stra\u{df}e"], "\u{df}e", Some((0, 4..7))),
        (&["need", "le"], "needle", None),
        (&["needle"], "needles", None),
    ];
    for form in FORMS {
        for (texts, literal, expected) in &cases {
            let rows = [row(0, parts(texts), None)];
            let (found, kept) = candidates(&rows, form, request(Mode::Literal(literal)), &token);
            let label = format!("{form:?} {texts:?} for {literal:?}");
            let wanted: Vec<Won> = expected
                .iter()
                .map(|(part, range)| {
                    want(
                        0,
                        Field::Input,
                        user,
                        PartKind::Text,
                        (0, *part),
                        Some(range.clone()),
                        texts[*part],
                    )
                })
                .collect();
            check(&won(&found), &wanted, &label);
            let probe = observed(&kept.0);
            assert_eq!(probe.analyzed_rows, 0, "{label}: no analysis");
            assert_eq!(probe.scored_candidates, 0, "{label}: no scoring");
            assert_admitted_before_growth(probe);
            drop(found);
            assert_eq!(kept.0.held_bytes(), 0, "{label}");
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
        row(0, parts(&["a", "b"]), None),
        row(1, parts(&["c", "a"]), None),
        row(2, parts(&["b"]), None),
    ];
    let batch = project(&rows);
    let rank = || request(Mode::Rank(any(), &population));

    let fallback = encode(&batch, Form::Fallback, &live);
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
    assert_eq!(retried.len(), 3);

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
    assert_eq!(read.held_bytes(), loan, "only the actual loan remains");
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
        assert!(probe.completed_units(WorkUnit::Candidates) > 0);
        assert_admitted_before_growth(probe);
        assert_eq!((text.held_bytes(), read.held_bytes()), (0, 0));
        let fresh = CancellationToken::new();
        let mut read = read_work(&fresh);
        let mut text = text_work(64 << 20, &fresh);
        let whole = big_region
            .search(ranked_many(), &mut read, &mut text)
            .expect("a new token reuses the region");
        assert_eq!(whole.len(), 2100);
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

/// The measured cost of one search: its peak, its live charge and the winner bytes it keeps.
struct Cost {
    peak: usize,
    live: usize,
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
    (0..10).map(|n| row(n, history(&repeats), None)).collect()
}

/// Ten spans each with one unique winning text of at least `pad` bytes.
fn padded(pad: usize) -> Vec<Row> {
    (0..10)
        .map(|n| {
            let text = format!("needle {n} {}", "x".repeat(pad));
            row(n, parts(&[text.as_str()]), None)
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
        for grant in [few.peak, (few.peak + many.peak) / 2, many.peak - 1] {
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
            (alone_peak + long.peak) / 2,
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
        2100,
        "every candidate of the second input was metered"
    );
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
}
