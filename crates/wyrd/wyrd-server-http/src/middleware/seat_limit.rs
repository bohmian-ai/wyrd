//! Holds a workspace with more members than its plan allows, or with an unpaid
//! subscription, to reading, cleanup and recovery, and a closed one to its
//! administrators.
//!
//! The rule fails closed: a route that writes is refused unless
//! [`STILL_AVAILABLE`] names it, so a new write is restricted without anyone
//! remembering to ask.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{MatchedPath, State};
use axum::http::{Method, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use wyrd_server_auth::tenant_policy::ReviewAccess;
use wyrd_server_auth::{AuthHandles, AuthenticatedPrincipal, TenantPolicies};

use crate::error::WyrdErrorResponse;
use crate::tenant_resource;

/// Operations with a writing method that a workspace over its plan's seats or
/// restricted for nonpayment keeps, by route template under the tenant mount.
///
/// `GET` and `DELETE` are always kept and are not listed.
pub const STILL_AVAILABLE: &[(Method, &str)] = &[
    // Reads that carry their question in a body.
    (Method::POST, "admin/gateway/usage/models"),
    (Method::POST, "admin/gateway/usage/summary"),
    (Method::POST, "analytics/dashboards/execute"),
    (Method::POST, "analytics/dashboards/{id}/execute"),
    (Method::POST, "analytics/execute"),
    (Method::POST, "analytics/home/services"),
    (Method::POST, "cards/download/init"),
    (Method::POST, "cards/lookup"),
    (Method::POST, "cards/preview"),
    (Method::POST, "cards/related"),
    (Method::POST, "destination-deliveries/latest"),
    (Method::POST, "destination-deliveries/search"),
    (Method::POST, "destination-references/search"),
    (Method::POST, "destination-tests/search"),
    (Method::POST, "experiments/runs/compare"),
    (Method::POST, "experiments/runs/metric-histories"),
    (Method::POST, "experiments/runs/search"),
    (Method::POST, "experiments/runs/{run_id}/hardware"),
    (Method::POST, "experiments/runs/{run_id}/table-preview"),
    (Method::POST, "experiments/runs/{run_id}/tables"),
    (Method::POST, "observe/attributes"),
    (Method::POST, "observe/logs/detail"),
    (Method::POST, "observe/logs/search"),
    (Method::POST, "observe/logs/timeline"),
    (Method::POST, "observe/metrics/group-keys"),
    (Method::POST, "observe/metrics/names"),
    (Method::POST, "observe/metrics/points"),
    (Method::POST, "observe/metrics/series"),
    (Method::POST, "observe/overview/section"),
    (Method::POST, "observe/overview/selectors"),
    (Method::POST, "observe/spans/search"),
    (Method::POST, "observe/traces/search"),
    (Method::POST, "observe/traces/summary"),
    (Method::POST, "observe/traces/{trace_id}/spans"),
    (Method::POST, "observe/values"),
    (Method::POST, "query"),
    (Method::POST, "query/predicate"),
    (
        Method::POST,
        "verification/executions/{execution_id}/publications/{step_id}/{name}/download",
    ),
    (Method::POST, "verification/reviews/members"),
    (Method::POST, "verification/reviews/search"),
    (Method::POST, "verification/search"),
    (Method::POST, "verification/summary"),
    (Method::POST, "verification/values"),
    // Ending work that was already accepted.
    (Method::POST, "analytics/assets/{id}/archive"),
    (Method::POST, "cards/upload/{id}/abort"),
    (Method::POST, "cards/upload/{id}/complete"),
    (Method::POST, "cards/upload/{id}/part-url"),
    (Method::PUT, "cards/upload/local/{id}"),
    (Method::POST, "cards/{card_uid}/complete"),
    (Method::POST, "experiments/runs/{run_id}/end"),
    (
        Method::POST,
        "verification/executions/{execution_id}/approvals/{approval_id}",
    ),
    (
        Method::POST,
        "verification/executions/{execution_id}/cancel",
    ),
    // Paying, deletion recovery, changing the plan and the workspace's own limits.
    (Method::POST, "tenant/deletion"),
    (Method::POST, "tenant/deletion/restore"),
    (Method::POST, "tenant/subscription"),
    (Method::POST, "tenant/subscription/portal"),
    (Method::PUT, "tenant/policy/resources"),
    // Removing members, and keeping sign-in, access and secrets under control.
    (Method::POST, "access/bindings"),
    (Method::POST, "access/groups"),
    (
        Method::PUT,
        "access/groups/{group_id}/members/{principal_id}",
    ),
    (Method::PUT, "access/roles/{role}"),
    (
        Method::POST,
        "admin/gateway/provider-credentials/{name}/renew-encryption",
    ),
    (
        Method::POST,
        "admin/gateway/provider-credentials/{name}/revoke",
    ),
    (Method::PUT, "admin/trusted-issuers/client-secret"),
    (Method::POST, "admin/trusted-issuers/renew-encryption"),
    (Method::PUT, "identity/login-policy"),
    (Method::POST, "identity/oidc/active/deactivate"),
    (Method::PUT, "identity/oidc/candidate"),
    (Method::POST, "identity/oidc/candidate/activate"),
    (Method::POST, "identity/oidc/candidate/test"),
    (
        Method::POST,
        "identity/oidc/connections/{id}/renew-encryption",
    ),
    (
        Method::POST,
        "operator-connections/{connection_id}/renew-encryption",
    ),
    (
        Method::POST,
        "principals/users/{principal_id}/password-reset",
    ),
    (Method::POST, "principals/{id}/revoke"),
    (Method::POST, "principals/{principal_id}/credentials"),
    (
        Method::PUT,
        "principals/{principal_id}/workload-restriction",
    ),
];

/// The one operation that asks the policy itself, inside its own deadline.
///
/// Direct verification bounds every wait from the request's arrival, a cold
/// policy read included, and answers its own timeout. Asking here first would
/// wait outside that deadline. Its owner refuses everything this layer would,
/// for every caller, before it looks up what the request names.
const ADMITS_ITSELF: (Method, &str) = (Method::POST, "verification/execute");

/// The authenticated tenant routes' authorization handles and policy cache.
pub type SeatLimit = (AuthHandles, Arc<TenantPolicies>);

/// Refuse a normal write of a workspace over its plan's seats or restricted for
/// nonpayment, before its handler runs, and any request a closed subscription
/// no longer allows its caller.
///
/// Reads, cleanup and everything in [`STILL_AVAILABLE`] pass without reading
/// the policy unless the deployment sells plans. Everything else answers from
/// the policy cache, so a cached tenant costs no SQL. [`ADMITS_ITSELF`] alone
/// passes unasked. Layered inside authentication and the tenant route check.
pub async fn require_seats(
    State((handles, policies)): State<SeatLimit>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|path| tenant_resource(path.as_str()));
    if (request.method(), route) == (&ADMITS_ITSELF.0, Some(ADMITS_ITSELF.1)) {
        return next.run(request).await;
    }
    let kept = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS | Method::DELETE
    ) || STILL_AVAILABLE
        .iter()
        .any(|(method, kept)| method == request.method() && Some(*kept) == route);
    if let Some(principal) = request.extensions().get::<AuthenticatedPrincipal>() {
        let principal = principal.principal();
        let operator = handles.postgres().operator_pool();
        let needed = match (request.method(), route) {
            (&Method::GET, Some("tenant/subscription")) => ReviewAccess::ReadSubscription,
            (&Method::GET, Some("tenant/deletion"))
            | (&Method::POST, Some("tenant/deletion/restore")) => ReviewAccess::RecoverDeletion,
            _ => ReviewAccess::None,
        };
        let admitted = async {
            policies
                .admit_caller(operator.as_ref(), principal, needed)
                .await?;
            if kept {
                return Ok(());
            }
            policies
                .admit(operator.as_ref(), principal.tenant_id, &[])
                .await
        };
        if let Err(error) = admitted.await {
            return WyrdErrorResponse(error).into_response();
        }
    }
    next.run(request).await
}
