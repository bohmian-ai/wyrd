//! HTTP projection of the Verification control plane.
//!
//! Evidence upload planning, deferred evidence publication, direct execution, background submission,
//! execution status and details, invocation and publication inspection,
//! publication download planning, cancellation, approval decisions, binding
//! status, notification destination tests, and delivery history. Evidence bytes travel
//! through the shared storage upload lifecycle. Each handler parses its
//! path, header, and body, then delegates to [`VerificationControl`], which
//! owns authorization, audit, tenancy, and error mapping.

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use wyrd_spec::destination::{
    DestinationDeliveryDetail, DestinationTestRequest, DestinationTestResult,
    LatestDeliveriesRequest, LatestDeliveriesResponse, SearchDeliveriesRequest,
    SearchDeliveriesResponse, SearchDestinationReferencesRequest,
    SearchDestinationReferencesResponse, SearchDestinationTestsRequest,
    SearchDestinationTestsResponse,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::{ApprovalId, BindingId, ExecutionId, OperatorDispatchId, SlotName};
use wyrd_spec::registry::{CardFilePreview, CardFilePreviewRequest};
use wyrd_spec::storage::DownloadInitResponse;
use wyrd_spec::verification::execution::{
    ApprovalReceipt, CancelExecutionResponse, DecideApprovalRequest, EnqueueVerificationResponse,
    EvidencePlanRequest, EvidencePlanResponse, ExecutionPageQuery, InvocationPage, Publication,
    PublicationPage, PublicationSelector, PublishEvidenceRequest, PublishEvidenceResponse,
    VerificationDetails, VerificationExecutionState, VerificationRequest, VerificationResult,
};
use wyrd_spec::verification::feedback::{
    FindingFeedback, FindingFeedbackPage, FindingFeedbackQuery, SaveFindingFeedbackRequest,
};
use wyrd_spec::verification::review::{
    PullRequestReviewMembersRequest, PullRequestReviewMembersResponse,
    SearchPullRequestReviewsRequest, SearchPullRequestReviewsResponse,
};
use wyrd_spec::verification::search::{
    ExecutionDriftHistoryResponse, ExecutionDriftQuery, ExecutionGroupMemberPage,
    ExecutionGroupMembersQuery, ExecutionInputSlotResponse, ExecutionInspectionQuery,
    ExecutionPublicationTextResponse, ExecutionReviewAssociationResponse, VerifySearchRequest,
    VerifySearchResponse, VerifySummaryRequest, VerifySummaryResponse, VerifyValuesRequest,
    VerifyValuesResponse,
};
use wyrd_spec::verification::{
    MAX_EXECUTE_BODY_BYTES, PublicationName, TaskId, VerificationBindingStatus,
};

use super::deliveries::DeliveryHistory;
use super::search::VerifySearch;
use super::service::{InputDownload, VerificationControl};
use crate::domain_state::VerificationState;
use crate::operators::DestinationTester;
use crate::telemetry::record_submission;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_http::TenantKey;
use wyrd_server_http::middleware::edge_timeout::EdgeTimer;
use wyrd_server_http::middleware::metrics::RequestArrival;
use wyrd_server_http::{WyrdErrorResponse, body_rejection, path_rejection, query_rejection};
use wyrd_server_registry::storage::routes::extract_idempotency_key;

/// Build the Verification routes for the `/v1` group.
pub fn verification_router(state: VerificationState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(get_binding))
        .routes(routes!(verify_search))
        .routes(routes!(verify_summary))
        .routes(routes!(verify_values))
        .routes(routes!(search_reviews))
        .routes(routes!(review_members))
        .routes(routes!(evidence))
        .routes(routes!(publish_evidence))
        .routes(routes!(execute))
        .routes(routes!(enqueue))
        .routes(routes!(get_execution))
        .routes(routes!(get_execution_details))
        .routes(routes!(get_execution_input_slot))
        .routes(routes!(get_execution_group_members))
        .routes(routes!(get_execution_drift))
        .routes(routes!(get_execution_review))
        .routes(routes!(list_invocations))
        .routes(routes!(list_publications))
        .routes(routes!(get_publication))
        .routes(routes!(get_publication_text))
        .routes(routes!(download_publication))
        .routes(routes!(publication_content))
        .routes(routes!(download_input))
        .routes(routes!(cancel_execution))
        .routes(routes!(preview_card_file))
        .routes(routes!(decide_approval))
        .routes(routes!(finding_feedback, save_finding_feedback))
        .routes(routes!(test_destination))
        .routes(routes!(search_destination_tests))
        .routes(routes!(search_destination_references))
        .routes(routes!(latest_deliveries))
        .routes(routes!(search_deliveries))
        .routes(routes!(get_delivery))
        .with_state(state)
}

/// Read a bounded JSON body and decode it as `T`.
///
/// # Errors
/// Returns [`WyrdError::VerificationInputTooLarge`] past
/// [`MAX_EXECUTE_BODY_BYTES`] and [`WyrdError::VerificationInputInvalid`]
/// for a body that is not a valid `T`.
async fn decode_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, WyrdError> {
    let body = axum::body::to_bytes(body, MAX_EXECUTE_BODY_BYTES)
        .await
        .map_err(|_| WyrdError::VerificationInputTooLarge {
            message: format!("the request body may be at most {MAX_EXECUTE_BODY_BYTES} bytes"),
            details: serde_json::json!({ "max_bytes": MAX_EXECUTE_BODY_BYTES }),
        })?;
    serde_json::from_slice(&body).map_err(|error| WyrdError::VerificationInputInvalid {
        message: format!("request body is invalid: {error}"),
        details: serde_json::json!({}),
    })
}

/// Read one verification binding's identities, activity, readiness, and cursor.
///
/// The definition needs `cards:read` on the owner Card. `last_execution_id` is
/// null without `executions:read` on the Card that execution verified.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller holds no
/// `cards:read` grant, the binding is not in the caller's tenant or its owner
/// Card is not readable, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/bindings/{binding_id}",
    params(("binding_id" = BindingId, Path, description = "Binding ID from the owner Card's \
        card.status.verification.binding_ids")),
    responses(
        (status = 200, description = "Binding status", body = VerificationBindingStatus),
        (status = 400, description = "The binding ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not read Cards \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such binding is visible to the caller \
          (WYRD_VERIFICATION_404_BINDING_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "verification.binding.read"))]
async fn get_binding(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    binding_id: Result<Path<(TenantKey, BindingId)>, PathRejection>,
) -> Result<Json<VerificationBindingStatus>, WyrdErrorResponse> {
    let Path((_, binding_id)) = binding_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .get_binding(&caller, binding_id)
            .await?,
    ))
}

/// Open shared upload sessions for the evidence files the tenant holds no
/// completed File upload of.
///
/// Each returned upload is transferred by its plan and finished through
/// `POST /v1/tenants/{tenantKey}/cards/upload/{upload_id}/complete`.
///
/// # Errors
/// Returns a stable Wyrd error when the body is malformed, a file or the
/// request exceeds a limit, the caller lacks `verifier:run`, the inventory
/// cannot be read now, or storage fails.
#[utoipa::path(
    post,
    path = "/verification/evidence",
    request_body = EvidencePlanRequest,
    responses(
        (status = 429, description = "An exhausted tenant object_storage budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 200, description = "Upload sessions for files without a completed File \
          upload only", body = EvidencePlanResponse),
        (status = 400, description = "The body is malformed \
          (WYRD_VERIFICATION_400_INPUT_INVALID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks verifier:run \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 413, description = "A file or the request exceeds a bound \
          (WYRD_VERIFICATION_413_INPUT_TOO_LARGE)", body = WyrdProblem),
        (status = 503, description = "Storage, the object inventory, or Verifier execution is \
          unavailable; retry (WYRD_STORAGE_503_BACKEND_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, WYRD_SERVER_503_SERVICE_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(skip(state, caller, body), fields(operation = "verification.evidence"))]
async fn evidence(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Body,
) -> Result<Json<EvidencePlanResponse>, WyrdErrorResponse> {
    let request: EvidencePlanRequest = decode_body(body).await?;
    Ok(Json(
        VerificationControl::new(&state)
            .evidence(&caller, &request)
            .await?,
    ))
}

/// Publish deferred evidence for one connected repository commit and return
/// its durable receipt.
///
/// Every Verifier bound to the repository, or admitted for the commit, that
/// declares `input` with `deferred: true` accepts the value; a waiting
/// execution resumes. Upload a File through `POST /v1/tenants/{tenantKey}/verification/evidence`
/// first. Publishing never starts an execution.
///
/// # Errors
/// Returns a stable Wyrd error when the body is malformed or the value does
/// not conform, the caller lacks `verifier:run`, the repository is not
/// connected, no Verifier subscribes, different evidence was already
/// accepted, or acceptance cannot be acknowledged now.
#[utoipa::path(
    post,
    path = "/verification/evidence/publish",
    request_body = PublishEvidenceRequest,
    responses(
        (status = 200, description = "The evidence is durably accepted (`accepted`) or was \
          already (`replayed`)", body = PublishEvidenceResponse),
        (status = 400, description = "The body is malformed, the commit is abbreviated, the \
          File is not a completed upload, or the value does not conform to a subscriber's slot \
          (WYRD_VERIFICATION_400_INPUT_INVALID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks verifier:run on every subscriber, or \
          the repository is not selected for the tenant's GitHub installation \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE)",
          body = WyrdProblem),
        (status = 404, description = "The tenant has no GitHub connection \
          (WYRD_GITHUB_404_NOT_CONNECTED)", body = WyrdProblem),
        (status = 409, description = "No Verifier subscribes to the input, so nothing was \
          retained, or different evidence was already accepted \
          (WYRD_VERIFICATION_409_EVIDENCE_UNMATCHED, WYRD_VERIFICATION_409_EVIDENCE_CONFLICT)",
          body = WyrdProblem),
        (status = 413, description = "The body or value exceeds a bound \
          (WYRD_VERIFICATION_413_INPUT_TOO_LARGE)", body = WyrdProblem),
        (status = 421, description = "This server's deployment target does not run queued Verifier \
          work (WYRD_VERIFICATION_421_WRONG_TARGET)", body = WyrdProblem),
        (status = 503, description = "Acceptance cannot be decided or acknowledged now; publish \
          again (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_GITHUB_503_NOT_CONFIGURED)",
          body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "verification.evidence.publish")
)]
async fn publish_evidence(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Body,
) -> Result<Json<PublishEvidenceResponse>, WyrdErrorResponse> {
    let request: PublishEvidenceRequest = decode_body(body).await?;
    Ok(Json(
        VerificationControl::new(&state)
            .publish_evidence(&caller, request)
            .await?,
    ))
}

/// Durably admit one background Verifier execution and return its ID.
///
/// # Errors
/// Returns a stable Wyrd error when the body or Idempotency-Key is malformed,
/// the key names a different request, the caller lacks `verifier:run` on the
/// Verifier, the tenant does not hold the Verifier or subject Card, the inputs
/// exceed a bound, this process hosts no Verifier queue, or the submission's admission could not be confirmed.
#[utoipa::path(
    post,
    path = "/verification/enqueue",
    request_body = VerificationRequest,
    params(("Idempotency-Key" = Option<String>, Header, description = "Optional opaque retry key, \
        scoped to the caller. Until five minutes after the execution ends, the same key and body \
        return its execution_id, and a different body is refused with 409. After that the key \
        starts a new execution. Without a key every request starts one.")),
    responses(
        (status = 429, description = "An exhausted tenant bifrost_ingress budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 202, description = "Execution durably admitted; poll its status",
         body = EnqueueVerificationResponse),
        (status = 400, description = "The body or Idempotency-Key is invalid \
          (WYRD_VERIFICATION_400_INPUT_INVALID, WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks verifier:run on the Verifier \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "The caller's tenant holds no Card with the Verifier or \
          subject UID; nothing was admitted and the Idempotency-Key stays free \
          (WYRD_VERIFICATION_404_TARGET_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The Idempotency-Key already names a different request, whose \
          execution is details.execution_id (WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT)", body = WyrdProblem),
        (status = 413, description = "The body or inputs exceed a bound \
          (WYRD_VERIFICATION_413_INPUT_TOO_LARGE)", body = WyrdProblem),
        (status = 421, description = "This server's deployment target does not run queued Verifier \
          work (WYRD_VERIFICATION_421_WRONG_TARGET)", body = WyrdProblem),
        (status = 503, description = "This process hosts no Verifier queue, or the submission's \
          admission could not be confirmed: it may have been accepted, so retry with the same \
          Idempotency-Key, because a retry without one can start a second execution \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, headers, body),
    fields(operation = "verification.enqueue")
)]
async fn enqueue(
    State(state): State<VerificationState>,
    arrival: Option<Extension<RequestArrival>>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<EnqueueVerificationResponse>), WyrdErrorResponse> {
    let key = extract_idempotency_key(&headers)?;
    let request: VerificationRequest = decode_body(body).await?;
    let response = VerificationControl::new(&state)
        .enqueue(&caller, request, key.as_ref())
        .await;
    let outcome = if response.is_ok() {
        "staged"
    } else {
        "refused"
    };
    record_submission(arrival.map(|Extension(arrival)| arrival), outcome);
    Ok((StatusCode::ACCEPTED, Json(response?)))
}

/// Read one execution's status, dispatches, and compact result once visible.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller lacks
/// `executions:read` on the execution's trusted parent, the execution is not visible
/// in the caller's tenant, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ExecutionInspectionQuery
    ),
    responses(
        (status = 200, description = "Execution status", body = VerificationExecutionState),
        (status = 400, description = "The execution ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such execution is visible in the caller's tenant \
          yet (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry or the execution records are unavailable, \
          or no verifier is configured for the access token \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "verification.execution.read")
)]
async fn get_execution(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<ExecutionInspectionQuery>, QueryRejection>,
) -> Result<Json<VerificationExecutionState>, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .get_execution_pinned(&caller, execution_id, query.result_id.as_deref())
            .await?,
    ))
}

/// List one page of a queued execution's invocation attempts.
///
/// Progress is read from the execution records, current while history
/// projection lags. A cursor continues the listing at the cut its first
/// page fixed.
///
/// # Errors
/// Returns a stable Wyrd error when the path, limit, or cursor is invalid,
/// the caller lacks `executions:read` on the execution's trusted parent, the queued
/// execution is not in the caller's tenant, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/invocations",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ExecutionPageQuery
    ),
    responses(
        (status = 200, description = "Invocation attempts in insertion order",
         body = InvocationPage),
        (status = 400, description = "The execution ID, limit, or cursor is invalid \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such queued execution in the caller's tenant \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "verification.execution.invocations")
)]
async fn list_invocations(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<ExecutionPageQuery>, QueryRejection>,
) -> Result<Json<InvocationPage>, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .invocations(&caller, execution_id, &query)
            .await?,
    ))
}

/// List one page of a queued execution's publication names, without content.
///
/// # Errors
/// Returns a stable Wyrd error when the path, limit, or cursor is invalid,
/// the caller lacks `executions:read` on the execution's trusted parent, the queued
/// execution is not in the caller's tenant, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/publications",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ExecutionPageQuery
    ),
    responses(
        (status = 200, description = "Publications in acceptance order", body = PublicationPage),
        (status = 400, description = "The execution ID, limit, or cursor is invalid \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such queued execution in the caller's tenant \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "verification.execution.publications")
)]
async fn list_publications(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<ExecutionPageQuery>, QueryRejection>,
) -> Result<Json<PublicationPage>, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .publications(&caller, execution_id, &query)
            .await?,
    ))
}

/// Read one publication of an exact producer attempt with its JSON value or
/// immutable manifest.
///
/// # Errors
/// Returns a stable Wyrd error when the path or producer selector is
/// invalid, the caller lacks `executions:read` on the execution's trusted parent,
/// the queued execution or publication is absent, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/publications/{step_id}/{name}",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ("step_id" = TaskId, Path, description = "The producer step"),
        ("name" = PublicationName, Path, description = "The logical publication name"),
        PublicationSelector
    ),
    responses(
        (status = 200, description = "The publication", body = Publication),
        (status = 400, description = "A path identifier or the producer selector is invalid \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such queued execution in the caller's tenant, or no \
          such publication of the producer attempt \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, \
          WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, path, query),
    fields(operation = "verification.execution.publication")
)]
async fn get_publication(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId, TaskId, PublicationName)>, PathRejection>,
    query: Result<Query<PublicationSelector>, QueryRejection>,
) -> Result<Json<Publication>, WyrdErrorResponse> {
    let Path((_, execution_id, step, name)) =
        path.map_err(|rejection| path_rejection(&rejection))?;
    let Query(selector) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .publication(&caller, execution_id, &step, &name, &selector)
            .await?,
    ))
}

/// Plan the download of one file of a file or directory publication.
///
/// A file publication takes no `path`; a directory publication names one
/// regular file its manifest lists, relative to its root.
///
/// # Errors
/// Returns a stable Wyrd error when the path, producer selector, or file
/// path is invalid, the publication is JSON, the caller lacks
/// `executions:read` on the execution's trusted parent, the queued execution or
/// publication is absent, its stored file descriptor is malformed, or storage
/// fails.
#[utoipa::path(
    post,
    path = "/verification/executions/{execution_id}/publications/{step_id}/{name}/download",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ("step_id" = TaskId, Path, description = "The producer step"),
        ("name" = PublicationName, Path, description = "The logical publication name"),
        PublicationSelector
    ),
    responses(
        (status = 200, description = "Download plan", body = DownloadInitResponse),
        (status = 400, description = "A path identifier, the producer selector, or the file \
          path is invalid, or the publication is JSON (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such queued execution in the caller's tenant, or no \
          such publication of the producer attempt \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, \
          WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The file's completed upload is not visible yet, storage \
          or the registry is unavailable, or no verifier is configured for the access token; \
          retry (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, path, query),
    fields(operation = "verification.execution.publication.download")
)]
async fn download_publication(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId, TaskId, PublicationName)>, PathRejection>,
    query: Result<Query<PublicationSelector>, QueryRejection>,
) -> Result<Json<DownloadInitResponse>, WyrdErrorResponse> {
    let Path((_, execution_id, step, name)) =
        path.map_err(|rejection| path_rejection(&rejection))?;
    let Query(selector) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .download(&caller, execution_id, &step, &name, &selector)
            .await?,
    ))
}

/// Stream the bytes of one publication file on the local storage backend.
///
/// This is the `get_url` a local publication download plan hands out; cloud
/// backends hand out presigned URLs instead. It selects and authorizes
/// exactly as the download plan does, `executions:read` on the execution's
/// trusted parent, so a caller who may plan the download may fetch it.
///
/// # Errors
/// Returns the stable Wyrd errors of the download plan, and a storage error
/// when the object is missing, the backend fails, or the backend is not local.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/publications/{step_id}/{name}/content",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ("step_id" = TaskId, Path, description = "The producer step"),
        ("name" = PublicationName, Path, description = "The logical publication name"),
        PublicationSelector
    ),
    responses(
        (status = 200, description = "The stored bytes", body = [u8],
         content_type = "application/octet-stream"),
        (status = 400, description = "A path identifier, the producer selector, or the file \
          path is invalid, or the publication is JSON (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such queued execution in the caller's tenant, no \
          such publication of the producer attempt, or no such stored object \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, \
          WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND, WYRD_STORAGE_404_OBJECT_NOT_FOUND)",
         body = WyrdProblem),
        (status = 500, description = "The storage backend failed or is not local \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The file's completed upload is not visible yet, storage \
          or the registry is unavailable, or no verifier is configured for the access token; \
          retry (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, path, query),
    fields(operation = "verification.execution.publication.content")
)]
async fn publication_content(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId, TaskId, PublicationName)>, PathRejection>,
    query: Result<Query<PublicationSelector>, QueryRejection>,
) -> Result<Response, WyrdErrorResponse> {
    let Path((_, execution_id, step, name)) =
        path.map_err(|rejection| path_rejection(&rejection))?;
    let Query(selector) = query.map_err(|rejection| query_rejection(&rejection))?;
    let (stream, len) = VerificationControl::new(&state)
        .content(&caller, execution_id, &step, &name, &selector)
        .await?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_LENGTH, &len.to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

/// Download the bytes of one `InputDeclaration::File` input recorded on an
/// execution.
///
/// Streams the stored bytes directly on the local storage backend, or responds
/// with a `307 Temporary Redirect` to a presigned download URL on cloud
/// backends. Authorizes `executions:read` on the execution's trusted parent.
///
/// # Errors
/// Returns a stable Wyrd error when the path is invalid, the caller lacks
/// `executions:read` on the execution's trusted parent, the execution or input
/// slot is absent, the slot is not a file declaration, or storage fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/inputs/{slot}/download",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID"),
        ("slot" = SlotName, Path, description = "Declared file input slot name")
    ),
    responses(
        (status = 200, description = "The stored input file bytes", body = [u8],
         content_type = "application/octet-stream"),
        (status = 307, description = "Redirect to presigned cloud storage URL"),
        (status = 400, description = "Invalid path or input slot is not a file \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such execution in the caller's tenant or no such stored \
          object (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, WYRD_STORAGE_404_OBJECT_NOT_FOUND)",
         body = WyrdProblem),
        (status = 500, description = "The retained input record is malformed or the storage \
          backend failed (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "Query visibility, storage, registry, or token verification \
          is unavailable; retry (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, path),
    fields(operation = "verification.execution.input.download")
)]
async fn download_input(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId, SlotName)>, PathRejection>,
) -> Result<Response, WyrdErrorResponse> {
    let Path((_, execution_id, slot)) = path.map_err(|rejection| path_rejection(&rejection))?;
    match VerificationControl::new(&state)
        .download_input(&caller, execution_id, &slot)
        .await?
    {
        InputDownload::Stream { stream, len } => Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_LENGTH, &len.to_string()),
            ],
            Body::from_stream(stream),
        )
            .into_response()),
        InputDownload::Redirect(url) => {
            let location = header::HeaderValue::from_str(&url).map_err(|error| {
                WyrdErrorResponse::from(WyrdError::internal(format!(
                    "invalid presigned redirect url: {error}"
                )))
            })?;
            Ok((
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, location)],
            )
                .into_response())
        }
    }
}

/// Cancel a queued execution and answer its status after the fence commits.
///
/// Unfinished work settles `cancelled`; settled work keeps its status,
/// result, and publications, so a repeat answers the current status, from its
/// published end once its queue row is gone.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller lacks
/// `verifier:run` on the execution's Verifier, the queued execution is not in
/// the caller's tenant, its published end cannot be read, or the write fails.
#[utoipa::path(
    post,
    path = "/verification/executions/{execution_id}/cancel",
    params(("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
        POST /v1/tenants/{tenantKey}/verification/enqueue")),
    responses(
        (status = 200, description = "The execution's status after cancellation",
         body = CancelExecutionResponse),
        (status = 400, description = "The execution ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks verifier:run on the execution's \
          Verifier (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such queued execution in the caller's tenant \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND)", body = WyrdProblem),
        (status = 421, description = "This server's deployment target does not run queued Verifier \
          work (WYRD_VERIFICATION_421_WRONG_TARGET)", body = WyrdProblem),
        (status = 503, description = "The registry or query visibility is unavailable, or no \
          verifier is configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "verification.execution.cancel")
)]
async fn cancel_execution(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
) -> Result<Json<CancelExecutionResponse>, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .cancel(&caller, execution_id)
            .await?,
    ))
}

/// Decide one pending approval occurrence of a queued execution and return
/// its receipt once the decision is durable.
///
/// The same actor, decision, and reason replays the receipt; the execution
/// then continues under the same ID.
///
/// # Errors
/// Returns a stable Wyrd error when the path or body is malformed, the
/// caller lacks `verifier:approve` on the execution's Verifier, the
/// execution or occurrence is not in the caller's tenant, the occurrence is
/// no longer pending, or the decision cannot be accepted now.
#[utoipa::path(
    post,
    path = "/verification/executions/{execution_id}/approvals/{approval_id}",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
            POST /v1/tenants/{tenantKey}/verification/enqueue"),
        ("approval_id" = ApprovalId, Path, description = "A pending approval_id from the \
            execution's approvals list")
    ),
    request_body = DecideApprovalRequest,
    responses(
        (status = 200, description = "The decision is durably accepted, or was already by the \
          same actor with the same decision and reason", body = ApprovalReceipt),
        (status = 400, description = "A path ID or the body is invalid, or the reason is too \
          long (WYRD_SPEC_400_VALIDATION, WYRD_VERIFICATION_400_INPUT_INVALID)",
          body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks verifier:approve on the execution's \
          Verifier (WYRD_PERMISSION_403_DENIED_RBAC)",
          body = WyrdProblem),
        (status = 404, description = "No such execution or approval occurrence in the caller's \
          tenant (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, \
          WYRD_VERIFICATION_404_APPROVAL_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The occurrence was already decided differently, or its \
          execution ended, expired, or was superseded \
          (WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING)", body = WyrdProblem),
        (status = 421, description = "This server's deployment target does not run queued Verifier \
          work (WYRD_VERIFICATION_421_WRONG_TARGET)", body = WyrdProblem),
        (status = 503, description = "The decision cannot be read or acknowledged now; decide \
          again (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)",
          body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "verification.approval.decide")
)]
async fn decide_approval(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    ids: Result<Path<(TenantKey, ExecutionId, ApprovalId)>, PathRejection>,
    body: Body,
) -> Result<Json<ApprovalReceipt>, WyrdErrorResponse> {
    let Path((_, execution_id, approval_id)) =
        ids.map_err(|rejection| path_rejection(&rejection))?;
    let request: DecideApprovalRequest = decode_body(body).await?;
    Ok(Json(
        VerificationControl::new(&state)
            .decide_approval(&caller, execution_id, approval_id, request)
            .await?,
    ))
}

/// Read the caller's own assessment of one finding of a completed
/// execution's selected code review report and one page of other authors'.
///
/// # Errors
/// Returns a stable Wyrd error when the path or query is invalid, the caller
/// lacks `executions:read` on the execution's trusted parent, the execution
/// is not visible in the caller's tenant, its selected result holds no valid
/// report naming the finding, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/feedback",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
          POST /v1/tenants/{tenantKey}/verification/execute or POST /v1/tenants/{tenantKey}/verification/enqueue"),
        FindingFeedbackQuery
    ),
    responses(
        (status = 200, description = "The caller's assessment and other authors' in save order",
         body = FindingFeedbackPage),
        (status = 400, description = "The execution ID, target, limit, or cursor is invalid \
          (WYRD_SPEC_400_VALIDATION, WYRD_VERIFICATION_400_INPUT_INVALID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such completed execution in the caller's tenant, or \
          its selected result holds no valid report naming this finding \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, \
          WYRD_VERIFICATION_404_FINDING_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "verification.feedback.read")
)]
async fn finding_feedback(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<FindingFeedbackQuery>, QueryRejection>,
) -> Result<Json<FindingFeedbackPage>, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        VerificationControl::new(&state)
            .finding_feedback(&caller, execution_id, &query)
            .await?,
    ))
}

/// Save the caller's own assessment of one finding of a completed
/// execution's selected code review report and return it as stored.
///
/// An identical save replays the stored assessment. Feedback never changes
/// the report, the verdict, or delivery.
///
/// # Errors
/// Returns a stable Wyrd error when the path or body is invalid, the caller
/// lacks `executions:read` and `executions:write` on the execution's trusted
/// parent, the execution is not visible, its selected result holds no valid
/// report naming the finding, the caller's assessment moved past the named
/// revision, or the write fails.
#[utoipa::path(
    put,
    path = "/verification/executions/{execution_id}/feedback",
    params(("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
        POST /v1/tenants/{tenantKey}/verification/execute or POST /v1/tenants/{tenantKey}/verification/enqueue")),
    request_body = SaveFindingFeedbackRequest,
    responses(
        (status = 200, description = "The caller's assessment as stored", body = FindingFeedback),
        (status = 400, description = "The execution ID or body is invalid, or the note is too \
          long (WYRD_SPEC_400_VALIDATION, WYRD_VERIFICATION_400_INPUT_INVALID)",
          body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read or executions:write \
          on the execution's trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)",
          body = WyrdProblem),
        (status = 404, description = "No such completed execution in the caller's tenant, or \
          its selected result holds no valid report naming this finding \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, \
          WYRD_VERIFICATION_404_FINDING_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The caller's assessment changed since the named revision; \
          read it and save again (WYRD_VERIFICATION_409_FEEDBACK_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "verification.feedback.save")
)]
async fn save_finding_feedback(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    body: Body,
) -> Result<Json<FindingFeedback>, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    let request: SaveFindingFeedbackRequest = decode_body(body).await?;
    Ok(Json(
        VerificationControl::new(&state)
            .save_finding_feedback(&caller, execution_id, &request)
            .await?,
    ))
}

/// Read what one completed execution ran: its exact authored checks,
/// provenance, steps, and pinned evidence beside the same judgments.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller lacks
/// `executions:read` on the execution's trusted parent, no complete details are
/// visible in the caller's tenant, or a read fails.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/details",
    params(("execution_id" = ExecutionId, Path, description = "Execution ID returned by \
        POST /v1/tenants/{tenantKey}/verification/execute or POST /v1/tenants/{tenantKey}/verification/enqueue")),
    responses(
        (status = 200, description = "Execution details", body = VerificationDetails),
        (status = 400, description = "The execution ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks executions:read on the execution's \
          trusted parent (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No complete details of such an execution are visible \
          in the caller's tenant: it is unknown, not yet recorded, or no longer readable \
          (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, or no verifier is \
          configured for the access token (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "verification.execution.details.read")
)]
async fn get_execution_details(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    execution_id: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<ExecutionInspectionQuery>, QueryRejection>,
) -> Result<Response, WyrdErrorResponse> {
    let Path((_, execution_id)) = execution_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    let details = VerificationControl::new(&state)
        .get_execution_details_pinned(&caller, execution_id, query.result_id.as_deref())
        .await?;
    // Encoded while their memory is still charged.
    Ok(Json(&*details).into_response())
}

/// Typed paginated Verify execution search.
///
/// # Errors
/// Returns validation, predicate (`WYRD_VALA_400_QUERY_INVALID_SQL`),
/// authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/verification/search",
    request_body = VerifySearchRequest,
    responses(
        (status = 200, description = "Verify search page", body = VerifySearchResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "verification.search")
)]
async fn verify_search(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<VerifySearchRequest>, JsonRejection>,
) -> Result<Json<VerifySearchResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller).search(request).await?,
    ))
}

/// Typed Verify summary (synchronized buckets, verdicts, and ranked Verifiers).
///
/// # Errors
/// Returns validation or predicate errors before analytical execution.
#[utoipa::path(
    post,
    path = "/verification/summary",
    request_body = VerifySummaryRequest,
    responses(
        (status = 200, description = "Verify summary; a section whose query fails or is denied carries its own problem", body = VerifySummaryResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "verification.summary")
)]
async fn verify_summary(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<VerifySummaryRequest>, JsonRejection>,
) -> Result<Json<VerifySummaryResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller).summary(request).await?,
    ))
}

/// Typed Verify batched disjunctive facet values.
///
/// # Errors
/// Returns validation or predicate errors before analytical execution.
#[utoipa::path(
    post,
    path = "/verification/values",
    request_body = VerifyValuesRequest,
    responses(
        (status = 200, description = "Verify facet values; a field whose query fails or is denied carries its own `problem`", body = VerifyValuesResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "verification.values")
)]
async fn verify_values(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<VerifyValuesRequest>, JsonRejection>,
) -> Result<Json<VerifyValuesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller).values(request).await?,
    ))
}

/// Read one accepted input slot of an execution without exporting all inputs.
///
/// # Errors
/// Returns authorization, not-found, or Bifrost query errors.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/inputs/{slot}",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID"),
        ("slot" = SlotName, Path, description = "Declared input slot name"),
    ),
    responses(
        (status = 200, description = "Accepted input slot value", body = ExecutionInputSlotResponse),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
        (status = 404, description = "Execution or input slot not found (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "verification.execution.input_slot")
)]
async fn get_execution_input_slot(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId, SlotName)>, PathRejection>,
) -> Result<Json<ExecutionInputSlotResponse>, WyrdErrorResponse> {
    let Path((_, execution_id, slot)) = path.map_err(|err| path_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller)
            .execution_input_slot(execution_id, &slot)
            .await?,
    ))
}

/// Page pinned group/session members of an execution in one batch of up to 50.
///
/// # Errors
/// Returns authorization, not-found, or Bifrost query errors.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/group-members",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID"),
        ExecutionGroupMembersQuery
    ),
    responses(
        (status = 200, description = "Group member page", body = ExecutionGroupMemberPage),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
        (status = 404, description = "Execution or input slot not found (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "verification.execution.group_members")
)]
async fn get_execution_group_members(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<ExecutionGroupMembersQuery>, QueryRejection>,
) -> Result<Json<ExecutionGroupMemberPage>, WyrdErrorResponse> {
    let Path((_, execution_id)) = path.map_err(|err| path_rejection(&err))?;
    let Query(query) = query.map_err(|err| query_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller)
            .execution_group_members(execution_id, &query)
            .await?,
    ))
}

/// Read selected drift window and up to 30 preceding selected binding results.
///
/// # Errors
/// Returns authorization, not-found, or Bifrost query errors.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/drift",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID"),
        ExecutionDriftQuery
    ),
    responses(
        (status = 200, description = "Drift history", body = ExecutionDriftHistoryResponse),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
        (status = 404, description = "Execution or requirement not found (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "verification.execution.drift")
)]
async fn get_execution_drift(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
    query: Result<Query<ExecutionDriftQuery>, QueryRejection>,
) -> Result<Json<ExecutionDriftHistoryResponse>, WyrdErrorResponse> {
    let Path((_, execution_id)) = path.map_err(|err| path_rejection(&err))?;
    let Query(query) = query.map_err(|err| query_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller)
            .execution_drift(execution_id, &query)
            .await?,
    ))
}

/// List retained pull request reviews, newest first: one row per review, also
/// when two reviews share a head commit.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/verification/reviews/search",
    request_body = SearchPullRequestReviewsRequest,
    responses(
        (status = 200, description = "Page of the reviews whose Repository executions the caller may read", body = SearchPullRequestReviewsResponse),
        (status = 400, description = "Invalid range, page size or cursor (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "verification.reviews.search")
)]
async fn search_reviews(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<SearchPullRequestReviewsRequest>, JsonRejection>,
) -> Result<Json<SearchPullRequestReviewsResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller).reviews(&request).await?,
    ))
}

/// Page the Verifiers of one exact review with each one's recorded execution
/// and failed requirements.
///
/// # Errors
/// Returns validation, authorization, not-found, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/verification/reviews/members",
    request_body = PullRequestReviewMembersRequest,
    responses(
        (status = 200, description = "Page of members; a failed execution or judgment read carries its own problem", body = PullRequestReviewMembersResponse),
        (status = 400, description = "Invalid page size or cursor (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
        (status = 404, description = "No such review is readable by the caller (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "verification.reviews.members")
)]
async fn review_members(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<PullRequestReviewMembersRequest>, JsonRejection>,
) -> Result<Json<PullRequestReviewMembersResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller)
            .review_members(&request)
            .await?,
    ))
}

/// Read the pinned pull-request review association for an execution.
///
/// # Errors
/// Returns authorization, not-found, or Bifrost query errors.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/review",
    params(("execution_id" = ExecutionId, Path, description = "Execution ID")),
    responses(
        (status = 200, description = "Pull request review association", body = ExecutionReviewAssociationResponse),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
        (status = 404, description = "Execution or review association not found (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "verification.execution.review")
)]
async fn get_execution_review(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId)>, PathRejection>,
) -> Result<Json<ExecutionReviewAssociationResponse>, WyrdErrorResponse> {
    let Path((_, execution_id)) = path.map_err(|err| path_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller)
            .execution_review_association(execution_id)
            .await?,
    ))
}

/// Read a bounded UTF-8 text preview (`<= 65,536` bytes) of one single-file publication.
///
/// # Errors
/// Returns authorization, not-found, validation (binary or oversized), or storage errors.
#[utoipa::path(
    get,
    path = "/verification/executions/{execution_id}/publications/{step_id}/{name}/text",
    params(
        ("execution_id" = ExecutionId, Path, description = "Execution ID"),
        ("step_id" = TaskId, Path, description = "Producer step"),
        ("name" = PublicationName, Path, description = "Logical publication name"),
        PublicationSelector
    ),
    responses(
        (status = 200, description = "Bounded UTF-8 text preview", body = ExecutionPublicationTextResponse),
        (status = 400, description = "Binary or exceeds 65,536-byte preview cap (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "Execution, publication, or stored object not found (WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND, WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND, WYRD_STORAGE_404_OBJECT_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    skip(state, caller, path, query),
    fields(operation = "verification.execution.publication.text")
)]
async fn get_publication_text(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, ExecutionId, TaskId, PublicationName)>, PathRejection>,
    query: Result<Query<PublicationSelector>, QueryRejection>,
) -> Result<Json<ExecutionPublicationTextResponse>, WyrdErrorResponse> {
    let Path((_, execution_id, step, name)) = path.map_err(|err| path_rejection(&err))?;
    let Query(selector) = query.map_err(|err| query_rejection(&err))?;
    Ok(Json(
        VerifySearch::new(&state, &caller)
            .execution_publication_text(execution_id, &step, &name, &selector)
            .await?,
    ))
}

/// Execute one exact Verifier over supplied evidence and return its result.
///
/// The body is read up to [`MAX_EXECUTE_BODY_BYTES`]; a larger body is
/// refused before decoding. Not idempotent: a retry executes again. Body
/// collection, authentication, and resolution are bounded by the server
/// request timeout; the engine by the 60-second execution deadline. Its span
/// is named in the verification catalog, so a tenant's copy of a continued
/// trace keeps the path from the request span to the result unbroken.
///
/// # Errors
/// Returns a stable Wyrd error when the body is too large or malformed, the
/// caller lacks `verifier:run` on the Verifier, the target is unknown, the
/// Verifier judges a scheduled window, or the deadline elapses.
#[utoipa::path(
    post,
    path = "/verification/execute",
    request_body = VerificationRequest,
    responses(
        (status = 429, description = "An exhausted tenant bifrost_ingress budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 200, description = "The result; a failed verdict is a success",
         body = VerificationResult),
        (status = 400, description = "The body or input is malformed \
          (WYRD_VERIFICATION_400_INPUT_INVALID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks verifier:run on the Verifier \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No active Verifier and subject with these UIDs in the \
          caller's tenant (WYRD_VERIFICATION_404_TARGET_NOT_FOUND)", body = WyrdProblem),
        (status = 413, description = "The body or input exceeds a bound \
          (WYRD_VERIFICATION_413_INPUT_TOO_LARGE)", body = WyrdProblem),
        (status = 422, description = "The Verifier judges a scheduled window and runs only on \
          its binding schedule (WYRD_VERIFICATION_422_INPUT_UNSUPPORTED)", body = WyrdProblem),
        (status = 421, description = "This server's deployment target does not run direct Verifier \
          work (WYRD_VERIFICATION_421_WRONG_TARGET)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable, no verifier is configured \
          for the access token, or this process hosts no Verifier execution \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE, \
          WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem),
        (status = 504, description = "The execution exceeded its 60-second deadline \
          (WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT)", body = WyrdProblem)
    ),
    tag = "Verification"
)]
#[tracing::instrument(
    name = "verification.handle",
    level = "debug",
    skip(state, caller, body),
    fields(operation = "verification.execute")
)]
async fn execute(
    State(state): State<VerificationState>,
    arrival: Option<Extension<RequestArrival>>,
    edge_timer: Option<Extension<EdgeTimer>>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Body,
) -> Result<Json<VerificationResult>, WyrdErrorResponse> {
    let request: VerificationRequest = decode_body(body).await?;
    Ok(Json(
        VerificationControl::new(&state)
            .execute(
                &caller,
                request,
                edge_timer.map(|Extension(timer)| timer).as_ref(),
                arrival.map(|Extension(arrival)| arrival),
            )
            .await?,
    ))
}

/// Read a bounded browser preview of one completed Artifact file.
///
/// The file must be one the object inventory records for the Card, after
/// card-read authorization; its bytes are read only when within the preview
/// limit, and an unreadable format or selection answers its limitation.
///
/// # Errors
/// Returns the authorization refusal, the Card and inventory lookup errors,
/// and the errors of [`crate::hosted::inspection::preview`].
#[utoipa::path(
    post,
    path = "/cards/preview",
    request_body = CardFilePreviewRequest,
    responses(
        (status = 200, description = "The preview, or why it read nothing",
         body = CardFilePreview),
        (status = 400, description = "The request is outside the operation's closed shape \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such Card or completed file \
          (WYRD_REGISTRY_404_CARD_NOT_FOUND, WYRD_STORAGE_404_OBJECT_NOT_FOUND)",
         body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "Process memory, the storage backend, or the object \
          inventory is transiently unavailable; retry the preview \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_STORAGE_503_BACKEND_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(skip(state, caller, body), fields(operation = "storage.preview"))]
async fn preview_card_file(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<CardFilePreviewRequest>, JsonRejection>,
) -> Result<Json<CardFilePreview>, WyrdErrorResponse> {
    let Json(body) = body.map_err(|rejection| body_rejection(&rejection))?;
    let objects = wyrd_server_registry::cards::authorize_card_objects(
        state.registry(),
        &caller,
        "storage.preview",
        &format!("card:{}", body.card_uid),
    )?;
    let stored = wyrd_server_registry::cards::service::card_file(
        state.registry(),
        &caller,
        &body.card_uid,
        &body.relative_path,
        objects.as_deref(),
    )
    .await?;
    let object = wyrd_storage::tenant_path::validate(
        &wyrd_storage::tenant_path::build(
            caller.data_tenant_id,
            body.card_uid.as_str(),
            stored.relative_path.as_str(),
        ),
        caller.data_tenant_id,
    )
    .map_err(|_| WyrdError::internal("the stored file path is not a valid tenant path"))?;
    Ok(Json(
        crate::hosted::inspection::preview(&state, &object, &stored, body.selection).await?,
    ))
}

/// Send one synthetic message to a saved or draft notification target.
///
/// This is a real send: Slack posts it, and PagerDuty may open an incident and
/// page someone. It saves nothing and starts no verification. An `unknown`
/// outcome means no answer arrived; the message is never sent again
/// automatically.
///
/// # Errors
/// Returns a stable Wyrd error, with nothing sent, when the body is malformed,
/// the caller lacks a grant the target needs, the destination or connection is
/// missing, disabled, or changed, the workspace's test limit is spent, or the
/// credential or registry is unavailable.
#[utoipa::path(
    post,
    path = "/destination-tests",
    request_body = DestinationTestRequest,
    responses(
        (status = 200, description = "What the provider answered: accepted, failed, or unknown", body = DestinationTestResult),
        (status = 400, description = "The body or draft target is invalid, or the destination or \
          connection is missing or disabled (WYRD_SPEC_400_VALIDATION, \
          WYRD_SPEC_400_INVALID_OPERATOR, WYRD_SPEC_400_DESTINATION_UNAVAILABLE, \
          WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks destinations:invoke on the saved \
          destination or, for a draft, workspace destinations:write, workspace \
          destinations:invoke, or connections:use on the connection \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such destination in the caller's workspace \
          (WYRD_DESTINATION_404_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The saved destination changed since the given revision \
          (WYRD_DESTINATION_409_CONFLICT)", body = WyrdProblem),
        (status = 429, description = "The workspace sent too many tests; Retry-After says when \
          to try again (WYRD_DESTINATION_429_TEST_ATTEMPTS)", body = WyrdProblem),
        (status = 503, description = "The connection credential or the registry is unavailable \
          (WYRD_OPERATOR_503_KEY_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Notification destinations"
)]
#[tracing::instrument(skip(state, caller, body), fields(operation = "destination.test"))]
async fn test_destination(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<DestinationTestRequest>, JsonRejection>,
) -> Result<Json<DestinationTestResult>, WyrdErrorResponse> {
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        DestinationTester::new(&state)
            .send(&caller, request)
            .await?,
    ))
}

/// List recorded test sends, newest first. Tests are never deliveries: they
/// belong to no execution.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/destination-tests/search",
    request_body = SearchDestinationTestsRequest,
    responses(
        (status = 200, description = "Page of recorded test sends, newest first", body = SearchDestinationTestsResponse),
        (status = 400, description = "Invalid range, page size, or cursor \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks destinations:read at every scope \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Retained history cannot be read now \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Notification destinations"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "destination.tests.search")
)]
async fn search_destination_tests(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<SearchDestinationTestsRequest>, JsonRejection>,
) -> Result<Json<SearchDestinationTestsResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        DeliveryHistory::new(&state, &caller)
            .tests(&request)
            .await?,
    ))
}

/// List the Card versions whose bindings send to one destination, newest
/// first. Each one keeps the destination from being removed. Cards the caller
/// may not read are absent.
///
/// # Errors
/// Returns validation, authorization, or registry errors.
#[utoipa::path(
    post,
    path = "/destination-references/search",
    request_body = SearchDestinationReferencesRequest,
    responses(
        (status = 200, description = "Page of at most 50 references of readable Cards", body = SearchDestinationReferencesResponse),
        (status = 400, description = "Invalid destination ID or cursor \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks destinations:read on the destination, \
          or cards:read at every scope (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Notification destinations"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "destination.references.search")
)]
async fn search_destination_references(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<SearchDestinationReferencesRequest>, JsonRejection>,
) -> Result<Json<SearchDestinationReferencesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        DeliveryHistory::new(&state, &caller)
            .references(&request)
            .await?,
    ))
}

/// Read the newest delivery outcome of each named destination in one batch.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/destination-deliveries/latest",
    request_body = LatestDeliveriesRequest,
    responses(
        (status = 200, description = "The newest readable outcome of each destination that has one", body = LatestDeliveriesResponse),
        (status = 400, description = "Invalid range, page size, or cursor \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks destinations:read or executions:read at every scope \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Retained history cannot be read now \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Notification destinations"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "destination.deliveries.latest")
)]
async fn latest_deliveries(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<LatestDeliveriesRequest>, JsonRejection>,
) -> Result<Json<LatestDeliveriesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        DeliveryHistory::new(&state, &caller)
            .latest(&request)
            .await?,
    ))
}

/// List dispatches at their latest recorded outcome, newest first.
///
/// A row needs `destinations:read` on its destination, or for the workspace
/// when it is an HTTP reaction, and `executions:read` on the Card its
/// execution verified. Others are absent.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/destination-deliveries/search",
    request_body = SearchDeliveriesRequest,
    responses(
        (status = 200, description = "Page of the dispatches the caller may read, each at its latest outcome", body = SearchDeliveriesResponse),
        (status = 400, description = "Invalid range, page size, or cursor \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks destinations:read or executions:read at every scope \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Retained history cannot be read now \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Notification destinations"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "destination.deliveries.search")
)]
async fn search_deliveries(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<SearchDeliveriesRequest>, JsonRejection>,
) -> Result<Json<SearchDeliveriesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        DeliveryHistory::new(&state, &caller)
            .search(&request)
            .await?,
    ))
}

/// Read one dispatch: its recorded attempts and the other reactions of its
/// execution that the caller may read.
///
/// # Errors
/// Returns authorization, not-found, or Bifrost query errors.
#[utoipa::path(
    get,
    path = "/destination-deliveries/{dispatch_id}",
    params(("dispatch_id" = OperatorDispatchId, Path, description = "Dispatch ID from a delivery history row")),
    responses(
        (status = 200, description = "The recorded attempts and the readable reactions of the same execution", body = DestinationDeliveryDetail),
        (status = 400, description = "The dispatch ID is not a valid UUIDv7 \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks destinations:read or executions:read at every scope \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such delivery is readable by the caller \
          (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "Retained history cannot be read now \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Notification destinations"
)]
#[tracing::instrument(
    skip(state, caller, path),
    fields(operation = "destination.deliveries.get")
)]
async fn get_delivery(
    State(state): State<VerificationState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, OperatorDispatchId)>, PathRejection>,
) -> Result<Json<DestinationDeliveryDetail>, WyrdErrorResponse> {
    let Path((_, dispatch_id)) = path.map_err(|err| path_rejection(&err))?;
    Ok(Json(
        DeliveryHistory::new(&state, &caller)
            .detail(dispatch_id)
            .await?,
    ))
}
