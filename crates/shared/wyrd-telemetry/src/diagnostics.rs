//! Self-collected platform diagnostics: the safe projection of operator-sampled
//! server spans that a server stages under the system owner.
//!
//! [`DiagnosticExport`] sees only spans the operator sampled
//! ([`crate::export::OperatorExport`] wraps it), so caller trace flags never
//! select a diagnostic. A span is projected when it starts inside work the
//! serving server carried its span sink into ([`crate::serve_request`],
//! [`crate::serve_linked_work`]), the static operation catalog of
//! [`DiagnosticPolicy`] names it, and no ancestor is diagnostic work
//! ([`diagnostic_work`]). The projection builds a fresh record from the
//! policy's closed fields; it never copies the span's attributes, events,
//! links, status description, trace state or resource. The sink stamps the
//! server's own identity and stages it without waiting.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use opentelemetry::trace::{Span as _, SpanContext, SpanId, Status, TraceId, TraceState};
use opentelemetry::{Context, InstrumentationScope, KeyValue, Value};
use opentelemetry_proto::tonic::trace::v1::ResourceSpans;
use opentelemetry_proto::transform::common::tonic::ResourceAttributesWithSchema;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanProcessor};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use wyrd_spec::platform_telemetry::{
    ATTR_ERROR_CODE, ATTR_HTTP_METHOD, ATTR_HTTP_STATUS, ATTR_OUTCOME, ATTR_PROJECTION_VERSION,
    ATTR_SUBSYSTEM, DIAGNOSTIC_SCOPE, DiagnosticPolicy, HTTP_METHODS, PROJECTION_VERSION,
    SpanOutcome,
};

use crate::export::{RequestSink, TenantSpanSink};

/// Name of the span [`diagnostic_work`] opens. The subscriber always records
/// it, so its marker reaches its descendants at every operator verbosity.
pub(crate) const DIAGNOSTIC_SPAN: &str = "wyrd.diagnostic";

/// Context marker on diagnostic work and everything it opens.
///
/// It lives only in the in-process OpenTelemetry context: no header, OTLP
/// attribute or request field sets it, so a caller cannot ask for its own
/// work to be hidden.
struct DiagnosticOrigin;

/// Open the span of trusted internal diagnostic delivery or query work.
///
/// No span opened inside it, or inside work it spawns in its span, is
/// projected as a platform diagnostic, so writing or reading server
/// diagnostics never records diagnostics of itself. Normal metrics, logs,
/// audit and tenant copies are unaffected. The span joins the current span's
/// trace; instrument the work with it before first polling it.
#[must_use]
pub fn diagnostic_work() -> tracing::Span {
    let span = tracing::info_span!("wyrd.diagnostic");
    let parent = tracing::Span::current()
        .context()
        .with_value(DiagnosticOrigin);
    // Without an OpenTelemetry layer there is nothing to mark.
    let _ = span.set_parent(parent);
    span
}

/// Projects each eligible ended span and stages it on the sink its work
/// carried.
#[derive(Default)]
pub(crate) struct DiagnosticExport {
    /// Eligible live spans and the sink their projection stages on.
    // ponytail: one process lock per sampled catalog span start and end; shard by span id if it contends.
    live: Mutex<HashMap<(TraceId, SpanId), Arc<dyn TenantSpanSink>>>,
}

impl std::fmt::Debug for DiagnosticExport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticExport").finish_non_exhaustive()
    }
}

impl SpanProcessor for DiagnosticExport {
    /// Remember a sampled catalog span that started inside served work and
    /// outside diagnostic work.
    ///
    /// Every other span returns before reading its data.
    fn on_start(&self, span: &mut Span, cx: &Context) {
        if !span.span_context().is_sampled() || cx.get::<DiagnosticOrigin>().is_some() {
            return;
        }
        let Some(RequestSink(sink)) = cx.get::<RequestSink>() else {
            return;
        };
        if span
            .exported_data()
            .is_some_and(|data| DiagnosticPolicy::operation(&data.name).is_some())
        {
            let context = span.span_context();
            self.live
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert((context.trace_id(), context.span_id()), Arc::clone(sink));
        }
    }

    /// Stage the projection of a remembered span on its sink.
    fn on_end(&self, span: SpanData) {
        let key = (span.span_context.trace_id(), span.span_context.span_id());
        let sink = self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        if let Some(sink) = sink
            && let Some(record) = diagnostic_copy(span)
        {
            sink.stage_diagnostic(ResourceSpans::new(
                record,
                &ResourceAttributesWithSchema::from(&Resource::builder_empty().build()),
            ));
        }
    }

    /// Nothing is buffered here; the sink owns delivery.
    ///
    /// # Errors
    ///
    /// Never fails.
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    /// Nothing is buffered here; the sink owns delivery.
    ///
    /// # Errors
    ///
    /// Never fails.
    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
}

/// Build the safe diagnostic record of `span`, or `None` when the catalog
/// does not name its operation.
///
/// The record keeps the span's ids, parent, kind and times, the catalog's
/// static name, and only the closed attributes [`DiagnosticPolicy`] admits,
/// each value checked against its vocabulary and dropped rather than
/// truncated. An error status keeps its code and loses its description.
/// Events, links, trace state and every other attribute are not copied. The
/// resource is left empty for the sink to stamp.
pub(crate) fn diagnostic_copy(span: SpanData) -> Option<SpanData> {
    let operation = DiagnosticPolicy::operation(&span.name)?;
    let mut method = None;
    let mut status_code = None;
    let mut error_code = None;
    for attribute in &span.attributes {
        match (attribute.key.as_str(), &attribute.value) {
            (ATTR_HTTP_METHOD, Value::String(value)) => {
                method = HTTP_METHODS.iter().find(|known| **known == value.as_str());
            }
            // `tracing` records an unsigned field through its debug form.
            (ATTR_HTTP_STATUS, Value::I64(value)) => {
                status_code = Some(*value).filter(|code| (100..=599).contains(code));
            }
            (ATTR_HTTP_STATUS, Value::String(value)) => {
                status_code = value
                    .as_str()
                    .parse::<i64>()
                    .ok()
                    .filter(|code| (100..=599).contains(code));
            }
            (ATTR_ERROR_CODE, Value::String(value))
                if DiagnosticPolicy::stable_error_code(value.as_str()) =>
            {
                error_code = Some(value.as_str().to_owned());
            }
            _ => {}
        }
    }
    let failed = matches!(span.status, Status::Error { .. })
        || error_code.is_some()
        || status_code.is_some_and(|code| code >= 500);
    let outcome = if failed {
        SpanOutcome::Error
    } else {
        SpanOutcome::Ok
    };
    let mut attributes = vec![
        KeyValue::new(ATTR_PROJECTION_VERSION, PROJECTION_VERSION),
        KeyValue::new(ATTR_SUBSYSTEM, operation.subsystem.as_str()),
        KeyValue::new(ATTR_OUTCOME, outcome.as_str()),
    ];
    attributes.extend(method.map(|method| KeyValue::new(ATTR_HTTP_METHOD, *method)));
    attributes.extend(status_code.map(|code| KeyValue::new(ATTR_HTTP_STATUS, code)));
    attributes.extend(error_code.map(|code| KeyValue::new(ATTR_ERROR_CODE, code)));
    let context = &span.span_context;
    Some(SpanData {
        span_context: SpanContext::new(
            context.trace_id(),
            context.span_id(),
            context.trace_flags(),
            false,
            TraceState::default(),
        ),
        parent_span_id: span.parent_span_id,
        parent_span_is_remote: span.parent_span_is_remote,
        span_kind: span.span_kind,
        name: Cow::Borrowed(operation.name),
        start_time: span.start_time,
        end_time: span.end_time,
        attributes,
        dropped_attributes_count: 0,
        events: opentelemetry_sdk::trace::SpanEvents::default(),
        links: opentelemetry_sdk::trace::SpanLinks::default(),
        status: if failed {
            Status::error("")
        } else {
            span.status
        },
        instrumentation_scope: InstrumentationScope::builder(DIAGNOSTIC_SCOPE).build(),
    })
}

#[cfg(test)]
mod tests {
    //! The projection and its eligibility against a real SDK provider under
    //! the production subscriber composition.

    use std::sync::{Arc, Mutex, PoisonError};

    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_proto::tonic::common::v1::any_value;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span as ProtoSpan};
    use tracing_subscriber::EnvFilter;
    use wyrd_spec::trace::TraceContext;

    use crate::{TenantSpanRoute, TenantSpanSink};

    /// Every diagnostic staged, in end order.
    #[derive(Default)]
    struct Staged(
        /// The staged diagnostics.
        Mutex<Vec<ResourceSpans>>,
    );

    impl TenantSpanSink for Staged {
        /// Tenant copies are not under test here.
        fn stage(&self, _route: TenantSpanRoute, _span: ResourceSpans) {}

        /// Record the staged diagnostic.
        fn stage_diagnostic(&self, span: ResourceSpans) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(span);
        }
    }

    /// Run `work` inside one served request whose caller sent a sampled
    /// `tracestate`, under operator sampling `ratio`, and return the staged
    /// diagnostics' spans.
    fn serve(ratio: f64, work: impl FnOnce()) -> Vec<(ResourceSpans, ProtoSpan)> {
        let provider = crate::export::tracer_provider(
            opentelemetry_sdk::trace::Sampler::TraceIdRatioBased(ratio),
            opentelemetry_sdk::Resource::builder_empty()
                .with_attributes([opentelemetry::KeyValue::new("service.name", "customer-app")])
                .build(),
            None::<crate::export::OperatorExport<super::DiagnosticExport>>,
            true,
        );
        let staged = Arc::new(Staged::default());
        let sink: Arc<dyn TenantSpanSink> = Arc::clone(&staged) as _;
        let caller = TraceContext::parse_traceparent(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "vendor=secret".to_owned(),
        )
        .expect("a valid traceparent");
        let subscriber = crate::subscriber(
            EnvFilter::new("off"),
            EnvFilter::new("info"),
            provider.tracer("wyrd"),
            std::io::sink,
        );
        tracing::subscriber::with_default(subscriber, || {
            let request = tracing::info_span!(
                "request",
                path = "/v1/tenants/acme/cards/secret-model",
                http.route = "/v1/cards/{name}",
                http.request.method = "POST",
                http.response.status_code = 503_u64,
                tenant.id = "acme",
            );
            crate::serve_request(&request, Some(&caller), Some(&sink));
            request.in_scope(work);
        });
        let staged = std::mem::take(&mut *staged.0.lock().unwrap_or_else(PoisonError::into_inner));
        staged
            .into_iter()
            .map(|resource| {
                let span = resource.scope_spans[0].spans[0].clone();
                (resource, span)
            })
            .collect()
    }

    /// The string or integer value of attribute `key` on `span`.
    fn attribute(span: &ProtoSpan, key: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| attribute.value.as_ref()?.value.as_ref())
            .map(|value| match value {
                any_value::Value::StringValue(text) => text.clone(),
                any_value::Value::IntValue(number) => number.to_string(),
                other => format!("{other:?}"),
            })
    }

    /// A sampled catalog span is staged as a fresh record holding only the
    /// closed fields: no raw path, route, tenant field, event, link, status
    /// description, trace state or process resource.
    #[test]
    fn the_projection_keeps_only_closed_fields() {
        let staged = serve(1.0, || {
            let step = tracing::info_span!(
                "verification.step",
                db.statement = "SELECT secret FROM tenant",
                error.type = "sk-live-secret",
                wyrd.card = "secret-model",
            );
            step.in_scope(|| tracing::error!(exception.message = "secret prompt", "boom"));
        });
        let names: Vec<_> = staged.iter().map(|(_, span)| span.name.as_str()).collect();
        assert_eq!(names, ["verification.step", "request"]);
        for (resource, span) in &staged {
            for key in span.attributes.iter().map(|a| a.key.as_str()) {
                assert!(
                    [
                        super::ATTR_PROJECTION_VERSION,
                        super::ATTR_SUBSYSTEM,
                        super::ATTR_OUTCOME,
                        super::ATTR_HTTP_METHOD,
                        super::ATTR_HTTP_STATUS,
                        super::ATTR_ERROR_CODE,
                    ]
                    .contains(&key),
                    "{key} is outside the closed policy"
                );
            }
            assert!(span.events.is_empty() && span.links.is_empty());
            assert!(span.trace_state.is_empty());
            assert!(span.status.as_ref().is_none_or(|s| s.message.is_empty()));
            assert!(
                resource
                    .resource
                    .as_ref()
                    .is_none_or(|r| r.attributes.is_empty())
            );
            assert_eq!(
                resource.scope_spans[0]
                    .scope
                    .as_ref()
                    .map(|s| s.name.as_str()),
                Some(super::DIAGNOSTIC_SCOPE)
            );
        }
        let step = &staged[0].1;
        assert_eq!(
            attribute(step, "wyrd.diagnostic.subsystem").as_deref(),
            Some("verification")
        );
        assert_eq!(
            attribute(step, "error.type"),
            None,
            "an unstable error value is dropped"
        );
        let request = &staged[1].1;
        assert_eq!(
            attribute(request, "http.request.method").as_deref(),
            Some("POST")
        );
        assert_eq!(
            attribute(request, "http.response.status_code").as_deref(),
            Some("503")
        );
        assert_eq!(
            attribute(request, "wyrd.diagnostic.outcome").as_deref(),
            Some("error")
        );
        assert_eq!(
            attribute(request, "wyrd.diagnostic.projection_version").as_deref(),
            Some("1")
        );
        assert_eq!(attribute(request, "path"), None);
        assert_eq!(attribute(request, "http.route"), None);
    }

    /// Spans the operator did not sample, spans outside the catalog and
    /// everything below diagnostic work are not projected.
    #[test]
    fn ineligible_spans_are_not_projected() {
        assert!(
            serve(0.0, || {}).is_empty(),
            "an unsampled request is not projected"
        );
        let staged = serve(1.0, || {
            tracing::info_span!("gateway.gpt-4o-secret").in_scope(|| {});
            let work = super::diagnostic_work();
            work.in_scope(|| {
                tracing::info_span!("bifrost.gate.write")
                    .in_scope(|| tracing::info_span!("bifrost.scribe.write").in_scope(|| {}));
            });
        });
        let names: Vec<_> = staged.iter().map(|(_, span)| span.name.as_str()).collect();
        assert_eq!(names, ["request"]);
    }
}
