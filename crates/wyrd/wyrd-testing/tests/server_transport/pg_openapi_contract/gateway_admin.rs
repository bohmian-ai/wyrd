//! The published contract of gateway administration.

use super::*;

/// Every gateway administration operation publishes its common and
/// route-specific refusals as `application/problem+json` `WyrdProblem` bodies,
/// and only the routes that can meet a credential conflict publish a 409. The
/// composite apply publishes its typed request and response. Each built-in
/// adapter a deployment may name says whether this release can write it.
///
/// # Panics
/// Panics when the test server fails or an operation's contract differs.
#[tokio::test]
async fn gateway_operations_publish_problem_json_refusals() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let credential = "/v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}";
    let deployment = "/v1/tenants/{tenantKey}/admin/gateway/provider-deployments/{name}";
    let collection = "/v1/tenants/{tenantKey}/admin/gateway/provider-deployments";
    let operations: [(&str, &str, &[&str]); 18] = [
        (credential, "put", &["400", "409"]),
        (credential, "get", &["400", "404"]),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/provider-credentials",
            "get",
            &[],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}/revoke",
            "post",
            &["400", "404"],
        ),
        (credential, "delete", &["400", "409"]),
        (deployment, "put", &["400"]),
        (deployment, "get", &["400", "404"]),
        (collection, "get", &[]),
        (collection, "post", &["400", "409"]),
        (deployment, "delete", &["400"]),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/fallback-policy",
            "put",
            &["400"],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/fallback-policy",
            "get",
            &[],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/fallback-policy",
            "delete",
            &[],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/governance-policy",
            "put",
            &["400", "409"],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/governance-policy",
            "get",
            &[],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/governance-policy",
            "delete",
            &[],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/capture-policy",
            "put",
            &["400"],
        ),
        (
            "/v1/tenants/{tenantKey}/admin/gateway/capture-policy",
            "get",
            &[],
        ),
    ];
    for (path, method, specific) in operations {
        let responses = &document["paths"][path][method]["responses"];
        assert_eq!(
            responses.get("409").is_some(),
            specific.contains(&"409"),
            "{method} {path} publishes 409 only for reachable conflicts"
        );
        for status in ["401", "403", "503", "default"].iter().chain(specific) {
            assert_eq!(
                responses[*status]["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"],
                "#/components/schemas/WyrdProblem",
                "{method} {path} must publish {status} as problem+json"
            );
        }
    }

    let apply = &document["paths"][collection]["post"];
    assert_eq!(
        apply["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/ProviderDeploymentsApply"
    );
    assert_eq!(
        apply["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/ProviderDeploymentsApplied"
    );

    let schemas = &document["components"]["schemas"];
    assert_eq!(
        schemas["ProviderDeployment"]["properties"]["adapter"]["$ref"],
        "#/components/schemas/ProviderAdapter"
    );
    let adapters = schemas["ProviderAdapter"]["oneOf"]
        .as_array()
        .expect("adapters are alternatives");
    let described = |adapter: &str| {
        let variant = adapters
            .iter()
            .find(|variant| variant["enum"] == serde_json::json!([adapter]));
        let variant = variant.unwrap_or_else(|| panic!("{adapter} is published: {adapters:?}"));
        variant["description"].as_str().expect("described")
    };
    for closed in ["mistral", "meta"] {
        let text = described(closed);
        assert!(text.contains("Read from storage only"), "{closed}: {text}");
    }
    for writable in ["deepseek", "grok"] {
        let text = described(writable);
        assert!(!text.contains("storage only"), "{writable}: {text}");
        assert!(text.contains("stateless Responses"), "{writable}: {text}");
    }
    assert!(described("grok").contains("store: false"));

    server.shutdown().await.expect("server shuts down");
}
