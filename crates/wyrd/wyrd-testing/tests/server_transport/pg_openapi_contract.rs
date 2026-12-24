//! Served-contract coverage for `GET /openapi.json`.
//!
//! Every case drives [`WyrdTestServer`], so the document under assertion is the
//! one the composed production router actually serves rather than a rendering
//! of the document type in isolation. Routing and documentation come out of one
//! `utoipa-axum` registration in the owning route modules, so the suite asserts
//! what that registration cannot make true by construction: the document is
//! served as JSON and nothing else is, the composed surface carries its nesting
//! prefix, every problem body names a real catalog code under its own status,
//! the operations that clear the document-wide security requirement are exactly
//! the ones an anonymous caller can reach, and a refusal produced at runtime
//! carries a stable code that the owning operation already documents.

use axum::response::Response;
use std::collections::BTreeSet;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use wyrd_spec::error::WyrdError;
use wyrd_spec::storage::ids::UploadId;
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// Media type RFC 9457 problem bodies are served with.
const PROBLEM_MEDIA_TYPE: &str = "application/problem+json";

/// Name the contract gives the one Wyrd authentication scheme.
const WYRD_ACCESS_TOKEN_SCHEME: &str = "wyrdAccessToken";

/// The served name of the tenant browser-session cookie scheme.
const BROWSER_SESSION_SCHEME: &str = "wyrdBrowserSession";

/// The platform console's own session cookie, required by the console
/// operations that act on an existing platform session.
const PLATFORM_BROWSER_SESSION_SCHEME: &str = "wyrdPlatformBrowserSession";

/// Console operations that require the platform session cookie and nothing else.
const PLATFORM_SESSION_PATHS: [&str; 3] = [
    "/platform/browser/session",
    "/platform/browser/password/reauth",
    "/platform/browser/oidc/reauth",
];

/// The requirement of an operation that accepts the access token or, without
/// one, a browser session.
fn token_or_browser_session() -> Value {
    serde_json::json!([{ WYRD_ACCESS_TOKEN_SCHEME: [] }, { BROWSER_SESSION_SCHEME: [] }])
}

/// The OTLP export operations, which keep their own bearer-only layer inside `/v1`.
const OTLP_PATHS: [&str; 3] = ["/v1/traces", "/v1/metrics", "/v1/logs"];

/// The GitHub App setup and OAuth callback: tenant operations a browser
/// reaches from GitHub at one fixed URL, so they stay outside the tenant mount.
const GITHUB_APP_PATHS: [&str; 2] = [
    "/v1/integrations/github/setup",
    "/v1/integrations/github/callback",
];

/// The shared permission catalog carries static vocabulary only, so it stays
/// outside the tenant mount and accepts either a bearer or a workspace-selected
/// browser session cookie (`?tenant=<key>`).
const SHARED_ACCESS_PATHS: [&str; 1] = ["/v1/access/permissions"];

/// Only tenant-scoped product operations, the fixed GitHub App routes, and the
/// shared permission catalog may accept a browser session.
fn browser_session_surface(path: &str) -> bool {
    path.starts_with("/v1/tenants/{tenantKey}/")
        || GITHUB_APP_PATHS.contains(&path)
        || SHARED_ACCESS_PATHS.contains(&path)
}

/// The OAuth client endpoints: each identifies its client by the public
/// form's `client_id`.
const OAUTH_CLIENT_OPERATIONS: [&str; 3] =
    ["/auth/token", "/auth/device_authorization", "/auth/revoke"];

/// The HTTP methods an `OpenAPI` path item may key an operation by.
const METHODS: [&str; 7] = ["get", "put", "post", "delete", "options", "head", "patch"];

/// Fetch and parse the document the assembled server serves.
///
/// Asserts the transport contract alongside the payload — status, media type,
/// and JSON shape — because a caller that cannot identify the media type cannot
/// use the document regardless of its contents.
///
/// # Panics
/// Panics when the request fails, the response is not a `200 application/json`,
/// or the body is not JSON.
async fn served_document(server: &WyrdTestServer) -> Value {
    let response = server
        .oneshot(
            Request::builder()
                .uri("/openapi.json")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the contract is served as JSON"
    );
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    serde_json::from_slice(&body).expect("the served contract is JSON")
}

/// Collect a response body and parse it as the Wyrd problem+json envelope.
///
/// # Panics
/// Panics when the body cannot be collected or is not valid JSON.
async fn problem_json(response: Response) -> Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    serde_json::from_slice(&body).expect("problem JSON")
}

/// The RFC 8693 form body that exchanges a Wyrd API key for an access token.
fn api_key_exchange(api_key: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        )
        .append_pair("subject_token", api_key)
        .append_pair("subject_token_type", "urn:wyrd:oauth:token-type:api_key")
        .finish()
}

/// Product nouns that turn an expanded `evaluation` word into an owned Wyrd
/// product name (`EvaluationRun`, `evaluation_runs`), as opposed to prose or a
/// faithful standard projection such as `GenAiEvaluationResult`.
const EVALUATION_PRODUCTS: [&str; 8] = [
    "run", "suite", "task", "job", "dataset", "report", "record", "workflow",
];

/// Return a 60-character snippet for every retired evaluation name in the
/// served document `served`.
///
/// Each case-folded `eval` occurrence must open a word: `eval` after no
/// letter, `Eval`/`EVAL` after no uppercase letter (a camel boundary). It is
/// retired when the abbreviation ends there (optionally plural), when the
/// expanded `evaluation(s)` is followed, directly or after one `_`/`-`, by an
/// [`EVALUATION_PRODUCTS`] noun that itself ends the word, or when it is the
/// bare `/evaluations` route segment. A word ends at a character that cannot
/// continue it: not lowercase for `eval`/`Eval`, not uppercase for `EVAL`.
/// Descriptive `Evaluation` prose and standard projections stay legal.
fn retired_vocabulary(served: &str) -> Vec<String> {
    let folded = served.to_ascii_lowercase();
    folded
        .match_indices("eval")
        .map(|(start, _)| start)
        .filter(|&start| {
            let word = &served[start..start + 4];
            let before = served[..start].chars().next_back();
            let opens = match word {
                "eval" => !before.is_some_and(|c| c.is_ascii_alphabetic()),
                "Eval" | "EVAL" => !before.is_some_and(|c| c.is_ascii_uppercase()),
                _ => false,
            };
            let ends = |at: usize| {
                let rest = served[at..].trim_start_matches(['s', 'S']);
                !rest.chars().next().is_some_and(|c| {
                    if word == "EVAL" {
                        c.is_ascii_uppercase()
                    } else {
                        c.is_ascii_lowercase()
                    }
                })
            };
            let expanded = start + "evaluation".len();
            if !opens {
                return false;
            }
            if ends(start + 4) {
                return true;
            }
            if !folded[start..].starts_with("evaluation") {
                return false;
            }
            if before == Some('/') && folded[expanded..].starts_with('s') && ends(expanded) {
                return true;
            }
            let noun_at = expanded
                + usize::from(folded[expanded..].starts_with('s'))
                + usize::from(
                    folded[expanded..]
                        .trim_start_matches('s')
                        .starts_with(['_', '-']),
                );
            EVALUATION_PRODUCTS
                .iter()
                .any(|noun| folded[noun_at..].starts_with(noun) && ends(noun_at + noun.len()))
        })
        .map(|start| served[start..].chars().take(60).collect())
        .collect()
}

/// Pull every `WYRD_…` stable code named in a response description.
///
/// Descriptions are prose with codes in parentheses rather than a structured
/// field, so the codes are recovered by scanning for the one prefix the catalog
/// uses and taking the identifier that follows.
fn stable_codes(description: &str) -> Vec<String> {
    description
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| token.starts_with("WYRD_"))
        .map(str::to_owned)
        .collect()
}

/// The HTTP status the catalog declares for one stable code.
///
/// [`WyrdError::from_code`] reconstructs only the variants whose fields are
/// `{ message, details }`, which leaves the delegated sub-catalogs — storage and
/// Bifrost — unreachable through it. Those codes carry their status in their own
/// second segment, which is written beside the `status = N` the derive reads, so
/// a code that disagrees with the response it is documented under is caught
/// either way.
fn catalog_status(code: &str) -> Option<u16> {
    WyrdError::from_code(code, "documented refusal".to_owned(), serde_json::json!({}))
        .map(|error| error.status())
        .or_else(|| code.split('_').nth(2)?.parse().ok())
}

/// The served document describes the routes the server mounts.
///
/// Routing and documentation come out of one `utoipa-axum` registration for
/// every route registered through `routes!`. What is pinned here is that the
/// composition actually ran: that the nesting prefix reached the operations and
/// that the surfaces mounted on both planes are present. It also pins that
/// platform connection configuration, which discovers the issuer before
/// storing it, publishes that discovery's
/// `503 WYRD_AUTH_503_DISCOVERY_UNAVAILABLE` as problem+json.
///
/// # Panics
/// Panics when the test server fails or the document lacks an expected shape.
#[tokio::test]
async fn the_served_document_describes_the_composed_surface() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let paths = document["paths"].as_object().expect("paths object");

    for path in [
        "/v1/tenants/{tenantKey}/cards",
        "/v1/tenants/{tenantKey}/cards/by-uid/{kind}/{card_uid}",
        "/v1/tenants/{tenantKey}/cards/by-ref",
        "/v1/tenants/{tenantKey}/cards/{kind}/{name}/latest",
        "/v1/tenants/{tenantKey}/cards/{kind}/{name}/versions",
        "/v1/tenants/{tenantKey}/cards/{card_uid}/artifacts",
        "/v1/tenants/{tenantKey}/cards/{card_uid}/complete",
        "/v1/tenants/{tenantKey}/cards/download/init",
        "/v1/tenants/{tenantKey}/principals/{principal_id}/credentials/{credential_id}",
        "/v1/tenants/{tenantKey}/principals",
        "/v1/tenants/{tenantKey}/principals/{principal_id}/access",
        "/v1/tenants/{tenantKey}/access/roles",
        "/v1/tenants/{tenantKey}/access/roles/{role}",
        "/v1/tenants/{tenantKey}/access/bindings",
        "/v1/tenants/{tenantKey}/access/bindings/{binding_id}",
        "/v1/tenants/{tenantKey}/access/groups",
        "/v1/tenants/{tenantKey}/access/groups/{group_id}",
        "/v1/tenants/{tenantKey}/access/groups/{group_id}/members/{principal_id}",
        "/v1/tenants/{tenantKey}/verification/bindings/{binding_id}",
        "/v1/tenants/{tenantKey}/verification/evidence",
        "/v1/tenants/{tenantKey}/verification/execute",
        "/v1/tenants/{tenantKey}/verification/enqueue",
        "/v1/tenants/{tenantKey}/verification/executions/{execution_id}",
        "/v1/tenants/{tenantKey}/bifrost/tables",
        "/v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}",
        "/auth/token",
        "/auth/device_authorization",
        "/auth/device",
        "/auth/revoke",
        "/platform/tenants",
        "/platform/stored-secrets/maintenance",
        "/platform/telemetry/status",
        "/platform/telemetry/metrics/query",
        "/platform/telemetry/traces/search",
        "/platform/telemetry/traces/{trace_id}",
        "/v1/tenants/{tenantKey}/admin/gateway/provider-credentials",
        "/v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}",
        "/v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}/revoke",
        "/v1/tenants/{tenantKey}/admin/gateway/provider-deployments",
        "/v1/tenants/{tenantKey}/admin/gateway/provider-deployments/{name}",
        "/v1/tenants/{tenantKey}/admin/gateway/fallback-policy",
        "/v1/tenants/{tenantKey}/admin/gateway/governance-policy",
        "/v1/tenants/{tenantKey}/admin/gateway/capture-policy",
        "/v1/tenants/{tenantKey}/gateway/payload-objects/{digest}",
        "/v1/chat/completions",
        "/v1/messages",
        "/v1/systemone",
        "/v1/decisions",
        "/v1beta/models/{deployment}/{target}",
    ] {
        assert!(paths.contains_key(path), "missing {path}");
        if let Some(resource) = path.strip_prefix("/v1/tenants/{tenantKey}/") {
            assert!(
                !paths.contains_key(&format!("/v1/{resource}")),
                "unscoped alias for {path}"
            );
        }
    }
    assert!(
        !paths.contains_key("/v1/tenants/{tenantKey}/principals/{principal_id}/roles"),
        "superseded role-assignment routes are not documented"
    );
    assert!(
        !paths.contains_key("/v1/tenants/{tenantKey}/cards/{card_uid}/abort"),
        "a route the server does not mount is not documented"
    );
    assert!(
        !paths.contains_key("/mcp"),
        "the MCP endpoint speaks its own protocol and is not an OpenAPI operation"
    );
    let configure = &document["paths"]["/platform/oidc/connection"]["put"]["responses"]["503"];
    assert_eq!(
        configure["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"],
        "#/components/schemas/WyrdProblem",
        "platform connection configuration publishes its discovery 503 as problem+json"
    );
    assert!(
        configure["description"]
            .as_str()
            .is_some_and(|text| text.contains("WYRD_AUTH_503_DISCOVERY_UNAVAILABLE")),
        "the 503 names the stable discovery code: {configure}"
    );

    server.shutdown().await.expect("server shuts down");
}

/// Every `METHOD path` operation the server served before tenant product
/// routes moved under `/v1/tenants/{tenantKey}`, captured from the served
/// document at that commit, one per line.
const PRE_TENANT_MOUNT_OPERATIONS: &str = include_str!("pre_tenant_mount_operations.txt");

/// Every operation added since the tenant mount, as it is served: tenant
/// discovery and permissions, the Home, Observe and Verify reads, short links,
/// and Bifrost bulk load.
const POST_TENANT_MOUNT_OPERATIONS: [&str; 30] = [
    "GET /auth/tenant",
    "GET /v1/access/permissions",
    "POST /v1/tenants/{tenantKey}/analytics/home/services",
    "POST /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load",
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
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/drift",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/group-members",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/inputs/{slot}",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}/text",
    "GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/review",
    "POST /v1/tenants/{tenantKey}/verification/search",
    "POST /v1/tenants/{tenantKey}/verification/summary",
    "POST /v1/tenants/{tenantKey}/verification/values",
];

/// `/v1` paths that stay outside the tenant mount, each matching itself and
/// its sub-paths: OTLP ingest, the GitHub App setup, OAuth callback and
/// signed webhook, and the provider-compatible gateway ingress.
const UNSCOPED_V1_PATHS: [&str; 17] = [
    "/v1/traces",
    "/v1/metrics",
    "/v1/logs",
    "/v1/integrations/github/setup",
    "/v1/integrations/github/callback",
    "/v1/integrations/github/webhook",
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

/// Move one pre-mount operation to where the tenant mount serves it: a `/v1`
/// tenant product path gains the `/v1/tenants/{tenantKey}` prefix; every
/// other path is unchanged.
///
/// # Panics
/// Panics when the line is not `METHOD path`.
fn under_tenant_mount(operation: &str) -> String {
    let (method, path) = operation.split_once(' ').expect("METHOD path");
    let unscoped = UNSCOPED_V1_PATHS.iter().any(|kept| {
        path.strip_prefix(kept)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    });
    match path.strip_prefix("/v1/") {
        Some(resource) if !unscoped => format!("{method} /v1/tenants/{{tenantKey}}/{resource}"),
        _ => operation.to_owned(),
    }
}

/// The served document holds exactly the pre-mount operations under the
/// tenant mount, plus [`POST_TENANT_MOUNT_OPERATIONS`].
///
/// Comparing every `(method, path)` pair, not selected paths, makes a dropped
/// operation or method fail here as well as an unplanned addition. Live
/// requests through the router are pinned by `console_live_route_inventory`.
///
/// # Panics
/// Panics when the test server fails or the served inventory differs.
#[tokio::test]
async fn the_served_inventory_is_the_pre_mount_inventory_under_the_tenant_mount() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let served: BTreeSet<String> = document["paths"]
        .as_object()
        .expect("paths object")
        .iter()
        .flat_map(|(path, item)| {
            METHODS
                .iter()
                .filter(|method| item.get(**method).is_some())
                .map(move |method| format!("{} {path}", method.to_uppercase()))
        })
        .collect();

    let expected: BTreeSet<String> = PRE_TENANT_MOUNT_OPERATIONS
        .lines()
        .map(under_tenant_mount)
        .chain(POST_TENANT_MOUNT_OPERATIONS.map(str::to_owned))
        .collect();

    assert_eq!(
        served.difference(&expected).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "served operations neither inventory accounts for"
    );
    assert_eq!(
        expected.difference(&served).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "pre-mount operations the server no longer serves"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The GitHub connection surface is served: its five tenant operations take
/// the Wyrd access token or the browser session and answer their documented
/// success status, and the webhook clears that requirement because GitHub
/// authenticates it by signature.
///
/// # Panics
/// Panics when the server does not start or an operation's success
/// status, security, schema or problem responses differ.
#[tokio::test]
async fn github_connection_operations_publish_their_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    for (path, method, success) in [
        ("/v1/tenants/{tenantKey}/integrations/github", "get", "200"),
        (
            "/v1/tenants/{tenantKey}/integrations/github",
            "delete",
            "200",
        ),
        (
            "/v1/tenants/{tenantKey}/integrations/github/connect",
            "post",
            "201",
        ),
        ("/v1/integrations/github/setup", "get", "302"),
        ("/v1/integrations/github/callback", "get", "200"),
    ] {
        let operation = &document["paths"][path][method];
        assert!(
            operation["responses"][success].is_object(),
            "{method} {path}"
        );
        assert_eq!(
            operation.get("security"),
            Some(&token_or_browser_session()),
            "{method} {path}"
        );
    }
    let schema = |path: &str, method: &str, status: &str| {
        document["paths"][path][method]["responses"][status]["content"]["application/json"]
            ["schema"]["$ref"]
            .clone()
    };
    for (path, method, status) in [
        ("/v1/tenants/{tenantKey}/integrations/github", "get", "200"),
        (
            "/v1/tenants/{tenantKey}/integrations/github",
            "delete",
            "200",
        ),
        ("/v1/integrations/github/callback", "get", "200"),
    ] {
        assert_eq!(
            schema(path, method, status),
            json!("#/components/schemas/GithubConnectionView"),
            "{method} {path}"
        );
    }
    assert_eq!(
        schema(
            "/v1/tenants/{tenantKey}/integrations/github/connect",
            "post",
            "201"
        ),
        json!("#/components/schemas/GithubConnectResponse")
    );
    assert_eq!(
        document["paths"]["/v1/tenants/{tenantKey}/integrations/github/connect"]["post"]["requestBody"]
            ["content"]["application/json"]["schema"]["$ref"],
        json!("#/components/schemas/GithubConnectRequest")
    );
    let webhook = &document["paths"]["/v1/integrations/github/webhook"]["post"];
    assert!(webhook["responses"]["202"].is_object(), "{webhook}");
    assert_eq!(webhook["security"], json!([{}]));
    server.shutdown().await.expect("test server shuts down");
}

/// The tenant human-connection administration surface is served with its typed
/// contract and no secret-bearing or unsupported shape.
///
/// Each of the six connection operations and the two login-policy operations
/// publishes its route-specific refusals as problem+json; the redacted view
/// and list shapes expose no secret field; the policy read carries only its
/// state, revisions, readiness and warning count; the input schema offers
/// exactly the three supported client-authentication methods (never
/// `PrivateKeyJwt`); both PUTs publish their typed request bodies; and
/// activation requires the recovery key.
#[tokio::test]
async fn identity_connection_operations_publish_their_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let operations: [(&str, &str, &[&str]); 8] = [
        (
            "/v1/tenants/{tenantKey}/identity/oidc/connections",
            "get",
            &["403", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/oidc/candidate",
            "put",
            &["400", "403", "409", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/oidc/candidate/test",
            "post",
            &["400", "403", "409", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/oidc/candidate/activate",
            "post",
            &["403", "409", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/oidc/active/deactivate",
            "post",
            &["403", "404", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/oidc/connections/{id}",
            "delete",
            &["403", "404", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/login-policy",
            "get",
            &["403", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/identity/login-policy",
            "put",
            &["400", "403", "409", "503"],
        ),
    ];
    for (path, method, statuses) in operations {
        let operation = &document["paths"][path][method];
        assert!(operation.is_object(), "missing {method} {path}");
        assert_eq!(
            operation.get("security"),
            Some(&token_or_browser_session()),
            "{method} {path} must require the Wyrd access token or the tenant browser session"
        );
        for status in statuses {
            assert_eq!(
                operation["responses"][*status]["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"],
                "#/components/schemas/WyrdProblem",
                "{method} {path} must publish {status} as problem+json"
            );
        }
    }

    assert_eq!(
        document["paths"]["/v1/tenants/{tenantKey}/identity/oidc/candidate"]["put"]["requestBody"]
            ["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/ConnectionInput",
        "the candidate PUT publishes its typed body although it reads raw bytes"
    );

    assert_eq!(
        document["paths"]["/v1/tenants/{tenantKey}/identity/login-policy"]["put"]["requestBody"]["content"]
            ["application/json"]["schema"]["$ref"],
        "#/components/schemas/LoginPolicyChange",
        "the policy PUT publishes its typed body although it reads raw bytes"
    );

    let schemas = &document["components"]["schemas"];
    // The warning is a count: the policy read names no User, identity or secret.
    let mut policy_fields: Vec<_> = schemas["LoginPolicyView"]["properties"]
        .as_object()
        .expect("LoginPolicyView publishes its properties")
        .keys()
        .map(String::as_str)
        .collect();
    policy_fields.sort_unstable();
    assert_eq!(
        policy_fields,
        [
            "connection",
            "ready",
            "require_company_sso",
            "revision",
            "users_without_company_identity"
        ]
    );
    let view_fields = schemas["HumanConnectionView"]["properties"]
        .as_object()
        .expect("HumanConnectionView publishes its properties");
    assert!(
        view_fields.keys().all(|field| !field.contains("secret")),
        "the redacted view must not carry a secret field: {:?}",
        view_fields.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        schemas["HumanClientAuth"]["enum"],
        serde_json::json!(["SecretBasic", "SecretPost", "Public"]),
        "only supported client authentication methods are offered"
    );
    let activate = &schemas["ConnectionActivate"]["required"];
    assert!(
        activate
            .as_array()
            .is_some_and(|required| required.contains(&"recovery_api_key".into())),
        "activation requires the recovery key: {activate}"
    );

    server.shutdown().await.expect("server shuts down");
}

/// Tenant human login publishes its OAuth authorization-server contract.
///
/// The browser begins at `POST /auth/browser/login`, which returns the
/// provider URL and sets the login cookie; the retired `/auth/login` and
/// `/auth/authorize` are not served. The common callback publishes the
/// browser's `303` to the tenant (with its `Location` and `Set-Cookie`) and
/// the CLI's `text/html` page, never a token body. The token endpoint takes
/// an RFC 6749 form body that offers no authorization-code grant, and RFC
/// 8414 metadata is served. The token, device authorization, and revocation forms publish
/// the public client's optional `client_id`, and each operation accepts
/// either that public form or confidential RFC 7617 Basic client
/// authentication.
#[tokio::test]
async fn tenant_login_operations_publish_their_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;

    assert!(
        document["paths"]["/auth/login"].is_null(),
        "/auth/login is retired"
    );
    assert!(
        document["paths"]["/auth/authorize"].is_null(),
        "/auth/authorize is retired"
    );
    assert!(
        document["paths"]["/auth/browser/api-key"].is_null(),
        "/auth/browser/api-key is retired"
    );
    for (path, method, statuses) in [
        (
            "/auth/browser/login",
            "post",
            &["200", "401", "403", "503"][..],
        ),
        ("/auth/browser/session", "get", &["200", "401", "503"][..]),
        ("/auth/browser/logout", "post", &["204", "403", "503"][..]),
    ] {
        let operation = &document["paths"][path][method];
        assert_eq!(
            operation["security"],
            serde_json::json!([{}]),
            "{method} {path} is reached before a session is proved"
        );
        for status in statuses {
            assert!(
                operation["responses"][status].is_object(),
                "{method} {path} documents {status}: {operation}"
            );
        }
    }
    for path in ["/auth/browser/login", "/auth/browser/logout"] {
        assert!(
            document["paths"][path]["post"]["responses"]["403"]["description"]
                .as_str()
                .is_some_and(|text| text.contains("WYRD_AUTH_403_ORIGIN_REFUSED")),
            "{path} documents its Origin refusal"
        );
    }
    let session = &document["paths"]["/auth/browser/session"]["get"];
    assert!(
        session["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|parameter| parameter["name"] == "tenant" && parameter["in"] == "query"),
        "session metadata takes the optional tenant filter: {session}"
    );
    assert!(
        document["paths"]["/.well-known/oauth-authorization-server"]["get"].is_object(),
        "RFC 8414 metadata is published"
    );

    let callback = &document["paths"]["/auth/callback"]["get"]["responses"];
    assert!(
        callback["303"]["headers"]["Location"].is_object()
            && callback["303"]["headers"]["Set-Cookie"].is_object(),
        "the browser completion redirect publishes its Location and cookie: {callback}"
    );
    assert!(
        callback["200"]["content"]["text/html"].is_object(),
        "the CLI completion page is HTML: {callback}"
    );
    assert!(
        callback["200"]["content"]["application/json"].is_null(),
        "the callback never returns a token body: {callback}"
    );
    let token = &document["paths"]["/auth/token"]["post"]["requestBody"]["content"];
    assert!(
        token["application/x-www-form-urlencoded"].is_object(),
        "the token endpoint takes a form body: {token}"
    );
    assert!(
        !document["components"]["schemas"]["TokenRequest"]
            .to_string()
            .contains("authorization_code"),
        "the token endpoint offers no authorization-code grant"
    );

    assert!(
        document["components"]["securitySchemes"]["oauthClientBasic"].is_null(),
        "no OAuth client authenticates with a secret"
    );
    for path in OAUTH_CLIENT_OPERATIONS {
        let operation = &document["paths"][path]["post"];
        assert_eq!(
            operation["security"],
            serde_json::json!([{}]),
            "{path} is reached by a public client naming itself with client_id"
        );
        let form = resolve_schema(
            &document,
            &operation["requestBody"]["content"]["application/x-www-form-urlencoded"]["schema"],
        );
        let client_id = form["allOf"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|part| resolve_schema(&document, part))
            .find(|part| part["properties"]["client_id"].is_object())
            .unwrap_or_else(|| panic!("{path} form publishes client_id: {form}"));
        assert!(
            !client_id["required"]
                .as_array()
                .is_some_and(|required| required.contains(&"client_id".into())),
            "{path} client_id is optional: {client_id}"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// The principal read projections publish their fields: the caller's own
/// email and display name on `/me`, every sign-in method, each directory
/// item's display name, method and scoped Roles, the page's status counts,
/// the `role` filter, and each Role's description and member count, with the
/// Role PUT's optional description and its length refusal.
///
/// # Panics
/// Panics when the served document omits one of them.
#[tokio::test]
async fn principal_read_projections_publish_their_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let schemas = &document["components"]["schemas"];
    let required = |schema: &str| -> Vec<String> {
        schemas[schema]["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect()
    };
    for (schema, fields, always) in [
        (
            "CurrentUserProfile",
            &["display_name", "email", "authentication"][..],
            &["authentication"][..],
        ),
        (
            "PrincipalSummary",
            &["display_name", "authentication", "roles"][..],
            &["roles"][..],
        ),
        ("PrincipalPage", &["counts"][..], &["counts"][..]),
        (
            "PrincipalStatusCounts",
            &["active", "suspended"][..],
            &["active", "suspended"][..],
        ),
        (
            "RoleView",
            &["description", "member_count"][..],
            &["member_count"][..],
        ),
        ("PutRoleRequest", &["description"][..], &[][..]),
    ] {
        for field in fields {
            assert!(
                schemas[schema]["properties"][field].is_object(),
                "{schema} publishes {field}: {}",
                schemas[schema]
            );
        }
        let required = required(schema);
        for field in always {
            assert!(
                required.iter().any(|name| name == field),
                "{schema} requires {field}"
            );
        }
    }
    assert!(
        !required("PutRoleRequest").contains(&"description".to_owned()),
        "a Role description is optional"
    );
    assert_eq!(
        schemas["AccountAuthentication"]["enum"],
        serde_json::json!(["password", "google", "github", "sso"])
    );
    assert!(
        document["paths"]["/v1/tenants/{tenantKey}/principals"]["get"]["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|parameter| parameter["name"] == "role" && parameter["in"] == "query"),
        "the directory takes the role filter"
    );
    assert!(
        documented_description(
            &document,
            "/v1/tenants/{tenantKey}/access/roles/{role}",
            "put",
            400
        )
        .contains("200 characters"),
        "the Role PUT documents its description limit"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The local backend's byte-transfer operations are public Wyrd operations and
/// are published with their real contract.
///
/// Upload initialization and download initialization hand these URLs out and
/// the shared client dispatches to them, so an independent client needs their
/// method, typed locator, binary body, authentication, and stable refusals from
/// the same document as every other operation. The in-process test server runs
/// the local backend, so both are mounted here.
#[tokio::test]
async fn local_transfer_operations_publish_their_binary_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let problem_ref = "#/components/schemas/WyrdProblem";
    let octets = "application/octet-stream";

    let upload = &document["paths"]["/v1/tenants/{tenantKey}/cards/upload/local/{id}"]["put"];
    assert!(upload.is_object(), "the local upload is a documented PUT");
    let id = upload["parameters"]
        .as_array()
        .and_then(|params| params.iter().find(|param| param["name"] == "id"))
        .expect("the upload names its identifier");
    assert_eq!(id["in"], "path");
    assert_eq!(id["required"], true);
    assert_eq!(
        id["schema"]["$ref"], "#/components/schemas/UploadId",
        "the upload locator is the typed upload identifier"
    );
    assert!(
        upload["requestBody"]["content"][octets].is_object(),
        "the upload body is raw bytes: {}",
        upload["requestBody"]
    );
    assert_eq!(
        upload["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/LocalBlobUploadResponse"
    );

    let download = &document["paths"]["/v1/tenants/{tenantKey}/cards/download/local"]["get"];
    assert!(
        download.is_object(),
        "the local download is a documented GET"
    );
    let path = download["parameters"]
        .as_array()
        .and_then(|params| params.iter().find(|param| param["name"] == "path"))
        .expect("the download names its object");
    assert_eq!(
        path["in"], "query",
        "a slash-bearing object path is one query value"
    );
    assert_eq!(path["required"], true);
    assert!(
        download["responses"]["200"]["content"][octets].is_object(),
        "the download answers with raw bytes: {}",
        download["responses"]["200"]
    );

    for (operation, specific) in [
        (upload, ["400", "404", "409"].as_slice()),
        (download, &["400", "404"]),
    ] {
        assert_eq!(
            operation.get("security"),
            Some(&token_or_browser_session()),
            "a local transfer requires the Wyrd access token or the tenant browser session"
        );
        for status in ["401", "403", "500", "503"].iter().chain(specific) {
            let response = &operation["responses"][*status];
            assert_eq!(
                response["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"], problem_ref,
                "{status} is published as WyrdProblem problem+json"
            );
            assert!(
                !stable_codes(response["description"].as_str().unwrap_or_default()).is_empty(),
                "{status} names its stable codes"
            );
        }
    }
    assert!(
        document["paths"]
            .as_object()
            .expect("paths object")
            .keys()
            .all(|key| !key.contains('*')),
        "no wildcard route template reaches the document"
    );

    server.shutdown().await.expect("server shuts down");
}

/// Every documented problem body is served as `application/problem+json` and
/// names real catalog codes for its status.
///
/// A generated client branches on the media type and on the code; declaring a
/// problem as plain `application/json`, or naming a code that disagrees with the
/// status it is documented under, breaks that branch silently.
///
/// Every operation is held to this, not a chosen subset of tags: a caller
/// reaching the storage, evaluation, authorization, or OTLP surface branches on
/// refusals exactly the way an operator branches on an administrative one.
#[tokio::test]
async fn every_problem_response_declares_its_media_type_and_stable_code() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let catalog: BTreeSet<&'static str> = WyrdError::codes().into_iter().collect();
    let mut problems = 0_usize;
    let mut defects = Vec::new();

    for (path, item) in document["paths"].as_object().expect("paths object") {
        for (method, operation) in item.as_object().expect("path item is an object") {
            let responses = operation["responses"]
                .as_object()
                .expect("an operation declares responses");
            for (status, response) in responses {
                let content = &response["content"];
                if content["application/json"]["schema"]["$ref"]
                    .as_str()
                    .is_some_and(|reference| reference.ends_with("/WyrdProblem"))
                {
                    defects.push(format!(
                        "{method} {path} {status} is problem+json as plain JSON"
                    ));
                    continue;
                }
                if !content[PROBLEM_MEDIA_TYPE].is_object() {
                    continue;
                }
                problems += 1;
                let description = response["description"].as_str().unwrap_or_default();
                let codes = stable_codes(description);
                if codes.is_empty() {
                    defects.push(format!(
                        "{method} {path} {status} names no code: {description}"
                    ));
                    continue;
                }
                // `default` is the catch-all arm rather than one status, so its
                // codes are checked for existence and nothing more.
                let expected: Option<u16> = status.parse().ok();
                for code in codes {
                    if !catalog.contains(code.as_str()) {
                        defects.push(format!(
                            "{method} {path} {status} names {code}, absent from the catalog"
                        ));
                        continue;
                    }
                    let Some(declared) = catalog_status(&code) else {
                        continue;
                    };
                    if expected.is_some_and(|expected| declared != expected) {
                        defects.push(format!(
                            "{method} {path} documents {code} under {status}, but the catalog \
                             gives it {declared}"
                        ));
                    }
                }
            }
        }
    }

    assert!(defects.is_empty(), "{}", defects.join("\n"));
    assert!(
        problems > 0,
        "the contract declares no problem responses at all"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The contract names one authentication scheme and requires it by default.
///
/// Authentication is a property of the whole surface, so the requirement is
/// declared once on the document and inherited. An operation a caller reaches
/// before it can have a session clears the requirement beside its own handler
/// with `security(())`. The only other override is the browser-session
/// cookie, offered as an alternative to — never instead of — the access token,
/// and only on the protected tenant `/v1` HTTP surface: MCP, OTLP, the platform
/// plane and gateway inference stay bearer-only. The platform console's
/// operations on an existing console session require that session's own
/// cookie instead, and no other operation names it.
#[tokio::test]
async fn every_authenticated_path_declares_the_one_wyrd_scheme() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let scheme = &document["components"]["securitySchemes"][WYRD_ACCESS_TOKEN_SCHEME];
    assert_eq!(scheme["type"], "apiKey");
    assert_eq!(scheme["in"], "header");
    assert_eq!(scheme["name"], "X-Wyrd-Access-Token");
    assert_eq!(
        document["security"],
        serde_json::json!([{ WYRD_ACCESS_TOKEN_SCHEME: [] }]),
        "the document requires the scheme by default"
    );

    let cookie = &document["components"]["securitySchemes"][BROWSER_SESSION_SCHEME];
    assert_eq!(cookie["type"], "apiKey");
    assert_eq!(cookie["in"], "cookie");
    assert_eq!(cookie["name"], "wyrd_session_{tenant}");
    let described = cookie["description"].as_str().unwrap_or_default();
    for refusal in [
        "WYRD_AUTH_403_ORIGIN_REFUSED",
        "WYRD_SPEC_400_VALIDATION",
        "WYRD_AUTH_401_INVALID_TOKEN",
    ] {
        assert!(
            described.contains(refusal),
            "the cookie scheme documents {refusal}"
        );
    }

    let platform = &document["components"]["securitySchemes"][PLATFORM_BROWSER_SESSION_SCHEME];
    assert_eq!(platform["type"], "apiKey");
    assert_eq!(platform["in"], "cookie");
    assert_eq!(platform["name"], "wyrd_platform_session");

    let mut cleared = BTreeSet::new();
    let mut cookie_paths = BTreeSet::new();
    let mut platform_session_paths = BTreeSet::new();
    let mut bearer_only_v1 = BTreeSet::new();
    for (path, item) in document["paths"].as_object().expect("paths object") {
        for (method, operation) in item.as_object().expect("path item is an object") {
            let Some(overridden) = operation.get("security") else {
                if path.starts_with("/v1/") {
                    bearer_only_v1.insert(path.clone());
                }
                continue;
            };
            if overridden == &token_or_browser_session() {
                assert!(
                    browser_session_surface(path),
                    "{method} {path} offers the browser session outside the tenant HTTP surface"
                );
                cookie_paths.insert(path.clone());
                continue;
            }
            if overridden == &serde_json::json!([{ PLATFORM_BROWSER_SESSION_SCHEME: [] }]) {
                assert!(
                    PLATFORM_SESSION_PATHS.contains(&path.as_str()),
                    "{method} {path} requires the platform console session outside the console"
                );
                platform_session_paths.insert(path.as_str());
                continue;
            }
            // utoipa renders `security(())` as one empty requirement object,
            // which is OpenAPI's way of saying the operation needs nothing.
            assert!(
                overridden == &serde_json::json!([]) || overridden == &serde_json::json!([{}]),
                "{method} {path} overrides the document requirement with a second scheme"
            );
            cleared.insert(path.clone());
        }
    }
    assert!(
        !cleared.is_empty(),
        "sign-in and credential exchange cannot themselves require a session"
    );
    assert_eq!(
        platform_session_paths,
        BTreeSet::from(PLATFORM_SESSION_PATHS),
        "each console session operation requires the platform session cookie"
    );
    for path in [
        "/v1/tenants/{tenantKey}/identity/oidc/connections",
        "/v1/tenants/{tenantKey}/cards",
    ]
    .into_iter()
    .chain(GITHUB_APP_PATHS)
    .chain(SHARED_ACCESS_PATHS)
    {
        assert!(
            cookie_paths.contains(path),
            "{path} accepts a browser session"
        );
    }
    // OTLP export and gateway inference keep their own bearer-only layers;
    // `unauthenticated_requests_match_each_operation_declared_security` proves
    // each documented requirement against the served behavior.
    for path in OTLP_PATHS
        .into_iter()
        .chain(["/v1/chat/completions", "/v1/messages"])
    {
        assert!(bearer_only_v1.contains(path), "{path} stays bearer-only");
    }

    server.shutdown().await.expect("server shuts down");
}

/// A protected tenant operation documents only the refusals its local verifier
/// can reach.
///
/// Tenant access tokens are five-minute permission snapshots verified without
/// a database, so a request can be unauthenticated, invalid, or expired, but
/// never `WYRD_AUTH_401_CREDENTIAL_REVOKED`: revocation refuses the next
/// issuance instead. Operations that clear the document requirement (issuance)
/// and the platform plane, which revalidates current state, are excluded.
#[tokio::test]
async fn protected_tenant_operations_document_no_revocation_refusal() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;

    let mut protected = 0;
    for (path, item) in document["paths"].as_object().expect("paths object") {
        if path.starts_with("/platform") {
            continue;
        }
        for (method, operation) in item.as_object().expect("path item is an object") {
            if !METHODS.contains(&method.as_str()) || operation.get("security").is_some() {
                continue;
            }
            protected += 1;
            let description = operation["responses"]["401"]["description"]
                .as_str()
                .unwrap_or_default();
            assert!(
                !stable_codes(description).contains(&"WYRD_AUTH_401_CREDENTIAL_REVOKED".to_owned()),
                "{method} {path} documents a revocation refusal its verifier cannot emit"
            );
        }
    }
    assert!(
        protected > 0,
        "the document serves protected tenant operations"
    );

    server.shutdown().await.expect("server shuts down");
}

/// No operation documents a refusal caused by audit.
///
/// Permissions block and audits do not: every decision is staged on the
/// non-blocking process audit outbox, so no response can be an audit failure.
/// A response description that pairs audit with unavailability or failure
/// would tell a caller to handle a refusal the server never emits.
///
/// # Panics
///
/// Panics when the server cannot start or any response description names an
/// audit-caused failure.
#[tokio::test]
async fn no_operation_documents_an_audit_caused_refusal() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let mut defects = Vec::new();

    for (path, item) in document["paths"].as_object().expect("paths object") {
        for (method, operation) in item.as_object().expect("path item is an object") {
            let Some(responses) = operation["responses"].as_object() else {
                continue;
            };
            for (status, response) in responses {
                let description = response["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase();
                if description.contains("audit")
                    && ["unavailable", "could not", "cannot", "fail"]
                        .iter()
                        .any(|failure| description.contains(failure))
                {
                    defects.push(format!("{method} {path} {status}: {description}"));
                }
            }
        }
    }
    assert!(defects.is_empty(), "{}", defects.join("\n"));

    server.shutdown().await.expect("server shuts down");
}

/// Every public Bifrost table, query, and lifecycle operation publishes its
/// pre-stream refusals as typed `WyrdProblem` bodies, and the table edit
/// publishes its typed request and committed description.
///
/// # Panics
///
/// Panics when the server cannot start or shut down, or an operation omits a
/// typed refusal, request, or response schema.
#[tokio::test]
async fn bifrost_operations_publish_typed_problem_refusals() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let problem_ref = "#/components/schemas/WyrdProblem";
    let operations: [(&str, &str, &[&str]); 8] = [
        (
            "/v1/tenants/{tenantKey}/bifrost/tables",
            "post",
            &["400", "409", "503"],
        ),
        ("/v1/tenants/{tenantKey}/bifrost/tables", "get", &["503"]),
        (
            "/v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}",
            "get",
            &["400", "404", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}",
            "patch",
            &["400", "404", "409", "503"],
        ),
        ("/v1/tenants/{tenantKey}/query", "post", &["400", "503"]),
        (
            "/v1/tenants/{tenantKey}/query/running",
            "get",
            &["409", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/query/{request_id}",
            "get",
            &["400", "404", "409", "503"],
        ),
        (
            "/v1/tenants/{tenantKey}/query/{request_id}",
            "delete",
            &["400", "404", "409", "503"],
        ),
    ];
    for (path, method, specific) in operations {
        let responses = &document["paths"][path][method]["responses"];
        for status in ["401", "403", "default"].iter().chain(specific) {
            assert_eq!(
                responses[*status]["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"], problem_ref,
                "{method} {path} must publish {status} as WyrdProblem problem+json"
            );
            assert!(
                responses[*status]["content"]["application/json"].is_null(),
                "{method} {path} must not publish {status} as plain JSON"
            );
        }
    }
    let alter =
        &document["paths"]["/v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}"]["patch"];
    assert_eq!(
        alter["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/AlterTableRequest",
        "the table edit publishes its typed request"
    );
    assert_eq!(
        alter["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/BifrostTableDescription",
        "the table edit publishes the committed description"
    );

    server.shutdown().await.expect("server shuts down");
}

/// Follow `schema` to the component it names in the served `document`.
///
/// Resolves a `$ref`, and unwraps the single non-null alternative utoipa emits
/// for an optional reference (`oneOf`/`anyOf`/`allOf` with a `null` arm), so a
/// caller can walk a property chain without caring how optionality is encoded.
///
/// # Panics
/// Panics when a `$ref` is not a local component reference.
fn resolve_schema<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .expect("schema references are local components");
        return resolve_schema(document, &document["components"]["schemas"][name]);
    }
    for combinator in ["oneOf", "anyOf", "allOf"] {
        if let Some(arms) = schema[combinator].as_array() {
            let mut concrete = arms.iter().filter(|arm| arm["type"] != "null");
            if let (Some(arm), None) = (concrete.next(), concrete.next()) {
                return resolve_schema(document, arm);
            }
        }
    }
    schema
}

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

/// The public gateway inference ingress publishes typed request, success, and
/// native error contracts.
///
/// Chat completions publishes both JSON and `text/event-stream` success; every
/// media route publishes its request media type; every `OpenAI`-compatible
/// route publishes typed bodies and the `OpenAI` error envelope; the batch list
/// `limit` carries the bounds the runtime enforces; payload retrieval publishes
/// a binary string; and the Anthropic Messages and Gemini `GenerateContent`
/// routes publish open, typed native bodies and their own error envelopes.
/// The Responses request contract admits every input item form the gateway
/// decodes, including easy input messages and content-part tool results, and
/// refuses malformed items.
///
/// # Panics
/// Panics when the test server fails or the document lacks an expected contract.
#[tokio::test]
async fn gateway_ingress_publishes_typed_contracts() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let schemas = &document["components"]["schemas"];
    let reference = |name: &str| format!("#/components/schemas/{name}");

    let content = &document["paths"]["/v1/chat/completions"]["post"]["responses"]["200"]["content"];
    for media in ["application/json", "text/event-stream"] {
        assert!(
            content.get(media).is_some(),
            "200 must publish {media}: {content}"
        );
    }

    for (path, method, media, request, success) in [
        (
            "/v1/chat/completions",
            "post",
            "application/json",
            Some("GatewayChatCompletionsRequest"),
            Some("GatewayChatCompletion"),
        ),
        (
            "/v1/responses",
            "post",
            "application/json",
            Some("GatewayResponsesRequest"),
            Some("GatewayResponse"),
        ),
        (
            "/v1/embeddings",
            "post",
            "application/json",
            Some("GatewayEmbeddingsRequest"),
            Some("GatewayEmbeddings"),
        ),
        (
            "/v1/images/generations",
            "post",
            "application/json",
            Some("GatewayImageGenerationRequest"),
            Some("GatewayImages"),
        ),
        (
            "/v1/images/edits",
            "post",
            "multipart/form-data",
            Some("GatewayImageEditForm"),
            Some("GatewayImages"),
        ),
        (
            "/v1/images/variations",
            "post",
            "multipart/form-data",
            Some("GatewayImageVariationForm"),
            Some("GatewayImages"),
        ),
        (
            "/v1/audio/speech",
            "post",
            "application/json",
            Some("GatewaySpeechRequest"),
            None,
        ),
        (
            "/v1/audio/transcriptions",
            "post",
            "multipart/form-data",
            Some("GatewayTranscriptionForm"),
            Some("GatewayTranscription"),
        ),
        (
            "/v1/audio/translations",
            "post",
            "multipart/form-data",
            Some("GatewayTranslationForm"),
            Some("GatewayTranscription"),
        ),
        ("/v1/models", "get", "", None, Some("GatewayModelList")),
        (
            "/v1/files",
            "post",
            "multipart/form-data",
            Some("GatewayFileUploadForm"),
            Some("GatewayFile"),
        ),
        ("/v1/files/{file_id}", "get", "", None, Some("GatewayFile")),
        (
            "/v1/files/{file_id}",
            "delete",
            "",
            None,
            Some("GatewayFileDeleted"),
        ),
        (
            "/v1/batches",
            "post",
            "application/json",
            Some("GatewayBatchCreateRequest"),
            Some("GatewayBatch"),
        ),
        ("/v1/batches", "get", "", None, Some("GatewayBatchList")),
        (
            "/v1/batches/{batch_id}",
            "get",
            "",
            None,
            Some("GatewayBatch"),
        ),
        (
            "/v1/batches/{batch_id}/cancel",
            "post",
            "",
            None,
            Some("GatewayBatch"),
        ),
    ] {
        let operation = &document["paths"][path][method];
        if let Some(request) = request {
            assert_eq!(
                operation["requestBody"]["content"][media]["schema"]["$ref"],
                reference(request),
                "{method} {path} request"
            );
        }
        if let Some(success) = success {
            assert_eq!(
                operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
                reference(success),
                "{method} {path} success"
            );
        }
        assert_eq!(
            operation["responses"]["default"]["content"]["application/json"]["schema"]["$ref"],
            reference("OpenAiErrorEnvelope"),
            "{method} {path} error envelope"
        );
    }
    for (component, fields) in [
        (
            "GatewayChatCompletionsRequest",
            &["model", "messages", "temperature"][..],
        ),
        (
            "GatewayImageEditForm",
            &["model", "image", "mask", "prompt"],
        ),
        ("GatewayTranscriptionForm", &["model", "file", "language"]),
        (
            "GatewayBatchCreateRequest",
            &["input_file_id", "endpoint", "completion_window"],
        ),
        (
            "GatewayBatchList",
            &["object", "data", "first_id", "last_id", "has_more"],
        ),
        ("OpenAiError", &["message", "type", "param", "code"]),
    ] {
        for field in fields {
            assert!(
                schemas[component]["properties"].get(*field).is_some(),
                "{component} must publish {field}"
            );
        }
    }
    assert_eq!(schemas["GatewayFormFile"]["type"], "string");
    assert_eq!(schemas["GatewayFormFile"]["format"], "binary");
    assert_eq!(
        document["paths"]["/v1/tenants/{tenantKey}/gateway/payload-objects/{digest}"]["get"]["responses"]
            ["200"]["content"]["application/octet-stream"]["schema"]["$ref"],
        reference("GatewayFormFile"),
        "payload object retrieval publishes a binary string"
    );
    let limit = document["paths"]["/v1/batches"]["get"]["parameters"]
        .as_array()
        .expect("batch list parameters")
        .iter()
        .find(|parameter| parameter["name"] == "limit")
        .expect("limit parameter");
    assert_eq!(
        (&limit["schema"]["minimum"], &limit["schema"]["maximum"]),
        (&serde_json::json!(1), &serde_json::json!(100))
    );

    for (path, request, success, error) in [
        (
            "/v1/messages",
            "GatewayAnthropicMessagesRequest",
            "GatewayAnthropicMessage",
            "AnthropicErrorEnvelope",
        ),
        (
            "/v1beta/models/{deployment}/{target}",
            "GatewayGeminiGenerateContentRequest",
            "GatewayGeminiGenerateContentResponse",
            "GoogleErrorEnvelope",
        ),
        (
            "/v1/systemone",
            "GatewayJevRequest",
            "GatewayJevResponse",
            "OpenAiErrorEnvelope",
        ),
        (
            "/v1/decisions",
            "GatewayGeminiDecisionsRequest",
            "GatewayGeminiDecisionsResponse",
            "OpenAiErrorEnvelope",
        ),
    ] {
        let operation = &document["paths"][path]["post"];
        assert_eq!(
            (
                &operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                &operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
                &operation["responses"]["default"]["content"]["application/json"]["schema"]["$ref"],
            ),
            (
                &serde_json::json!(reference(request)),
                &serde_json::json!(reference(success)),
                &serde_json::json!(reference(error)),
            ),
            "{path}"
        );
    }
    for (component, fields) in [
        (
            "GatewayAnthropicMessagesRequest",
            &["model", "max_tokens", "messages", "stream"][..],
        ),
        (
            "GatewayAnthropicMessage",
            &["id", "type", "content", "stop_reason", "usage"],
        ),
        ("GatewayGeminiGenerateContentRequest", &["contents"]),
        (
            "GatewayGeminiGenerateContentResponse",
            &["candidates", "usageMetadata"],
        ),
    ] {
        let schema = &schemas[component];
        for field in fields {
            assert!(
                schema["properties"].get(*field).is_some(),
                "{component} must publish {field}: {schema}"
            );
        }
        assert_ne!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "{component} must accept native extensions"
        );
    }
    for (component, fields) in [
        ("GatewayJevRequest", &["model", "state", "questions"][..]),
        ("GatewayJevResponse", &["model", "answers", "usage"]),
        (
            "GatewayGeminiDecisionsRequest",
            &["model", "input", "questions"],
        ),
        ("GatewayGeminiDecisionsResponse", &["answers", "usage"]),
    ] {
        let schema = &schemas[component];
        for field in fields {
            assert!(
                schema["properties"].get(*field).is_some(),
                "{component} must publish {field}: {schema}"
            );
        }
    }
    assert_eq!(
        schemas["GatewayJevRequest"]["additionalProperties"],
        serde_json::json!(false),
        "the Jev request contract is closed"
    );
    assert_eq!(
        schemas["GatewayJevRequest"]["properties"]["state"]["type"],
        serde_json::json!("string"),
        "the Jev state is typed text"
    );
    assert_eq!(
        schemas["GatewayGeminiDecisionsRequest"]["additionalProperties"],
        serde_json::json!(false),
        "the Gemini Decisions request contract is closed"
    );

    let responses_request = jsonschema::validator_for(&serde_json::json!({
        "$ref": reference("GatewayResponsesRequest"),
        "components": document["components"],
    }))
    .expect("the served Responses request schema compiles");
    let responses_body = |item: Value| serde_json::json!({"model": "openai/m", "input": [item]});
    for item in [
        serde_json::json!({"role": "user", "content": "go"}),
        serde_json::json!({"type": "message", "role": "assistant", "content": "ok"}),
        serde_json::json!({"role": "user", "content": [{"type": "input_text", "text": "go"}]}),
        serde_json::json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}),
        serde_json::json!({"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "hi"}]}),
    ] {
        assert!(
            responses_request.is_valid(&responses_body(item.clone())),
            "the Responses request contract admits {item}"
        );
    }
    for item in [
        serde_json::json!({"content": "go"}),
        serde_json::json!({"role": "user", "content": 7}),
        serde_json::json!({"type": "note", "role": "user", "content": "go"}),
    ] {
        assert!(
            !responses_request.is_valid(&responses_body(item.clone())),
            "the Responses request contract refuses {item}"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// Every public inference ingress publishes the optional
/// `wyrd-gateway-fallback` header with its encoding, size limits, and refusal
/// code, while ingresses that ignore it publish no such parameter. The same
/// ingresses publish the optional `wyrd-card-uid` correlation header with its
/// refusal codes and no `wyrd-card-ref` header.
///
/// # Panics
/// Panics when the server fails to start or stop or a published header
/// contract differs.
#[tokio::test]
async fn gateway_inference_ingress_publishes_the_fallback_header() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let parameter = |path: &str, name: &str| {
        document["paths"][path]["post"]["parameters"]
            .as_array()
            .and_then(|parameters| {
                parameters
                    .iter()
                    .find(|parameter| parameter["name"] == name)
            })
            .cloned()
    };
    let fallback = |path: &str| parameter(path, "wyrd-gateway-fallback");

    for path in [
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/messages",
        "/v1/systemone",
        "/v1/decisions",
        "/v1beta/models/{deployment}/{target}",
    ] {
        let header = fallback(path).unwrap_or_else(|| panic!("{path} publishes the header"));
        assert_eq!(header["in"], "header", "{path}");
        assert_ne!(header["required"], true, "{path} header is optional");
        let description = header["description"].as_str().unwrap_or_default();
        for term in [
            "unpadded base64url",
            "JCS",
            "8 KiB",
            "4 KiB",
            "WYRD_GATEWAY_400_INVALID_REQUEST",
        ] {
            assert!(description.contains(term), "{path} documents {term}");
        }
        let card_uid = parameter(path, "wyrd-card-uid")
            .unwrap_or_else(|| panic!("{path} publishes the Card UID header"));
        assert_ne!(card_uid["required"], true, "{path} Card UID is optional");
        let description = card_uid["description"].as_str().unwrap_or_default();
        for term in [
            "wyrd-run-id",
            "WYRD_GATEWAY_400_INVALID_REQUEST",
            "WYRD_VALA_403_BIFROST_CARD_SCOPE",
        ] {
            assert!(description.contains(term), "{path} documents {term}");
        }
        assert!(
            parameter(path, "wyrd-card-ref").is_none(),
            "{path} publishes no Card reference header"
        );
    }
    assert!(
        fallback("/v1/embeddings").is_none(),
        "embeddings ignores the header"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The card surface publishes its typed lifecycle, parameter, and problem
/// shapes.
///
/// Also walks the served `Card -> Status -> verification -> binding_ids`
/// chain, proving the read-side binding identities are a UUID array, and
/// serves the Repository kind with its named selection status.
///
/// # Panics
/// Panics when the server fails to start or stop or any published shape
/// differs.
#[tokio::test]
async fn card_contract_publishes_typed_lifecycle_and_problem_shapes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let paths = document["paths"].as_object().expect("paths object");

    let parameters = paths["/v1/tenants/{tenantKey}/cards"]["get"]["parameters"]
        .as_array()
        .expect("list parameters");
    let parameter_names: BTreeSet<&str> = parameters
        .iter()
        .filter_map(|parameter| parameter["name"].as_str())
        .collect();
    assert_eq!(
        parameter_names,
        BTreeSet::from([
            "tenantKey",
            "kind",
            "name",
            "version_range",
            "status",
            "filter",
            "include_prerelease",
            "limit",
            "cursor",
        ])
    );

    let card = &document["components"]["schemas"]["Card"];
    let required = card["required"].as_array().expect("Card required fields");
    assert!(required.iter().any(|field| field == "apiVersion"));
    assert_eq!(
        document["components"]["schemas"]["Spec"]["oneOf"]
            .as_array()
            .expect("typed spec alternatives")
            .len(),
        15,
        "one typed spec per registrable native Card kind"
    );
    assert!(
        document["components"]["schemas"]["CardKind"]["enum"]
            .as_array()
            .expect("Card kinds")
            .iter()
            .any(|kind| kind == "Repository"),
        "Repository is a native Card kind"
    );

    let status = resolve_schema(&document, &card["properties"]["status"]);
    let verification = resolve_schema(&document, &status["properties"]["verification"]);
    assert_eq!(
        verification, &document["components"]["schemas"]["VerificationStatus"],
        "Card status carries the named verification status"
    );
    let repository = resolve_schema(&document, &status["properties"]["repository"]);
    assert_eq!(
        repository, &document["components"]["schemas"]["RepositoryStatus"],
        "Card status carries the named Repository selection"
    );
    let binding_ids = resolve_schema(&document, &verification["properties"]["binding_ids"]);
    assert_eq!(binding_ids["type"], "array", "binding IDs are an array");
    let binding_id = resolve_schema(&document, &binding_ids["items"]);
    assert_eq!(binding_id["type"], "string");
    assert_eq!(binding_id["format"], "uuid", "each binding ID is a UUID");

    let problem = &document["components"]["schemas"]["WyrdProblem"];
    let problem_required: BTreeSet<&str> = problem["required"]
        .as_array()
        .expect("problem required fields")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(
        problem_required,
        BTreeSet::from([
            "type",
            "title",
            "status",
            "detail",
            "code",
            "details",
            "remediation",
        ])
    );

    server.shutdown().await.expect("server shuts down");
}

/// The Verification surface is exactly the typed operations listed here.
///
/// Binding status, evidence planning, deferred evidence publication, direct
/// execution, enqueue, execution
/// status, invocation and publication pages, publication read, download, and
/// local content, cancellation, an approval decision, reading and saving
/// finding feedback, the Verify search, summary and facet reads, and the input
/// slot, group member, drift, review and publication text reads of one
/// execution publish their typed
/// request and response schemas; local content answers `application/octet-stream` bytes,
/// enqueue answers `202 Accepted`, direct execution answers `200` with its
/// compact result and documents its stable refusals, execution details are
/// their own read whose requirements add the check and provenance the
/// compact requirements omit, and no other Verification
/// operation is routed: evidence plans target the shared storage upload
/// routes. The served
/// document names no retired evaluation identifier — neither an abbreviation
/// (`Eval…`, `…_EVAL_…`) nor an expanded product name (`EvaluationRun`,
/// `evaluation_runs`, `/evaluations`), while descriptive `Evaluation` prose
/// and words such as `retrieval` stay legal. A recorded tool call names
/// either one built-in by its dotted identity, the new `fs.write` and
/// `publish` included and never by its provider-facing spelling, or an
/// external tool by its exact `Mcp` Card UID and upstream name. A step publishes
/// its orchestration controls (`depends_on` with its `any_succeeded` form,
/// `when`, `foreach`, `repeat`, `speculative`) and a Verifier its `limits`;
/// invocation and publication listings report each producer's speculative
/// disposition, one of the five the contract names, and its branch item,
/// iteration, and attempt.
///
/// # Panics
/// Panics when the server fails to start or stop, when a Verification path,
/// method, status, or schema reference differs, when a recorded tool
/// identity is missing or provider-spelled, when an orchestration control,
/// disposition, or producer field is unpublished, or when the document names
/// a retired evaluation identifier.
#[tokio::test]
async fn verification_contract_publishes_sixteen_typed_operations_and_the_local_upload() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let paths = document["paths"].as_object().expect("paths object");

    let verification: BTreeSet<(&str, &str)> = paths
        .iter()
        .filter(|(path, _)| path.starts_with("/v1/tenants/{tenantKey}/verification"))
        .flat_map(|(path, item)| {
            item.as_object()
                .expect("path item object")
                .keys()
                .filter(|key| ["get", "post", "put", "patch", "delete"].contains(&key.as_str()))
                .map(move |method| (path.as_str(), method.as_str()))
        })
        .collect();
    assert_eq!(
        verification,
        BTreeSet::from([
            ("/v1/tenants/{tenantKey}/verification/search", "post"),
            ("/v1/tenants/{tenantKey}/verification/summary", "post"),
            ("/v1/tenants/{tenantKey}/verification/values", "post"),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/inputs/{slot}",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/group-members",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/drift",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/review",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}/text",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/bindings/{binding_id}",
                "get"
            ),
            ("/v1/tenants/{tenantKey}/verification/enqueue", "post"),
            ("/v1/tenants/{tenantKey}/verification/evidence", "post"),
            (
                "/v1/tenants/{tenantKey}/verification/evidence/publish",
                "post"
            ),
            ("/v1/tenants/{tenantKey}/verification/execute", "post"),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/approvals/{approval_id}",
                "post"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/cancel",
                "post"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/details",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback",
                "put"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/inputs/{slot}/download",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/invocations",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}/content",
                "get"
            ),
            (
                "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}/download",
                "post"
            ),
        ])
    );

    let schema_ref = |operation: &Value, status: &str| {
        operation["responses"][status]["content"]["application/json"]["schema"]["$ref"]
            .as_str()
            .map(str::to_owned)
    };
    let enqueue = &paths["/v1/tenants/{tenantKey}/verification/enqueue"]["post"];
    assert_eq!(
        enqueue["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/VerificationRequest"
    );
    assert_eq!(
        schema_ref(enqueue, "202").as_deref(),
        Some("#/components/schemas/EnqueueVerificationResponse")
    );
    assert_eq!(
        paths["/v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback"]["put"]["requestBody"]
            ["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/SaveFindingFeedbackRequest"
    );
    let decide = &paths["/v1/tenants/{tenantKey}/verification/executions/{execution_id}/approvals/{approval_id}"]
        ["post"];
    assert_eq!(
        decide["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/DecideApprovalRequest"
    );
    assert_eq!(
        schema_ref(decide, "200").as_deref(),
        Some("#/components/schemas/ApprovalReceipt")
    );
    let evidence = &paths["/v1/tenants/{tenantKey}/verification/evidence"]["post"];
    assert_eq!(
        evidence["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/EvidencePlanRequest"
    );
    assert_eq!(
        schema_ref(evidence, "200").as_deref(),
        Some("#/components/schemas/EvidencePlanResponse")
    );
    assert_eq!(
        schema_ref(
            &paths["/v1/tenants/{tenantKey}/verification/bindings/{binding_id}"]["get"],
            "200"
        )
        .as_deref(),
        Some("#/components/schemas/VerificationBindingStatus")
    );
    assert_eq!(
        schema_ref(
            &paths["/v1/tenants/{tenantKey}/verification/executions/{execution_id}"]["get"],
            "200"
        )
        .as_deref(),
        Some("#/components/schemas/VerificationExecutionState")
    );
    let publication = "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}";
    assert!(
        paths[format!("{publication}/content").as_str()]["get"]["responses"]["200"]["content"]
            ["application/octet-stream"]
            .is_object(),
        "local content answers bytes"
    );
    for (path, method, schema) in [
        (
            "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/invocations",
            "get",
            "InvocationPage",
        ),
        (
            "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications",
            "get",
            "PublicationPage",
        ),
        (publication, "get", "Publication"),
        (
            &format!("{publication}/download"),
            "post",
            "DownloadInitResponse",
        ),
        (
            "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/cancel",
            "post",
            "CancelExecutionResponse",
        ),
        (
            "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback",
            "get",
            "FindingFeedbackPage",
        ),
        (
            "/v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback",
            "put",
            "FindingFeedback",
        ),
    ] {
        assert_eq!(
            schema_ref(&paths[path][method], "200").as_deref(),
            Some(format!("#/components/schemas/{schema}").as_str()),
            "{method} {path}"
        );
    }
    assert_eq!(
        schema_ref(
            &paths["/v1/tenants/{tenantKey}/verification/executions/{execution_id}/details"]["get"],
            "200"
        )
        .as_deref(),
        Some("#/components/schemas/VerificationDetails")
    );
    let fields = |name: &str| -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut pending = vec![&document["components"]["schemas"][name]];
        while let Some(schema) = pending.pop() {
            let schema = resolve_schema(&document, schema);
            if let Some(properties) = schema["properties"].as_object() {
                found.extend(properties.keys().cloned());
            }
            if let Some(arms) = schema["allOf"].as_array() {
                pending.extend(arms);
            }
        }
        found
    };
    assert_eq!(
        fields("VerificationOutcome"),
        BTreeSet::from(["verdict".to_owned(), "requirements".to_owned()])
    );
    let compact = fields("RequirementResult");
    assert!(
        !compact.contains("check") && !compact.contains("provenance"),
        "{compact:?}"
    );
    let outcome = fields("OutcomeDetails");
    assert!(
        ["verdict", "requirements", "steps", "evidence"]
            .iter()
            .all(|field| outcome.contains(*field)),
        "{outcome:?}"
    );
    let described = fields("RequirementDetails");
    assert!(
        compact.is_subset(&described)
            && described.contains("check")
            && described.contains("provenance"),
        "{described:?}"
    );
    let execute = &paths["/v1/tenants/{tenantKey}/verification/execute"]["post"];
    assert_eq!(
        execute["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/VerificationRequest"
    );
    assert_eq!(
        schema_ref(execute, "200").as_deref(),
        Some("#/components/schemas/VerificationResult")
    );
    let documented: BTreeSet<&str> = execute["responses"]
        .as_object()
        .expect("execute responses object")
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        ["400", "403", "404", "413", "422", "504"]
            .iter()
            .all(|status| documented.contains(status)),
        "{documented:?}"
    );

    let tool = resolve_schema(
        &document,
        &document["components"]["schemas"]["ToolCallRecord"]["properties"]["tool"],
    );
    let arms: Vec<&Value> = ["oneOf", "anyOf"]
        .iter()
        .find_map(|combinator| tool[*combinator].as_array())
        .expect("a recorded tool is a built-in or an external tool")
        .iter()
        .map(|arm| resolve_schema(&document, arm))
        .collect();
    assert_eq!(arms.len(), 2, "{tool}");
    let tools: BTreeSet<&str> = arms
        .iter()
        .find_map(|arm| arm["enum"].as_array())
        .expect("one arm names every built-in")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let external = arms
        .iter()
        .find(|arm| arm["enum"].is_null())
        .expect("one arm names an external tool");
    let mut required: Vec<&str> = external["required"]
        .as_array()
        .expect("an external tool requires its identity")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(
        required,
        ["mcp_card_uid", "tool"],
        "an external tool is its exact Mcp Card UID and upstream name: {external}"
    );
    assert!(
        ["fs.write", "publish", "fs.read", "code.run"]
            .iter()
            .all(|name| tools.contains(name)),
        "{tools:?}"
    );
    assert!(
        tools
            .iter()
            .all(|name| name.contains('.') || *name == "publish"),
        "recorded tools keep their dotted identity, never a provider spelling: {tools:?}"
    );

    let schemas = &document["components"]["schemas"];
    let properties = |name: &str| -> BTreeSet<String> {
        let schema = resolve_schema(&document, &schemas[name]);
        let flattened = schema["allOf"].as_array().into_iter().flatten();
        let found: BTreeSet<String> = std::iter::once(schema)
            .chain(flattened)
            .filter_map(|part| part["properties"].as_object())
            .flat_map(|properties| properties.keys().cloned())
            .collect();
        assert!(!found.is_empty(), "{name} is an object schema: {schema}");
        found
    };
    let step = properties("Step");
    assert!(
        ["depends_on", "when", "foreach", "repeat", "speculative"]
            .iter()
            .all(|control| step.contains(*control)),
        "a step publishes every orchestration control: {step:?}"
    );
    assert!(
        properties("VerifierSpec").contains("limits"),
        "a Verifier publishes its authored limits"
    );
    assert!(
        schemas["DependsOn"].to_string().contains("any_succeeded"),
        "depends_on publishes its any_succeeded form: {}",
        schemas["DependsOn"]
    );
    let speculation: BTreeSet<&str> = resolve_schema(&document, &schemas["Speculation"])["enum"]
        .as_array()
        .expect("a speculative disposition is an enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        speculation,
        BTreeSet::from(["none", "pending", "admitted", "discarded", "blocked"])
    );
    for listed in ["ExecutionInvocation", "PublicationSummary"] {
        assert!(
            properties(listed).contains("speculation"),
            "{listed} reports its producer's speculative disposition"
        );
    }
    let producer = properties("Producer");
    assert!(
        ["step_id", "item_index", "iteration_index", "attempt"]
            .iter()
            .all(|field| producer.contains(*field)),
        "a producer names its branch item, iteration, and attempt: {producer:?}"
    );

    let retired = retired_vocabulary(&document.to_string());
    assert!(
        retired.is_empty(),
        "served OpenAPI names the retired evaluation vocabulary: {retired:?}"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The served verification details declare the code-mode tool records the
/// Rust contract writes: every step and detailed requirement may carry
/// `tool_calls` of the one `ToolCallRecord` component, which is optional so
/// historical results without it still conform, while the compact
/// requirement result carries none; each record may name its `recipient`,
/// optional because a historical record without one was model-directed, as
/// exactly `model` or `code`; an external call may name its pinned
/// `mcp_card`; and digest, bytes, and error keep their meaning.
///
/// # Panics
/// Panics when the server fails to start or stop, or when a record field,
/// its optionality, or its schema shape differs.
#[tokio::test]
async fn verification_tool_records_match_served_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let schemas = &document["components"]["schemas"];
    let required = |name: &str| -> BTreeSet<String> {
        schemas[name]["required"]
            .as_array()
            .map(|required| {
                required
                    .iter()
                    .filter_map(|field| field.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };

    assert!(
        schemas["RequirementResult"]["properties"]
            .get("tool_calls")
            .is_none(),
        "the compact requirement result omits tool calls"
    );
    for owner in ["StepResult", "RequirementDetails"] {
        let schema = &schemas[owner];
        let arms: Vec<&Value> = std::iter::once(schema)
            .chain(schema["allOf"].as_array().into_iter().flatten())
            .collect();
        let calls = arms
            .iter()
            .map(|arm| &arm["properties"]["tool_calls"])
            .find(|calls| !calls.is_null())
            .unwrap_or(&Value::Null);
        assert_eq!(calls["type"], "array", "{owner}: {calls}");
        assert_eq!(
            calls["items"]["$ref"], "#/components/schemas/ToolCallRecord",
            "{owner}: {calls}"
        );
        assert!(
            arms.iter()
                .filter_map(|arm| arm["required"].as_array())
                .flatten()
                .all(|field| field != "tool_calls"),
            "{owner}: a historical result without tool calls conforms"
        );
    }
    let record = &schemas["ToolCallRecord"];
    let fields: BTreeSet<&str> = record["properties"]
        .as_object()
        .expect("record properties")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        BTreeSet::from([
            "arguments",
            "error",
            "mcp_card",
            "output_sha256",
            "recipient",
            "returned_bytes",
            "tool"
        ]),
        "{record}"
    );
    assert_eq!(
        required("ToolCallRecord"),
        BTreeSet::from(["arguments", "returned_bytes", "tool"].map(str::to_owned)),
        "a historical record without a recipient conforms: {record}"
    );
    assert_eq!(
        resolve_schema(&document, &record["properties"]["recipient"])["enum"],
        serde_json::json!(["model", "code"]),
        "{record}"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The served verification contract carries grouping end to end: both
/// invocation bodies accept an optional `group_id`, execution state echoes
/// it beside the owner and the pinned source snapshot, and a binding's status
/// publishes its frozen `group_end` settings with each source slot's exact
/// binding tuple and its optional `order_by`. No alternate spelling of `group_id` is served.
///
/// # Panics
/// Panics when the server fails to start or stop, or when a grouped field,
/// its optionality, or its schema shape differs.
#[tokio::test]
async fn grouped_verification_contract_is_served() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let schemas = &document["components"]["schemas"];
    let properties = |schema: &Value| -> BTreeSet<String> {
        resolve_schema(&document, schema)["properties"]
            .as_object()
            .expect("an object schema")
            .keys()
            .cloned()
            .collect()
    };
    let required = |name: &str| -> BTreeSet<String> {
        schemas[name]["required"]
            .as_array()
            .map(|fields| {
                fields
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };

    let request = &schemas["VerificationRequest"];
    assert!(properties(request).contains("group_id"), "{request}");
    assert!(!required("VerificationRequest").contains("group_id"));
    let state = &schemas["VerificationExecutionState"];
    for field in ["group_id", "owner_card_uid", "group"] {
        assert!(properties(state).contains(field), "{field}: {state}");
        assert!(!required("VerificationExecutionState").contains(field));
    }
    let group = &state["properties"]["group"];
    assert_eq!(
        properties(group),
        BTreeSet::from(["sources"].map(str::to_owned))
    );
    let snapshot =
        &resolve_schema(&document, group)["properties"]["sources"]["additionalProperties"];
    assert_eq!(
        properties(snapshot),
        BTreeSet::from(["reference", "execution_ids"].map(str::to_owned))
    );
    let status = &schemas["VerificationBindingStatus"];
    assert!(!required("VerificationBindingStatus").contains("group_end"));
    let settings = &status["properties"]["group_end"];
    assert_eq!(
        properties(settings),
        BTreeSet::from(["after", "sources", "order_by"].map(str::to_owned))
    );
    assert!(!required("GroupEndSettings").contains("order_by"));
    let source =
        &resolve_schema(&document, settings)["properties"]["sources"]["additionalProperties"];
    assert_eq!(
        properties(source),
        BTreeSet::from(
            [
                "reference",
                "subject_occurrence_key",
                "card_uid",
                "verifier_card_uid"
            ]
            .map(str::to_owned)
        )
    );
    let served = document.to_string();
    for alias in [
        "\"groupId\"",
        "\"group\":{\"type\":\"string\"",
        "\"conversation_id\"",
    ] {
        assert!(
            !served.contains(alias),
            "no alternate group spelling: {alias}"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// Operator connection management publishes exactly its six typed
/// operations: the provider-tagged create and update bodies, the bodyless
/// encryption renewal, the redacted view, and a UUID `connection_id` path
/// parameter.
///
/// # Panics
/// Panics when the server fails to start or stop, or when an operation,
/// schema reference, or path parameter differs.
#[tokio::test]
async fn operator_connection_contract_publishes_six_typed_operations() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let paths = document["paths"].as_object().expect("paths object");
    let operations: BTreeSet<(&str, &str)> = paths
        .iter()
        .filter(|(path, _)| path.starts_with("/v1/tenants/{tenantKey}/operator-connections"))
        .flat_map(|(path, item)| {
            item.as_object()
                .expect("path item object")
                .keys()
                .filter(|key| ["get", "post", "put", "patch", "delete"].contains(&key.as_str()))
                .map(move |method| (path.as_str(), method.as_str()))
        })
        .collect();
    let item = "/v1/tenants/{tenantKey}/operator-connections/{connection_id}";
    let renew = "/v1/tenants/{tenantKey}/operator-connections/{connection_id}/renew-encryption";
    assert_eq!(
        operations,
        BTreeSet::from([
            ("/v1/tenants/{tenantKey}/operator-connections", "get"),
            ("/v1/tenants/{tenantKey}/operator-connections", "post"),
            (item, "delete"),
            (item, "get"),
            (item, "patch"),
            (renew, "post"),
        ])
    );
    let body_ref = |path: &str, method: &str| {
        paths[path][method]["requestBody"]["content"]["application/json"]["schema"]["$ref"].clone()
    };
    assert_eq!(
        body_ref("/v1/tenants/{tenantKey}/operator-connections", "post"),
        "#/components/schemas/CreateOperatorConnectionRequest"
    );
    assert_eq!(
        body_ref(item, "patch"),
        "#/components/schemas/UpdateOperatorConnectionRequest"
    );
    assert_eq!(
        paths["/v1/tenants/{tenantKey}/operator-connections"]["post"]["responses"]["201"]["content"]
            ["application/json"]["schema"]["$ref"],
        "#/components/schemas/OperatorConnectionView"
    );
    assert!(
        paths[renew]["post"]["requestBody"].is_null(),
        "renewal takes no body: {}",
        paths[renew]["post"]
    );
    assert_eq!(
        paths[renew]["post"]["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/OperatorConnectionView"
    );
    for (path, method) in [
        (item, "get"),
        (item, "patch"),
        (item, "delete"),
        (renew, "post"),
    ] {
        let schema = path_parameter_schema(&document, path, method, "connection_id");
        assert_eq!(
            schema["format"], "uuid",
            "{method} {path} connection_id: {schema}"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// Replacing a trusted issuer's secret declares both unavailable refusals it
/// returns: the auth store's code when the issuer row cannot be read or
/// swapped, and the server code when the key service cannot seal.
///
/// # Panics
/// Panics when the server fails to start or stop, or when the `503` response
/// is not a problem body naming exactly those two codes.
#[tokio::test]
async fn trusted_issuer_secret_replacement_declares_both_unavailable_codes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let unavailable = &document["paths"]["/v1/tenants/{tenantKey}/admin/trusted-issuers/client-secret"]
        ["put"]["responses"]["503"];
    assert_eq!(
        unavailable["content"][PROBLEM_MEDIA_TYPE]["schema"]["$ref"],
        "#/components/schemas/WyrdProblem",
        "{unavailable}"
    );
    let codes: BTreeSet<String> =
        stable_codes(unavailable["description"].as_str().unwrap_or_default())
            .into_iter()
            .collect();
    assert_eq!(
        codes,
        BTreeSet::from([
            "WYRD_AUTH_503_VERIFY_UNAVAILABLE".to_owned(),
            "WYRD_SERVER_503_SERVICE_UNAVAILABLE".to_owned(),
        ])
    );

    server.shutdown().await.expect("server shuts down");
}

/// Issued and listed credential ids publish the same UUID contract the revoke
/// path parameter and the MCP tools use, so no surface advertises free text.
///
/// # Panics
///
/// Panics when the server cannot start or a credential id is not published
/// with the `uuid` format.
#[tokio::test]
async fn credential_ids_publish_their_uuid_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;

    for component in ["IssuedCredential", "CredentialMetadata"] {
        let id = &document["components"]["schemas"][component]["properties"]["id"];
        assert_eq!(id["format"], "uuid", "{component}.id is a UUID: {id}");
    }

    server.shutdown().await.expect("server shuts down");
}

/// `GET /openapi.json` is the whole contract: no YAML projection is routed, and
/// the served document identifies itself as `OpenAPI` and describes real paths.
#[tokio::test]
async fn no_yaml_projection_is_routed() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let document = served_document(&server).await;
    assert!(
        document["openapi"]
            .as_str()
            .is_some_and(|v| v.starts_with('3')),
        "the served document declares its OpenAPI version"
    );
    assert!(document["info"]["title"].is_string());
    assert!(
        document["paths"]
            .as_object()
            .is_some_and(|paths| !paths.is_empty()),
        "the served document describes the server's routes"
    );

    // The edge answers an anonymous caller 401 for any unmatched path, so the
    // probe carries a credential: only a genuinely unrouted path reaches the
    // router's own not-found.
    let reader = server
        .bootstrap_service("openapi-yaml-probe", &["viewer"])
        .await
        .expect("service bootstraps");
    let token = server
        .exchange_api_key(reader.api_key().expect("machine has key"))
        .await
        .expect("api key exchanges");
    let response = server
        .oneshot_authenticated(
            &token,
            Request::builder()
                .uri("/openapi.yaml")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "no YAML projection of the document is routed"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The operations that clear their `security` requirement are exactly the
/// ones an anonymous caller can reach, and the ones that offer the browser
/// session are exactly the ones that read it. An operation that names its own
/// scheme instead, such as the platform console session cookie, is protected:
/// a credential-free caller and a tenant session cookie are both refused.
///
/// This is the behavioural replacement for the hand-written anonymous-path
/// list: each operation's own declaration is the input, and the assembled
/// server's answer to a credential-free request is the proof. Every other
/// operation must refuse with `WYRD_AUTH_401_UNAUTHENTICATED`, which is also
/// what proves it is mounted behind the default-deny layer. Each protected
/// operation is then sent a dead tenant session cookie: one documenting the
/// cookie alternative must judge it (`WYRD_AUTH_401_INVALID_TOKEN` for a safe
/// method, `WYRD_AUTH_403_ORIGIN_REFUSED` for a mutation without `Origin`), and
/// a bearer-only one must ignore it and stay unauthenticated.
#[tokio::test]
async fn unauthenticated_requests_match_each_operation_declared_security() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;

    let mut cleared = 0_usize;
    let mut browser_probes = 0_usize;
    let mut defects: Vec<String> = Vec::new();
    for (path, item) in document["paths"].as_object().expect("paths object") {
        for method in METHODS {
            let Some(operation) = item.get(method) else {
                continue;
            };
            let uri = browser_probe_uri(path);
            let response = server
                .oneshot(
                    Request::builder()
                        .method(method.to_uppercase().as_str())
                        .uri(&uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{}"))
                        .expect("request builds"),
                )
                .await
                .expect("router responds");
            let status = response.status();
            let code = if status == StatusCode::UNAUTHORIZED {
                refusal_code(&problem_json(response).await)
            } else {
                String::new()
            };

            let security = operation.get("security");
            let accepts_cookie = security == Some(&token_or_browser_session());
            let anonymous = security == Some(&json!([{}]));
            if anonymous {
                cleared += 1;
                if code == "WYRD_AUTH_401_UNAUTHENTICATED" {
                    defects.push(format!(
                        "{method} {path} clears the security requirement but refused an \
                         anonymous caller as unauthenticated"
                    ));
                }
            } else if code != "WYRD_AUTH_401_UNAUTHENTICATED" {
                defects.push(format!(
                    "{method} {path} inherits the document-wide security requirement but \
                     answered {status} ({code}) without a token"
                ));
            }
            if anonymous {
                continue;
            }

            let probed = server
                .oneshot(
                    Request::builder()
                        .method(method.to_uppercase().as_str())
                        .uri(&uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(
                            header::COOKIE,
                            "wyrd_session_test-tenant-1=test-tenant-1.dead",
                        )
                        .body(Body::from("{}"))
                        .expect("request builds"),
                )
                .await
                .expect("router responds");
            let probed_status = probed.status();
            let probed_code = refusal_code(&problem_json(probed).await);
            let expected = match (accepts_cookie, method) {
                (false, _) => (StatusCode::UNAUTHORIZED, "WYRD_AUTH_401_UNAUTHENTICATED"),
                (true, "get" | "head" | "options") => {
                    (StatusCode::UNAUTHORIZED, "WYRD_AUTH_401_INVALID_TOKEN")
                }
                (true, _) => (StatusCode::FORBIDDEN, "WYRD_AUTH_403_ORIGIN_REFUSED"),
            };
            if (probed_status, probed_code.as_str()) != expected {
                defects.push(format!(
                    "{method} {path} (cookie alternative documented: {accepts_cookie}) answered \
                     {probed_status} ({probed_code}) to a dead session cookie, not {expected:?}"
                ));
            }
            browser_probes += usize::from(accepts_cookie);
        }
    }

    assert!(cleared > 0, "some operations clear the requirement");
    assert!(
        browser_probes > 0,
        "some operations accept a browser session"
    );
    assert!(defects.is_empty(), "{}", defects.join("\n"));

    server.shutdown().await.expect("server shuts down");
}

/// The stable Wyrd code a refusal body carries, whatever envelope it uses.
///
/// Wyrd surfaces answer with problem+json, whose `code` names it. The public
/// gateway inference ingress answers in the calling SDK's own envelope instead:
/// `OpenAI` and Anthropic carry the code in `error.code`, and Google carries it
/// as the `reason` of its `ErrorInfo` detail. Returns an empty string when the
/// body names no code.
fn refusal_code(body: &Value) -> String {
    body["code"]
        .as_str()
        .or_else(|| body["error"]["code"].as_str())
        .or_else(|| body["error"]["details"][0]["reason"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Address `path` at the workspace the probe's dead session cookie names.
///
/// A session cookie is read only for the workspace its request names, in the
/// path or, outside the tenant mount, in the `tenant` query parameter.
fn browser_probe_uri(path: &str) -> String {
    let uri = template_to_uri(&path.replace("{tenantKey}", "test-tenant-1"));
    if path == "/v1/access/permissions" {
        return format!("{uri}?tenant=test-tenant-1");
    }
    uri
}

/// Replace every `{template}` segment with a probe value so the path routes.
///
/// The value never reaches a handler in these probes — authentication refuses
/// first — so any non-empty segment that survives URI parsing will do.
fn template_to_uri(path: &str) -> String {
    let mut uri = String::with_capacity(path.len());
    let mut depth = 0_usize;
    for ch in path.chars() {
        match ch {
            '{' => {
                depth += 1;
                if depth == 1 {
                    uri.push_str("probe");
                }
            }
            '}' => depth -= 1,
            _ if depth == 0 => uri.push(ch),
            _ => {}
        }
    }
    uri
}

/// Return the description the document publishes for one operation's status.
///
/// # Panics
/// Panics when the operation or the status is absent, which means the runtime
/// answered with a refusal the contract does not describe at all.
fn documented_description(document: &Value, path: &str, method: &str, status: u16) -> String {
    document["paths"][path][method]["responses"][status.to_string()]["description"]
        .as_str()
        .unwrap_or_else(|| panic!("{method} {path} documents a {status} response"))
        .to_owned()
}

/// Every tracking operation that decodes a body or a query refuses input
/// outside its closed shape with `400 WYRD_SPEC_400_VALIDATION`, and lists
/// that code under its `400`.
///
/// # Panics
/// Panics when the server cannot start, the credential cannot be exchanged,
/// or a refusal disagrees with the published contract.
#[tokio::test]
async fn tracking_operations_document_their_closed_shape_refusal() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let editor = server
        .bootstrap_service("openapi-tracking", &["editor"])
        .await
        .expect("service bootstraps");
    let token = server
        .exchange_api_key(editor.api_key().expect("machine has key"))
        .await
        .expect("api key exchanges");

    let run = "/v1/tenants/{tenantKey}/experiments/runs/01a1fc00-0000-7000-8000-000000000001";
    let cases = [
        (
            "post",
            "/v1/tenants/{tenantKey}/experiments/runs".to_owned(),
            "/v1/tenants/{tenantKey}/experiments/runs",
        ),
        (
            "post",
            "/v1/tenants/{tenantKey}/experiments/runs/search".to_owned(),
            "/v1/tenants/{tenantKey}/experiments/runs/search",
        ),
        (
            "post",
            format!("{run}/records"),
            "/v1/tenants/{tenantKey}/experiments/runs/{run_id}/records",
        ),
        (
            "post",
            format!("{run}/end"),
            "/v1/tenants/{tenantKey}/experiments/runs/{run_id}/end",
        ),
        (
            "get",
            format!("{run}/metrics/auc?flush=true"),
            "/v1/tenants/{tenantKey}/experiments/runs/{run_id}/metrics/{name}",
        ),
        (
            "get",
            format!("{run}/artifacts?flush=true"),
            "/v1/tenants/{tenantKey}/experiments/runs/{run_id}/artifacts",
        ),
    ];
    for (method, uri, path) in cases {
        let body = if method == "post" {
            Body::from(json!({"flush": true}).to_string())
        } else {
            Body::empty()
        };
        let response = server
            .oneshot_authenticated(
                &token,
                Request::builder()
                    .method(method.to_uppercase().as_str())
                    .uri(uri.replace("{tenantKey}", server.pg_fixture().tenant_slug()))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method} {uri}");
        let problem = problem_json(response).await;
        assert_eq!(
            problem["code"], "WYRD_SPEC_400_VALIDATION",
            "{method} {uri}: {problem}"
        );
        assert!(
            documented_description(&document, path, method, 400)
                .contains("WYRD_SPEC_400_VALIDATION"),
            "{method} {path} lists WYRD_SPEC_400_VALIDATION on its 400"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// A storage lookup that finds nothing must answer with the stable code its own
/// operation documents, not with an undocumented shape.
#[tokio::test]
async fn an_unknown_upload_answers_with_a_code_the_operation_documents() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let writer = server
        .bootstrap_service("openapi-storage", &["editor"])
        .await
        .expect("service bootstraps");
    let token = server
        .exchange_api_key(writer.api_key().expect("machine has key"))
        .await
        .expect("api key exchanges");

    let response = server
        .oneshot_authenticated(
            &token,
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/v1/tenants/{}/cards/upload/{}/part-url?part_number=1",
                    server.pg_fixture().tenant_slug(),
                    UploadId::new()
                ))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let problem = problem_json(response).await;
    let code = problem["code"].as_str().expect("problem carries a code");
    assert_eq!(code, "WYRD_STORAGE_404_UPLOAD_NOT_FOUND");
    assert!(
        documented_description(
            &document,
            "/v1/tenants/{tenantKey}/cards/upload/{id}/part-url",
            "post",
            404
        )
        .contains(code),
        "the owning operation names {code} on its 404"
    );

    server.shutdown().await.expect("server shuts down");
}

/// A local transfer whose locator cannot be extracted answers with the
/// canonical problem response and a code its own operation documents.
///
/// A missing or undecodable download `path` query and an undecodable upload
/// identifier are refused by the route's extractor before the handler body
/// runs, so this drives each through the assembled authenticated router and
/// checks status, problem media type, envelope shape, and the documented code.
///
/// # Panics
/// Panics when the server cannot start, a request fails, or a refusal is not
/// the documented problem response.
#[tokio::test]
async fn an_unextractable_local_transfer_locator_answers_with_a_documented_problem() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let writer = server
        .bootstrap_service("openapi-local-transfer", &["editor"])
        .await
        .expect("service bootstraps");
    let token = server
        .exchange_api_key(writer.api_key().expect("machine has key"))
        .await
        .expect("api key exchanges");

    let cases = [
        (
            "GET",
            "/v1/tenants/{tenantKey}/cards/download/local",
            "/v1/tenants/{tenantKey}/cards/download/local",
            "get",
            "WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD",
        ),
        (
            "GET",
            "/v1/tenants/{tenantKey}/cards/download/local?path=a&path=b",
            "/v1/tenants/{tenantKey}/cards/download/local",
            "get",
            "WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD",
        ),
        (
            "PUT",
            "/v1/tenants/{tenantKey}/cards/upload/local/%FF",
            "/v1/tenants/{tenantKey}/cards/upload/local/{id}",
            "put",
            "WYRD_STORAGE_400_INVALID_UPLOAD_ID",
        ),
    ];
    for (method, uri, path, operation, expected) in cases {
        let response = server
            .oneshot_authenticated(
                &token,
                Request::builder()
                    .method(method)
                    .uri(uri.replace("{tenantKey}", server.pg_fixture().tenant_slug()))
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method} {uri}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(PROBLEM_MEDIA_TYPE),
            "{method} {uri} is a problem response"
        );
        let problem = problem_json(response).await;
        assert_eq!(problem["status"], 400, "{method} {uri}: {problem}");
        assert!(problem["title"].is_string(), "{method} {uri}: {problem}");
        assert_eq!(problem["code"], expected, "{method} {uri}: {problem}");
        assert!(
            documented_description(&document, path, operation, 400).contains(expected),
            "{method} {path} names {expected} on its 400"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// Resolve one operation's path-parameter schema, following a component `$ref`.
///
/// # Panics
/// Panics when the operation does not publish the named path parameter.
fn path_parameter_schema(document: &Value, path: &str, method: &str, name: &str) -> Value {
    let schema = document["paths"][path][method]["parameters"]
        .as_array()
        .and_then(|parameters| {
            parameters
                .iter()
                .find(|parameter| parameter["name"] == name && parameter["in"] == "path")
        })
        .unwrap_or_else(|| panic!("{method} {path} publishes path parameter {name}"))["schema"]
        .clone();
    match schema["$ref"].as_str() {
        Some(reference) => {
            let component = reference.trim_start_matches("#/components/schemas/");
            document["components"]["schemas"][component].clone()
        }
        None => schema,
    }
}

/// A malformed administrative path identifier is excluded by the published
/// typed parameter and refused at runtime with the problem that operation
/// documents.
///
/// Covers one tenant principal path, one platform principal path, and one
/// platform tenant path through the assembled authenticated router: each
/// publishes a UUID-formatted parameter, and a non-UUID segment answers `400`
/// `application/problem+json` with `WYRD_SPEC_400_VALIDATION`, which the
/// operation lists under its `400`.
///
/// # Panics
/// Panics when the server cannot start, a credential cannot be exchanged, or a
/// refusal disagrees with the published contract.
#[tokio::test]
async fn a_malformed_administrative_identifier_answers_with_a_documented_problem() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let document = served_document(&server).await;
    let tenant = server
        .bootstrap_service("openapi-malformed-id", &["viewer"])
        .await
        .expect("service bootstraps");
    let tenant_token = server
        .exchange_api_key(tenant.api_key().expect("machine has key"))
        .await
        .expect("api key exchanges");
    let root = server
        .initialize_platform_root()
        .await
        .expect("platform root initializes");
    let exchanged = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/platform/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(api_key_exchange(root.expose_secret())))
                .expect("request builds"),
        )
        .await
        .expect("platform token route responds");
    assert_eq!(exchanged.status(), StatusCode::OK);
    let platform_token = problem_json(exchanged).await["access_token"]
        .as_str()
        .expect("platform session token")
        .to_owned();

    let cases = [
        (
            tenant_token.as_str(),
            "/v1/tenants/{tenantKey}/principals/not-a-uuid/credentials",
            "/v1/tenants/{tenantKey}/principals/{principal_id}/credentials",
            "principal_id",
        ),
        (
            platform_token.as_str(),
            "/platform/admins/not-a-uuid/credentials",
            "/platform/admins/{principal_id}/credentials",
            "principal_id",
        ),
        (
            platform_token.as_str(),
            "/platform/tenants/not-a-uuid",
            "/platform/tenants/{tenant_id}",
            "tenant_id",
        ),
    ];
    for (token, uri, path, parameter) in cases {
        let schema = path_parameter_schema(&document, path, "get", parameter);
        assert_eq!(
            schema["format"], "uuid",
            "{path} publishes a typed {parameter}: {schema}"
        );

        let response = server
            .oneshot_authenticated(
                token,
                Request::builder()
                    .method("GET")
                    .uri(uri.replace("{tenantKey}", server.pg_fixture().tenant_slug()))
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "GET {uri}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(PROBLEM_MEDIA_TYPE),
            "GET {uri} is a problem response"
        );
        let problem = problem_json(response).await;
        assert_eq!(problem["status"], 400, "GET {uri}: {problem}");
        assert_eq!(
            problem["code"], "WYRD_SPEC_400_VALIDATION",
            "GET {uri}: {problem}"
        );
        assert!(
            documented_description(&document, path, "get", 400)
                .contains("WYRD_SPEC_400_VALIDATION"),
            "GET {path} lists WYRD_SPEC_400_VALIDATION on its 400"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// T12: Agents replace the retired Workflow product on the served contract.
///
/// Over real HTTP against a bound server, an editor's `kind: Workflow`
/// registration is refused as an unknown Card kind; the served document names
/// no `/v1/workflow-runs` path, and none of the three retired operations is
/// routable; and the same editor still registers a Prompt and then the Agent
/// that executes it.
///
/// # Panics
/// Panics when the server fails to start or stop, the bootstrap returns a
/// non-user principal, a request fails, or a status, body, or path assertion
/// does not hold.
#[tokio::test]
async fn agent_contracts_replace_workflow() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound server starts");
    let base_url = server
        .base_url()
        .expect("bound server exposes a base URL")
        .to_owned();
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("t12-agent-editor", &["editor"])
        .await
        .expect("editor bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let http = reqwest::Client::new();
    let register = |idempotency_key: &str, submissions: Value| {
        http.post(format!(
            "{base_url}/v1/tenants/{}/cards",
            server.pg_fixture().tenant_slug()
        ))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .header("Idempotency-Key", idempotency_key)
        .json(&serde_json::json!({ "submissions": submissions }))
        .send()
    };
    let metadata = |name: &str| serde_json::json!({ "name": name, "version": "1.0.0" });

    let workflow = register(
        "t12-workflow",
        serde_json::json!([{
            "apiVersion": "wyrd/v1",
            "kind": "Workflow",
            "metadata": metadata("t12-workflow"),
            "spec": { "steps": [] },
            "artifacts": []
        }]),
    )
    .await
    .expect("Workflow registration answers");
    assert_eq!(workflow.status(), StatusCode::BAD_REQUEST);
    let refusal = workflow.text().await.expect("refusal body reads");
    assert!(
        refusal.contains("WYRD_SPEC_400_VALIDATION")
            && refusal.contains("unknown card kind: Workflow"),
        "Workflow is not a Card kind: {refusal}"
    );

    let document: Value = http
        .get(format!("{base_url}/openapi.json"))
        .send()
        .await
        .expect("document answers")
        .json()
        .await
        .expect("document is JSON");
    let paths = document["paths"].as_object().expect("paths object");
    assert!(
        paths.contains_key("/v1/tenants/{tenantKey}/cards"),
        "the Card surface is served"
    );
    let retired: Vec<&String> = paths
        .keys()
        .filter(|path| path.starts_with("/v1/workflow"))
        .collect();
    assert!(
        retired.is_empty(),
        "no Workflow path is documented: {retired:?}"
    );

    let run = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b20";
    for (method, path) in [
        (reqwest::Method::POST, "/v1/workflow-runs".to_owned()),
        (reqwest::Method::GET, format!("/v1/workflow-runs/{run}")),
        (
            reqwest::Method::POST,
            format!("/v1/workflow-runs/{run}/cancel"),
        ),
    ] {
        let status = http
            .request(method.clone(), format!("{base_url}{path}"))
            .header("x-wyrd-access-token", format!("Bearer {jwt}"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("retired route answers")
            .status();
        assert!(
            status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path} is not routable: {status}"
        );
    }

    let prompt = serde_json::json!({
        "apiVersion": "wyrd/v1",
        "kind": "Prompt",
        "metadata": metadata("t12-prompt"),
        "spec": {
            "provider": "openai",
            "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "hello" }]
        },
        "artifacts": []
    });
    let agent = serde_json::json!({
        "apiVersion": "wyrd/v1",
        "kind": "Agent",
        "metadata": metadata("t12-agent"),
        "spec": {
            "prompt": {
                "kind": "Prompt", "name": "t12-prompt",
                "version": "1.0.0"
            },
            "execution_route": { "kind": "native" }
        },
        "artifacts": []
    });
    for (idempotency_key, submission, kind) in [
        ("t12-prompt", prompt, "Prompt"),
        ("t12-agent", agent, "Agent"),
    ] {
        let response = register(idempotency_key, serde_json::json!([submission]))
            .await
            .expect("registration answers");
        let status = response.status();
        let receipt: Value = response.json().await.expect("receipt is JSON");
        assert_eq!(status, StatusCode::CREATED, "{receipt}");
        assert_eq!(
            receipt["outcomes"][0]["card_ref"]["kind"], kind,
            "{receipt}"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// Pair the served contract with actual Axum route selection, including hidden aliases.
/// A fallback returning the same status as a protected handler cannot pass this check.
///
/// # Panics
/// Panics if a public namespace moved or an unscoped product route still matches.
#[tokio::test]
async fn console_live_route_inventory() {
    use axum::extract::MatchedPath;
    use axum::middleware::{Next, from_fn};
    use tower::ServiceExt as _;

    let server = WyrdTestServer::start_in_process().await.expect("server");
    let document = served_document(&server).await;
    let paths = document["paths"].as_object().expect("paths");
    let router = wyrd_server::build_router(server.state().clone()).layer(from_fn(
        |request: Request<Body>, next: Next| async move {
            let matched = request.extensions().get::<MatchedPath>().cloned();
            let mut response = next.run(request).await;
            if let Some(path) = matched {
                response.extensions_mut().insert(path);
            }
            response
        },
    ));
    let matched = |path: String, method: String| {
        let router = router.clone();
        async move {
            let request = Request::builder()
                .method(method.as_str())
                .uri(template_to_uri(&path))
                .body(Body::empty())
                .expect("probe");
            let response = router.oneshot(request).await.expect("route");
            response
                .extensions()
                .get::<MatchedPath>()
                .map(|p| p.as_str().to_owned())
        }
    };
    let prefix = "/v1/tenants/{tenantKey}/";
    let mut errors = Vec::new();
    for required in [
        "cards/inventory",
        "analytics/assets",
        "principals",
        "query",
        "verification/execute",
    ] {
        if !paths.contains_key(&format!("{prefix}{required}")) {
            errors.push(format!("missing {required}"));
        }
    }
    for path in OTLP_PATHS.into_iter().chain(GITHUB_APP_PATHS).chain([
        "/v1/integrations/github/webhook",
        "/v1/chat/completions",
        "/auth/token",
        "/platform/tenants",
    ]) {
        assert!(paths.contains_key(path), "missing protocol route {path}");
    }
    for (path, item) in paths {
        if !path.starts_with("/v1/")
            && !path.starts_with("/platform/")
            && !path.starts_with("/auth/")
        {
            continue;
        }
        let resource = path.strip_prefix(prefix);
        if path.starts_with("/v1/")
            && resource.is_none()
            && !OTLP_PATHS.contains(&path.as_str())
            && !matches!(
                path.split('/').nth(2),
                Some(
                    "chat"
                        | "models"
                        | "messages"
                        | "responses"
                        | "embeddings"
                        | "images"
                        | "audio"
                        | "files"
                        | "batches"
                        | "systemone"
                        | "decisions"
                )
            )
            && path != "/v1/integrations/github/webhook"
            && !GITHUB_APP_PATHS.contains(&path.as_str())
            && !SHARED_ACCESS_PATHS.contains(&path.as_str())
        {
            errors.push(format!("unscoped {path}"));
        }
        for method in METHODS.into_iter().filter(|m| item[*m].is_object()) {
            let actual = matched(path.clone(), method.to_uppercase()).await;
            if actual.as_deref() != Some(path.as_str()) {
                errors.push(format!("{method} {path} matched {actual:?}"));
            }
            if let Some(resource) = resource {
                let legacy = format!("/v1/{resource}");
                let actual = matched(legacy.clone(), method.to_uppercase()).await;
                if actual.is_some() {
                    errors.push(format!("retired {method} {legacy} matched {actual:?}"));
                }
            }
        }
    }
    assert!(
        errors.is_empty(),
        "{} discrepancies, first {:?}",
        errors.len(),
        errors.first()
    );
    server.shutdown().await.expect("shutdown");
}
