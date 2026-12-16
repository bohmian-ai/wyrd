//! Regression coverage for bounded output, finalization recovery, opaque parts, native identity,
//! cancellation, damaged references, decode capacity and lent fallback text, through the real
//! trace projection.

use std::mem::size_of;
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, Int32Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use tokio_util::sync::CancellationToken;
use wyrd_tonic::otlp::common::v1::{
    AnyValue, ArrayValue, KeyValue, KeyValueList, any_value::Value,
};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::plan::history_fields;
use super::work::OBSERVED_OUTPUT_BYTES;
use super::{Columns, HistoryError, HistoryRegion, HistoryWork};
use crate::oracle::fused::test_support::count_thread_allocations;

/// Input history field name.
const INPUT: &str = "gen_ai.input.messages";

/// One owned occurrence: row, field, role, kind, message, part and text.
type Owned = (
    usize,
    &'static str,
    Option<String>,
    &'static str,
    usize,
    usize,
    String,
);

/// An attribute `key` holding `value`.
fn attribute(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// A string value.
fn string(value: &str) -> Value {
    Value::StringValue(value.to_owned())
}

/// A key-value list value.
fn object(values: Vec<KeyValue>) -> Value {
    Value::KvlistValue(KeyValueList { values })
}

/// An array value whose `None` elements are recorded without a value.
fn array(values: Vec<Option<Value>>) -> Value {
    Value::ArrayValue(ArrayValue {
        values: values.into_iter().map(|value| AnyValue { value }).collect(),
    })
}

/// The canonical trace batch of one span per entry of `rows`, each with those attributes.
fn project(rows: Vec<Vec<KeyValue>>) -> RecordBatch {
    let count = rows.len();
    let spans = rows
        .into_iter()
        .enumerate()
        .map(|(i, attributes)| Span {
            trace_id: vec![1; 16],
            span_id: vec![u8::try_from(i + 1).expect("small fixture"); 8],
            name: "chat".to_owned(),
            kind: 3,
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_000_000_000_500,
            attributes,
            ..Default::default()
        })
        .collect();
    let source = ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (batch, outcome) = crate::tables::traces::project_resource_spans(&[source], None, 32 << 20)
        .expect("projection");
    assert_eq!(batch.num_rows(), count);
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// One JSON input history per label, one user text message per letter.
fn histories(labels: &[&str]) -> RecordBatch {
    project(
        labels
            .iter()
            .map(|label| {
                let messages: Vec<_> = label
                    .chars()
                    .map(|c| {
                        serde_json::json!({
                            "role": "user",
                            "parts": [{"type": "text", "content": c.to_string()}]
                        })
                    })
                    .collect();
                vec![attribute(
                    INPUT,
                    string(&serde_json::Value::Array(messages).to_string()),
                )]
            })
            .collect(),
    )
}

/// Decode `region` and require byte-identical columns.
fn exact(batch: &RecordBatch, region: &HistoryRegion, read: &mut HistoryWork) {
    let restored = region.decode(read).expect("decode");
    assert_eq!(batch, &restored);
}

/// Every occurrence of `region`, sorted, or the first error.
///
/// # Errors
///
/// Returns the error of opening the read or of its first failed item.
fn read_all(region: &HistoryRegion, read: &mut HistoryWork) -> Result<Vec<Owned>, HistoryError> {
    let mut all = region
        .occurrences(read)?
        .map(|item| {
            item.map(|o| {
                (
                    o.row,
                    o.field,
                    o.role.map(str::to_owned),
                    o.kind,
                    o.message,
                    o.part,
                    o.text.to_owned(),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    all.sort();
    Ok(all)
}

/// The expected occurrence of user text `text` at `message` and `part` of row `row`.
fn user_text(row: usize, message: usize, part: usize, text: &str) -> Owned {
    (
        row,
        INPUT,
        Some("user".to_owned()),
        "text",
        message,
        part,
        text.to_owned(),
    )
}

/// Every occurrence of the single-letter histories `labels`.
fn letters(labels: &[&str]) -> Vec<Owned> {
    let mut all: Vec<_> = labels
        .iter()
        .enumerate()
        .flat_map(|(row, label)| {
            label
                .char_indices()
                .map(move |(message, c)| user_text(row, message, 0, &c.to_string()))
        })
        .collect();
    all.sort();
    all
}

/// Working peak and retained bytes of encoding `labels` alone under an ample grant.
fn cost(labels: &[&str]) -> (usize, usize) {
    let mut work = HistoryWork::observed(32 << 20);
    let region = HistoryRegion::encode(&histories(labels), &mut work).expect("preflight");
    assert!(region.endpoint(0).is_some());
    let peak = work.observations().expect("observed").peak_bytes;
    let retained = work.retained_bytes();
    drop(region);
    assert_eq!(work.held_bytes(), 0);
    (peak, retained)
}

/// Check the working ceiling and that every observed growth was admitted.
fn bounded(work: &HistoryWork, grant: usize) {
    let probe = work.observations().expect("observed");
    assert!(probe.peak_bytes <= grant);
    assert_eq!(probe.unadmitted_growths, 0);
    assert_eq!(probe.refused_growths, 0);
    assert!(probe.max_retries <= 1);
}

/// Each overflow seals its region against the output budget at exactly its content, retries the
/// next history in an empty region, and a budget one byte short drops only the last region.
#[test]
fn region_splits_retain_exact_bounded_output() {
    let labels = ["AB", "CD", "EF", "GH"];
    let grant = labels
        .iter()
        .map(|label| cost(&[label]).0)
        .max()
        .expect("labels");
    let batch = histories(&labels);
    let mut work = HistoryWork::observed(grant);
    let region = HistoryRegion::encode(&batch, &mut work).expect("splits");
    bounded(&work, grant);
    let probe = work.observations().expect("observed");
    for row in 0..labels.len() {
        let node = region.endpoint(row).expect("committed");
        assert_eq!(region.region_of(node), row);
        if row > 0 {
            assert!(probe.overflowed_in(row, row - 1));
            assert_eq!(probe.retry_region(row), Some(row));
            assert_eq!(probe.histories_before_retry(row), 0);
        }
    }
    let retained = work.retained_bytes();
    assert!(retained > 0 && probe.peak_retained_bytes >= retained);
    assert_eq!(work.held_bytes(), retained);
    let mut read = HistoryWork::observed(32 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        letters(&labels)
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);

    let budget = retained - 1;
    let mut short = HistoryWork::observed_with(grant, budget, CancellationToken::new());
    let region = HistoryRegion::encode(&batch, &mut short).expect("output refusal");
    bounded(&short, grant);
    let probe = short.observations().expect("observed");
    assert!(probe.refusals > 0 && probe.peak_retained_bytes <= budget);
    for row in 0..labels.len() - 1 {
        assert!(region.endpoint(row).is_some());
    }
    assert_eq!(region.endpoint(labels.len() - 1), None);
    assert_eq!(region.published_references_for_test(labels.len() - 1), 0);
    assert!(short.retained_bytes() <= budget);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        letters(&labels)
    );
    drop(region);
    assert_eq!(short.held_bytes(), 0);
}

/// An output budget one byte short of AB's retained cost keeps the row canonical and retains
/// nothing while the result lives, although part of the region was admitted.
#[test]
fn one_byte_short_output_budget_retains_nothing() {
    let (grant, retained) = cost(&["AB"]);
    let batch = histories(&["AB"]);
    let mut work = HistoryWork::observed_with(grant, retained - 1, CancellationToken::new());
    let region = HistoryRegion::encode(&batch, &mut work).expect("canonical");
    bounded(&work, grant);
    let probe = work.observations().expect("observed");
    assert!(probe.refusals > 0 && probe.peak_retained_bytes > 0);
    assert_eq!(region.endpoint(0), None);
    assert_eq!(region.published_references_for_test(0), 0);
    assert_eq!(work.retained_bytes(), 0);
    assert_eq!(work.held_bytes(), 0);
    let mut read = HistoryWork::observed(16 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        letters(&["AB"])
    );
}

/// A zero output budget keeps every row canonical and holds nothing.
#[test]
fn zero_output_budget_keeps_rows_canonical() {
    let batch = histories(&["AB"]);
    let mut work = HistoryWork::observed_with(16 << 20, 0, CancellationToken::new());
    let region = HistoryRegion::encode(&batch, &mut work).expect("canonical");
    assert_eq!(region.endpoint(0), None);
    assert_eq!(work.held_bytes(), 0);
    let mut read = HistoryWork::observed(16 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        letters(&["AB"])
    );
}

/// A zero-grant canonical fallback retains its column handles without a heap allocation or a
/// charge, and rebuilds the exact batch after the input batch is gone.
#[test]
fn zero_grant_fallback_retains_columns_without_allocating() {
    let batch = histories(&["AB"]);
    let index = batch.schema().index_of("attributes").expect("attributes");
    let work = HistoryWork::observed_with(0, 0, CancellationToken::new());
    let (columns, allocations) =
        count_thread_allocations(|| Columns::retain(&batch, index, &work).expect("inline"));
    assert_eq!(allocations, 0);
    assert_eq!(columns.iter().count(), batch.num_columns() - 1);
    drop(columns);

    let mut work = HistoryWork::observed_with(0, 0, CancellationToken::new());
    let region = HistoryRegion::encode(&histories(&["AB"]), &mut work).expect("canonical");
    let probe = work.observations().expect("observed");
    assert_eq!(probe.unadmitted_growths, 0);
    assert_eq!((work.held_bytes(), work.retained_bytes()), (0, 0));
    let mut read = HistoryWork::observed(16 << 20);
    exact(&batch, &region, &mut read);
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// A schema wider than the inline column slots charges its remaining handles to the output budget
/// while the region lives, refuses them under a zero output budget, and still rebuilds exactly.
#[test]
fn wide_schema_charges_overflow_columns() {
    let canonical = histories(&["AB"]);
    let extra: Vec<(String, ArrayRef)> = (0..40)
        .map(|i| {
            (
                format!("extra_{i}"),
                Arc::new(Int32Array::from(vec![i])) as ArrayRef,
            )
        })
        .collect();
    let mut fields: Vec<Field> = canonical
        .schema()
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    fields.extend(
        extra
            .iter()
            .map(|(name, _)| Field::new(name, DataType::Int32, false)),
    );
    let mut columns = canonical.columns().to_vec();
    columns.extend(extra.into_iter().map(|(_, column)| column));
    let wide = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("wide batch");

    let mut refused = HistoryWork::observed_with(0, 0, CancellationToken::new());
    assert!(matches!(
        HistoryRegion::encode(&wide, &mut refused),
        Err(HistoryError::Resource { .. })
    ));
    assert_eq!(refused.held_bytes(), 0);

    let mut work = HistoryWork::observed(0);
    let region = HistoryRegion::encode(&wide, &mut work).expect("overflow retained");
    assert!(work.retained_bytes() > 0);
    assert_eq!(work.observations().expect("observed").unadmitted_growths, 0);
    let mut read = HistoryWork::observed(16 << 20);
    exact(&wide, &region, &mut read);
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// A large history rejected after AB leaves exactly AB's content retained and no working bytes.
#[test]
fn rejected_history_after_ab_retains_only_ab() {
    let (grant, alone) = cost(&["AB"]);
    let oversized = "CDEF".repeat(512);
    let labels = ["AB", oversized.as_str()];
    let batch = histories(&labels);
    let mut work = HistoryWork::observed(grant);
    let region = HistoryRegion::encode(&batch, &mut work).expect("rollover");
    bounded(&work, grant);
    let probe = work.observations().expect("observed");
    assert_eq!(probe.retries_for_row(1), 1);
    assert!(region.endpoint(0).is_some());
    assert_eq!(region.endpoint(1), None);
    assert_eq!(work.optional_bytes_for_region(1), 0);
    assert_eq!(work.retained_bytes(), alone);
    assert_eq!(work.held_bytes(), alone);
    let mut read = HistoryWork::observed(32 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        letters(&labels)
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// A competing claim on the grant leaves encoding exactly the remainder.
#[test]
fn competing_reservation_bounds_encode() {
    let (peak, _) = cost(&["AB"]);
    let batch = histories(&["AB"]);
    let grant = 16 << 20;
    for (left, fits) in [(peak, true), (peak - 1, false)] {
        let mut work = HistoryWork::observed(grant);
        let competing = work.reserve_for_test(grant - left).expect("claim");
        work.reset_observations();
        let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
        bounded(&work, grant);
        assert_eq!(region.endpoint(0).is_some(), fits);
        if !fits {
            assert_eq!(work.held_bytes(), grant - left);
        }
        let mut read = HistoryWork::observed(32 << 20);
        exact(&batch, &region, &mut read);
        drop(region);
        drop(competing);
        assert_eq!(work.held_bytes(), 0);
    }
}

/// A final reservation of CD refused at its real admission after AB committed keeps CD canonical
/// without a retry, and AB stays committed in the same region.
#[test]
fn final_refusal_after_committed_history_keeps_it_canonical() {
    let batch = histories(&["AB", "CD"]);
    let grant = 16 << 20;
    let mut work = HistoryWork::observed(grant);
    work.refuse_finalization_for_test(1);
    let region = HistoryRegion::encode(&batch, &mut work).expect("canonical CD");
    bounded(&work, grant);
    let probe = work.observations().expect("observed");
    assert!(probe.refusals > 0);
    assert_eq!(probe.finalization_refusals_for_row(1), 1);
    assert!(probe.staged_parts_before_final_refusal(1) > 0);
    assert!(!probe.overflowed_in(1, 0));
    assert_eq!(probe.retries_for_row(1), 0);
    let ab = region.endpoint(0).expect("AB");
    assert_eq!(region.region_of(ab), 0);
    assert_eq!(region.endpoint(1), None);
    assert_eq!(region.published_references_for_test(1), 0);
    assert_eq!(work.held_bytes(), work.retained_bytes());
    let mut read = HistoryWork::observed(32 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        letters(&["AB", "CD"])
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// Some grant admits every staged part but refuses the real final reservation, which is then
/// recorded and falls back without any injection.
#[test]
fn genuine_final_refusal_falls_back() {
    let (peak, _) = cost(&["AB"]);
    let batch = histories(&["AB"]);
    let mut found = false;
    for grant in (0..peak).rev() {
        let mut work = HistoryWork::observed(grant);
        let region = HistoryRegion::encode(&batch, &mut work).expect("fallback");
        bounded(&work, grant);
        let probe = work.observations().expect("observed");
        assert_eq!(region.endpoint(0), None);
        assert_eq!(work.held_bytes(), 0);
        if probe.finalization_refusals_for_row(0) > 0 {
            assert!(probe.staged_parts_before_final_refusal(0) > 0);
            let mut read = HistoryWork::observed(32 << 20);
            exact(&batch, &region, &mut read);
            found = true;
            break;
        }
    }
    assert!(found);
}

/// An opaque part keeps its ordinal and its text-bearing sibling is read, natively and in JSON,
/// whether the histories are shared or canonical.
#[test]
fn opaque_parts_keep_sibling_ordinals() {
    let text = object(vec![
        attribute("type", string("text")),
        attribute("content", string("A")),
    ]);
    let native = array(vec![Some(object(vec![
        attribute("role", string("user")),
        attribute("parts", array(vec![None, Some(text)])),
    ]))]);
    let json = string(r#"[{"role":"user","parts":[null,{"type":"text","content":"A"}]}]"#);
    let batch = project(vec![
        vec![attribute(INPUT, native)],
        vec![attribute(INPUT, json)],
    ]);
    for (grant, shared) in [(16 << 20, true), (0, false)] {
        let mut work = HistoryWork::observed(grant);
        let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
        for row in 0..2 {
            assert_eq!(region.endpoint(row).is_some(), shared);
        }
        let mut read = HistoryWork::observed(16 << 20);
        exact(&batch, &region, &mut read);
        assert_eq!(
            read_all(&region, &mut read).expect("read"),
            vec![user_text(0, 0, 1, "A"), user_text(1, 0, 1, "A")]
        );
        drop(region);
        assert_eq!(work.held_bytes(), 0);
    }
}

/// The exact input history bytes of `row`.
fn history_bytes(batch: &RecordBatch, row: usize) -> Vec<u8> {
    let attributes = batch
        .column_by_name("attributes")
        .expect("attributes")
        .as_struct();
    let metadata = attributes.column(0).as_binary::<i32>().value(row);
    let value = attributes.column(1).as_binary::<i32>().value(row);
    let (range, _) = history_fields(metadata, value)[0]
        .clone()
        .expect("input history");
    value[range].to_vec()
}

/// The metadata bytes of `row`.
fn metadata_bytes(batch: &RecordBatch, row: usize) -> Vec<u8> {
    let attributes = batch
        .column_by_name("attributes")
        .expect("attributes")
        .as_struct();
    attributes.column(0).as_binary::<i32>().value(row).to_vec()
}

/// One native user message whose single part names its text under `content_key`, plus the
/// attribute `extra`.
fn native_row(content_key: &str, extra: &str) -> Vec<KeyValue> {
    let part = object(vec![
        attribute("type", string("text")),
        attribute(content_key, string("A")),
    ]);
    let message = object(vec![
        attribute("role", string("user")),
        attribute("parts", array(vec![Some(part)])),
    ]);
    vec![
        attribute(INPUT, array(vec![Some(message)])),
        attribute(extra, Value::IntValue(1)),
    ]
}

/// Identical native histories share their part and prefix although an unrelated attribute key
/// gives each row a different dictionary.
#[test]
fn unrelated_attribute_keys_share_native_prefix() {
    let batch = project(vec![
        native_row("content", "z1"),
        native_row("content", "z2"),
    ]);
    assert_eq!(history_bytes(&batch, 0), history_bytes(&batch, 1));
    assert_ne!(metadata_bytes(&batch, 0), metadata_bytes(&batch, 1));
    let mut work = HistoryWork::observed(16 << 20);
    work.force_hash_collisions_for_test();
    let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
    assert!(region.endpoint(0).is_some());
    assert_eq!(region.endpoint(0), region.endpoint(1));
    assert_eq!(region.distinct_parts(), 1);
    let mut read = HistoryWork::observed(16 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        vec![user_text(0, 0, 0, "A"), user_text(1, 0, 0, "A")]
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// Byte-identical native histories whose field ids name different keys stay distinct even when
/// every hash collides.
#[test]
fn different_referenced_names_stay_distinct() {
    let batch = project(vec![native_row("content", "z"), native_row("contenu", "z")]);
    assert_eq!(history_bytes(&batch, 0), history_bytes(&batch, 1));
    let mut work = HistoryWork::observed(16 << 20);
    work.force_hash_collisions_for_test();
    let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
    let (first, second) = (region.endpoint(0), region.endpoint(1));
    assert!(first.is_some() && second.is_some());
    assert_ne!(first, second);
    assert_eq!(region.distinct_parts(), 2);
    assert!(work.observations().expect("observed").byte_comparisons > 0);
    let mut read = HistoryWork::observed(16 << 20);
    exact(&batch, &region, &mut read);
    assert_eq!(
        read_all(&region, &mut read).expect("read"),
        vec![user_text(0, 0, 0, "A")]
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// A pre-cancelled encode stops even when its zero grant would refuse every admission.
#[test]
fn pre_cancelled_zero_grant_encode_is_cancelled() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut work = HistoryWork::observed_with(0, OBSERVED_OUTPUT_BYTES, cancel);
    assert!(matches!(
        HistoryRegion::encode(&histories(&["AB"]), &mut work),
        Err(HistoryError::Cancelled { parts: 0 })
    ));
    assert_eq!(work.held_bytes(), 0);
}

/// A committed tool response with two texts in one part stops at the second text once the caller
/// cancels between them, and the read ends having released its scratch.
#[test]
fn committed_read_observes_cancellation_between_texts_of_one_part() {
    let batch = project(vec![vec![attribute(
        INPUT,
        string(
            r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"x","response":[{"type":"text","content":"a"},{"type":"text","content":"b"}]}]}]"#,
        ),
    )]]);
    let region =
        HistoryRegion::encode(&batch, &mut HistoryWork::observed(16 << 20)).expect("coded");
    assert!(region.endpoint(0).is_some());
    let cancel = CancellationToken::new();
    let mut read = HistoryWork::observed_with(16 << 20, 0, cancel.clone());
    let mut items = region.occurrences(&mut read).expect("read");
    assert_eq!(items.next().expect("first").expect("text").text, "a");
    cancel.cancel();
    assert!(matches!(
        items.next(),
        Some(Err(HistoryError::Cancelled { parts: 1 }))
    ));
    assert!(items.next().is_none());
    drop(items);
    assert_eq!(read.held_bytes(), 0);
}

/// A canonical read stops before a row whose histories hold no parts once the caller cancels, and
/// releases its scratch.
#[test]
fn canonical_read_observes_cancellation_between_partless_rows() {
    let empty = r#"[{"role":"user","parts":[]}]"#;
    let batch = project(vec![
        vec![attribute(INPUT, string(empty))],
        vec![attribute(INPUT, string(empty))],
    ]);
    let region = HistoryRegion::encode(&batch, &mut HistoryWork::observed(0)).expect("plain");
    assert_eq!(region.endpoint(0), None);
    assert_eq!(region.endpoint(1), None);
    let mut read = HistoryWork::observed(16 << 20);
    assert_eq!(read_all(&region, &mut read).expect("read"), Vec::new());
    read.cancel_at_canonical_row_for_test(1);
    assert!(matches!(
        region.occurrences(&mut read),
        Err(HistoryError::Cancelled { parts: 0 })
    ));
    assert_eq!(read.held_bytes(), 0);
}

/// Decode holds its rebuilt buffers and both column lists at once: a grant of exactly their sum
/// decodes at that peak, and one byte less fails as a resource error holding nothing.
#[test]
fn decode_charges_simultaneous_output_capacity() {
    let batch = histories(&["AB", "AB"]);
    let region =
        HistoryRegion::encode(&batch, &mut HistoryWork::observed(16 << 20)).expect("coded");
    assert!(region.endpoint(0).is_some());
    let attributes = batch
        .column_by_name("attributes")
        .expect("attributes")
        .as_struct();
    let rows = batch.num_rows();
    let binary: usize = (0..2)
        .map(|at| {
            let child = attributes.column(at).as_binary::<i32>();
            (0..rows).map(|row| child.value(row).len()).sum::<usize>()
        })
        .sum();
    let offsets = 2 * (rows + 1) * size_of::<i32>();
    let lists = (2 + batch.num_columns()) * size_of::<ArrayRef>();
    let simultaneous = offsets + binary + lists;

    let mut read = HistoryWork::observed(simultaneous);
    exact(&batch, &region, &mut read);
    let probe = read.observations().expect("observed");
    assert_eq!(probe.peak_bytes, simultaneous);
    assert_eq!(probe.unadmitted_growths, 0);
    assert_eq!(read.held_bytes(), 0);

    let mut short = HistoryWork::observed(simultaneous - 1);
    assert!(matches!(
        region.decode(&mut short),
        Err(HistoryError::Resource { .. })
    ));
    assert_eq!(short.held_bytes(), 0);
}

/// Required decode and both occurrence passes stop on cancellation and release their scratch.
#[test]
fn required_reads_observe_cancellation() {
    let batch = histories(&["AB", "AB"]);
    let mut writer = HistoryWork::observed(16 << 20);
    let coded = HistoryRegion::encode(&batch, &mut writer).expect("coded");
    let canonical = HistoryRegion::encode(&batch, &mut HistoryWork::observed(0)).expect("plain");

    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut read = HistoryWork::observed_with(16 << 20, 0, cancel);
    assert!(matches!(
        coded.decode(&mut read),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(read.held_bytes(), 0);
    assert!(matches!(
        canonical.occurrences(&mut read),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(read.held_bytes(), 0);

    let cancel = CancellationToken::new();
    let mut read = HistoryWork::observed_with(16 << 20, 0, cancel.clone());
    let mut items = coded.occurrences(&mut read).expect("read");
    assert!(items.next().expect("first").is_ok());
    cancel.cancel();
    assert!(matches!(
        items.next(),
        Some(Err(HistoryError::Cancelled { .. }))
    ));
    assert!(items.next().is_none());
    drop(items);
    assert_eq!(read.held_bytes(), 0);
}

/// A damaged endpoint range, or an endpoint naming no node, fails decode and the occurrence read,
/// releases everything, and the same reader then reads a valid region in full.
#[test]
fn damaged_endpoints_are_corrupt() {
    let batch = histories(&["AB"]);
    let mut writer = HistoryWork::observed(16 << 20);
    let valid = HistoryRegion::encode(&batch, &mut writer).expect("valid");
    let damages: [fn(&mut HistoryRegion, usize); 2] = [
        HistoryRegion::damage_endpoints_for_test,
        HistoryRegion::clear_endpoint_nodes_for_test,
    ];
    for damage in damages {
        let mut damaged = HistoryRegion::encode(&batch, &mut writer).expect("damaged");
        damage(&mut damaged, 0);
        let mut read = HistoryWork::observed(16 << 20);
        assert!(matches!(
            damaged.decode(&mut read),
            Err(HistoryError::Corrupt { .. })
        ));
        assert_eq!(read.held_bytes(), 0);
        assert!(matches!(
            read_all(&damaged, &mut read),
            Err(HistoryError::Corrupt { .. })
        ));
        assert_eq!(read.held_bytes(), 0);
        exact(&batch, &valid, &mut read);
        assert_eq!(read_all(&valid, &mut read).expect("read"), letters(&["AB"]));
        assert_eq!(read.held_bytes(), 0);
    }
}

/// A damaged text range fails the occurrence read instead of hiding the part's text, while the
/// intact bytes still decode, and the same reader then reads a valid region in full.
#[test]
fn damaged_text_range_is_corrupt() {
    let batch = histories(&["AB"]);
    let mut writer = HistoryWork::observed(16 << 20);
    let valid = HistoryRegion::encode(&batch, &mut writer).expect("valid");
    let mut damaged = HistoryRegion::encode(&batch, &mut writer).expect("damaged");
    damaged.damage_texts_for_test(0);
    let mut read = HistoryWork::observed(16 << 20);
    assert!(matches!(
        read_all(&damaged, &mut read),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(read.held_bytes(), 0);
    exact(&batch, &damaged, &mut read);
    assert_eq!(read_all(&valid, &mut read).expect("read"), letters(&["AB"]));
    assert_eq!(read.held_bytes(), 0);
}

/// Decoded fallback text outlives its iterator and is released by the next exclusive use of the
/// work or by the work's drop.
#[test]
fn escaped_fallback_text_lives_until_reuse_or_drop() {
    let batch = project(vec![vec![attribute(
        INPUT,
        string(r#"[{"role":"user","parts":[{"type":"text","content":"A\nB"}]}]"#),
    )]]);
    assert!(
        history_bytes(&batch, 0)
            .windows(2)
            .any(|pair| pair == br"\n")
    );
    let region = HistoryRegion::encode(&batch, &mut HistoryWork::observed(0)).expect("plain");
    assert_eq!(region.endpoint(0), None);
    let expected = vec![user_text(0, 0, 0, "A\nB")];
    let mut read = HistoryWork::observed(16 << 20);
    assert_eq!(read_all(&region, &mut read).expect("read"), expected);
    assert!(read.held_bytes() > 0);
    exact(&batch, &region, &mut read);
    assert_eq!(read.held_bytes(), 0);
    assert_eq!(read_all(&region, &mut read).expect("read"), expected);
    let grant = read.grant_for_test();
    assert!(grant.reserved() > 0);
    drop(read);
    assert_eq!(grant.reserved(), 0);
}

/// An in-bounds empty endpoint span or zero node depth after valid rows fails decode,
/// occurrences, and search atomically with corruption and releases all held bytes.
#[test]
fn in_bounds_empty_endpoints_and_zero_depth_are_corrupt() {
    use super::search::{CandidateError, Field, Mode, SearchRequest};
    use crate::vortex::text::{Predicate, TextWork};

    let batch = histories(&["A", "BC"]);
    let mut writer = HistoryWork::observed(16 << 20);
    let damages: [fn(&mut HistoryRegion, usize); 2] = [
        HistoryRegion::empty_endpoints_for_test,
        HistoryRegion::zero_node_depth_for_test,
    ];
    for damage in damages {
        let mut damaged = HistoryRegion::encode(&batch, &mut writer).expect("encode");
        assert!(damaged.endpoint(0).is_some() && damaged.endpoint(1).is_some());
        damage(&mut damaged, 1);

        let mut read = HistoryWork::observed(16 << 20);
        assert!(matches!(
            damaged.decode(&mut read),
            Err(HistoryError::Corrupt { .. })
        ));
        assert_eq!(read.held_bytes(), 0);

        assert!(matches!(
            read_all(&damaged, &mut read),
            Err(HistoryError::Corrupt { .. })
        ));
        assert_eq!(read.held_bytes(), 0);

        let mut text = TextWork::new(
            crate::resources::bounded_memory_pool(16 << 20),
            16 << 20,
            CancellationToken::new(),
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        let request = SearchRequest {
            field: Field::Input,
            roles: &[],
            kinds: &[],
            mode: Mode::Filter(Predicate::Token("a")),
        };
        assert!(matches!(
            damaged.search(request, &mut read, &mut text),
            Err(CandidateError::History(HistoryError::Corrupt { .. }))
        ));
        assert_eq!((read.held_bytes(), text.held_bytes()), (0, 0));
    }
}

/// A message object without `parts` keeps its raw bytes and message ordinal while sibling
/// messages remain searchable across JSON and native Variant in both committed and fallback forms.
#[test]
fn missing_parts_preserves_siblings_and_ordinals() {
    use super::search::{Field, Mode, PartKind, SearchRequest};
    use crate::vortex::text::{Predicate, TextWork};

    let text_part = |content: &str| {
        object(vec![
            attribute("type", string("text")),
            attribute("content", string(content)),
        ])
    };
    let msg = |role: Option<&str>, parts: Option<Vec<Option<Value>>>| {
        let mut fields = Vec::new();
        if let Some(role) = role {
            fields.push(attribute("role", string(role)));
        }
        if let Some(parts) = parts {
            fields.push(attribute("parts", array(parts)));
        }
        Some(object(fields))
    };
    let native_before = array(vec![
        msg(Some("assistant"), None),
        msg(Some("user"), Some(vec![Some(text_part("needle"))])),
    ]);
    let native_after = array(vec![
        msg(Some("user"), Some(vec![Some(text_part("needle"))])),
        msg(Some("assistant"), None),
    ]);
    let json_before = string(
        r#"[{"role":"assistant"},{"role":"user","parts":[{"type":"text","content":"needle"}]}]"#,
    );
    let json_after = string(
        r#"[{"role":"user","parts":[{"type":"text","content":"needle"}]},{"role":"assistant"}]"#,
    );
    let malformed = string(r#"[{"role":"assistant",{"role":"user"}]"#);
    let non_array_parts = string(
        r#"[{"role":"assistant","parts":null},{"role":"user","parts":[{"type":"text","content":"needle"}]}]"#,
    );
    let non_object_msg =
        string(r#"[123,{"role":"user","parts":[{"type":"text","content":"needle"}]}]"#);
    let duplicate_parts = string(
        r#"[{"role":"assistant","parts":[],"parts":[]},{"role":"user","parts":[{"type":"text","content":"needle"}]}]"#,
    );

    let batch = project(vec![
        vec![attribute(INPUT, native_before)],
        vec![attribute(INPUT, native_after)],
        vec![attribute(INPUT, json_before)],
        vec![attribute(INPUT, json_after)],
        vec![attribute(INPUT, malformed)],
        vec![attribute(INPUT, non_array_parts)],
        vec![attribute(INPUT, non_object_msg)],
        vec![attribute(INPUT, duplicate_parts)],
    ]);

    for (grant, expect_committed) in [(16 << 20, true), (0, false)] {
        let mut work = HistoryWork::observed(grant);
        let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
        for row in 0..4 {
            assert_eq!(region.endpoint(row).is_some(), expect_committed);
        }
        for row in 4..8 {
            assert_eq!(region.endpoint(row), None);
        }

        let mut read = HistoryWork::observed(16 << 20);
        exact(&batch, &region, &mut read);
        assert_eq!(
            read_all(&region, &mut read).expect("occurrences"),
            vec![
                user_text(0, 1, 0, "needle"),
                user_text(1, 0, 0, "needle"),
                user_text(2, 1, 0, "needle"),
                user_text(3, 0, 0, "needle"),
            ]
        );

        let mut text = TextWork::new(
            crate::resources::bounded_memory_pool(16 << 20),
            16 << 20,
            CancellationToken::new(),
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        let found = region
            .search(
                SearchRequest {
                    field: Field::Input,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("needle")),
                },
                &mut read,
                &mut text,
            )
            .expect("search");
        let actual: Vec<_> = found
            .iter()
            .map(|c| {
                (
                    c.span_id()[0],
                    c.role().map(str::to_owned),
                    c.kind(),
                    c.message(),
                    c.part(),
                    c.text().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                (
                    1,
                    Some("user".to_owned()),
                    PartKind::Text,
                    1,
                    0,
                    "needle".to_owned()
                ),
                (
                    2,
                    Some("user".to_owned()),
                    PartKind::Text,
                    0,
                    0,
                    "needle".to_owned()
                ),
                (
                    3,
                    Some("user".to_owned()),
                    PartKind::Text,
                    1,
                    0,
                    "needle".to_owned()
                ),
                (
                    4,
                    Some("user".to_owned()),
                    PartKind::Text,
                    0,
                    0,
                    "needle".to_owned()
                ),
            ]
        );
        drop(found);
        assert_eq!(text.held_bytes(), 0);
        drop(region);
        assert_eq!(work.held_bytes(), 0);
    }
}
