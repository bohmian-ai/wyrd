//! OTLP trace protobuf decoder tests and shared wire/capacity assertions.

use super::*;
use crate::otlp_json::{
    resource_capacity as decoded_resource_capacity, scope_capacity as decoded_scope_capacity,
};
use crate::otlp_trace_json::trace_capacity as decoded_trace_capacity;
use bifrost_oracle::tables::signal::{PooledEntry, PooledValue};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, status};
use wyrd_tonic::prost::Message;

/// The trace preflight's plan alone, shaped like the metrics preflight.
fn trace_plan(bytes: &[u8], limits: OtlpWireLimits) -> Result<OtlpDecodePlan, IngestError> {
    preflight_trace_protobuf(bytes, limits).map(|(plan, _)| plan)
}

/// The logs preflight's plan alone, shaped like the metrics preflight.
fn logs_plan(bytes: &[u8], limits: OtlpWireLimits) -> Result<OtlpDecodePlan, IngestError> {
    crate::otlp_logs_decode::preflight_logs_protobuf(bytes, limits).map(|(plan, _)| plan)
}

/// Builds one attribute for rich OTLP decode fixtures.
pub(crate) fn attribute(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// Builds alternating array/key-value nesting with `leaf` at `depth == 1`.
pub(crate) fn alternating_value_with_leaf(depth: usize, leaf: &any_value::Value) -> AnyValue {
    if depth == 1 {
        return AnyValue {
            value: Some(leaf.clone()),
        };
    }
    let nested = alternating_value_with_leaf(depth - 1, leaf);
    let value = if depth.is_multiple_of(2) {
        any_value::Value::ArrayValue(ArrayValue {
            values: vec![nested],
        })
    } else {
        any_value::Value::KvlistValue(KeyValueList {
            values: vec![KeyValue {
                key: "nested".to_owned(),
                value: Some(nested),
            }],
        })
    };
    AnyValue { value: Some(value) }
}

/// Builds alternating array/key-value nesting with an integer leaf for trace tests.
fn alternating_value(depth: usize) -> AnyValue {
    alternating_value_with_leaf(depth, &any_value::Value::IntValue(1))
}

/// Asserts that a generated vector has no unused growth capacity.
///
/// # Panics
///
/// Panics when `capacity` differs from the populated length.
fn assert_fixed_vec<T>(values: &[T], capacity: usize) {
    assert_eq!(values.len(), capacity);
}

/// Asserts exact capacities throughout one recursive attribute value.
///
/// # Panics
///
/// Panics when any nested value retains spare capacity.
pub(crate) fn assert_fixed_any_value(value: &AnyValue) {
    match value.value.as_ref() {
        Some(any_value::Value::StringValue(value)) => {
            assert_eq!(value.len(), value.capacity());
        }
        Some(any_value::Value::BytesValue(value)) => {
            assert_fixed_vec(value, value.capacity());
        }
        Some(any_value::Value::ArrayValue(array)) => {
            assert_fixed_vec(&array.values, array.values.capacity());
            for value in &array.values {
                assert_fixed_any_value(value);
            }
        }
        Some(any_value::Value::KvlistValue(list)) => {
            assert_fixed_vec(&list.values, list.values.capacity());
            assert_fixed_attributes(&list.values);
        }
        _ => {}
    }
}

/// Asserts exact key, value, and collection capacities for attributes.
///
/// # Panics
///
/// Panics when a key or recursive value retains spare capacity.
pub(crate) fn assert_fixed_attributes(attributes: &[KeyValue]) {
    for attribute in attributes {
        assert_eq!(attribute.key.len(), attribute.key.capacity());
        if let Some(value) = &attribute.value {
            assert_fixed_any_value(value);
        }
    }
}

/// Asserts exact collection and string capacities for one resource.
///
/// # Panics
///
/// Panics when any attribute, entity reference, or key retains spare capacity.
pub(crate) fn assert_fixed_resource(resource: &Resource) {
    assert_fixed_vec(&resource.attributes, resource.attributes.capacity());
    assert_fixed_attributes(&resource.attributes);
    assert_fixed_vec(&resource.entity_refs, resource.entity_refs.capacity());
    for entity in &resource.entity_refs {
        assert_eq!(entity.schema_url.len(), entity.schema_url.capacity());
        assert_eq!(entity.r#type.len(), entity.r#type.capacity());
        assert_fixed_vec(&entity.id_keys, entity.id_keys.capacity());
        assert_fixed_vec(&entity.description_keys, entity.description_keys.capacity());
        for key in entity.id_keys.iter().chain(&entity.description_keys) {
            assert_eq!(key.len(), key.capacity());
        }
    }
}

/// Asserts exact string and attribute capacities for one instrumentation scope.
///
/// # Panics
///
/// Panics when `name`, `version`, or any attribute retains spare capacity.
pub(crate) fn assert_fixed_scope(scope: &InstrumentationScope) {
    assert_eq!(scope.name.len(), scope.name.capacity());
    assert_eq!(scope.version.len(), scope.version.capacity());
    assert_fixed_vec(&scope.attributes, scope.attributes.capacity());
    assert_fixed_attributes(&scope.attributes);
}

/// Asserts that every scalable collection in a decoded trace is full.
///
/// # Panics
///
/// Panics when any generated collection retains spare capacity.
fn assert_fixed_trace_capacity(request: &ExportTraceServiceRequest) {
    assert_fixed_vec(&request.resource_spans, request.resource_spans.capacity());
    for resource_spans in &request.resource_spans {
        assert_eq!(
            resource_spans.schema_url.len(),
            resource_spans.schema_url.capacity()
        );
        assert_fixed_vec(
            &resource_spans.scope_spans,
            resource_spans.scope_spans.capacity(),
        );
        if let Some(resource) = &resource_spans.resource {
            assert_fixed_resource(resource);
        }
        for scope_spans in &resource_spans.scope_spans {
            assert_eq!(
                scope_spans.schema_url.len(),
                scope_spans.schema_url.capacity()
            );
            assert_fixed_vec(&scope_spans.spans, scope_spans.spans.capacity());
            if let Some(scope) = &scope_spans.scope {
                assert_fixed_scope(scope);
            }
            for span in &scope_spans.spans {
                assert_fixed_vec(&span.trace_id, span.trace_id.capacity());
                assert_fixed_vec(&span.span_id, span.span_id.capacity());
                assert_fixed_vec(&span.parent_span_id, span.parent_span_id.capacity());
                assert_eq!(span.trace_state.len(), span.trace_state.capacity());
                assert_eq!(span.name.len(), span.name.capacity());
                assert_fixed_vec(&span.attributes, span.attributes.capacity());
                assert_fixed_attributes(&span.attributes);
                assert_fixed_vec(&span.events, span.events.capacity());
                for event in &span.events {
                    assert_eq!(event.name.len(), event.name.capacity());
                    assert_fixed_vec(&event.attributes, event.attributes.capacity());
                    assert_fixed_attributes(&event.attributes);
                }
                assert_fixed_vec(&span.links, span.links.capacity());
                for link in &span.links {
                    assert_fixed_vec(&link.trace_id, link.trace_id.capacity());
                    assert_fixed_vec(&link.span_id, link.span_id.capacity());
                    assert_eq!(link.trace_state.len(), link.trace_state.capacity());
                    assert_fixed_vec(&link.attributes, link.attributes.capacity());
                    assert_fixed_attributes(&link.attributes);
                }
                if let Some(status) = &span.status {
                    assert_eq!(status.message.len(), status.message.capacity());
                }
            }
        }
    }
}

/// Appends one canonical protobuf varint to a test wire buffer.
pub(crate) fn push_varint(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        bytes.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    bytes.push(value.to_le_bytes()[0]);
}

/// Appends one length-delimited message field to a test wire buffer.
///
/// # Panics
///
/// Panics on a platform whose `usize` cannot be represented by `u64`.
pub(crate) fn push_message_field(bytes: &mut Vec<u8>, tag: u32, message: &impl Message) {
    push_raw_message_field(bytes, tag, &message.encode_to_vec());
}

/// Appends an already encoded length-delimited message to a test wire.
///
/// # Panics
///
/// Panics on a platform whose `usize` cannot be represented by `u64`.
pub(crate) fn push_raw_message_field(bytes: &mut Vec<u8>, tag: u32, message: &[u8]) {
    push_varint(bytes, u64::from(tag) << 3 | 2);
    push_varint(
        bytes,
        u64::try_from(message.len()).expect("invariant: encoded length fits u64"),
    );
    bytes.extend_from_slice(message);
}

/// Varints read the value prost encodes and advance past it at the one-
/// and multi-byte boundaries, and truncation, an eleventh byte, and a
/// tenth-byte overflow stay malformed.
///
/// # Panics
/// Panics when a value, cursor, or refusal differs.
#[test]
fn varints_read_boundaries_and_refuse_malformed_input() {
    for value in [
        0,
        1,
        0x7f,
        0x80,
        0x3fff,
        0x4000,
        u64::from(u32::MAX),
        u64::MAX,
    ] {
        let mut bytes = Vec::new();
        push_varint(&mut bytes, value);
        bytes.push(0x2a);
        let mut fields = WireFields::new(&bytes);
        assert_eq!(fields.read_varint().expect("canonical varint"), value);
        assert_eq!(fields.cursor, bytes.len() - 1, "{value}");
    }
    let mut overflow = vec![0xff; 9];
    overflow.push(0x02);
    let mut eleven = vec![0x80; 10];
    eleven.push(0x00);
    for bytes in [&[][..], &[0x80][..], &overflow, &eleven] {
        assert!(WireFields::new(bytes).read_varint().is_err(), "{bytes:?}");
    }
}

/// Proves trace preflight derives typed capacity without decoding.
///
/// # Panics
///
/// Panics when the fixture cannot encode or the preflight rejects it.
#[test]
fn trace_preflight_counts_generated_capacity() {
    let request = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    name: "bounded".to_owned(),
                    ..Span::default()
                }],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    };
    let bytes = request.encode_to_vec();
    let (plan, _) = preflight_trace_protobuf(&bytes, bifrost_oracle::limits::OTLP_WIRE_LIMITS)
        .expect("valid trace wire preflight");
    assert_eq!(plan.wire_bytes, bytes.len());
    assert!(plan.decode_bytes >= size_of::<ExportTraceServiceRequest>());
    assert!(plan.decode_bytes <= plan.wire_bytes + 1024);
}

/// Proves malformed length-delimited fields fail before prost construction.
#[test]
fn trace_preflight_rejects_truncated_nested_message() {
    let error = preflight_trace_protobuf(
        &[0x0a, 0x04, 0x12],
        bifrost_oracle::limits::OTLP_WIRE_LIMITS,
    )
    .expect_err("truncated resource must fail");
    assert!(matches!(error, IngestError::Decode(_)));
}

/// Builds one trace export using every generated trace field.
fn rich_trace_request() -> ExportTraceServiceRequest {
    let nested = any_value::Value::KvlistValue(KeyValueList {
        values: vec![attribute(
            "array",
            any_value::Value::ArrayValue(ArrayValue {
                values: vec![
                    AnyValue {
                        value: Some(any_value::Value::StringValue("nested".to_owned())),
                    },
                    AnyValue {
                        value: Some(any_value::Value::BytesValue(vec![9, 8, 7])),
                    },
                    AnyValue {
                        value: Some(any_value::Value::BoolValue(true)),
                    },
                    AnyValue {
                        value: Some(any_value::Value::IntValue(-7)),
                    },
                    AnyValue {
                        value: Some(any_value::Value::DoubleValue(1.25)),
                    },
                ],
            }),
        )],
    });
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![attribute("resource", nested)],
                dropped_attributes_count: 2,
                entity_refs: vec![EntityRef {
                    schema_url: "https://entity/v1".to_owned(),
                    r#type: "service".to_owned(),
                    id_keys: vec!["service.name".to_owned()],
                    description_keys: vec!["service.version".to_owned()],
                }],
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "sdk".to_owned(),
                    version: "1.2.3".to_owned(),
                    attributes: vec![attribute(
                        "scope",
                        any_value::Value::StringValue("value".to_owned()),
                    )],
                    dropped_attributes_count: 3,
                }),
                spans: vec![Span {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    trace_state: "vendor=value".to_owned(),
                    parent_span_id: vec![3; 8],
                    flags: 0x301,
                    name: "operation".to_owned(),
                    kind: span::SpanKind::Server as i32,
                    start_time_unix_nano: 10,
                    end_time_unix_nano: 20,
                    attributes: vec![attribute(
                        "span",
                        any_value::Value::BytesValue(vec![4, 5, 6]),
                    )],
                    dropped_attributes_count: 4,
                    events: vec![span::Event {
                        time_unix_nano: 15,
                        name: "event".to_owned(),
                        attributes: vec![attribute("event", any_value::Value::IntValue(42))],
                        dropped_attributes_count: 5,
                    }],
                    dropped_events_count: 6,
                    links: vec![span::Link {
                        trace_id: vec![7; 16],
                        span_id: vec![8; 8],
                        trace_state: "link=value".to_owned(),
                        attributes: vec![attribute("link", any_value::Value::BoolValue(false))],
                        dropped_attributes_count: 7,
                        flags: 0x201,
                    }],
                    dropped_links_count: 8,
                    status: Some(Status {
                        message: "complete".to_owned(),
                        code: status::StatusCode::Ok as i32,
                    }),
                }],
                schema_url: "https://scope/v1".to_owned(),
            }],
            schema_url: "https://resource/v1".to_owned(),
        }],
    }
}

/// Proves the fixed constructor preserves rich generated trace semantics.
///
/// # Panics
///
/// Panics when the fixture fails to encode or decode identically.
#[test]
fn trace_fixed_decode_round_trips_all_generated_shapes() {
    let request = rich_trace_request();
    let mut bytes = request.encode_to_vec();
    bytes.extend_from_slice(&[0xa0, 0x06, 0x01]);
    bytes.extend_from_slice(&[0xab, 0x06, 0x08, 0x01, 0xac, 0x06]);
    let (plan, _) = preflight_trace_protobuf(&bytes, bifrost_oracle::limits::OTLP_WIRE_LIMITS)
        .expect("rich trace preflight must succeed");
    let decoded = decode_trace_protobuf(&bytes).expect("rich trace must decode");
    assert_eq!(decoded, request);
    assert_eq!(plan.decode_bytes, decoded_trace_capacity(&decoded));
    assert_fixed_trace_capacity(&decoded);
}

/// Proves every repeated trace container is allocated once at its wire count.
///
/// # Panics
///
/// Panics when the fixed constructor rejects the bounded multi-item fixture.
#[test]
fn trace_fixed_decode_has_no_spare_collection_capacity() {
    let request = ExportTraceServiceRequest {
        resource_spans: (0..3)
            .map(|resource| ResourceSpans {
                scope_spans: (0..2)
                    .map(|scope| ScopeSpans {
                        spans: (0..4)
                            .map(|span| Span {
                                trace_id: vec![resource; 16],
                                span_id: vec![scope; 8],
                                name: format!("span-{span}"),
                                attributes: vec![attribute(
                                    "index",
                                    any_value::Value::IntValue(span),
                                )],
                                ..Span::default()
                            })
                            .collect(),
                        ..ScopeSpans::default()
                    })
                    .collect(),
                ..ResourceSpans::default()
            })
            .collect(),
    };
    let decoded = decode_trace_protobuf(&request.encode_to_vec())
        .expect("bounded multi-item trace must decode");
    assert_eq!(decoded, request);
    assert_fixed_trace_capacity(&decoded);
}

/// Proves split singular messages merge exactly like generated prost decode.
///
/// # Panics
///
/// Panics when a split resource, scope, status, or recursive value differs
/// from prost or leaves spare collection capacity.
#[test]
fn trace_fixed_decode_merges_split_singular_messages() {
    let mut resource_wire = Vec::new();
    push_message_field(
        &mut resource_wire,
        1,
        &Resource {
            attributes: vec![attribute("first", any_value::Value::IntValue(1))],
            dropped_attributes_count: 1,
            ..Resource::default()
        },
    );
    push_message_field(
        &mut resource_wire,
        1,
        &Resource {
            attributes: vec![attribute("second", any_value::Value::IntValue(2))],
            dropped_attributes_count: 2,
            ..Resource::default()
        },
    );
    let expected_resource =
        ResourceSpans::decode(resource_wire.as_slice()).expect("prost must decode split resource");
    let decoded_resource =
        decode_resource_spans(&resource_wire).expect("fixed decoder must merge resource");
    assert_eq!(decoded_resource, expected_resource);
    let resource = decoded_resource.resource.expect("merged resource");
    assert_fixed_vec(&resource.attributes, resource.attributes.capacity());

    let mut scope_wire = Vec::new();
    push_message_field(
        &mut scope_wire,
        1,
        &InstrumentationScope {
            name: "first".to_owned(),
            attributes: vec![attribute("first", any_value::Value::BoolValue(true))],
            ..InstrumentationScope::default()
        },
    );
    push_message_field(
        &mut scope_wire,
        1,
        &InstrumentationScope {
            name: "retained".to_owned(),
            version: "second".to_owned(),
            attributes: vec![attribute("second", any_value::Value::BoolValue(false))],
            ..InstrumentationScope::default()
        },
    );
    let expected_scope =
        ScopeSpans::decode(scope_wire.as_slice()).expect("prost must decode split scope");
    let decoded_scope = decode_scope_spans(&scope_wire).expect("fixed decoder must merge scope");
    assert_eq!(decoded_scope, expected_scope);
    let scope = decoded_scope.scope.expect("merged scope");
    assert_fixed_vec(&scope.attributes, scope.attributes.capacity());

    let mut span_wire = Vec::new();
    push_message_field(
        &mut span_wire,
        15,
        &Status {
            message: "first".to_owned(),
            ..Status::default()
        },
    );
    push_message_field(
        &mut span_wire,
        15,
        &Status {
            message: "retained".to_owned(),
            code: status::StatusCode::Error as i32,
        },
    );
    let expected_span = Span::decode(span_wire.as_slice()).expect("prost must decode status");
    let decoded_span = decode_span(&span_wire).expect("fixed decoder must merge status");
    assert_eq!(decoded_span, expected_span);
    let status = decoded_span.status.expect("merged status");
    assert_eq!(status.message.len(), status.message.capacity());

    let mut key_value_wire = Vec::new();
    push_message_field(
        &mut key_value_wire,
        2,
        &AnyValue {
            value: Some(any_value::Value::ArrayValue(ArrayValue {
                values: vec![AnyValue {
                    value: Some(any_value::Value::IntValue(1)),
                }],
            })),
        },
    );
    push_message_field(
        &mut key_value_wire,
        2,
        &AnyValue {
            value: Some(any_value::Value::ArrayValue(ArrayValue {
                values: vec![AnyValue {
                    value: Some(any_value::Value::IntValue(2)),
                }],
            })),
        },
    );
    let expected_key =
        KeyValue::decode(key_value_wire.as_slice()).expect("prost must merge any value");
    let decoded_key =
        decode_key_value(&key_value_wire).expect("fixed decoder must merge any value");
    assert_eq!(decoded_key, expected_key);
    assert_fixed_any_value(decoded_key.value.as_ref().expect("merged any value"));

    let mut string_value_wire = Vec::new();
    push_raw_message_field(&mut string_value_wire, 1, b"discarded string");
    push_raw_message_field(&mut string_value_wire, 1, b"retained string");
    let mut string_attribute_wire = Vec::new();
    push_raw_message_field(&mut string_attribute_wire, 1, b"discarded key");
    push_raw_message_field(&mut string_attribute_wire, 1, b"string key");
    push_raw_message_field(&mut string_attribute_wire, 2, &string_value_wire);

    let mut bytes_value_wire = Vec::new();
    push_raw_message_field(&mut bytes_value_wire, 7, &[1; 17]);
    push_raw_message_field(&mut bytes_value_wire, 7, &[2; 3]);
    let mut bytes_attribute_wire = Vec::new();
    push_raw_message_field(&mut bytes_attribute_wire, 1, b"bytes key");
    push_raw_message_field(&mut bytes_attribute_wire, 2, &bytes_value_wire);

    let mut scalar_value_wire = Vec::new();
    push_varint(&mut scalar_value_wire, 3 << 3);
    push_varint(&mut scalar_value_wire, 7);
    push_varint(&mut scalar_value_wire, 3 << 3);
    push_varint(&mut scalar_value_wire, 9);
    let mut scalar_attribute_wire = Vec::new();
    push_raw_message_field(&mut scalar_attribute_wire, 1, b"scalar key");
    push_raw_message_field(&mut scalar_attribute_wire, 2, &scalar_value_wire);

    let mut third_resource_wire = Vec::new();
    push_raw_message_field(&mut third_resource_wire, 1, &key_value_wire);
    push_raw_message_field(&mut third_resource_wire, 1, &string_attribute_wire);
    push_raw_message_field(&mut third_resource_wire, 1, &bytes_attribute_wire);
    push_raw_message_field(&mut third_resource_wire, 1, &scalar_attribute_wire);
    push_raw_message_field(&mut resource_wire, 1, &third_resource_wire);

    push_raw_message_field(&mut span_wire, 1, &[1; 16]);
    push_raw_message_field(&mut span_wire, 1, &[2; 16]);
    push_raw_message_field(&mut span_wire, 5, b"discarded span");
    push_raw_message_field(&mut span_wire, 5, b"retained span");
    push_varint(&mut span_wire, 6 << 3);
    push_varint(&mut span_wire, 1);
    push_varint(&mut span_wire, 6 << 3);
    push_varint(&mut span_wire, 2);
    push_raw_message_field(&mut scope_wire, 2, &span_wire);
    push_raw_message_field(&mut resource_wire, 2, &scope_wire);
    push_raw_message_field(&mut resource_wire, 3, b"discarded schema");
    push_raw_message_field(&mut resource_wire, 3, b"retained schema");

    let mut request_wire = Vec::new();
    push_raw_message_field(&mut request_wire, 1, &resource_wire);
    let expected_request = ExportTraceServiceRequest::decode(request_wire.as_slice())
        .expect("prost must decode the complete split fixture");
    let (plan, _) =
        preflight_trace_protobuf(&request_wire, bifrost_oracle::limits::OTLP_WIRE_LIMITS)
            .expect("split fixture preflight must succeed");
    let decoded_request =
        decode_trace_protobuf(&request_wire).expect("fixed decoder must decode split fixture");
    assert_eq!(decoded_request, expected_request);
    assert_eq!(plan.decode_bytes, decoded_trace_capacity(&decoded_request));
    assert_fixed_trace_capacity(&decoded_request);
}

/// Repeated singular strings keep the last value as prost does, and a
/// singular string or message field sent with a non-length-delimited
/// wire type is refused.
///
/// # Panics
///
/// Panics when a duplicate decodes differently from prost or a wrong wire
/// type decodes.
#[test]
fn trace_fixed_decode_keeps_last_strings_and_refuses_wrong_wire_types() {
    let mut span_wire = Span {
        name: "first".to_owned(),
        ..Span::default()
    }
    .encode_to_vec();
    span_wire.extend(
        Span {
            name: "retained".to_owned(),
            trace_state: "state".to_owned(),
            ..Span::default()
        }
        .encode_to_vec(),
    );
    let decoded = decode_span(&span_wire).expect("duplicate span strings must decode");
    assert_eq!(
        decoded,
        Span::decode(span_wire.as_slice()).expect("prost must decode duplicates")
    );
    assert_eq!(decoded.name, "retained");

    for tag in [5_u64, 15] {
        let mut wire = Vec::new();
        push_varint(&mut wire, tag << 3);
        push_varint(&mut wire, 1);
        assert!(
            decode_span(&wire).is_err(),
            "span tag {tag} varint must be refused"
        );
    }
    let mut key_value_wire = Vec::new();
    push_varint(&mut key_value_wire, 2 << 3);
    push_varint(&mut key_value_wire, 1);
    assert!(decode_key_value(&key_value_wire).is_err());
    let mut resource_wire = Vec::new();
    push_varint(&mut resource_wire, 1 << 3);
    push_varint(&mut resource_wire, 1);
    assert!(decode_resource_spans(&resource_wire).is_err());
}

/// Proves unknown groups are bounded by the fixed scanner depth.
#[test]
fn trace_preflight_rejects_excess_unknown_group_depth() {
    let mut bytes = Vec::new();
    for tag in 100_u32..109 {
        push_varint(&mut bytes, u64::from(tag) << 3 | 3);
    }
    for tag in (100_u32..109).rev() {
        push_varint(&mut bytes, u64::from(tag) << 3 | 4);
    }
    let error = preflight_trace_protobuf(&bytes, bifrost_oracle::limits::OTLP_WIRE_LIMITS)
        .expect_err("excess group depth must fail");
    assert!(matches!(error, IngestError::Decode(_)));
}

/// Proves alternating arrays and key/value lists honor the same depth ceiling.
#[test]
fn trace_preflight_enforces_alternating_value_depth() {
    for (depth, accepted) in [(8, true), (9, false)] {
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "root".to_owned(),
                        value: Some(alternating_value(depth)),
                    }],
                    ..Resource::default()
                }),
                ..ResourceSpans::default()
            }],
        };
        let result = preflight_trace_protobuf(
            &request.encode_to_vec(),
            bifrost_oracle::limits::OTLP_WIRE_LIMITS,
        );
        assert_eq!(result.is_ok(), accepted, "depth {depth}");
    }
}

/// One OTLP protobuf preflight under test.
type Preflight = fn(&[u8], OtlpWireLimits) -> Result<OtlpDecodePlan, IngestError>;

/// Wire limits whose derived expanded ceiling is 16 KiB.
fn small_limits() -> OtlpWireLimits {
    OtlpWireLimits {
        request_bytes: 4096,
        ..bifrost_oracle::limits::OTLP_WIRE_LIMITS
    }
}

/// Returns a resource carrying four 400-byte attribute keys, which every
/// projected row repeats.
fn wide_resource() -> Resource {
    Resource {
        attributes: (0..4)
            .map(|index| KeyValue {
                key: format!("{index}").repeat(400),
                value: None,
            })
            .collect(),
        ..Resource::default()
    }
}

/// Encodes one export per signal whose resource is repeated by `rows` rows.
fn fan_out_requests(rows: usize) -> [(Preflight, Vec<u8>); 3] {
    use wyrd_tonic::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use wyrd_tonic::otlp::logs_service::ExportLogsServiceRequest;
    use wyrd_tonic::otlp::metrics::v1::{
        Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
    };
    use wyrd_tonic::otlp::metrics_service::ExportMetricsServiceRequest;

    let traces = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(wide_resource()),
            scope_spans: vec![ScopeSpans {
                spans: vec![Span::default(); rows],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    };
    let logs = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(wide_resource()),
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord::default(); rows],
                ..ScopeLogs::default()
            }],
            ..ResourceLogs::default()
        }],
    };
    let metrics = ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(wide_resource()),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "m".to_owned(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint::default(); rows],
                    })),
                    ..Metric::default()
                }],
                ..ScopeMetrics::default()
            }],
            ..ResourceMetrics::default()
        }],
    };
    [
        (trace_plan as Preflight, traces.encode_to_vec()),
        (logs_plan, logs.encode_to_vec()),
        (
            crate::otlp_metrics_decode::preflight_metrics_protobuf,
            metrics.encode_to_vec(),
        ),
    ]
}

/// Proves a small request whose empty nested messages expand past four
/// times the wire ceiling in generated backing is refused as too large.
///
/// # Panics
///
/// Panics when the fixture exceeds the wire ceiling or the preflight
/// accepts it.
#[test]
fn protobuf_preflight_refuses_typed_backing_above_expanded_ceiling() {
    use wyrd_tonic::otlp::logs::v1::ResourceLogs;
    use wyrd_tonic::otlp::logs_service::ExportLogsServiceRequest;
    use wyrd_tonic::otlp::metrics::v1::ResourceMetrics;
    use wyrd_tonic::otlp::metrics_service::ExportMetricsServiceRequest;

    let limits = small_limits();
    let groups = 2000;
    let requests: [(Preflight, Vec<u8>, usize); 3] = [
        (
            trace_plan,
            ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans::default(); groups],
            }
            .encode_to_vec(),
            size_of::<ResourceSpans>(),
        ),
        (
            logs_plan,
            ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs::default(); groups],
            }
            .encode_to_vec(),
            size_of::<ResourceLogs>(),
        ),
        (
            crate::otlp_metrics_decode::preflight_metrics_protobuf,
            ExportMetricsServiceRequest {
                resource_metrics: vec![ResourceMetrics::default(); groups],
            }
            .encode_to_vec(),
            size_of::<ResourceMetrics>(),
        ),
    ];
    for (preflight, bytes, layout) in requests {
        assert!(bytes.len() <= limits.request_bytes);
        assert!(groups * layout > limits.expanded_bytes());
        assert!(matches!(
            preflight(&bytes, limits),
            Err(IngestError::PayloadTooLarge { .. })
        ));
        assert!(preflight(&bytes[..2 * 16], limits).is_ok());
    }
}

/// Proves repeated resource attributes are charged once per projected row:
/// one row fits the expanded ceiling, while four rows cross it on
/// projected output alone even though generated backing still fits.
///
/// # Panics
///
/// Panics when the fixture exceeds the wire ceiling, the one-row request
/// is refused, or the four-row request is accepted.
#[test]
fn protobuf_preflight_refuses_projected_fan_out_above_expanded_ceiling() {
    let limits = small_limits();
    let generous = OtlpWireLimits {
        request_bytes: 1 << 20,
        ..limits
    };
    for ((preflight, one_row), (_, four_rows)) in
        fan_out_requests(1).into_iter().zip(fan_out_requests(4))
    {
        let plan = preflight(&one_row, limits).expect("one row fits");
        assert!(plan.projected_bytes <= limits.expanded_bytes());
        assert!(four_rows.len() <= limits.request_bytes);
        let unbounded = preflight(&four_rows, generous).expect("generous preflight");
        assert!(unbounded.decode_bytes <= limits.expanded_bytes());
        assert!(unbounded.projected_bytes > limits.expanded_bytes());
        assert!(matches!(
            preflight(&four_rows, limits),
            Err(IngestError::PayloadTooLarge { .. })
        ));
    }
}
/// Encodes one length-delimited protobuf field.
///
/// # Panics
///
/// Panics on a platform whose `usize` cannot be represented by `u64`.
pub(crate) fn field(tag: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    push_raw_message_field(&mut bytes, tag, body);
    bytes
}

/// Wraps one encoded span body in a one-span trace export.
fn export_of_span(span: &[u8]) -> Vec<u8> {
    field(1, &field(2, &field(2, span)))
}

/// Builds spans covering nesting, duplicate keys, empty values, a Card
/// reference, and a span projection rejects.
fn edge_trace_request() -> ExportTraceServiceRequest {
    let card = "0190f7a4-1c2b-7d3e-8f40-123456789abc";
    let good = Span {
        trace_id: vec![1; 16],
        span_id: vec![2; 8],
        name: "edge".to_owned(),
        attributes: vec![
            attribute("dup", any_value::Value::IntValue(1)),
            KeyValue {
                key: "absent".to_owned(),
                value: None,
            },
            KeyValue {
                key: "unset".to_owned(),
                value: Some(AnyValue { value: None }),
            },
            KeyValue {
                key: "deep".to_owned(),
                value: Some(alternating_value(7)),
            },
            attribute(
                "wyrd.card.uid",
                any_value::Value::StringValue(card.to_owned()),
            ),
            attribute("dup", any_value::Value::StringValue("last".to_owned())),
        ],
        events: vec![span::Event {
            name: "exception".to_owned(),
            attributes: vec![
                attribute(
                    "exception.type",
                    any_value::Value::StringValue("Boom".to_owned()),
                ),
                KeyValue {
                    key: "nested".to_owned(),
                    value: Some(alternating_value(5)),
                },
            ],
            ..span::Event::default()
        }],
        ..Span::default()
    };
    let rejected = Span {
        trace_id: vec![0; 3],
        ..good.clone()
    };
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![good.clone(), rejected, good],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
}

/// Computes the heap one borrowed trace input holds, owned resources and
/// scopes included.
fn borrowed_trace_capacity(input: &TraceInput<'_>) -> usize {
    use bifrost_oracle::tables::traces::input::{EventInput, LinkInput};
    input.resources.capacity() * size_of::<ResourceInput<'_>>()
        + input
            .resources
            .iter()
            .filter_map(|group| group.resource.as_deref())
            .map(decoded_resource_capacity)
            .sum::<usize>()
        + input.scopes.capacity() * size_of::<ScopeInput<'_>>()
        + input
            .scopes
            .iter()
            .filter_map(|group| group.scope.as_deref())
            .map(decoded_scope_capacity)
            .sum::<usize>()
        + input.spans.capacity() * size_of::<SpanInput<'_>>()
        + input.events.capacity() * size_of::<EventInput<'_>>()
        + input.links.capacity() * size_of::<LinkInput<'_>>()
        + input.pool.entries.capacity() * size_of::<PooledEntry<'_>>()
        + input.pool.values.capacity() * size_of::<PooledValue<'_>>()
}

/// Builds the shapes generated decode stores most compactly: empty
/// attributes and nested one-item arrays.
fn compact_trace_request() -> ExportTraceServiceRequest {
    let nested = AnyValue {
        value: Some(any_value::Value::ArrayValue(ArrayValue {
            values: vec![AnyValue {
                value: Some(any_value::Value::ArrayValue(ArrayValue {
                    values: vec![AnyValue::default()],
                })),
            }],
        })),
    };
    let mut attributes = vec![KeyValue::default(); 64];
    attributes.push(KeyValue {
        key: String::new(),
        value: Some(AnyValue {
            value: Some(any_value::Value::ArrayValue(ArrayValue {
                values: vec![nested; 64],
            })),
        }),
    });
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue::default(); 8],
                ..Resource::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![
                    Span {
                        attributes,
                        events: vec![span::Event::default(); 8],
                        links: vec![span::Link::default(); 8],
                        ..Span::default()
                    };
                    4
                ],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
}

/// Proves a borrowed decode projects and attributes exactly like the
/// generated decode of the same wire.
///
/// # Panics
///
/// Panics when a fixture falls back or either projection differs.
#[test]
fn borrowed_trace_decode_projects_like_generated_decode() {
    use bifrost_oracle::gate::attribution::span_card_uids;
    use bifrost_oracle::tables::traces::project_trace_input;
    let mut rich = rich_trace_request().encode_to_vec();
    rich.extend_from_slice(&[0xa0, 0x06, 0x01]);
    rich.extend_from_slice(&[0xab, 0x06, 0x08, 0x01, 0xac, 0x06]);
    let many = ExportTraceServiceRequest {
        resource_spans: (0..3)
            .map(|resource| ResourceSpans {
                scope_spans: (0..2)
                    .map(|scope| ScopeSpans {
                        spans: (0..4)
                            .map(|span| Span {
                                trace_id: vec![resource + 1; 16],
                                span_id: vec![scope + 1; 8],
                                name: format!("span-{span}"),
                                attributes: vec![attribute(
                                    "index",
                                    any_value::Value::IntValue(span),
                                )],
                                ..Span::default()
                            })
                            .collect(),
                        ..ScopeSpans::default()
                    })
                    .collect(),
                ..ResourceSpans::default()
            })
            .collect(),
    };
    for bytes in [
        rich,
        many.encode_to_vec(),
        edge_trace_request().encode_to_vec(),
        compact_trace_request().encode_to_vec(),
        Vec::new(),
    ] {
        let generated = decode_trace_protobuf(&bytes).expect("fixture decodes");
        let generated_input = TraceInput::from_generated(&generated.resource_spans);
        let (plan, counts) =
            preflight_trace_protobuf(&bytes, bifrost_oracle::limits::OTLP_WIRE_LIMITS)
                .expect("fixture preflights");
        let borrowed = decode_trace_input(&bytes, counts).expect("fixture borrows");
        assert!(
            borrowed_trace_capacity(&borrowed) <= plan.reservation_bytes(),
            "a borrowed decode must fit the generated reservation"
        );
        let (expected, expected_outcome) =
            project_trace_input(&generated_input, None, usize::MAX).expect("generated projects");
        let (batch, outcome) =
            project_trace_input(&borrowed, None, usize::MAX).expect("borrowed projects");
        assert_eq!(batch, expected);
        assert_eq!(outcome.accepted_spans, expected_outcome.accepted_spans);
        assert_eq!(outcome.rejected_spans, expected_outcome.rejected_spans);
        assert_eq!(
            outcome.rejection_message,
            expected_outcome.rejection_message
        );
        assert_eq!(span_card_uids(&borrowed), span_card_uids(&generated_input));
    }
}

/// Proves wire that protobuf must merge, or that the generated decoder
/// refuses, is left to the generated decoder.
///
/// # Panics
///
/// Panics when the borrowed decoder accepts a merge or refused encoding.
#[test]
fn borrowed_trace_decode_defers_merges_and_refusals() {
    let span = Span {
        trace_id: vec![1; 16],
        span_id: vec![2; 8],
        name: "merge".to_owned(),
        ..Span::default()
    }
    .encode_to_vec();
    let with = |extra: &[u8]| export_of_span(&[span.as_slice(), extra].concat());
    let text = |value: &str| {
        AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }
        .encode_to_vec()
    };
    let statuses = [
        field(
            15,
            &Status {
                message: "a".to_owned(),
                code: 0,
            }
            .encode_to_vec(),
        ),
        field(
            15,
            &Status {
                message: String::new(),
                code: 2,
            }
            .encode_to_vec(),
        ),
    ]
    .concat();
    let two_values = field(
        9,
        &[field(1, b"key"), field(2, &text("a")), field(2, &text("b"))].concat(),
    );
    let two_oneofs = field(
        9,
        &[
            field(1, b"key"),
            field(2, &[text("a"), vec![0x18, 0x03]].concat()),
        ]
        .concat(),
    );
    let resource = Resource::default().encode_to_vec();
    let two_resources = field(
        1,
        &[
            field(1, &resource),
            field(1, &resource),
            field(2, &field(2, &span)),
        ]
        .concat(),
    );
    let two_scopes = field(
        1,
        &field(
            2,
            &[
                field(1, &InstrumentationScope::default().encode_to_vec()),
                field(1, &InstrumentationScope::default().encode_to_vec()),
                field(2, &span),
            ]
            .concat(),
        ),
    );
    for bytes in [
        with(&statuses),
        with(&two_values),
        with(&two_oneofs),
        two_resources,
        two_scopes,
    ] {
        decode_trace_protobuf(&bytes).expect("merge fixture decodes");
        assert!(decode_trace_input(&bytes, TracePoolCounts::default()).is_none());
    }
    let invalid_name = with(&field(5, &[0xff]));
    assert!(decode_trace_protobuf(&invalid_name).is_err());
    assert!(decode_trace_input(&invalid_name, TracePoolCounts::default()).is_none());
}
