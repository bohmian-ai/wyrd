//! Tier-1 journey: an agent saves, revises and runs analytics over `/mcp`.
//!
//! An editor saves a query and a chart pinning it, revises the query, is
//! refused a stale save with the current revision, pages the query's
//! revisions and references, and runs the chart and a
//! dashboard placing it with its own data authority. A caller holding no
//! query access is not offered the write tools and is refused when it names
//! one.

/// The Postgres-backed half of the analytics journey.
mod pg_tests {
    use crate::connectivity::{McpJourneyError, discover, refusal, structured, transport};

    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use secrecy::ExposeSecret as _;
    use serde_json::{Value as JsonValue, json};
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_testing::{Bootstrap, WyrdTestServer};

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

    /// Build one tool call carrying `arguments`.
    ///
    /// # Errors
    ///
    /// Returns an error when `arguments` is not a JSON object.
    fn call(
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

    /// An editor saves, revises and runs a chart and dashboard over MCP; a
    /// stale save is refused with the current revision; a caller without
    /// query access is neither offered nor allowed a save.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, MCP transport, or tool-call failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_saves_revises_and_runs_analytics() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let editor = server
            .bootstrap_service("mcp-sa-editor", &["editor"])
            .await?;
        let agent =
            ().serve_with_lifecycle(transport(&server, api_key(&editor)?, None)?, discover())
                .await?;
        let tools = agent.list_all_tools().await?;
        for name in ["analytics.list", "analytics.execute", "analytics.create"] {
            assert!(tools.iter().any(|tool| tool.name == name), "{name} offered");
        }

        let saved = structured(
            agent
                .call_tool(call(
                    "analytics.create",
                    json!({ "request": { "title": "requests", "definition": query(SQL) } }),
                )?)
                .await?,
        )?;
        let query_id = saved["summary"]["id"].clone();
        let chart = structured(
            agent
                .call_tool(call(
                    "analytics.create",
                    json!({ "request": { "title": "requests chart", "definition": {
                        "kind": "chart", "spec": {
                            "visualization": { "type": "timeseries", "x": "t", "y": ["n"] },
                            "query": { "saved": { "id": query_id, "revision": 1 } } } } } }),
                )?)
                .await?,
        )?;
        let chart_id = chart["summary"]["id"].clone();
        let board = structured(
            agent
                .call_tool(call(
                    "analytics.create",
                    json!({ "request": { "title": "overview", "definition": {
                        "kind": "dashboard", "spec": {
                            "default_range": { "last": "6h" },
                            "panels": [{ "id": "requests",
                                "layout": { "x": 0, "y": 0, "w": 6, "h": 4 },
                                "chart": { "saved": { "id": chart_id, "revision": 1 } } }] } } } }),
                )?)
                .await?,
        )?;

        let revised = structured(
            agent
                .call_tool(call(
                    "analytics.update",
                    json!({ "id": query_id, "request": { "base_revision": 1, "title": "v2",
                            "definition": query(&format!("{SQL} + 1")) } }),
                )?)
                .await?,
        )?;
        assert_eq!(revised["revision"], 2);
        let stale = refusal(
            agent
                .call_tool(call(
                    "analytics.update",
                    json!({ "id": query_id, "request": { "base_revision": 1, "title": "lost",
                            "definition": query(SQL) } }),
                )?)
                .await,
        )?;
        assert!(
            stale.contains("WYRD_ANALYTICS_409_REVISION_CONFLICT")
                && stale.contains("\"current_revision\":2"),
            "{stale}"
        );
        let first = structured(
            agent
                .call_tool(call(
                    "analytics.get",
                    json!({ "id": query_id, "revision": 1 }),
                )?)
                .await?,
        )?;
        assert_eq!(first["title"], "requests");
        for base in 2..52 {
            agent
                .call_tool(call(
                    "analytics.update",
                    json!({ "id": query_id, "request": { "base_revision": base, "title": "v2",
                            "definition": query(SQL) } }),
                )?)
                .await?;
        }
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
        assert!(offered.iter().any(|tool| tool.name == "analytics.list"));
        assert!(!offered.iter().any(|tool| tool.name == "analytics.create"));
        let refused = refusal(
            outsider
                .call_tool(call(
                    "analytics.create",
                    json!({ "request": { "title": "nope", "definition": query(SQL) } }),
                )?)
                .await,
        )?;
        assert!(
            refused.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
            "{refused}"
        );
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
