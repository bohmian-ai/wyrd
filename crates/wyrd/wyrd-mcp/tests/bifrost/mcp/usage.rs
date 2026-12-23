//! Tier-1 journey: an agent reads its tenant's usage over `/mcp`.
//!
//! An administrator reads the tenant's hourly usage through `usage.read` on a
//! real `rmcp` client and gets the same report contract HTTP and the SDKs
//! serve; a caller without `usage:read` and an over-long range are refused
//! with their stable codes.

/// The Postgres-backed half of the usage journey.
mod pg_tests {
    use crate::connectivity::{McpJourneyError, client, discover, problem, structured, transport};

    use chrono::{TimeDelta, Utc};
    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use secrecy::ExposeSecret as _;
    use serde_json::json;
    use wyrd_client::Bifrost;
    use wyrd_client::bifrost::{BifrostOptions, Correlation, TableConfig};
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_testing::WyrdTestServer;

    /// The `usage.read` call over `hours` hours ending now.
    ///
    /// # Errors
    ///
    /// Returns an error when the arguments are not an object.
    fn read(hours: i64) -> Result<CallToolRequestParams, McpJourneyError> {
        let now = Utc::now();
        let arguments = json!({
            "operation": "usage.read",
            "arguments": {
                "from": (now - TimeDelta::hours(hours)).to_rfc3339(),
                "to": now.to_rfc3339(),
                "granularity": "hour",
            },
        });
        Ok(CallToolRequestParams::new("wyrd.read")
            .with_arguments(arguments.as_object().ok_or("an object")?.clone()))
    }

    /// The daily `usage.read` call over the day before now, without a
    /// granularity.
    ///
    /// # Errors
    ///
    /// Returns an error when the arguments are not an object.
    fn read_days() -> Result<CallToolRequestParams, McpJourneyError> {
        let now = Utc::now();
        let arguments = json!({
            "operation": "usage.read",
            "arguments": {
                "from": (now - TimeDelta::days(1)).to_rfc3339(),
                "to": now.to_rfc3339(),
            },
        });
        Ok(CallToolRequestParams::new("wyrd.read")
            .with_arguments(arguments.as_object().ok_or("an object")?.clone()))
    }

    /// Render a call that must have been refused, whether the server
    /// answered with a protocol error or a failed tool result.
    ///
    /// # Errors
    ///
    /// Returns an error when the call succeeded.
    fn refused(
        result: Result<rmcp::model::CallToolResult, rmcp::ServiceError>,
    ) -> Result<String, McpJourneyError> {
        Ok(match result {
            Err(error) => error.to_string(),
            Ok(result) => problem(result)?.to_string(),
        })
    }

    /// An administrator writes three labels and reads them back as an exact
    /// daily report, the default granularity, with storage measured; reads a
    /// provisional hourly report covering every source; an editor is refused for lacking `usage:read`, and an hourly
    /// range beyond 31 days is refused as invalid.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, MCP transport, or tool-call failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_reads_its_tenant_usage() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let key =
            |bootstrap: &wyrd_testing::Bootstrap| -> Result<ResolvedCredential, McpJourneyError> {
                Ok(ResolvedCredential::ApiKey(
                    bootstrap
                        .api_key()
                        .ok_or("a service bootstraps with a machine key")?
                        .expose_secret()
                        .to_owned()
                        .into(),
                ))
            };
        let admin = server
            .bootstrap_service("mcp-usage-admin", &["admin"])
            .await?;
        let agent =
            ().serve_with_lifecycle(transport(&server, key(&admin)?, None)?, discover())
                .await?;

        let http = client(&server, key(&admin)?)?;
        let labels = Bifrost::connect_with(
            &http,
            BifrostOptions {
                table: Some(TableConfig::from_json_schema(
                    "bifrost.datasets.usage_labels",
                    &json!({
                        "type": "object",
                        "properties": { "label": { "type": "string" } },
                        "required": ["label"],
                    }),
                )?),
                ..BifrostOptions::default()
            },
        )
        .await?;
        labels.register().await?;
        for label in ["a", "bb", "ccc"] {
            labels.insert(
                serde_json::to_vec(&json!({ "label": label }))?,
                Correlation::default(),
            )?;
        }
        labels.shutdown().await?;
        server.project_usage().await?;

        let daily = structured(agent.call_tool(read_days()?).await?)?;
        assert_eq!(
            daily["granularity"], "day",
            "the default granularity is day"
        );
        let custom = daily["totals"]
            .as_array()
            .ok_or("totals is an array")?
            .iter()
            .find(|total| total["source"] == "custom_data")
            .ok_or("custom_data is reported")?;
        assert_eq!(
            (&custom["bytes"], &custom["rows"]),
            (&json!(6), &json!(3)),
            "each label counts once at its UTF-8 length"
        );
        let buckets: Vec<_> = daily["buckets"]
            .as_array()
            .ok_or("buckets is an array")?
            .iter()
            .filter(|bucket| bucket["source"] == "custom_data")
            .map(|bucket| (bucket["bytes"].clone(), bucket["rows"].clone()))
            .collect();
        assert_eq!(buckets, [(json!(6), json!(3))]);
        assert_eq!(daily["freshness"]["pending_summaries"], 0);
        assert_eq!(daily["storage"]["standalone_bytes"], 0);
        assert_eq!(daily["storage_period"]["standalone_byte_microseconds"], "0");
        assert!(
            daily["storage"]["stored_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0)
        );

        let report = structured(agent.call_tool(read(2)?).await?)?;
        assert_eq!(report["meter_version"], 1);
        assert_eq!(report["granularity"], "hour");
        assert_eq!(report["provisional"], true, "a range reaching now may grow");
        let sources: Vec<&str> = report["totals"]
            .as_array()
            .ok_or("totals is an array")?
            .iter()
            .filter_map(|total| total["source"].as_str())
            .collect();
        assert_eq!(
            sources,
            [
                "traces",
                "logs",
                "metrics",
                "verification",
                "gateway",
                "custom_data",
                "other_managed"
            ]
        );
        assert!(report["freshness"].get("pending_summaries").is_some());

        let invalid = refused(agent.call_tool(read(24 * 40)?).await)?;
        assert!(invalid.contains("WYRD_SPEC_400_VALIDATION"), "{invalid}");

        let editor = server
            .bootstrap_service("mcp-usage-editor", &["editor"])
            .await?;
        let denied = refused(
            ().serve_with_lifecycle(transport(&server, key(&editor)?, None)?, discover())
                .await?
                .call_tool(read(2)?)
                .await,
        )?;
        assert!(
            denied.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
            "{denied}"
        );

        agent.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }
}
