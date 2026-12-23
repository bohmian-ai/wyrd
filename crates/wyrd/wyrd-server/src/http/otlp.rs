//! OTLP/HTTP transport for the Wyrd trace collector.
//!
//! Wyrd is a drop-in OTLP backend over HTTP as well as gRPC: `POST /v1/traces`
//! accepts both `application/x-protobuf` (the OTLP default) and
//! `application/json` (OTLP protobuf-JSON), preflights the payload and constructs
//! the same fixed-capacity typed request the gRPC adapter uses. The typed
//! request and move-only decode owner then cross routing-only Gate; Scribe owns
//! catalog resolution, projection, binding, material admission, WAL durability,
//! visibility, and acknowledgment.
//!
//! Content-Type handling (shared by all three signals):
//! - `application/x-protobuf` → bounded wire preflight followed by direct,
//!   fixed-capacity generated-message construction.
//! - `application/json` → bounded schema-aware preflight followed by direct,
//!   exact-capacity generated-message construction.
//! - missing / unrecognized Content-Type → treated as protobuf, per the OTLP/HTTP
//!   spec, which defines `application/x-protobuf` as the default request encoding.
//!
//! The response is encoded in the request's encoding (protobuf bytes for a
//! protobuf request, JSON for a JSON request) and carries the OTLP
//! `Export*ServiceResponse`, including `partial_success` when spans were
//! rejected.
//!
//! Backpressure: [`bifrost_oracle::gate::IngestError::IngestBusy`] maps to HTTP `429`
//! (retryable), never to `partial_success` — no rows from a busy request are
//! written. The gRPC edge maps the same condition to gRPC
//! `RESOURCE_EXHAUSTED` (also retryable, per the OTLP spec's backpressure
//! guidance). Every other ingest failure maps to its stable `WYRD_VALA_*`
//! [`WyrdError`](wyrd_spec::error::WyrdError) and problem+json status. Authentication is enforced by the
//! `require_otlp_authenticated` layer on this router, which also accepts a
//! stock exporter's `x-wyrd-api-key` in place of an access token; the
//! [`Caller`] extractor then yields the credential-derived tenant/principal
//! (never wire-derived).
//!
//! `/v1/metrics` and `/v1/logs` share the same three-step shape as `/v1/traces`:
//! bounded adapter decode, owner-backed Gate routing
//! (`bifrost_oracle::gate::Gate::ingest_decoded_resource_metrics` /
//! `Gate::ingest_decoded_resource_logs`),
//! then a response encoded in the request's encoding with `partial_success` for
//! per-item rejections.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bifrost_oracle::contracts::DecodedOtlp;
use bifrost_oracle::gate::{
    AuthContext, IngestError, IngestOutcome, LogsOutcome, OtlpWireLimits, PreparedExport,
};
use bifrost_oracle::tables::logs::log_row_output_bytes;
use bifrost_oracle::tables::metrics::MetricOutputWidths;
use bifrost_oracle::tables::traces::SpanOutputWidths;
use serde::Serialize;
use std::sync::Arc;
use wyrd_server_otlp_codec::{
    DecodeBudget, DecodeError, DecodedLogs, DecodedTrace, decode_logs, decode_logs_json,
    decode_metrics_json, decode_metrics_protobuf, decode_trace, decode_trace_json,
    preflight_logs_json, preflight_logs_protobuf, preflight_metrics_json,
    preflight_metrics_protobuf, preflight_trace_json, preflight_trace_protobuf,
};
use wyrd_tonic::otlp::logs_input::LogInput;
use wyrd_tonic::otlp::logs_service::{ExportLogsServiceRequest, ExportLogsServiceResponse};
use wyrd_tonic::otlp::metrics_service::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use wyrd_tonic::otlp::trace_service::ExportTraceServiceResponse;
use wyrd_tonic::otlp::traces_input::TraceInput;
use wyrd_tonic::prost::Message;

use crate::state::AppState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_auth::Caller;
use wyrd_server_bifrost::ServerGate;
use wyrd_server_http::error::WyrdErrorResponse;
use wyrd_spec::error::WyrdProblem;

/// Authorize, attribute, and project one decoded trace export through
/// [`ServerGate::prepare_trace_input`].
///
/// # Errors
///
/// Returns authorization, attribution, or projection errors.
pub(crate) async fn prepare_decoded_trace(
    decoded: &DecodedTrace<'_>,
    gate: &ServerGate,
    auth: &AuthContext,
) -> Result<PreparedExport<IngestOutcome>, IngestError> {
    match decoded {
        DecodedTrace::Borrowed(input) => gate.prepare_trace_input(auth, input).await,
        DecodedTrace::Generated(request) => {
            gate.prepare_trace_input(auth, &TraceInput::from_generated(&request.resource_spans))
                .await
        }
    }
}

/// Authorize, attribute, and project one decoded logs export through
/// [`ServerGate::prepare_log_input`].
///
/// # Errors
///
/// Returns authorization, attribution, or projection errors.
pub(crate) async fn prepare_decoded_logs(
    decoded: &DecodedLogs<'_>,
    gate: &ServerGate,
    auth: &AuthContext,
) -> Result<PreparedExport<LogsOutcome>, IngestError> {
    match decoded {
        DecodedLogs::Borrowed(input) => gate.prepare_log_input(auth, input).await,
        DecodedLogs::Generated(request) => {
            gate.prepare_log_input(auth, &LogInput::from_generated(&request.resource_logs))
                .await
        }
    }
}

/// The OTLP signal type handled by a specific export endpoint.
///
/// Used to derive the physical Bifrost table name for per-signal error messages
/// so that `IngestBusy` / `IngressClosed` responses name the correct table
/// (`bifrost.traces.spans`, `bifrost.metrics.points`, `bifrost.logs.records`) rather
/// than always reporting the traces table.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OtlpSignal {
    /// Trace exports.
    Traces,
    /// Metric exports.
    Metrics,
    /// Log exports.
    Logs,
}

impl OtlpSignal {
    /// The fully-qualified Bifrost table name for this signal.
    fn table(self) -> &'static str {
        match self {
            Self::Traces => "bifrost.traces.spans",
            Self::Metrics => "bifrost.metrics.points",
            Self::Logs => "bifrost.logs.records",
        }
    }

    /// The decode budget of this signal under Gate's `limits`, charging the
    /// widths its table definition projects.
    pub(crate) fn budget(self, limits: OtlpWireLimits) -> DecodeBudget {
        let budget = DecodeBudget {
            request_bytes: limits.request_bytes,
            expanded_bytes: limits.expanded_bytes(),
            value_depth: limits.value_depth,
            row: 0,
            event: 0,
            link: 0,
            exemplar: 0,
        };
        match self {
            Self::Traces => {
                let widths = SpanOutputWidths::new();
                DecodeBudget {
                    row: widths.row,
                    event: widths.event,
                    link: widths.link,
                    ..budget
                }
            }
            Self::Metrics => {
                let widths = MetricOutputWidths::new();
                DecodeBudget {
                    row: widths.row,
                    exemplar: widths.exemplar,
                    ..budget
                }
            }
            Self::Logs => DecodeBudget {
                row: log_row_output_bytes(),
                ..budget
            },
        }
    }
}

/// Convert a codec refusal into Gate's ingest error, which owns the public
/// problem both transports render.
pub(crate) fn decode_refusal(error: DecodeError) -> IngestError {
    match error {
        DecodeError::Decode(detail) => IngestError::Decode(detail),
        DecodeError::PayloadTooLarge { bytes, limit } => {
            IngestError::PayloadTooLarge { bytes, limit }
        }
    }
}

/// OTLP protobuf request/response content type.
const CONTENT_TYPE_PROTOBUF: &str = "application/x-protobuf";
/// OTLP protobuf-JSON request/response content type.
const CONTENT_TYPE_JSON: &str = "application/json";

/// Wire encoding an OTLP/HTTP request declared, and that its response echoes.
///
/// The OTLP/HTTP spec defines `application/x-protobuf` as the default, so a
/// missing or unrecognized `Content-Type` decodes as protobuf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OtlpEncoding {
    /// `application/x-protobuf` — length-delimited prost message.
    Protobuf,
    /// `application/json` — OTLP protobuf-JSON.
    Json,
}

impl OtlpEncoding {
    /// Resolve the encoding from the request `Content-Type`, defaulting to
    /// protobuf per the OTLP/HTTP spec.
    fn from_headers(headers: &HeaderMap) -> Self {
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        // Match the media type, ignoring any `; charset=...` parameters.
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if media_type == CONTENT_TYPE_JSON {
            Self::Json
        } else {
            Self::Protobuf
        }
    }

    /// The response `Content-Type` header value for this encoding.
    fn response_content_type(self) -> &'static str {
        match self {
            Self::Protobuf => CONTENT_TYPE_PROTOBUF,
            Self::Json => CONTENT_TYPE_JSON,
        }
    }
}

/// Standalone OTLP/HTTP router for the `/v1` group.
///
/// Registers all three OTLP signal endpoints. Each is wired to its shared
/// decode→write core (`traces`/`metrics`/`logs`) with identical Content-Type
/// handling and `partial_success` semantics.
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(export_traces))
        .routes(routes!(export_metrics))
        .routes(routes!(export_logs))
}

/// Encode an OTLP response message in the request's `encoding` and attach the
/// matching `Content-Type`.
fn encode_response<T>(encoding: OtlpEncoding, message: &T) -> Response
where
    T: Message + Serialize,
{
    match encoding {
        OtlpEncoding::Protobuf => {
            let body = message.encode_to_vec();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF)],
                body,
            )
                .into_response()
        }
        OtlpEncoding::Json => {
            let mut response = Json(message).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static(encoding.response_content_type()),
            );
            response
        }
    }
}

/// `POST /v1/traces` — decode an OTLP trace export and write it through the
/// shared decode→write core.
///
/// Accepts protobuf and protobuf-JSON, replies in the request's encoding, and
/// surfaces per-span rejections as OTLP `partial_success`.
///
/// # Errors
///
/// Returns [`WyrdErrorResponse`] when Gate is unavailable, protobuf/JSON
/// preflight or fixed-capacity decode fails, decode ownership cannot be
/// reserved/adopted, Gate rejects routing or transport limits, or Scribe
/// rejects material admission or durable ingest.
#[tracing::instrument(
    name = "otlp.http.trace.export",
    skip_all,
    fields(tenant, encoding, accepted_spans, rejected_spans)
)]
#[utoipa::path(
    post,
    path = "/traces",
    request_body(content = Vec<u8>, content_type = "application/x-protobuf",
      description = "OTLP `ExportTraceServiceRequest`, protobuf or protobuf-JSON"),
    responses(
        (status = 200, description = "OTLP `ExportTraceServiceResponse`, encoded the way \
          the request was, carrying `partial_success` when spans were rejected",
         content_type = "application/x-protobuf"),
        (status = 400, description = "The export could not be decoded, or it touched more \
          than 32 time partitions of the table (WYRD_VALA_400_OTLP_REQUEST_MALFORMED)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token, its \
          `x-wyrd-api-key` (accepted on OTLP routes in place of an access token and verified on \
          every request) is not valid, or the token named no resolvable principal \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_API_KEY_INVALID, \
          WYRD_VALA_401_INGEST_AUTH, WYRD_VALA_401_PRINCIPAL_UNRESOLVED)", body = WyrdProblem),
        (status = 403, description = "The principal may not write this table, or its card scope \
          does not cover the export (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE, WYRD_VALA_403_BIFROST_CARD_SCOPE, \
          WYRD_VALA_403_CARD_UNRESOLVED)", body = WyrdProblem),
        (status = 404, description = "The destination table is not registered \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The export does not match the registered schema \
          (WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH)", body = WyrdProblem),
        (status = 413, description = "The frame or its decoded payload exceeds the ingest \
          bounds (WYRD_VALA_413_PAYLOAD_TOO_LARGE)",
         body = WyrdProblem),
        (status = 429, description = "Ingest is saturated; retry the whole export, none of it \
          was written (WYRD_VALA_429_INGEST_BUSY); or an exhausted tenant bifrost_ingress budget \
          rejects new appends, details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 500, description = "Ingest failed internally \
          (WYRD_VALA_500_BIFROST_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The writer is unavailable, or no verifier is configured \
          for the access token (WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem),
        (status = 507, description = "The write-ahead log is out of disk \
          (WYRD_VALA_507_WAL_DISK_FULL)", body = WyrdProblem)
    ),
    tag = "Observability"
)]
async fn export_traces(
    State(state): State<AppState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, WyrdErrorResponse> {
    tracing::Span::current().record("tenant", tracing::field::display(caller.data_tenant_id));
    let encoding = OtlpEncoding::from_headers(&headers);
    tracing::Span::current().record("encoding", tracing::field::debug(encoding));
    let auth = caller_auth_context(&caller);

    let bifrost = Arc::clone(&state.bifrost);
    let gate = bifrost.gate();
    let (owner, request) = match encoding {
        OtlpEncoding::Protobuf => {
            let (plan, counts) =
                preflight_trace_protobuf(&body, OtlpSignal::Traces.budget(gate.otlp_wire_limits()))
                    .map_err(decode_refusal)
                    .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let owner = gate
                .reserve_otlp_decode(plan.reservation_bytes())
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let decoded = decode_trace(&body, counts)
                .map_err(decode_refusal)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let prepared = prepare_decoded_trace(&decoded, gate, &auth)
                .await
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let wire_bytes = body.len();
            // The batch owns its data; release the wire before Scribe adopts
            // the decode owner.
            drop(body);
            let outcome = gate
                .dispatch_prepared(&auth, prepared, wire_bytes, owner)
                .await
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            return Ok(trace_response(encoding, &outcome));
        }
        OtlpEncoding::Json => {
            let plan = preflight_trace_json(
                &body,
                OtlpSignal::Traces.budget(bifrost.gate().otlp_wire_limits()),
            )
            .map_err(decode_refusal)
            .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let mut owner = bifrost
                .gate()
                .reserve_otlp_decode(plan.reservation_bytes())
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let scratch = owner
                .split_scratch(plan.scratch_bytes)
                .map_err(IngestError::from_scribe)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            let request = decode_trace_json(&body, plan.decode_bytes)
                .map_err(decode_refusal)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
            drop(scratch);
            (owner, request)
        }
    };
    let outcome = gate
        .ingest_decoded_resource_spans(&auth, DecodedOtlp::new(request, body.len(), owner))
        .await
        .map_err(|e| ingest_error_to_response(e, OtlpSignal::Traces))?;
    Ok(trace_response(encoding, &outcome))
}

/// Records one trace export's counts on the request span and encodes its
/// partial-success response.
fn trace_response(encoding: OtlpEncoding, outcome: &IngestOutcome) -> Response {
    tracing::Span::current().record("accepted_spans", outcome.accepted_spans);
    tracing::Span::current().record("rejected_spans", outcome.rejected_spans);
    let response = ExportTraceServiceResponse {
        partial_success: outcome.partial_success(),
    };
    encode_response(encoding, &response)
}

/// `POST /v1/metrics` — decode an OTLP metrics export and write it through the
/// shared decode→write core.
///
/// Accepts protobuf and protobuf-JSON, replies in the request's encoding, and
/// surfaces per-point rejections as OTLP `partial_success`.
///
/// # Errors
///
/// Returns [`WyrdErrorResponse`] when Gate is unavailable, protobuf/JSON
/// preflight or fixed-capacity decode fails, decode ownership cannot be
/// reserved/adopted, Gate rejects routing or transport limits, or Scribe
/// rejects material admission or durable ingest.
#[tracing::instrument(
    name = "otlp.http.metrics.export",
    skip_all,
    fields(tenant, encoding, accepted_points, rejected_points)
)]
#[utoipa::path(
    post,
    path = "/metrics",
    request_body(content = Vec<u8>, content_type = "application/x-protobuf",
      description = "OTLP `ExportMetricsServiceRequest`, protobuf or protobuf-JSON"),
    responses(
        (status = 200, description = "OTLP `ExportMetricsServiceResponse`, encoded the way \
          the request was, carrying `partial_success` when data points were rejected",
         content_type = "application/x-protobuf"),
        (status = 400, description = "The export could not be decoded, or it touched more \
          than 32 time partitions of the table (WYRD_VALA_400_OTLP_REQUEST_MALFORMED)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token, its \
          `x-wyrd-api-key` (accepted on OTLP routes in place of an access token and verified on \
          every request) is not valid, or the token named no resolvable principal \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_API_KEY_INVALID, \
          WYRD_VALA_401_INGEST_AUTH, WYRD_VALA_401_PRINCIPAL_UNRESOLVED)", body = WyrdProblem),
        (status = 403, description = "The principal may not write this table, or its card scope \
          does not cover the export (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE, WYRD_VALA_403_BIFROST_CARD_SCOPE, \
          WYRD_VALA_403_CARD_UNRESOLVED)", body = WyrdProblem),
        (status = 404, description = "The destination table is not registered \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The export does not match the registered schema \
          (WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH)", body = WyrdProblem),
        (status = 413, description = "The frame or its decoded payload exceeds the ingest \
          bounds (WYRD_VALA_413_PAYLOAD_TOO_LARGE)",
         body = WyrdProblem),
        (status = 429, description = "Ingest is saturated; retry the whole export, none of it \
          was written (WYRD_VALA_429_INGEST_BUSY); or an exhausted tenant bifrost_ingress budget \
          rejects new appends, details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 500, description = "Ingest failed internally \
          (WYRD_VALA_500_BIFROST_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The writer is unavailable, or no verifier is configured \
          for the access token (WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem),
        (status = 507, description = "The write-ahead log is out of disk \
          (WYRD_VALA_507_WAL_DISK_FULL)", body = WyrdProblem)
    ),
    tag = "Observability"
)]
async fn export_metrics(
    State(state): State<AppState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, WyrdErrorResponse> {
    tracing::Span::current().record("tenant", tracing::field::display(caller.data_tenant_id));
    let encoding = OtlpEncoding::from_headers(&headers);
    tracing::Span::current().record("encoding", tracing::field::debug(encoding));
    let auth = caller_auth_context(&caller);

    let bifrost = Arc::clone(&state.bifrost);
    let (owner, request) = match encoding {
        OtlpEncoding::Protobuf => {
            let plan = preflight_metrics_protobuf(
                &body,
                OtlpSignal::Metrics.budget(bifrost.gate().otlp_wire_limits()),
            )
            .map_err(decode_refusal)
            .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            let owner = bifrost
                .gate()
                .reserve_otlp_decode(plan.reservation_bytes())
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            let request = decode_metrics_protobuf(&body, plan)
                .map_err(decode_refusal)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            (owner, request)
        }
        OtlpEncoding::Json => {
            let plan = preflight_metrics_json(
                &body,
                OtlpSignal::Metrics.budget(bifrost.gate().otlp_wire_limits()),
            )
            .map_err(decode_refusal)
            .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            let mut owner = bifrost
                .gate()
                .reserve_otlp_decode(plan.reservation_bytes())
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            let scratch = owner
                .split_scratch(plan.scratch_bytes)
                .map_err(IngestError::from_scribe)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            let request: ExportMetricsServiceRequest =
                decode_metrics_json(&body, plan.decode_bytes)
                    .map_err(decode_refusal)
                    .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;
            drop(scratch);
            (owner, request)
        }
    };
    let outcome = bifrost
        .gate()
        .ingest_decoded_resource_metrics(&auth, DecodedOtlp::new(request, body.len(), owner))
        .await
        .map_err(|e| ingest_error_to_response(e, OtlpSignal::Metrics))?;

    tracing::Span::current().record("accepted_points", outcome.accepted_points);
    tracing::Span::current().record("rejected_points", outcome.rejected_points);

    let response = ExportMetricsServiceResponse {
        partial_success: outcome.partial_success(),
    };
    Ok(encode_response(encoding, &response))
}

/// `POST /v1/logs` — decode an OTLP logs export and write it through the shared
/// decode→write core.
///
/// Accepts protobuf and protobuf-JSON, replies in the request's encoding, and
/// surfaces per-record rejections as OTLP `partial_success`.
///
/// # Errors
///
/// Returns [`WyrdErrorResponse`] when Gate is unavailable, protobuf/JSON
/// preflight or fixed-capacity decode fails, decode ownership cannot be
/// reserved/adopted, Gate rejects routing or transport limits, or Scribe
/// rejects material admission or durable ingest.
#[tracing::instrument(
    name = "otlp.http.logs.export",
    skip_all,
    fields(tenant, encoding, accepted_records, rejected_records)
)]
#[utoipa::path(
    post,
    path = "/logs",
    request_body(content = Vec<u8>, content_type = "application/x-protobuf",
      description = "OTLP `ExportLogsServiceRequest`, protobuf or protobuf-JSON"),
    responses(
        (status = 200, description = "OTLP `ExportLogsServiceResponse`, encoded the way \
          the request was, carrying `partial_success` when log records were rejected",
         content_type = "application/x-protobuf"),
        (status = 400, description = "The export could not be decoded, or it touched more \
          than 32 time partitions of the table (WYRD_VALA_400_OTLP_REQUEST_MALFORMED)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token, its \
          `x-wyrd-api-key` (accepted on OTLP routes in place of an access token and verified on \
          every request) is not valid, or the token named no resolvable principal \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_API_KEY_INVALID, \
          WYRD_VALA_401_INGEST_AUTH, WYRD_VALA_401_PRINCIPAL_UNRESOLVED)", body = WyrdProblem),
        (status = 403, description = "The principal may not write this table, or its card scope \
          does not cover the export (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE, WYRD_VALA_403_BIFROST_CARD_SCOPE, \
          WYRD_VALA_403_CARD_UNRESOLVED)", body = WyrdProblem),
        (status = 404, description = "The destination table is not registered \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The export does not match the registered schema \
          (WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH)", body = WyrdProblem),
        (status = 413, description = "The frame or its decoded payload exceeds the ingest \
          bounds (WYRD_VALA_413_PAYLOAD_TOO_LARGE)",
         body = WyrdProblem),
        (status = 429, description = "Ingest is saturated; retry the whole export, none of it \
          was written (WYRD_VALA_429_INGEST_BUSY); or an exhausted tenant bifrost_ingress budget \
          rejects new appends, details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 500, description = "Ingest failed internally \
          (WYRD_VALA_500_BIFROST_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The writer is unavailable, or no verifier is configured \
          for the access token (WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem),
        (status = 507, description = "The write-ahead log is out of disk \
          (WYRD_VALA_507_WAL_DISK_FULL)", body = WyrdProblem)
    ),
    tag = "Observability"
)]
async fn export_logs(
    State(state): State<AppState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, WyrdErrorResponse> {
    tracing::Span::current().record("tenant", tracing::field::display(caller.data_tenant_id));
    let encoding = OtlpEncoding::from_headers(&headers);
    tracing::Span::current().record("encoding", tracing::field::debug(encoding));
    let auth = caller_auth_context(&caller);

    let bifrost = Arc::clone(&state.bifrost);
    let gate = bifrost.gate();
    let (owner, request) = match encoding {
        OtlpEncoding::Protobuf => {
            let (plan, counts) =
                preflight_logs_protobuf(&body, OtlpSignal::Logs.budget(gate.otlp_wire_limits()))
                    .map_err(decode_refusal)
                    .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let owner = gate
                .reserve_otlp_decode(plan.reservation_bytes())
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let decoded = decode_logs(&body, counts)
                .map_err(decode_refusal)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let prepared = prepare_decoded_logs(&decoded, gate, &auth)
                .await
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let wire_bytes = body.len();
            // The batch owns its data; release the wire before Scribe adopts
            // the decode owner.
            drop(body);
            let outcome = gate
                .dispatch_prepared(&auth, prepared, wire_bytes, owner)
                .await
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            return Ok(logs_response(encoding, &outcome));
        }
        OtlpEncoding::Json => {
            let plan = preflight_logs_json(
                &body,
                OtlpSignal::Logs.budget(bifrost.gate().otlp_wire_limits()),
            )
            .map_err(decode_refusal)
            .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let mut owner = bifrost
                .gate()
                .reserve_otlp_decode(plan.reservation_bytes())
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let scratch = owner
                .split_scratch(plan.scratch_bytes)
                .map_err(IngestError::from_scribe)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            let request: ExportLogsServiceRequest = decode_logs_json(&body, plan.decode_bytes)
                .map_err(decode_refusal)
                .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
            drop(scratch);
            (owner, request)
        }
    };
    let outcome = gate
        .ingest_decoded_resource_logs(&auth, DecodedOtlp::new(request, body.len(), owner))
        .await
        .map_err(|e| ingest_error_to_response(e, OtlpSignal::Logs))?;
    Ok(logs_response(encoding, &outcome))
}

/// Records one log export's counts on the request span and encodes its
/// partial-success response.
fn logs_response(encoding: OtlpEncoding, outcome: &LogsOutcome) -> Response {
    tracing::Span::current().record("accepted_records", outcome.accepted_records);
    tracing::Span::current().record("rejected_records", outcome.rejected_records);
    let response = ExportLogsServiceResponse {
        partial_success: outcome.partial_success(),
    };
    encode_response(encoding, &response)
}

/// Build the token-derived [`AuthContext`] for the shared ingest core.
///
/// Tenant, principal, and request id all come from the verified [`Caller`] — the
/// tenant is token-derived, never taken from the request body, so the HTTP and
/// gRPC transports preserve tenant isolation identically. OTLP carries its
/// deployment environment as the `deployment.environment.name` resource
/// attribute, so the context names none.
fn caller_auth_context(caller: &Caller) -> AuthContext {
    AuthContext {
        principal: caller.principal.clone(),
        tenant: caller.data_tenant_id,
        request_id: caller.request_id.clone(),
        delegation_chain: caller.delegation_chain.clone(),
        deployment_environment: None,
    }
}

/// Map an [`IngestError`] onto the single Gate-owned HTTP error projection.
///
/// The signal contributes only its physical table hint. Identity, HTTP status,
/// and the matching gRPC/ErrorInfo projection are selected by
/// [`IngestError::to_wyrd_error`], so OTLP endpoints cannot drift into a second
/// error taxonomy. An internal failure is reported here, once per response.
fn ingest_error_to_response(error: IngestError, signal: OtlpSignal) -> WyrdErrorResponse {
    error.report_internal_at_edge();
    WyrdErrorResponse::from(error.to_wyrd_error(signal.table()))
}

#[cfg(test)]
mod tests {
    use super::{OtlpEncoding, OtlpSignal, decode_refusal, ingest_error_to_response};
    use axum::http::{HeaderMap, StatusCode, header};
    use bifrost_oracle::gate::IngestError;
    use bifrost_oracle::gate::attribution::{log_card_uids, span_card_uids};
    use bifrost_oracle::limits::OTLP_WIRE_LIMITS;
    use bifrost_oracle::tables::logs::{log_row_output_bytes, project_log_input};
    use bifrost_oracle::tables::metrics::MetricOutputWidths;
    use bifrost_oracle::tables::traces::{SpanOutputWidths, project_trace_input};
    use wyrd_server_otlp_codec::{DecodeBudget, DecodeError, projection_fixtures};
    use wyrd_spec::vala::error::BifrostError;

    /// Prove a borrowed trace decode projects and attributes exactly like the
    /// generated decode of the same wire, under Gate's own budget.
    ///
    /// # Panics
    ///
    /// Panics when a fixture falls back or either projection differs.
    #[test]
    fn borrowed_trace_decode_projects_like_generated_decode() {
        let mut compared = 0;
        projection_fixtures::for_each_trace_input(
            OtlpSignal::Traces.budget(OTLP_WIRE_LIMITS),
            |generated, borrowed| {
                let (expected, expected_outcome) =
                    project_trace_input(generated, None, usize::MAX).expect("generated projects");
                let (batch, outcome) =
                    project_trace_input(borrowed, None, usize::MAX).expect("borrowed projects");
                assert_eq!(batch, expected);
                assert_eq!(outcome.accepted_spans, expected_outcome.accepted_spans);
                assert_eq!(outcome.rejected_spans, expected_outcome.rejected_spans);
                assert_eq!(
                    outcome.rejection_message,
                    expected_outcome.rejection_message
                );
                assert_eq!(span_card_uids(borrowed), span_card_uids(generated));
                compared += 1;
            },
        );
        assert_eq!(compared, 5, "every fixture is compared");
    }

    /// Prove a borrowed log decode projects and attributes exactly like the
    /// generated decode of the same wire, under Gate's own budget.
    ///
    /// # Panics
    ///
    /// Panics when a fixture falls back or either projection differs.
    #[test]
    fn borrowed_log_decode_projects_like_generated_decode() {
        let mut compared = 0;
        projection_fixtures::for_each_log_input(
            OtlpSignal::Logs.budget(OTLP_WIRE_LIMITS),
            |generated, borrowed| {
                let (expected, expected_outcome) =
                    project_log_input(generated, None, usize::MAX).expect("generated projects");
                let (batch, outcome) =
                    project_log_input(borrowed, None, usize::MAX).expect("borrowed projects");
                assert_eq!(batch, expected);
                assert_eq!(outcome.accepted_records, expected_outcome.accepted_records);
                assert_eq!(outcome.rejected_records, expected_outcome.rejected_records);
                assert_eq!(
                    outcome.rejection_message,
                    expected_outcome.rejection_message
                );
                assert_eq!(log_card_uids(borrowed), log_card_uids(generated));
                compared += 1;
            },
        );
        assert_eq!(compared, 4, "every fixture is compared");
    }

    /// Prove each signal's budget carries Gate's ceilings and its own table's
    /// widths, and zero for widths it does not project.
    ///
    /// # Panics
    ///
    /// Panics when a ceiling or width differs from its owner.
    #[test]
    fn budget_carries_gate_ceilings_and_table_widths() {
        let base = DecodeBudget {
            request_bytes: OTLP_WIRE_LIMITS.request_bytes,
            expanded_bytes: OTLP_WIRE_LIMITS.expanded_bytes(),
            value_depth: OTLP_WIRE_LIMITS.value_depth,
            row: 0,
            event: 0,
            link: 0,
            exemplar: 0,
        };
        let spans = SpanOutputWidths::new();
        assert_eq!(
            OtlpSignal::Traces.budget(OTLP_WIRE_LIMITS),
            DecodeBudget {
                row: spans.row,
                event: spans.event,
                link: spans.link,
                ..base
            }
        );
        let points = MetricOutputWidths::new();
        assert_eq!(
            OtlpSignal::Metrics.budget(OTLP_WIRE_LIMITS),
            DecodeBudget {
                row: points.row,
                exemplar: points.exemplar,
                ..base
            }
        );
        assert_eq!(
            OtlpSignal::Logs.budget(OTLP_WIRE_LIMITS),
            DecodeBudget {
                row: log_row_output_bytes(),
                ..base
            }
        );
        assert!(spans.row > 0 && points.row > 0 && log_row_output_bytes() > 0);
    }

    /// Prove a codec refusal keeps its detail and byte counts.
    ///
    /// # Panics
    ///
    /// Panics when a refusal changes kind or loses a field.
    #[test]
    fn codec_refusals_keep_their_detail_and_sizes() {
        assert!(matches!(
            decode_refusal(DecodeError::Decode("bad tag 7".to_owned())),
            IngestError::Decode(detail) if detail == "bad tag 7"
        ));
        assert!(matches!(
            decode_refusal(DecodeError::PayloadTooLarge { bytes: 9, limit: 4 }),
            IngestError::PayloadTooLarge { bytes: 9, limit: 4 }
        ));
    }

    /// Build request headers for an encoding-selection test.
    fn headers_with(content_type: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_str(content_type).expect("valid test header"),
        );
        headers
    }

    /// Verify OTLP's protobuf default when Content-Type is absent.
    #[test]
    fn missing_content_type_defaults_to_protobuf() {
        assert_eq!(
            OtlpEncoding::from_headers(&HeaderMap::new()),
            OtlpEncoding::Protobuf
        );
    }

    /// Verify JSON selection accepts media-type parameters and casing.
    #[test]
    fn json_content_type_selects_json() {
        assert_eq!(
            OtlpEncoding::from_headers(&headers_with("application/json")),
            OtlpEncoding::Json
        );
        assert_eq!(
            OtlpEncoding::from_headers(&headers_with("Application/JSON; charset=utf-8")),
            OtlpEncoding::Json
        );
    }

    /// Verify the explicit protobuf media type selects protobuf encoding.
    #[test]
    fn protobuf_content_type_selects_protobuf() {
        assert_eq!(
            OtlpEncoding::from_headers(&headers_with("application/x-protobuf")),
            OtlpEncoding::Protobuf
        );
    }

    /// Verify unrecognized media types fail closed to OTLP's protobuf default.
    #[test]
    fn unknown_content_type_defaults_to_protobuf() {
        assert_eq!(
            OtlpEncoding::from_headers(&headers_with("text/plain")),
            OtlpEncoding::Protobuf
        );
    }

    /// Verify Gate's busy identity renders as retryable HTTP 429.
    ///
    /// # Panics
    ///
    /// Panics when the rendered response status is not 429 Too Many Requests.
    #[test]
    fn writer_busy_maps_to_429() {
        let response = ingest_error_to_response(
            IngestError::IngestBusy {
                table: "bifrost.traces.spans".to_owned(),
            },
            OtlpSignal::Traces,
        );
        let status = axum::response::IntoResponse::into_response(response).status();
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    /// Verify endpoint-specific table context survives Gate's canonical projection.
    ///
    /// # Panics
    ///
    /// Panics when a signal's closed-ingress error is not `WriterUnavailable` or
    /// names a table other than that signal's physical table.
    #[test]
    fn writer_closed_table_name_is_per_signal() {
        for (signal, expected_table) in [
            (OtlpSignal::Traces, "bifrost.traces.spans"),
            (OtlpSignal::Metrics, "bifrost.metrics.points"),
            (OtlpSignal::Logs, "bifrost.logs.records"),
        ] {
            let wyrd_err = IngestError::IngressClosed.to_wyrd_error(signal.table());
            match wyrd_err {
                wyrd_spec::error::WyrdError::Vala {
                    error: BifrostError::WriterUnavailable { table },
                } => assert_eq!(table, expected_table),
                other => panic!("expected WriterUnavailable, got {other:?}"),
            }
        }
    }

    /// Verify every ingest condition keeps one catalog code and HTTP status.
    #[test]
    fn every_ingest_error_preserves_catalog_code_and_http_status() {
        use axum::response::IntoResponse;
        let cases = vec![
            (
                IngestError::Unauthenticated("x".to_owned()),
                "WYRD_VALA_401_INGEST_AUTH",
                401,
            ),
            (
                IngestError::RequestValidation("x".to_owned()),
                "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
                400,
            ),
            (
                IngestError::ReservedBuiltinWriteDenied {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE",
                403,
            ),
            (
                IngestError::CardScopeDenied,
                "WYRD_VALA_403_BIFROST_CARD_SCOPE",
                403,
            ),
            (
                IngestError::CardUnresolved {
                    card_ref: "c".to_owned(),
                },
                "WYRD_VALA_403_CARD_UNRESOLVED",
                403,
            ),
            (
                IngestError::PrincipalUnresolved,
                "WYRD_VALA_401_PRINCIPAL_UNRESOLVED",
                401,
            ),
            (
                IngestError::RbacDenied {
                    detail: "x".to_owned(),
                },
                "WYRD_PERMISSION_403_DENIED_RBAC",
                403,
            ),
            (
                IngestError::TableNotFound {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
                404,
            ),
            (
                IngestError::SchemaMismatch {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
                409,
            ),
            (
                IngestError::PayloadTooLarge { bytes: 2, limit: 1 },
                "WYRD_VALA_413_PAYLOAD_TOO_LARGE",
                413,
            ),
            (
                IngestError::IngressClosed,
                "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE",
                503,
            ),
            (
                IngestError::IngestBusy {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_429_INGEST_BUSY",
                429,
            ),
            (IngestError::WalDiskFull, "WYRD_VALA_507_WAL_DISK_FULL", 507),
            (
                IngestError::Decode("x".to_owned()),
                "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
                400,
            ),
            (
                IngestError::Internal("x".to_owned()),
                "WYRD_VALA_500_BIFROST_INTERNAL",
                500,
            ),
        ];
        for (error, code, status) in cases {
            let public = error.to_wyrd_error(OtlpSignal::Traces.table());
            assert_eq!(public.code(), code);
            assert_eq!(public.status(), status);
            assert_eq!(
                ingest_error_to_response(error, OtlpSignal::Traces)
                    .into_response()
                    .status()
                    .as_u16(),
                status
            );
        }
    }

    /// Verify table-not-found uses the catalog's 404 response.
    ///
    /// # Panics
    ///
    /// Panics when the rendered response status is not 404 Not Found.
    #[test]
    fn table_not_found_maps_to_404() {
        let response = ingest_error_to_response(
            IngestError::TableNotFound {
                table: "bifrost.traces.spans".to_owned(),
            },
            OtlpSignal::Traces,
        );
        let status = axum::response::IntoResponse::into_response(response).status();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Verify malformed OTLP requests retain the dedicated code and table.
    ///
    /// # Panics
    ///
    /// Panics when a decode or request-validation error is not
    /// `OtlpRequestMalformed` for `bifrost.traces.spans`, or its status or code
    /// differs from 400 and `WYRD_VALA_400_OTLP_REQUEST_MALFORMED`.
    #[test]
    fn decode_error_maps_to_400_with_signal_table_context() {
        for (variant, label) in [
            (
                IngestError::Decode("OTLP protobuf decode failed: eof".to_owned()),
                "Decode",
            ),
            (
                IngestError::RequestValidation("mismatched batch_id".to_owned()),
                "RequestValidation",
            ),
        ] {
            let wyrd_err = variant.to_wyrd_error(OtlpSignal::Traces.table());
            match &wyrd_err {
                wyrd_spec::error::WyrdError::Vala {
                    error: BifrostError::OtlpRequestMalformed { table, .. },
                } => assert_eq!(table, "bifrost.traces.spans", "{label} table context"),
                other => panic!("{label}: expected OtlpRequestMalformed, got {other:?}"),
            }
            assert_eq!(wyrd_err.status(), 400);
            assert_eq!(wyrd_err.code(), "WYRD_VALA_400_OTLP_REQUEST_MALFORMED");
        }
    }

    /// Verify malformed metrics requests use the metrics physical table.
    ///
    /// # Panics
    ///
    /// Panics when the error is not `OtlpRequestMalformed` naming
    /// `bifrost.metrics.points`.
    #[test]
    fn metrics_decode_error_names_metrics_table() {
        let wyrd_err =
            IngestError::Decode("bad bytes".to_owned()).to_wyrd_error(OtlpSignal::Metrics.table());
        match wyrd_err {
            wyrd_spec::error::WyrdError::Vala {
                error: BifrostError::OtlpRequestMalformed { table, .. },
            } => assert_eq!(table, "bifrost.metrics.points"),
            other => panic!("expected OtlpRequestMalformed, got {other:?}"),
        }
    }

    /// Verify malformed logs requests use the logs physical table.
    ///
    /// # Panics
    ///
    /// Panics when the error is not `OtlpRequestMalformed` naming
    /// `bifrost.logs.records`.
    #[test]
    fn logs_decode_error_names_logs_table() {
        let wyrd_err =
            IngestError::Decode("bad bytes".to_owned()).to_wyrd_error(OtlpSignal::Logs.table());
        match wyrd_err {
            wyrd_spec::error::WyrdError::Vala {
                error: BifrostError::OtlpRequestMalformed { table, .. },
            } => assert_eq!(table, "bifrost.logs.records"),
            other => panic!("expected OtlpRequestMalformed, got {other:?}"),
        }
    }
}
