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
    use wyrd_client::WyrdClient;
    use wyrd_client::config::ClientConfig;
    use wyrd_client::experiments::{Experiments, RunId};
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_client::transport::{GrpcConfig, HttpConfig};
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
        Ok(crate::connectivity::operation(
            name,
            arguments.as_object().cloned().ok_or("an object")?,
        ))
    }

    /// Start a trial of `ranking` as `editor`, record `auc` as its score,
    /// end it when `finish`, and return its Run id. `mark` makes its retry
    /// identities distinct.
    ///
    /// # Errors
    ///
    /// Returns the tool-call failure or a result without a Run id.
    async fn trial(
        editor: &RunningService<RoleClient, ()>,
        mark: char,
        auc: f64,
        finish: bool,
    ) -> Result<String, McpJourneyError> {
        let key = |step: u8| format!("01a1fc00-0000-7000-8000-00000000{mark}{mark}0{step}");
        let started = structured(
            editor
                .call_tool(call(
                    "experiments.start",
                    &json!({"idempotency_key": key(1), "experiment": "ranking"}),
                )?)
                .await?,
        )?;
        let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();
        let batch = json!({
            "run_id": run_id,
            "idempotency_key": key(2),
            "metrics": [{
                "name": "auc",
                "value": auc,
                "step": 1,
                "timestamp": "2026-11-20T00:00:00Z",
            }],
        });
        structured(
            editor
                .call_tool(call("experiments.record", &batch)?)
                .await?,
        )?;
        if finish {
            let end = json!({"run_id": run_id, "idempotency_key": key(3), "status": "finished"});
            structured(editor.call_tool(call("experiments.end", &end)?).await?)?;
        }
        Ok(run_id)
    }

    /// An editor records one trial over MCP and reads it back; a retried
    /// batch adds nothing, changed content under its identity is refused, a
    /// viewer can only read, ending again succeeds only with the same status,
    /// and a ranked search pages the complete trials one at a time.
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

        let offered = crate::connectivity::offered(&editor).await?;
        let offered: Vec<&str> = offered.iter().map(|tool| tool.name.as_ref()).collect();
        for tool in READ_TOOLS.iter().chain(&WRITE_TOOLS) {
            assert!(offered.contains(tool), "{tool}: {offered:?}");
        }
        let limited = crate::connectivity::offered(&viewer).await?;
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

        // A viewer may not write, even when it names the operation: a write
        // outside its catalog is unavailable and never runs.
        let denied = refusal(
            viewer
                .call_tool(call("experiments.record", &changed)?)
                .await,
        )?;
        assert!(denied.contains("operation_unavailable"), "{denied}");

        // Later scores and one hardware sample, apart from the user metrics.
        let later = json!({
            "run_id": run_id,
            "idempotency_key": "01a1fc00-0000-7000-8000-000000000005",
            "metrics": [
                {"name": "auc", "value": 0.92, "step": 2, "timestamp": "2026-11-20T00:01:00Z"},
                {"name": "auc", "value": 0.95, "step": 3, "timestamp": "2026-11-20T00:02:00Z"},
            ],
            "hardware": {"enabled": true, "measurements": ["cpu_percent"]},
            "hardware_measurements": [{
                "name": "cpu_percent",
                "value": 41.5,
                "observed_at": "2026-11-20T00:01:00Z",
            }],
        });
        structured(
            editor
                .call_tool(call("experiments.record", &later)?)
                .await?,
        )?;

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

        // The viewer reads the finished Run once its final status and records are visible.
        let deadline = tokio::time::Instant::now() + VISIBLE;
        let record = loop {
            let response = viewer
                .call_tool(call("experiments.get_run", &json!({"run_id": run_id}))?)
                .await;
            if let Ok(result) = response
                && let Ok(record) = structured(result)
            {
                let auc_step = record["metrics"]
                    .as_array()
                    .and_then(|metrics| metrics.iter().find(|m| m["name"] == "auc"))
                    .and_then(|m| m["step"].as_i64());
                if record["status"] == "finished"
                    && record["parameters"]["max_depth"]["value"] == 8
                    && record["hardware"]["enabled"] == true
                    && auc_step == Some(3)
                {
                    break record;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the Run never read back finished with all records"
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
        let values: Vec<&JsonValue> = points.iter().map(|point| &point["value"]).collect();
        assert_eq!(
            values,
            [&json!(0.9), &json!(0.92), &json!(0.95)],
            "the retried batch recorded once: {history}"
        );

        // A half-open observation window, newest step first.
        let window = structured(
            viewer
                .call_tool(call(
                    "experiments.get_metric_history",
                    &json!({
                        "run_id": run_id,
                        "name": "auc",
                        "observed_from": "2026-11-20T00:01:00Z",
                        "observed_before": "2026-11-20T00:02:00Z",
                        "order": "step",
                        "direction": "desc",
                    }),
                )?)
                .await?,
        )?;
        let steps: Vec<&JsonValue> = window["items"]
            .as_array()
            .ok_or("a page of points")?
            .iter()
            .map(|point| &point["step"])
            .collect();
        assert_eq!(steps, [&json!(2)], "{window}");
        let removed = refusal(
            viewer
                .call_tool(call(
                    "experiments.get_metric_history",
                    &json!({"run_id": run_id, "name": "auc", "model": "Model/m@1.0.0"}),
                )?)
                .await,
        )?;
        assert!(
            removed.contains("unknown field `model`"),
            "metrics carry no Model context: {removed}"
        );

        // MCP answers what the shared Rust client reads.
        assert_eq!(
            record["hardware"],
            json!({"enabled": true, "measurements": ["cpu_percent"]})
        );
        let reader = server
            .bootstrap_service("mcp-tracking-reader", &["viewer"])
            .await?;
        let reader = Experiments::connect_with(&WyrdClient::with_config(ClientConfig {
            grpc: GrpcConfig {
                endpoint: server.grpc_url().ok_or("a gRPC URL")?,
                ..GrpcConfig::default()
            },
            http: HttpConfig {
                base_url: server.base_url().ok_or("an HTTP URL")?.to_owned(),
                ..HttpConfig::default()
            },
            credential: Some(reader.api_key().ok_or("a machine API key")?.clone()),
            ..ClientConfig::default()
        })?)
        .await?;
        let read = reader.get_run(&RunId::from_string(run_id.clone())).await?;
        assert_eq!(serde_json::to_value(&read)?, record);

        let found = structured(
            viewer
                .call_tool(call(
                    "experiments.search_runs",
                    &json!({
                        "experiment": "ranking",
                        "statuses": ["finished"],
                        "metrics": [{"name": "auc", "op": "gt", "value": 0.5}],
                    }),
                )?)
                .await?,
        )?;
        let runs = found["items"].as_array().ok_or("a page of Runs")?;
        assert_eq!(runs.len(), 1, "{found}");
        assert_eq!(runs[0]["run_id"], run_id.as_str());
        let ended_at = record["ended_at"].as_str().ok_or("an end time")?;
        for (bounds, expected) in [
            (json!({"ended_from": ended_at}), 1),
            (json!({"ended_before": ended_at}), 0),
            (json!({"started_from": "2999-01-01T00:00:00Z"}), 0),
            (
                json!({"metric_observed_before": "2026-11-20T00:01:00Z",
                    "metrics": [{"name": "auc", "op": "lt", "value": 0.91}]}),
                1,
            ),
            (
                json!({"metrics": [{"name": "auc", "op": "lt", "value": 0.91}]}),
                0,
            ),
        ] {
            let mut bounded = bounds.clone();
            bounded["experiment"] = json!("ranking");
            let found = structured(
                viewer
                    .call_tool(call("experiments.search_runs", &bounded)?)
                    .await?,
            )?;
            assert_eq!(
                found["items"].as_array().map(Vec::len),
                Some(expected),
                "{bounds}: {found}"
            );
        }

        let outputs = structured(
            viewer
                .call_tool(call(
                    "experiments.list_artifacts",
                    &json!({"run_id": run_id}),
                )?)
                .await?,
        )?;
        assert_eq!(outputs["items"], json!([]));

        // Ending again with the status the Run has succeeds; another
        // conflicts.
        let mut again = json!({
            "run_id": run_id,
            "idempotency_key": "01a1fc00-0000-7000-8000-000000000004",
            "status": "finished",
        });
        let replayed = structured(editor.call_tool(call("experiments.end", &again)?).await?)?;
        assert_eq!(replayed["ended_at"], ended["ended_at"]);
        again["status"] = json!("failed");
        let conflict = refusal(editor.call_tool(call("experiments.end", &again)?).await)?;
        assert!(
            conflict.contains("WYRD_EXPERIMENT_409_STATUS_CONFLICT"),
            "{conflict}"
        );

        // A weaker finished trial and a stronger one still running: ranked
        // by their latest score, only finished trials page when filtered to
        // finished, one Run a page.
        let runner_up = trial(&editor, 'b', 0.6, true).await?;
        let unfinished = trial(&editor, 'c', 0.99, false).await?;
        let ranked = |finished_only: bool, cursor: Option<&JsonValue>| {
            let mut query = json!({
                "experiment": "ranking",
                "sort": {"by": "metric", "name": "auc", "direction": "desc"},
                "limit": 1,
            });
            if finished_only {
                query["statuses"] = json!(["finished"]);
            }
            if let Some(cursor) = cursor {
                query["cursor"] = cursor.clone();
            }
            call("experiments.search_runs", &query)
        };
        let deadline = tokio::time::Instant::now() + VISIBLE;
        let mut pages = Vec::new();
        while pages != [run_id.as_str(), runner_up.as_str()] {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the finished trials never ranked: {pages:?}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
            pages.clear();
            let mut cursor = None;
            loop {
                let page = structured(viewer.call_tool(ranked(true, cursor.as_ref())?).await?)?;
                let items = page["items"].as_array().ok_or("a page of Runs")?;
                assert!(items.len() <= 1, "{page}");
                pages.extend(
                    items
                        .iter()
                        .filter_map(|run| run["run_id"].as_str().map(str::to_owned)),
                );
                cursor = page.get("next_cursor").cloned();
                if cursor.is_none() {
                    break;
                }
            }
        }

        // Without the finished filter, the running trial ranks first once
        // visible; a cursor continues only the search that returned it.
        let deadline = tokio::time::Instant::now() + VISIBLE;
        let first = loop {
            let first = structured(viewer.call_tool(ranked(false, None)?).await?)?;
            if first["items"]
                .as_array()
                .and_then(|items| items.first())
                .and_then(|r| r["run_id"].as_str())
                == Some(unfinished.as_str())
            {
                break first;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the running trial never ranked first: {first}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let other = refusal(
            viewer
                .call_tool(ranked(true, first.get("next_cursor"))?)
                .await,
        )?;
        assert!(
            other.contains("WYRD_EXPERIMENT_422_INVALID_INPUT"),
            "{other}"
        );

        editor.cancel().await?;
        viewer.cancel().await?;
        Ok(())
    }
}
