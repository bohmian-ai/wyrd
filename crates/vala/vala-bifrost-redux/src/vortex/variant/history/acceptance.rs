//! Lossless local history coding from the shipped OTLP projection.
use super::acceptance_fixtures::{
    DroppedAttributesWatch, INPUT_SHAPES, OriginalBatchSnapshot, arr_val, assert_accounting,
    assert_occurrences_multiset, assert_shared_parent_after_reopen,
    assert_unrelated_excludes_attributes, build_dual_binding_fixture, build_spans_batch,
    dual_trace_bindings, f64_val, int_val, kv, kv_null, msgs_json_labeled, obj_val, str_val,
};
use super::{
    EncodedHistory, HistoryError, HistoryRegion, HistoryWork, LogicalField, PartId, RegionSection,
    ReopenedHistory, ReopenedRegion, UnrelatedColumns,
};
use crate::tables::traces::default_span_history_binding;
use crate::vortex::text::{Predicate, PreparedText, TextWork};
use arrow::array::AsArray;
use arrow::record_batch::RecordBatch;
use parquet_variant::Variant;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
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
                &label[message..=message],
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

/// Recover full evidence across both OTLP projected and bulk canonical span batches from
/// detached archive bytes after dropping all encoder, input, and write-work owners, verifying
/// unrelated columns, missing vs explicit null, redactions, typed numbers (`Variant::try_new`),
/// byte-exact JSON with escapes/whitespace/key order, unknown/malformed preservation, and tool
/// restrictions.
///
/// # Panics
///
/// Panics if encoding, detached reopen, decoding, Variant type checks, or occurrence checks
/// fail.
#[test]
fn detached_evidence_recovery_across_otlp_and_bulk_shapes() {
    let binding = default_span_history_binding();
    let native_msg = obj_val(vec![
        kv("role", str_val("user")),
        kv(
            "parts",
            arr_val(vec![obj_val(vec![
                kv("type", str_val("text")),
                kv("content", str_val("native-alpha")),
            ])]),
        ),
    ]);
    let exact_escaped_json = r#"[ { "role" : "user", "parts" : [ { "content" : "\u0041\n\"quoted\"  tail", "type" : "text" } ] } ]"#;
    let unknown_part_json =
        r#"[{"role":"user","parts":[{"type":"unknown_opaque","content":"hidden-secret"}]}]"#;
    let malformed_output = "not JSON { [ broken";
    let tool_input_json = r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"call-1","response":"tool-secret"}]}]"#;
    let nested_tool_output_json = r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"call-2","response":[{"type":"text","content":"nested-tool-secret"}]}]}]"#;

    let rows = vec![
        vec![
            kv_null("opt.nullable"),
            kv("redacted", str_val("[REDACTED]")),
            kv("typed.pos_i64", int_val(9_000_000_000_001)),
            kv("typed.neg_i64", int_val(-9_000_000_000_002)),
            kv("typed.pos_f64", f64_val(3.25)),
            kv("typed.neg_f64", f64_val(-12.5)),
            kv("gen_ai.input.messages", arr_val(vec![native_msg])),
        ],
        vec![
            kv("redacted", str_val("")),
            kv("gen_ai.input.messages", str_val(exact_escaped_json)),
        ],
        vec![
            kv("gen_ai.input.messages", str_val(unknown_part_json)),
            kv("gen_ai.output.messages", str_val(malformed_output)),
        ],
        vec![
            kv("gen_ai.input.messages", str_val(tool_input_json)),
            kv("gen_ai.output.messages", str_val(nested_tool_output_json)),
        ],
    ];

    for shape in INPUT_SHAPES {
        let batch = build_spans_batch(shape, &rows);
        let attr_watch = DroppedAttributesWatch::of(&batch);
        let snapshot = OriginalBatchSnapshot::capture(&batch);
        let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");
        assert_unrelated_excludes_attributes(&unrelated, &batch, &binding);

        let mut write_work = HistoryWork::observed(16 << 20);
        let encoded = EncodedHistory::encode(&batch, &binding, &mut write_work).expect("encode");
        assert!(write_work.retained_bytes() > 0);
        let raw = encoded.into_raw_bytes();
        assert_eq!(write_work.retained_bytes(), 0);
        drop(batch);
        drop(write_work);
        attr_watch.assert_dropped();

        let mut read_work = HistoryWork::observed(16 << 20);
        let reopened = ReopenedHistory::open(&raw, &binding, &mut read_work).expect("open");
        let decoded = reopened.decode(&unrelated, &mut read_work).expect("decode");
        snapshot.assert_decoded_matches(&decoded);

        let attr = decoded
            .column_by_name("attributes")
            .expect("attributes")
            .as_struct();
        let meta = attr.column(0).as_binary_opt::<i32>().expect("meta");
        let val = attr.column(1).as_binary_opt::<i32>().expect("val");

        let v0 = Variant::try_new(meta.value(0), val.value(0)).expect("row 0 variant");
        let o0 = v0.as_object().expect("row 0 object");
        assert_eq!(o0.get("opt.nullable"), Some(Variant::Null));
        assert_eq!(o0.get("redacted"), Some(Variant::from("[REDACTED]")));
        assert_eq!(
            o0.get("typed.pos_i64"),
            Some(Variant::Int64(9_000_000_000_001))
        );
        assert_eq!(
            o0.get("typed.neg_i64"),
            Some(Variant::Int64(-9_000_000_000_002))
        );
        assert_eq!(o0.get("typed.pos_f64"), Some(Variant::Double(3.25)));
        assert_eq!(o0.get("typed.neg_f64"), Some(Variant::Double(-12.5)));

        let v1 = Variant::try_new(meta.value(1), val.value(1)).expect("row 1 variant");
        let o1 = v1.as_object().expect("row 1 object");
        assert_eq!(o1.get("opt.nullable"), None);
        assert_eq!(o1.get("redacted"), Some(Variant::from("")));
        assert_eq!(
            o1.get("gen_ai.input.messages"),
            Some(Variant::from(exact_escaped_json))
        );

        let v2 = Variant::try_new(meta.value(2), val.value(2)).expect("row 2 variant");
        let o2 = v2.as_object().expect("row 2 object");
        assert_eq!(
            o2.get("gen_ai.input.messages"),
            Some(Variant::from(unknown_part_json))
        );
        assert_eq!(
            o2.get("gen_ai.output.messages"),
            Some(Variant::from(malformed_output))
        );

        let inp = "gen_ai.input.messages";
        let out = "gen_ai.output.messages";
        assert_occurrences_multiset(
            reopened.occurrences(&mut read_work).expect("occurrences"),
            &[
                (0, inp, Some("user"), "text", 0, 0, "native-alpha"),
                (1, inp, Some("user"), "text", 0, 0, "A\n\"quoted\"  tail"),
                (
                    3,
                    inp,
                    Some("tool"),
                    "tool_call_response",
                    0,
                    0,
                    "tool-secret",
                ),
                (
                    3,
                    out,
                    Some("tool"),
                    "tool_call_response",
                    0,
                    0,
                    "nested-tool-secret",
                ),
            ],
        );
        drop(reopened);
        assert_eq!(read_work.held_bytes(), 0);
    }
}

/// Under forced hash collisions, sealing `A`, `AB`, `ABC`, `ABD`, `BD`, retry `AB`, and `ABB`
/// into one detached region produces four non-overlapping physical part payloads, shares every `B`
/// slot (including both in `ABB`) at one `PartId` and payload range, preserves prefix parent
/// links, distinguishes retry `AB` by row in occurrences, and stores only cut residuals without
/// duplicating part payloads or flat part lists.
///
/// # Panics
///
/// Panics if collision, physical section inspection, topology, occurrence, or decode assertions
/// fail.
#[test]
fn sealed_prefix_topology_and_physical_part_uniqueness_under_collisions() {
    let part_a = "PART-ALPHA-UNIQUE-0001";
    let part_b = "PART-BETA-UNIQUE-0002";
    let part_c = "PART-GAMMA-UNIQUE-0003";
    let part_d = "PART-DELTA-UNIQUE-0004";

    let binding = default_span_history_binding();

    // Isolated equal-width unequal-part collision control: ordinary hashing compares 0 bytes,
    // while forced collisions produce positive unequal-part byte comparisons and retain 2 parts.
    let eq_left = "COLLIDE-LEFT-001";
    let eq_right = "COLLIDE-RITE-002";
    assert_eq!(eq_left.len(), eq_right.len());
    let two_part_json = serde_json::json!([{
        "role": "user",
        "parts": [
            {"type": "text", "content": eq_left},
            {"type": "text", "content": eq_right},
        ]
    }])
    .to_string();
    for shape in INPUT_SHAPES {
        let pair_batch = build_spans_batch(
            shape,
            &[vec![kv("gen_ai.input.messages", str_val(&two_part_json))]],
        );
        let pair_watch = DroppedAttributesWatch::of(&pair_batch);

        let mut ordinary_work = HistoryWork::observed(16 << 20);
        let ordinary_enc =
            EncodedHistory::encode(&pair_batch, &binding, &mut ordinary_work).expect("ordinary");
        let ordinary_obs = ordinary_work.observations().expect("ordinary obs");
        assert_eq!(ordinary_obs.byte_comparisons, 0);
        drop(ordinary_enc);
        drop(ordinary_work);

        let mut forced_work = HistoryWork::observed(16 << 20);
        forced_work.force_hash_collisions_for_test();
        let forced_enc =
            EncodedHistory::encode(&pair_batch, &binding, &mut forced_work).expect("forced");
        let forced_obs = forced_work.observations().expect("forced obs");
        assert!(forced_obs.byte_comparisons > 0);
        let forced_raw = forced_enc.into_raw_bytes();
        drop(pair_batch);
        drop(forced_work);
        pair_watch.assert_dropped();

        let mut pair_read = HistoryWork::observed(16 << 20);
        let pair_reopened =
            ReopenedHistory::open(&forced_raw, &binding, &mut pair_read).expect("pair reopen");
        assert_eq!(pair_reopened.distinct_parts(), 2);
        let pair_ep = pair_reopened
            .endpoint(0, LogicalField::Input)
            .expect("ep")
            .expect("committed");
        let p0 = pair_reopened
            .node_part_target(pair_ep, 0)
            .expect("slot 0")
            .expect("p0");
        let p1 = pair_reopened
            .node_part_target(pair_ep, 1)
            .expect("slot 1")
            .expect("p1");
        assert_ne!(p0, p1);
        assert_eq!(pair_reopened.part_text(p0).expect("t0"), Some(eq_left));
        assert_eq!(pair_reopened.part_text(p1).expect("t1"), Some(eq_right));
        drop(pair_reopened);
        assert_eq!(pair_read.held_bytes(), 0);
    }

    let seqs: [(&str, &[&str]); 7] = [
        ("A", &[part_a]),
        ("AB", &[part_a, part_b]),
        ("ABC", &[part_a, part_b, part_c]),
        ("ABD", &[part_a, part_b, part_d]),
        ("BD", &[part_b, part_d]),
        ("AB", &[part_a, part_b]),
        ("ABB", &[part_a, part_b, part_b]),
    ];
    let rows: Vec<Vec<KeyValue>> = seqs
        .iter()
        .map(|(_, parts)| {
            vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(parts)),
            )]
        })
        .collect();

    for shape in INPUT_SHAPES {
        let batch = build_spans_batch(shape, &rows);
        let attr_watch = DroppedAttributesWatch::of(&batch);
        let snapshot = OriginalBatchSnapshot::capture(&batch);
        let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

        let mut write_work = HistoryWork::observed(16 << 20);
        write_work.force_hash_collisions_for_test();
        let encoded = EncodedHistory::encode(&batch, &binding, &mut write_work).expect("encode");
        let obs = write_work.observations().expect("collision observations");
        assert!(obs.byte_comparisons > 0);
        assert_eq!(encoded.region_count(), 1);
        let raw = encoded.into_raw_bytes();
        drop(batch);
        drop(write_work);
        attr_watch.assert_dropped();

        let mut read_work = HistoryWork::observed(16 << 20);
        let reopened = ReopenedHistory::open(&raw, &binding, &mut read_work).expect("open");
        assert_eq!(reopened.region_count(), 1);
        assert_eq!(reopened.distinct_parts(), 4);
        assert_eq!(reopened.residual_shared_part_bytes().expect("residual"), 0);

        let region = reopened.region(0).expect("region 0");
        assert_eq!(region.distinct_parts(), 4);
        let region_num = region.region_number();
        let payloads_section = region.section_range(RegionSection::PartPayloads);
        let residuals_section = region.section_range(RegionSection::RowResiduals);

        let mut part_ranges = Vec::new();
        let mut stored_texts = Vec::new();
        for idx in 0..4_u32 {
            let pid = PartId {
                region: region_num,
                index: idx,
            };
            let local_range = region.part_payload_range(pid).expect("local payload range");
            assert!(
                local_range.start >= payloads_section.start
                    && local_range.end <= payloads_section.end,
                "part {idx} range {local_range:?} outside PartPayloads {payloads_section:?}"
            );
            let payload = region.part_payload(pid).expect("local part payload");
            assert_eq!(payload, &region.as_bytes()[local_range.clone()]);
            assert_eq!(
                payload,
                reopened.part_payload(pid).expect("archive payload")
            );
            stored_texts.push(
                reopened
                    .part_text(pid)
                    .expect("part text")
                    .expect("non-empty text"),
            );
            part_ranges.push(local_range);
        }
        part_ranges.sort_by_key(|r| r.start);
        for pair in part_ranges.windows(2) {
            assert!(
                pair[0].end <= pair[1].start,
                "part payload ranges overlap: {pair:?}"
            );
        }
        stored_texts.sort_unstable();
        let mut expected_stored = vec![part_a, part_b, part_c, part_d];
        expected_stored.sort_unstable();
        assert_eq!(stored_texts, expected_stored);

        let a = reopened
            .endpoint(0, LogicalField::Input)
            .expect("ep0")
            .expect("A");
        let ab = reopened
            .endpoint(1, LogicalField::Input)
            .expect("ep1")
            .expect("AB");
        let abc = reopened
            .endpoint(2, LogicalField::Input)
            .expect("ep2")
            .expect("ABC");
        let abd = reopened
            .endpoint(3, LogicalField::Input)
            .expect("ep3")
            .expect("ABD");
        let bd = reopened
            .endpoint(4, LogicalField::Input)
            .expect("ep4")
            .expect("BD");
        let retry_ab = reopened
            .endpoint(5, LogicalField::Input)
            .expect("ep5")
            .expect("retry AB");
        let abb = reopened
            .endpoint(6, LogicalField::Input)
            .expect("ep6")
            .expect("ABB");

        assert_eq!(reopened.parent(a).expect("parent A"), None);
        assert_eq!(reopened.parent(ab).expect("parent AB"), Some(a));
        assert_eq!(reopened.parent(abc).expect("parent ABC"), Some(ab));
        assert_eq!(reopened.parent(abd).expect("parent ABD"), Some(ab));
        assert_eq!(reopened.parent(abb).expect("parent ABB"), Some(ab));
        assert_ne!(abc, abd);
        assert_ne!(abc, abb);
        assert_ne!(abd, abb);
        assert_eq!(retry_ab, ab);
        assert_ne!(reopened.parent(bd).expect("parent BD"), Some(ab));
        let bd_root = reopened.parent(bd).expect("parent BD").expect("B root");
        assert_eq!(reopened.parent(bd_root).expect("parent B root"), None);

        // Single-slot per-message nodes link via parent rather than flat part lists.
        for node in [a, ab, abc, abd, bd_root, bd, abb] {
            assert!(
                reopened
                    .node_part_target(node, 0)
                    .expect("slot 0")
                    .is_some()
            );
            assert_eq!(reopened.node_part_target(node, 1).expect("slot 1"), None);
        }

        // Every B position across AB, ABC, ABD, BD, retry AB, and BOTH positions of ABB resolves
        // to the exact same PartId and physical payload range.
        let b_positions = [
            reopened.node_part_target(ab, 0).expect("AB B"),
            reopened
                .node_part_target(reopened.parent(abc).expect("p").expect("ab"), 0)
                .expect("ABC B"),
            reopened
                .node_part_target(reopened.parent(abd).expect("p").expect("ab"), 0)
                .expect("ABD B"),
            reopened.node_part_target(bd_root, 0).expect("BD B"),
            reopened.node_part_target(retry_ab, 0).expect("retry AB B"),
            reopened
                .node_part_target(reopened.parent(abb).expect("p").expect("ab"), 0)
                .expect("ABB msg1 B"),
            reopened.node_part_target(abb, 0).expect("ABB msg2 B"),
        ];
        let canonical_b = b_positions[0].expect("B part id");
        let canonical_b_archive_range = reopened.part_payload_range(canonical_b).expect("b range");
        let canonical_b_region_range = region
            .part_payload_range(canonical_b)
            .expect("b local range");
        assert_eq!(
            reopened.part_text(canonical_b).expect("b text"),
            Some(part_b)
        );
        for b_opt in b_positions {
            let pid = b_opt.expect("B part present");
            assert_eq!(pid, canonical_b);
            assert_eq!(
                reopened.part_payload_range(pid).expect("range"),
                canonical_b_archive_range
            );
            assert_eq!(
                region.part_payload_range(pid).expect("local range"),
                canonical_b_region_range
            );
        }

        // Physical RowResiduals must not contain shared part payloads or a second full copy.
        let residuals_bytes = &region.as_bytes()[residuals_section];
        for idx in 0..4_u32 {
            let payload = region
                .part_payload(PartId {
                    region: region_num,
                    index: idx,
                })
                .expect("payload");
            assert!(
                !residuals_bytes
                    .windows(payload.len())
                    .any(|window| window == payload),
                "RowResiduals leaked full part payload {idx}"
            );
        }
        for marker in [part_a, part_b, part_c, part_d] {
            assert!(
                !residuals_bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "RowResiduals leaked part text {marker}"
            );
        }
        assert!(
            residuals_bytes.len() < snapshot.total_attr_value_bytes(),
            "RowResiduals ({}) must be smaller than canonical values ({})",
            residuals_bytes.len(),
            snapshot.total_attr_value_bytes()
        );

        let mut expected = Vec::new();
        for (row, (_, parts)) in seqs.iter().enumerate() {
            for (msg_idx, text) in parts.iter().enumerate() {
                expected.push((
                    row,
                    "gen_ai.input.messages",
                    Some("user"),
                    "text",
                    msg_idx,
                    0,
                    *text,
                ));
            }
        }
        assert_occurrences_multiset(
            reopened.occurrences(&mut read_work).expect("occurrences"),
            &expected,
        );
        let decoded = reopened.decode(&unrelated, &mut read_work).expect("decode");
        snapshot.assert_decoded_matches(&decoded);
        drop(reopened);
        assert_eq!(read_work.held_bytes(), 0);
    }
}

/// Switching between two trace-owner bindings isolates unselected candidate paths even when the
/// selected key is missing, retains sharing on eligible rows, reopens earlier bytes with their
/// original binding after switching, and preserves both source spellings and tool restrictions.
///
/// # Panics
///
/// Panics if binding isolation, sharing, cross-binding rejection, occurrence multiset, or decode
/// assertions fail.
#[test]
fn dual_trace_owner_bindings_switch_and_independent_reopen() {
    let (binding_1, binding_2) = dual_trace_bindings();

    for shape in INPUT_SHAPES {
        let fixture = build_dual_binding_fixture(shape);
        let attr_watch = DroppedAttributesWatch::of(&fixture.batch);
        let snapshot = OriginalBatchSnapshot::capture(&fixture.batch);
        let unrelated_1 =
            UnrelatedColumns::from_batch_without(&fixture.batch, &binding_1).expect("unrelated 1");
        let unrelated_2 =
            UnrelatedColumns::from_batch_without(&fixture.batch, &binding_2).expect("unrelated 2");
        assert_unrelated_excludes_attributes(&unrelated_1, &fixture.batch, &binding_1);
        assert_unrelated_excludes_attributes(&unrelated_2, &fixture.batch, &binding_2);

        let mut w1 = HistoryWork::observed(16 << 20);
        let enc_1 = EncodedHistory::encode(&fixture.batch, &binding_1, &mut w1).expect("enc 1");
        assert!(enc_1.region_count() >= 1);
        let raw_1 = enc_1.into_raw_bytes();

        // Switch to binding 2 and encode the exact same batch.
        let mut w2 = HistoryWork::observed(16 << 20);
        let enc_2 = EncodedHistory::encode(&fixture.batch, &binding_2, &mut w2).expect("enc 2");
        assert!(enc_2.region_count() >= 1);
        let raw_2 = enc_2.into_raw_bytes();

        drop(fixture.batch);
        drop(w1);
        drop(w2);
        attr_watch.assert_dropped();

        assert_shared_parent_after_reopen(&raw_1, &binding_1, 0, 1, LogicalField::Input);
        assert_shared_parent_after_reopen(&raw_1, &binding_1, 0, 1, LogicalField::Output);
        assert_shared_parent_after_reopen(&raw_2, &binding_2, 0, 1, LogicalField::Input);
        assert_shared_parent_after_reopen(&raw_2, &binding_2, 0, 1, LogicalField::Output);

        // After switching bindings, reopen binding 1's earlier bytes using binding 1, and verify
        // cross-binding mismatch fails cleanly.
        let mut reader = HistoryWork::observed(16 << 20);
        assert!(matches!(
            ReopenedHistory::open(&raw_1, &binding_2, &mut reader),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            ReopenedHistory::open(&raw_2, &binding_1, &mut reader),
            Err(HistoryError::Input { .. })
        ));

        let reopened_1 = ReopenedHistory::open(&raw_1, &binding_1, &mut reader).expect("reopen 1");
        assert_eq!(
            reopened_1
                .endpoint(2, LogicalField::Input)
                .expect("row 2 b1 input"),
            None
        );
        assert_eq!(
            reopened_1
                .endpoint(5, LogicalField::Output)
                .expect("row 5 b1 output"),
            None
        );
        assert!(
            reopened_1
                .endpoint(6, LogicalField::Output)
                .expect("row 6 b1 output")
                .is_some()
        );
        assert_occurrences_multiset(
            reopened_1.occurrences(&mut reader).expect("occs 1"),
            &fixture.expected_b1,
        );
        let decoded_1 = reopened_1.decode(&unrelated_1, &mut reader).expect("dec 1");
        snapshot.assert_decoded_matches(&decoded_1);
        drop(reopened_1);
        assert_eq!(reader.held_bytes(), 0);

        let reopened_2 = ReopenedHistory::open(&raw_2, &binding_2, &mut reader).expect("reopen 2");
        assert_eq!(
            reopened_2
                .endpoint(3, LogicalField::Input)
                .expect("row 3 b2 input"),
            None
        );
        assert_eq!(
            reopened_2
                .endpoint(6, LogicalField::Output)
                .expect("row 6 b2 output"),
            None
        );
        assert!(
            reopened_2
                .endpoint(5, LogicalField::Output)
                .expect("row 5 b2 output")
                .is_some()
        );
        assert_occurrences_multiset(
            reopened_2.occurrences(&mut reader).expect("occs 2"),
            &fixture.expected_b2,
        );
        let decoded_2 = reopened_2.decode(&unrelated_2, &mut reader).expect("dec 2");
        snapshot.assert_decoded_matches(&decoded_2);
        drop(reopened_2);
        assert_eq!(reader.held_bytes(), 0);
    }
}

/// Exercise writer admission boundaries (`peak`, `peak - 1`, `0`, oversized history), forced
/// collisions, refused finalization, rollover, single retry in an empty region, and independent
/// single-region reopen via `ReopenedRegion::open` without neighbor regions.
///
/// # Panics
///
/// Panics if writer admission accounting, rollover/retry probes, standalone region reopen,
/// `decode_committed`, or occurrence checks fail.
#[test]
fn writer_admission_rollover_retry_and_standalone_region_reopen() {
    let binding = default_span_history_binding();
    let measure_cost = |label: &str| -> usize {
        let batch = build_spans_batch(
            super::acceptance_fixtures::InputShape::OtlpProjected,
            &[vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(&[label])),
            )]],
        );
        let mut work = HistoryWork::observed(32 << 20);
        let encoded = EncodedHistory::encode(&batch, &binding, &mut work).expect("preflight");
        assert_eq!(encoded.region_count(), 1);
        let peak = work.observations().expect("obs").peak_bytes;
        assert_accounting(&work, 32 << 20, true);
        drop(encoded);
        assert_eq!(work.held_bytes(), 0);
        peak
    };

    let p_a = "region-alpha-";
    let p_b = "region-beta-";
    let p_c = "region-gamma-";
    let p_d = "region-delta-";

    let row_ab = vec![kv(
        "gen_ai.input.messages",
        str_val(&msgs_json_labeled(&[p_a, p_b])),
    )];
    let batch_ab = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        std::slice::from_ref(&row_ab),
    );
    let mut probe_ab = HistoryWork::observed(32 << 20);
    probe_ab.force_hash_collisions_for_test();
    let enc_ab = EncodedHistory::encode(&batch_ab, &binding, &mut probe_ab).expect("probe AB");
    assert_eq!(enc_ab.region_count(), 1);
    let peak_ab = probe_ab.observations().expect("obs AB").peak_bytes;
    drop(enc_ab);
    assert_eq!(probe_ab.held_bytes(), 0);

    // Exact fit (`peak_ab`), `peak_ab - 1`, and `0` optional grant, reopening `peak_ab - 1`
    // after dropping the source batch and verifying retained output lifetime and full recovery.
    let snapshot_ab = OriginalBatchSnapshot::capture(&batch_ab);
    let unrelated_ab =
        UnrelatedColumns::from_batch_without(&batch_ab, &binding).expect("unrelated");
    for grant in [peak_ab, peak_ab - 1, 0] {
        let local_batch = build_spans_batch(
            super::acceptance_fixtures::InputShape::OtlpProjected,
            std::slice::from_ref(&row_ab),
        );
        let local_watch = DroppedAttributesWatch::of(&local_batch);
        let mut work = HistoryWork::observed(grant);
        work.force_hash_collisions_for_test();
        let encoded = EncodedHistory::encode(&local_batch, &binding, &mut work).expect("encode");
        drop(local_batch);
        local_watch.assert_dropped();
        assert_accounting(&work, grant, grant == peak_ab);
        if grant == peak_ab {
            assert_eq!(encoded.region_count(), 1);
        } else {
            let obs = work.observations().expect("refusal obs");
            assert!(obs.refusals > 0);
            if grant == 0 {
                assert_eq!(obs.peak_bytes, 0);
            }
            assert_eq!(encoded.region_count(), 0);
            if grant == peak_ab - 1 {
                let retained = work.retained_bytes();
                assert!(retained > 0);
                assert_eq!(work.held_bytes(), retained);
                let mut read_ab = HistoryWork::observed(16 << 20);
                let reopened_ab = ReopenedHistory::open(encoded.as_bytes(), &binding, &mut read_ab)
                    .expect("reopen peak-1");
                assert_eq!(
                    reopened_ab.endpoint(0, LogicalField::Input).expect("ep"),
                    None
                );
                let decoded_ab = reopened_ab
                    .decode(&unrelated_ab, &mut read_ab)
                    .expect("decode peak-1");
                snapshot_ab.assert_decoded_matches(&decoded_ab);
                assert_occurrences_multiset(
                    reopened_ab.occurrences(&mut read_ab).expect("occs peak-1"),
                    &[
                        (0, "gen_ai.input.messages", Some("user"), "text", 0, 0, p_a),
                        (0, "gen_ai.input.messages", Some("user"), "text", 1, 0, p_b),
                    ],
                );
                drop(reopened_ab);
                assert_eq!(read_ab.held_bytes(), 0);
                assert_eq!(work.retained_bytes(), retained);
            }
        }
        drop(encoded);
        assert_eq!(work.held_bytes(), 0);
        assert_eq!(work.retained_bytes(), 0);
    }
    drop(batch_ab);

    // Rollover, seal-before-retry ordering control, single retry in an empty region, refused
    // finalization, and oversized history.
    let grant = peak_ab.max(measure_cost(p_c));
    let two_rows = vec![
        row_ab.clone(),
        vec![kv(
            "gen_ai.input.messages",
            str_val(&msgs_json_labeled(&[p_c, p_d])),
        )],
    ];
    let rollover_batch = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        &two_rows,
    );
    let rollover_watch = DroppedAttributesWatch::of(&rollover_batch);
    let snapshot_rollover = OriginalBatchSnapshot::capture(&rollover_batch);
    let unrelated_rollover =
        UnrelatedColumns::from_batch_without(&rollover_batch, &binding).expect("unrelated");

    let mut w_seal_cancel = HistoryWork::observed(grant);
    w_seal_cancel.cancel_on_seal_for_test();
    assert!(matches!(
        EncodedHistory::encode(&rollover_batch, &binding, &mut w_seal_cancel),
        Err(HistoryError::Cancelled { .. })
    ));
    let seal_cancel_obs = w_seal_cancel.observations().expect("seal cancel obs");
    assert!(seal_cancel_obs.overflowed_in(1, 0));
    assert_eq!(seal_cancel_obs.retries_for_row(1), 0);
    assert_eq!(w_seal_cancel.held_bytes(), 0);
    assert_eq!(w_seal_cancel.retained_bytes(), 0);

    let mut w_split = HistoryWork::observed(grant);
    let encoded_split =
        EncodedHistory::encode(&rollover_batch, &binding, &mut w_split).expect("split");
    assert_accounting(&w_split, grant, true);
    let split_obs = w_split.observations().expect("split obs");
    assert_eq!(split_obs.retries_for_row(0), 0);
    assert_eq!(split_obs.retries_for_row(1), 1);
    assert!(split_obs.overflowed_in(1, 0));
    assert_eq!(split_obs.histories_before_retry(1), 0);
    assert_eq!(encoded_split.region_count(), 2);

    // Extract each region's standalone bytes, drop archive/input/write-work, reopen each region
    // independently without neighbors.
    let standalone_regions: Vec<Vec<u8>> = (0..encoded_split.region_count())
        .map(|i| {
            encoded_split
                .region_bytes(i)
                .expect("region bytes")
                .to_vec()
        })
        .collect();
    drop(encoded_split);
    drop(rollover_batch);
    drop(w_split);
    rollover_watch.assert_dropped();

    let expected_per_region = [
        vec![
            (0, "gen_ai.input.messages", Some("user"), "text", 0, 0, p_a),
            (0, "gen_ai.input.messages", Some("user"), "text", 1, 0, p_b),
        ],
        vec![
            (1, "gen_ai.input.messages", Some("user"), "text", 0, 0, p_c),
            (1, "gen_ai.input.messages", Some("user"), "text", 1, 0, p_d),
        ],
    ];
    let mut read_work = HistoryWork::observed(32 << 20);
    for (idx, region_raw) in standalone_regions.iter().enumerate() {
        let standalone =
            ReopenedRegion::open(region_raw, &binding, &mut read_work).expect("standalone open");
        assert_eq!(standalone.row_count(), 1);
        let decoded_reg = standalone
            .decode_committed(&mut read_work)
            .expect("decode committed");
        assert_eq!(decoded_reg.row_indices(), &[idx]);
        let (exp_meta, exp_val) = snapshot_rollover.row_attr_bytes(idx);
        assert_eq!(decoded_reg.metadata().value(0), exp_meta);
        assert_eq!(decoded_reg.value().value(0), exp_val);
        assert_occurrences_multiset(
            standalone
                .occurrences(&mut read_work)
                .expect("standalone occurrences"),
            &expected_per_region[idx],
        );
        assert_eq!(read_work.held_bytes(), 0);
    }

    // Refused finalization on retry produces a mixed archive (row 0 committed, row 1 canonical)
    // that reopens and recovers completely after dropping the input batch.
    let mut w_refused = HistoryWork::observed(grant);
    w_refused.refuse_finalization_for_test(1);
    let batch_refused = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        &two_rows,
    );
    let refused_watch = DroppedAttributesWatch::of(&batch_refused);
    let enc_refused =
        EncodedHistory::encode(&batch_refused, &binding, &mut w_refused).expect("refused");
    drop(batch_refused);
    refused_watch.assert_dropped();
    assert_accounting(&w_refused, grant, true);
    let ref_obs = w_refused.observations().expect("refused obs");
    assert_eq!(ref_obs.retries_for_row(1), 1);
    assert!(ref_obs.staged_parts_before_final_refusal(1) > 0);
    assert_eq!(ref_obs.finalization_refusals_for_row(1), 1);
    assert_eq!(enc_refused.region_count(), 1);
    let refused_retained = w_refused.retained_bytes();
    assert!(refused_retained > 0);
    assert_eq!(w_refused.held_bytes(), refused_retained);

    let reopened_refused = ReopenedHistory::open(enc_refused.as_bytes(), &binding, &mut read_work)
        .expect("reopen mixed refused");
    assert!(
        reopened_refused
            .endpoint(0, LogicalField::Input)
            .expect("ep 0")
            .is_some()
    );
    assert_eq!(
        reopened_refused
            .endpoint(1, LogicalField::Input)
            .expect("ep 1"),
        None
    );
    snapshot_rollover.assert_decoded_matches(
        &reopened_refused
            .decode(&unrelated_rollover, &mut read_work)
            .expect("decode mixed refused"),
    );
    assert_occurrences_multiset(
        reopened_refused
            .occurrences(&mut read_work)
            .expect("occs mixed refused"),
        &[
            (0, "gen_ai.input.messages", Some("user"), "text", 0, 0, p_a),
            (0, "gen_ai.input.messages", Some("user"), "text", 1, 0, p_b),
            (1, "gen_ai.input.messages", Some("user"), "text", 0, 0, p_c),
            (1, "gen_ai.input.messages", Some("user"), "text", 1, 0, p_d),
        ],
    );
    drop(reopened_refused);
    assert_eq!(read_work.held_bytes(), 0);
    assert_eq!(w_refused.retained_bytes(), refused_retained);
    drop(enc_refused);
    assert_eq!(w_refused.held_bytes(), 0);
    assert_eq!(w_refused.retained_bytes(), 0);

    // Oversized single history exceeds grant -> row 1 retries in empty region and falls back;
    // mixed archive reopens and recovers both rows verbatim including the oversized text.
    let oversized_text = "OVERSIZED-".repeat(256);
    assert!(measure_cost(&oversized_text) > grant);
    let oversized_batch = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        &[
            row_ab,
            vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(&[&oversized_text])),
            )],
        ],
    );
    let over_watch = DroppedAttributesWatch::of(&oversized_batch);
    let snapshot_over = OriginalBatchSnapshot::capture(&oversized_batch);
    let unrelated_over =
        UnrelatedColumns::from_batch_without(&oversized_batch, &binding).expect("unrelated over");

    let mut w_over = HistoryWork::observed(grant);
    let enc_over =
        EncodedHistory::encode(&oversized_batch, &binding, &mut w_over).expect("oversized");
    drop(oversized_batch);
    over_watch.assert_dropped();
    assert_accounting(&w_over, grant, true);
    let over_obs = w_over.observations().expect("oversized obs");
    assert_eq!(over_obs.retries_for_row(1), 1);
    assert_eq!(over_obs.histories_before_retry(1), 0);
    assert_eq!(enc_over.region_count(), 1);
    let over_retained = w_over.retained_bytes();
    assert!(over_retained > 0);
    assert_eq!(w_over.held_bytes(), over_retained);

    let reopened_over = ReopenedHistory::open(enc_over.as_bytes(), &binding, &mut read_work)
        .expect("reopen mixed over");
    assert!(
        reopened_over
            .endpoint(0, LogicalField::Input)
            .expect("ep 0")
            .is_some()
    );
    assert_eq!(
        reopened_over
            .endpoint(1, LogicalField::Input)
            .expect("ep 1"),
        None
    );
    snapshot_over.assert_decoded_matches(
        &reopened_over
            .decode(&unrelated_over, &mut read_work)
            .expect("decode mixed over"),
    );
    assert_occurrences_multiset(
        reopened_over
            .occurrences(&mut read_work)
            .expect("occs mixed over"),
        &[
            (0, "gen_ai.input.messages", Some("user"), "text", 0, 0, p_a),
            (0, "gen_ai.input.messages", Some("user"), "text", 1, 0, p_b),
            (
                1,
                "gen_ai.input.messages",
                Some("user"),
                "text",
                0,
                0,
                &oversized_text,
            ),
        ],
    );
    drop(reopened_over);
    assert_eq!(read_work.held_bytes(), 0);
    assert_eq!(w_over.retained_bytes(), over_retained);
    drop(enc_over);
    assert_eq!(w_over.held_bytes(), 0);
    assert_eq!(w_over.retained_bytes(), 0);
}

/// Force canonical fallback (zero optional grant and refused finalization) on both trace-owner
/// bindings from the dual-binding fixture, verify zero partial references, repeat full
/// original-value, tool-restriction, and occurrence checks, and prove recognizable text stays
/// exactly searchable while malformed/unknown values yield no inferred matches.
///
/// # Panics
///
/// Panics if fallback encoding, zero-reference checks, occurrence checks, decode checks, or exact
/// text evaluation fail.
#[test]
fn forced_canonical_fallback_on_dual_bindings_and_exact_text_search() {
    let (binding_1, binding_2) = dual_trace_bindings();
    let fixture = build_dual_binding_fixture(super::acceptance_fixtures::InputShape::OtlpProjected);
    let attr_watch = DroppedAttributesWatch::of(&fixture.batch);
    let snapshot = OriginalBatchSnapshot::capture(&fixture.batch);
    let unrelated_1 =
        UnrelatedColumns::from_batch_without(&fixture.batch, &binding_1).expect("unrelated 1");
    let unrelated_2 =
        UnrelatedColumns::from_batch_without(&fixture.batch, &binding_2).expect("unrelated 2");

    // Encode both zero-optional-grant archives and both refused-finalization single-row archives,
    // then drop the source batch and confirm the original `attributes` array is freed before reopen.
    let mut zero_opt_raws = Vec::new();
    for binding in [&binding_1, &binding_2] {
        let mut zero_opt = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
        let encoded =
            EncodedHistory::encode(&fixture.batch, binding, &mut zero_opt).expect("zero opt");
        assert_eq!(encoded.region_count(), 0);
        let raw = encoded.into_raw_bytes();
        assert_eq!(zero_opt.held_bytes(), 0);
        zero_opt_raws.push(raw);
    }

    let single_row = fixture.batch.slice(0, 1);
    let mut refused_raws = Vec::new();
    for binding in [&binding_1, &binding_2] {
        let mut work = HistoryWork::observed(16 << 20);
        work.refuse_finalization_for_test(0);
        let enc = EncodedHistory::encode(&single_row, binding, &mut work).expect("refused");
        assert_eq!(enc.region_count(), 0);
        let obs = work.observations().expect("obs");
        assert_eq!(obs.finalization_refusals_for_row(0), 1);
        let raw = enc.into_raw_bytes();
        drop(work);
        assert!(!raw.is_empty());
        refused_raws.push(raw);
    }
    drop(single_row);
    drop(fixture.batch);
    attr_watch.assert_dropped();

    for (idx, (binding, unrelated, expected_occs, hit_tokens, miss_tokens)) in [
        (
            &binding_1,
            &unrelated_1,
            &fixture.expected_b1,
            vec!["b1toolsecret", "b1outwhenb2missing", "b1secondpart"],
            vec![
                "b2nestedtool",
                "b2row2nested",
                "b2outwhenb1missing",
                "b2secondpart",
                "broken",
                "hiddenunknown",
            ],
        ),
        (
            &binding_2,
            &unrelated_2,
            &fixture.expected_b2,
            vec!["b2nestedtool", "b2outwhenb1missing", "b2secondpart"],
            vec![
                "b1toolsecret",
                "b1onlywhenb2missing",
                "b1outwhenb2missing",
                "b1secondpart",
                "broken",
                "hiddenunknown",
            ],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let raw = &zero_opt_raws[idx];
        let mut reader = HistoryWork::observed(16 << 20);
        let reopened = ReopenedHistory::open(raw, binding, &mut reader).expect("reopen fallback");
        assert_eq!(reopened.region_count(), 0);
        for row in 0..reopened.row_count() {
            assert_eq!(
                reopened
                    .endpoint(row, LogicalField::Input)
                    .expect("ep check"),
                None
            );
            assert_eq!(
                reopened
                    .endpoint(row, LogicalField::Output)
                    .expect("ep check"),
                None
            );
        }

        let occ_items: Vec<_> = reopened
            .occurrences(&mut reader)
            .expect("fallback occurrences")
            .collect::<Result<Vec<_>, _>>()
            .expect("complete fallback occurrences");
        assert_occurrences_multiset(occ_items.iter().copied().map(Ok), expected_occs);

        // Verify recognizable text remains exactly searchable via E1 PreparedText::exact while
        // unselected, malformed, and unknown values yield zero inferred matches.
        let texts: Vec<&str> = occ_items.iter().map(|o| o.text).collect();
        let mut tw = TextWork::new(
            crate::resources::bounded_memory_pool(16 << 20),
            16 << 20,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(60),
        );
        for hit_token in hit_tokens {
            let expected_hit_idx = texts
                .iter()
                .position(|text| *text == hit_token)
                .expect("expected hit text present");
            let hit_answer = PreparedText::prepare(Predicate::Token(hit_token), false, &mut tw)
                .expect("prepare hit")
                .bind_strs(&texts)
                .expect("bind strs")
                .exact(None, &mut tw)
                .expect("exact hit");
            assert_eq!(hit_answer.truth()[expected_hit_idx], Some(true));
        }

        if binding == &binding_2 {
            let escaped_idx = texts
                .iter()
                .position(|text| *text == "B2-only-escaped\n\"ok\"")
                .expect("escaped fallback occurrence present");
            let esc_answer = PreparedText::prepare(Predicate::Token("escaped"), false, &mut tw)
                .expect("prepare escaped")
                .bind_strs(&texts)
                .expect("bind strs")
                .exact(None, &mut tw)
                .expect("exact escaped");
            assert_eq!(esc_answer.truth()[escaped_idx], Some(true));
        }

        for miss in miss_tokens {
            let miss_answer = PreparedText::prepare(Predicate::Token(miss), false, &mut tw)
                .expect("prepare miss")
                .bind_strs(&texts)
                .expect("bind strs")
                .exact(None, &mut tw)
                .expect("exact miss");
            assert!(
                miss_answer
                    .truth()
                    .iter()
                    .all(|truth| *truth == Some(false)),
                "unselected or malformed token {miss} must not match"
            );
        }
        drop(occ_items);

        let decoded = reopened.decode(unrelated, &mut reader).expect("decode");
        snapshot.assert_decoded_matches(&decoded);
        drop(reopened);
        assert_eq!(reader.held_bytes(), 0);
    }

    // Reopen refused-finalization canonical fallback archives on BOTH bindings after drop.
    for (idx, (binding, expected_texts)) in [
        (&binding_1, vec!["b1-in-shared", "b1-out-shared"]),
        (&binding_2, vec!["b2-in-shared", "b2-out-shared"]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut reader = HistoryWork::observed(16 << 20);
        let reopened =
            ReopenedHistory::open(&refused_raws[idx], binding, &mut reader).expect("open");
        assert_eq!(reopened.region_count(), 0);
        assert_eq!(
            reopened.endpoint(0, LogicalField::Input).expect("ep in"),
            None
        );
        assert_eq!(
            reopened.endpoint(0, LogicalField::Output).expect("ep out"),
            None
        );
        let mut actual_texts: Vec<String> = reopened
            .occurrences(&mut reader)
            .expect("occs")
            .map(|item| item.expect("occ").text.to_owned())
            .collect();
        actual_texts.sort();
        let mut expected_sorted: Vec<String> =
            expected_texts.into_iter().map(str::to_owned).collect();
        expected_sorted.sort();
        assert_eq!(actual_texts, expected_sorted);
        drop(reopened);
        assert_eq!(reader.held_bytes(), 0);
    }
}

/// Cancellation stops encode and read/decode work cleanly with `HistoryError::Cancelled` and zero
/// leaked charges, while separate required write-output exhaustion (`C - 1` vs optional `P - 1`)
/// returns `HistoryError::Resource` and releases both working and output charges.
///
/// # Panics
///
/// Panics if cancellation bounds, output budget fallback/exhaustion, or charge release assertions
/// fail.
#[test]
fn cancellation_and_separate_required_write_output_exhaustion() {
    let binding = default_span_history_binding();
    let long_parts: Vec<String> = (0..128).map(|i| format!("cancel-part-{i:04}")).collect();
    let long_refs: Vec<&str> = long_parts.iter().map(String::as_str).collect();
    let batch = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        &[
            vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(&long_refs)),
            )],
            vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(&["second-row-alpha", "second-row-beta"])),
            )],
        ],
    );
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    // Control encode to measure total processed parts and peak retained output P.
    let mut ctrl_work = HistoryWork::observed(32 << 20);
    let ctrl_enc = EncodedHistory::encode(&batch, &binding, &mut ctrl_work).expect("control");
    assert!(ctrl_enc.region_count() >= 1);
    let ctrl_obs = ctrl_work.observations().expect("control obs");
    let total_parts = ctrl_obs.parts_processed;
    let peak_p = ctrl_obs.peak_retained_bytes;
    assert_eq!(total_parts, long_refs.len() + 2);
    let ctrl_raw = ctrl_enc.into_raw_bytes();
    drop(ctrl_work);

    // 1. Cancel during encode (mid-part, on seal, canonical measure, and archive assembly).
    let mut cancel_mid = HistoryWork::observed(32 << 20);
    cancel_mid.cancel_after_first_part_for_test();
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut cancel_mid),
        Err(HistoryError::Cancelled { .. })
    ));
    let mid_obs = cancel_mid.observations().expect("mid cancel obs");
    assert_eq!(mid_obs.parts_at_injection, Some(1));
    assert!((1..total_parts).contains(&mid_obs.parts_processed));
    assert_accounting(&cancel_mid, 32 << 20, true);
    assert_eq!(cancel_mid.held_bytes(), 0);
    assert_eq!(cancel_mid.retained_bytes(), 0);

    for hook in [
        HistoryWork::cancel_on_seal_for_test,
        HistoryWork::cancel_on_canonical_measure_for_test,
        HistoryWork::cancel_on_archive_assembly_for_test,
    ] {
        let mut cw = HistoryWork::observed(32 << 20);
        hook(&mut cw);
        assert!(matches!(
            EncodedHistory::encode(&batch, &binding, &mut cw),
            Err(HistoryError::Cancelled { .. })
        ));
        assert_eq!(cw.held_bytes(), 0);
        assert_eq!(cw.retained_bytes(), 0);
    }

    // 2. Cancel during read/decode and canonical/committed occurrences.
    let token = CancellationToken::new();
    token.cancel();
    let mut cancelled_read = HistoryWork::observed_with(32 << 20, 0, token);
    assert!(matches!(
        ReopenedHistory::open(&ctrl_raw, &binding, &mut cancelled_read),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(cancelled_read.held_bytes(), 0);

    let live_token = CancellationToken::new();
    let mut decode_cancel_work = HistoryWork::observed_with(32 << 20, 0, live_token.clone());
    let reopened_for_cancel =
        ReopenedHistory::open(&ctrl_raw, &binding, &mut decode_cancel_work).expect("open");
    live_token.cancel();
    assert!(matches!(
        reopened_for_cancel.decode(&unrelated, &mut decode_cancel_work),
        Err(HistoryError::Cancelled { .. })
    ));
    drop(reopened_for_cancel);
    assert_eq!(decode_cancel_work.held_bytes(), 0);

    // 3. Separate optional finalization fallback (`P - 1`) vs required output exhaustion (`C - 1`, `0`).
    let mut zero_opt = HistoryWork::observed_with(0, 32 << 20, CancellationToken::new());
    let canon_only = EncodedHistory::encode(&batch, &binding, &mut zero_opt).expect("canonical");
    assert_eq!(canon_only.region_count(), 0);
    let cost_c = canon_only.as_bytes().len();
    assert!(cost_c < peak_p - 1);
    let canon_raw = canon_only.into_raw_bytes();
    assert_eq!(zero_opt.held_bytes(), 0);

    // Canonical occurrence cancellation mid-read.
    let mut occ_cancel_work = HistoryWork::observed(32 << 20);
    occ_cancel_work.cancel_at_canonical_row_for_test(0);
    let reopened_canon =
        ReopenedHistory::open(&canon_raw, &binding, &mut occ_cancel_work).expect("open canon");
    assert!(matches!(
        reopened_canon.occurrences(&mut occ_cancel_work),
        Err(HistoryError::Cancelled { .. })
    ));
    drop(reopened_canon);
    assert_eq!(occ_cancel_work.held_bytes(), 0);

    // `P - 1` drops optional regions and recovers canonical archive cleanly.
    let mut p_minus_1 = HistoryWork::observed_with(32 << 20, peak_p - 1, CancellationToken::new());
    let recovered =
        EncodedHistory::encode(&batch, &binding, &mut p_minus_1).expect("fallback at P - 1");
    assert_eq!(recovered.region_count(), 0);
    drop(recovered);
    assert_eq!(p_minus_1.held_bytes(), 0);
    assert_eq!(p_minus_1.retained_bytes(), 0);

    // `C - 1` and `0` fail required output admission with Resource and release all charges.
    for out_budget in [cost_c - 1, 0] {
        let mut short_out =
            HistoryWork::observed_with(32 << 20, out_budget, CancellationToken::new());
        assert!(matches!(
            EncodedHistory::encode(&batch, &binding, &mut short_out),
            Err(HistoryError::Resource { .. })
        ));
        assert_eq!(short_out.held_bytes(), 0);
        assert_eq!(short_out.retained_bytes(), 0);
    }
}

/// Keep a nonempty sealed `EncodedHistory` live on `work`, measure required read peak `P > 0`,
/// refuse reopen+decode at `P - 1` without disturbing `work.retained_bytes()`, recover the same
/// live bytes once the read grant is restored, and release retained output to `0` on drop.
///
/// # Panics
///
/// Panics if retained charge tracking, 1-byte-short refusal, retry recovery, or drop release
/// assertions fail.
#[test]
fn live_sealed_region_required_read_admission_and_retained_charge_lifetime() {
    let binding = default_span_history_binding();
    let m1 = msgs_json_labeled(&["live-part-1"]);
    let m2 = msgs_json_labeled(&["live-part-1", "live-part-2"]);
    let m3 = msgs_json_labeled(&["live-part-1", "live-part-2", "live-part-3"]);
    let batch = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        &[
            vec![kv("gen_ai.input.messages", str_val(&m1))],
            vec![kv("gen_ai.input.messages", str_val(&m2))],
            vec![kv("gen_ai.input.messages", str_val(&m3))],
        ],
    );
    let snapshot = OriginalBatchSnapshot::capture(&batch);
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");
    drop(batch);

    let grant = 16 << 20;
    let mut work = HistoryWork::observed_with(grant, 16 << 20, CancellationToken::new());
    let encoded = EncodedHistory::encode(
        &build_spans_batch(
            super::acceptance_fixtures::InputShape::OtlpProjected,
            &[
                vec![kv("gen_ai.input.messages", str_val(&m1))],
                vec![kv("gen_ai.input.messages", str_val(&m2))],
                vec![kv("gen_ai.input.messages", str_val(&m3))],
            ],
        ),
        &binding,
        &mut work,
    )
    .expect("encode");
    assert!(encoded.region_count() >= 1);
    let retained = work.retained_bytes();
    assert!(retained > 0);
    assert_eq!(work.held_bytes(), retained);

    // Measure positive required read peak `P > 0` while `encoded` stays live.
    work.reset_observations();
    let reopened = ReopenedHistory::open(encoded.as_bytes(), &binding, &mut work).expect("open");
    let decoded = reopened.decode(&unrelated, &mut work).expect("decode");
    snapshot.assert_decoded_matches(&decoded);
    let read_peak = work.observations().expect("read obs").peak_bytes;
    assert!(read_peak > 0);
    assert_eq!(work.retained_bytes(), retained);
    drop(reopened);
    assert_eq!(work.held_bytes(), retained);

    // Leave read grant one byte short (`P - 1`) with output budget untouched.
    work.reset_observations();
    let competing_bytes = grant - read_peak + 1;
    let competing = work.reserve_for_test(competing_bytes).expect("reserve");
    assert_eq!(work.held_bytes(), competing_bytes + retained);
    assert_eq!(work.retained_bytes(), retained);

    let refused = (|| -> Result<RecordBatch, HistoryError> {
        let r = ReopenedHistory::open(encoded.as_bytes(), &binding, &mut work)?;
        r.decode(&unrelated, &mut work)
    })();
    assert!(matches!(refused, Err(HistoryError::Resource { .. })));
    let obs = work.observations().expect("refusal obs");
    assert!(obs.refusals > 0);
    assert_eq!(obs.unadmitted_growths, 0);
    assert_eq!(obs.refused_growths, 0);
    assert_eq!(work.retained_bytes(), retained);
    assert_eq!(work.held_bytes(), competing_bytes + retained);

    // Restore read grant and recover the exact same live bytes.
    drop(competing);
    assert_eq!(work.held_bytes(), retained);
    let reopened_retry =
        ReopenedHistory::open(encoded.as_bytes(), &binding, &mut work).expect("retry open");
    let decoded_retry = reopened_retry
        .decode(&unrelated, &mut work)
        .expect("retry decode");
    snapshot.assert_decoded_matches(&decoded_retry);
    assert_eq!(work.retained_bytes(), retained);
    drop(reopened_retry);
    assert_eq!(work.held_bytes(), retained);

    drop(encoded);
    assert_eq!(work.retained_bytes(), 0);
    assert_eq!(work.held_bytes(), 0);
}

/// Undamaged sealed bytes succeed on archive and standalone region readers; separately damaging a
/// required parent link or a required part payload range (both equal-width aliasing and out of
/// bounds) fails with `HistoryError::Corrupt`, never an empty history, with temporary read
/// charges released.
///
/// # Panics
///
/// Panics if undamaged verification, corruption mutation, error variant, or charge release
/// assertions fail.
#[test]
fn separate_parent_link_and_part_range_corruption_rejected() {
    let binding = default_span_history_binding();
    let p0_text = "PART-EQ-0001";
    let p1_text = "PART-EQ-0002";
    assert_eq!(p0_text.len(), p1_text.len());
    let batch = build_spans_batch(
        super::acceptance_fixtures::InputShape::OtlpProjected,
        &[
            vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(&[p0_text])),
            )],
            vec![kv(
                "gen_ai.input.messages",
                str_val(&msgs_json_labeled(&[p0_text, p1_text])),
            )],
        ],
    );
    let snapshot = OriginalBatchSnapshot::capture(&batch);
    let attr_watch = DroppedAttributesWatch::of(&batch);
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    let mut writer = HistoryWork::observed(16 << 20);
    let encoded = EncodedHistory::encode(&batch, &binding, &mut writer).expect("encode");
    assert_eq!(encoded.region_count(), 1);
    let region_raw = encoded.region_bytes(0).expect("region 0").to_vec();
    let archive_raw = encoded.into_raw_bytes();
    drop(batch);
    drop(writer);
    attr_watch.assert_dropped();

    // 1. Prove undamaged bytes succeed on archive and standalone region readers.
    let mut reader = HistoryWork::observed(16 << 20);
    let ok_arch = ReopenedHistory::open(&archive_raw, &binding, &mut reader).expect("ok archive");
    snapshot.assert_decoded_matches(&ok_arch.decode(&unrelated, &mut reader).expect("ok decode"));
    assert_occurrences_multiset(
        ok_arch.occurrences(&mut reader).expect("ok occs"),
        &[
            (
                0,
                "gen_ai.input.messages",
                Some("user"),
                "text",
                0,
                0,
                p0_text,
            ),
            (
                1,
                "gen_ai.input.messages",
                Some("user"),
                "text",
                0,
                0,
                p0_text,
            ),
            (
                1,
                "gen_ai.input.messages",
                Some("user"),
                "text",
                1,
                0,
                p1_text,
            ),
        ],
    );
    let ep1 = ok_arch
        .endpoint(1, LogicalField::Input)
        .expect("ep1")
        .expect("committed");
    let ep0 = ok_arch
        .endpoint(0, LogicalField::Input)
        .expect("ep0")
        .expect("committed");
    let part_0 = ok_arch.node_part_target(ep0, 0).expect("slot").expect("p0");
    let part_1 = ok_arch.node_part_target(ep1, 0).expect("slot").expect("p1");
    assert_ne!(part_0, part_1);

    let arch_parent_range = ok_arch
        .node_parent_field_range(ep1)
        .expect("arch parent range");
    let arch_part0_range = ok_arch
        .part_payload_field_range(part_0)
        .expect("arch part0 range");
    let arch_part1_range = ok_arch
        .part_payload_field_range(part_1)
        .expect("arch part1 range");
    drop(ok_arch);
    assert_eq!(reader.held_bytes(), 0);

    let ok_reg = ReopenedRegion::open(&region_raw, &binding, &mut reader).expect("ok region");
    assert_eq!(
        ok_reg
            .decode_committed(&mut reader)
            .expect("ok reg decode")
            .row_indices(),
        &[0, 1]
    );
    assert_eq!(
        ok_reg
            .occurrences(&mut reader)
            .expect("ok reg occs")
            .count(),
        3
    );
    let reg_parent_range = ok_reg
        .node_parent_field_range(ep1)
        .expect("reg parent range");
    let reg_part0_range = ok_reg
        .part_payload_field_range(part_0)
        .expect("reg part0 range");
    let reg_part1_range = ok_reg
        .part_payload_field_range(part_1)
        .expect("reg part1 range");
    assert_eq!(reader.held_bytes(), 0);

    // 2. Separately damage a required parent link (self-loop and cleared NONE at depth 2).
    for bad_parent_bytes in [ep1.index.to_le_bytes(), u32::MAX.to_le_bytes()] {
        let mut corrupt_arch = archive_raw.clone();
        corrupt_arch[arch_parent_range.clone()].copy_from_slice(&bad_parent_bytes);
        let opened = ReopenedHistory::open(&corrupt_arch, &binding, &mut reader).expect("open");
        assert!(matches!(
            opened.decode(&unrelated, &mut reader),
            Err(HistoryError::Corrupt { .. })
        ));
        let occ_res: Result<Vec<_>, _> =
            opened.occurrences(&mut reader).expect("occ iter").collect();
        assert!(matches!(occ_res, Err(HistoryError::Corrupt { .. })));
        drop(opened);
        assert_eq!(reader.held_bytes(), 0);

        let mut corrupt_reg = region_raw.clone();
        corrupt_reg[reg_parent_range.clone()].copy_from_slice(&bad_parent_bytes);
        let reg_opened = ReopenedRegion::open(&corrupt_reg, &binding, &mut reader).expect("open");
        assert!(matches!(
            reg_opened.decode_committed(&mut reader),
            Err(HistoryError::Corrupt { .. })
        ));
        let reg_occ_res: Result<Vec<_>, _> = reg_opened
            .occurrences(&mut reader)
            .expect("reg occ iter")
            .collect();
        assert!(matches!(reg_occ_res, Err(HistoryError::Corrupt { .. })));
        assert_eq!(reader.held_bytes(), 0);
    }

    // 3. Separately damage a required part payload range (equal-width aliasing and OOB).
    let mut alias_arch = archive_raw.clone();
    let p1_desc = archive_raw[arch_part1_range.clone()].to_vec();
    alias_arch[arch_part0_range.clone()].copy_from_slice(&p1_desc);
    assert!(matches!(
        ReopenedHistory::open(&alias_arch, &binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(reader.held_bytes(), 0);

    let mut alias_reg = region_raw.clone();
    let reg_p1_desc = region_raw[reg_part1_range].to_vec();
    alias_reg[reg_part0_range.clone()].copy_from_slice(&reg_p1_desc);
    assert!(matches!(
        ReopenedRegion::open(&alias_reg, &binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(reader.held_bytes(), 0);

    let mut oob_arch = archive_raw;
    oob_arch[arch_part0_range.start..arch_part0_range.start + 4]
        .copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&oob_arch, &binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(reader.held_bytes(), 0);

    let mut oob_reg = region_raw;
    let orig_len = u32::from_le_bytes(
        oob_reg[reg_part0_range.start + 4..reg_part0_range.end]
            .try_into()
            .expect("4 bytes"),
    );
    oob_reg[reg_part0_range.start + 4..reg_part0_range.end]
        .copy_from_slice(&(orig_len + 1).to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&oob_reg, &binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(reader.held_bytes(), 0);
}
