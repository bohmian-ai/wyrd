//! Tier-1 journey: an agent reads and runs saved analytics over `/mcp`.
//!
//! An editor saves a query, a chart pinning it and a dashboard placing the
//! chart over HTTP, and revises the query there. Over MCP it pages the
//! query's revisions and references and runs the chart, the dashboard and an
//! unsaved dashboard definition with its own data authority. No caller is
//! offered a save or sharing tool, and naming one is refused as unknown; a
//! caller without access cannot read the asset.

/// The Postgres-backed half of the analytics journey.
mod pg_tests {
    use crate::connectivity::{McpJourneyError, client, discover, refusal, structured, transport};

    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use secrecy::ExposeSecret as _;
    use serde_json::{Value as JsonValue, json};
    use wyrd_client::Analytics;
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_testing::{Bootstrap, WyrdTestServer};

    /// The saving and sharing operations, which stay off MCP.
    const WRITES: [&str; 7] = [
        "analytics.create",
        "analytics.update",
        "analytics.copy",
        "analytics.archive",
        "analytics.grant",
        "analytics.revoke",
        "analytics.set_maintainer",
    ];

    /// One aggregate read of a built-in table returning columns `t` and `n`.
    const SQL: &str = "SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.drift.observations";

    /// Unwrap a machine bootstrap into an API-key credential.
    ///
    /// # Errors
    ///
    /// Returns an error when the bootstrap is a user principal.
    fn api_key(bootstrap: &Bootstrap) -> Result<ResolvedCredential, McpJourneyError> {
        Ok(ResolvedCredential::ApiKey(
            bootstrap
                .api_key()
                .ok_or("a service bootstraps with a machine key")?
                .expose_secret()
                .to_owned()
                .into(),
        ))
    }

    /// Build one `wyrd.read` call invoking `operation` with `arguments`.
    ///
    /// # Errors
    ///
    /// Returns an error when `arguments` is not a JSON object.
    fn call(
        operation: &'static str,
        arguments: JsonValue,
    ) -> Result<CallToolRequestParams, McpJourneyError> {
        if !arguments.is_object() {
            return Err("arguments are an object".into());
        }
        Ok(CallToolRequestParams::new("wyrd.read").with_arguments(
            json!({ "operation": operation, "arguments": arguments })
                .as_object()
                .ok_or("payload is an object")?
                .clone(),
        ))
    }

    /// Build one direct tool call carrying `arguments`.
    ///
    /// # Errors
    ///
    /// Returns an error when `arguments` is not a JSON object.
    fn direct_call(
        name: &'static str,
        arguments: JsonValue,
    ) -> Result<CallToolRequestParams, McpJourneyError> {
        Ok(CallToolRequestParams::new(name).with_arguments(
            arguments
                .as_object()
                .ok_or("arguments are an object")?
                .clone(),
        ))
    }

    /// A query definition binding `$1` to the integer variable `n`.
    fn query(sql: &str) -> JsonValue {
        json!({ "kind": "query", "spec": { "sql": sql, "parameters": [
            { "binding": "variable", "name": "n", "value_type": "integer", "default": 7 }
        ] } })
    }

    /// An editor's saved and revised analytics are paged and run over MCP;
    /// no caller is offered or allowed a save or sharing tool; a caller
    /// without access cannot read the asset.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, HTTP, MCP transport, or tool-call
    /// failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_reads_and_runs_saved_analytics() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let editor = server
            .bootstrap_service("mcp-sa-editor", &["editor"])
            .await?;
        let agent =
            ().serve_with_lifecycle(transport(&server, api_key(&editor)?, None)?, discover())
                .await?;
        let tools = agent.list_all_tools().await?;
        let discovered = structured(
            agent
                .call_tool(direct_call(
                    "wyrd.search_operations",
                    json!({ "namespace": "analytics" }),
                )?)
                .await?,
        )?;
        let ops: Vec<&str> = discovered["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| op["operation"].as_str())
            .collect();
        for name in ["analytics.list", "analytics.get", "analytics.execute"] {
            assert!(ops.contains(&name), "{name} discovered: {ops:?}");
        }
        for name in WRITES {
            assert!(
                !tools.iter().any(|tool| tool.name == name) && !ops.contains(&name),
                "{name} is not an MCP tool"
            );
        }

        let analytics = Analytics::connect_with(&client(&server, api_key(&editor)?)?).await?;
        let saved = analytics
            .create(&serde_json::from_value(
                json!({ "title": "requests", "definition": query(SQL) }),
            )?)
            .await?;
        let query_id = json!(saved.summary.id);
        let chart = analytics
            .create(&serde_json::from_value(
                json!({ "title": "requests chart", "definition": {
                "kind": "chart", "spec": {
                    "visualization": { "type": "timeseries", "x": "t", "y": ["n"] },
                    "query": { "saved": { "id": query_id, "revision": 1 } } } } }),
            )?)
            .await?;
        let chart_id = json!(chart.summary.id);
        let board = serde_json::to_value(
            analytics
                .create(&serde_json::from_value(
                    json!({ "title": "overview", "definition": {
                    "kind": "dashboard", "spec": {
                        "default_range": { "last": "6h" },
                        "panels": [{ "id": "requests",
                            "layout": { "x": 0, "y": 0, "w": 6, "h": 4 },
                            "chart": { "saved": { "id": chart_id, "revision": 1 } } }] } } }),
                )?)
                .await?,
        )?;
        for base in 1..52 {
            analytics
                .update(
                    &saved.summary.id,
                    &serde_json::from_value(json!({ "base_revision": base, "title": "v2",
                            "definition": query(SQL) }))?,
                )
                .await?;
        }
        let first = structured(
            agent
                .call_tool(call(
                    "analytics.get",
                    json!({ "id": query_id, "revision": 1 }),
                )?)
                .await?,
        )?;
        assert_eq!(first["title"], "requests");
        let newest = structured(
            agent
                .call_tool(call("analytics.revisions", json!({ "id": query_id }))?)
                .await?,
        )?;
        let numbers = |page: &JsonValue| -> Vec<i64> {
            page["revisions"]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|e| e["revision"].as_i64())
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(numbers(&newest), (3..=52).rev().collect::<Vec<_>>());
        let oldest = structured(
            agent
                .call_tool(call(
                    "analytics.revisions",
                    json!({ "id": query_id, "after": newest["next_cursor"] }),
                )?)
                .await?,
        )?;
        assert_eq!(numbers(&oldest), [2, 1]);
        assert!(oldest.get("next_cursor").is_none(), "{oldest}");
        let referrers = structured(
            agent
                .call_tool(call("analytics.references", json!({ "id": query_id }))?)
                .await?,
        )?;
        assert_eq!(
            referrers["references"][0]["from"]["id"], chart_id,
            "{referrers}"
        );
        assert_eq!(referrers["hidden"], 0, "{referrers}");
        assert!(referrers.get("next_cursor").is_none(), "{referrers}");
        let foreign = refusal(
            agent
                .call_tool(call(
                    "analytics.references",
                    json!({ "id": query_id, "after": newest["next_cursor"] }),
                )?)
                .await,
        )?;
        assert!(foreign.contains("WYRD_SPEC_400_VALIDATION"), "{foreign}");
        let listed = structured(agent.call_tool(call("analytics.list", json!({}))?).await?)?;
        assert_eq!(listed["assets"].as_array().map(Vec::len), Some(3));

        let ran = structured(
            agent
                .call_tool(call(
                    "analytics.execute",
                    json!({ "request": { "target": { "asset": { "id": chart_id, "revision": 1 } } } }),
                )?)
                .await?,
        )?;
        assert_eq!(ran["outcome"]["state"], "populated", "{ran}");
        let board_ran = structured(
            agent
                .call_tool(call(
                    "analytics.execute_dashboard",
                    json!({ "id": board["summary"]["id"], "request": {} }),
                )?)
                .await?,
        )?;
        assert_eq!(
            board_ran["panels"][0]["outcome"]["state"], "populated",
            "{board_ran}"
        );
        let unsaved = structured(
            agent
                .call_tool(call(
                    "analytics.execute_dashboard_definition",
                    json!({ "request": { "definition": board["definition"]["spec"] } }),
                )?)
                .await?,
        )?;
        assert!(unsaved.get("dashboard").is_none(), "{unsaved}");
        assert_eq!(
            unsaved["panels"][0]["outcome"]["result"]["rows"],
            board_ran["panels"][0]["outcome"]["result"]["rows"],
            "{unsaved}"
        );
        agent.cancel().await?;

        let denied = server.bootstrap_service("mcp-sa-denied", &[]).await?;
        let outsider =
            ().serve_with_lifecycle(transport(&server, api_key(&denied)?, None)?, discover())
                .await?;
        let offered = outsider.list_all_tools().await?;
        let outsider_ops: Vec<String> = structured(
            outsider
                .call_tool(direct_call(
                    "wyrd.search_operations",
                    json!({ "namespace": "analytics" }),
                )?)
                .await?,
        )?["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| op["operation"].as_str().map(str::to_owned))
            .collect();
        assert!(outsider_ops.iter().any(|name| name == "analytics.list"));
        for name in WRITES {
            assert!(
                !offered.iter().any(|tool| tool.name == name)
                    && !outsider_ops.iter().any(|op| op == name),
                "{name} is not an MCP tool"
            );
            let refused = refusal(
                outsider
                    .call_tool(direct_call(name, json!({ "id": query_id }))?)
                    .await,
            )?;
            assert!(
                refused.contains(&format!("unknown Wyrd MCP tool: {name}")),
                "{refused}"
            );
        }
        let hidden = refusal(
            outsider
                .call_tool(call("analytics.get", json!({ "id": query_id }))?)
                .await,
        )?;
        assert!(
            hidden.contains("WYRD_ANALYTICS_404_ASSET_NOT_FOUND"),
            "{hidden}"
        );
        outsider.cancel().await?;
        Ok(())
    }
}
