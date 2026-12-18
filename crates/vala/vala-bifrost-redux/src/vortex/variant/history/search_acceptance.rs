//! Span-candidate acceptance journeys (Scenarios 1 and 2) over the actual history reader and
//! text evaluator.

use std::collections::BTreeSet;
use std::ops::Range;

use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use super::HistoryRegion;
use super::search::{Candidates, Field, Mode, PartKind, SearchRequest};
use super::search_controls::{
    ESCAPED, ESCAPED_TEXT, FORMS, Form, INPUT, OUTPUT, Row, assert_admitted_before_growth, encode,
    history, message, observed, project, read_work, row, row_in, shared_history, span_id,
    text_part, text_work, tie_history, tool_part, trace_id,
};
use crate::vortex::text::{FieldStats, Predicate, TextWork};
use crate::vortex::variant::history::HistoryWork;

/// One winning candidate in comparable form for assertion checks.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Won {
    /// Canonical 16-byte trace identifier of the winning span.
    pub(super) trace: [u8; 16],
    /// Canonical 8-byte span identifier of the winning span.
    pub(super) span: [u8; 8],
    /// Logical history field searched (`Field::Input` or `Field::Output`).
    pub(super) field: Field,
    /// Recorded message role of the winning occurrence, if present.
    pub(super) role: Option<String>,
    /// Recorded part kind (`PartKind::Text` or `PartKind::ToolResponse`).
    pub(super) kind: PartKind,
    /// Zero-based message ordinal within the span's history.
    pub(super) message: usize,
    /// Zero-based part ordinal within that message.
    pub(super) part: usize,
    /// First positive lexical or literal match byte range in `text`, if any.
    pub(super) range: Option<Range<usize>>,
    /// Owned decoded UTF-8 text of the winning occurrence.
    pub(super) text: String,
    /// BM25 score when produced by `Mode::Rank`, or `None` for filter/literal.
    pub(super) score: Option<f64>,
}

/// The order in which winners are compared: by trace and span pair, then field.
pub(super) fn pair(w: &Won) -> ([u8; 16], [u8; 8], bool) {
    (w.trace, w.span, matches!(w.field, Field::Output))
}

/// The candidates ordered by trace and span pair.
pub(super) fn won(candidates: &Candidates) -> Vec<Won> {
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
pub(super) fn want(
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
pub(super) fn in_trace(trace: usize, winner: Won) -> Won {
    Won {
        trace: trace_id(trace),
        ..winner
    }
}

/// `want` for spans `0..count`.
pub(super) fn each(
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
pub(super) fn scored(mut wanted: Vec<Won>, score: f64) -> Vec<Won> {
    for w in &mut wanted {
        w.score = Some(score);
    }
    wanted
}

/// Compare winners exactly regardless of order, scores to binary64 rounding.
pub(super) fn check(actual: &[Won], expected: &[Won], label: &str) {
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
pub(super) fn ln_score(df: f64) -> f64 {
    (4.0 / (df + 0.5)).ln()
}

/// A request over the input history with no role or kind restriction.
pub(super) const fn request(mode: Mode<'_>) -> SearchRequest<'_> {
    SearchRequest {
        field: Field::Input,
        roles: &[],
        kinds: &[],
        mode,
    }
}

/// Search with fresh works over `token`, returning everything that must stay alive.
pub(super) fn find(
    region: &HistoryRegion,
    request: SearchRequest<'_>,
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
pub(super) fn stats(a: u64, b: u64) -> FieldStats {
    FieldStats::try_new(3, 3, &[("a", a), ("b", b)]).expect("population")
}

/// A history of one user message with the given text parts.
pub(super) fn parts(texts: &[&str]) -> String {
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
            let output = Some(history(&[message(
                Some("assistant"),
                vec![text_part("needle answer")],
            )]));
            row(n, Some(history(&messages)), output)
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
        _ => unreachable!("search_acceptance tests Input/Output"),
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
pub(super) fn eligible(
    region: &HistoryRegion,
    token: &CancellationToken,
) -> (BTreeSet<String>, usize) {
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

/// Everything a search result's works and region need to stay alive.
pub(super) type Kept = (TextWork, HistoryWork, HistoryRegion);

/// Search one projected span batch with `request` and return its candidates.
pub(super) fn candidates(
    rows: &[Row],
    form: Form,
    request: SearchRequest<'_>,
    token: &CancellationToken,
) -> (Candidates, Kept) {
    let region = encode(&project(rows), form, token);
    let (found, text, read) = find(&region, request, token);
    (found, (text, read, region))
}

/// Merge partial winners of one span, in either arrival order.
pub(super) fn merged(first: Candidates, second: Candidates, token: &CancellationToken) -> Vec<Won> {
    let mut text = text_work(64 << 20, token);
    let combined = first.merge(second, &mut text).expect("merge");
    let winners = won(&combined);
    drop(combined);
    assert_eq!(text.held_bytes(), 0);
    winners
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
            Some(history(&[message(Some("user"), vec![text_part(text)])])),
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
#[test]
fn retain_winning_text() {
    use Predicate::Token;
    let token = CancellationToken::new();
    let rows: Vec<Row> = (0..10)
        .map(|n| row(n, Some(ESCAPED.to_owned()), None))
        .collect();
    let batch = project(&rows);
    let plain_rows = [row(0, Some(parts(&["plain needle"])), None)];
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

/// Track which trace and span pair each candidate belongs to; a span identifier alone is not one.
#[test]
fn keep_trace_and_span_pairs() {
    use Predicate::{Any, Token};
    let token = CancellationToken::new();
    let user = Some("user");
    let (first, second) = (0, 1);
    let content = |order: &[usize]| -> Vec<Row> {
        let rows = [
            row_in(first, 0, Some(parts(&["needle alpha"])), None),
            row_in(second, 0, Some(parts(&["zz", "needle beta"])), None),
            row_in(first, 1, Some(parts(&["needle gamma"])), None),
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
                row_in(first, 0, Some(parts(&["zz", "b"])), None),
                row_in(second, 0, Some(parts(&["zz", "zz", "a"])), None),
                row_in(first, 1, Some(parts(&["b"])), None),
            ]
        };
        let after = || {
            vec![
                row_in(first, 0, Some(parts(&["a", "zz"])), None),
                row_in(second, 0, Some(parts(&["b", "zz", "zz"])), None),
                row_in(second, 2, Some(parts(&["a"])), None),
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
            at(second, 2, 0, 0..1, "a", ln_score(1.0)),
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

        let filter = || request(Mode::Filter(any()));
        let filter_winners: Vec<_> = winners
            .iter()
            .cloned()
            .map(|mut w| {
                if w.trace == trace_id(second) && w.span == span_id(0) {
                    w.part = 0;
                    w.text = "b".to_owned();
                }
                w.score = None;
                w
            })
            .collect();
        let unsplit = vec![
            row_in(first, 0, Some(parts(&["a", "b"])), None),
            row_in(second, 0, Some(parts(&["b", "zz", "a"])), None),
            row_in(first, 1, Some(parts(&["b"])), None),
            row_in(second, 2, Some(parts(&["a"])), None),
        ];
        let (whole_filter, _wf) = candidates(&unsplit, form, filter(), &token);
        check(&won(&whole_filter), &filter_winners, "unsplit filter");
        let (left_f, _lf) = candidates(&before(), form, filter(), &token);
        let (right_f, _rf) = candidates(&after(), form, filter(), &token);
        check(
            &merged(left_f, right_f, &token),
            &filter_winners,
            "split filter",
        );
        let (left_f, _lf) = candidates(&before(), form, filter(), &token);
        let (right_f, _rf) = candidates(&after(), form, filter(), &token);
        check(
            &merged(right_f, left_f, &token),
            &filter_winners,
            "split filter, reversed",
        );
    }
}

/// Judge every occurrence by its own role and kind even when its decoded bytes are shared,
/// including missing-role occurrences sharing the exact same bytes.
#[test]
fn judge_each_occurrence_of_shared_text() {
    use Predicate::Token;
    type SharedCase<'a> = (
        &'a str,
        &'a [&'a str],
        &'a [PartKind],
        Option<(&'a str, PartKind, usize)>,
    );
    const TOOL: &[PartKind] = &[PartKind::ToolResponse];
    const BOTH: &[PartKind] = &[PartKind::Text, PartKind::ToolResponse];

    let token = CancellationToken::new();
    let shared_with_missing_role = || {
        Some(history(&[
            message(None, vec![text_part("shared needle")]),
            message(Some("assistant"), vec![text_part("shared needle")]),
            message(Some("user"), vec![text_part("shared needle")]),
            message(
                Some("user"),
                vec![tool_part(
                    json!([{"type": "text", "content": "shared needle"}]),
                )],
            ),
            message(Some("tool"), vec![text_part("shared needle")]),
            message(Some("tool"), vec![tool_part(json!("shared needle"))]),
            message(None, vec![tool_part(json!("shared needle"))]),
        ]))
    };
    let rows_shared: Vec<Row> = (0..3)
        .map(|n| row(n, Some(shared_history()), None))
        .collect();
    let rows_missing: Vec<Row> = (0..3)
        .map(|n| row(n, shared_with_missing_role(), None))
        .collect();
    let batch = project(&rows_shared);
    let batch_missing = project(&rows_missing);
    let population = FieldStats::try_new(3, 6, &[("needle", 1)]).expect("population");
    let (text, tool) = (PartKind::Text, PartKind::ToolResponse);
    let cases: Vec<SharedCase<'_>> = vec![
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
                assert!(occurrences >= 3, "{label}: the text appears in every span");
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

        let region_missing = encode(&batch_missing, form, &token);
        let (found_default, _, _) = find(
            &region_missing,
            request(Mode::Filter(Token("needle"))),
            &token,
        );
        check(
            &won(&found_default),
            &(0..3)
                .map(|n| {
                    want(
                        n,
                        Field::Input,
                        None,
                        text,
                        (0, 0),
                        Some(7..13),
                        "shared needle",
                    )
                })
                .collect::<Vec<_>>(),
            "missing role admitted when unrestricted",
        );
        for restricted in ["user", "assistant", "tool"] {
            let (found_restricted, _, _) = find(
                &region_missing,
                SearchRequest {
                    roles: &[restricted],
                    ..request(Mode::Filter(Token("needle")))
                },
                &token,
            );
            assert!(
                won(&found_restricted)
                    .iter()
                    .all(|w| w.role.as_deref() == Some(restricted)),
                "missing role never matches {restricted}"
            );
        }
        let (found_tool_resp, _, _) = find(
            &region_missing,
            SearchRequest {
                roles: &["user"],
                kinds: TOOL,
                ..request(Mode::Filter(Token("needle")))
            },
            &token,
        );
        assert!(
            won(&found_tool_resp)
                .iter()
                .all(|w| w.role.as_deref() == Some("user") && w.kind == tool)
        );
    }
}

/// Literal mode is a case-sensitive substring search of decoded bytes, inside words and per part.
#[test]
fn find_literal_bytes_exactly() {
    type LiteralCase<'a> = (&'a [&'a str], &'a str, Option<(usize, Range<usize>)>);
    let token = CancellationToken::new();
    let user = Some("user");
    let cases: Vec<LiteralCase<'_>> = vec![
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
            let rows = [row(0, Some(parts(texts)), None)];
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
            let (whole, _keep) =
                candidates(&one(Some(parts(&["a", "b"])), None), form, ranked(), &token);
            check(&won(&whole), &expected, "unsplit");
            let (losing, _l) = candidates(
                &one(Some(parts(&["zz", "b"])), None),
                form,
                ranked(),
                &token,
            );
            let (winning, _w) = candidates(
                &one(Some(parts(&["a", "zz"])), None),
                form,
                ranked(),
                &token,
            );
            let (again_losing, _al) = candidates(
                &one(Some(parts(&["zz", "b"])), None),
                form,
                ranked(),
                &token,
            );
            let (again_winning, _aw) = candidates(
                &one(Some(parts(&["a", "zz"])), None),
                form,
                ranked(),
                &token,
            );
            check(&merged(losing, winning, &token), &expected, "split");
            check(
                &merged(again_winning, again_losing, &token),
                &expected,
                "split, reversed",
            );
        }

        let population = stats(1, 2);
        let repeated: Vec<Row> = (0..5)
            .map(|n| row(n, Some(parts(&["a", "b"])), None))
            .collect();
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

        let loud = Some(history(&[
            message(Some("assistant"), vec![text_part("a a a")]),
            message(user, vec![text_part("a"), text_part("b")]),
            message(user, vec![tool_part(json!("a a a a"))]),
        ]));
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
            let region = encode(
                &project(&one(Some(parts(&[first, second])), None)),
                form,
                &token,
            );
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
            row(0, Some(parts(&["Straße"])), None),
            row(1, Some(parts(&["STRASSE"])), None),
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

        let both = vec![row(0, Some(parts(&["a", "b"])), Some(parts(&["a", "b"])))];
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

        let negative = || Or(Box::new(Token("a")), Box::new(Not(Box::new(Token("b")))));
        let rows = vec![
            row(0, Some(parts(&["c"])), None),
            row(1, Some(parts(&["c", "a"])), None),
            row(2, Some(parts(&["b"])), None),
        ];
        let (found, text) = candidates(
            &rows,
            form,
            request(Mode::Rank(negative(), &population)),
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
        assert!(observed(&text.0).scored_candidates > 0);
        drop(text);

        let (filtered_neg, filter_neg_text) =
            candidates(&rows, form, request(Mode::Filter(negative())), &token);
        let expected_filter = vec![
            want(0, Field::Input, user, PartKind::Text, (0, 0), None, "c"),
            want(1, Field::Input, user, PartKind::Text, (0, 0), None, "c"),
        ];
        check(
            &won(&filtered_neg),
            &expected_filter,
            "filter parity on negative branch",
        );
        let ranked_pairs: Vec<_> = won(&found).iter().map(pair).collect();
        let filtered_pairs: Vec<_> = won(&filtered_neg).iter().map(pair).collect();
        assert_eq!(filtered_pairs, ranked_pairs, "same matching span pairs");
        assert_eq!(observed(&filter_neg_text.0).scored_candidates, 0);
        drop(filter_neg_text);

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
            let region = encode(&project(&one(Some(tie_history()), None)), form, &token);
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
            Some(history(&[
                message(Some("assistant"), vec![text_part("pad pad")]),
                message(
                    user,
                    vec![tool_part(json!([
                        {"type": "text", "content": first}, {"type": "text", "content": second}
                    ]))],
                ),
                message(user, vec![text_part(third)]),
            ]))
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
