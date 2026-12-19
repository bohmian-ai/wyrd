//! Canonical trace-signal table definitions and their table-owned projection.

pub mod input;
pub mod projection;
pub mod spans;

pub use input::TraceInput;
pub use projection::{
    SpanOutputWidths, canonical_span_schema, project_resource_spans, project_trace_input,
};
pub use spans::SpansTable;

#[cfg(test)]
mod tests {
    use arrow::array::{
        Array, BooleanArray, FixedSizeBinaryArray, Int32Array, Int64Array, ListArray, StringArray,
        StructArray, TimestampNanosecondArray,
    };
    use arrow::record_batch::RecordBatch;
    use serde_json::json;
    use std::sync::Arc;
    use wyrd_queue::variant::variant_cell_to_json;
    use wyrd_tonic::otlp::common::v1::any_value::Value;
    use wyrd_tonic::otlp::common::v1::{
        AnyValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList,
    };
    use wyrd_tonic::otlp::resource::v1::Resource;
    use wyrd_tonic::otlp::trace::v1::span::Event;
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, span};

    use super::spans::SPAN_FIELDS;
    use super::{canonical_span_schema, project_resource_spans};
    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::tables::signal::{validate_canonical_user_batch, without_correlation_columns};

    /// Build one attribute entry with the supplied protocol value.
    fn attribute(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    /// The span attributes exercised by the maximal fixture.
    ///
    /// Deliberately mixes a byte-bearing value, a nested key-value list, a
    /// signed integer, and the pinned `GenAI` promotion sources so the canonical
    /// payload proves it retains every `AnyValue` form.
    fn maximal_span_attributes() -> Vec<KeyValue> {
        vec![
            attribute("payload.bytes", Value::BytesValue(vec![0x00, 0xff, 0x7f])),
            attribute(
                "payload.nested",
                Value::KvlistValue(KeyValueList {
                    values: vec![attribute("inner", Value::DoubleValue(1.5))],
                }),
            ),
            attribute(
                "gen_ai.operation.name",
                Value::StringValue("chat".to_owned()),
            ),
            attribute(
                "gen_ai.provider.name",
                Value::StringValue("anthropic".to_owned()),
            ),
            attribute(
                "gen_ai.request.model",
                Value::StringValue("claude".to_owned()),
            ),
            attribute(
                "gen_ai.conversation.id",
                Value::StringValue("conversation-1".to_owned()),
            ),
            attribute("gen_ai.usage.input_tokens", Value::IntValue(1_024)),
            attribute("gen_ai.usage.output_tokens", Value::IntValue(-1)),
            attribute("http.request.method", Value::StringValue("POST".to_owned())),
            attribute("http.route", Value::StringValue("/chat".to_owned())),
            attribute("http.response.status_code", Value::IntValue(502)),
            attribute(
                "url.full",
                Value::StringValue("https://api/chat".to_owned()),
            ),
            attribute("url.path", Value::StringValue("/chat".to_owned())),
            attribute("url.query", Value::StringValue("q=1".to_owned())),
        ]
    }

    /// The span event whose `exception.*` attributes the span promotes.
    ///
    /// Its stack trace is deliberately not a string, so the promotion is null.
    fn exception_event() -> Event {
        Event {
            time_unix_nano: 1_700_000_000_000_000_300,
            name: "exception".to_owned(),
            attributes: vec![
                attribute(
                    "exception.type",
                    Value::StringValue("TimeoutError".to_owned()),
                ),
                attribute(
                    "exception.message",
                    Value::StringValue("upstream timed out".to_owned()),
                ),
                attribute("exception.stacktrace", Value::IntValue(3)),
            ],
            dropped_attributes_count: 0,
        }
    }

    /// Build the maximal supported resource-span fixture.
    fn maximal_resource_spans(attributes: Vec<KeyValue>) -> Vec<ResourceSpans> {
        vec![ResourceSpans {
            resource: Some(maximal_resource()),
            schema_url: "https://schemas/resource/1".to_owned(),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "wyrd.tracer".to_owned(),
                    version: "1.2.3".to_owned(),
                    attributes: vec![attribute("scope.kind", Value::BoolValue(true))],
                    dropped_attributes_count: 5,
                }),
                schema_url: "https://schemas/scope/1".to_owned(),
                spans: vec![maximal_span(attributes)],
            }],
        }]
    }

    /// Build the maximal resource: every promoted semantic attribute, a
    /// dropped-attribute count, and two entity references.
    fn maximal_resource() -> Resource {
        Resource {
            attributes: vec![
                attribute("service.name", Value::StringValue("checkout".to_owned())),
                attribute("host.id", Value::IntValue(7)),
                attribute("service.version", Value::StringValue("1.4.0".to_owned())),
                attribute(
                    "deployment.environment",
                    Value::StringValue("legacy".to_owned()),
                ),
                attribute(
                    "deployment.environment.name",
                    Value::StringValue("prod".to_owned()),
                ),
                attribute("service.namespace", Value::StringValue("shop".to_owned())),
                attribute(
                    "service.instance.id",
                    Value::StringValue("pod-7".to_owned()),
                ),
                attribute("process.pid", Value::IntValue(4_242)),
                attribute(
                    "telemetry.sdk.name",
                    Value::StringValue("opentelemetry".to_owned()),
                ),
                attribute(
                    "telemetry.sdk.language",
                    Value::StringValue("rust".to_owned()),
                ),
                attribute(
                    "telemetry.sdk.version",
                    Value::StringValue("0.31.0".to_owned()),
                ),
            ],
            dropped_attributes_count: 3,
            entity_refs: vec![
                EntityRef {
                    schema_url: "https://schemas/entity/1".to_owned(),
                    r#type: "service".to_owned(),
                    id_keys: vec!["service.name".to_owned()],
                    description_keys: vec!["host.id".to_owned()],
                },
                EntityRef {
                    schema_url: String::new(),
                    r#type: "host".to_owned(),
                    id_keys: vec!["host.id".to_owned()],
                    description_keys: Vec::new(),
                },
            ],
        }
    }

    /// Build the maximal span carrying `attributes`, with every scalar field,
    /// three events including an exception, two links, and an error status.
    fn maximal_span(attributes: Vec<KeyValue>) -> Span {
        Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            trace_state: "vendor=value".to_owned(),
            parent_span_id: vec![3; 8],
            flags: 0x0000_0101,
            name: "POST /chat".to_owned(),
            kind: span::SpanKind::Server as i32,
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_000_000_000_500,
            attributes,
            dropped_attributes_count: 11,
            events: vec![
                span::Event {
                    time_unix_nano: 1_700_000_000_000_000_100,
                    name: "first".to_owned(),
                    attributes: vec![attribute("index", Value::IntValue(0))],
                    dropped_attributes_count: 1,
                },
                span::Event {
                    time_unix_nano: 1_700_000_000_000_000_200,
                    name: "second".to_owned(),
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                },
                exception_event(),
            ],
            dropped_events_count: 13,
            links: vec![
                span::Link {
                    trace_id: vec![4; 16],
                    span_id: vec![5; 8],
                    trace_state: "linked=1".to_owned(),
                    attributes: vec![attribute("rel", Value::StringValue("a".to_owned()))],
                    dropped_attributes_count: 2,
                    flags: 0x0000_0201,
                },
                span::Link {
                    trace_id: vec![6; 16],
                    span_id: vec![7; 8],
                    trace_state: String::new(),
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                    flags: 0,
                },
            ],
            dropped_links_count: 17,
            status: Some(Status {
                message: "upstream refused".to_owned(),
                code: 2,
            }),
        }
    }

    /// Read one named column, panicking with the column name when absent.
    fn column<'a>(batch: &'a RecordBatch, name: &str) -> &'a dyn Array {
        batch
            .column_by_name(name)
            .unwrap_or_else(|| panic!("canonical span batch has column {name}"))
            .as_ref()
    }

    /// Downcast one named column, panicking when its Arrow type differs.
    fn typed<'a, T: 'static>(batch: &'a RecordBatch, name: &str) -> &'a T {
        column(batch, name)
            .as_any()
            .downcast_ref::<T>()
            .unwrap_or_else(|| panic!("column {name} has the declared Arrow type"))
    }

    /// A maximal span projects into exactly one lossless, identity-mapped row.
    ///
    /// # Panics
    ///
    /// Panics when any canonical value, order, presence distinction, declared field id,
    /// or name-bound validation result differs.
    #[test]
    fn maximal_span_projection_is_lossless_and_identity_mapped() {
        let attributes = maximal_span_attributes();
        let request = maximal_resource_spans(attributes.clone());
        let (batch, outcome) =
            project_resource_spans(&request, None, usize::MAX).expect("maximal span projects");

        assert_eq!(outcome.accepted_spans, 1);
        assert_eq!(outcome.rejected_spans, 0);
        assert_eq!(outcome.rejection_message, None);
        assert_eq!(batch.num_rows(), 1);

        assert_span_scalars(&batch);
        assert_span_attributes(&batch);
        assert_span_dropped_counts(&batch);

        assert_span_children(&batch);
        assert_span_context_and_promotions(&batch);
        assert_semantic_promotions(&batch);
        assert_no_declared_field_ids(&batch);

        let card_uids = typed::<StringArray>(&batch, "subject_card_uid");
        let run_ids = typed::<StringArray>(&batch, "run_id");
        assert!(
            card_uids.is_null(0) && run_ids.is_null(0),
            "a span with no correlation attributes projects null correlation"
        );

        let ledger = without_correlation_columns(&batch)
            .expect("the appended correlation columns split off cleanly");
        let permuted = permute(&ledger);
        let revalidated =
            validate_canonical_user_batch(SPAN_FIELDS, &permuted).expect("names bind, not indexes");
        assert_eq!(revalidated.schema(), canonical_span_schema());
        assert_eq!(revalidated, ledger);
    }

    /// Assert the span's identity, timing, kind, and status scalars.
    ///
    /// # Panics
    ///
    /// Panics when an identifier, trace state, flag, name, kind, timestamp,
    /// duration, or status value differs from the source span.
    fn assert_span_scalars(batch: &RecordBatch) {
        assert_eq!(
            typed::<FixedSizeBinaryArray>(batch, "trace_id").value(0),
            &[1; 16]
        );
        assert_eq!(
            typed::<FixedSizeBinaryArray>(batch, "span_id").value(0),
            &[2; 8]
        );
        assert_eq!(
            typed::<FixedSizeBinaryArray>(batch, "parent_span_id").value(0),
            &[3; 8]
        );
        assert_eq!(
            typed::<StringArray>(batch, "trace_state").value(0),
            "vendor=value"
        );
        assert_eq!(typed::<Int64Array>(batch, "flags").value(0), 0x0000_0101);
        assert_eq!(typed::<StringArray>(batch, "name").value(0), "POST /chat");
        assert_eq!(
            typed::<Int32Array>(batch, "kind").value(0),
            span::SpanKind::Server as i32
        );
        assert_eq!(
            typed::<TimestampNanosecondArray>(batch, "start_time_unix_nano").value(0),
            1_700_000_000_000_000_000
        );
        assert_eq!(
            typed::<TimestampNanosecondArray>(batch, "end_time_unix_nano").value(0),
            1_700_000_000_000_000_500
        );
        assert_eq!(typed::<Int64Array>(batch, "duration_nano").value(0), 500);
        assert!(typed::<BooleanArray>(batch, "status_present").value(0));
        assert_eq!(typed::<Int32Array>(batch, "status_code").value(0), 2);
        assert_eq!(
            typed::<StringArray>(batch, "status_message").value(0),
            "upstream refused"
        );
    }

    /// Assert the span's dropped attribute, event, and link counts survive.
    ///
    /// # Panics
    ///
    /// Panics when any dropped count differs from the source span.
    fn assert_span_dropped_counts(batch: &RecordBatch) {
        assert_eq!(
            typed::<Int64Array>(batch, "dropped_attributes_count").value(0),
            11
        );
        assert_eq!(
            typed::<Int64Array>(batch, "dropped_events_count").value(0),
            13
        );
        assert_eq!(
            typed::<Int64Array>(batch, "dropped_links_count").value(0),
            17
        );
    }

    /// Assert no declared span field carries a Parquet field id; the
    /// registered table assigns them.
    ///
    /// # Panics
    ///
    /// Panics when a declared field is absent or carries a field id.
    fn assert_no_declared_field_ids(batch: &RecordBatch) {
        for declared in SPAN_FIELDS {
            let field = batch
                .schema()
                .field_with_name(declared.name)
                .expect("every declared field is present")
                .clone();
            assert_eq!(
                field.metadata().get(PARQUET_FIELD_ID),
                None,
                "{} declares no id; the registered table assigns it",
                declared.name
            );
        }
    }

    /// Assert the span attributes decode to every typed source value.
    ///
    /// # Panics
    ///
    /// Panics when a value changes type, an integer is not exact, or bytes do
    /// not round-trip.
    fn assert_span_attributes(batch: &RecordBatch) {
        assert_eq!(
            variant_cell_to_json(column(batch, "attributes"), 0).expect("attributes decode"),
            json!({
                "payload.bytes": "AP9/",
                "payload.nested": {"inner": 1.5},
                "gen_ai.operation.name": "chat",
                "gen_ai.provider.name": "anthropic",
                "gen_ai.request.model": "claude",
                "gen_ai.conversation.id": "conversation-1",
                "gen_ai.usage.input_tokens": 1_024,
                "gen_ai.usage.output_tokens": -1,
                "http.request.method": "POST",
                "http.route": "/chat",
                "http.response.status_code": 502,
                "url.full": "https://api/chat",
                "url.path": "/chat",
                "url.query": "q=1",
            })
        );
    }

    /// Assert the nested event and link collections survive intact.
    ///
    /// # Panics
    ///
    /// Panics when a nested event or link value, order, or present-but-empty
    /// payload differs.
    fn assert_span_children(batch: &RecordBatch) {
        let events = typed::<ListArray>(batch, "events").value(0);
        let events = events
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("events are structs");
        assert_eq!(events.len(), 3);
        let event_names = events
            .column_by_name("name")
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("event name column");
        assert_eq!(event_names.value(0), "first");
        assert_eq!(event_names.value(1), "second");
        let event_times = events
            .column_by_name("time_unix_nano")
            .and_then(|column| column.as_any().downcast_ref::<TimestampNanosecondArray>())
            .expect("event time column");
        assert_eq!(event_times.value(0), 1_700_000_000_000_000_100);
        assert_eq!(event_times.value(1), 1_700_000_000_000_000_200);
        let event_attributes = events
            .column_by_name("attributes")
            .expect("event attribute column");
        assert_eq!(
            variant_cell_to_json(event_attributes.as_ref(), 0).expect("event attributes decode"),
            json!({"index": 0})
        );
        assert_eq!(
            variant_cell_to_json(event_attributes.as_ref(), 1).expect("event attributes decode"),
            json!({}),
            "an empty event attribute collection stays present and empty"
        );

        let links = typed::<ListArray>(batch, "links").value(0);
        let links = links
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("links are structs");
        assert_eq!(links.len(), 2);
        let linked_traces = links
            .column_by_name("trace_id")
            .and_then(|column| column.as_any().downcast_ref::<FixedSizeBinaryArray>())
            .expect("link trace column");
        assert_eq!(linked_traces.value(0), &[4; 16]);
        assert_eq!(linked_traces.value(1), &[6; 16]);
        let link_flags = links
            .column_by_name("flags")
            .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
            .expect("link flag column");
        assert_eq!(link_flags.value(0), 0x0000_0201);
    }

    /// Assert resource, scope, and pinned promotion columns are exact.
    ///
    /// # Panics
    ///
    /// Panics when a presence bit, context scalar, entity reference, or
    /// promoted value differs.
    fn assert_span_context_and_promotions(batch: &RecordBatch) {
        assert!(typed::<BooleanArray>(batch, "resource_present").value(0));
        assert_eq!(
            typed::<Int64Array>(batch, "resource_dropped_attributes_count").value(0),
            3
        );
        assert_eq!(
            typed::<StringArray>(batch, "resource_schema_url").value(0),
            "https://schemas/resource/1"
        );
        let entity_refs = typed::<ListArray>(batch, "resource_entity_refs").value(0);
        let entity_refs = entity_refs
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("entity refs are structs");
        assert_eq!(entity_refs.len(), 2);
        let entity_types = entity_refs
            .column_by_name("type")
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .expect("entity type column");
        assert_eq!(entity_types.value(0), "service");
        assert_eq!(entity_types.value(1), "host");
        let description_keys = entity_refs
            .column_by_name("description_keys")
            .and_then(|column| column.as_any().downcast_ref::<ListArray>())
            .expect("entity description keys column");
        assert_eq!(description_keys.value(0).len(), 1);
        assert_eq!(
            description_keys.value(1).len(),
            0,
            "an empty key list stays present and empty"
        );
        assert_eq!(
            variant_cell_to_json(column(batch, "resource_attributes"), 0)
                .expect("resource attributes decode")["host.id"],
            json!(7)
        );
        assert!(typed::<BooleanArray>(batch, "scope_present").value(0));
        assert_eq!(
            typed::<StringArray>(batch, "scope_name").value(0),
            "wyrd.tracer"
        );
        assert_eq!(
            typed::<StringArray>(batch, "scope_version").value(0),
            "1.2.3"
        );
        assert_eq!(
            typed::<Int64Array>(batch, "scope_dropped_attributes_count").value(0),
            5
        );
        assert_eq!(
            typed::<StringArray>(batch, "scope_schema_url").value(0),
            "https://schemas/scope/1"
        );

        assert_eq!(
            typed::<StringArray>(batch, "service_name").value(0),
            "checkout"
        );
        assert_eq!(
            typed::<StringArray>(batch, "gen_ai_operation_name").value(0),
            "chat"
        );
        assert_eq!(
            typed::<StringArray>(batch, "gen_ai_provider_name").value(0),
            "anthropic"
        );
        assert_eq!(
            typed::<StringArray>(batch, "gen_ai_request_model").value(0),
            "claude"
        );
        assert_eq!(
            typed::<StringArray>(batch, "gen_ai_conversation_id").value(0),
            "conversation-1"
        );
        assert_eq!(
            typed::<Int64Array>(batch, "gen_ai_usage_input_tokens").value(0),
            1_024
        );
        assert_eq!(
            typed::<Int64Array>(batch, "gen_ai_usage_output_tokens").value(0),
            -1
        );
    }

    /// Assert the resource, HTTP, and exception semantic-convention columns.
    ///
    /// # Panics
    ///
    /// Panics when a promoted value differs or a wrongly typed source is not
    /// promoted to null.
    fn assert_semantic_promotions(batch: &RecordBatch) {
        for (name, expected) in [
            ("service_version", Some("1.4.0")),
            ("deployment_environment", Some("prod")),
            ("http_request_method", Some("POST")),
            ("http_route", Some("/chat")),
            ("url_full", Some("https://api/chat")),
            ("url_path", Some("/chat")),
            ("url_query", Some("q=1")),
            ("service_namespace", Some("shop")),
            ("service_instance_id", Some("pod-7")),
            ("telemetry_sdk_name", Some("opentelemetry")),
            ("telemetry_sdk_language", Some("rust")),
            ("telemetry_sdk_version", Some("0.31.0")),
            ("exception_type", Some("TimeoutError")),
            ("exception_message", Some("upstream timed out")),
            ("exception_stacktrace", None),
        ] {
            let values = typed::<StringArray>(batch, name);
            assert_eq!(
                values.is_valid(0).then(|| values.value(0)),
                expected,
                "{name} promotes its convention, or null for a wrongly typed source"
            );
        }
        assert_eq!(
            typed::<Int64Array>(batch, "http_response_status_code").value(0),
            502
        );
        assert_eq!(typed::<Int64Array>(batch, "process_pid").value(0), 4_242);
        assert!(
            typed::<BooleanArray>(batch, "is_exception").value(0),
            "an event named exception marks the span"
        );
    }

    /// Span exception strings come only from the last event named exactly
    /// `exception`, and any such event marks the span independent of status.
    ///
    /// # Panics
    ///
    /// Panics when a string is filled from an earlier exception event, when a
    /// span with an exception event is not marked, or when a span without one
    /// is.
    #[test]
    fn span_exception_strings_and_flag_follow_the_last_exception_event() {
        let mut request = maximal_resource_spans(Vec::new());
        let template = request[0].scope_spans[0].spans[0].clone();
        let event = |name: &str, attributes| Event {
            time_unix_nano: template.start_time_unix_nano,
            name: name.to_owned(),
            attributes,
            dropped_attributes_count: 0,
        };
        let text = |value: &str| Value::StringValue(value.to_owned());
        request[0].scope_spans[0].spans = vec![
            Span {
                events: vec![
                    exception_event(),
                    event(
                        "exception",
                        vec![attribute("exception.stacktrace", text("at main"))],
                    ),
                ],
                ..template.clone()
            },
            Span {
                span_id: vec![9; 8],
                events: vec![event(
                    "Exception",
                    vec![attribute("exception.type", text("E"))],
                )],
                ..template
            },
        ];
        let (batch, _) = project_resource_spans(&request, None, usize::MAX).expect("spans project");
        let text_at = |name: &str, row| {
            let values = typed::<StringArray>(&batch, name);
            values.is_valid(row).then(|| values.value(row).to_owned())
        };
        assert_eq!(text_at("exception_type", 0), None);
        assert_eq!(text_at("exception_message", 0), None);
        assert_eq!(
            text_at("exception_stacktrace", 0).as_deref(),
            Some("at main")
        );
        assert_eq!(
            text_at("exception_type", 1),
            None,
            "the name matches exactly"
        );
        let is_exception = typed::<BooleanArray>(&batch, "is_exception");
        assert!(is_exception.value(0));
        assert!(!is_exception.value(1));
    }

    /// Reverse a batch's column order without changing any value.
    fn permute(batch: &RecordBatch) -> RecordBatch {
        let schema = batch.schema();
        let mut fields: Vec<_> = schema.fields().iter().map(Arc::clone).collect();
        let mut columns: Vec<_> = batch.columns().to_vec();
        fields.reverse();
        columns.reverse();
        RecordBatch::try_new(Arc::new(arrow::datatypes::Schema::new(fields)), columns)
            .expect("a reversed batch still assembles")
    }

    /// Build one request whose spans differ only in their attribute collections.
    ///
    /// Every other span field is copied from the maximal fixture, so a test can
    /// vary correlation attributes alone and still exercise a complete span.
    fn spans_with_attribute_sets(sets: Vec<Vec<KeyValue>>) -> Vec<ResourceSpans> {
        let mut request = maximal_resource_spans(Vec::new());
        let template = request[0].scope_spans[0].spans[0].clone();
        request[0].scope_spans[0].spans = sets
            .into_iter()
            .enumerate()
            .map(|(index, attributes)| Span {
                span_id: vec![u8::try_from(index + 1).expect("fixture index is small"); 8],
                attributes,
                ..template.clone()
            })
            .collect();
        request
    }

    /// Optional Card correlation is read from the final record attribute only,
    /// authorized against the principal's signed scope, rejects exactly its own
    /// span, and never disturbs the lossless payload.
    ///
    /// # Panics
    ///
    /// Panics when a missing value is not null, a final duplicate does not win,
    /// a wrongly typed, malformed, out-of-scope, or reference-text value rejects more
    /// than its own span, an original attribute entry changes, or the outcome
    /// counts and first reason are not exact.
    #[test]
    fn optional_card_correlation_is_atomic_and_lossless() {
        use crate::tables::signal::correlation_fixture;
        const CARD: &str = correlation_fixture::IN_SCOPE;
        const RUN: &str = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11";

        let missing = maximal_span_attributes();
        let mut valid = maximal_span_attributes();
        valid.push(attribute(
            "wyrd.card_uid",
            Value::StringValue(CARD.to_owned()),
        ));
        valid.push(attribute("wyrd.run_id", Value::StringValue(RUN.to_owned())));
        let mut duplicate = maximal_span_attributes();
        duplicate.push(attribute(
            "wyrd.card_uid",
            Value::StringValue("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b99".to_owned()),
        ));
        duplicate.push(attribute(
            "wyrd.card_uid",
            Value::StringValue(CARD.to_owned()),
        ));
        let mut wrong_typed = maximal_span_attributes();
        wrong_typed.push(attribute("wyrd.run_id", Value::IntValue(7)));
        let mut malformed = maximal_span_attributes();
        malformed.push(attribute(
            "wyrd.card_uid",
            Value::StringValue("not-a-card-uid".to_owned()),
        ));
        let mut out_of_scope = maximal_span_attributes();
        out_of_scope.push(attribute(
            "wyrd.card_uid",
            Value::StringValue(correlation_fixture::OUT_OF_SCOPE.to_owned()),
        ));
        let mut reference_text = maximal_span_attributes();
        reference_text.push(attribute(
            "wyrd.card_uid",
            Value::StringValue(correlation_fixture::REFERENCE_TEXT.to_owned()),
        ));

        let request = spans_with_attribute_sets(vec![
            missing.clone(),
            valid.clone(),
            duplicate.clone(),
            wrong_typed,
            malformed,
            out_of_scope,
            reference_text,
        ]);
        let (batch, outcome) = project_resource_spans(
            &request,
            Some(correlation_fixture::scope().as_slice()),
            usize::MAX,
        )
        .expect("projection completes");

        assert_eq!(outcome.accepted_spans, 3);
        assert_eq!(
            outcome.rejected_spans, 4,
            "an out-of-scope UID and a Card reference each reject only their own span"
        );
        assert_eq!(
            outcome.rejection_message.as_deref(),
            Some("wyrd.run_id is not a valid run correlation"),
            "the first rejection in traversal order is reported"
        );
        assert_eq!(batch.num_rows(), 3, "only the two defective spans are lost");

        let card_uids = typed::<StringArray>(&batch, "subject_card_uid");
        assert!(
            card_uids.is_null(0),
            "a missing wyrd.card_uid projects null"
        );
        assert_eq!(card_uids.value(1), CARD);
        assert_eq!(
            card_uids.value(2),
            CARD,
            "the final duplicate is authoritative"
        );
        let run_ids = typed::<StringArray>(&batch, "run_id");
        assert!(run_ids.is_null(0), "a missing wyrd.run_id projects null");
        assert_eq!(run_ids.value(1), RUN);
        assert!(run_ids.is_null(2));

        correlation_fixture::assert_attribute_rows(&batch, &[&missing, &valid, &duplicate]);
    }

    /// A wrongly typed pinned `GenAI` attribute rejects its whole span.
    ///
    /// # Panics
    ///
    /// Panics when the span is accepted, when a partial row survives, or when
    /// the outcome does not report exactly one rejection.
    #[test]
    fn wrong_genai_promotion_type_rejects_the_complete_span() {
        let mut attributes = maximal_span_attributes();
        attributes.push(attribute(
            "gen_ai.usage.input_tokens",
            Value::StringValue("1024".to_owned()),
        ));
        let request = maximal_resource_spans(attributes);
        let (batch, outcome) =
            project_resource_spans(&request, None, usize::MAX).expect("projection completes");

        assert_eq!(outcome.accepted_spans, 0);
        assert_eq!(outcome.rejected_spans, 1);
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(
            outcome.rejection_message.as_deref(),
            Some("a promoted gen_ai attribute has the wrong type")
        );
    }

    /// A request of several resource and scope groups, absent envelopes,
    /// rejected siblings, childless spans, and repeated top-level and nested
    /// attribute keys projects to exactly the pinned canonical bytes.
    ///
    /// The pin is the batch's buffer-level logical identity, the digest Gate
    /// derives its batch id from, so any change to a value, an offset, a
    /// validity bitmap, or a null slot's bytes changes it.
    ///
    /// # Panics
    ///
    /// Panics when the outcome counts, the first rejection reason, or any
    /// canonical buffer byte differs from the pinned projection.
    #[test]
    fn multi_group_projection_matches_its_pinned_canonical_bytes() {
        let mut request = maximal_resource_spans(maximal_span_attributes());
        let template = request[0].scope_spans[0].spans[0].clone();
        let bare = Span {
            span_id: vec![9; 8],
            parent_span_id: Vec::new(),
            trace_state: String::new(),
            name: "bare".to_owned(),
            attributes: vec![
                attribute("k", Value::StringValue("v".to_owned())),
                attribute(
                    "nested",
                    Value::KvlistValue(KeyValueList {
                        values: vec![
                            attribute("b", Value::IntValue(1)),
                            attribute("a", Value::IntValue(2)),
                            attribute("b", Value::IntValue(3)),
                        ],
                    }),
                ),
                attribute("", Value::BoolValue(false)),
                attribute("k", Value::StringValue("final".to_owned())),
            ],
            events: Vec::new(),
            links: Vec::new(),
            status: None,
            ..template.clone()
        };
        let unnamed = Span {
            name: String::new(),
            ..template.clone()
        };
        request[0].scope_spans[0]
            .spans
            .extend([unnamed, bare.clone()]);
        request[0].scope_spans.push(ScopeSpans {
            scope: None,
            schema_url: String::new(),
            spans: vec![bare.clone()],
        });
        request.push(ResourceSpans {
            resource: None,
            schema_url: "https://schemas/resource/2".to_owned(),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "other".to_owned(),
                    version: String::new(),
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                }),
                schema_url: "https://schemas/scope/2".to_owned(),
                spans: vec![template, bare],
            }],
        });

        let (batch, outcome) =
            project_resource_spans(&request, None, usize::MAX).expect("request projects");

        assert_eq!((outcome.accepted_spans, outcome.rejected_spans), (5, 1));
        assert_eq!(
            outcome.rejection_message.as_deref(),
            Some("span name is empty or exceeds the accepted length")
        );
        let (digest, bytes) =
            crate::tables::identity::logical_data_identity(&batch).expect("identity");
        let hex = crate::tables::identity::hex_digest(&digest);
        assert_eq!(
            (hex.as_str(), bytes),
            ("3401fb61dd036cf7256fae99903a6d96", 5407)
        );
    }

    /// A span refused by its last link's Variant, after its own, its events',
    /// and its earlier links' attributes already encoded, leaves exactly the
    /// batch a request without it projects: no attribute, event, or link row
    /// of it survives, and the spans around it are unchanged.
    ///
    /// # Panics
    ///
    /// Panics when the refused span leaves any row behind or is not refused
    /// with the catalogued depth code.
    #[test]
    fn a_span_refused_by_its_last_link_variant_leaves_no_rows_behind() {
        use wyrd_spec::vala::api::VARIANT_MAX_DEPTH;
        use wyrd_tonic::otlp::common::v1::ArrayValue;
        use wyrd_tonic::otlp::trace::v1::span::Link;

        let mut deep = AnyValue {
            value: Some(Value::IntValue(1)),
        };
        for _ in 0..VARIANT_MAX_DEPTH {
            deep = AnyValue {
                value: Some(Value::ArrayValue(ArrayValue { values: vec![deep] })),
            };
        }
        let mut without = maximal_resource_spans(maximal_span_attributes());
        let template = without[0].scope_spans[0].spans[0].clone();
        assert!(
            !template.events.is_empty() && !template.links.is_empty(),
            "the refused span encodes events and links before its failing link"
        );
        let after = Span {
            span_id: vec![7; 8],
            ..template.clone()
        };
        let mut refused = Span {
            span_id: vec![8; 8],
            ..template.clone()
        };
        refused.links.push(Link {
            attributes: vec![KeyValue {
                key: "deep".to_owned(),
                value: Some(deep),
            }],
            ..template.links[0].clone()
        });
        without[0].scope_spans[0].spans = vec![template.clone(), after.clone()];
        let mut with = without.clone();
        with[0].scope_spans[0].spans = vec![template, refused, after];

        let (expected, _) =
            project_resource_spans(&without, None, usize::MAX).expect("request projects");
        let (batch, outcome) =
            project_resource_spans(&with, None, usize::MAX).expect("request projects");

        assert_eq!((outcome.accepted_spans, outcome.rejected_spans), (2, 1));
        assert!(
            outcome
                .rejection_message
                .as_deref()
                .is_some_and(|reason| reason.starts_with("WYRD_VALA_400_VARIANT_TOO_DEEP")),
            "{:?}",
            outcome.rejection_message
        );
        assert_eq!(batch, expected);
        assert_eq!(
            crate::tables::identity::logical_data_identity(&batch).expect("identity"),
            crate::tables::identity::logical_data_identity(&expected).expect("identity"),
        );
    }
}
