//! Request fixtures shared by the decoder tests and by the server's proof that
//! a borrowed decode projects like a generated one.
//!
//! The projection itself belongs to the crate that owns the tables, so the
//! entry points here decode each fixture both ways and hand the pair to the
//! caller to compare.

#[cfg(feature = "test-support")]
use std::mem::size_of;

use wyrd_tonic::otlp::common::v1::{
    AnyValue, ArrayValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList, any_value,
};
#[cfg(feature = "test-support")]
use wyrd_tonic::otlp::input::{PooledEntry, PooledValue, ResourceInput, ScopeInput};
use wyrd_tonic::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
#[cfg(feature = "test-support")]
use wyrd_tonic::otlp::logs_input::{LogInput, RecordInput};
use wyrd_tonic::otlp::logs_service::ExportLogsServiceRequest;
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, span, status};
use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
#[cfg(feature = "test-support")]
use wyrd_tonic::otlp::traces_input::{EventInput, LinkInput, SpanInput, TraceInput};
#[cfg(feature = "test-support")]
use wyrd_tonic::prost::Message;

#[cfg(feature = "test-support")]
use crate::otlp_decode::{
    DecodeBudget, decode_trace_input, decode_trace_protobuf, preflight_trace_protobuf,
};
#[cfg(feature = "test-support")]
use crate::otlp_json::{resource_capacity, scope_capacity};
#[cfg(feature = "test-support")]
use crate::otlp_logs_decode::{decode_log_input, decode_logs_protobuf, preflight_logs_protobuf};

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
pub(crate) fn alternating_value(depth: usize) -> AnyValue {
    alternating_value_with_leaf(depth, &any_value::Value::IntValue(1))
}

/// Builds one trace export using every generated trace field.
pub(crate) fn rich_trace_request() -> ExportTraceServiceRequest {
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

/// Builds one log export carrying every field, a nested body, and a
/// resource and scope with attributes and entity references.
pub(crate) fn rich_logs_request() -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![attribute(
                    "resource",
                    any_value::Value::StringValue("service".to_owned()),
                )],
                dropped_attributes_count: 1,
                entity_refs: vec![EntityRef {
                    schema_url: "entity/v1".to_owned(),
                    r#type: "service".to_owned(),
                    id_keys: vec!["service.name".to_owned()],
                    description_keys: vec!["service.version".to_owned()],
                }],
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "logger".to_owned(),
                    version: "1.0".to_owned(),
                    attributes: vec![attribute("scope", any_value::Value::BoolValue(true))],
                    dropped_attributes_count: 2,
                }),
                log_records: vec![LogRecord {
                    time_unix_nano: 10,
                    observed_time_unix_nano: 11,
                    severity_number: 17,
                    severity_text: "ERROR".to_owned(),
                    body: Some(AnyValue {
                        value: Some(any_value::Value::KvlistValue(KeyValueList {
                            values: vec![attribute(
                                "items",
                                any_value::Value::ArrayValue(ArrayValue {
                                    values: vec![AnyValue {
                                        value: Some(any_value::Value::BytesValue(vec![1, 2, 3])),
                                    }],
                                }),
                            )],
                        })),
                    }),
                    attributes: vec![attribute("attempt", any_value::Value::IntValue(3))],
                    dropped_attributes_count: 4,
                    flags: 0x101,
                    trace_id: vec![5; 16],
                    span_id: vec![6; 8],
                    event_name: "failure".to_owned(),
                }],
                schema_url: "scope/v1".to_owned(),
            }],
            schema_url: "resource/v1".to_owned(),
        }],
    }
}

/// Builds spans covering nesting, duplicate keys, empty values, a Card
/// reference, and a span projection rejects.
#[cfg(feature = "test-support")]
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

/// Builds the shapes generated decode stores most compactly: empty
/// attributes and nested one-item arrays.
#[cfg(feature = "test-support")]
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

/// Builds records covering every body form, duplicate keys, empty
/// values, a Card reference, and records projection rejects.
#[cfg(feature = "test-support")]
fn edge_logs_request() -> ExportLogsServiceRequest {
    let card = "0190f7a4-1c2b-7d3e-8f40-123456789abc";
    let body = |value: Option<any_value::Value>| Some(AnyValue { value });
    let good = LogRecord {
        body: body(Some(any_value::Value::StringValue("text".to_owned()))),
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
                "wyrd.card_uid",
                any_value::Value::StringValue(card.to_owned()),
            ),
            attribute(
                "exception.type",
                any_value::Value::StringValue("Boom".to_owned()),
            ),
            attribute("dup", any_value::Value::StringValue("last".to_owned())),
        ],
        ..LogRecord::default()
    };
    let forms = [
        None,
        body(None),
        Some(alternating_value(8)),
        body(Some(any_value::Value::DoubleValue(-0.0))),
        body(Some(any_value::Value::BytesValue(vec![0, 0xff]))),
        body(Some(any_value::Value::DoubleValue(f64::NAN))),
        body(Some(any_value::Value::StringValue("x".repeat(70_000)))),
    ];
    let mut records: Vec<LogRecord> = forms
        .into_iter()
        .map(|body| LogRecord {
            body,
            ..good.clone()
        })
        .collect();
    records.push(LogRecord {
        trace_id: vec![0; 3],
        ..good.clone()
    });
    records.push(good);
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: records,
                ..ScopeLogs::default()
            }],
            ..ResourceLogs::default()
        }],
    }
}

/// Computes the heap one borrowed trace input holds, owned resources and
/// scopes included.
#[cfg(feature = "test-support")]
fn borrowed_trace_capacity(input: &TraceInput<'_>) -> usize {
    input.resources.capacity() * size_of::<ResourceInput<'_>>()
        + input
            .resources
            .iter()
            .filter_map(|group| group.resource.as_deref())
            .map(resource_capacity)
            .sum::<usize>()
        + input.scopes.capacity() * size_of::<ScopeInput<'_>>()
        + input
            .scopes
            .iter()
            .filter_map(|group| group.scope.as_deref())
            .map(scope_capacity)
            .sum::<usize>()
        + input.spans.capacity() * size_of::<SpanInput<'_>>()
        + input.events.capacity() * size_of::<EventInput<'_>>()
        + input.links.capacity() * size_of::<LinkInput<'_>>()
        + input.pool.entries.capacity() * size_of::<PooledEntry<'_>>()
        + input.pool.values.capacity() * size_of::<PooledValue<'_>>()
}

/// Computes the heap one borrowed log input holds, owned resources and
/// scopes included.
#[cfg(feature = "test-support")]
fn borrowed_log_capacity(input: &LogInput<'_>) -> usize {
    input.resources.capacity() * size_of::<ResourceInput<'_>>()
        + input
            .resources
            .iter()
            .filter_map(|group| group.resource.as_deref())
            .map(resource_capacity)
            .sum::<usize>()
        + input.scopes.capacity() * size_of::<ScopeInput<'_>>()
        + input
            .scopes
            .iter()
            .filter_map(|group| group.scope.as_deref())
            .map(scope_capacity)
            .sum::<usize>()
        + input.records.capacity() * size_of::<RecordInput<'_>>()
        + input.pool.entries.capacity() * size_of::<PooledEntry<'_>>()
        + input.pool.values.capacity() * size_of::<PooledValue<'_>>()
}

/// Decodes every trace fixture into the generated and the borrowed input and
/// passes both, in that order, to `compare`.
///
/// # Panics
///
/// Panics when a fixture is refused, falls back to the generated decoder, or
/// borrows more memory than its preflight reserved.
#[cfg(feature = "test-support")]
pub fn for_each_trace_input(
    budget: DecodeBudget,
    mut compare: impl FnMut(&TraceInput<'_>, &TraceInput<'_>),
) {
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
        let (plan, counts) = preflight_trace_protobuf(&bytes, budget).expect("fixture preflights");
        let borrowed = decode_trace_input(&bytes, counts).expect("fixture borrows");
        assert!(
            borrowed_trace_capacity(&borrowed) <= plan.reservation_bytes(),
            "a borrowed decode must fit the generated reservation"
        );
        compare(&generated_input, &borrowed);
    }
}

/// Decodes every log fixture into the generated and the borrowed input and
/// passes both, in that order, to `compare`.
///
/// # Panics
///
/// Panics when a fixture is refused, falls back to the generated decoder, or
/// borrows more memory than its preflight reserved.
#[cfg(feature = "test-support")]
pub fn for_each_log_input(
    budget: DecodeBudget,
    mut compare: impl FnMut(&LogInput<'_>, &LogInput<'_>),
) {
    let mut rich = rich_logs_request().encode_to_vec();
    rich.extend_from_slice(&[0xa0, 0x06, 0x01]);
    let many = ExportLogsServiceRequest {
        resource_logs: (0..3)
            .map(|resource| ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![attribute(
                        "service.name",
                        any_value::Value::StringValue(format!("service-{resource}")),
                    )],
                    ..Resource::default()
                }),
                scope_logs: (0..2)
                    .map(|scope| ScopeLogs {
                        scope: Some(InstrumentationScope {
                            name: format!("scope-{scope}"),
                            ..InstrumentationScope::default()
                        }),
                        log_records: (0..4)
                            .map(|record| LogRecord {
                                severity_text: format!("level-{record}"),
                                attributes: vec![attribute(
                                    "index",
                                    any_value::Value::IntValue(record),
                                )],
                                ..LogRecord::default()
                            })
                            .collect(),
                        ..ScopeLogs::default()
                    })
                    .collect(),
                ..ResourceLogs::default()
            })
            .collect(),
    };
    for bytes in [
        rich,
        many.encode_to_vec(),
        edge_logs_request().encode_to_vec(),
        Vec::new(),
    ] {
        let generated = decode_logs_protobuf(&bytes).expect("fixture decodes");
        let generated_input = LogInput::from_generated(&generated.resource_logs);
        let (plan, counts) = preflight_logs_protobuf(&bytes, budget).expect("fixture preflights");
        let borrowed = decode_log_input(&bytes, counts).expect("fixture borrows");
        assert!(
            borrowed_log_capacity(&borrowed) <= plan.reservation_bytes(),
            "a borrowed decode must fit the generated reservation"
        );
        compare(&generated_input, &borrowed);
    }
}
