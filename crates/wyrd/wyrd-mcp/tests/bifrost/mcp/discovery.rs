//! Tier-1 journey: an agent discovers Bifrost through the real `/mcp` endpoint.
//!
//! Discovery is the half of the contract that decides what an agent can even
//! attempt: the advertised catalog, the compact table list its own tenant
//! authorizes, and the physical description it needs to write bounded SQL
//! without a second lookup. The journey drives all three through a real `rmcp`
//! client so what it observes is what an agent observes.

use crate::connectivity::{
    DIRECT, McpJourneyError, WRITES, discover, problem, refusal, structured, transport,
};

/// The discovery journey's Postgres-backed cases.
mod pg_tests {
    use super::{
        DIRECT, McpJourneyError, WRITES, discover, problem, refusal, structured, transport,
    };

    use rmcp::ClientServiceExt as _;
    use rmcp::ServiceError;
    use rmcp::model::ErrorCode;
    use rmcp::model::{CacheScope, CallToolRequestParams, Tool};
    use rmcp::service::{RoleClient, RunningService};
    use serde_json::{Value as JsonValue, json};
    use vala_bifrost_redux::catalog::{CreateTableRequest, TableRef};
    use vala_bifrost_redux::namespaces::BifrostNamespace;
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_runtime::Permission;
    use wyrd_server::mcp::probe;
    use wyrd_spec::vala::api::{AlterTableRequest, PhysicalLayoutEdit};
    use wyrd_testing::WyrdTestServer;
    use wyrd_testing::bifrost::canonical_signals;
    use wyrd_testing::bifrost::seed_query_fixture;

    /// The exact compact catalog an ordinary Wyrd server advertises over
    /// `/mcp` to a caller eligible for at least one write: the seven direct
    /// tools, then search, describe, read, and write.
    const WRITER_TOOLS: [&str; 11] = [
        "wyrd.guide",
        "cards.list",
        "cards.get",
        "bifrost.list_tables",
        "bifrost.describe_table",
        "bifrost.query",
        "verification.get_execution",
        "wyrd.search_operations",
        "wyrd.describe_operation",
        "wyrd.read",
        "wyrd.write",
    ];

    /// Every operation a caller holding tenant administration (`*`),
    /// `verifier:run`, `operators:write`, `gateway:write`, and
    /// `gateway:delete` can discover: every read, then that caller's writes.
    const CATALOG: [&str; 85] = [
        "bifrost.list_tables",
        "bifrost.describe_table",
        "bifrost.query",
        "bifrost.validate_predicate",
        "bifrost.query_profile",
        "principals.list_credentials",
        "principals.me",
        "principals.access",
        "principals.list_roles",
        "principals.list_bindings",
        "principals.list_groups",
        "cards.get",
        "cards.list",
        "cards.lookup",
        "cards.related",
        "cards.repositories",
        "verification.get_binding",
        "verification.get_execution",
        "verification.list_invocations",
        "verification.list_publications",
        "verification.get_publication",
        "verification.download_publication",
        "verification.get_execution_details",
        "experiments.get_run",
        "experiments.search_runs",
        "experiments.get_metric_history",
        "experiments.list_artifacts",
        "operator_connections.list",
        "operator_connections.get",
        "github_connection.get",
        "gateway.list_provider_credentials",
        "gateway.list_provider_deployments",
        "gateway.get_fallback_policy",
        "gateway.get_governance_policy",
        "gateway.get_capture_policy",
        "gateway.get_status",
        "gateway.get_provider_credential",
        "gateway.get_provider_deployment",
        "analytics.list",
        "analytics.get",
        "analytics.revisions",
        "analytics.references",
        "analytics.access",
        "analytics.execute",
        "analytics.execute_dashboard",
        "analytics.execute_dashboard_definition",
        "usage.read",
        "wyrd.guide",
        "principals.revoke_credential",
        "principals.set_workload_restriction",
        "principals.put_role",
        "principals.delete_role",
        "principals.bind",
        "principals.unbind",
        "principals.create_group",
        "principals.delete_group",
        "principals.add_group_member",
        "principals.remove_group_member",
        "verification.evidence",
        "verification.publish_evidence",
        "verification.execute",
        "verification.enqueue",
        "verification.cancel",
        "github_connection.review_pull_request",
        "verification.decide_approval",
        "experiments.start",
        "experiments.resume",
        "experiments.record",
        "experiments.end",
        "operator_connections.create",
        "operator_connections.update",
        "operator_connections.disable",
        "github_connection.connect",
        "github_connection.disconnect",
        "gateway.put_provider_credential",
        "gateway.put_provider_deployment",
        "gateway.apply_provider_deployments",
        "gateway.put_fallback_policy",
        "gateway.put_governance_policy",
        "gateway.put_capture_policy",
        "gateway.revoke_provider_credential",
        "gateway.delete_provider_credential",
        "gateway.delete_provider_deployment",
        "gateway.delete_fallback_policy",
        "gateway.delete_governance_policy",
    ];

    /// A bound MCP reader and the custom table used to execute guide examples.
    struct GuideInvestigation {
        /// Owns the real catalog and query service.
        server: WyrdTestServer,
        /// Authenticated MCP connection under test.
        agent: RunningService<RoleClient, ()>,
        /// Qualified custom table substituted into guide examples.
        table: String,
    }

    impl GuideInvestigation {
        /// Seed the existing query fixture and connect through MCP.
        ///
        /// # Errors
        /// Returns server, seed, or transport failures.
        async fn start() -> Result<Self, McpJourneyError> {
            let server = WyrdTestServer::start_bound().await?;
            let fixture = seed_query_fixture(&server, "mcp-guide").await?;
            let agent = ()
                .serve_with_lifecycle(
                    transport(
                        &server,
                        ResolvedCredential::BearerToken(fixture.token.into()),
                        None,
                    )?,
                    discover(),
                )
                .await?;
            Ok(Self {
                server,
                agent,
                table: fixture.table,
            })
        }

        /// Read one tool's structured response using its advertised argument object.
        ///
        /// # Errors
        /// Returns invalid fixture arguments, transport failures, or a tool refusal.
        async fn read(
            &self,
            name: &str,
            arguments: JsonValue,
        ) -> Result<JsonValue, McpJourneyError> {
            let arguments = arguments
                .as_object()
                .ok_or("tool arguments are an object")?
                .clone();
            let request = crate::connectivity::operation(name, arguments);
            structured(self.agent.call_tool(request).await?)
        }

        /// Check discovery instructions and closed, read-only descriptors.
        ///
        /// # Errors
        /// Returns missing discovery fields or a catalog read failure.
        async fn catalog(&self) -> Result<Vec<Tool>, McpJourneyError> {
            let info = self.agent.peer_info().ok_or("server discovery info")?;
            let instructions = info.instructions.as_deref().ok_or("server instructions")?;
            assert!(
                instructions.contains(
                    "wyrd.search_operations -> wyrd.describe_operation -> wyrd.read or wyrd.write"
                ),
                "first contact teaches on-demand discovery: {instructions}"
            );
            assert!(
                instructions.contains(r#"wyrd.guide {"topic":"start"}"#),
                "first contact leads to onboarding: {instructions}"
            );
            // Protocol 2026-07-28 requires cache metadata; strict clients
            // reject a list result without it.
            let page = self.agent.list_tools(None).await?;
            assert_eq!(page.ttl_ms, Some(0));
            assert_eq!(page.cache_scope, Some(CacheScope::Private));
            let tools = self.agent.list_all_tools().await?;
            for tool in &tools {
                assert_eq!(
                    tool.input_schema.get("type"),
                    Some(&json!("object")),
                    "MCP requires an object input schema: {}",
                    tool.name
                );
                // OpenAI function tools reject the whole list when any input
                // root is a combinator or a constant.
                for keyword in ["oneOf", "anyOf", "allOf", "enum", "const", "not"] {
                    assert!(
                        !tool.input_schema.contains_key(keyword),
                        "{} input root carries {keyword}",
                        tool.name
                    );
                }
            }
            let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
            assert_eq!(names, WRITER_TOOLS, "first contact is the compact catalog");
            let catalog = browse(&self.agent, json!({})).await?;
            // Declaration, bundle pull, local check, and file upload stay CLI
            // and SDK operations; onboarding adds no MCP write capability. The
            // operation's leading word names it, so a pull request review is
            // not a bundle pull.
            for entry in &catalog {
                let id = entry["operation"]
                    .as_str()
                    .ok_or("search names operations")?;
                let operation = id.rsplit('.').next().unwrap_or_default();
                for owned_elsewhere in ["declare", "pull", "check", "upload", "get_by_ref"] {
                    assert!(
                        !operation.starts_with(owned_elsewhere),
                        "{id} is not an MCP capability"
                    );
                }
            }
            for name in ["cards.list", "cards.get", "wyrd.guide"] {
                let tool = tools
                    .iter()
                    .find(|tool| tool.name == name)
                    .ok_or("investigation tool is advertised")?;
                assert_eq!(
                    tool.annotations.as_ref().and_then(|a| a.read_only_hint),
                    Some(true)
                );
                assert_eq!(
                    tool.input_schema.get("additionalProperties"),
                    Some(&json!(false))
                );
                assert!(tool.output_schema.is_some());
            }
            // The principal operations publish the self-profile, Role list
            // and Role PUT fields their HTTP operations carry.
            let me = describe(&self.agent, "principals.me").await?;
            let me_output = me["output_schema"].to_string();
            for field in ["display_name", "email", "google", "github"] {
                assert!(me_output.contains(field), "principals.me returns {field}");
            }
            let roles = describe(&self.agent, "principals.list_roles").await?;
            let roles_output = roles["output_schema"].to_string();
            for field in ["description", "member_count"] {
                assert!(roles_output.contains(field), "list_roles returns {field}");
            }
            let put_role = describe(&self.agent, "principals.put_role").await?;
            let put_role_input = put_role["input_schema"].to_string();
            assert!(
                put_role_input.contains("description"),
                "put_role accepts a description"
            );
            Ok(tools)
        }

        /// Validate every topic and execute each SQL example against current schemas.
        ///
        /// # Errors
        /// Returns a malformed guide, missing tool, or failed query example.
        async fn topics(&self, tools: &[Tool]) -> Result<(), McpJourneyError> {
            for topic in ["start", "overview", "cards", "verification", "bifrost_sql"] {
                let guide = self.read("wyrd.guide", json!({ "topic": topic })).await?;
                assert_eq!(guide["topic"], topic);
                let steps = guide["steps"].as_array().ok_or("guide has steps")?;
                assert!(!steps.is_empty());
                let examples = guide["examples"].as_array().ok_or("guide has examples")?;
                for example in examples {
                    let name = example["tool"].as_str().ok_or("example names its tool")?;
                    assert!(
                        tools.iter().any(|tool| tool.name == name),
                        "example names a shipped tool: {example}"
                    );
                    if name == "wyrd.read" {
                        let operation = example["arguments"]["operation"]
                            .as_str()
                            .ok_or("a wyrd.read example names its operation")?;
                        assert_eq!(
                            describe(&self.agent, operation).await?["invoke_with"],
                            "wyrd.read",
                            "{example}"
                        );
                    }
                    assert!(example["purpose"].as_str().is_some());
                    assert!(example["arguments"].is_object());
                    if name == "bifrost.query" {
                        self.execute_sql_example(example).await?;
                    }
                }
            }
            self.onboarding().await
        }

        /// The onboarding topic names the final CLI and SDK workflow and its docs.
        ///
        /// Reads `wyrd.guide {"topic":"start"}` through the live MCP session,
        /// joins its string steps, and requires every term an agent needs to
        /// go from setup through declare, pull, observe, and verify readback.
        ///
        /// # Errors
        /// Returns the MCP transport or tool failure from the guide read, or a
        /// shape error when the `start` topic has no `steps` array.
        ///
        /// # Panics
        /// Panics when the joined steps omit any taught term.
        async fn onboarding(&self) -> Result<(), McpJourneyError> {
            let guide = self.read("wyrd.guide", json!({ "topic": "start" })).await?;
            let steps = guide["steps"]
                .as_array()
                .ok_or("start has steps")?
                .iter()
                .filter_map(JsonValue::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            for taught in [
                "llms-full.txt",
                "wyrd init",
                "wyrd mcp install --host",
                "wyrd declare",
                "--check",
                "wyrd get",
                "wyrd pull",
                "WyrdState",
                "shutdown",
                "verify",
                "submit",
                "verification.get_execution",
                "bifrost.verification.results",
                "Model Card",
            ] {
                assert!(steps.contains(taught), "start teaches {taught}: {steps}");
            }
            Ok(())
        }

        /// Substitute only documented identifiers; Oracle validates the SQL and fields.
        ///
        /// # Errors
        /// Returns missing SQL or a query refusal.
        ///
        /// # Panics
        /// Panics when the substituted guide example does not finish with a
        /// `success` terminal outcome.
        async fn execute_sql_example(&self, example: &JsonValue) -> Result<(), McpJourneyError> {
            let mut arguments = example["arguments"].clone();
            let trace_id =
                wyrd_spec::vala::ids::TraceId::from_bytes(canonical_signals::TRACE_ID)?.to_hex();
            let sql = arguments["sql"]
                .as_str()
                .ok_or("query example has sql")?
                .replace("<custom_table>", &self.table)
                .replace("<subject_card_uid>", "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00")
                .replace("<result_id>", "guide-absent-result")
                .replace("<trace_id>", &trace_id);
            arguments["sql"] = json!(sql);
            let result = self.read("bifrost.query", arguments).await?;
            assert_eq!(
                result["terminal"]["outcome"], "success",
                "{example}: {result}"
            );
            Ok(())
        }

        /// Refuse unknown topics and caller-supplied tenant data.
        ///
        /// # Errors
        /// Returns transport failures or an unexpectedly successful call.
        async fn reject_invalid_topics(&self) -> Result<(), McpJourneyError> {
            for arguments in [
                json!({ "topic": "unknown" }),
                json!({ "topic": "overview", "tenant": "other" }),
            ] {
                let request = CallToolRequestParams::new("wyrd.guide").with_arguments(
                    arguments
                        .as_object()
                        .ok_or("invalid arguments object")?
                        .clone(),
                );
                let failure = refusal(self.agent.call_tool(request).await)?;
                assert!(failure.contains("WYRD_SPEC_400_VALIDATION"), "{failure}");
            }
            Ok(())
        }

        /// Close the MCP connection before the server drains.
        ///
        /// # Errors
        /// Returns connection or server shutdown failures.
        async fn shutdown(self) -> Result<(), McpJourneyError> {
            self.agent.cancel().await?;
            self.server.shutdown().await?;
            Ok(())
        }
    }

    /// An authenticated agent discovers the guide and executes its bounded SQL examples.
    ///
    /// # Errors
    /// Returns fixture, MCP, query, or shutdown failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_discovers_mcp_guide_and_sql_examples() -> Result<(), McpJourneyError> {
        let investigation = GuideInvestigation::start().await?;
        let tools = investigation.catalog().await?;
        investigation.topics(&tools).await?;
        investigation.reject_invalid_topics().await?;
        investigation.shutdown().await
    }

    /// An agent sees exactly the advertised Bifrost, principal, and gateway
    /// tools, only its own tenant's tables, and the complete physical layout
    /// of the one it selects.
    ///
    /// The two tenants are what make the list assertion a tenancy claim rather
    /// than a formatting one: both tables exist in the same catalog, and only
    /// the caller's own is nameable — by listing, by describing, and by the
    /// error a foreign name produces, which is the same not-found the absent
    /// name produces so nothing leaks across the boundary. An administrator's
    /// SDK edit is then what the next describe reads, for the administrator
    /// and for a caller holding only table read.
    ///
    /// # Errors
    /// Returns fixture, SDK, MCP, role, or shutdown failures.
    ///
    /// # Panics
    /// Panics when a listing, description, refusal, or edited layout differs
    /// from what the caller is authorized to see.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_discovers_only_authorized_tables_and_layout() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let fixture = seed_query_fixture(&server, "mcp-discovery").await?;
        let authorized = fixture
            .table
            .strip_prefix("bifrost.bifrost.")
            .ok_or("the fixture table is Bifrost-qualified")?
            .to_owned();

        let foreign_tenant = server.seed_tenant("mcp-discovery-foreign").await?;
        let foreign_table = format!("foreign_{}", uuid::Uuid::now_v7().simple());
        server
            .state()
            .bifrost_catalog()
            .ok_or("the test server composes a Bifrost catalog")?
            .create_table(CreateTableRequest {
                table: TableRef::new(BifrostNamespace::Bifrost, &foreign_table),
                user_fields: vec![arrow::datatypes::Field::new(
                    "id",
                    arrow::datatypes::DataType::Int64,
                    false,
                )],
                tenant: foreign_tenant,
                attribution: wyrd_spec::auth::Attribution::unresolved(),
                physical_layout: None,
            })
            .await?;

        let client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(fixture.token.clone().into()),
                    None,
                )?,
                discover(),
            )
            .await?;

        let tools = client.list_all_tools().await?;
        let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        assert_eq!(
            names, WRITER_TOOLS,
            "an ordinary server advertises the compact catalog and no test probe"
        );
        let list_connections = describe(&client, "operator_connections.list").await?;
        assert_eq!(
            list_connections["description"].as_str(),
            Some(
                "List this tenant's Operator provider connections as redacted metadata: ID, \
                 provider, name, status, and nonsecret config. Secrets are never returned. \
                 Requires operators:read."
            ),
            "the list descriptor promises only fields the redacted view returns"
        );

        let listed = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "bifrost.list_tables",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        let tables = listed["tables"]
            .as_array()
            .ok_or("list_tables returns a tables array")?;
        for table in tables {
            let keys: Vec<&String> = table
                .as_object()
                .ok_or("each listed table is an object")?
                .keys()
                .collect();
            assert_eq!(
                keys,
                vec!["namespace", "name", "status"],
                "the list projection stays compact"
            );
        }
        let listed_names: Vec<&str> = tables
            .iter()
            .filter_map(|table| table["name"].as_str())
            .collect();
        assert!(
            tables.iter().any(|table| {
                table["name"] == authorized
                    && table["namespace"] == serde_json::json!("bifrost.bifrost")
            }),
            "the caller's own table is listed in bifrost.bifrost: {tables:?}"
        );
        assert!(
            !listed_names.contains(&foreign_table.as_str()),
            "another tenant's table is never listed: {listed_names:?}"
        );

        let page_arguments = serde_json::json!({ "prefix": "bifrost.bifrost.", "limit": 1 })
            .as_object()
            .ok_or("page arguments are an object")?
            .clone();
        let page = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("bifrost.list_tables")
                        .with_arguments(page_arguments),
                )
                .await?,
        )?;
        let page = page["tables"]
            .as_array()
            .ok_or("a page returns a tables array")?;
        assert_eq!(page.len(), 1, "a page holds at most its limit: {page:?}");
        assert_eq!(page[0]["namespace"], serde_json::json!("bifrost.bifrost"));

        let described = structured(
            client
                .call_tool(crate::connectivity::operation(
                    "bifrost.describe_table",
                    serde_json::json!({
                        "namespace": "bifrost.bifrost",
                        "name": authorized,
                    })
                    .as_object()
                    .ok_or("describe arguments are an object")?
                    .clone(),
                ))
                .await?,
        )?;
        assert_eq!(described["entry"]["name"], serde_json::json!(authorized));
        let fields = described["user_fields"]
            .as_array()
            .ok_or("describe returns the stored user field list")?;
        let field_names: Vec<&str> = fields
            .iter()
            .filter_map(|field| field["name"].as_str())
            .collect();
        assert!(
            field_names.contains(&"id") && field_names.contains(&"value"),
            "every user field is described: {field_names:?}"
        );
        let correlation = described["correlation_fields"]
            .as_array()
            .ok_or("describe returns the server-resolved correlation fields")?;
        let correlation_names: Vec<&str> = correlation
            .iter()
            .filter_map(|field| field["name"].as_str())
            .collect();
        assert!(
            correlation_names.contains(&"subject_card_uid")
                && correlation_names.contains(&"run_id"),
            "the server-resolved correlation columns are their own class: {correlation_names:?}"
        );
        assert!(
            correlation.iter().all(|field| field["metadata"]
                .as_object()
                .is_some_and(|meta| !meta.is_empty())),
            "field metadata reaches the agent: {correlation:?}"
        );
        let envelope: Vec<&str> = described["envelope_fields"]
            .as_array()
            .ok_or("describe returns the managed envelope")?
            .iter()
            .filter_map(|field| field["name"].as_str())
            .collect();
        assert_eq!(
            envelope,
            [
                "workload_card_uid",
                "subject_card_uid",
                "run_id",
                "sub_principal_id",
                "act_principal_id",
                "wyrd_request_id",
                "wyrd_ingested_at",
                "wyrd_row_id"
            ],
            "the agent sees every managed envelope column, in stored order, as its own class"
        );
        assert!(
            !field_names.iter().any(|name| envelope.contains(name)),
            "no envelope column is a user field: {field_names:?}"
        );
        let layout = &described["physical_layout"];
        assert!(
            layout["partition_by"]
                .as_array()
                .is_some_and(|fields| fields
                    .iter()
                    .any(|field| matches!(field["transform"].as_str(), Some("hour" | "day")))),
            "the event-time partition transform is described: {layout}"
        );
        assert!(
            layout["sort_keys"].as_array().is_some_and(
                |keys| !keys.is_empty() && keys.iter().all(|key| key["column"].is_string())
            ),
            "the ordered sort keys are described: {layout}"
        );
        assert!(
            layout["bloom_columns"].is_array(),
            "the Bloom columns are described: {layout}"
        );

        // An administrator's SDK edit is what the next MCP describe reads,
        // for the administrator and for a caller holding only table read.
        let bloom_columns = if layout["bloom_columns"] == json!([]) {
            vec!["value".to_owned()]
        } else {
            Vec::new()
        };
        let sdk = crate::connectivity::client(
            &server,
            ResolvedCredential::BearerToken(fixture.token.clone().into()),
        )?;
        let committed = wyrd_client::Bifrost::query_only(&sdk)
            .alter_table(
                "bifrost.bifrost",
                &authorized,
                &AlterTableRequest {
                    expected_table_version: described["table_version"]
                        .as_str()
                        .ok_or("describe returns the table version as a string")?
                        .parse()?,
                    physical_layout: Some(PhysicalLayoutEdit {
                        bloom_columns: Some(bloom_columns.clone()),
                        ..PhysicalLayoutEdit::default()
                    }),
                    add_columns: None,
                    rename_columns: None,
                },
            )
            .await?;
        assert_eq!(committed.physical_layout.bloom_columns, bloom_columns);
        server
            .seed_role("mcp_table_reader", &[Permission::bifrost_table_read()])
            .await?;
        let reader = server
            .bootstrap_service("mcp-discovery-reader", &["mcp_table_reader"])
            .await?;
        let reader_client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::ApiKey(
                        reader
                            .api_key()
                            .ok_or("service bootstrap carries a key")?
                            .clone(),
                    ),
                    None,
                )?,
                discover(),
            )
            .await?;
        let reader_tools: Vec<String> = reader_client
            .list_all_tools()
            .await?
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(
            reader_tools
                .iter()
                .any(|tool| tool == "bifrost.describe_table"),
            "a table reader discovers describe: {reader_tools:?}"
        );
        for viewer in [&client, &reader_client] {
            let edited = structured(
                viewer
                    .call_tool(crate::connectivity::operation(
                        "bifrost.describe_table",
                        json!({"namespace": "bifrost.bifrost", "name": authorized})
                            .as_object()
                            .ok_or("describe arguments are an object")?
                            .clone(),
                    ))
                    .await?,
            )?;
            assert_eq!(
                edited["table_version"],
                json!(committed.table_version.to_string()),
                "describe reads the committed version as its canonical decimal string"
            );
            assert_eq!(
                edited["physical_layout"],
                serde_json::to_value(&committed.physical_layout)?,
                "describe reads the committed layout override"
            );
        }
        reader_client.cancel().await?;

        for absent in [
            format!("absent_{}", uuid::Uuid::now_v7().simple()),
            foreign_table.clone(),
        ] {
            let refusal = problem(
                client
                    .call_tool(crate::connectivity::operation(
                        "bifrost.describe_table",
                        serde_json::json!({"namespace": "bifrost.bifrost", "name": absent})
                            .as_object()
                            .ok_or("describe arguments are an object")?
                            .clone(),
                    ))
                    .await?,
            )?;
            assert_eq!(
                refusal["code"],
                serde_json::json!("WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND"),
                "an absent or foreign table is the same canonical refusal: {refusal}"
            );
            assert_eq!(refusal["status"], serde_json::json!(404));
        }

        client.cancel().await?;

        let denied = server
            .bootstrap_service("mcp-discovery-denied", &[])
            .await?;
        let denied_client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::ApiKey(
                        denied
                            .api_key()
                            .ok_or("service bootstrap carries a key")?
                            .clone(),
                    ),
                    None,
                )?,
                discover(),
            )
            .await?;
        let describe_arguments = serde_json::json!({
            "namespace": "bifrost.bifrost",
            "name": authorized,
        })
        .as_object()
        .ok_or("describe arguments are an object")?
        .clone();
        let refusals = [
            crate::connectivity::operation("bifrost.list_tables", serde_json::Map::new()),
            crate::connectivity::operation("bifrost.describe_table", describe_arguments),
        ];
        for parameters in refusals {
            let tool = parameters.name.clone();
            let refusal = problem(denied_client.call_tool(parameters).await?)?;
            assert_eq!(
                refusal["code"],
                serde_json::json!("WYRD_PERMISSION_403_DENIED_RBAC"),
                "{tool} denies an under-scoped principal"
            );
        }
        denied_client.cancel().await?;

        server.shutdown().await?;
        Ok(())
    }

    /// One call of a discovery control with an object argument.
    ///
    /// # Errors
    /// Returns an error when `arguments` is not a JSON object.
    fn control(
        name: &'static str,
        arguments: JsonValue,
    ) -> Result<CallToolRequestParams, McpJourneyError> {
        Ok(CallToolRequestParams::new(name)
            .with_arguments(arguments.as_object().cloned().ok_or("an object")?))
    }

    /// Every `wyrd.search_operations` result for `request`, following
    /// `next_cursor` to the end.
    ///
    /// # Errors
    /// Returns transport failures or a malformed search page.
    async fn browse(
        agent: &RunningService<RoleClient, ()>,
        mut request: JsonValue,
    ) -> Result<Vec<JsonValue>, McpJourneyError> {
        let mut found = Vec::new();
        loop {
            let page = structured(
                agent
                    .call_tool(control("wyrd.search_operations", request.clone())?)
                    .await?,
            )?;
            found.extend(
                page["operations"]
                    .as_array()
                    .ok_or("search returns operations")?
                    .iter()
                    .cloned(),
            );
            match page.get("next_cursor").and_then(JsonValue::as_str) {
                Some(cursor) => request["cursor"] = json!(cursor),
                None => return Ok(found),
            }
        }
    }

    /// The exact definition `wyrd.describe_operation` returns for `operation`.
    ///
    /// # Errors
    /// Returns transport failures or a refusal.
    async fn describe(
        agent: &RunningService<RoleClient, ()>,
        operation: &str,
    ) -> Result<JsonValue, McpJourneyError> {
        structured(
            agent
                .call_tool(control(
                    "wyrd.describe_operation",
                    json!({ "operation": operation }),
                )?)
                .await?,
        )
    }

    /// The `reason` of the invalid-parameter refusal `name` must return.
    ///
    /// # Errors
    /// Returns an error when the call succeeded or failed another way.
    async fn refused(
        agent: &RunningService<RoleClient, ()>,
        name: &'static str,
        arguments: JsonValue,
    ) -> Result<String, McpJourneyError> {
        match agent.call_tool(control(name, arguments.clone())?).await {
            Err(ServiceError::McpError(error)) if error.code == ErrorCode::INVALID_PARAMS => {
                Ok(error
                    .data
                    .as_ref()
                    .and_then(|data| data["reason"].as_str())
                    .ok_or("a discovery refusal names its reason")?
                    .to_owned())
            }
            other => Err(format!("{name} {arguments} was not refused: {other:?}").into()),
        }
    }

    /// The operations the caller should discover, in identifier order.
    fn expected(writes: bool) -> Vec<&'static str> {
        let mut ids: Vec<&str> = CATALOG
            .into_iter()
            .filter(|id| writes || !WRITES.contains(id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The tool that invokes `operation`.
    fn invoke_with(operation: &str) -> &str {
        if DIRECT.contains(&operation) {
            operation
        } else if WRITES.contains(&operation) {
            "wyrd.write"
        } else {
            "wyrd.read"
        }
    }

    /// A reader and a writer start from the compact catalog, browse and
    /// search every operation they may call, describe exact schemas, and
    /// invoke known IDs; every malformed, hidden, recursive, or wrong-effect
    /// request is refused before any operation runs.
    ///
    /// # Errors
    /// Returns fixture, MCP, or shutdown failures.
    ///
    /// # Panics
    /// Panics when a catalog, page, definition, or refusal differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_discovers_and_reads_every_operation_on_demand() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let connect = |role: &'static str| {
            let server = &server;
            async move {
                let key = server
                    .bootstrap_service(&format!("mcp-catalog-{role}"), &[role])
                    .await?
                    .api_key()
                    .ok_or("service bootstrap carries a key")?
                    .clone();
                Ok::<_, McpJourneyError>(
                    ().serve_with_lifecycle(
                        transport(server, ResolvedCredential::ApiKey(key), None)?,
                        discover(),
                    )
                    .await?,
                )
            }
        };
        let writer = connect("admin").await?;
        let reader = connect("viewer").await?;
        let names = |tools: Vec<Tool>| -> Vec<String> {
            tools
                .into_iter()
                .map(|tool| tool.name.to_string())
                .collect()
        };

        // A known ID works with no prior search or describe.
        let roles = structured(
            writer
                .call_tool(crate::connectivity::operation(
                    "principals.list_roles",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert!(roles["roles"].is_array(), "{roles}");

        let first_writer = names(writer.list_all_tools().await?);
        let first_reader = names(reader.list_all_tools().await?);
        assert_eq!(first_writer, WRITER_TOOLS, "a writer sees eleven tools");
        assert_eq!(
            first_reader,
            WRITER_TOOLS[..10],
            "a reader sees no wyrd.write"
        );

        for (agent, writes) in [(&writer, true), (&reader, false)] {
            let catalog = browse(agent, json!({})).await?;
            let ids: Vec<&str> = catalog
                .iter()
                .filter_map(|entry| entry["operation"].as_str())
                .collect();
            assert_eq!(
                ids,
                expected(writes),
                "browsing pages the whole visible catalog"
            );
            for entry in &catalog {
                let id = entry["operation"].as_str().unwrap_or_default();
                assert_eq!(entry["invoke_with"], invoke_with(id), "{entry}");
                let effect = if WRITES.contains(&id) {
                    "write"
                } else {
                    "read"
                };
                assert_eq!(entry["effect"], effect, "{entry}");
                assert_eq!(entry["namespace"].as_str(), id.split('.').next(), "{entry}");
                assert!(
                    entry.get("input_schema").is_none(),
                    "search returns no schema"
                );
            }
            let experiments = browse(agent, json!({ "namespace": "experiments" })).await?;
            let experiment_ids: Vec<&str> = experiments
                .iter()
                .filter_map(|entry| entry["operation"].as_str())
                .collect();
            let expected_experiments: Vec<&str> = expected(writes)
                .into_iter()
                .filter(|id| id.starts_with("experiments."))
                .collect();
            assert_eq!(experiment_ids, expected_experiments);
        }

        let exact = browse(&writer, json!({ "query": "experiments.record" })).await?;
        assert_eq!(
            exact[0]["operation"], "experiments.record",
            "an exact ID ranks first"
        );
        let ranked = browse(&writer, json!({ "query": "metric history" })).await?;
        assert_eq!(ranked[0]["operation"], "experiments.get_metric_history");
        let gateway_writes = browse(
            &writer,
            json!({ "namespace": "gateway", "effect": "write" }),
        )
        .await?;
        assert!(!gateway_writes.is_empty());
        assert!(
            gateway_writes
                .iter()
                .all(|entry| entry["effect"] == "write" && entry["namespace"] == "gateway")
        );
        assert_eq!(
            names(writer.list_all_tools().await?),
            first_writer,
            "search never changes tools/list"
        );

        let record = describe(&writer, "experiments.record").await?;
        assert_eq!(record["operation"], "experiments.record");
        assert_eq!(record["effect"], "write");
        assert_eq!(record["invoke_with"], "wyrd.write");
        assert_eq!(record["scopes"], json!([["cards:write"]]));
        assert_eq!(record["authorization"], "evaluated_on_call");
        assert_eq!(record["input_schema"]["type"], "object");
        assert!(record["input_schema"]["properties"].is_object());
        let history = describe(&reader, "experiments.get_metric_history").await?;
        assert_eq!(history["invoke_with"], "wyrd.read");
        assert_eq!(history["scopes"], json!([]));

        // Invalid searches.
        let page = structured(
            writer
                .call_tool(control("wyrd.search_operations", json!({ "limit": 1 }))?)
                .await?,
        )?;
        let cursor = page["next_cursor"]
            .as_str()
            .ok_or("a one-item page continues")?;
        for search in [
            json!({ "cursor": "not-a-cursor" }),
            json!({ "query": "gateway", "limit": 1, "cursor": cursor }),
            json!({ "limit": 21 }),
            json!({ "limit": 0 }),
            json!({ "query": "x".repeat(257) }),
        ] {
            assert_eq!(
                refused(&writer, "wyrd.search_operations", search.clone()).await?,
                "invalid_search",
                "{search}"
            );
        }
        assert_eq!(
            refused(
                &writer,
                "wyrd.search_operations",
                json!({ "tenant": "other" })
            )
            .await?,
            "invalid_arguments"
        );

        // Unknown, hidden, and recursive IDs are unavailable.
        for operation in [
            "nothing.here",
            "wyrd.read",
            "wyrd.write",
            "wyrd.search_operations",
            "wyrd.describe_operation",
            probe::TOOL_NAME,
        ] {
            assert_eq!(
                refused(
                    &writer,
                    "wyrd.describe_operation",
                    json!({ "operation": operation })
                )
                .await?,
                "operation_unavailable",
                "{operation}"
            );
            for facade in ["wyrd.read", "wyrd.write"] {
                assert_eq!(
                    refused(
                        &writer,
                        facade,
                        json!({ "operation": operation, "arguments": {} })
                    )
                    .await?,
                    "operation_unavailable",
                    "{facade} {operation}"
                );
            }
        }
        let capture = json!({ "mode": "everything", "payload_fields": [] });
        assert_eq!(
            refused(
                &reader,
                "wyrd.describe_operation",
                json!({ "operation": "gateway.put_capture_policy" })
            )
            .await?,
            "operation_unavailable",
            "a write the caller cannot see is not described"
        );
        assert_eq!(
            refused(
                &reader,
                "wyrd.write",
                json!({ "operation": "gateway.put_capture_policy", "arguments": capture }),
            )
            .await?,
            "operation_unavailable",
            "a write the caller cannot see is not invoked"
        );

        // Wrong effect never runs the operation.
        let before = structured(
            writer
                .call_tool(crate::connectivity::operation(
                    "gateway.get_capture_policy",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(
            refused(
                &writer,
                "wyrd.read",
                json!({ "operation": "gateway.put_capture_policy", "arguments": capture }),
            )
            .await?,
            "wrong_effect"
        );
        assert_eq!(
            refused(
                &writer,
                "wyrd.write",
                json!({ "operation": "principals.me", "arguments": {} })
            )
            .await?,
            "wrong_effect"
        );
        let after = structured(
            writer
                .call_tool(crate::connectivity::operation(
                    "gateway.get_capture_policy",
                    serde_json::Map::new(),
                ))
                .await?,
        )?;
        assert_eq!(before, after, "a refused write changed nothing");

        // Envelopes and nested arguments are validated against the selected
        // operation's own schema, naming paths and never echoing values.
        for (envelope, label) in [
            (
                json!({ "operation": "principals.list_roles" }),
                "missing arguments",
            ),
            (
                json!({ "operation": "principals.list_roles", "arguments": {}, "extra": 1 }),
                "extra field",
            ),
            (
                json!({ "operation": "principals.list_credentials", "arguments": { "principal_id": 4711 } }),
                "wrong nested type",
            ),
            (
                json!({ "operation": "experiments.get_metric_history", "arguments": { "secret-sentinel": true } }),
                "unknown nested field",
            ),
        ] {
            let failure = match reader.call_tool(control("wyrd.read", envelope)?).await {
                Err(ServiceError::McpError(error)) if error.code == ErrorCode::INVALID_PARAMS => {
                    error
                }
                other => return Err(format!("{label} was not refused: {other:?}").into()),
            };
            assert_eq!(
                failure
                    .data
                    .as_ref()
                    .and_then(|data| data["reason"].as_str()),
                Some("invalid_arguments"),
                "{label}"
            );
            assert!(
                !failure.message.contains("4711"),
                "{label}: {}",
                failure.message
            );
        }

        writer.cancel().await?;
        reader.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }
}
