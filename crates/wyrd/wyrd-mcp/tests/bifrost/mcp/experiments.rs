//! Tier-1 journey: an agent records and reads an Experiment trial over
//! `/mcp`.
//!
//! An editor starts a Run, records a batch, retries that batch and ends the
//! Run through a real `rmcp` client, then reads it back through the read
//! tools. A retried batch records nothing twice and the same retry identity
//! with other content is refused. A viewer keeps the read tools but is
//! neither offered nor allowed the write tools.

/// The Postgres-backed half of the experiment tracking journey.
mod pg_tests {
    use std::time::Duration;

    use crate::connectivity::{McpJourneyError, discover, refusal, structured, transport};

    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use rmcp::service::{RoleClient, RunningService};
    use secrecy::ExposeSecret as _;
    use serde_json::{Value as JsonValue, json};
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_testing::WyrdTestServer;

    /// How long a read may take to show records the server accepted.
    const VISIBLE: Duration = Duration::from_secs(60);

    /// The read tools every caller is offered.
    const READ_TOOLS: [&str; 4] = [
        "experiments.get_run",
        "experiments.search_runs",
        "experiments.get_metric_history",
        "experiments.list_artifacts",
    ];

    /// The write tools only a caller who may write Cards is offered.
    const WRITE_TOOLS: [&str; 4] = [
        "experiments.start",
        "experiments.resume",
        "experiments.record",
        "experiments.end",
    ];

    /// An MCP client of `server` for a new Service principal holding `role`.
    ///
    /// # Errors
    ///
    /// Returns bootstrap or MCP connection failures.
    async fn agent(
        server: &WyrdTestServer,
        name: &str,
        role: &str,
    ) -> Result<RunningService<RoleClient, ()>, McpJourneyError> {
        let key = server
            .bootstrap_service(name, &[role])
            .await?
            .api_key()
            .ok_or("a service bootstraps with a machine key")?
            .expose_secret()
            .to_owned();
        Ok(()
            .serve_with_lifecycle(
                transport(server, ResolvedCredential::ApiKey(key.into()), None)?,
                discover(),
            )
            .await?)
    }

    /// Build one tool call carrying `arguments`.
    ///
    /// # Errors
    ///
    /// Returns an error when `arguments` is not a JSON object.
    fn call(
        name: &'static str,
        arguments: &JsonValue,
    ) -> Result<CallToolRequestParams, McpJourneyError> {
        Ok(CallToolRequestParams::new(name)
            .with_arguments(arguments.as_object().cloned().ok_or("an object")?))
    }

    /// An editor records one trial over MCP and reads it back; a retried
    /// batch adds nothing, changed content under its identity is refused, and
    /// a viewer can only read.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, MCP transport, or tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when a tool is offered to the wrong caller or the Run does not
    /// read back as recorded.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_records_and_reads_a_trial() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::builder().start_bound().await?;
        let editor = agent(&server, "mcp-tracking-editor", "editor").await?;
        let viewer = agent(&server, "mcp-tracking-viewer", "viewer").await?;

        let offered = editor.list_all_tools().await?;
        let offered: Vec<&str> = offered.iter().map(|tool| tool.name.as_ref()).collect();
        for tool in READ_TOOLS.iter().chain(&WRITE_TOOLS) {
            assert!(offered.contains(tool), "{tool}: {offered:?}");
        }
        let limited = viewer.list_all_tools().await?;
        let limited: Vec<&str> = limited.iter().map(|tool| tool.name.as_ref()).collect();
        for tool in READ_TOOLS {
            assert!(limited.contains(&tool), "{tool}: {limited:?}");
        }
        for tool in WRITE_TOOLS {
            assert!(!limited.contains(&tool), "{tool}: {limited:?}");
        }

        let started = structured(
            editor
                .call_tool(call(
                    "experiments.start",
                    &json!({
                        "idempotency_key": "01a1fc00-0000-7000-8000-000000000001",
                        "experiment": "ranking",
                        "run_name": "over-mcp",
                    }),
                )?)
                .await?,
        )?;
        assert_eq!(started["status"], "running");
        assert_eq!(started["experiment_ref"]["name"], "ranking");
        let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();

        // The same batch twice is one batch; other content under its
        // identity is refused.
        let batch = json!({
            "run_id": run_id,
            "idempotency_key": "01a1fc00-0000-7000-8000-000000000002",
            "parameters": [{"name": "max_depth", "value": {"type": "int", "value": 8}}],
            "metrics": [{
                "name": "auc",
                "value": 0.9,
                "step": 1,
                "timestamp": "2026-11-20T00:00:00Z",
            }],
        });
        for _ in 0..2 {
            let accepted = structured(
                editor
                    .call_tool(call("experiments.record", &batch)?)
                    .await?,
            )?;
            assert_eq!(accepted["run_id"], run_id.as_str());
        }
        let mut changed = batch.clone();
        changed["metrics"][0]["value"] = json!(0.1);
        let conflict = refusal(
            editor
                .call_tool(call("experiments.record", &changed)?)
                .await,
        )?;
        assert!(
            conflict.contains("WYRD_EXPERIMENT_409_REQUEST_CONFLICT"),
            "{conflict}"
        );

        // A viewer may not write, even when it names the tool.
        let denied = refusal(
            viewer
                .call_tool(call("experiments.record", &changed)?)
                .await,
        )?;
        assert!(denied.contains("WYRD_PERMISSION_403"), "{denied}");

        let ended = structured(
            editor
                .call_tool(call(
                    "experiments.end",
                    &json!({
                        "run_id": run_id,
                        "idempotency_key": "01a1fc00-0000-7000-8000-000000000003",
                        "status": "finished",
                    }),
                )?)
                .await?,
        )?;
        assert_eq!(ended["status"], "finished");
        let closed = refusal(
            editor
                .call_tool(call("experiments.resume", &json!({"run_id": run_id}))?)
                .await,
        )?;
        assert!(
            closed.contains("WYRD_EXPERIMENT_409_RUN_CLOSED"),
            "{closed}"
        );

        // The viewer reads the finished Run once its recording is complete.
        let deadline = tokio::time::Instant::now() + VISIBLE;
        let record = loop {
            let record = structured(
                viewer
                    .call_tool(call("experiments.get_run", &json!({"run_id": run_id}))?)
                    .await?,
            )?;
            if record["recording"] == "complete" {
                break record;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the Run never read back complete: {record}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        assert_eq!(
            record["parameters"],
            json!({"max_depth": {"type": "int", "value": 8}})
        );

        let history = structured(
            viewer
                .call_tool(call(
                    "experiments.get_metric_history",
                    &json!({"run_id": run_id, "name": "auc"}),
                )?)
                .await?,
        )?;
        let points = history["items"].as_array().ok_or("a page of points")?;
        assert_eq!(
            points.len(),
            1,
            "the retried batch recorded once: {history}"
        );
        assert_eq!(points[0]["value"], 0.9);

        let found = structured(
            viewer
                .call_tool(call(
                    "experiments.search_runs",
                    &json!({
                        "experiment": "ranking",
                        "statuses": ["finished"],
                        "include_pending": false,
                        "metrics": [{"name": "auc", "op": "gt", "value": 0.5}],
                    }),
                )?)
                .await?,
        )?;
        let runs = found["items"].as_array().ok_or("a page of Runs")?;
        assert_eq!(runs.len(), 1, "{found}");
        assert_eq!(runs[0]["run_id"], run_id.as_str());

        let outputs = structured(
            viewer
                .call_tool(call(
                    "experiments.list_artifacts",
                    &json!({"run_id": run_id}),
                )?)
                .await?,
        )?;
        assert_eq!(outputs["items"], json!([]));

        editor.cancel().await?;
        viewer.cancel().await?;
        Ok(())
    }
}
