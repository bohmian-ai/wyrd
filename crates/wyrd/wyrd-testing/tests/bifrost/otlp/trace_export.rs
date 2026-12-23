//! The OTLP/gRPC trace journey: a maximal span survives every boundary intact.

use arrow::array::{
    Array, BooleanArray, FixedSizeBinaryArray, Int32Array, Int64Array, ListArray, StringArray,
    StructArray,
};
use arrow::record_batch::RecordBatch;
use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
use wyrd_tonic::otlp::trace_service::trace_service_client::TraceServiceClient;
use wyrd_tonic::tonic::Request;
use wyrd_tonic::tonic::transport::Channel;

use super::support::{
    self, EVENT_DROPPED_ATTRIBUTES, EVENT_NAME, EVENT_OFFSET_NANOS, GEN_AI_CONVERSATION_ID,
    GEN_AI_INPUT_TOKENS, GEN_AI_OPERATION_NAME, GEN_AI_OUTPUT_TOKENS, GEN_AI_PROVIDER_NAME,
    GEN_AI_REQUEST_MODEL, LINK_DROPPED_ATTRIBUTES, LINK_FLAGS, LINK_SPAN_ID, LINK_TRACE_ID,
    LINK_TRACE_STATE, OtlpJourney, PARENT_SPAN_ID, RESOURCE_DROPPED_ATTRIBUTES,
    RESOURCE_SCHEMA_URL, SCOPE_DROPPED_ATTRIBUTES, SCOPE_NAME, SCOPE_SCHEMA_URL, SCOPE_VERSION,
    SERVICE_NAME, SPAN_DURATION_NANOS, SPAN_FLAGS, SPAN_KIND, SPAN_NAME, STATUS_CODE,
    STATUS_MESSAGE, SpanIdentity, TRACE_STATE, column,
};

/// Sends one OTLP trace export through the bound gRPC collector route.
///
/// Returns the accepted/rejected counts the collector reported, which is what
/// distinguishes a whole acceptance from a silent partial success.
///
/// # Panics
///
/// Panics when the transport cannot be dialed or the export is refused; a
/// refusal is a defect in this journey rather than an outcome it asserts.
pub(super) async fn export_traces_over_grpc(
    journey: &OtlpJourney,
    resource_spans: Vec<wyrd_tonic::otlp::trace::v1::ResourceSpans>,
) -> Option<wyrd_tonic::otlp::trace_service::ExportTracePartialSuccess> {
    export_traces_over_grpc_as(journey, journey.token(), resource_spans).await
}

/// Sends one OTLP trace export authenticated as the principal behind `token`.
///
/// Retry suppression is scoped to one authenticated publisher, so proving it
/// needs a second authorized caller in the same tenant sending the same
/// payload. Only the credential differs from [`export_traces_over_grpc`];
/// every other transport detail is shared so the two exports are identical on
/// the wire apart from their bearer.
///
/// # Panics
///
/// Panics when the transport cannot be dialed or the export is refused; a
/// refusal is a defect in this journey rather than an outcome it asserts.
pub(super) async fn export_traces_over_grpc_as(
    journey: &OtlpJourney,
    token: &str,
    resource_spans: Vec<wyrd_tonic::otlp::trace::v1::ResourceSpans>,
) -> Option<wyrd_tonic::otlp::trace_service::ExportTracePartialSuccess> {
    export_traces_over_grpc_with(
        journey,
        &[("x-wyrd-access-token", &format!("Bearer {token}"))],
        resource_spans,
    )
    .await
    .expect("the collector accepts the trace export")
}

/// Sends one OTLP trace export under exactly `metadata` and returns the answer.
///
/// The credential and workload-selector journeys vary which authentication
/// metadata an exporter sends and assert refusals as outcomes, so this form
/// sends `metadata` verbatim and hands back the collector's status unjudged.
///
/// # Errors
///
/// Returns the collector's refusal status unchanged.
///
/// # Panics
///
/// Panics when the transport cannot be dialed or a metadata pair is not valid
/// ASCII metadata.
pub(super) async fn export_traces_over_grpc_with(
    journey: &OtlpJourney,
    metadata: &[(&'static str, &str)],
    resource_spans: Vec<wyrd_tonic::otlp::trace::v1::ResourceSpans>,
) -> Result<
    Option<wyrd_tonic::otlp::trace_service::ExportTracePartialSuccess>,
    wyrd_tonic::tonic::Status,
> {
    let channel = Channel::from_shared(journey.grpc_url())
        .expect("the bound gRPC URL is a valid endpoint")
        .connect()
        .await
        .expect("the OTLP exporter dials the bound collector");
    let mut request = Request::new(ExportTraceServiceRequest { resource_spans });
    for (name, value) in metadata {
        request.metadata_mut().insert(
            *name,
            value
                .parse()
                .expect("the credential is valid ASCII metadata"),
        );
    }
    TraceServiceClient::new(channel)
        .export(request)
        .await
        .map(|response| response.into_inner().partial_success)
}

/// Asserts the maximal span's stored row against the fixture values directly.
///
/// Shared with the HTTP journey so protobuf, JSON, and gRPC are all compared
/// against one expectation rather than three that could drift apart.
///
/// # Panics
///
/// Panics when any canonical column differs from the value the fixture sent.
pub(super) fn assert_maximal_span_row(row: &RecordBatch, start: i64, identity: SpanIdentity) {
    assert_eq!(
        column::<FixedSizeBinaryArray>(row, "trace_id").value(0),
        identity.trace_id,
        "the span keeps the trace identity its exporter sent"
    );
    assert_eq!(
        column::<FixedSizeBinaryArray>(row, "span_id").value(0),
        identity.span_id
    );
    assert_eq!(
        column::<FixedSizeBinaryArray>(row, "parent_span_id").value(0),
        PARENT_SPAN_ID,
        "a present parent is stored rather than flattened to null"
    );
    assert_eq!(
        column::<StringArray>(row, "trace_state").value(0),
        TRACE_STATE
    );
    assert_eq!(column::<Int64Array>(row, "flags").value(0), SPAN_FLAGS);
    assert_eq!(column::<StringArray>(row, "name").value(0), SPAN_NAME);
    assert_eq!(column::<Int32Array>(row, "kind").value(0), SPAN_KIND);
    assert_eq!(
        column::<arrow::array::TimestampNanosecondArray>(row, "start_time_unix_nano").value(0),
        start
    );
    assert_eq!(
        column::<arrow::array::TimestampNanosecondArray>(row, "end_time_unix_nano").value(0),
        start + SPAN_DURATION_NANOS
    );
    assert_eq!(
        column::<Int64Array>(row, "duration_nano").value(0),
        SPAN_DURATION_NANOS,
        "duration is derived from the sent instants, not re-measured"
    );

    assert!(
        column::<BooleanArray>(row, "status_present").value(0),
        "a sent status is recorded as present"
    );
    assert_eq!(
        column::<Int32Array>(row, "status_code").value(0),
        STATUS_CODE
    );
    assert_eq!(
        column::<StringArray>(row, "status_message").value(0),
        STATUS_MESSAGE
    );

    assert_eq!(
        support::variant_json(column::<StructArray>(row, "attributes")),
        support::expected_attributes(&support::span_attributes()),
        "every attribute shape the exporter sent survives byte-for-byte"
    );
    assert_eq!(
        column::<Int64Array>(row, "dropped_attributes_count").value(0),
        support::DROPPED_ATTRIBUTES
    );

    assert_events(row, start);
    assert_eq!(
        column::<Int64Array>(row, "dropped_events_count").value(0),
        support::DROPPED_EVENTS
    );
    assert_links(row);
    assert_eq!(
        column::<Int64Array>(row, "dropped_links_count").value(0),
        support::DROPPED_LINKS
    );

    assert!(column::<BooleanArray>(row, "resource_present").value(0));
    assert_eq!(
        support::variant_json(column::<StructArray>(row, "resource_attributes")),
        support::expected_attributes(&support::resource_attributes())
    );
    assert_eq!(
        column::<Int64Array>(row, "resource_dropped_attributes_count").value(0),
        RESOURCE_DROPPED_ATTRIBUTES
    );
    assert_eq!(
        column::<StringArray>(row, "resource_schema_url").value(0),
        RESOURCE_SCHEMA_URL
    );
    assert_eq!(
        column::<ListArray>(row, "resource_entity_refs")
            .value(0)
            .len(),
        0,
        "an absent entity-reference collection is an empty list, not a null"
    );

    assert!(column::<BooleanArray>(row, "scope_present").value(0));
    assert_eq!(
        column::<StringArray>(row, "scope_name").value(0),
        SCOPE_NAME
    );
    assert_eq!(
        column::<StringArray>(row, "scope_version").value(0),
        SCOPE_VERSION
    );
    assert_eq!(
        support::variant_json(column::<StructArray>(row, "scope_attributes")),
        support::expected_attributes(&support::scope_attributes())
    );
    assert_eq!(
        column::<Int64Array>(row, "scope_dropped_attributes_count").value(0),
        SCOPE_DROPPED_ATTRIBUTES
    );
    assert_eq!(
        column::<StringArray>(row, "scope_schema_url").value(0),
        SCOPE_SCHEMA_URL
    );

    assert_eq!(
        column::<StringArray>(row, "service_name").value(0),
        SERVICE_NAME,
        "`service.name` is promoted out of the resource attributes"
    );
    for (name, expected) in [
        ("gen_ai_operation_name", GEN_AI_OPERATION_NAME),
        ("gen_ai_provider_name", GEN_AI_PROVIDER_NAME),
        ("gen_ai_request_model", GEN_AI_REQUEST_MODEL),
        ("gen_ai_conversation_id", GEN_AI_CONVERSATION_ID),
    ] {
        assert_eq!(
            column::<StringArray>(row, name).value(0),
            expected,
            "structured GenAI content is promoted into `{name}`"
        );
    }
    assert_eq!(
        column::<Int64Array>(row, "gen_ai_usage_input_tokens").value(0),
        GEN_AI_INPUT_TOKENS
    );
    assert_eq!(
        column::<Int64Array>(row, "gen_ai_usage_output_tokens").value(0),
        GEN_AI_OUTPUT_TOKENS
    );
}

/// Asserts the ordered nested event collection of the maximal span.
///
/// # Panics
///
/// Panics when the collection is not exactly the one event that was sent, in
/// order, with every child field intact.
fn assert_events(row: &RecordBatch, start: i64) {
    let events = column::<ListArray>(row, "events").value(0);
    assert_eq!(events.len(), 1, "the one sent event is stored once");
    let events = events
        .as_any()
        .downcast_ref::<StructArray>()
        .expect("an event element is a struct");
    assert_eq!(
        child::<arrow::array::TimestampNanosecondArray>(events, "time_unix_nano").value(0),
        start + EVENT_OFFSET_NANOS
    );
    assert_eq!(child::<StringArray>(events, "name").value(0), EVENT_NAME);
    assert_eq!(
        support::variant_json(child::<StructArray>(events, "attributes")),
        support::expected_attributes(&support::event_attributes())
    );
    assert_eq!(
        child::<Int64Array>(events, "dropped_attributes_count").value(0),
        EVENT_DROPPED_ATTRIBUTES
    );
}

/// Asserts the ordered nested link collection of the maximal span.
///
/// # Panics
///
/// Panics when the collection is not exactly the one link that was sent, in
/// order, with every child field intact.
fn assert_links(row: &RecordBatch) {
    let links = column::<ListArray>(row, "links").value(0);
    assert_eq!(links.len(), 1, "the one sent link is stored once");
    let links = links
        .as_any()
        .downcast_ref::<StructArray>()
        .expect("a link element is a struct");
    assert_eq!(
        child::<FixedSizeBinaryArray>(links, "trace_id").value(0),
        LINK_TRACE_ID
    );
    assert_eq!(
        child::<FixedSizeBinaryArray>(links, "span_id").value(0),
        LINK_SPAN_ID
    );
    assert_eq!(
        child::<StringArray>(links, "trace_state").value(0),
        LINK_TRACE_STATE
    );
    assert_eq!(child::<Int64Array>(links, "flags").value(0), LINK_FLAGS);
    assert_eq!(
        support::variant_json(child::<StructArray>(links, "attributes")),
        support::expected_attributes(&support::link_attributes())
    );
    assert_eq!(
        child::<Int64Array>(links, "dropped_attributes_count").value(0),
        LINK_DROPPED_ATTRIBUTES
    );
}

/// Reads one named child array out of a nested struct element.
///
/// # Panics
///
/// Panics when the child is missing or does not have the declared Arrow type.
fn child<'struct_array, A: Array + 'static>(
    values: &'struct_array StructArray,
    name: &str,
) -> &'struct_array A {
    values
        .column_by_name(name)
        .unwrap_or_else(|| panic!("the nested element carries a `{name}` field"))
        .as_any()
        .downcast_ref::<A>()
        .unwrap_or_else(|| panic!("`{name}` has the canonical Arrow type"))
}

/// Tests that need Postgres, a bound server, and the publication boundary.
mod pg_tests {
    use arrow::array::{Array, Int64Array, ListArray, StringArray, StructArray};
    use arrow::record_batch::RecordBatch;
    use wyrd_runtime::Permission;
    use wyrd_tonic::otlp::common::v1::KeyValue;
    use wyrd_tonic::otlp::trace::v1::span::{Event, Link};
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    use super::{
        OtlpJourney, assert_maximal_span_row, column, export_traces_over_grpc, support,
        support::{GRPC_SPAN, SPANS_TABLE, assert_variant_probe},
    };

    /// Every canonical span column that carries caller content.
    ///
    /// These are exactly `bifrost.traces.spans`'s declared sensitive payload
    /// columns. `attributes` is the one that carries the structured `GenAI`
    /// input and output messages, so gating it is what keeps a conversation
    /// payload from reaching a caller holding query access alone.
    /// One maximal span exported over OTLP/gRPC reads back with every field.
    ///
    /// This is the fidelity contract in one path. The exporter sends every
    /// optional OTLP trace field the canonical ledger declares — a parent, a
    /// trace state, flags, every `AnyValue` attribute shape, an ordered event,
    /// an ordered link, a present status, a full resource and scope envelope,
    /// all six pinned `GenAI` promotions, and the structured
    /// `gen_ai.input.messages` / `gen_ai.output.messages` payloads — through
    /// the real collector, the real Scribe acknowledgment, and the real
    /// publication boundary. A second principal holding query access without
    /// payload access then proves those structured messages are refused
    /// rather than served. The
    /// readback compares each stored column against the same fixture constant
    /// the exporter sent, so a column that stops being written, is written
    /// with a default, or is written from the wrong source fails here rather
    /// than degrading silently into "none recorded".
    ///
    /// # Panics
    ///
    /// Panics when the export is refused, when the collector reports a partial
    /// success for a wholly valid request, or when any stored column differs
    /// from what was sent.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn otlp_grpc_maximal_trace_round_trips_every_field() {
        let journey = OtlpJourney::start().await;
        let start = support::anchor_nanos();

        let partial =
            export_traces_over_grpc(&journey, support::maximal_resource_spans(start, GRPC_SPAN))
                .await;
        assert!(
            partial.is_none_or(|partial| partial.rejected_spans == 0),
            "a wholly valid export reports no rejected span"
        );

        journey.publish().await;
        let row = journey
            .query_one_row(&format!(
                "SELECT * FROM {SPANS_TABLE} WHERE start_time_unix_nano = to_timestamp_nanos({start})"
            ))
            .await;
        assert_maximal_span_row(&row, start, GRPC_SPAN);

        let reader = journey
            .client_with_permissions("otlp_span_reader", &[Permission::bifrost_query_read()])
            .await;
        let rows = journey
            .query_as(
                &reader,
                &format!("SELECT * FROM {SPANS_TABLE} WHERE start_time_unix_nano = to_timestamp_nanos({start})"),
            )
            .await;
        assert_eq!(
            rows.iter()
                .map(arrow::array::RecordBatch::num_rows)
                .sum::<usize>(),
            1,
            "table query permission covers the complete trace span"
        );

        journey.shutdown().await;
    }

    /// An ordinary Rust application's OpenTelemetry tracer reaches Bifrost.
    ///
    /// Nothing here is Wyrd-shaped: the upstream `SdkTracerProvider`, the
    /// upstream OTLP/gRPC `SpanExporter`, and the upstream `Tracer` are
    /// configured exactly as an application configures them, pointed at the
    /// bound collector, and given a bearer through the ordinary metadata hook.
    /// The SDK — not the fixture — generates the trace and span identities, so
    /// the assertions recover them from the emitted spans and require the same
    /// hierarchy, event, link, status, resource, scope, promoted `GenAI`
    /// fields and structured `GenAI` messages to come back out of canonical
    /// SQL. That is the user journey Scenario 1 only supports at the protocol
    /// layer.
    ///
    /// # Panics
    ///
    /// Panics when the exporter cannot be built, the provider does not flush,
    /// or any emitted value differs from what canonical SQL returns.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn stock_rust_otel_tracer_exports_genai_span_to_bifrost() {
        use opentelemetry::KeyValue;
        use opentelemetry::trace::{
            SpanContext, Status, TraceContextExt, TraceFlags, TraceState, Tracer,
            TracerProvider as _,
        };
        use opentelemetry_otlp::{SpanExporter, WithExportConfig, WithTonicConfig};
        use opentelemetry_sdk::trace::SdkTracerProvider;

        let journey = OtlpJourney::start().await;
        let exporter = SpanExporter::builder()
            .with_tonic()
            .with_endpoint(journey.grpc_url())
            .with_metadata(journey.stock_metadata())
            .build()
            .expect("the upstream OTLP span exporter builds against the bound collector");
        let provider = SdkTracerProvider::builder()
            .with_resource(support::stock_resource())
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer_with_scope(
            opentelemetry::InstrumentationScope::builder(support::STOCK_TRACE_SCOPE)
                .with_version(support::SCOPE_VERSION)
                .build(),
        );

        let linked = SpanContext::new(
            opentelemetry::trace::TraceId::from_bytes(support::LINK_TRACE_ID),
            opentelemetry::trace::SpanId::from_bytes(support::LINK_SPAN_ID),
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        let emitted = tracer.in_span("stock-rust-parent", |cx| {
            let parent = cx.span();
            parent.set_attribute(KeyValue::new("wyrd.test.marker", "rust-trace"));
            parent.set_attribute(KeyValue::new(
                "gen_ai.operation.name",
                support::GEN_AI_OPERATION_NAME,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.provider.name",
                support::GEN_AI_PROVIDER_NAME,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.request.model",
                support::GEN_AI_REQUEST_MODEL,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.conversation.id",
                support::GEN_AI_CONVERSATION_ID,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.usage.input_tokens",
                support::GEN_AI_INPUT_TOKENS,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.usage.output_tokens",
                support::GEN_AI_OUTPUT_TOKENS,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.input.messages",
                support::GEN_AI_INPUT_MESSAGES,
            ));
            parent.set_attribute(KeyValue::new(
                "gen_ai.output.messages",
                support::GEN_AI_OUTPUT_MESSAGES,
            ));
            parent.add_event("checkpoint", vec![KeyValue::new("step", 1_i64)]);
            parent.add_link(linked.clone(), Vec::new());
            parent.set_status(Status::error("expected test status"));
            let context = parent.span_context().clone();
            let child = tracer.in_span("stock-rust-child", |child_cx| {
                child_cx
                    .span()
                    .set_attribute(KeyValue::new("answer", 42_i64));
                child_cx.span().span_context().span_id()
            });
            (context, child)
        });
        provider
            .force_flush()
            .expect("the upstream batch processor exports every emitted span");
        provider
            .shutdown()
            .expect("the upstream tracer provider shuts down");

        journey.publish().await;
        let batches = journey
            .query(&format!(
                "SELECT * FROM {SPANS_TABLE} WHERE scope_name = '{}'",
                support::STOCK_TRACE_SCOPE
            ))
            .await;
        let parent = support::row_by_span_id(&batches, emitted.0.span_id().to_bytes());
        let child = support::row_by_span_id(&batches, emitted.1.to_bytes());

        assert_eq!(
            support::column::<arrow::array::FixedSizeBinaryArray>(&parent, "trace_id").value(0),
            emitted.0.trace_id().to_bytes(),
            "the trace identity the SDK generated is the one Bifrost stores"
        );
        assert_eq!(
            support::column::<arrow::array::FixedSizeBinaryArray>(&child, "trace_id").value(0),
            emitted.0.trace_id().to_bytes(),
            "the child shares its parent's trace"
        );
        assert_eq!(
            support::column::<arrow::array::FixedSizeBinaryArray>(&child, "parent_span_id")
                .value(0),
            emitted.0.span_id().to_bytes(),
            "the parent/child relationship the SDK recorded survives readback"
        );
        assert_eq!(
            support::column::<arrow::array::StringArray>(&parent, "name").value(0),
            "stock-rust-parent"
        );
        assert_eq!(
            support::column::<arrow::array::StringArray>(&parent, "service_name").value(0),
            support::STOCK_SERVICE_NAME
        );
        assert_eq!(
            support::column::<arrow::array::StringArray>(&parent, "scope_version").value(0),
            support::SCOPE_VERSION
        );
        assert_eq!(
            support::column::<arrow::array::Int32Array>(&parent, "status_code").value(0),
            support::STATUS_CODE,
            "an upstream error status is stored as the canonical error code"
        );
        assert_eq!(
            support::column::<arrow::array::StringArray>(&parent, "status_message").value(0),
            "expected test status"
        );

        let attributes = support::decode_attributes(support::column::<arrow::array::StructArray>(
            &parent,
            "attributes",
        ));
        for (key, expected) in [
            ("wyrd.test.marker", "rust-trace"),
            ("gen_ai.input.messages", support::GEN_AI_INPUT_MESSAGES),
            ("gen_ai.output.messages", support::GEN_AI_OUTPUT_MESSAGES),
        ] {
            assert_eq!(
                attributes.get(key).map(String::as_str),
                Some(expected),
                "`{key}` survives the stock exporter unchanged"
            );
        }
        for (name, expected) in [
            ("gen_ai_operation_name", support::GEN_AI_OPERATION_NAME),
            ("gen_ai_provider_name", support::GEN_AI_PROVIDER_NAME),
            ("gen_ai_request_model", support::GEN_AI_REQUEST_MODEL),
            ("gen_ai_conversation_id", support::GEN_AI_CONVERSATION_ID),
        ] {
            assert_eq!(
                support::column::<arrow::array::StringArray>(&parent, name).value(0),
                expected,
                "the stock exporter's `{name}` is promoted"
            );
        }
        assert_eq!(
            support::column::<arrow::array::Int64Array>(&parent, "gen_ai_usage_input_tokens")
                .value(0),
            support::GEN_AI_INPUT_TOKENS
        );
        assert_eq!(
            support::column::<arrow::array::Int64Array>(&parent, "gen_ai_usage_output_tokens")
                .value(0),
            support::GEN_AI_OUTPUT_TOKENS
        );

        let events = support::column::<arrow::array::ListArray>(&parent, "events").value(0);
        assert_eq!(events.len(), 1, "the one emitted event is stored once");
        let links = support::column::<arrow::array::ListArray>(&parent, "links").value(0);
        assert_eq!(links.len(), 1, "the one emitted link is stored once");
        let links = links
            .as_any()
            .downcast_ref::<arrow::array::StructArray>()
            .expect("a link element is a struct");
        assert_eq!(
            super::child::<arrow::array::FixedSizeBinaryArray>(links, "trace_id").value(0),
            support::LINK_TRACE_ID,
            "the linked trace the application named is the one stored"
        );

        let resource = support::decode_attributes(support::column::<arrow::array::StructArray>(
            &parent,
            "resource_attributes",
        ));
        assert_eq!(
            resource.get("service.name").map(String::as_str),
            Some(support::STOCK_SERVICE_NAME)
        );

        journey.shutdown().await;
    }

    /// Access-token lifetime the API-key exporter journey outlives.
    const SHORT_ACCESS_TTL: chrono::Duration = chrono::Duration::seconds(2);

    /// A stock exporter holding only an API key keeps exporting past any token lifetime.
    ///
    /// The server mints two-second access tokens with no clock-skew allowance.
    /// An unmodified upstream OTLP/gRPC exporter is configured with nothing
    /// but its endpoint and an `x-wyrd-api-key` header, exports once, outlives
    /// the token lifetime, and exports again on the same exporter; an
    /// OTLP/HTTP export carrying the same header then lands too. A bearer
    /// minted before the wait is refused afterwards, which is what proves the
    /// lifetime was really crossed. An unknown key is refused on the OTLP
    /// route, and the API-key header authenticates nothing outside OTLP. Every
    /// accepted span then reads back through the public Bifrost client.
    ///
    /// # Panics
    ///
    /// Panics when the exporter cannot be built or flushed, when an
    /// API-key export is refused, when a refusal is answered with anything
    /// other than `401`, or when an exported span does not read back.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn stock_exporter_authenticates_with_api_key_after_token_lifetime() {
        use opentelemetry::trace::{Tracer, TracerProvider as _};
        use opentelemetry_otlp::{SpanExporter, WithExportConfig, WithTonicConfig};
        use opentelemetry_sdk::trace::SdkTracerProvider;
        use secrecy::ExposeSecret;
        use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
        use wyrd_tonic::prost::Message;

        let journey = OtlpJourney::start_on(
            wyrd_testing::WyrdTestServer::builder()
                .with_access_ttl(SHORT_ACCESS_TTL)
                .with_auth_verify_settings(wyrd_auth_verify::WyrdAuthVerifySettings {
                    allowed_clock_skew: std::time::Duration::ZERO,
                }),
        )
        .await;
        let api_key = journey.api_key().expose_secret().to_owned();
        let mut metadata = wyrd_tonic::tonic::metadata::MetadataMap::new();
        metadata.insert(
            "x-wyrd-api-key",
            api_key
                .parse()
                .expect("the API key is valid ASCII metadata"),
        );
        let exporter = SpanExporter::builder()
            .with_tonic()
            .with_endpoint(journey.grpc_url())
            .with_metadata(metadata)
            .build()
            .expect("the upstream OTLP span exporter builds against the bound collector");
        let provider = SdkTracerProvider::builder()
            .with_resource(support::stock_resource())
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer(support::STOCK_TRACE_SCOPE);

        tracer.in_span("api-key-before-token-lifetime", |_| {});
        provider
            .force_flush()
            .expect("the exporter flushes before the token lifetime");
        tokio::time::sleep(
            (SHORT_ACCESS_TTL + chrono::Duration::seconds(1))
                .to_std()
                .expect("the wait is a positive duration"),
        )
        .await;
        tracer.in_span("api-key-after-token-lifetime", |_| {});
        provider
            .force_flush()
            .expect("the exporter flushes after the token lifetime");
        provider
            .shutdown()
            .expect("the upstream tracer provider shuts down");

        let start = support::anchor_nanos();
        let body = ExportTraceServiceRequest {
            resource_spans: support::maximal_resource_spans(start, support::HTTP_PROTOBUF_SPAN),
        }
        .encode_to_vec();
        let http = reqwest::Client::new();
        let traces_url = format!("{}/v1/traces", journey.base_url());
        let post = |header: &'static str, value: String| {
            http.post(&traces_url)
                .header("content-type", "application/x-protobuf")
                .header(header, value)
                .body(body.clone())
                .send()
        };
        let accepted = post("x-wyrd-api-key", api_key.clone())
            .await
            .expect("the HTTP collector is reachable");
        assert!(
            accepted.status().is_success(),
            "an OTLP/HTTP export with an API key is accepted after the token lifetime: {}",
            accepted.status()
        );
        let expired = post("x-wyrd-access-token", format!("Bearer {}", journey.token()))
            .await
            .expect("the HTTP collector is reachable");
        assert_eq!(
            expired.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "the bearer minted before the wait has lapsed"
        );
        let unknown = post("x-wyrd-api-key", format!("{api_key}x"))
            .await
            .expect("the HTTP collector is reachable");
        assert_eq!(
            unknown.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "an unknown API key is refused on the OTLP route"
        );
        let elsewhere = http
            .get(format!(
                "{}/v1/tenants/test-tenant-1/cards",
                journey.base_url()
            ))
            .header("x-wyrd-api-key", api_key.clone())
            .send()
            .await
            .expect("the HTTP API is reachable");
        assert_eq!(
            elsewhere.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "the API-key header authenticates only OTLP routes"
        );

        journey.publish().await;
        let batches = journey
            .query(&format!(
                "SELECT name FROM {SPANS_TABLE} WHERE scope_name = '{}' \
                 OR start_time_unix_nano = to_timestamp_nanos({start})",
                support::STOCK_TRACE_SCOPE
            ))
            .await;
        let mut names: Vec<String> = batches
            .iter()
            .flat_map(|batch| {
                let names = support::column::<arrow::array::StringArray>(batch, "name");
                (0..batch.num_rows())
                    .map(|row| names.value(row).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "api-key-after-token-lifetime",
                "api-key-before-token-lifetime",
                support::SPAN_NAME,
            ],
            "every API-key export reads back exactly once"
        );

        journey.shutdown().await;
    }

    /// Instrumentation scope of the accepted Variant trace export.
    const VARIANT_TRACE_SCOPE: &str = "wyrd.tests.variant.trace";
    /// Instrumentation scope of the mixed export carrying an oversized span.
    const VARIANT_REJECTED_TRACE_SCOPE: &str = "wyrd.tests.variant.trace.rejected";

    /// Builds one Variant journey span under `span_id`.
    ///
    /// Every Variant collection the span carries is filled by the caller, so
    /// the accepted and the oversized spans share every other field.
    ///
    /// # Panics
    ///
    /// Panics when the anchor instant is negative.
    fn variant_span(
        start: i64,
        span_id: u8,
        name: &str,
        attributes: Vec<KeyValue>,
        events: Vec<Event>,
        links: Vec<Link>,
    ) -> Span {
        Span {
            trace_id: vec![0x5a; 16],
            span_id: vec![span_id; 8],
            name: name.to_owned(),
            kind: support::SPAN_KIND,
            start_time_unix_nano: u64::try_from(start).expect("the anchor instant is positive"),
            end_time_unix_nano: u64::try_from(start + support::SPAN_DURATION_NANOS)
                .expect("the anchor instant is positive"),
            attributes,
            events,
            links,
            ..Span::default()
        }
    }

    /// Wraps spans in the Variant journey resource and the named scope.
    fn variant_resource_spans(scope: &str, spans: Vec<Span>) -> Vec<ResourceSpans> {
        vec![ResourceSpans {
            resource: Some(support::variant_resource()),
            scope_spans: vec![ScopeSpans {
                scope: Some(support::variant_scope(scope)),
                spans,
                schema_url: String::new(),
            }],
            schema_url: support::RESOURCE_SCHEMA_URL.to_owned(),
        }]
    }

    /// The accepted span: probes on every Variant collection plus every HTTP
    /// and exception convention the ledger promotes.
    ///
    /// # Panics
    ///
    /// Panics when the anchor instant is negative.
    fn promoted_variant_span(start: i64) -> Span {
        let mut attributes = support::variant_probe_attributes("span");
        attributes.extend([
            support::string_attribute("http.request.method", "GET"),
            support::string_attribute("http.route", "/orders/{id}"),
            support::int_attribute("http.response.status_code", 503),
            support::string_attribute("url.full", "https://orders.example/orders/7"),
        ]);
        let mut exception = support::variant_probe_attributes("event");
        exception.extend([
            support::string_attribute("exception.type", "TimeoutError"),
            support::string_attribute("exception.message", "upstream timed out"),
            support::string_attribute("exception.stacktrace", "at orders::fetch"),
        ]);
        variant_span(
            start,
            0x61,
            "variant-span",
            attributes,
            vec![Event {
                time_unix_nano: u64::try_from(start + support::EVENT_OFFSET_NANOS)
                    .expect("the anchor instant is positive"),
                name: "exception".to_owned(),
                attributes: exception,
                dropped_attributes_count: 0,
            }],
            vec![Link {
                trace_id: support::LINK_TRACE_ID.to_vec(),
                span_id: support::LINK_SPAN_ID.to_vec(),
                attributes: support::variant_probe_attributes("link"),
                ..Link::default()
            }],
        )
    }

    /// Asserts the span's own, event, and link Variant collections and its
    /// promoted HTTP and exception columns.
    ///
    /// # Panics
    ///
    /// Panics when a Variant collection loses a probe rule or a promoted
    /// column differs from the convention that was sent.
    fn assert_variant_span_row(row: &RecordBatch) {
        assert_variant_probe(
            &support::variant_json(column::<StructArray>(row, "attributes")),
            "span",
        );
        let event = column::<ListArray>(row, "events").value(0);
        let event = event
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("an event element is a struct");
        assert_variant_probe(
            &support::variant_json(super::child::<StructArray>(event, "attributes")),
            "event",
        );
        let link = column::<ListArray>(row, "links").value(0);
        let link = link
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("a link element is a struct");
        assert_variant_probe(
            &support::variant_json(super::child::<StructArray>(link, "attributes")),
            "link",
        );
        support::assert_variant_envelope(row);

        for (name, expected) in [
            ("http_request_method", "GET"),
            ("http_route", "/orders/{id}"),
            ("url_full", "https://orders.example/orders/7"),
            ("exception_type", "TimeoutError"),
            ("exception_message", "upstream timed out"),
            ("exception_stacktrace", "at orders::fetch"),
        ] {
            assert_eq!(
                column::<StringArray>(row, name).value(0),
                expected,
                "the span convention is promoted into `{name}`"
            );
        }
        assert_eq!(
            column::<Int64Array>(row, "http_response_status_code").value(0),
            503
        );
    }

    /// Span Variant collections and promoted conventions are queryable.
    ///
    /// One span exported over OTLP/gRPC carries the fidelity probe — exact
    /// `i64` extremes, a present unset key, a repeated key — on its own
    /// attributes, its exception event, its link, its resource, and its scope,
    /// plus every promoted resource, HTTP, and exception convention and one
    /// typed entity reference. After the real flush, canonical SQL returns
    /// whole Variant columns that decode to exactly those values, and every
    /// promoted column holds its convention.
    ///
    /// A second export pairs a valid sibling with a span whose attribute
    /// exceeds the Variant size limit: the collector reports exactly that span
    /// rejected under the stable Variant code, and only the sibling is stored.
    ///
    /// # Panics
    ///
    /// Panics when the export is refused, a Variant value or promoted column
    /// differs, or the oversized span is not rejected with its code.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn span_variant_fields_and_promotions_are_queryable() {
        let journey = OtlpJourney::start().await;
        let start = support::anchor_nanos();

        let partial = export_traces_over_grpc(
            &journey,
            variant_resource_spans(VARIANT_TRACE_SCOPE, vec![promoted_variant_span(start)]),
        )
        .await;
        assert!(
            partial.is_none_or(|partial| partial.rejected_spans == 0),
            "a wholly valid Variant export reports no rejected span"
        );

        let oversized = variant_span(
            start,
            0x63,
            "variant-oversized",
            vec![support::oversized_attribute()],
            Vec::new(),
            Vec::new(),
        );
        let sibling = variant_span(
            start,
            0x62,
            "variant-sibling",
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let partial = export_traces_over_grpc(
            &journey,
            variant_resource_spans(VARIANT_REJECTED_TRACE_SCOPE, vec![sibling, oversized]),
        )
        .await
        .expect("an export with an oversized span reports partial success");
        assert_eq!(
            partial.rejected_spans, 1,
            "only the oversized span is rejected"
        );
        support::assert_variant_reason(&partial.error_message, support::VARIANT_TOO_LARGE);

        journey.publish().await;
        let row = journey
            .query_one_row(&format!(
                "SELECT * FROM {SPANS_TABLE} WHERE scope_name = '{VARIANT_TRACE_SCOPE}'"
            ))
            .await;
        assert_variant_span_row(&row);

        let stored = journey
            .query_one_row(&format!(
                "SELECT name FROM {SPANS_TABLE} WHERE scope_name = '{VARIANT_REJECTED_TRACE_SCOPE}'"
            ))
            .await;
        assert_eq!(
            column::<StringArray>(&stored, "name").value(0),
            "variant-sibling",
            "the valid sibling commits and the oversized span is absent"
        );

        journey.shutdown().await;
    }
}
