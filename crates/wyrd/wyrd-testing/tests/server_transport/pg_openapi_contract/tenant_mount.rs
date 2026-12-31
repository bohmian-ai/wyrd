//! Operation inventories on either side of the tenant mount, and the contract
//! of the capability read mounted outside it.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use wyrd_testing::WyrdTestServer;

use super::{PROBLEM_MEDIA_TYPE, served_document};

/// Every `METHOD path` operation the server served before tenant product
/// routes moved under `/v1/tenants/{tenantKey}`, captured from the served
/// document at that commit, one per line.
pub(super) const PRE_TENANT_MOUNT_OPERATIONS: &str =
    include_str!("../pre_tenant_mount_operations.txt");

/// Every operation added since the tenant mount, as it is served: tenant
/// discovery and permissions, cancelling a platform re-authentication,
/// workspace reservation, Gateway capability discovery, the Home, Gateway usage, Observe, usage summary and
/// Verify reads, short links, the stored-object listing, Bifrost bulk load,
/// Experiment console reads, notification destinations with their test send,
/// references and delivery history, and workspace deletion with its undo,
/// operator holds and the erasure an operator approves after review.
pub(super) const POST_TENANT_MOUNT_OPERATIONS: [&str; 64] = [
    "GET /auth/tenant",
    "DELETE /platform/browser/oidc/reauth",
    "POST /platform/tenants/reservations",
    "POST /platform/tenants/{tenant_id}/owner-invitation",
    "DELETE /platform/tenants/{tenant_id}/owner-invitation",
    "GET /platform/tenants/{tenant_id}/deletion",
    "POST /platform/tenants/{tenant_id}/deletion",
    "DELETE /platform/tenants/{tenant_id}/holds/{hold_id}",
    "PUT /platform/tenants/{tenant_id}/holds/{hold_id}",
    "GET /v1/access/permissions",
    "GET /v1/gateway/capabilities",
    "POST /v1/tenants/{tenantKey}/admin/gateway/usage/models",
    "POST /v1/tenants/{tenantKey}/admin/gateway/usage/summary",
    "POST /v1/tenants/{tenantKey}/analytics/home/services",
    "POST /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load",
    "POST /v1/tenants/{tenantKey}/destination-deliveries/latest",
    "POST /v1/tenants/{tenantKey}/destination-deliveries/search",
    "GET /v1/tenants/{tenantKey}/destination-deliveries/{dispatch_id}",
    "POST /v1/tenants/{tenantKey}/destination-references/search",
    "POST /v1/tenants/{tenantKey}/destination-tests",
    "POST /v1/tenants/{tenantKey}/destination-tests/search",
    "GET /v1/tenants/{tenantKey}/destinations",
    "POST /v1/tenants/{tenantKey}/destinations",
    "DELETE /v1/tenants/{tenantKey}/destinations/{destination_id}",
    "GET /v1/tenants/{tenantKey}/destinations/{destination_id}",
    "PATCH /v1/tenants/{tenantKey}/destinations/{destination_id}",
    "POST /v1/tenants/{tenantKey}/experiments/runs/compare",
    "POST /v1/tenants/{tenantKey}/experiments/runs/metric-histories",
    "POST /v1/tenants/{tenantKey}/experiments/runs/{run_id}/hardware",
    "POST /v1/tenants/{tenantKey}/experiments/runs/{run_id}/table-preview",
    "POST /v1/tenants/{tenantKey}/experiments/runs/{run_id}/tables",
    "POST /v1/tenants/{tenantKey}/observe/attributes",
    "POST /v1/tenants/{tenantKey}/observe/logs/detail",
    "POST /v1/tenants/{tenantKey}/observe/logs/search",
    "POST /v1/tenants/{tenantKey}/observe/logs/timeline",
    "POST /v1/tenants/{tenantKey}/observe/metrics/group-keys",
    "POST /v1/tenants/{tenantKey}/observe/metrics/names",
    "POST /v1/tenants/{tenantKey}/observe/metrics/points",
    "POST /v1/tenants/{tenantKey}/observe/metrics/series",
    "POST /v1/tenants/{tenantKey}/observe/overview/section",
    "POST /v1/tenants/{tenantKey}/observe/overview/selectors",
    "POST /v1/tenants/{tenantKey}/observe/spans/search",
    "POST /v1/tenants/{tenantKey}/observe/traces/search",
    "POST /v1/tenants/{tenantKey}/observe/traces/summary",
    "POST /v1/tenants/{tenantKey}/observe/traces/{trace_id}/spans",
    "GET /v1/tenants/{tenantKey}/observe/traces/{trace_id}/spans/{span_id}",
    "POST /v1/tenants/{tenantKey}/observe/values",
    "POST /v1/tenants/{tenantKey}/short-links",
    "GET /v1/tenants/{tenantKey}/short-links/{link_id}",
    "GET /v1/tenants/{tenantKey}/storage/objects",
    "GET /v1/tenants/{tenantKey}/tenant/deletion",
    "POST /v1/tenants/{tenantKey}/tenant/deletion",
    "POST /v1/tenants/{tenantKey}/tenant/deletion/restore",
    "GET /v1/tenants/{tenantKey}/usage/summary",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/drift",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/group-members",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/inputs/{slot}",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}/text",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/review",
    "POST /v1/tenants/{tenantKey}/verification/reviews/members",
    "POST /v1/tenants/{tenantKey}/verification/reviews/search",
    "POST /v1/tenants/{tenantKey}/verification/search",
    "POST /v1/tenants/{tenantKey}/verification/summary",
    "POST /v1/tenants/{tenantKey}/verification/values",
];

/// `/v1` paths that stay outside the tenant mount, each matching itself and
/// its sub-paths: OTLP ingest, the GitHub App setup, OAuth callback and
/// signed webhook, gateway capability discovery, and the provider-compatible
/// gateway ingress.
const UNSCOPED_V1_PATHS: [&str; 18] = [
    "/v1/traces",
    "/v1/metrics",
    "/v1/logs",
    "/v1/integrations/github/setup",
    "/v1/integrations/github/callback",
    "/v1/integrations/github/webhook",
    "/v1/gateway/capabilities",
    "/v1/chat/completions",
    "/v1/messages",
    "/v1/systemone",
    "/v1/decisions",
    "/v1/embeddings",
    "/v1/responses",
    "/v1/models",
    "/v1/audio",
    "/v1/images",
    "/v1/batches",
    "/v1/files",
];

/// Whether `path` is one of [`UNSCOPED_V1_PATHS`] or below one.
pub(super) fn stays_unscoped(path: &str) -> bool {
    UNSCOPED_V1_PATHS.iter().any(|kept| {
        path.strip_prefix(kept)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Move one pre-mount operation to where the tenant mount serves it: a `/v1`
/// tenant product path gains the `/v1/tenants/{tenantKey}` prefix; every
/// other path is unchanged.
///
/// # Panics
/// Panics when the line is not `METHOD path`.
pub(super) fn under_tenant_mount(operation: &str) -> String {
    let (method, path) = operation.split_once(' ').expect("METHOD path");
    match path.strip_prefix("/v1/") {
        Some(resource) if !stays_unscoped(path) => {
            format!("{method} /v1/tenants/{{tenantKey}}/{resource}")
        }
        _ => operation.to_owned(),
    }
}

/// Capability discovery, mounted outside the tenant prefix, publishes its
/// typed page, its bounded query options and its problem+json refusals.
///
/// # Panics
/// Panics when the test server fails or the operation's contract differs.
#[tokio::test]
async fn capability_discovery_publishes_its_typed_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let operation = &document["paths"]["/v1/gateway/capabilities"]["get"];
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/GatewayCapabilitiesPage"
    );
    for (status, codes) in [
        (
            "400",
            &[
                "WYRD_GATEWAY_400_INVALID_REQUEST",
                "WYRD_AUTH_400_BAD_TOKEN_FORMAT",
            ][..],
        ),
        (
            "401",
            &[
                "WYRD_AUTH_401_UNAUTHENTICATED",
                "WYRD_AUTH_401_INVALID_TOKEN",
                "WYRD_AUTH_401_TOKEN_EXPIRED",
            ],
        ),
        ("402", &["WYRD_AUTH_402_SUBSCRIPTION_UNPAID"]),
        (
            "503",
            &[
                "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
                "WYRD_AUTH_503_VERIFY_UNAVAILABLE",
            ],
        ),
        ("default", &["WYRD_SPEC_500_INTERNAL"]),
    ] {
        let response = &operation["responses"][status];
        assert_eq!(
            response["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"],
            "#/components/schemas/WyrdProblem",
            "{status} is published as problem+json"
        );
        let described = response["description"].as_str().unwrap_or_default();
        for code in codes {
            assert!(
                described.contains(code),
                "{status} names {code}: {described}"
            );
        }
    }
    let options: BTreeMap<&str, &Value> = operation["parameters"]
        .as_array()
        .expect("query options")
        .iter()
        .filter_map(|option| Some((option["name"].as_str()?, option)))
        .collect();
    let names: Vec<&str> = options.keys().copied().collect();
    assert_eq!(names, ["cursor", "limit", "model"]);
    assert!(options.values().all(|option| option["required"] != true));
    let limit = &options["limit"]["schema"];
    assert_eq!(
        (&limit["minimum"], &limit["maximum"]),
        (&json!(1), &json!(100))
    );

    server.shutdown().await.expect("server shuts down");
}
