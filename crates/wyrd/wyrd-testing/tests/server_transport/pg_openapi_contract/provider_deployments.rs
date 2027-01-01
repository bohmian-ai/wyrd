//! The served contract of gateway provider deployment writes.

use serde_json::{Value, json};
use wyrd_testing::WyrdTestServer;

use super::{resolve_schema, served_document};

/// The JSON body schema of `message`, a request body or a response.
fn body(message: &Value) -> &Value {
    &message["content"]["application/json"]["schema"]
}

/// Both deployment writes publish typed bodies whose adapter admits `mistral`
/// and `meta` by name alone, described as Chat Completions at a fixed endpoint
/// with Meta's authorization caveat, while `grok` is still described as refused.
///
/// # Panics
/// Panics when the test server fails or the served document differs.
#[tokio::test]
async fn deployment_writes_publish_the_mistral_and_meta_adapters() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let collection = "/v1/tenants/{tenantKey}/admin/gateway/provider-deployments";
    let apply = &document["paths"][collection]["post"];
    let put = &document["paths"][format!("{collection}/{{name}}")]["put"];
    for (schema, name) in [
        (body(&apply["requestBody"]), "ProviderDeploymentsApply"),
        (
            body(&apply["responses"]["200"]),
            "ProviderDeploymentsApplied",
        ),
        (body(&put["requestBody"]), "ProviderDeployment"),
    ] {
        assert_eq!(schema["$ref"], format!("#/components/schemas/{name}"));
    }

    let applied = resolve_schema(&document, body(&apply["requestBody"]));
    let applied = resolve_schema(&document, &applied["properties"]["deployments"]["items"]);
    let written = resolve_schema(&document, body(&put["requestBody"]));
    let described = |deployment: &Value, adapter: &str| {
        let adapters = resolve_schema(&document, &deployment["properties"]["adapter"]);
        let arms = adapters["oneOf"].as_array().expect("adapters are listed");
        let arm = arms.iter().find(|arm| arm["enum"] == json!([adapter]));
        let arm = arm.unwrap_or_else(|| panic!("{adapter} is a plain name: {adapters}"));
        assert_eq!(arm["type"], "string", "{adapter} takes no address");
        let text = arm["description"]
            .as_str()
            .expect("the adapter is described");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    for deployment in [applied, written] {
        for adapter in ["mistral", "meta"] {
            let text = described(deployment, adapter);
            assert!(text.contains("Chat Completions"), "{text}");
            assert!(text.contains("its own fixed endpoint"), "{text}");
            assert!(!text.contains("refuses to write"), "{text}");
        }
        assert!(described(deployment, "meta").contains("require its written authorization"));
        assert!(described(deployment, "grok").contains("refuses to write it"));
    }

    server.shutdown().await.expect("server shuts down");
}
