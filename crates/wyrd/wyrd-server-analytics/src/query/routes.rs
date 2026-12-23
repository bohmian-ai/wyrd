//! Axum adapters for the query service functions.
//!
//! Query route adapters.

use std::io;

use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use bifrost_oracle::oracle::OracleQueryStream;
use bytes::BytesMut;
use futures_util::StreamExt;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{
    BifrostQueryRequest, CancelRunningQueryResponse, ListRunningQueriesResponse,
    RunningQuerySummary, ValidatePredicateRequest, ValidatePredicateResponse,
};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::query_profile::QueryProfileHistoryEntry;
use wyrd_tonic::frame_codec::FrameEncoder;
use wyrd_tonic::prost::Message as _;

use crate::query::service;
use crate::state::AnalyticsState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_http::TenantKey;
use wyrd_server_http::error::WyrdErrorResponse;
use wyrd_server_http::middleware::edge_timeout::EdgeTimer;
use wyrd_server_http::middleware::metrics::RequestArrival;

/// Content type of the length-delimited Bifrost query frame stream.
const QUERY_STREAM_CONTENT_TYPE: &str = "application/vnd.wyrd.bifrost-query-stream";

/// Closed failure classification for the shared HTTP query body boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryBodyFailure {
    /// Oracle could not produce the next logical frame.
    OracleStream,
    /// The logical frame could not be encoded for the HTTP body.
    FrameEncoding,
}

impl QueryBodyFailure {
    /// Returns the static diagnostic value emitted without request data.
    const fn diagnostic(self) -> &'static str {
        match self {
            Self::OracleStream => "oracle_stream",
            Self::FrameEncoding => "frame_encoding",
        }
    }
}

/// Logs one scrubbed body-boundary failure and retains its cause for Axum.
///
/// The tracing event accepts only the closed static failure classification.
/// Dynamic error text is carried solely by the returned [`io::Error`], so SQL,
/// payload, credential, caller, and tenant data cannot become event fields.
fn query_body_error(failure: QueryBodyFailure, error: impl std::fmt::Display) -> io::Error {
    tracing::error!(
        failure = failure.diagnostic(),
        "Oracle HTTP response body failed"
    );
    io::Error::other(error.to_string())
}

/// Encodes one production Oracle frame through the shared HTTP body boundary.
///
/// # Errors
///
/// Returns an IO error when Oracle frame production or protobuf encoding
/// fails. Both production and fault-injected transports call this function.
fn encode_query_frame(
    frame: Result<wyrd_spec::vala::api::QueryStreamFrame, BifrostError>,
) -> Result<Bytes, io::Error> {
    let frame = frame.map_err(|error| query_body_error(QueryBodyFailure::OracleStream, error))?;
    FrameEncoder::encode(&wyrd_tonic::wyrd::v1::QueryStreamFrame::from(frame))
        .map(Bytes::from)
        .map_err(|error| query_body_error(QueryBodyFailure::FrameEncoding, error))
}

/// Encodes all already-settled frames into one contiguous `Bytes` buffer while
/// recording their outcome on `timing`.
///
/// # Errors
///
/// Returns a scrubbed [`io::Error`] when protobuf encoding fails.
fn encode_settled_frames(
    frames: Vec<wyrd_spec::vala::api::QueryStreamFrame>,
    timing: &mut QueryTiming,
) -> Result<Bytes, io::Error> {
    let mut encoded = Vec::with_capacity(frames.len());
    let mut total_len = 0_usize;
    for frame in frames {
        timing.observe_frame(&frame);
        let proto = wyrd_tonic::wyrd::v1::QueryStreamFrame::from(frame);
        let len = proto.encoded_len();
        total_len = total_len.saturating_add(wyrd_tonic::prost::length_delimiter_len(len) + len);
        encoded.push(proto);
    }
    let mut buf = BytesMut::with_capacity(total_len);
    for proto in &encoded {
        proto
            .encode_length_delimited(&mut buf)
            .map_err(|error| query_body_error(QueryBodyFailure::FrameEncoding, error))?;
    }
    Ok(buf.freeze())
}

/// Builds a `200 OK` HTTP query response with the canonical stream headers.
fn build_query_response(schema_fingerprint: String, deadline_ms: i64, body: Body) -> Response {
    match Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, QUERY_STREAM_CONTENT_TYPE)
        .header("x-wyrd-schema-fingerprint", schema_fingerprint)
        .header("x-wyrd-query-deadline-ms", deadline_ms)
        .body(body)
    {
        Ok(response) => response,
        Err(error) => query_error_response(WyrdError::Internal {
            message: "failed to build query response".to_owned(),
            details: serde_json::json!({ "detail": error.to_string() }),
        }),
    }
}

/// Coalesces already-settled query frames into a single `Content-Length` HTTP
/// response body (`Body::from(Bytes)`), emitting exact canonical wire bytes in
/// one write without chunked framing or an `async_stream` state machine.
fn settled_query_response(
    schema_fingerprint: String,
    deadline_ms: i64,
    frames: Vec<wyrd_spec::vala::api::QueryStreamFrame>,
    mut timing: QueryTiming,
) -> Response {
    let body = match encode_settled_frames(frames, &mut timing) {
        Ok(bytes) => Body::from(bytes),
        Err(error) => Body::from_stream(futures_util::stream::once(std::future::ready(Err::<
            Bytes,
            io::Error,
        >(
            error
        )))),
    };
    build_query_response(schema_fingerprint, deadline_ms, body)
}

/// One public query's server timing, recorded once through
/// [`wyrd_benchmark::record_timing`] at boundary `bifrost.query` when
/// dropped: from its HTTP arrival through the handoff of its terminal frame
/// to the response body, or through its refusal.
///
/// The outcome is `success` or `failed` from the terminal frame, `failed`
/// for a late stream error, `rejected` for a refusal before the stream, and
/// `cancelled` for a body dropped before its terminal. A query without an
/// arrival records nothing.
struct QueryTiming {
    /// The request span whose benchmark classification the timing takes.
    parent: tracing::Span,
    /// When the request reached the server.
    arrival: Option<std::time::Instant>,
    /// The outcome recorded on drop.
    outcome: &'static str,
}

impl QueryTiming {
    /// Starts the timing of a query that arrived at `arrival`, under the
    /// current span; without benchmark timing it holds neither, so it
    /// records nothing.
    fn new(arrival: Option<RequestArrival>) -> Self {
        let enabled = wyrd_benchmark::enabled();
        Self {
            parent: if enabled {
                tracing::Span::current()
            } else {
                tracing::Span::none()
            },
            arrival: arrival.filter(|_| enabled).map(RequestArrival::instant),
            outcome: "cancelled",
        }
    }

    /// Notes the outcome `frame` settles, if it is a terminal or an error.
    fn observe(&mut self, frame: &Result<wyrd_spec::vala::api::QueryStreamFrame, BifrostError>) {
        match frame {
            Ok(frame) => self.observe_frame(frame),
            Err(_) => self.outcome = "failed",
        }
    }

    /// Notes the outcome of one decoded `frame`, if it is a terminal frame.
    fn observe_frame(&mut self, frame: &wyrd_spec::vala::api::QueryStreamFrame) {
        use wyrd_spec::vala::api::{QueryStreamFrame, QueryTerminalOutcome};
        if let QueryStreamFrame::Terminal(terminal) = frame {
            self.outcome = if terminal.outcome == QueryTerminalOutcome::Success {
                "success"
            } else {
                "failed"
            };
        }
    }
}

impl Drop for QueryTiming {
    /// Records the timing with the outcome observed so far.
    fn drop(&mut self) {
        if let Some(arrival) = self.arrival {
            wyrd_benchmark::record_timing(
                &self.parent,
                "bifrost.query",
                self.outcome,
                arrival.elapsed(),
                None,
            );
        }
    }
}

/// Standalone query router for the `/v1` group.
pub fn router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(sync_query))
        .routes(routes!(list_running_queries))
        .routes(routes!(get_running_query, cancel_running_query))
        .routes(routes!(get_query_profile))
        .routes(routes!(validate_predicate))
        .with_state(state)
}

#[utoipa::path(
    post,
    path = "/query/predicate",
    request_body = ValidatePredicateRequest,
    responses(
        (status = 200, description = "The predicate is valid for this table; its normalized \
          text", body = ValidatePredicateResponse),
        (status = 400, description = "The body does not decode, the namespace is unknown, or \
          the predicate is outside the permitted grammar, names a column the table does not \
          have, or exceeds 8 KiB (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not query Bifrost, or not this table \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No table of that name exists in this tenant \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "This server carries no catalog, or no verifier is \
          configured for the access token (WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Validates one `WHERE` predicate over a Bifrost table without running a query.
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` when the body does not decode as a
/// `ValidatePredicateRequest`; otherwise the authorization, catalog, or
/// predicate errors of [`service::validate_predicate`].
///
/// The `vala.query.validate_predicate` span skips state, the caller's
/// credentials, and the body, so the predicate never enters a trace.
#[tracing::instrument(name = "vala.query.validate_predicate", level = "debug", skip_all)]
pub async fn validate_predicate(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<ValidatePredicateRequest>, JsonRejection>,
) -> Result<Json<ValidatePredicateResponse>, WyrdErrorResponse> {
    let Json(body) = body.map_err(|rejection| WyrdError::Validation {
        message: "the body does not decode as a ValidatePredicateRequest".to_owned(),
        details: serde_json::json!({ "field": "body", "reason": rejection.body_text() }),
    })?;
    service::validate_predicate(&state, &caller, body)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    get,
    path = "/query/running",
    responses(
        (status = 200, description = "Active queries", body = ListRunningQueriesResponse),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not drive query lifecycle \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "The query's owner moved while the request was in \
          flight (WYRD_VALA_409_RUNNING_QUERY_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The query-control or Oracle role is unavailable, or \
          no verifier is configured for the access token \
          (WYRD_VALA_503_RUNNING_QUERY_CONTROL_UNAVAILABLE, WYRD_VALA_503_ORACLE_ROLE_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other query refusal, each carrying its own \
          stable code (WYRD_VALA_429_QUERY_QUEUE_FULL, WYRD_VALA_429_QUERY_ADMISSION_REJECTED, \
          WYRD_VALA_422_QUERY_MEMORY_REQUEST_TOO_LARGE, WYRD_VALA_413_QUERY_RESULT_TOO_LARGE, \
          WYRD_VALA_504_QUERY_TIMEOUT, WYRD_VALA_500_QUERY_EXECUTION_FAILED)",
         body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Lists active queries for the authenticated tenant.
///
/// Cancelling the handler future abandons the pending owner lookup without
/// creating durable lifecycle state.
///
/// # Errors
///
/// Returns structured authorization, audit, role-availability, or owner-control errors.
pub async fn list_running_queries(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<ListRunningQueriesResponse>, WyrdErrorResponse> {
    service::list_running_queries(&state, &caller)
        .await
        .map(|queries| Json(ListRunningQueriesResponse { queries }))
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    get,
    path = "/query/{request_id}",
    params(("request_id" = String, Path, description = "Canonical query request ID")),
    responses(
        (status = 200, description = "Active query", body = RunningQuerySummary),
        (status = 400, description = "The request identifier is not a canonical Wyrd request \
          ID (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not drive query lifecycle \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No active query of that identifier is visible to this \
          tenant (WYRD_VALA_404_RUNNING_QUERY_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "The query's owner moved while the request was in \
          flight (WYRD_VALA_409_RUNNING_QUERY_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The query-control or Oracle role is unavailable, or \
          no verifier is configured for the access token \
          (WYRD_VALA_503_RUNNING_QUERY_CONTROL_UNAVAILABLE, WYRD_VALA_503_ORACLE_ROLE_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other query refusal, each carrying its own \
          stable code (WYRD_VALA_429_QUERY_QUEUE_FULL, WYRD_VALA_429_QUERY_ADMISSION_REJECTED, \
          WYRD_VALA_422_QUERY_MEMORY_REQUEST_TOO_LARGE, WYRD_VALA_413_QUERY_RESULT_TOO_LARGE, \
          WYRD_VALA_504_QUERY_TIMEOUT, WYRD_VALA_500_QUERY_EXECUTION_FAILED)",
         body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Returns one active query for the authenticated tenant.
///
/// Cancelling the handler future abandons the pending owner lookup without
/// changing the active query.
///
/// # Errors
///
/// Returns structured request-ID validation, authorization, audit,
/// role-availability, not-found, or owner-conflict errors.
pub async fn get_running_query(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, request_id)): Path<(TenantKey, String)>,
) -> Result<Json<RunningQuerySummary>, WyrdErrorResponse> {
    let request_id = RequestId::parse(&request_id).map_err(|error| {
        WyrdErrorResponse::from(WyrdError::Validation {
            message: "request_id is invalid".to_owned(),
            details: serde_json::json!({"field": "request_id", "reason": error.to_string()}),
        })
    })?;
    service::get_running_query(&state, &caller, request_id)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    get,
    path = "/query/profiles/{request_id}",
    params(("request_id" = String, Path, description = "Canonical request ID of a profiled query")),
    responses(
        (status = 200, description = "The retained executed profile; the query is not run \
          again", body = QueryProfileHistoryEntry),
        (status = 400, description = "The request identifier is not a canonical Wyrd request \
          ID (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not query Bifrost, did not create the \
          query and holds no audit:read history authority, or no longer holds a source \
          permission the query relied on (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No profile of that request is retained in this tenant's \
          history window (WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Query history cannot be read now \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, WYRD_VALA_503_ORACLE_ROLE_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Reopens one profiled query's executed profile from query history.
///
/// # Errors
///
/// Returns request-ID validation errors and the errors of
/// [`service::get_query_profile`].
#[tracing::instrument(name = "vala.query.profile.get", level = "debug", skip_all)]
pub async fn get_query_profile(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, request_id)): Path<(TenantKey, String)>,
) -> Result<Json<QueryProfileHistoryEntry>, WyrdErrorResponse> {
    let request_id = RequestId::parse(&request_id).map_err(|error| {
        WyrdErrorResponse::from(WyrdError::Validation {
            message: "request_id is invalid".to_owned(),
            details: serde_json::json!({"field": "request_id", "reason": error.to_string()}),
        })
    })?;
    service::get_query_profile(&state, &caller, request_id)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    delete,
    path = "/query/{request_id}",
    params(("request_id" = String, Path, description = "Canonical query request ID")),
    responses(
        (status = 200, description = "Cancellation accepted", body = CancelRunningQueryResponse),
        (status = 400, description = "The request identifier is not a canonical Wyrd request \
          ID (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not drive query lifecycle \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No active query of that identifier is visible to this \
          tenant (WYRD_VALA_404_RUNNING_QUERY_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "The query's owner moved while the request was in \
          flight (WYRD_VALA_409_RUNNING_QUERY_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The query-control or Oracle role is unavailable, or \
          no verifier is configured for the access token \
          (WYRD_VALA_503_RUNNING_QUERY_CONTROL_UNAVAILABLE, WYRD_VALA_503_ORACLE_ROLE_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other query refusal, each carrying its own \
          stable code (WYRD_VALA_429_QUERY_QUEUE_FULL, WYRD_VALA_429_QUERY_ADMISSION_REJECTED, \
          WYRD_VALA_422_QUERY_MEMORY_REQUEST_TOO_LARGE, WYRD_VALA_413_QUERY_RESULT_TOO_LARGE, \
          WYRD_VALA_504_QUERY_TIMEOUT, WYRD_VALA_500_QUERY_EXECUTION_FAILED)",
         body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Requests idempotent cancellation for one active query in the authenticated tenant.
///
/// Once an owner accepts cancellation, dropping this handler future does not
/// undo that server-side lifecycle transition.
///
/// # Errors
///
/// Returns structured request-ID validation, authorization, audit,
/// role-availability, not-found, or owner-conflict errors.
pub async fn cancel_running_query(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, request_id)): Path<(TenantKey, String)>,
) -> Result<Json<CancelRunningQueryResponse>, WyrdErrorResponse> {
    let request_id = RequestId::parse(&request_id).map_err(|error| {
        WyrdErrorResponse::from(WyrdError::Validation {
            message: "request_id is invalid".to_owned(),
            details: serde_json::json!({"field": "request_id", "reason": error.to_string()}),
        })
    })?;
    service::cancel_running_query(&state, &caller, request_id)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    post,
    path = "/query",
    request_body = BifrostQueryRequest,
    responses(
        (
            status = 200,
            description = "Length-delimited protobuf QueryStreamFrame stream",
            content_type = "application/vnd.wyrd.bifrost-query-stream",
            body = Vec<u8>,
            headers(
                (
                    "x-wyrd-schema-fingerprint" = String,
                    description = "Hex SHA-256 fingerprint of the response schema"
                )
            )
        ),
        (status = 400, description = "The statement is not admissible Bifrost SQL \
          (WYRD_VALA_400_QUERY_INVALID_SQL, WYRD_QUERY_400_INVALID_SYNTAX, \
          WYRD_QUERY_400_TOO_COMPLEX, WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not query, or a peer presented \
          unacceptable credentials (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_QUERY_PEER_SECURITY)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The Oracle role is unavailable, visibility could not be \
          resolved, no verifier is configured for \
          the access token, or the admitted query exhausted its execution memory and \
          must not be retried unchanged (WYRD_VALA_503_ORACLE_ROLE_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_RESOURCES_EXHAUSTED, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other query refusal, each carrying its own \
          stable code (WYRD_VALA_429_QUERY_QUEUE_FULL, WYRD_VALA_429_QUERY_ADMISSION_REJECTED, \
          WYRD_VALA_422_QUERY_MEMORY_REQUEST_TOO_LARGE, WYRD_VALA_413_QUERY_RESULT_TOO_LARGE, \
          WYRD_VALA_504_QUERY_TIMEOUT, WYRD_VALA_500_QUERY_EXECUTION_FAILED)",
         body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Streams one authenticated SQL query as canonical protobuf frames.
///
/// Body collection, authentication, and admission are bounded by the server
/// request timeout; once the query is dispatched, its own deadline governs.
/// The query's server time, arrival through terminal handoff or refusal, is
/// recorded once by [`QueryTiming`].
pub async fn sync_query(
    State(state): State<AnalyticsState>,
    headers: axum::http::HeaderMap,
    edge_timer: Option<Extension<EdgeTimer>>,
    arrival: Option<Extension<RequestArrival>>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Json(body): Json<BifrostQueryRequest>,
) -> Response {
    let mut timing = QueryTiming::new(arrival.map(|Extension(arrival)| arrival));
    let edge_timer = edge_timer.map(|Extension(timer)| timer);
    let inbound_trace_id = wyrd_telemetry::inbound_context(&headers).map(|ctx| ctx.trace_id);
    let result = match service::stream_query_http(
        state.clone(),
        caller,
        body,
        edge_timer.as_ref(),
        inbound_trace_id,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            timing.outcome = "rejected";
            return query_error_response(error);
        }
    };
    match result {
        service::HttpQueryStream::Settled {
            schema_fingerprint,
            deadline_ms,
            frames,
        } => settled_query_response(schema_fingerprint, deadline_ms, frames, timing),
        service::HttpQueryStream::Streaming {
            stream,
            #[cfg(any(test, feature = "test-support"))]
            fault,
        } => {
            #[cfg(any(test, feature = "test-support"))]
            let (fault, stall, capture) = match fault {
                Some(claimed) => (Some(claimed.fault), claimed.stall, claimed.capture),
                None => (None, None, None),
            };
            // Passive: the capture reads this query's probe and returns the stream
            // untouched to its real caller, so the body below sees no fault at all.
            #[cfg(any(test, feature = "test-support"))]
            if let Some(capture) = capture {
                capture.bind(stream.resource_probe_for_test());
            }
            #[cfg(not(any(test, feature = "test-support")))]
            let fault = None;
            #[cfg(not(any(test, feature = "test-support")))]
            let stall = None;
            query_stream_response_with_fault(stream, fault, stall, timing)
        }
    }
}

/// Converts an admitted Oracle stream into the stable HTTP frame transport.
///
/// The body pulls exactly one logical frame at a time, preserving downstream
/// backpressure. Dropping the body drops Oracle's stream guards and propagates
/// cancellation without a buffering task.
///
/// # Errors
///
/// Frame encoding and late Oracle errors surface as body-stream IO failures;
/// response construction failures return the stable internal problem response.
#[cfg(any(test, feature = "test-support"))]
pub fn query_stream_response(result: OracleQueryStream) -> Response {
    query_stream_response_with_fault(result, None, None, QueryTiming::new(None))
}

/// Drop guard notifying test waiters after the stalled body releases its stream.
#[cfg(any(test, feature = "test-support"))]
struct QueryBodyDropNotifier {
    /// Shared lifecycle state paired with the scheduled stall.
    stall: Option<std::sync::Arc<wyrd_server_bifrost::QueryStreamStall>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for QueryBodyDropNotifier {
    /// Publishes response-owner release after later-declared stream state drops.
    fn drop(&mut self) {
        if let Some(stall) = &self.stall {
            stall.mark_dropped();
        }
    }
}

/// Converts an admitted Oracle stream into HTTP frames, optionally truncating
/// one test-tier response after its schema or first batch.
///
/// The truncation is claimed atomically before the body starts and is never
/// represented on the public request or response contract. Dropping the body
/// still drops the original Oracle frame stream and its admission guards.
#[cfg(any(test, feature = "test-support"))]
fn query_stream_response_with_fault(
    result: OracleQueryStream,
    fault: Option<wyrd_server_bifrost::QueryStreamFault>,
    stall: Option<std::sync::Arc<wyrd_server_bifrost::QueryStreamStall>>,
    mut timing: QueryTiming,
) -> Response {
    let schema_fingerprint = result.schema_fingerprint.clone();
    let deadline_ms = result.deadline_ms;
    if let Some(stall) = &stall {
        stall.bind_resource_probe(result.resource_probe_for_test());
    }
    let body = Body::from_stream(async_stream::stream! {
        let _drop_notifier = QueryBodyDropNotifier { stall: stall.clone() };
        let mut stream = Some(result);
        let mut emitted = 0_u8;
        while let Some(frame) = match stream.as_mut() {
            Some(query) => query.frames.next().await,
            None => None,
        } {
            timing.observe(&frame);
            let frame = encode_query_frame(frame);
            yield frame;
            emitted = emitted.saturating_add(1);
            match fault {
                Some(wyrd_server_bifrost::QueryStreamFault::EofAfterSchema) if emitted >= 1 => {
                    if let Some(query) = stream.take() {
                        query.cancel().await;
                    }
                    return;
                }
                Some(wyrd_server_bifrost::QueryStreamFault::EofAfterBatch) if emitted >= 2 => {
                    if let Some(query) = stream.take() {
                        query.cancel().await;
                    }
                    return;
                }
                Some(wyrd_server_bifrost::QueryStreamFault::StallAfterSchema) if emitted >= 1 => {
                    if let Some(stall) = &stall {
                        stall.mark_entered();
                        std::future::pending::<()>().await;
                    }
                    return;
                }
                _ => {}
            }
        }
    });

    build_query_response(schema_fingerprint, deadline_ms, body)
}

#[cfg(not(any(test, feature = "test-support")))]
fn query_stream_response_with_fault(
    result: OracleQueryStream,
    _fault: Option<()>,
    _stall: Option<()>,
    mut timing: QueryTiming,
) -> Response {
    let schema_fingerprint = result.schema_fingerprint;
    let deadline_ms = result.deadline_ms;
    let mut frames = result.frames;
    let body = Body::from_stream(async_stream::stream! {
        while let Some(frame) = frames.next().await {
            timing.observe(&frame);
            let frame = encode_query_frame(frame);
            yield frame;
        }
    });
    build_query_response(schema_fingerprint, deadline_ms, body)
}

/// Renders pre-stream query errors and marks unavailable roles retryable.
///
/// An admitted query that exhausted its execution memory is also 503 but gets
/// no `Retry-After`: retrying it unchanged meets the same limit.
pub fn query_error_response(error: WyrdError) -> Response {
    let retryable = error.status() == 503
        && error.code() != wyrd_spec::vala::error::BifrostError::QueryResourcesExhausted.code();
    let mut response = WyrdErrorResponse::from(error).into_response();
    if retryable {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("1"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::body::Body;
    use http_body_util::BodyExt;
    use wyrd_runtime::permission::{Permission, PermissionSet};
    use wyrd_runtime::{Principal, PrincipalKind};
    use wyrd_server_auth::Caller;
    use wyrd_spec::auth::PrincipalId;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{
        QueryBatchFrame, QuerySchemaFrame, QuerySource, QueryStreamFrame, QueryTerminalFrame,
        QueryTerminalOutcome, SourceCompletion, SourceCompletionOutcome,
    };
    use wyrd_tonic::frame_codec::FrameDecoder;

    use super::*;

    /// Arrow IPC end-of-stream delta carried by every non-failed terminal.
    const EOS: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0];

    /// HTTP lifecycle contracts expose only the owner tenant and idempotent cancellation.
    #[test]
    fn running_query_controls_are_tenant_scoped() {
        let owner = wyrd_spec::DataTenantId::new_v7();
        let other = wyrd_spec::DataTenantId::new_v7();
        let request_id = RequestId::now_v7();
        let registry = bifrost_oracle::oracle::RunningQueryRegistry::new();
        assert!(registry.insert(wyrd_server_bifrost::running_entry(
            owner,
            request_id.clone(),
        )));
        assert_eq!(registry.list(owner).len(), 1);
        assert!(registry.list(other).is_empty());
        assert!(registry.cancel(other, &request_id).is_none());
        let first = registry.cancel(owner, &request_id).expect("owner cancels");
        let second = registry
            .cancel(owner, &request_id)
            .expect("owner cancellation is idempotent");
        assert!(first.cancellation_started);
        assert!(!second.cancellation_started);
        let summary = registry.list(owner).pop().expect("summary retained");
        let json = serde_json::to_value(summary).expect("summary serializes");
        assert!(json.get("sql").is_none());
        assert!(json.get("parameters").is_none());
        assert!(json.get("results").is_none());
        let response =
            query_error_response(wyrd_spec::vala::error::BifrostError::RunningQueryNotFound.into());
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = wyrd_runtime::runtime().block_on(async {
            response
                .into_body()
                .collect()
                .await
                .expect("not-found body")
                .to_bytes()
        });
        let problem: serde_json::Value =
            serde_json::from_slice(&body).expect("not-found problem JSON");
        assert_eq!(
            problem.get("code").and_then(serde_json::Value::as_str),
            Some("WYRD_VALA_404_RUNNING_QUERY_NOT_FOUND")
        );
        assert!(!String::from_utf8_lossy(&body).contains(request_id.as_str()));
    }

    /// Proves both route configurations share one scrubbed failure boundary.
    #[tokio::test]
    async fn query_body_failures_use_shared_scrubbed_boundary() {
        assert_eq!(QueryBodyFailure::OracleStream.diagnostic(), "oracle_stream");
        assert_eq!(
            QueryBodyFailure::FrameEncoding.diagnostic(),
            "frame_encoding"
        );
        let secret = "SELECT secret FROM tenant_private";
        let error = query_body_error(QueryBodyFailure::OracleStream, secret);
        assert_eq!(error.to_string(), secret);
        assert!(!QueryBodyFailure::OracleStream.diagnostic().contains(secret));

        let frames = futures_util::stream::iter([Err(
            wyrd_spec::vala::error::BifrostError::QueryExecutionFailed,
        )]);
        let response = query_stream_response(OracleQueryStream::test_new(
            "abcd".to_owned(),
            Box::pin(frames),
            tokio_util::sync::CancellationToken::new(),
        ));
        assert!(response.into_body().collect().await.is_err());
    }

    /// Builds the complete three-tier source set every successful terminal carries.
    fn complete_sources() -> Vec<SourceCompletion> {
        vec![
            SourceCompletion {
                source: QuerySource::Iceberg,
                outcome: SourceCompletionOutcome::Complete,
            },
            SourceCompletion {
                source: QuerySource::HotSealed,
                outcome: SourceCompletionOutcome::Complete,
            },
            SourceCompletion {
                source: QuerySource::LiveTail,
                outcome: SourceCompletionOutcome::Complete,
            },
        ]
    }

    /// Proves HTTP emits canonical length-delimited frames and only the schema header.
    #[tokio::test]
    async fn http_query_stream_has_exact_media_headers_and_frames() {
        let expected = vec![
            QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "abcd".to_owned(),
                arrow_ipc_schema: vec![1, 2],
            }),
            QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: vec![3, 4, 5],
            }),
            QueryStreamFrame::Terminal(QueryTerminalFrame {
                outcome: QueryTerminalOutcome::Degraded,
                query_class: wyrd_spec::vala::api::QueryClass::Interactive,
                row_count: 1,
                warnings: Vec::new(),
                source_completion: Vec::new(),
                error: None,
                arrow_ipc_eos: EOS.to_vec(),
                profile: None,
            }),
        ];
        let frames = futures_util::stream::iter(expected.clone().into_iter().map(Ok));
        let response = query_stream_response(OracleQueryStream::test_new(
            "abcd".to_owned(),
            Box::pin(frames),
            tokio_util::sync::CancellationToken::new(),
        ));
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(
                &QUERY_STREAM_CONTENT_TYPE
                    .parse()
                    .expect("static media type")
            )
        );
        assert_eq!(
            response.headers().get("x-wyrd-schema-fingerprint"),
            Some(&"abcd".parse().expect("static fingerprint"))
        );
        assert!(!response.headers().contains_key("x-wyrd-row-count"));

        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("stream body completes")
            .to_bytes();
        let mut decoder = FrameDecoder::new(1024);
        let decoded = decoder
            .push::<wyrd_tonic::wyrd::v1::QueryStreamFrame>(&bytes)
            .expect("length-delimited frames decode");
        decoder.finish().expect("body ends between frames");
        assert_eq!(
            decoded,
            expected
                .into_iter()
                .map(wyrd_tonic::wyrd::v1::QueryStreamFrame::from)
                .collect::<Vec<_>>()
        );
    }

    /// Pre-stream execution-memory exhaustion is a 503 problem with its stable
    /// code and no `Retry-After`.
    ///
    /// # Panics
    ///
    /// Panics when the status, code, or absent retry header differs.
    #[tokio::test]
    async fn resource_exhaustion_has_no_retry_after() {
        let response = query_error_response(
            wyrd_spec::vala::error::BifrostError::QueryResourcesExhausted.into(),
        );
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
        let body = Body::new(response.into_body())
            .collect()
            .await
            .expect("problem body")
            .to_bytes();
        let problem: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
        assert_eq!(problem["code"], "WYRD_VALA_503_QUERY_RESOURCES_EXHAUSTED");
    }

    /// Proves role mismatch is a typed retryable problem before any body stream.
    #[tokio::test]
    async fn oracle_role_unavailable_has_retry_after() {
        let response = query_error_response(
            wyrd_spec::vala::error::BifrostError::OracleRoleUnavailable.into(),
        );
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers().get(header::RETRY_AFTER),
            Some(&"1".parse().expect("static retry header"))
        );
        let body = Body::new(response.into_body());
        assert!(
            !body
                .collect()
                .await
                .expect("problem body")
                .to_bytes()
                .is_empty()
        );
    }

    /// Proves an empty query result emits schema then terminal with no batch.
    #[tokio::test]
    async fn http_query_stream_preserves_empty_result() {
        let expected = vec![
            QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "abcd".to_owned(),
                arrow_ipc_schema: vec![1],
            }),
            QueryStreamFrame::Terminal(QueryTerminalFrame {
                outcome: QueryTerminalOutcome::Success,
                query_class: wyrd_spec::vala::api::QueryClass::Interactive,
                row_count: 0,
                warnings: Vec::new(),
                source_completion: complete_sources(),
                error: None,
                arrow_ipc_eos: EOS.to_vec(),
                profile: None,
            }),
        ];
        let bytes = query_stream_response(OracleQueryStream::test_new(
            "abcd".to_owned(),
            Box::pin(futures_util::stream::iter(
                expected.clone().into_iter().map(Ok),
            )),
            tokio_util::sync::CancellationToken::new(),
        ))
        .into_body()
        .collect()
        .await
        .expect("empty result body")
        .to_bytes();
        let mut decoder = FrameDecoder::new(1024);
        let actual = decoder
            .push::<wyrd_tonic::wyrd::v1::QueryStreamFrame>(&bytes)
            .expect("empty result frames");
        assert_eq!(
            actual,
            expected
                .into_iter()
                .map(wyrd_tonic::wyrd::v1::QueryStreamFrame::from)
                .collect::<Vec<_>>()
        );
    }

    mod pg_tests {
        use super::*;

        /// Builds one authorized caller for a real pre-byte service dispatch.
        ///
        /// # Panics
        ///
        /// Panics when the shared fixture tenant cannot be resolved.
        fn query_caller() -> Caller {
            let tenant = crate::state::test_support::test_tenant();
            Caller {
                data_tenant_id: tenant,
                principal: Principal::new(
                    PrincipalId::new(uuid::Uuid::now_v7()),
                    PrincipalKind::User,
                    tenant,
                    PermissionSet::from_iter([Permission::bifrost_query_read()]),
                ),
                request_id: RequestId::now_v7(),
                // Nondelegated fixture caller: no verified `act` chain exists.
                delegation_chain: Vec::new(),
                executed_by: None,
            }
        }

        /// Builds real server state with no local Gate or Oracle role.
        ///
        /// # Panics
        ///
        /// Panics when shared Postgres, storage, or catalog fixtures cannot start.
        fn state_without_oracle() -> AnalyticsState {
            crate::state::test_support::test_state()
        }

        /// Proves a real pre-byte role error never constructs the query frame transport.
        #[test]
        fn http_query_prebyte_service_error_has_no_frame_headers() {
            wyrd_runtime::runtime().block_on(async {
                let response = sync_query(
                    State(state_without_oracle()),
                    axum::http::HeaderMap::new(),
                    None,
                    None,
                    wyrd_server_http::HttpCaller(query_caller()),
                    Json(BifrostQueryRequest {
                        params: Vec::new(),
                        sql: "SELECT 1".to_owned(),
                        deadline_ms: Some(1_000),
                        profile: false,
                        row_limit: None,
                    }),
                )
                .await;
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_ne!(
                    response.headers().get(header::CONTENT_TYPE),
                    Some(
                        &QUERY_STREAM_CONTENT_TYPE
                            .parse()
                            .expect("static stream media type")
                    )
                );
                assert!(
                    !response.headers().contains_key("x-wyrd-schema-fingerprint"),
                    "pre-byte errors must not expose stream metadata"
                );
            });
        }
    }

    /// Proves a post-byte failure remains a terminal frame, not a status rewrite.
    #[tokio::test]
    async fn http_query_stream_preserves_late_failed_terminal() {
        let terminal = QueryStreamFrame::Terminal(QueryTerminalFrame {
            outcome: QueryTerminalOutcome::Failed,
            query_class: wyrd_spec::vala::api::QueryClass::Interactive,
            row_count: 1,
            warnings: Vec::new(),
            source_completion: Vec::new(),
            error: Some(Box::new(
                wyrd_spec::error::WyrdError::from(
                    wyrd_spec::vala::BifrostError::VariantInvalidJson {
                        field: "parse_json".to_owned(),
                        row: 1,
                        path: String::new(),
                    },
                )
                .problem(),
            )),
            // A failed stream never calls `finish`, so it has no end-of-stream.
            arrow_ipc_eos: Vec::new(),
            profile: None,
        });
        let frames = futures_util::stream::iter([
            Ok(QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "abcd".to_owned(),
                arrow_ipc_schema: vec![1],
            })),
            Ok(QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: vec![2],
            })),
            Ok(terminal.clone()),
        ]);
        let bytes = query_stream_response(OracleQueryStream::test_new(
            "abcd".to_owned(),
            Box::pin(frames),
            tokio_util::sync::CancellationToken::new(),
        ))
        .into_body()
        .collect()
        .await
        .expect("late failure remains a valid body")
        .to_bytes();
        let mut decoder = FrameDecoder::new(1024);
        let decoded = decoder
            .push::<wyrd_tonic::wyrd::v1::QueryStreamFrame>(&bytes)
            .expect("failed terminal decodes");
        assert_eq!(
            decoded.last(),
            Some(&wyrd_tonic::wyrd::v1::QueryStreamFrame::from(terminal))
        );
    }

    /// Proves dropping an HTTP body drops the retained Oracle frame stream.
    #[tokio::test]
    async fn http_query_body_drop_propagates_cancellation() {
        /// Marks when the synthetic Oracle stream is dropped.
        struct DropSignal(Arc<AtomicBool>);

        impl Drop for DropSignal {
            /// Records cancellation at the same ownership boundary as Oracle guards.
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let stream_dropped = Arc::clone(&dropped);
        let frames = async_stream::stream! {
            let _signal = DropSignal(stream_dropped);
            yield Ok(QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "abcd".to_owned(),
                arrow_ipc_schema: vec![1],
            }));
            std::future::pending::<()>().await;
        };
        let response = query_stream_response(OracleQueryStream::test_new(
            "abcd".to_owned(),
            Box::pin(frames),
            tokio_util::sync::CancellationToken::new(),
        ));
        let mut body = response.into_body();
        let _first = body.frame().await.expect("first body frame");
        drop(body);
        assert!(
            dropped.load(Ordering::Acquire),
            "transport body drop must release Oracle stream guards"
        );
    }

    /// Without benchmark timing a query's timing holds neither the request
    /// span nor its arrival, so it clones no span and records nothing.
    ///
    /// # Panics
    /// Panics when timing is on in this process or the timing holds either.
    #[test]
    fn query_timing_holds_nothing_while_benchmark_timing_is_off() {
        tracing::subscriber::with_default(tracing_subscriber::registry(), || {
            let span = tracing::info_span!("request");
            let _entered = span.enter();
            assert!(!wyrd_benchmark::enabled());
            let timing = QueryTiming::new(Some(RequestArrival(std::time::Instant::now())));
            assert!(timing.parent.is_none(), "no span is cloned");
            assert_eq!(timing.arrival, None, "no arrival is kept");
        });
    }

    /// A query's `bifrost.query` observation spans its arrival through the
    /// handoff of its terminal frame to the body, so a terminal that comes
    /// 30 ms after the batch is inside it; a stream error is `failed` and a
    /// body dropped before its terminal is `cancelled`.
    ///
    /// # Panics
    /// Panics when an outcome, count, or elapsed bound is wrong.
    #[cfg(feature = "bench")]
    #[tokio::test]
    async fn histograms_cover_arrival_through_terminal_handoff() {
        use wyrd_benchmark as timing;

        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let arrived = || QueryTiming {
            parent: tracing::Span::none(),
            arrival: std::time::Instant::now().checked_sub(std::time::Duration::from_millis(20)),
            outcome: "cancelled",
        };
        let respond = |frames: Vec<Result<QueryStreamFrame, BifrostError>>, delay| {
            let frames = futures_util::stream::iter(frames).then(move |frame| async move {
                if matches!(frame, Ok(QueryStreamFrame::Terminal(_))) {
                    tokio::time::sleep(delay).await;
                }
                frame
            });
            query_stream_response_with_fault(
                OracleQueryStream::test_new(
                    "abcd".to_owned(),
                    Box::pin(frames),
                    tokio_util::sync::CancellationToken::new(),
                ),
                None,
                None,
                arrived(),
            )
        };
        let schema = || {
            Ok(QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "abcd".to_owned(),
                arrow_ipc_schema: vec![1],
            }))
        };
        let terminal = Ok(QueryStreamFrame::Terminal(QueryTerminalFrame {
            outcome: QueryTerminalOutcome::Success,
            query_class: wyrd_spec::vala::api::QueryClass::Interactive,
            row_count: 0,
            warnings: Vec::new(),
            source_completion: complete_sources(),
            error: None,
            arrow_ipc_eos: EOS.to_vec(),
            profile: None,
        }));
        let delay = std::time::Duration::from_millis(30);
        respond(vec![schema(), terminal], delay)
            .into_body()
            .collect()
            .await
            .expect("a complete body");
        let failed = respond(
            vec![schema(), Err(BifrostError::QueryExecutionFailed)],
            delay,
        );
        assert!(failed.into_body().collect().await.is_err());
        drop(respond(vec![schema()], delay));
        let interval = timing::snapshot().since(&before).expect("one process");
        let count = |outcome: &str| {
            interval
                .series
                .iter()
                .filter(|series| series.boundary == "bifrost.query" && series.outcome == outcome)
                .map(|series| series.count)
                .sum::<u64>()
        };
        assert_eq!(
            (count("success"), count("failed"), count("cancelled")),
            (1, 1, 1)
        );
        let success = interval
            .series
            .iter()
            .find(|series| series.outcome == "success")
            .expect("the success series");
        let lowest = success
            .elapsed
            .quantile(0.0)
            .expect("one observation")
            .lowest;
        assert!(
            lowest >= 49_000_000,
            "arrival through the delayed terminal: {lowest} ns"
        );
        assert!(success.excluded.is_none(), "a query excludes no wait");
    }

    /// Proves coalesced settled responses produce an exact `Content-Length`
    /// body with wire bytes identical to the streaming path and decode cleanly
    /// through `FrameDecoder`.
    ///
    /// # Panics
    /// Panics when the body is not exact-sized, wire bytes differ, or frames
    /// fail to decode.
    #[tokio::test]
    async fn settled_query_response_coalesces_exact_length_wire_frames() {
        use axum::body::HttpBody as _;

        let expected = vec![
            QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "abcd".to_owned(),
                arrow_ipc_schema: vec![1, 2],
            }),
            QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: vec![3, 4, 5],
            }),
            QueryStreamFrame::Terminal(QueryTerminalFrame {
                outcome: QueryTerminalOutcome::Success,
                query_class: wyrd_spec::vala::api::QueryClass::Interactive,
                row_count: 1,
                warnings: Vec::new(),
                source_completion: complete_sources(),
                error: None,
                arrow_ipc_eos: EOS.to_vec(),
                profile: None,
            }),
        ];
        let response = settled_query_response(
            "abcd".to_owned(),
            12_345,
            expected.clone(),
            QueryTiming::new(None),
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(
                &QUERY_STREAM_CONTENT_TYPE
                    .parse()
                    .expect("static media type")
            )
        );
        assert_eq!(
            response.headers().get("x-wyrd-schema-fingerprint"),
            Some(&"abcd".parse().expect("static fingerprint"))
        );
        assert_eq!(
            response.headers().get("x-wyrd-query-deadline-ms"),
            Some(&"12345".parse().expect("static deadline"))
        );
        let exact_len = response
            .body()
            .size_hint()
            .exact()
            .expect("coalesced Body::from(Bytes) carries exact Content-Length");

        let coalesced_bytes = response
            .into_body()
            .collect()
            .await
            .expect("coalesced body collects")
            .to_bytes();
        assert_eq!(coalesced_bytes.len() as u64, exact_len);

        let streamed_bytes = query_stream_response(OracleQueryStream::test_new(
            "abcd".to_owned(),
            Box::pin(futures_util::stream::iter(
                expected.clone().into_iter().map(Ok),
            )),
            tokio_util::sync::CancellationToken::new(),
        ))
        .into_body()
        .collect()
        .await
        .expect("streamed body collects")
        .to_bytes();
        assert_eq!(coalesced_bytes, streamed_bytes);

        let mut decoder = FrameDecoder::new(1024);
        let decoded = decoder
            .push::<wyrd_tonic::wyrd::v1::QueryStreamFrame>(&coalesced_bytes)
            .expect("coalesced frames decode");
        decoder.finish().expect("body ends cleanly between frames");
        assert_eq!(
            decoded,
            expected
                .into_iter()
                .map(wyrd_tonic::wyrd::v1::QueryStreamFrame::from)
                .collect::<Vec<_>>()
        );
    }
}
