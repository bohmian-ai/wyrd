//! Shared fixtures and verification helpers for detached history acceptance suites.

use std::sync::{Arc, Weak};

use arrow::array::{Array, ArrayData, ArrayRef, AsArray, ListArray, RecordBatch, new_null_array};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Schema, SchemaRef};
use parquet_variant::Variant;
use wyrd_queue::variant::{EncodedVariant, variant_cell_to_json};
use wyrd_tonic::otlp::common::v1::{
    AnyValue, ArrayValue, KeyValue, KeyValueList, any_value::Value,
};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::{
    FieldBinding, HistoryBinding, HistoryError, HistoryShape, HistoryWork, LogicalField,
    Occurrence, ReopenedHistory, UnrelatedColumns,
};
use crate::tables::DomainTable;
use crate::tables::signal::{
    attributes_variant, bool_column, fixed_binary_column, i32_column, i64_column,
    otlp_instant_column, utf8_column, variant_column,
};
use crate::tables::traces::{
    SpansTable, default_span_history_binding, project_resource_spans, span_history_binding,
};

/// Real batch producer shapes exercised across history byte acceptance tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InputShape {
    /// Batch materialized by the real OTLP span projection.
    OtlpProjected,
    /// Batch constructed directly against `SpansTable::arrow_fields()` and validated by its
    /// `CANONICAL_VALIDATOR`.
    BulkCanonical,
}

/// Both supported span batch shapes.
pub(super) const INPUT_SHAPES: [InputShape; 2] =
    [InputShape::OtlpProjected, InputShape::BulkCanonical];

/// Construct one OTLP attribute `KeyValue`.
pub(super) fn kv(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// Construct an explicit null attribute (`Variant::Null`) distinct from a missing key.
pub(super) fn kv_null(key: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: None }),
    }
}

/// Construct an OTLP string attribute value.
pub(super) fn str_val(value: &str) -> Value {
    Value::StringValue(value.to_owned())
}

/// Construct an OTLP 64-bit signed integer attribute value.
pub(super) const fn int_val(value: i64) -> Value {
    Value::IntValue(value)
}

/// Construct an OTLP 64-bit float attribute value.
pub(super) const fn f64_val(value: f64) -> Value {
    Value::DoubleValue(value)
}

/// Construct an OTLP key-value object value.
pub(super) fn obj_val(values: Vec<KeyValue>) -> Value {
    Value::KvlistValue(KeyValueList { values })
}

/// Construct an OTLP array value.
pub(super) fn arr_val(values: Vec<Value>) -> Value {
    Value::ArrayValue(ArrayValue {
        values: values
            .into_iter()
            .map(|value| AnyValue { value: Some(value) })
            .collect(),
    })
}

/// Format a list of text parts into a canonical `GenAI` messages JSON array string where every
/// entry is a single-part `user` text message.
pub(super) fn msgs_json_labeled(parts: &[&str]) -> String {
    let messages: Vec<_> = parts
        .iter()
        .map(|text| {
            serde_json::json!({
                "role": "user",
                "parts": [{"type": "text", "content": text}]
            })
        })
        .collect();
    serde_json::Value::Array(messages).to_string()
}

/// Build a canonical span `RecordBatch` in the requested `shape` from per-row attribute lists.
///
/// # Panics
///
/// Panics if OTLP projection, Variant encoding, Arrow batch assembly, or `CANONICAL_VALIDATOR`
/// rejects any fixture row.
pub(super) fn build_spans_batch(shape: InputShape, rows: &[Vec<KeyValue>]) -> RecordBatch {
    match shape {
        InputShape::OtlpProjected => build_otlp_projected_batch(rows),
        InputShape::BulkCanonical => build_bulk_canonical_batch(rows),
    }
}

/// Build a span batch via `crate::tables::traces::project_resource_spans`.
///
/// # Panics
///
/// Panics if projection fails or rejects any fixture span.
fn build_otlp_projected_batch(rows: &[Vec<KeyValue>]) -> RecordBatch {
    let spans: Vec<Span> = rows
        .iter()
        .enumerate()
        .map(|(i, attributes)| Span {
            trace_id: vec![0x3a; 16],
            span_id: vec![u8::try_from(i + 1).expect("small fixture row"); 8],
            name: "chat".to_owned(),
            kind: 3,
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_000_000_000_500,
            attributes: attributes.clone(),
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
    let (batch, outcome) = project_resource_spans(&[source], None, 32 << 20).expect("projection");
    assert_eq!(batch.num_rows(), rows.len());
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// Build a bulk canonical span batch against `SpansTable::arrow_fields()` and validate it
/// through `SpansTable::CANONICAL_VALIDATOR`.
///
/// # Panics
///
/// Panics if Variant encoding, Arrow column construction, or canonical validation fails.
fn build_bulk_canonical_batch(rows: &[Vec<KeyValue>]) -> RecordBatch {
    let row_count = rows.len();
    let attr_variants: Vec<EncodedVariant> = rows
        .iter()
        .map(|attrs| {
            attributes_variant("attributes", attrs.as_slice()).expect("attributes variant")
        })
        .collect();
    let empty_variant =
        attributes_variant("empty", &[] as &[KeyValue]).expect("empty object variant");

    let trace_ids: Vec<[u8; 16]> = vec![[0x3a; 16]; row_count];
    let span_ids: Vec<[u8; 8]> = (0..row_count)
        .map(|i| [u8::try_from(i + 1).expect("small fixture row"); 8])
        .collect();

    let fields = SpansTable::arrow_fields();
    let mut columns = Vec::with_capacity(fields.len());
    for field in &fields {
        let col: ArrayRef = match field.name().as_str() {
            "trace_id" => fixed_binary_column(16, &trace_ids).expect("trace_id"),
            "span_id" => fixed_binary_column(8, &span_ids).expect("span_id"),
            "name" => utf8_column(&vec!["chat"; row_count]),
            "kind" => i32_column(vec![3; row_count]),
            "start_time_unix_nano" => {
                otlp_instant_column(vec![1_700_000_000_000_000_000; row_count])
            }
            "end_time_unix_nano" => otlp_instant_column(vec![1_700_000_000_000_000_500; row_count]),
            "duration_nano" => i64_column(vec![500; row_count]),
            "attributes" => variant_column(attr_variants.iter().map(Some)),
            "resource_attributes" | "scope_attributes" => {
                variant_column(std::iter::repeat_n(Some(&empty_variant), row_count))
            }
            _ => match field.data_type() {
                _ if field.is_nullable() => new_null_array(field.data_type(), row_count),
                DataType::List(element) => Arc::new(ListArray::new(
                    Arc::clone(element),
                    OffsetBuffer::new_zeroed(row_count),
                    arrow::array::make_array(ArrayData::new_empty(element.data_type())),
                    None,
                )),
                DataType::Boolean => bool_column(vec![false; row_count]),
                DataType::Int64 => i64_column(vec![0; row_count]),
                DataType::Utf8 => utf8_column(&vec![""; row_count]),
                other => panic!(
                    "unexpected non-null canonical field {} ({other})",
                    field.name()
                ),
            },
        };
        columns.push(col);
    }

    let raw_batch =
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("bulk canonical batch");
    (SpansTable::CANONICAL_VALIDATOR)(&raw_batch).expect("validated bulk canonical batch")
}

/// Independent snapshot of a `RecordBatch` captured before dropping the source batch and writer.
///
/// Retains only cloned non-`attributes` columns and owned `attributes` bytes/JSON values so that
/// dropping the source `RecordBatch` frees the original `attributes` Arrow array.
pub(super) struct OriginalBatchSnapshot {
    /// Original Arrow schema.
    schema: SchemaRef,
    /// Cloned non-`attributes` columns paired with their schema index.
    unrelated_columns: Vec<(usize, ArrayRef)>,
    /// Index of `attributes` in `schema`.
    attr_index: usize,
    /// Cloned `attributes` Variant `metadata` bytes per row.
    attr_meta: Vec<Vec<u8>>,
    /// Cloned `attributes` Variant `value` bytes per row.
    attr_value: Vec<Vec<u8>>,
    /// Cloned `attributes` JSON value per row.
    attr_json: Vec<serde_json::Value>,
}

/// Weak references to a source batch's `attributes` column and its `metadata`/`value` child arrays.
pub(super) struct DroppedAttributesWatch {
    /// Weak reference to the outer `attributes` struct array.
    outer: Weak<dyn Array>,
    /// Weak reference to the `metadata` child binary array.
    metadata: Weak<dyn Array>,
    /// Weak reference to the `value` child binary array.
    value: Weak<dyn Array>,
}

/// Operations for observing drop of the source `attributes` column.
impl DroppedAttributesWatch {
    /// Capture weak references to `batch`'s `attributes` array and its binary child arrays.
    ///
    /// # Panics
    ///
    /// Panics if `batch` has no `attributes` struct column or lacks both child arrays.
    pub(super) fn of(batch: &RecordBatch) -> Self {
        let attr_idx = batch
            .schema()
            .index_of("attributes")
            .expect("attributes column");
        let outer_ref = batch.column(attr_idx);
        let attr_struct = outer_ref.as_struct();
        Self {
            outer: Arc::downgrade(outer_ref),
            metadata: Arc::downgrade(attr_struct.column(0)),
            value: Arc::downgrade(attr_struct.column(1)),
        }
    }

    /// Assert the original `attributes` column and both child arrays have already been dropped.
    ///
    /// # Panics
    ///
    /// Panics if any strong reference to the original `attributes` column or its child buffers
    /// remains alive.
    pub(super) fn assert_dropped(&self) {
        assert!(
            self.outer.upgrade().is_none(),
            "original attributes array must be dropped before detached reopen"
        );
        assert!(
            self.metadata.upgrade().is_none(),
            "original attributes metadata array must be dropped before detached reopen"
        );
        assert!(
            self.value.upgrade().is_none(),
            "original attributes value array must be dropped before detached reopen"
        );
    }
}

/// Capture and verbatim comparison methods for independent original batch verification.
impl OriginalBatchSnapshot {
    /// Capture independent cloned non-`attributes` columns, `attributes` Variant byte slices, and
    /// JSON representations from `batch` before `batch` is dropped, without retaining `attributes`.
    ///
    /// # Panics
    ///
    /// Panics if `attributes` is missing, malformed, or fails JSON serialization.
    pub(super) fn capture(batch: &RecordBatch) -> Self {
        let schema = batch.schema();
        let attr_index = schema.index_of("attributes").expect("attributes column");
        let attr_struct = batch.column(attr_index).as_struct();
        let meta_arr = attr_struct
            .column(0)
            .as_binary_opt::<i32>()
            .expect("metadata binary");
        let val_arr = attr_struct
            .column(1)
            .as_binary_opt::<i32>()
            .expect("value binary");
        let mut attr_meta = Vec::with_capacity(batch.num_rows());
        let mut attr_value = Vec::with_capacity(batch.num_rows());
        let mut attr_json = Vec::with_capacity(batch.num_rows());
        for row in 0..batch.num_rows() {
            attr_meta.push(meta_arr.value(row).to_vec());
            attr_value.push(val_arr.value(row).to_vec());
            attr_json.push(
                variant_cell_to_json(batch.column(attr_index).as_ref(), row).expect("variant json"),
            );
        }
        let unrelated_columns = batch
            .columns()
            .iter()
            .enumerate()
            .filter(|&(idx, _)| idx != attr_index)
            .map(|(idx, col)| (idx, Arc::clone(col)))
            .collect();
        Self {
            schema,
            unrelated_columns,
            attr_index,
            attr_meta,
            attr_value,
            attr_json,
        }
    }

    /// Sum of original canonical `attributes` Variant `value` bytes across all rows.
    pub(super) fn total_attr_value_bytes(&self) -> usize {
        self.attr_value.iter().map(Vec::len).sum()
    }

    /// Original `attributes` `(metadata, value)` bytes for `row`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds.
    pub(super) fn row_attr_bytes(&self, row: usize) -> (&[u8], &[u8]) {
        (&self.attr_meta[row], &self.attr_value[row])
    }

    /// Assert every column, `attributes` Variant byte slice, native `Variant::try_new` value, and
    /// JSON representation of `decoded` matches this independent snapshot verbatim.
    ///
    /// # Panics
    ///
    /// Panics if schema, row count, column values, Variant byte slices, native Variant equality,
    /// or JSON strings differ.
    pub(super) fn assert_decoded_matches(&self, decoded: &RecordBatch) {
        assert_eq!(decoded.schema(), self.schema);
        assert_eq!(decoded.num_rows(), self.attr_meta.len());
        for (idx, field) in self.schema.fields().iter().enumerate() {
            if idx == self.attr_index {
                let dec_struct = decoded.column(idx).as_struct();
                let dec_meta = dec_struct
                    .column(0)
                    .as_binary_opt::<i32>()
                    .expect("decoded metadata binary");
                let dec_val = dec_struct
                    .column(1)
                    .as_binary_opt::<i32>()
                    .expect("decoded value binary");
                for row in 0..decoded.num_rows() {
                    let expected_meta = self.attr_meta[row].as_slice();
                    let expected_val = self.attr_value[row].as_slice();
                    let actual_meta = dec_meta.value(row);
                    let actual_val = dec_val.value(row);
                    assert_eq!(
                        actual_meta, expected_meta,
                        "row {row} metadata bytes drifted"
                    );
                    assert_eq!(actual_val, expected_val, "row {row} value bytes drifted");
                    let expected_var =
                        Variant::try_new(expected_meta, expected_val).expect("original variant");
                    let actual_var =
                        Variant::try_new(actual_meta, actual_val).expect("decoded variant");
                    assert_eq!(
                        actual_var, expected_var,
                        "row {row} native Variant value drifted"
                    );
                    let actual_json = variant_cell_to_json(decoded.column(idx).as_ref(), row)
                        .expect("decoded json");
                    assert_eq!(
                        actual_json, self.attr_json[row],
                        "row {row} JSON spelling drifted"
                    );
                }
            } else {
                let (_, expected_col) = self
                    .unrelated_columns
                    .iter()
                    .find(|(col_idx, _)| *col_idx == idx)
                    .expect("unrelated column present");
                assert_eq!(
                    decoded.column(idx).as_ref(),
                    expected_col.as_ref(),
                    "unrelated column {} drifted",
                    field.name()
                );
            }
        }
    }
}

/// Assert `unrelated` excludes the bound `attributes` column and preserves every other column in
/// schema order.
///
/// # Panics
///
/// Panics if column counts, column order, or column values disagree, or if `attributes` was
/// retained.
pub(super) fn assert_unrelated_excludes_attributes(
    unrelated: &UnrelatedColumns,
    batch: &RecordBatch,
    binding: &HistoryBinding,
) {
    let bound_idx = batch
        .schema()
        .index_of(binding.containing_column())
        .expect("bound column in schema");
    assert_eq!(unrelated.schema(), &batch.schema());
    assert_eq!(unrelated.columns().len() + 1, batch.num_columns());
    let mut u_idx = 0_usize;
    for (col_idx, col) in batch.columns().iter().enumerate() {
        if col_idx == bound_idx {
            continue;
        }
        assert_eq!(unrelated.columns()[u_idx].as_ref(), col.as_ref());
        assert!(!Arc::ptr_eq(
            &unrelated.columns()[u_idx],
            batch.column(bound_idx)
        ));
        u_idx += 1;
    }
    assert_eq!(u_idx, unrelated.columns().len());
}

/// Comparable occurrence tuple: `(row, field, role, kind, message, part, text)`.
pub(super) type ExpectedOccurrence<'a> = (
    usize,
    &'static str,
    Option<&'a str>,
    &'static str,
    usize,
    usize,
    &'a str,
);

/// Assert that `occurrences` yields exact error-free items matching the `expected` multiset
/// regardless of emission order.
///
/// # Panics
///
/// Panics if any occurrence yields an error, an unexpected/duplicate item appears, or any expected
/// item is missing.
pub(super) fn assert_occurrences_multiset<'a>(
    occurrences: impl Iterator<Item = Result<Occurrence<'a>, HistoryError>>,
    expected: &[ExpectedOccurrence<'_>],
) {
    let mut remaining = expected.to_vec();
    for item in occurrences {
        let o = item.expect("complete occurrence");
        let actual = (o.row, o.field, o.role, o.kind, o.message, o.part, o.text);
        let pos = remaining
            .iter()
            .position(|candidate| *candidate == actual)
            .unwrap_or_else(|| panic!("unexpected or duplicate occurrence {actual:?}"));
        remaining.swap_remove(pos);
    }
    assert!(remaining.is_empty(), "missing occurrences: {remaining:?}");
}

/// Assert working grant bounds and zero unadmitted or refused growths.
///
/// # Panics
///
/// Panics if any accounting invariant fails.
pub(super) fn assert_accounting(work: &HistoryWork, grant: usize, expect_growth: bool) {
    let probe = work.observations().expect("observed work");
    assert!(probe.peak_bytes <= grant);
    assert_eq!(probe.unadmitted_growths, 0);
    assert_eq!(probe.refused_growths, 0);
    assert!(probe.max_retries <= 1);
    if expect_growth {
        assert!(probe.growths > 0 && probe.admissions > 0 && probe.peak_bytes > 0);
    }
}

/// Return the two trace-owner bindings used to verify binding isolation and switch/reopen.
///
/// - Binding 1: default `gen_ai.input.messages` / `gen_ai.output.messages` on `attributes`.
/// - Binding 2: nested `["alt", "in_history"]` / `["alt", "out_history"]` on `attributes`.
///
/// # Panics
///
/// Panics if binding construction fails.
pub(super) fn dual_trace_bindings() -> (HistoryBinding, HistoryBinding) {
    let binding_1 = default_span_history_binding();
    let binding_2 = span_history_binding(
        None,
        "attributes",
        vec![
            FieldBinding::new(
                LogicalField::Input,
                vec!["alt".to_owned(), "in_history".to_owned()],
                HistoryShape::GenAiMessages,
            )
            .expect("alt input"),
            FieldBinding::new(
                LogicalField::Output,
                vec!["alt".to_owned(), "out_history".to_owned()],
                HistoryShape::GenAiMessages,
            )
            .expect("alt output"),
        ],
    )
    .expect("alt binding");
    (binding_1, binding_2)
}

/// Dual-binding trace batch and independent expected occurrences for both bindings.
pub(super) struct DualBindingFixture {
    /// Batch carrying candidate paths for both bindings simultaneously.
    pub(super) batch: RecordBatch,
    /// Independent expected occurrences when encoded/opened under binding 1.
    pub(super) expected_b1: Vec<ExpectedOccurrence<'static>>,
    /// Independent expected occurrences when encoded/opened under binding 2.
    pub(super) expected_b2: Vec<ExpectedOccurrence<'static>>,
}

/// Build the shared dual-binding fixture in `shape`, placing distinguishable messages (including
/// prefix-sharing pairs, missing-key rows, native arrays, escaped JSON, malformed/unknown items,
/// `tool_call_response`, and nested `tool_call_response`) at both candidate paths simultaneously.
///
/// # Panics
///
/// Panics if batch construction fails.
pub(super) fn build_dual_binding_fixture(shape: InputShape) -> DualBindingFixture {
    let b1_in_0 = msgs_json_labeled(&["b1-in-shared"]);
    let b1_in_1 = msgs_json_labeled(&["b1-in-shared", "b1-in-follow"]);
    let b1_out_0 = r#"[{"role":"assistant","parts":[{"type":"text","content":"b1-out-shared"}]}]"#;
    let b1_out_1 = r#"[{"role":"assistant","parts":[{"type":"text","content":"b1-out-shared"}]},{"role":"tool","parts":[{"type":"tool_call_response","id":"c1","response":"b1toolsecret"}]}]"#;

    let b2_in_0 = msgs_json_labeled(&["b2-in-shared"]);
    let b2_in_1 = msgs_json_labeled(&["b2-in-shared", "b2-in-follow"]);
    let b2_out_0 = r#"[{"role":"assistant","parts":[{"type":"text","content":"b2-out-shared"}]}]"#;
    let b2_out_1 = r#"[{"role":"assistant","parts":[{"type":"text","content":"b2-out-shared"}]},{"role":"tool","parts":[{"type":"tool_call_response","id":"c2","response":[{"type":"text","content":"b2nestedtool"}]}]}]"#;

    let b2_in_row2_escaped = r#"[ { "role" : "user", "parts" : [ { "content" : "\u00422-only-escaped\n\"ok\"", "type" : "text" } ] } ]"#;
    let b1_out_row2_tool = r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"c3","response":"b1row2tool"}]}]"#;
    let b2_out_row2_nested = r#"[{"role":"tool","parts":[{"type":"tool_call_response","id":"c4","response":[{"type":"text","content":"b2row2nested"}]}]}]"#;

    let b1_in_row3_only = msgs_json_labeled(&["b1onlywhenb2missing"]);
    let b1_out_row3_malformed = "not json { [ broken";
    let b2_out_row3_unknown =
        r#"[{"role":"user","parts":[{"type":"opaque_part","content":"hiddenunknown"}]}]"#;

    // Reciprocal missing-Output rows, each with a two-part message exercising part ordinal 1.
    let b2_out_row5_two_parts = r#"[{"role":"assistant","parts":[{"type":"text","content":"b2outwhenb1missing"},{"type":"text","content":"b2secondpart"}]}]"#;
    let b1_out_row6_two_parts = r#"[{"role":"assistant","parts":[{"type":"text","content":"b1outwhenb2missing"},{"type":"text","content":"b1secondpart"}]}]"#;

    let native_msg = |role: &str, text: &str| {
        obj_val(vec![
            kv("role", str_val(role)),
            kv(
                "parts",
                arr_val(vec![obj_val(vec![
                    kv("type", str_val("text")),
                    kv("content", str_val(text)),
                ])]),
            ),
        ])
    };

    let alt_obj = |input: Option<Value>, output: Option<Value>| {
        let mut entries = Vec::new();
        if let Some(v) = input {
            entries.push(kv("in_history", v));
        }
        if let Some(v) = output {
            entries.push(kv("out_history", v));
        }
        kv("alt", obj_val(entries))
    };

    let rows = vec![
        // Row 0: both bindings present, explicit null, typed numbers, redaction.
        vec![
            kv_null("opt.nullable"),
            kv("redacted", str_val("[REDACTED]")),
            kv("typed.i64", int_val(9_000_000_000_001)),
            kv("typed.neg", int_val(-9_000_000_000_002)),
            kv("typed.f64", f64_val(3.25)),
            kv("gen_ai.input.messages", str_val(&b1_in_0)),
            kv("gen_ai.output.messages", str_val(b1_out_0)),
            alt_obj(Some(str_val(&b2_in_0)), Some(str_val(b2_out_0))),
        ],
        // Row 1: both bindings extend row 0's prefix (and include tool / nested tool responses);
        // `opt.nullable` omitted (missing vs explicit null).
        vec![
            kv("redacted", str_val("")),
            kv("gen_ai.input.messages", str_val(&b1_in_1)),
            kv("gen_ai.output.messages", str_val(b1_out_1)),
            alt_obj(Some(str_val(&b2_in_1)), Some(str_val(b2_out_1))),
        ],
        // Row 2: binding 1 input MISSING while binding 2 input IS present.
        vec![
            kv("gen_ai.output.messages", str_val(b1_out_row2_tool)),
            alt_obj(
                Some(str_val(b2_in_row2_escaped)),
                Some(str_val(b2_out_row2_nested)),
            ),
        ],
        // Row 3: binding 2 input MISSING while binding 1 input IS present; malformed & unknown outputs.
        vec![
            kv("gen_ai.input.messages", str_val(&b1_in_row3_only)),
            kv("gen_ai.output.messages", str_val(b1_out_row3_malformed)),
            alt_obj(None, Some(str_val(b2_out_row3_unknown))),
        ],
        // Row 4: native Variant arrays on both candidate paths.
        vec![
            kv(
                "gen_ai.input.messages",
                arr_val(vec![native_msg("user", "b1-native-in")]),
            ),
            kv(
                "gen_ai.output.messages",
                arr_val(vec![native_msg("assistant", "b1-native-out")]),
            ),
            alt_obj(
                Some(arr_val(vec![native_msg("user", "b2-native-in")])),
                Some(arr_val(vec![native_msg("assistant", "b2-native-out")])),
            ),
        ],
        // Row 5: binding 1 Output MISSING while binding 2 Output IS present with 2 parts.
        vec![alt_obj(None, Some(str_val(b2_out_row5_two_parts)))],
        // Row 6: binding 2 Output MISSING while binding 1 Output IS present with 2 parts.
        vec![kv("gen_ai.output.messages", str_val(b1_out_row6_two_parts))],
    ];

    let batch = build_spans_batch(shape, &rows);
    let inp = "gen_ai.input.messages";
    let out = "gen_ai.output.messages";

    let expected_b1 = vec![
        (0, inp, Some("user"), "text", 0, 0, "b1-in-shared"),
        (0, out, Some("assistant"), "text", 0, 0, "b1-out-shared"),
        (1, inp, Some("user"), "text", 0, 0, "b1-in-shared"),
        (1, inp, Some("user"), "text", 1, 0, "b1-in-follow"),
        (1, out, Some("assistant"), "text", 0, 0, "b1-out-shared"),
        (
            1,
            out,
            Some("tool"),
            "tool_call_response",
            1,
            0,
            "b1toolsecret",
        ),
        (
            2,
            out,
            Some("tool"),
            "tool_call_response",
            0,
            0,
            "b1row2tool",
        ),
        (3, inp, Some("user"), "text", 0, 0, "b1onlywhenb2missing"),
        (4, inp, Some("user"), "text", 0, 0, "b1-native-in"),
        (4, out, Some("assistant"), "text", 0, 0, "b1-native-out"),
        (
            6,
            out,
            Some("assistant"),
            "text",
            0,
            0,
            "b1outwhenb2missing",
        ),
        (6, out, Some("assistant"), "text", 0, 1, "b1secondpart"),
    ];

    let expected_b2 = vec![
        (0, inp, Some("user"), "text", 0, 0, "b2-in-shared"),
        (0, out, Some("assistant"), "text", 0, 0, "b2-out-shared"),
        (1, inp, Some("user"), "text", 0, 0, "b2-in-shared"),
        (1, inp, Some("user"), "text", 1, 0, "b2-in-follow"),
        (1, out, Some("assistant"), "text", 0, 0, "b2-out-shared"),
        (
            1,
            out,
            Some("tool"),
            "tool_call_response",
            1,
            0,
            "b2nestedtool",
        ),
        (
            2,
            inp,
            Some("user"),
            "text",
            0,
            0,
            "B2-only-escaped\n\"ok\"",
        ),
        (
            2,
            out,
            Some("tool"),
            "tool_call_response",
            0,
            0,
            "b2row2nested",
        ),
        (4, inp, Some("user"), "text", 0, 0, "b2-native-in"),
        (4, out, Some("assistant"), "text", 0, 0, "b2-native-out"),
        (
            5,
            out,
            Some("assistant"),
            "text",
            0,
            0,
            "b2outwhenb1missing",
        ),
        (5, out, Some("assistant"), "text", 0, 1, "b2secondpart"),
    ];

    DualBindingFixture {
        batch,
        expected_b1,
        expected_b2,
    }
}

/// Assert `encoded` committed rows `row` and `child` sharing the exact `parent` node on
/// `logical_field` after reopening `raw` under `binding`.
///
/// # Panics
///
/// Panics if reopening fails, either row lacks an endpoint, or `parent(child) != Some(parent)`.
pub(super) fn assert_shared_parent_after_reopen(
    raw: &[u8],
    binding: &HistoryBinding,
    parent_row: usize,
    child_row: usize,
    logical_field: LogicalField,
) {
    let mut work = HistoryWork::observed(16 << 20);
    let reopened = ReopenedHistory::open(raw, binding, &mut work).expect("reopen for prefix check");
    let parent = reopened
        .endpoint(parent_row, logical_field)
        .expect("parent endpoint lookup")
        .expect("parent committed");
    let child = reopened
        .endpoint(child_row, logical_field)
        .expect("child endpoint lookup")
        .expect("child committed");
    assert_eq!(
        reopened.parent(child).expect("parent link"),
        Some(parent),
        "row {child_row} must extend row {parent_row} for {logical_field:?}"
    );
}
