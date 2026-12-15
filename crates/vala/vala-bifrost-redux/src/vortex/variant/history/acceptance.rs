//! Lossless local history coding from the shipped OTLP projection.
use super::{HistoryError, HistoryRegion, HistoryWork};
use arrow::record_batch::RecordBatch;
use wyrd_queue::variant::variant_cell_to_json;
use wyrd_tonic::otlp::common::v1::{
    AnyValue, ArrayValue, KeyValue, KeyValueList, any_value::Value,
};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

/// Preserve the input representation all the way to the projection owner.
fn attribute(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// Produce canonical, independently identifiable rows through real trace projection.
fn spans(inputs: &[Option<Value>], outputs: &[(usize, Value)]) -> RecordBatch {
    let spans = inputs
        .iter()
        .enumerate()
        .map(|(i, input)| {
            let mut attributes = vec![attribute("example.number", Value::IntValue(7))];
            if let Some(value) = input {
                attributes.push(attribute("gen_ai.input.messages", value.clone()));
            }
            if let Some((_, value)) = outputs.iter().find(|(row, _)| *row == i) {
                attributes.push(attribute("gen_ai.output.messages", value.clone()));
            }
            Span {
                trace_id: vec![1; 16],
                span_id: vec![u8::try_from(i + 1).expect("small fixture"); 8],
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
    let (batch, outcome) = crate::tables::traces::project_resource_spans(&[source], None, 32 << 20)
        .expect("projection");
    assert_eq!(batch.num_rows(), inputs.len());
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// Compare every logical attribute, including exact string spelling and absent keys.
fn assert_round_trip(original: &RecordBatch, restored: &RecordBatch) {
    assert_eq!(original.schema(), restored.schema());
    assert_eq!(original.num_rows(), restored.num_rows());
    for (index, field) in original.schema().fields().iter().enumerate() {
        if field.name() == "attributes" {
            for row in 0..original.num_rows() {
                let expected =
                    variant_cell_to_json(original.column(index).as_ref(), row).expect("original");
                let actual =
                    variant_cell_to_json(restored.column(index).as_ref(), row).expect("restored");
                assert_eq!(actual, expected);
            }
        } else {
            assert_eq!(
                original.column(index).as_ref(),
                restored.column(index).as_ref()
            );
        }
    }
}

/// Encode repeated message sequences without inferring ancestry from time or IDs.
fn histories(labels: &[&str]) -> RecordBatch {
    let inputs: Vec<_> = labels.iter().map(|text| {
        let messages: Vec<_> = text.chars().map(|c| serde_json::json!({"role":"user","parts":[{"type":"text","content":c.to_string()}]})).collect();
        Some(Value::StringValue(serde_json::Value::Array(messages).to_string()))
    }).collect();
    spans(&inputs, &[])
}

/// Compare the full multiset using original coordinates, irrespective of traversal order.
type Evidence<'a> = (
    usize,
    &'a str,
    Option<&'a str>,
    &'a str,
    usize,
    usize,
    &'a str,
);

/// Read the production occurrence stream, including canonical values that require scratch.
fn evidence(region: &HistoryRegion, read: &mut HistoryWork, expected: &[Evidence<'_>]) {
    let mut remaining = expected.to_vec();
    let occurrences = region.occurrences(read).expect("required read");
    for item in occurrences {
        let o = item.expect("complete occurrence");
        let actual = (o.row, o.field, o.role, o.kind, o.message, o.part, o.text);
        let index = remaining
            .iter()
            .position(|tuple| *tuple == actual)
            .unwrap_or_else(|| panic!("unexpected or duplicate occurrence {actual:?}"));
        remaining.swap_remove(index);
    }
    assert!(remaining.is_empty(), "missing {remaining:?}");
}

/// Expected decoded text comes from fixture labels, independent of storage or extraction.
fn check_labels(region: &HistoryRegion, labels: &[&str], read: &mut HistoryWork) {
    let mut expected = Vec::new();
    for (row, label) in labels.iter().enumerate() {
        for message in 0..label.len() {
            expected.push((
                row,
                "gen_ai.input.messages",
                Some("user"),
                "text",
                message,
                0,
                &label[message..message + 1],
            ));
        }
    }
    evidence(region, read, &expected);
}

/// Inspect actual parent links and decoded occurrence ordinals, including retries and branches.
#[test]
fn share_exact_prefixes() {
    let batch = histories(&["A", "AB", "ABC", "ABD", "BD", "AB", "ABB"]);
    let mut work = HistoryWork::observed(16 << 20);
    work.force_hash_collisions_for_test();
    let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
    assert_eq!(region.distinct_parts(), 4);
    let ab = region.endpoint(1).expect("AB");
    assert_eq!(region.parent(ab), region.endpoint(0));
    for row in [2, 3, 6] {
        assert_eq!(
            region.parent(region.endpoint(row).expect("branch")),
            Some(ab)
        );
    }
    assert_ne!(region.endpoint(2), region.endpoint(3));
    assert_eq!(region.endpoint(5), Some(ab));
    assert_ne!(region.parent(region.endpoint(4).expect("BD")), Some(ab));
    assert_eq!(region.residual_shared_part_bytes(), 0);
    check_labels(
        &region,
        &["A", "AB", "ABC", "ABD", "BD", "AB", "ABB"],
        &mut work,
    );
    assert_round_trip(&batch, &region.decode(&mut work).expect("decode"));
    assert!(
        work.observations()
            .expect("collision probe")
            .byte_comparisons
            > 0
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// Native arrays and escaped strings yield the same text while preserving their exact recorded forms.
#[test]
fn preserve_typed_and_opaque_parts() {
    let string = |value: &str| Value::StringValue(value.into());
    let object = |values| Value::KvlistValue(KeyValueList { values });
    let array = |value| {
        Value::ArrayValue(ArrayValue {
            values: vec![AnyValue { value: Some(value) }],
        })
    };
    let part = object(vec![
        attribute("type", string("text")),
        attribute("content", string("A")),
    ]);
    let message = object(vec![
        attribute("role", string("user")),
        attribute("parts", array(part)),
    ]);
    let batch = spans(
        &[
            Some(array(message)),
            Some(string(
                r#"[ { "role" : "user", "parts":[{"type":"text","content":"\u0041"}] } ]"#,
            )),
            Some(string("not JSON")),
            Some(string(
                r#"[{"role":"user","parts":[{"type":"unknown","content":"hidden"}]}]"#,
            )),
            None,
            Some(string(
                r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"id","response":"secret"}]}]"#,
            )),
            Some(string(
                r#"[{"role":"assistant","parts":[{"type":"text","content":"first"},{"type":"text","content":"second"}]},{"parts":[{"type":"text","content":"third"}]}]"#,
            )),
            Some(string(
                r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"nested","response":[{"type":"text","content":"private"}]}]}]"#,
            )),
        ],
        &[(
            6,
            string(
                r#"[{"role":"assistant","parts":[{"type":"text","content":"answer"},{"type":"text","content":"second"}]}]"#,
            ),
        )],
    );
    let mut work = HistoryWork::observed(16 << 20);
    let region = HistoryRegion::encode(&batch, &mut work).expect("encode");
    assert_round_trip(&batch, &region.decode(&mut work).expect("decode"));
    let input = "gen_ai.input.messages";
    let output = "gen_ai.output.messages";
    evidence(
        &region,
        &mut work,
        &[
            (0, input, Some("user"), "text", 0, 0, "A"),
            (1, input, Some("user"), "text", 0, 0, "A"),
            (5, input, Some("tool"), "tool_call_response", 0, 0, "secret"),
            (6, input, Some("assistant"), "text", 0, 0, "first"),
            (6, input, Some("assistant"), "text", 0, 1, "second"),
            (6, input, None, "text", 1, 0, "third"),
            (6, output, Some("assistant"), "text", 0, 0, "answer"),
            (6, output, Some("assistant"), "text", 0, 1, "second"),
            (
                7,
                input,
                Some("tool"),
                "tool_call_response",
                0,
                0,
                "private",
            ),
        ],
    );
    drop(region);
    assert_eq!(work.held_bytes(), 0);
}

/// Require ordered admission at every observed capacity change and a hard caller ceiling.
fn accounting(work: &HistoryWork, grant: usize, growth: bool) {
    let probe = work.observations().expect("reservation and capacity trace");
    assert!(probe.peak_bytes <= grant);
    assert_eq!(probe.unadmitted_growths, 0);
    assert_eq!(probe.refused_growths, 0);
    assert!(probe.max_retries <= 1);
    if growth {
        assert!(probe.growths > 0 && probe.admissions > 0 && probe.peak_bytes > 0);
    }
}

/// Traverse the actual local edges back to the root, independent of canonical decoding.
fn committed(region: &HistoryRegion, row: usize, expected: &str) -> usize {
    let endpoint = region.endpoint(row).expect("committed history");
    let owner = region.region_of(endpoint);
    let mut node = Some(endpoint);
    for letter in expected.chars().rev() {
        let target = node.expect("reachable prefix");
        assert_eq!(region.region_of(target), owner);
        let part = region
            .part_target_for_test(target, 0)
            .expect("reachable part");
        assert_eq!(region.region_of_part(part), owner);
        assert_eq!(region.part_text_for_test(part), letter.to_string());
        node = region.parent(target);
    }
    assert_eq!(node, None);
    owner
}

/// Verify all eligible positions and full evidence through required read admission.
fn recovered(region: &HistoryRegion, batch: &RecordBatch, labels: &[&str]) {
    let mut read = HistoryWork::observed(32 << 20);
    check_labels(region, labels, &mut read);
    accounting(&read, 32 << 20, false);
    assert_eq!(read.held_bytes(), 0);
    read.reset_observations();
    assert_round_trip(batch, &region.decode(&mut read).expect("full evidence"));
    accounting(&read, 32 << 20, true);
    assert_eq!(read.held_bytes(), 0);
}

/// Establish a real individual fit before using the same grant to force a split.
fn cost(label: &str) -> usize {
    let mut work = HistoryWork::observed(32 << 20);
    let batch = histories(&[label]);
    let accepted = HistoryRegion::encode(&batch, &mut work).expect("preflight");
    committed(&accepted, 0, label);
    accounting(&work, 32 << 20, true);
    let peak = work.observations().expect("accounting").peak_bytes;
    drop(accepted);
    assert_eq!(work.held_bytes(), 0);
    peak
}

/// Verify balance, retry attribution and release before inspecting the canonical fallback.
fn rollover(second: &str, grant: usize, refuse_finalization: bool, expect_both: bool) {
    let labels = ["AB", second];
    let batch = histories(&labels);
    let mut work = HistoryWork::observed(grant);
    if refuse_finalization {
        work.refuse_finalization_for_test(1);
    }
    let regions = HistoryRegion::encode(&batch, &mut work).expect("rollover");
    accounting(&work, grant, true);
    let first = committed(&regions, 0, "AB");
    let probe = work.observations().expect("split trace");
    assert_eq!(probe.retries_for_row(0), 0);
    assert_eq!(probe.retries_for_row(1), 1);
    assert!(probe.overflowed_in(1, first));
    let retry = probe.retry_region(1).expect("actual retry");
    assert_ne!(first, retry);
    assert_eq!(probe.histories_before_retry(1), 0);
    if refuse_finalization {
        assert!(probe.staged_parts_before_final_refusal(1) > 0);
        assert_eq!(probe.finalization_refusals_for_row(1), 1);
    }
    if expect_both {
        assert_eq!(committed(&regions, 1, second), retry);
    } else {
        assert!(probe.refusals > 0);
        assert_eq!(regions.endpoint(1), None);
        assert_eq!(regions.published_references_for_test(1), 0);
        assert_eq!(work.optional_bytes_for_region(retry), 0);
    }
    recovered(&regions, &batch, &labels);
    drop(regions);
    assert_eq!(work.held_bytes(), 0);
}

/// Interrupt after real part processing and reject a cancellation noticed only at completion.
fn interrupted_history() {
    let label = "ABCD".repeat(2048);
    let batch = histories(&[&label]);
    let grant = 64 << 20;
    let mut work = HistoryWork::observed(grant);
    let region = HistoryRegion::encode(&batch, &mut work).expect("full control");
    assert!(region.endpoint(0).is_some());
    assert_round_trip(
        &batch,
        &region
            .decode(&mut HistoryWork::observed(grant))
            .expect("complete"),
    );
    let total = work.observations().expect("whole history").parts_processed;
    assert_eq!(total, label.len());
    accounting(&work, grant, true);
    drop(region);
    assert_eq!(work.held_bytes(), 0);
    work.reset_observations();
    work.cancel_after_first_part_for_test();
    assert!(matches!(
        HistoryRegion::encode(&batch, &mut work),
        Err(HistoryError::Cancelled { .. })
    ));
    let probe = work.observations().expect("interrupted history");
    assert_eq!(probe.parts_at_injection, Some(1));
    assert!((1..total).contains(&probe.parts_processed));
    accounting(&work, grant, true);
    assert_eq!(work.held_bytes(), 0);
}

/// A finite caller grant determines admission. No committed ID may outlive its region.
#[test]
fn region_admission_and_recovery() {
    let mut control = HistoryWork::observed(1024);
    control.exercise_uncharged_growth_for_test();
    assert!(
        control
            .observations()
            .expect("capacity control")
            .unadmitted_growths
            > 0
    );

    let batch = histories(&["AB"]);
    let peak = cost("AB");
    for grant in [peak, peak - 1, 0] {
        let mut work = HistoryWork::observed(grant);
        let region = HistoryRegion::encode(&batch, &mut work).expect("canonical fallback");
        accounting(&work, grant, grant == peak);
        if grant == peak {
            committed(&region, 0, "AB");
        } else {
            let probe = work.observations().expect("refusal");
            assert!(probe.refusals > 0);
            if grant == 0 {
                assert_eq!(probe.growths, 0);
            }
            assert_eq!(region.endpoint(0), None);
            assert_eq!(region.published_references_for_test(0), 0);
            assert_eq!(work.held_bytes(), 0);
        }
        recovered(&region, &batch, &["AB"]);
        drop(region);
        assert_eq!(work.held_bytes(), 0);
    }
    let grant = peak.max(cost("CD"));
    for label in ["AB", "CD"] {
        let mut work = HistoryWork::observed(grant);
        let fit = HistoryRegion::encode(&histories(&[label]), &mut work).expect("fits alone");
        committed(&fit, 0, label);
        drop(fit);
        assert_eq!(work.held_bytes(), 0);
    }
    rollover("CD", grant, false, true);
    rollover("CD", grant, true, false);
    let oversized = "CDEF".repeat(512);
    assert!(cost(&oversized) > grant);
    rollover(&oversized, grant, false, false);

    let mut refused = HistoryWork::observed(16 << 20);
    refused.refuse_finalization_for_test(0);
    let plain = HistoryRegion::encode(&batch, &mut refused).expect("canonical");
    accounting(&refused, 16 << 20, true);
    let probe = refused.observations().expect("staged finalization");
    assert!(probe.staged_parts_before_final_refusal(0) > 0);
    assert_eq!(probe.finalization_refusals_for_row(0), 1);
    assert_eq!(plain.endpoint(0), None);
    assert_eq!(plain.published_references_for_test(0), 0);
    assert_eq!(refused.held_bytes(), 0);
    recovered(&plain, &batch, &["AB"]);
    drop(plain);
    assert_eq!(refused.held_bytes(), 0);

    let mut writer = HistoryWork::observed(16 << 20);
    let valid = HistoryRegion::encode(&batch, &mut writer).expect("valid");
    let mut corrupt = HistoryRegion::encode(&batch, &mut writer).expect("for corruption");
    corrupt.invalidate_parent_for_test(0);
    let mut read = HistoryWork::observed(16 << 20);
    assert_round_trip(
        &batch,
        &valid.decode(&mut read).expect("required admission"),
    );
    accounting(&read, 16 << 20, true);
    let required = read.observations().expect("read peak").peak_bytes;
    assert_eq!(read.held_bytes(), 0);
    let competing = read
        .reserve_for_test((16 << 20) - required + 1)
        .expect("leave one byte short");
    let held = read.held_bytes();
    assert_eq!((16 << 20) - held, required - 1);
    read.reset_observations();
    assert!(matches!(
        valid.decode(&mut read),
        Err(HistoryError::Resource { .. })
    ));
    assert!(read.observations().expect("required refusal").refusals > 0);
    accounting(&read, 16 << 20, false);
    assert_eq!(read.held_bytes(), held);
    drop(competing);
    assert_eq!(read.held_bytes(), 0);
    read.reset_observations();
    assert!(matches!(
        corrupt.decode(&mut read),
        Err(HistoryError::Corrupt { .. })
    ));
    accounting(&read, 16 << 20, false);
    assert_eq!(read.held_bytes(), 0);
    read.reset_observations();
    assert_round_trip(&batch, &valid.decode(&mut read).expect("same read owner"));
    accounting(&read, 16 << 20, true);
    assert_eq!(read.held_bytes(), 0);
    drop((valid, corrupt));
    assert_eq!(writer.held_bytes(), 0);
    interrupted_history();
}
