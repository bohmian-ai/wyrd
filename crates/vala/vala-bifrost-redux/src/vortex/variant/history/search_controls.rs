//! Shared fixtures and executable controls for the span-candidate acceptance tests.
//!
//! The fixtures project real OTLP spans with chosen identifiers, encode them through the real
//! history region in both committed and canonical-fallback form, and build actual work contexts.
//! The controls run today against the existing history reader and text evaluator: they pin the
//! traversal order the reduction must not depend on, and prove that each measurement the
//! candidate tests rely on reports a known failure.

use std::time::{Duration, Instant};

use arrow::array::{ArrayRef, StringArray};
use arrow::record_batch::RecordBatch;
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;
use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value::Value};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::{HistoryError, HistoryRegion, HistoryWork};
use crate::vortex::text::{
    BatchText, FieldStats, Observations, Predicate, SearchError, TextWork, WorkUnit,
};

/// Input history field name.
pub(super) const INPUT: &str = "gen_ai.input.messages";
/// Output history field name.
pub(super) const OUTPUT: &str = "gen_ai.output.messages";

/// One projected span: its identifiers and captured histories.
pub(super) struct Row {
    /// Canonical 16-byte trace identifier.
    pub(super) trace: [u8; 16],
    /// Canonical 8-byte span identifier.
    pub(super) span: [u8; 8],
    /// Captured input history as JSON text.
    pub(super) input: Option<String>,
    /// Captured output history as JSON text.
    pub(super) output: Option<String>,
}

/// The binary identifier of trace number `n`, distinct for every `n`.
pub(super) fn trace_id(n: usize) -> [u8; 16] {
    let mut id = [7; 16];
    id[8..].copy_from_slice(&(u64::try_from(n).expect("small fixture") + 1).to_be_bytes());
    id
}

/// The binary identifier of span number `n`, distinct for every `n`.
pub(super) fn span_id(n: usize) -> [u8; 8] {
    (u64::try_from(n).expect("small fixture") + 1).to_be_bytes()
}

/// Span number `n` of trace number `trace` with the given captured histories.
pub(super) fn row_in(trace: usize, n: usize, input: Option<String>, output: Option<String>) -> Row {
    Row {
        trace: trace_id(trace),
        span: span_id(n),
        input,
        output,
    }
}

/// Span number `n` of trace number zero with the given captured histories.
pub(super) fn row(n: usize, input: Option<String>, output: Option<String>) -> Row {
    row_in(0, n, input, output)
}

/// A string attribute.
fn attribute(key: &str, text: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(text.to_owned())),
        }),
    }
}

/// Project `rows` through the shipped OTLP trace projection, keeping their identifiers.
pub(super) fn project(rows: &[Row]) -> RecordBatch {
    let spans = rows
        .iter()
        .map(|row| {
            let mut attributes = Vec::new();
            if let Some(input) = &row.input {
                attributes.push(attribute(INPUT, input));
            }
            if let Some(output) = &row.output {
                attributes.push(attribute(OUTPUT, output));
            }
            Span {
                trace_id: row.trace.to_vec(),
                span_id: row.span.to_vec(),
                name: "chat".to_owned(),
                kind: 3,
                start_time_unix_nano: 1_700_000_000_000_000_000,
                end_time_unix_nano: 1_700_000_000_000_000_500,
                attributes,
                ..Default::default()
            }
        })
        .collect();
    let source = ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (batch, outcome) = crate::tables::traces::project_resource_spans(&[source], None, 64 << 20)
        .expect("projection");
    assert_eq!(batch.num_rows(), rows.len());
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// A text part.
pub(super) fn text_part(content: &str) -> Json {
    json!({"type": "text", "content": content})
}

/// A tool response part holding `response`, which may nest text parts.
pub(super) fn tool_part(response: Json) -> Json {
    json!({"type": "tool_call_response", "id": "call", "response": response})
}

/// A message with an optional recorded role.
pub(super) fn message(role: Option<&str>, parts: Vec<Json>) -> Json {
    match role {
        Some(role) => json!({"role": role, "parts": parts}),
        None => json!({"parts": parts}),
    }
}

/// A captured history of `messages`.
pub(super) fn history(messages: &[Json]) -> String {
    Json::Array(messages.to_vec()).to_string()
}

/// How the region holds its histories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    /// Shared region storage.
    Committed,
    /// Every row keeps its canonical bytes because no region can be retained.
    Fallback,
}

/// Both forms, which must yield identical candidates.
pub(super) const FORMS: [Form; 2] = [Form::Committed, Form::Fallback];

/// Encode `batch` in `form` and prove the form was actually produced.
pub(super) fn encode(batch: &RecordBatch, form: Form, token: &CancellationToken) -> HistoryRegion {
    let output = match form {
        Form::Committed => 64 << 20,
        Form::Fallback => 0,
    };
    let mut work = HistoryWork::observed_with(64 << 20, output, token.clone());
    let region = HistoryRegion::encode(batch, &mut work).expect("encode");
    match form {
        Form::Committed => assert!(region.distinct_parts() > 0, "no committed history"),
        Form::Fallback => {
            assert_eq!(region.distinct_parts(), 0, "a history was committed");
            for row in 0..batch.num_rows() {
                assert_eq!(region.published_references_for_test(row), 0);
            }
        }
    }
    region
}

/// A fresh, observed read work over the caller's token.
pub(super) fn read_work(token: &CancellationToken) -> HistoryWork {
    HistoryWork::observed_with(16 << 20, 0, token.clone())
}

/// A fresh, observed text work with its own pool and the caller's token.
pub(super) fn text_work(grant: usize, token: &CancellationToken) -> TextWork {
    TextWork::new(
        crate::resources::bounded_memory_pool(grant),
        grant,
        token.clone(),
        Instant::now() + Duration::from_secs(3600),
    )
    .with_observations()
}

/// The recorded samples of `work`; a missing probe is a failure, never zero.
pub(super) fn observed(work: &TextWork) -> &Observations {
    work.observations().expect("observed text work")
}

/// Require every capacity change to have followed an admission and none to follow a refusal.
pub(super) fn assert_admitted_before_growth(probe: &Observations) {
    assert_eq!(
        probe.unadmitted_growths, 0,
        "capacity grew without a charge"
    );
    assert_eq!(probe.refused_growths, 0, "capacity grew after a refusal");
}

/// One occurrence in traversal order, with its role owned.
pub(super) type Seen = (
    &'static str,
    Option<String>,
    &'static str,
    usize,
    usize,
    String,
);

/// Every occurrence of `row` for `field`, in the order the actual reader yields them.
pub(super) fn traversal(
    region: &HistoryRegion,
    work: &mut HistoryWork,
    row: usize,
    field: &str,
) -> Vec<Seen> {
    region
        .occurrences(work)
        .expect("required read")
        .map(|item| item.expect("complete occurrence"))
        .filter(|o| o.row == row && o.field == field)
        .map(|o| {
            (
                o.field,
                o.role.map(str::to_owned),
                o.kind,
                o.message,
                o.part,
                o.text.to_owned(),
            )
        })
        .collect()
}

/// A one-column string batch for direct evaluation.
pub(super) fn column(values: &[&str]) -> RecordBatch {
    let array: ArrayRef = std::sync::Arc::new(StringArray::from(values.to_vec()));
    RecordBatch::try_from_iter([("text", array)]).expect("one column")
}

/// The captured history whose traversal order the reduction must not depend on.
///
/// Message 1 holds one recorded tool response part with two nested texts of equal length, and
/// message 2 repeats the term, so all three eligible texts tie on any score.
pub(super) fn tie_history() -> String {
    history(&[
        message(Some("assistant"), vec![text_part("pad pad")]),
        message(
            Some("user"),
            vec![tool_part(json!([
                {"type": "text", "content": "x alpha"},
                {"type": "text", "content": "alpha y"}
            ]))],
        ),
        message(Some("user"), vec![text_part("alpha z")]),
    ])
}

/// A captured input whose only text is escaped in its stored JSON: `\u00e9 needle`.
pub(super) const ESCAPED: &str =
    r#"[{"role":"user","parts":[{"type":"text","content":"\u00e9 needle"}]}]"#;

/// The decoded text of [`ESCAPED`].
pub(super) const ESCAPED_TEXT: &str = "é needle";

/// One text's bytes, which `shared_history` records under several roles and kinds.
pub(super) const SHARED: &str = "shared needle";

/// A captured history giving the same decoded bytes to every recorded identity a search can
/// restrict: assistant text (message 0), user text (1), a nested response in a user message (2),
/// tool text (3), a response in a tool message (4), and user text repeated (5).
pub(super) fn shared_history() -> String {
    history(&[
        message(Some("assistant"), vec![text_part(SHARED)]),
        message(Some("user"), vec![text_part(SHARED)]),
        message(
            Some("user"),
            vec![tool_part(json!([{"type": "text", "content": SHARED}]))],
        ),
        message(Some("tool"), vec![text_part(SHARED)]),
        message(Some("tool"), vec![tool_part(json!(SHARED))]),
        message(Some("user"), vec![text_part(SHARED)]),
    ])
}

/// Bytes of padding before the hit of [`long_text`], more than three work-limit intervals.
pub(super) const LONG_HIT: usize = 7 * 30_000;

/// A decoded value of over 200 KiB whose only `needle` is its final word.
pub(super) fn long_text() -> String {
    format!("{}needle", "filler ".repeat(30_000))
}

/// A region of one canonical row with a text part holding `text`, encoded as `form`.
pub(super) fn single(text: &str, form: Form, token: &CancellationToken) -> HistoryRegion {
    let rows = [row(
        0,
        Some(history(&[message(Some("user"), vec![text_part(text)])])),
        None,
    )];
    encode(&project(&rows), form, token)
}

/// A committed region of three one-text rows whose last row has a damaged endpoint range.
///
/// Proves on the actual reader that the read opens, yields the earlier rows' occurrences and then
/// fails with corruption and ends, so a consumer sees a valid item before the failure. The
/// projected batch lets a caller encode an intact region of the same rows.
pub(super) fn damaged_after_items(token: &CancellationToken) -> (HistoryRegion, RecordBatch) {
    let rows: Vec<Row> = (0..3)
        .map(|n| {
            let content = Some(history(&[message(Some("user"), vec![text_part("needle")])]));
            row(n, content, None)
        })
        .collect();
    let batch = project(&rows);
    let mut region = encode(&batch, Form::Committed, token);
    region.damage_endpoints_for_test(2);
    let mut read = read_work(token);
    let mut items = region.occurrences(&mut read).expect("a damaged row opens");
    let mut before = 0;
    let error = loop {
        match items.next() {
            Some(Ok(_)) => before += 1,
            Some(Err(error)) => break error,
            None => panic!("the damaged row was not reported"),
        }
    };
    assert!(before > 0, "a valid item must precede the failure");
    assert!(matches!(error, HistoryError::Corrupt { .. }), "{error:?}");
    assert!(items.next().is_none());
    drop(items);
    assert_eq!(read.held_bytes(), 0);
    (region, batch)
}

/// Read grants below the bytes `region` needs to read its canonical rows, each proven to be
/// refused by the actual reader with nothing held.
pub(super) fn short_grants(region: &HistoryRegion, token: &CancellationToken) -> Vec<usize> {
    let mut read = HistoryWork::observed_with(16 << 20, 0, token.clone());
    region
        .occurrences(&mut read)
        .expect("known good")
        .for_each(drop);
    let peak = read.observations().expect("observed").peak_bytes;
    assert!(peak > 0, "the region needs scratch to read");
    let grants = vec![0, peak / 2, peak - 1];
    for grant in &grants {
        let mut short = HistoryWork::observed_with(*grant, 0, token.clone());
        assert!(
            matches!(
                region.occurrences(&mut short),
                Err(HistoryError::Resource { .. })
            ),
            "grant {grant} of {peak}"
        );
        assert_eq!(short.held_bytes(), 0, "grant {grant}");
    }
    grants
}

/// Committed regions yield the last message first and canonical rows the first message first;
/// nested texts of one recorded part always arrive in response order.
///
/// A reduction that keeps the first or the last item among equal scores is wrong in one form
/// or the other, so candidate selection must compare recorded coordinates.
#[test]
fn history_order_and_forms() {
    let batch = project(&[row(0, Some(tie_history()), None)]);
    let nested = |message, part, text: &str| {
        (
            INPUT,
            Some("user".to_owned()),
            "tool_call_response",
            message,
            part,
            text.to_owned(),
        )
    };
    let forward: Vec<Seen> = vec![
        (
            INPUT,
            Some("assistant".to_owned()),
            "text",
            0,
            0,
            "pad pad".to_owned(),
        ),
        nested(1, 0, "x alpha"),
        nested(1, 0, "alpha y"),
        (
            INPUT,
            Some("user".to_owned()),
            "text",
            2,
            0,
            "alpha z".to_owned(),
        ),
    ];
    let token = CancellationToken::new();
    let mut seen = Vec::new();
    for form in FORMS {
        let region = encode(&batch, form, &token);
        let mut read = read_work(&token);
        seen.push(traversal(&region, &mut read, 0, INPUT));
    }
    let mut reversed_messages = forward.clone();
    reversed_messages.reverse();
    reversed_messages.swap(1, 2);
    assert_eq!(seen[0], reversed_messages, "committed order");
    assert_eq!(seen[1], forward, "canonical order");
    assert_ne!(seen[0], seen[1], "the two forms must order differently");
}

/// Prove the measurements the candidate tests use, on the real text evaluator.
///
/// Evaluations are counted where analysis happens, a refusal is observed before capacity grows,
/// an absent probe is absent rather than zero, and every probe reports a known failure.
#[test]
fn text_probe_controls() {
    let token = CancellationToken::new();
    let batch = column(&["Straße", "STRASSE", "other"]);
    let stats = FieldStats::try_new(3, 3, &[("strasse", 2)]).expect("population");

    let mut work = text_work(16 << 20, &token);
    let bound =
        BatchText::bind(&batch, "text", Predicate::Token("strasse"), &mut work).expect("bind");
    work.reset_observations();
    let filter = bound.exact(None, &mut work).expect("filter");
    let probe = observed(&work);
    assert_eq!((probe.analyzed_rows, probe.body_decodes), (3, 3));
    assert_eq!(probe.scored_candidates, 0);
    assert_eq!(filter.truth(), [Some(true), Some(true), Some(false)]);
    assert_admitted_before_growth(probe);
    work.reset_observations();
    let ranked = bound.exact(Some(&stats), &mut work).expect("ranked");
    assert_eq!(observed(&work).scored_candidates, 2);
    assert_eq!(observed(&work).analyzed_rows, 3);
    assert_eq!(ranked.scores().expect("scores")[2], None);
    drop((filter, ranked, bound));
    assert_eq!(work.held_bytes(), 0);

    let silent = TextWork::new(
        crate::resources::bounded_memory_pool(1 << 20),
        1 << 20,
        token.clone(),
        Instant::now() + Duration::from_secs(60),
    );
    assert!(
        silent.observations().is_none(),
        "an unobserved work has no samples"
    );

    let mut control = text_work(1 << 20, &token);
    control.exercise_uncharged_growth_for_test();
    assert_eq!(observed(&control).unadmitted_growths, 1);

    let mut denied = text_work(16 << 20, &token);
    let bound =
        BatchText::bind(&batch, "text", Predicate::Token("strasse"), &mut denied).expect("bind");
    denied.reset_observations();
    denied.refuse_next_output_reservation_for_test();
    assert!(matches!(
        bound.exact(None, &mut denied),
        Err(SearchError::Resource { .. })
    ));
    assert_eq!(observed(&denied).output_refusals, 1);
    assert_admitted_before_growth(observed(&denied));
    drop(bound);
    assert_eq!(denied.held_bytes(), 0);

    let mut peak_work = text_work(16 << 20, &token);
    let bound =
        BatchText::bind(&batch, "text", Predicate::Token("strasse"), &mut peak_work).expect("bind");
    drop(bound.exact(Some(&stats), &mut peak_work).expect("measure"));
    let peak = observed(&peak_work).peak_bytes;
    drop(bound);
    assert!(peak > 0);
    for grant in [peak - 1, peak / 2, 0] {
        let mut work = text_work(grant, &token);
        let result = BatchText::bind(&batch, "text", Predicate::Token("strasse"), &mut work)
            .and_then(|bound| bound.exact(Some(&stats), &mut work).map(drop));
        assert!(
            matches!(result, Err(SearchError::Resource { .. })),
            "grant {grant}"
        );
        let probe = observed(&work);
        assert!(probe.refusals > 0, "grant {grant}");
        assert_admitted_before_growth(probe);
        assert_eq!(work.held_bytes(), 0);
    }
}

/// Pin the evidence the candidate expectations take from the text evaluator: truth, first positive
/// range in decoded UTF-8 bytes, and the exact scores for the supplied populations.
#[test]
fn text_expected_evidence() {
    use Predicate::{All, Any, Not, Or, Phrase, Token};
    let token = CancellationToken::new();
    let any = || Any(&["a", "b"], 1);
    let negative = || Or(Box::new(Token("a")), Box::new(Not(Box::new(Token("b")))));
    let cases: Vec<(Predicate<'_>, &str, Option<std::ops::Range<usize>>)> = vec![
        (Token("needle"), "needle first", Some(0..6)),
        (Token("needle"), "needle second", Some(0..6)),
        (Token("nested"), "needle nested", Some(7..13)),
        (Token("orphan"), "needle orphan", Some(7..13)),
        (Token("third"), "needle third", Some(7..12)),
        (Token("decoy"), "decoy needle", Some(0..5)),
        (Token("red"), "red", Some(0..3)),
        (Phrase("needle first"), "needle first", Some(0..6)),
        (Token("strasse"), "Straße", Some(0..7)),
        (Token("strasse"), "STRASSE", Some(0..7)),
        (Token("alpha"), "x alpha", Some(2..7)),
        (Token("alpha"), "alpha y", Some(0..5)),
        (Token("needle"), "shared needle", Some(7..13)),
        (any(), "a", Some(0..1)),
        (negative(), "c", None),
    ];
    for (predicate, text, range) in cases {
        let batch = column(&[text]);
        let mut work = text_work(16 << 20, &token);
        let bound = BatchText::bind(&batch, "text", predicate.clone(), &mut work).expect("bind");
        let answer = bound.exact(None, &mut work).expect("exact");
        assert_eq!(answer.truth(), [Some(true)], "{predicate:?} on {text:?}");
        assert_eq!(
            answer.source_ranges(0).first().cloned(),
            range,
            "{predicate:?} on {text:?}"
        );
    }
    let misses: Vec<(Predicate<'_>, &str)> = vec![
        (Phrase("red fox"), "red"),
        (Phrase("red fox"), "fox"),
        (All(&["red", "fox"]), "red"),
        (Token("needle"), "no match here"),
        (negative(), "b"),
    ];
    for (predicate, text) in misses {
        let batch = column(&[text]);
        let mut work = text_work(16 << 20, &token);
        let bound = BatchText::bind(&batch, "text", predicate.clone(), &mut work).expect("bind");
        let answer = bound.exact(None, &mut work).expect("exact");
        assert_eq!(answer.truth(), [Some(false)], "{predicate:?} on {text:?}");
    }
    let ln = |df: f64| (4.0 / (df + 0.5)).ln();
    let scored: Vec<(Predicate<'_>, &str, FieldStats, f64)> = vec![
        (
            any(),
            "a",
            FieldStats::try_new(3, 3, &[("a", 1), ("b", 2)]).expect("stats"),
            ln(1.0),
        ),
        (
            any(),
            "b",
            FieldStats::try_new(3, 3, &[("a", 1), ("b", 2)]).expect("stats"),
            ln(2.0),
        ),
        (
            any(),
            "b",
            FieldStats::try_new(3, 3, &[("a", 2), ("b", 1)]).expect("stats"),
            ln(1.0),
        ),
        (
            any(),
            "a",
            FieldStats::try_new(3, 3, &[("a", 2), ("b", 2)]).expect("stats"),
            ln(2.0),
        ),
        (
            any(),
            "a a a",
            FieldStats::try_new(3, 3, &[("a", 1), ("b", 2)]).expect("stats"),
            1.1 * ln(1.0),
        ),
        (
            Token("strasse"),
            "Straße",
            FieldStats::try_new(3, 3, &[("strasse", 1)]).expect("stats"),
            ln(1.0),
        ),
        (
            Token("alpha"),
            "x alpha",
            FieldStats::try_new(3, 6, &[("alpha", 1)]).expect("stats"),
            ln(1.0),
        ),
        (
            Token("needle"),
            "shared needle",
            FieldStats::try_new(3, 6, &[("needle", 1)]).expect("stats"),
            ln(1.0),
        ),
        (
            Token("a"),
            "a t5",
            FieldStats::try_new(2100, 4200, &[("a", 2100)]).expect("stats"),
            (1.0 + 0.5 / 2100.5f64).ln(),
        ),
        (
            negative(),
            "c",
            FieldStats::try_new(3, 3, &[("a", 1), ("b", 2)]).expect("stats"),
            0.0,
        ),
    ];
    for (predicate, text, stats, expected) in scored {
        let batch = column(&[text]);
        let mut work = text_work(16 << 20, &token);
        let bound = BatchText::bind(&batch, "text", predicate.clone(), &mut work).expect("bind");
        let answer = bound.exact(Some(&stats), &mut work).expect("ranked");
        let score = answer.scores().expect("scores")[0].expect("matched");
        assert!(
            (score - expected).abs() < 1e-12,
            "{predicate:?} on {text:?}: {score} != {expected}"
        );
    }
}

/// Pin [`HistoryRegion::occurrences`] behavior on the shared fixtures: escaped text is lent
/// until the work is reused or dropped, and one text's bytes arrive under every recorded identity.
#[test]
fn history_escaped_loan_and_shared_bytes() {
    let token = CancellationToken::new();
    let plain = single("plain needle", Form::Fallback, &token);
    for form in FORMS {
        let escaped = encode(
            &project(&[row(0, Some(ESCAPED.to_owned()), None)]),
            form,
            &token,
        );
        let mut read = read_work(&token);
        let seen = traversal(&escaped, &mut read, 0, INPUT);
        let user = Some("user".to_owned());
        assert_eq!(
            seen,
            [(INPUT, user, "text", 0, 0, ESCAPED_TEXT.to_owned())],
            "{form:?}"
        );
        match form {
            Form::Fallback => {
                assert!(read.held_bytes() > 0, "the decoded text is lent");
                assert_eq!(traversal(&plain, &mut read, 0, INPUT).len(), 1);
                assert_eq!(read.held_bytes(), 0, "an exclusive use released the loan");
                traversal(&escaped, &mut read, 0, INPUT);
                assert!(read.held_bytes() > 0);
                let pool = read.grant_for_test();
                drop(read);
                assert_eq!(pool.reserved(), 0, "the work's drop released the loan");
            }
            Form::Committed => assert_eq!(read.held_bytes(), 0, "committed text is never lent"),
        }
    }

    let batch = project(&[row(0, Some(shared_history()), None)]);
    let expected: Vec<Seen> = [
        ("assistant", "text", 0),
        ("user", "text", 1),
        ("user", "tool_call_response", 2),
        ("tool", "text", 3),
        ("tool", "tool_call_response", 4),
        ("user", "text", 5),
    ]
    .into_iter()
    .map(|(role, kind, message)| {
        (
            INPUT,
            Some(role.to_owned()),
            kind,
            message,
            0,
            SHARED.to_owned(),
        )
    })
    .collect();
    for form in FORMS {
        let region = encode(&batch, form, &token);
        let mut read = read_work(&token);
        let mut seen = traversal(&region, &mut read, 0, INPUT);
        seen.sort_by_key(|o| o.3);
        assert_eq!(
            seen, expected,
            "{form:?}: identity travels with the occurrence"
        );
    }
}

/// Pin that projection keeps independent trace and span identifiers and the reader yields each
/// row's own evidence, so a pair is never recoverable from the span alone.
#[test]
fn projection_keeps_pair_identity() {
    use arrow::array::{Array, FixedSizeBinaryArray};
    let token = CancellationToken::new();
    let content = |text: &str| Some(history(&[message(Some("user"), vec![text_part(text)])]));
    let rows = [
        row_in(0, 0, content("needle alpha"), None),
        row_in(1, 0, content("needle beta"), None),
        row_in(0, 1, content("needle gamma"), None),
    ];
    let batch = project(&rows);
    let ids = |name: &str| -> Vec<Vec<u8>> {
        let column = batch.column_by_name(name).expect("column");
        let ids = column
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .expect("binary identifiers");
        (0..ids.len()).map(|i| ids.value(i).to_vec()).collect()
    };
    assert_eq!(
        ids("trace_id"),
        [trace_id(0), trace_id(1), trace_id(0)].map(|id| id.to_vec())
    );
    assert_eq!(
        ids("span_id"),
        [span_id(0), span_id(0), span_id(1)].map(|id| id.to_vec())
    );
    for form in FORMS {
        let region = encode(&batch, form, &token);
        for (row, text) in ["needle alpha", "needle beta", "needle gamma"]
            .into_iter()
            .enumerate()
        {
            let mut read = read_work(&token);
            let seen = traversal(&region, &mut read, row, INPUT);
            assert_eq!(seen.len(), 1, "{form:?} row {row}");
            assert_eq!(seen[0].5, text, "{form:?} row {row}");
        }
    }
}

/// Pin failure fixtures on [`HistoryRegion::occurrences`]: a failure after a valid item, and reads
/// whose required scratch is refused, each leaving nothing held and an intact retry readable.
#[test]
fn history_failures_after_items_and_short_reads() {
    let token = CancellationToken::new();
    let (damaged, batch) = damaged_after_items(&token);
    let mut read = read_work(&token);
    assert!(matches!(
        traversal_result(&damaged, &mut read),
        Err(HistoryError::Corrupt { .. })
    ));
    let intact = encode(&batch, Form::Committed, &token);
    assert_eq!(traversal_result(&intact, &mut read).expect("intact"), 3);
    assert_eq!(read.held_bytes(), 0);

    let fallback = encode(&batch, Form::Fallback, &token);
    for grant in short_grants(&fallback, &token) {
        let mut short = HistoryWork::observed_with(grant, 0, token.clone());
        assert!(matches!(
            traversal_result(&fallback, &mut short),
            Err(HistoryError::Resource { .. })
        ));
        assert_eq!(traversal_result(&fallback, &mut read).expect("funded"), 3);
    }
}

/// The occurrences of `region` counted, or the first error of opening or reading it.
///
/// # Errors
/// Returns any [`HistoryError`] produced when opening [`HistoryRegion::occurrences`] or advancing
/// through an occurrence item.
fn traversal_result(region: &HistoryRegion, work: &mut HistoryWork) -> Result<usize, HistoryError> {
    let mut count = 0;
    for item in region.occurrences(work)? {
        item?;
        count += 1;
    }
    Ok(count)
}

/// Pin the long-value fixture on the real reader and the real evaluator: the value survives
/// projection in both forms, and an armed deadline on input bytes is observed inside a scan that
/// crosses several work-limit intervals, with progress before and after the interruption.
#[test]
fn text_long_value_interruption() {
    let token = CancellationToken::new();
    let long = long_text();
    assert_eq!(long.rfind("needle"), Some(LONG_HIT));
    assert!(long.len() > 3 * WorkUnit::InputBytes.limit());
    for form in FORMS {
        let region = single(&long, form, &token);
        let mut read = read_work(&token);
        let seen = traversal(&region, &mut read, 0, INPUT);
        assert_eq!(seen.len(), 1, "{form:?}");
        assert_eq!(seen[0].5, long, "{form:?}");
    }

    let batch = column(&[&long]);
    let mut work = text_work(64 << 20, &token);
    let bound =
        BatchText::bind(&batch, "text", Predicate::Token("needle"), &mut work).expect("bind");
    work.reset_observations();
    drop(bound.exact(None, &mut work).expect("whole scan"));
    let whole = observed(&work).completed_units(WorkUnit::InputBytes);
    assert!(whole > 3 * WorkUnit::InputBytes.limit(), "{whole}");

    work.reset_observations();
    work.expire_after_first_unit_for_test(WorkUnit::InputBytes);
    assert!(matches!(
        bound.exact(None, &mut work),
        Err(SearchError::Deadline { .. })
    ));
    let probe = observed(&work);
    assert!(probe.injected_after(WorkUnit::InputBytes).is_some());
    let done = probe.completed_units(WorkUnit::InputBytes);
    assert!(done > 0 && done < whole, "{done} of {whole}");
    assert!(
        probe
            .intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|n| *n <= WorkUnit::InputBytes.limit())
    );
    drop(bound);
    assert_eq!(work.held_bytes(), 0);
}
