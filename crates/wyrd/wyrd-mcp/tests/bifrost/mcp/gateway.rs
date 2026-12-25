//! Tier-1 journey: an agent administers tenant gateway configuration over `/mcp`.
//!
//! An administrator configures a credential and deployment through the shared
//! Rust client over HTTP; an agent then reads the same redacted resources,
//! replaces and deletes configuration through the real MCP endpoint, and a
//! caller without gateway permission is denied with the canonical problem.

use crate::connectivity::{McpJourneyError, discover, problem, refusal, structured, transport};

mod pg_tests {
    use super::{McpJourneyError, discover, problem, refusal, structured, transport};

    use std::sync::Arc;

    use rmcp::ClientServiceExt as _;
    use secrecy::SecretString;
    use wyrd_client::auth::AuthMiddleware;
    use wyrd_client::config::ClientConfig;
    use wyrd_client::gateway_credential::CredentialWriter;
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_client::transport::{HttpConfig, HttpTransport};
    use wyrd_client::{Gateway, WyrdClient};
    use wyrd_runtime::Permission;
    use wyrd_testing::WyrdTestServer;
    use wyrd_testing::server::TEST_GATEWAY_CREDENTIAL_BINDING;

    /// Builds the shared HTTP client for `server` authenticated by `jwt`.
    ///
    /// # Errors
    ///
    /// Returns an error when the server is unbound or the client cannot be built.
    fn http_client(server: &WyrdTestServer, jwt: &str) -> Result<WyrdClient, McpJourneyError> {
        let config = ClientConfig {
            http: HttpConfig {
                base_url: server.base_url().ok_or("server is bound")?.to_owned(),
                ..HttpConfig::default()
            },
            ..ClientConfig::default()
        };
        let auth = AuthMiddleware::new(
            &config,
            ResolvedCredential::BearerToken(SecretString::from(jwt.to_owned())),
        )?;
        let http = HttpTransport::new(&config.http, Arc::clone(&auth))?;
        Ok(WyrdClient::from_parts(auth, http, config.grpc))
    }

    /// Converts a JSON object literal into MCP tool arguments.
    ///
    /// # Errors
    ///
    /// Returns an error when `value` is not a JSON object.
    fn object(
        value: serde_json::Value,
    ) -> Result<serde_json::Map<String, serde_json::Value>, McpJourneyError> {
        match value {
            serde_json::Value::Object(map) => Ok(map),
            other => Err(format!("tool arguments must be an object: {other}").into()),
        }
    }

    /// MCP gateway reads return the HTTP-configured redacted resources and
    /// the same Gateway status prices,
    /// a composite apply commits its credentials and deployments together,
    /// redacted, while a refused one commits nothing,
    /// including a named deployment's model allowlist and access level; MCP
    /// replacements and deletions are observed over HTTP with the same
    /// invalid-configuration and conflict problems, and a reader without
    /// gateway permission is denied reads and writes with a 403 problem.
    ///
    /// The administrator's `Gateway` handle carries a bearer JWT, so
    /// connecting it performs no exchange or dial.
    ///
    /// # Errors
    ///
    /// Returns server start, user bootstrap, missing-JWT, client
    /// configuration, gateway HTTP, argument (de)serialization, MCP transport
    /// or tool-call, problem-decoding, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when the bearer `Gateway` handle cannot be assembled, or when an
    /// assertion fails: MCP credential, deployment, capture-policy, managed
    /// submission, rotation, or replacement views differ from HTTP or from
    /// the expected values; a tool answer repeats a submitted secret; the
    /// invalid capture policy, in-use credential deletion, or deletions do
    /// not return their expected problem or empty result; credentials remain
    /// after deletion; a composite apply repeats its secret, commits after a
    /// refusal, or differs from HTTP; or the reader is not denied reads,
    /// writes, and applies with 403.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed MCP journey lane"]
    async fn agent_administers_redacted_gateway_configuration() -> Result<(), McpJourneyError> {
        // The scoped write tool is the managed-secret submission path: the
        // same tool, a write-only source, and a unit view in every answer.
        const SUBMITTED: &str = "sk-live-mcp-submission";
        const ROTATED: &str = "sk-live-mcp-rotation";
        /// Managed secret submitted through the composite apply tool, which
        /// no MCP or HTTP answer may repeat.
        const APPLIED: &str = "sk-live-mcp-apply";
        let server = WyrdTestServer::start_bound().await?;
        let admin = server
            .bootstrap_user("mcp-gateway-admin", &["admin"])
            .await?;
        let admin_jwt = admin
            .jwt()
            .ok_or("admin bootstrap issues a jwt")?
            .to_owned();
        let gateway = Gateway::connect_with(&http_client(&server, &admin_jwt)?)
            .await
            .expect("handle connects");
        let credential_admin = CredentialWriter::new(http_client(&server, &admin_jwt)?);
        credential_admin
            .put_credential(&serde_json::from_value(serde_json::json!({
                "name": "primary",
                "provider": "openai",
                "source": {"environment": {"binding": TEST_GATEWAY_CREDENTIAL_BINDING}},
            }))?)
            .await?;
        gateway
            .put_deployment(&serde_json::from_value(serde_json::json!({
                "name": "primary",
                "adapter": "openai",
                "auth": {"bearer": {"credential": "primary"}},
                "models": ["gpt-4o"],
                "capabilities": ["chat_completions"],
                "access": "granted",
            }))?)
            .await?;

        let client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(admin_jwt.clone().into()),
                    None,
                )?,
                discover(),
            )
            .await?;
        let credentials = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.list_provider_credentials",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(
            credentials["items"],
            serde_json::to_value(gateway.credentials().await?)?,
            "MCP projects the same redacted credential views as HTTP"
        );
        assert_eq!(credentials["items"][0]["state"], "active");
        let deployments = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.list_provider_deployments",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(
            deployments["items"],
            serde_json::to_value(gateway.deployments().await?)?,
            "MCP projects the same named deployments as HTTP"
        );
        assert_eq!(deployments["items"][0]["access"], "granted");
        let capture = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.get_capture_policy",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(
            capture,
            serde_json::to_value(gateway.capture_policy().await?)?
        );
        // Status reports the served model as unpriced while no catalog
        // answers, the same price view HTTP reads.
        let status = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.get_status",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(
            status["prices"],
            serde_json::to_value(gateway.status().await?.prices)?,
            "MCP projects the same prices in force as HTTP"
        );
        assert_eq!(
            status["prices"],
            serde_json::json!([{
                "model": {"deployment": "primary", "model": "gpt-4o"},
                "analytics": null,
                "enforcement": null,
            }])
        );
        assert_eq!(status["catalog"]["state"], "unavailable", "{status}");
        assert_eq!(status["quotas"], serde_json::json!([]));
        let credential = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.get_provider_credential",
                    object(serde_json::json!({"name": "primary"}))?,
                ))
                .await?,
        )?;
        assert_eq!(credential, credentials["items"][0]);

        let submit = |secret: &'static str| {
            let client = &client;
            async move {
                let answer = client
                    .call_tool(crate::connectivity::operation(
                        "gateway.put_provider_credential",
                        object(serde_json::json!({
                            "name": "managed",
                            "provider": "openai",
                            "source": {"managed_secret": {"secret": secret}},
                        }))?,
                    ))
                    .await?;
                assert!(
                    !serde_json::to_string(&answer)?.contains(secret),
                    "no part of the tool answer repeats the submitted value"
                );
                structured(answer)
            }
        };
        let name = wyrd_spec::ids::ProviderCredentialName::new("managed")
            .map_err(|error| error.to_string())?;
        let managed = submit(SUBMITTED).await?;
        assert_eq!(managed["source"], "managed_secret");
        assert_eq!(managed["state"], "active");
        let rotated = submit(ROTATED).await?;
        assert_eq!(rotated["created_at"], managed["created_at"]);
        assert_ne!(rotated["rotated_at"], managed["rotated_at"]);
        assert_eq!(
            serde_json::to_value(gateway.credential(&name).await?)?,
            rotated,
            "HTTP reads the same redacted managed view"
        );
        credential_admin.delete_credential(&name).await?;

        let apply = |document: serde_json::Value| {
            let client = &client;
            async move {
                Ok::<_, McpJourneyError>(
                    client
                        .call_tool(crate::connectivity::operation(
                            "gateway.apply_provider_deployments",
                            object(document)?,
                        ))
                        .await?,
                )
            }
        };
        let managed_write = |name: &str| {
            serde_json::json!({
                "name": name,
                "provider": "openai",
                "source": {"managed_secret": {"secret": APPLIED}},
            })
        };
        let deployment = |name: &str, credential: &str| {
            serde_json::json!({
                "name": name,
                "adapter": "openai",
                "auth": {"bearer": {"credential": credential}},
            })
        };
        let refused = apply(serde_json::json!({
            "credentials": [managed_write("partial")],
            "deployments": [deployment("partial", "partial"), deployment("orphan", "absent")],
        }))
        .await?;
        assert!(!serde_json::to_string(&refused)?.contains(APPLIED));
        let refused = problem(refused)?;
        assert_eq!(
            refused["code"], "WYRD_GATEWAY_400_INVALID_CONFIGURATION",
            "{refused}"
        );
        assert!(
            gateway
                .credentials()
                .await?
                .iter()
                .all(|view| view.name.as_str() != "partial"),
            "a refused apply commits none of its credentials"
        );
        let answer = apply(serde_json::json!({
            "credentials": [managed_write("applied")],
            "deployments": [deployment("applied", "applied")],
        }))
        .await?;
        assert!(
            !serde_json::to_string(&answer)?.contains(APPLIED),
            "no part of the apply answer repeats the submitted value"
        );
        let applied = structured(answer)?;
        assert_eq!(applied["credentials"][0]["source"], "managed_secret");
        assert_eq!(
            applied["credentials"][0],
            serde_json::to_value(
                gateway
                    .credential(
                        &wyrd_spec::ids::ProviderCredentialName::new("applied")
                            .map_err(|error| error.to_string())?
                    )
                    .await?
            )?,
            "HTTP reads the same redacted applied credential"
        );
        assert_eq!(applied["deployments"][0]["name"], "applied");
        for tool in [
            "gateway.delete_provider_deployment",
            "gateway.delete_provider_credential",
        ] {
            structured(
                client
                    .call_tool(crate::connectivity::operation(
                        tool,
                        object(serde_json::json!({"name": "applied"}))?,
                    ))
                    .await?,
            )?;
        }

        let written = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.put_capture_policy",
                    object(serde_json::json!({"mode": "metadata", "payload_fields": []}))?,
                ))
                .await?,
        )?;
        assert_eq!(written["mode"], "metadata");
        assert_eq!(
            written,
            serde_json::to_value(gateway.capture_policy().await?)?,
            "an MCP replacement is visible over HTTP"
        );
        let invalid = refusal(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.put_capture_policy",
                    object(serde_json::json!({"mode": "everything"}))?,
                ))
                .await,
        )?;
        assert!(
            invalid.contains("invalid_arguments") && !invalid.contains("everything"),
            "the operation's own schema refuses the mode without echoing it: {invalid}"
        );

        let conflict = problem(
            client
                .call_tool(crate::connectivity::operation(
                    "gateway.delete_provider_credential",
                    object(serde_json::json!({"name": "primary"}))?,
                ))
                .await?,
        )?;
        assert_eq!(conflict["status"], 409, "{conflict}");
        for tool in [
            "gateway.delete_provider_deployment",
            "gateway.delete_provider_credential",
        ] {
            let deleted = structured(
                client
                    .call_tool(crate::connectivity::operation(
                        tool,
                        object(serde_json::json!({"name": "primary"}))?,
                    ))
                    .await?,
            )?;
            assert_eq!(deleted, serde_json::json!({}), "{tool}");
        }
        assert!(gateway.credentials().await?.is_empty());
        client.cancel().await?;

        let reader = server.bootstrap_user("mcp-gateway-reader", &[]).await?;
        let reader_client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(
                        reader
                            .jwt()
                            .ok_or("reader bootstrap issues a jwt")?
                            .to_owned()
                            .into(),
                    ),
                    None,
                )?,
                discover(),
            )
            .await?;
        let denied = problem(
            reader_client
                .call_tool(crate::connectivity::operation(
                    "gateway.list_provider_credentials",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(denied["status"], 403, "{denied}");
        let denied_status = problem(
            reader_client
                .call_tool(crate::connectivity::operation(
                    "gateway.get_status",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(denied_status["status"], 403, "{denied_status}");
        let denied_write = refusal(
            reader_client
                .call_tool(crate::connectivity::operation(
                    "gateway.delete_fallback_policy",
                    serde_json::Map::new(),
                ))
                .await,
        )?;
        assert!(
            denied_write.contains("operation_unavailable"),
            "{denied_write}"
        );
        let denied_apply = refusal(
            reader_client
                .call_tool(crate::connectivity::operation(
                    "gateway.apply_provider_deployments",
                    object(serde_json::json!({
                        "deployments": [{
                            "name": "denied",
                            "adapter": "openai",
                            "auth": {"bearer": {"credential": "primary"}},
                        }],
                    }))?,
                ))
                .await,
        )?;
        assert!(
            denied_apply.contains("operation_unavailable"),
            "{denied_apply}"
        );
        reader_client.cancel().await?;

        // Another mutation group's scope shows that group's writes, never
        // the gateway's: naming a gateway write runs nothing.
        server
            .seed_role("mcp_operators_only", &[Permission::connections_write()])
            .await?;
        let operator = server
            .bootstrap_service("mcp-gateway-operator", &["mcp_operators_only"])
            .await?;
        let operator_client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::ApiKey(
                        operator
                            .api_key()
                            .ok_or("service bootstrap carries a key")?
                            .clone(),
                    ),
                    None,
                )?,
                discover(),
            )
            .await?;
        let offered = crate::connectivity::offered(&operator_client).await?;
        assert!(
            offered
                .iter()
                .any(|tool| tool.name == "operator_connections.create")
        );
        assert!(
            !offered
                .iter()
                .any(|tool| tool.name.starts_with("gateway.put_")
                    || tool.name.starts_with("gateway.delete_")),
            "an connections:write caller is offered no gateway write"
        );
        let before = gateway.capture_policy().await?;
        let crossed = refusal(
            operator_client
                .call_tool(crate::connectivity::operation(
                    "gateway.put_capture_policy",
                    object(serde_json::json!({"mode": "disabled", "payload_fields": []}))?,
                ))
                .await,
        )?;
        assert!(crossed.contains("operation_unavailable"), "{crossed}");
        assert_eq!(
            gateway.capture_policy().await?,
            before,
            "the refused cross-group write changed nothing"
        );
        operator_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }
}
