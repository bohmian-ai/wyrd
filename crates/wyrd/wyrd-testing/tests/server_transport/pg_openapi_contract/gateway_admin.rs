//! The published contract of gateway administration.

use super::*;

/// Every gateway administration operation publishes its common and
/// route-specific refusals as `application/problem+json` `WyrdProblem` bodies,
/// and only the routes that can meet a credential conflict publish a 409. The
/// composite apply publishes its typed request and response.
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

    server.shutdown().await.expect("server shuts down");
}

/// Both deployment writes publish typed bodies whose adapter admits every
/// built-in by name alone, each described by what it serves at its own fixed
/// endpoint: Grok with its storage rule and Meta with its authorization caveat.
///
/// # Panics
/// Panics when the test server fails or the served document differs.
#[tokio::test]
async fn deployment_writes_publish_every_built_in_adapter() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let collection = "/v1/tenants/{tenantKey}/admin/gateway/provider-deployments";
    let body = |path: &str, method: &str| {
        let request = &document["paths"][path][method]["requestBody"];
        &request["content"]["application/json"]["schema"]
    };
    let put = body(&format!("{collection}/{{name}}"), "put");
    assert_eq!(put["$ref"], "#/components/schemas/ProviderDeployment");
    let apply = resolve_schema(&document, body(collection, "post"));
    assert_eq!(&apply["properties"]["deployments"]["items"], put);

    let deployment = resolve_schema(&document, put);
    let adapters = resolve_schema(&document, &deployment["properties"]["adapter"]);
    let arms = adapters["oneOf"].as_array().expect("adapters are listed");
    for (adapter, claims) in [
        ("deepseek", ["Chat Completions and stateless Responses", ""]),
        ("grok", ["stateless Responses", "store: false"]),
        ("mistral", ["Chat Completions", ""]),
        (
            "meta",
            ["Chat Completions", "require its written authorization"],
        ),
    ] {
        let arm = arms.iter().find(|arm| arm["enum"] == json!([adapter]));
        let arm = arm.unwrap_or_else(|| panic!("{adapter} is a plain name: {adapters}"));
        assert_eq!(arm["type"], "string", "{adapter} takes no address");
        let text = arm["description"].as_str().expect("described");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for claim in claims.into_iter().chain(["its own fixed endpoint"]) {
            assert!(text.contains(claim), "{adapter} {claim}: {text}");
        }
        assert!(!text.contains("storage only"), "{adapter}: {text}");
    }

    server.shutdown().await.expect("server shuts down");
}
