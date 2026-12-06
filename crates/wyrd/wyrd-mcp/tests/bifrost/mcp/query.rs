//! Tier-1 journeys: an agent reads Bifrost through `bifrost.query`.
//!
//! The query tool is the only Bifrost capability that executes anything, so
//! these journeys own the two halves an agent depends on: a repairable refusal
//! before any row runs, and one complete positional result after Oracle's own
//! terminal settlement. Both are driven by a real `rmcp` client against the
//! real `/mcp` endpoint, never by calling the adapter in process.

use crate::connectivity::{McpJourneyError, client, discover, problem, structured, transport};

mod investigation;

/// The query journey's Postgres-backed cases.
mod pg_tests {
    use super::investigation::EvidenceInvestigation;
    use super::{McpJourneyError, client, discover, problem, structured, transport};

    use std::time::Duration;

    use rmcp::ClientServiceExt as _;
    use rmcp::model::{CallToolRequest, CallToolRequestParams, ClientRequest, ErrorCode};
    use rmcp::service::PeerRequestOptions;
    use rmcp::service::ServiceError;
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_runtime::Permission;
    use wyrd_spec::auth::TokenAudience;
    use wyrd_spec::request_id::RequestId;
    use wyrd_testing::WyrdTestServer;
    use wyrd_testing::bifrost::canonical_signals as fixture;
    use wyrd_testing::bifrost::seed_query_fixture;
    use wyrd_testing::bifrost::shared_process_telemetry_for_test;
    use wyrd_testing::bifrost::telemetry::BifrostTelemetryDelta;
    use wyrd_testing::gateway_capture::GatewayCapture;
    use wyrd_testing::server::BifrostQueryResourceSnapshot;

    /// An agent correlates telemetry, Cards, judgments, and custom rows through existing SQL.
    ///
    /// # Errors
    /// Returns fixture, MCP, query, or shutdown failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_investigates_from_multiple_evidence_pivots() -> Result<(), McpJourneyError> {
        let investigation = EvidenceInvestigation::start().await?;
        investigation.describe_evidence().await?;
        investigation.correlate_trace().await?;
        investigation.follow_subject_and_results().await?;
        investigation.read_custom_data().await?;
        investigation
            .refuse_unauthorized_or_oversized_reads()
            .await?;
        investigation.shutdown().await
    }

    /// Build one `bifrost.query` call from its closed arguments.
    ///
    /// # Panics
    ///
    /// Panics when `arguments` is not a JSON object, which every caller passes.
    fn query(arguments: serde_json::Value) -> CallToolRequestParams {
        CallToolRequestParams::new("bifrost.query").with_arguments(
            arguments
                .as_object()
                .expect("query arguments are a JSON object")
                .clone(),
        )
    }

    /// An agent acting for another agent reads Bifrost as the subject its
    /// delegated token names.
    ///
    /// A real two-hop delegated token reaches the real `bifrost.query` tool and
    /// authorization stays bound to the subject and the attenuated permissions:
    /// the permitted delegate reads, a nondelegated caller in the same tenant reads, and an
    /// under-privileged delegate is refused before any row. Audit attribution
    /// of the chain is owned by the server query journey, not this MCP path.
    ///
    /// # Errors
    ///
    /// Returns fixture, delegation, transport, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when the two-hop delegate or the nondelegated caller gets a tool
    /// error, or the under-privileged delegate is not refused with
    /// `WYRD_PERMISSION_403_DENIED_RBAC` and no rows.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn delegated_agent_query_is_authorized_as_the_subject() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let fixture = seed_query_fixture(&server, "mcp-delegation").await?;
        let sql = format!("SELECT id, value FROM {} ORDER BY id", fixture.table);

        // C acts for A through B: B exchanges A's token, then C exchanges the
        // result. Each hop narrows authority to what both sides hold, so every
        // party carries the admin authority the read needs.
        let subject = server
            .bootstrap_service("mcp-delegation-subject", &["admin"])
            .await?;
        let middle = server
            .bootstrap_service("mcp-delegation-middle", &["admin"])
            .await?;
        let actor = server
            .bootstrap_service("mcp-delegation-actor", &["admin"])
            .await?;
        let subject_jwt = server
            .exchange_api_key(subject.api_key().ok_or("a service carries a key")?)
            .await?;
        let middle_jwt = server.exchange_rooted(&middle).await?;
        let actor_jwt = server.exchange_rooted(&actor).await?;
        let one_hop = server
            .delegate(&subject_jwt, &middle_jwt, TokenAudience::Wyrd)
            .await?;
        let two_hop = server
            .delegate(&one_hop, &actor_jwt, TokenAudience::Wyrd)
            .await?;

        let request_id = RequestId::now_v7();
        let client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(two_hop.into()),
                    Some(&request_id),
                )?,
                discover(),
            )
            .await?;
        let result = client
            .call_tool(query(serde_json::json!({"sql": sql, "max_rows": 10})))
            .await?;
        assert_ne!(
            result.is_error,
            Some(true),
            "the delegated agent reads: {:?}",
            result.structured_content
        );
        client.cancel().await?;

        // Same tenant, same tool, no delegation: the caller still reads.
        let plain_request_id = RequestId::now_v7();
        let plain = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(fixture.token.clone().into()),
                    Some(&plain_request_id),
                )?,
                discover(),
            )
            .await?;
        let plain_result = plain
            .call_tool(query(serde_json::json!({"sql": sql, "max_rows": 10})))
            .await?;
        assert_ne!(plain_result.is_error, Some(true));
        plain.cancel().await?;

        // A delegated token that lacks the permission is refused before any row.
        let underprivileged = server
            .bootstrap_service("mcp-delegation-reader", &[])
            .await?;
        let reader_jwt = server.exchange_rooted(&underprivileged).await?;
        let denied_token = server
            .delegate(&subject_jwt, &reader_jwt, TokenAudience::Wyrd)
            .await?;
        let denied_request_id = RequestId::now_v7();
        let denied_client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(denied_token.into()),
                    Some(&denied_request_id),
                )?,
                discover(),
            )
            .await?;
        let refusal = problem(
            denied_client
                .call_tool(query(serde_json::json!({"sql": sql, "max_rows": 10})))
                .await?,
        )?;
        assert_eq!(
            refusal["code"],
            serde_json::json!("WYRD_PERMISSION_403_DENIED_RBAC"),
            "the under-privileged delegate is refused: {refusal}"
        );
        assert!(
            refusal.get("rows").is_none(),
            "a refused delegate sees no rows: {refusal}"
        );
        denied_client.cancel().await?;

        server.shutdown().await?;
        Ok(())
    }

    /// Every way an agent can write an unusable query fails before rows run,
    /// and says enough to repair itself.
    ///
    /// Local argument errors use MCP invalid params; authenticated SQL and
    /// planning refusals preserve the canonical Wyrd problem with no rows.
    ///
    /// # Errors
    ///
    /// Returns fixture, transport, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when a malformed argument succeeds or fails other than as MCP
    /// invalid params, or when a SQL refusal has another code, lacks the
    /// planner's detail or a repairable problem field, or carries rows.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn bifrost_query_errors_are_actionable_before_row_execution()
    -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let fixture = seed_query_fixture(&server, "mcp-query-errors").await?;
        let table = &fixture.table;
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

        for (case, arguments) in [
            (
                "unknown key",
                serde_json::json!({"sql": "SELECT 1", "path": "analytical"}),
            ),
            ("missing sql", serde_json::json!({})),
            ("wrong type", serde_json::json!({"sql": 1})),
            ("blank sql", serde_json::json!({"sql": "   "})),
            (
                "oversized sql",
                serde_json::json!({"sql": "a".repeat(65_537)}),
            ),
            (
                "zero deadline",
                serde_json::json!({"sql": "SELECT 1", "deadline_ms": 0}),
            ),
            (
                "oversized deadline",
                serde_json::json!({"sql": "SELECT 1", "deadline_ms": 4_294_967_296_u64}),
            ),
            (
                "zero rows",
                serde_json::json!({"sql": "SELECT 1", "max_rows": 0}),
            ),
            (
                "oversized rows",
                serde_json::json!({"sql": "SELECT 1", "max_rows": 10_001}),
            ),
            (
                "zero bytes",
                serde_json::json!({"sql": "SELECT 1", "max_bytes": 0}),
            ),
            (
                "oversized bytes",
                serde_json::json!({"sql": "SELECT 1", "max_bytes": 16_777_217}),
            ),
        ] {
            let error = client.call_tool(query(arguments)).await.expect_err(case);
            assert!(
                matches!(error, ServiceError::McpError(ref error) if error.code == ErrorCode::INVALID_PARAMS),
                "{case}: {error}"
            );
        }
        for (tool, arguments) in [
            (
                "bifrost.list_tables",
                serde_json::json!({"unexpected": true}),
            ),
            (
                "bifrost.describe_table",
                serde_json::json!({"namespace": "bifrost.bifrost"}),
            ),
        ] {
            let error = client
                .call_tool(
                    CallToolRequestParams::new(tool).with_arguments(
                        arguments
                            .as_object()
                            .expect("fixture arguments are objects")
                            .clone(),
                    ),
                )
                .await
                .expect_err(tool);
            assert!(
                matches!(error, ServiceError::McpError(ref error) if error.code == ErrorCode::INVALID_PARAMS),
                "{tool}: {error}"
            );
        }

        let cases = [
            (
                "malformed sql",
                serde_json::json!({"sql": "not valid sql at all"}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "multiple statements",
                serde_json::json!({"sql": format!("SELECT id FROM {table}; SELECT 1")}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "non-SELECT sql",
                serde_json::json!({"sql": format!("DELETE FROM {table}")}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "unknown table",
                serde_json::json!({"sql": "SELECT id FROM bifrost.bifrost.absent_table"}),
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
            ),
            (
                "unknown field",
                serde_json::json!({"sql": format!("SELECT t.valeu FROM {table} t")}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "unknown field in a join",
                serde_json::json!({"sql": format!(
                    "SELECT t.valeu, t.valeu AS again FROM {table} t JOIN {table} u ON t.id = u.id \
                     JOIN bifrost.verification.results v ON v.result_id = u.value"
                )}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "unsupported shape",
                serde_json::json!({"sql": format!("SELECT evil_udf(value) FROM {table}")}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "type mismatch",
                serde_json::json!({"sql": format!("SELECT value + 1 AS n FROM {table}")}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "ambiguous reference",
                serde_json::json!({"sql": format!(
                    "SELECT id FROM {table} a JOIN {table} b ON a.id = b.id"
                )}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
        ];
        for (case, arguments, code) in cases {
            let refusal = problem(client.call_tool(query(arguments)).await?)?;
            assert_eq!(
                refusal["code"],
                serde_json::json!(code),
                "{case}: {refusal}"
            );
            let detail = refusal["detail"].as_str().unwrap_or_default();
            if case.starts_with("unknown field") {
                assert!(
                    detail.contains("No field named t.valeu. Did you mean 't.value'?"),
                    "{case} carries the planner's suggestion: {refusal}"
                );
            }
            if case == "type mismatch" {
                assert!(
                    detail.contains("Cannot coerce arithmetic expression Utf8View + Int64"),
                    "{case} carries the planner's detail: {refusal}"
                );
            }
            if case == "ambiguous reference" {
                assert!(
                    detail.contains("Ambiguous reference to unqualified field id"),
                    "{case} carries the planner's detail: {refusal}"
                );
            }
            if case == "unsupported shape" {
                assert!(
                    detail.contains("evil_udf"),
                    "{case} names the unknown function: {refusal}"
                );
            }
            for field in [
                "code",
                "status",
                "title",
                "detail",
                "remediation",
                "details",
            ] {
                assert!(
                    !refusal[field].is_null(),
                    "{case} must carry a repairable `{field}`: {refusal}"
                );
            }
            assert!(
                refusal.get("rows").is_none() && refusal.get("columns").is_none(),
                "{case} must carry no result payload: {refusal}"
            );
        }

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent's scalar, `IN`, and correlated `EXISTS` subqueries over a live
    /// table, including one correlated on the managed `run_id`, answer exactly
    /// like their equivalent joins.
    ///
    /// Every row of the fixture is still unsealed in Scribe, so each query
    /// reads the live tail; the scalar subquery's filter must stay on the
    /// leader beside the subquery it reads.
    ///
    /// # Errors
    ///
    /// Returns fixture, transport, tool-call, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when a subquery fails or disagrees with its join.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn live_table_subqueries_answer_like_joins() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let (table, token) = server.prepare_oracle_query_fixture(true).await?;
        let client = ()
            .serve_with_lifecycle(
                transport(&server, ResolvedCredential::BearerToken(token.into()), None)?,
                discover(),
            )
            .await?;

        for (subquery, join, expected) in [
            (
                format!(
                    "SELECT id FROM {table} WHERE id = \
                     (SELECT id FROM {table} ORDER BY id DESC LIMIT 1)"
                ),
                format!(
                    "SELECT a.id FROM {table} a JOIN \
                     (SELECT MAX(id) AS id FROM {table}) b ON a.id = b.id"
                ),
                serde_json::json!([[3]]),
            ),
            (
                format!(
                    "SELECT id FROM {table} WHERE id IN \
                     (SELECT id FROM {table} WHERE value <> 'second') ORDER BY id"
                ),
                format!(
                    "SELECT a.id FROM {table} a JOIN {table} b ON a.id = b.id \
                     WHERE b.value <> 'second' ORDER BY a.id"
                ),
                serde_json::json!([[1], [3]]),
            ),
            (
                format!(
                    "SELECT a.id FROM {table} a WHERE EXISTS \
                     (SELECT 1 FROM {table} b WHERE b.id = a.id + 1) ORDER BY a.id"
                ),
                format!(
                    "SELECT a.id FROM {table} a JOIN {table} b ON b.id = a.id + 1 \
                     ORDER BY a.id"
                ),
                serde_json::json!([[1], [2]]),
            ),
            (
                format!(
                    "SELECT a.id FROM {table} a WHERE EXISTS \
                     (SELECT 1 FROM {table} b WHERE b.run_id = a.run_id AND b.id <> a.id) \
                     ORDER BY a.id"
                ),
                format!(
                    "SELECT DISTINCT a.id FROM {table} a JOIN {table} b \
                     ON b.run_id = a.run_id AND b.id <> a.id ORDER BY a.id"
                ),
                serde_json::json!([[1], [2]]),
            ),
        ] {
            for sql in [&subquery, &join] {
                let result = structured(
                    client
                        .call_tool(query(serde_json::json!({"sql": sql, "max_rows": 10})))
                        .await?,
                )?;
                assert_eq!(result["rows"], expected, "{sql}: {result}");
            }
        }

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent explains a bound read before running it, then analyzes it.
    ///
    /// Plain `EXPLAIN` answers with the logical and physical plans without
    /// executing; `EXPLAIN ANALYZE` executes the same SELECT and answers with
    /// its plan and operator metrics; an explained mutation stays invalid.
    ///
    /// # Errors
    ///
    /// Returns fixture, transport, tool-call, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when a plan kind, plan text, or refusal code differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_explains_and_analyzes_a_bound_read() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let fixture = seed_query_fixture(&server, "mcp-explain").await?;
        let table = &fixture.table;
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
        let select = format!("SELECT id FROM {table} WHERE id >= $1 ORDER BY id");

        let explained = structured(
            client
                .call_tool(query(
                    serde_json::json!({"sql": format!("EXPLAIN {select}"), "params": [2]}),
                ))
                .await?,
        )?;
        let analyzed = structured(
            client
                .call_tool(query(
                    serde_json::json!({"sql": format!("EXPLAIN ANALYZE {select}"), "params": [2]}),
                ))
                .await?,
        )?;

        assert_eq!(explained["columns"][0]["name"], "plan_type", "{explained}");
        assert_eq!(explained["columns"][1]["name"], "plan", "{explained}");
        assert_eq!(explained["rows"][0][0], "logical_plan", "{explained}");
        assert_eq!(explained["rows"][1][0], "physical_plan", "{explained}");
        assert!(
            explained["rows"][0][1]
                .as_str()
                .unwrap_or_default()
                .contains(table.as_str()),
            "{explained}"
        );
        assert_eq!(analyzed["rows"][0][0], "Plan with Metrics", "{analyzed}");
        assert!(
            analyzed["rows"][0][1]
                .as_str()
                .unwrap_or_default()
                .contains("output_rows="),
            "{analyzed}"
        );
        let refusal = problem(
            client
                .call_tool(query(
                    serde_json::json!({"sql": format!("EXPLAIN DELETE FROM {table}")}),
                ))
                .await?,
        )?;
        assert_eq!(
            refusal["code"], "WYRD_VALA_400_QUERY_INVALID_SQL",
            "{refusal}"
        );

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A settled Oracle query owns none of the resources it borrowed.
    const RELEASED: BifrostQueryResourceSnapshot = BifrostQueryResourceSnapshot {
        admission_slots: 0,
        memory_bytes: 0,
        peer_slots: 0,
    };

    /// An agent debugging a trace reads it once, completely, and can call it off.
    ///
    /// This is the whole interactive contract in one path: the agent discovers
    /// the tool, describes the table it will read, gets exactly one settled
    /// result with its columns projected once and its rows positional, and can
    /// abandon a running read without leaving Oracle holding admission, memory,
    /// peer work, or a tail fence. The two ceilings are proven on the same
    /// server because an agent that cannot bound its own read is one bad
    /// `SELECT` away from the failure this tool exists to prevent — and a
    /// bounded refusal must never arrive as a shorter success.
    ///
    /// # Errors
    ///
    /// Returns setup, ingestion, MCP transport, query, or settlement failures.
    ///
    /// # Panics
    ///
    /// Panics when the spans table or query tool is not discoverable, the
    /// described table lacks `name` or `status_code`, the bounded read errors
    /// or returns other columns, rows, query class, outcome, or row count, or
    /// carries a freshness field, either ceiling does not refuse with
    /// `WYRD_VALA_413_QUERY_RESULT_TOO_LARGE` and no rows, or the cancelled
    /// query does not release every admission, byte, and peer slot.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_debugs_otel_error_trace_through_mcp() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let bootstrap = server
            .bootstrap_service("mcp-query-trace", &["admin"])
            .await?;
        let token = server
            .exchange_api_key(
                bootstrap
                    .api_key()
                    .ok_or("trace journey requires a service key")?,
            )
            .await?;
        let now = chrono::Utc::now();
        let start = now
            .timestamp_nanos_opt()
            .ok_or("current time fits nanoseconds")?;
        let spans: Vec<_> = [
            ("0011223344556677", "healthy-span", 1),
            ("8899aabbccddeeff", "error-span", 2),
        ]
        .into_iter()
        .map(|(span_id, name, status)| {
            serde_json::json!({
                "traceId": "00112233445566778899aabbccddeeff",
                "spanId": span_id,
                "name": name,
                "kind": 2,
                "startTimeUnixNano": start.to_string(),
                "endTimeUnixNano": (start + 1_000_000).to_string(),
                "status": {"code": status},
            })
        })
        .collect();
        // Ingestion rides the same first-party client the MCP transport is
        // built from, so this journey writes no Wyrd header of its own.
        let _: serde_json::Value = client(
            &server,
            ResolvedCredential::BearerToken(token.clone().into()),
        )?
        .request_json(
            reqwest::Method::POST,
            "/v1/traces",
            Some(&serde_json::json!({"resourceSpans": [{
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "mcp-query-trace"}}]},
                "scopeSpans": [{"spans": spans}],
            }]})),
        )
        .await
        .map_err(|error| format!("OTLP ingestion failed: {error}"))?;
        server.flush_bifrost().await?;
        let table = "bifrost.traces.spans";
        let client = ()
            .serve_with_lifecycle(
                transport(&server, ResolvedCredential::BearerToken(token.into()), None)?,
                discover(),
            )
            .await?;

        let listed = structured(
            client
                .call_tool(CallToolRequestParams::new("bifrost.list_tables"))
                .await?,
        )?;
        assert!(
            listed["tables"]
                .as_array()
                .ok_or("tables is an array")?
                .iter()
                .any(|table| table["namespace"] == "bifrost.traces" && table["name"] == "spans"),
            "the agent discovers actual OTEL spans: {listed}"
        );

        let name = "spans";
        assert!(
            client
                .list_all_tools()
                .await?
                .iter()
                .any(|tool| tool.name == "bifrost.query"),
            "the agent discovers the query tool before using it"
        );
        let described = structured(
            client
                .call_tool(
                    CallToolRequestParams::new("bifrost.describe_table").with_arguments(
                        serde_json::json!({"namespace": "bifrost.traces", "name": name})
                            .as_object()
                            .ok_or("describe arguments are an object")?
                            .clone(),
                    ),
                )
                .await?,
        )?;
        assert_eq!(described["entry"]["name"], serde_json::json!(name));

        let fields = described["user_fields"]
            .as_array()
            .ok_or("describe returns user fields")?;
        for name in ["name", "status_code"] {
            assert!(
                fields.iter().any(|field| field["name"] == name),
                "trace field {name} is discoverable: {described}"
            );
        }

        // One bounded read-only trace query returns one complete result. The
        // canonical span ledger stores the OTLP status as its numeric
        // `status_code` and the start instant as the nanosecond timestamp
        // `start_time_unix_nano`, the table's time column, so the window binds
        // nanosecond instants.
        let minute_nanos = 60_000_000_000_i64;
        let lower = start - minute_nanos;
        let upper = start + minute_nanos;
        let sql = format!(
            "SELECT name, status_code FROM {table} WHERE status_code = 2 AND start_time_unix_nano >= to_timestamp_nanos({lower}) AND start_time_unix_nano < to_timestamp_nanos({upper})"
        );
        let result = client
            .call_tool(query(serde_json::json!({"sql": sql, "max_rows": 10})))
            .await?;
        assert_ne!(
            result.is_error,
            Some(true),
            "a bounded trace read succeeds: {:?}",
            result.structured_content
        );
        let content = structured(result)?;
        assert_eq!(
            content["columns"],
            serde_json::json!([
                {"name": "name", "data_type": "Utf8", "nullable": false},
                {"name": "status_code", "data_type": "Int32", "nullable": true},
            ]),
            "columns are projected exactly once, in schema order"
        );
        assert_eq!(
            content["rows"],
            serde_json::json!([["error-span", 2]]),
            "rows are positional arrays carrying the selected trace"
        );
        assert_eq!(
            content["terminal"]["query_class"],
            serde_json::json!("interactive"),
            "Oracle owns path selection and chose Interactive: {content}"
        );
        assert_eq!(content["terminal"]["outcome"], serde_json::json!("success"));
        assert!(
            content["terminal"].get("freshness").is_none(),
            "the terminal carries no freshness field: {content}"
        );
        assert_eq!(content["terminal"]["row_count"], serde_json::json!(1));

        // Both ceilings refuse rather than truncate.
        for (case, arguments) in [
            (
                "row ceiling",
                serde_json::json!({"sql": format!("SELECT name, status_code FROM {table}"), "max_rows": 1}),
            ),
            (
                "byte ceiling",
                serde_json::json!({"sql": format!("SELECT name, status_code FROM {table}"), "max_bytes": 1}),
            ),
        ] {
            let refusal = problem(client.call_tool(query(arguments)).await?)?;
            assert_eq!(
                refusal["code"],
                serde_json::json!("WYRD_VALA_413_QUERY_RESULT_TOO_LARGE"),
                "{case}: {refusal}"
            );
            assert!(
                refusal.get("rows").is_none() && refusal.get("columns").is_none(),
                "{case} returns no truncated result: {refusal}"
            );
        }

        // An abandoned read settles in Oracle before the tool returns.
        let observer = vala_bifrost_redux::oracle::query_lifecycle_observer_for_test();
        let settled_target = observer.completed().saturating_add(1);
        server.stall_next_query_after_schema();
        let handle = client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(query(
                    serde_json::json!({"sql": format!("SELECT name, status_code FROM {table}")}),
                ))),
                PeerRequestOptions::no_options(),
            )
            .await?;
        let query_id = server.wait_query_schema_stall().await?;
        handle.cancel(None).await?;
        tokio::time::timeout(
            Duration::from_secs(5),
            observer.wait_for_at_least(settled_target),
        )
        .await
        .map_err(|_| "the abandoned query never recorded a settled lifecycle")?;
        assert_eq!(
            server
                .wait_bifrost_query_resources_released(&query_id, RELEASED)
                .await?,
            RELEASED,
            "a cancelled query returns every admission, byte, peer slot, and tail fence"
        );

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent answers a complete GenAI incident question over the three
    /// canonical signal ledgers.
    ///
    /// This is the agent-surface half of the canonical journey: nothing is
    /// seeded through a private seam, the dataset arrives through the public
    /// Arrow batch door, and every answer is read back through `bifrost.query`
    /// SQL — the trace hierarchy, the promoted GenAI token aggregate, the log
    /// correlated to the span that failed, and one metric aggregate.
    ///
    /// # Errors
    ///
    /// Returns fixture, transport, tool-call, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when the span hierarchy, the GenAI token aggregate, the
    /// log-to-span correlation, or the per-kind metric aggregate returns other
    /// rows, the metric read is not a success, or the authorized reader does
    /// not see the root span's structured GenAI attributes.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_reads_canonical_trace_genai_logs_and_metrics_through_sql()
    -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let seeded = fixture::seed_canonical_signals(&server, "mcp-canonical-signals").await?;
        let scope = seeded.scope.as_str();
        let client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(seeded.token.clone().into()),
                    None,
                )?,
                discover(),
            )
            .await?;

        let hierarchy = structured(
            client
                .call_tool(query(serde_json::json!({
                    "sql": format!(
                        "SELECT name, gen_ai_operation_name, status_code, \
                         CAST(CASE WHEN parent_span_id IS NULL THEN 1 ELSE 0 END AS BIGINT) \
                         AS is_root FROM bifrost.traces.spans WHERE scope_name = '{scope}' \
                         ORDER BY start_time_unix_nano"
                    ),
                    "max_rows": 10,
                })))
                .await?,
        )?;
        assert_eq!(
            hierarchy["rows"],
            serde_json::json!([
                ["chat claude-opus-5", "chat", 1, 1],
                ["execute_tool search", "execute_tool", 2, 0],
            ]),
            "the agent reads the parent GenAI span and the tool span it made"
        );

        let tokens = structured(
            client
                .call_tool(query(serde_json::json!({
                    "sql": format!(
                        "SELECT CAST(SUM(gen_ai_usage_input_tokens) AS BIGINT) AS input_tokens, \
                         CAST(SUM(gen_ai_usage_output_tokens) AS BIGINT) AS output_tokens, \
                         CAST(COUNT(*) AS BIGINT) AS spans FROM bifrost.traces.spans \
                         WHERE scope_name = '{scope}' AND gen_ai_request_model = '{model}'",
                        model = fixture::MODEL,
                    ),
                    "max_rows": 10,
                })))
                .await?,
        )?;
        assert_eq!(
            tokens["rows"],
            serde_json::json!([[fixture::INPUT_TOKENS + 64, fixture::OUTPUT_TOKENS + 16, 2]]),
            "promoted GenAI token columns aggregate for one model"
        );

        let correlated = structured(
            client
                .call_tool(query(serde_json::json!({
                    "sql": format!(
                        "SELECT l.severity_text, l.event_name, s.name AS span_name \
                         FROM bifrost.logs.records l JOIN bifrost.traces.spans s \
                         ON l.trace_id = s.trace_id AND l.span_id = s.span_id \
                         WHERE l.scope_name = '{scope}'"
                    ),
                    "max_rows": 10,
                })))
                .await?,
        )?;
        assert_eq!(
            correlated["rows"],
            serde_json::json!([["ERROR", "tool.retry.exhausted", "execute_tool search"]]),
            "the error log correlates to the span that failed"
        );

        let metrics = structured(
            client
                .call_tool(query(serde_json::json!({
                    "sql": format!(
                        "SELECT metric_type, \
                         CAST(SUM(COALESCE(int_value, 0)) AS BIGINT) AS ints, \
                         CAST(SUM(COALESCE(histogram_count, 0)) AS BIGINT) AS observations \
                         FROM bifrost.metrics.points WHERE scope_name = '{scope}' \
                         GROUP BY metric_type ORDER BY metric_type"
                    ),
                    "max_rows": 10,
                })))
                .await?,
        )?;
        assert_eq!(
            metrics["rows"],
            serde_json::json!([
                ["gauge", 0, 0],
                ["histogram", 0, fixture::HISTOGRAM_COUNT],
                ["sum", fixture::COUNTER_VALUE, 0],
            ]),
            "each metric kind aggregates over its own value column"
        );
        assert_eq!(metrics["terminal"]["outcome"], serde_json::json!("success"));

        // GenAI messages are ordinary trace-span columns governed by table RBAC.
        let payload_sql = format!(
            "SELECT attributes FROM bifrost.traces.spans \
             WHERE scope_name = '{scope}' AND parent_span_id IS NULL"
        );
        let reader = agent_with_permissions(
            &server,
            "mcp_canonical_reader",
            &[wyrd_runtime::Permission::bifrost_query_read()],
        )
        .await?;
        let messages = structured(
            reader
                .call_tool(query(serde_json::json!({"sql": payload_sql})))
                .await?,
        )?;
        // The tool renders a Variant cell as its JSON value.
        assert_eq!(
            messages["rows"][0][0],
            fixture::root_span_attributes(),
            "an authorized agent reads the structured GenAI messages"
        );
        reader.cancel().await?;

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent reads built-in Variant and Struct payloads as JSON values.
    ///
    /// The canonical span fixture stores Variant attribute collections and
    /// Struct events. Through `bifrost.query` an agent reads `->>` text, `->`
    /// and whole Variant cells as JSON values, a Struct child by exact field
    /// access, a Variant nested in a Struct, and parsed integers beyond 2^53
    /// and at `u64::MAX` exactly; invalid JSON in `parse_json` is a query
    /// execution failure and `try_parse_json` is null.
    ///
    /// # Errors
    ///
    /// Returns fixture, transport, tool-call, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when a value renders differently or the invalid-JSON query is
    /// not refused with `WYRD_VALA_500_QUERY_EXECUTION_FAILED`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn builtin_variant_and_struct_payloads_are_queryable() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let seeded = fixture::seed_canonical_signals(&server, "mcp-variant-payloads").await?;
        let parent = format!(
            "FROM bifrost.traces.spans WHERE scope_name = '{}' AND parent_span_id IS NULL",
            seeded.scope
        );
        let client = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(seeded.token.clone().into()),
                    None,
                )?,
                discover(),
            )
            .await?;

        let payloads = structured(
            client
                .call_tool(query(serde_json::json!({
                    "sql": format!(
                        "SELECT attributes ->> 'gen_ai.input.messages' AS input_messages, \
                         attributes -> 'absent' AS absent, attributes, \
                         events[1]['name'] AS event_name, \
                         events[1]['attributes'] ->> 'gen_ai.finish_reason' AS finish_reason, \
                         parse_json('{{\"n\": 9007199254740993, \"u\": 18446744073709551615}}') AS parsed, \
                         try_parse_json('{{bad') AS lenient {parent}"
                    ),
                    "max_rows": 10,
                })))
                .await?,
        )?;
        assert_eq!(
            payloads["rows"],
            serde_json::json!([[
                fixture::INPUT_MESSAGES,
                null,
                fixture::root_span_attributes(),
                fixture::EVENT_NAME,
                "stop",
                {"n": 9_007_199_254_740_993_i64, "u": u64::MAX},
                null,
            ]]),
            "Variant cells render as their JSON values and Struct access stays exact"
        );

        let invalid = client
            .call_tool(query(serde_json::json!({
                "sql": format!("SELECT parse_json('{{bad') AS v {parent}"),
            })))
            .await?;
        assert_eq!(
            problem(invalid)?["code"],
            serde_json::json!("WYRD_VALA_500_QUERY_EXECUTION_FAILED"),
            "invalid JSON in parse_json is a query execution failure"
        );

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// Sums the Oracle scan counters one telemetry window recorded.
    ///
    /// Returns the files and bytes the Oracle readers scanned, which stay zero
    /// for a query refused before any provider reads storage.
    fn oracle_scans(delta: &BifrostTelemetryDelta) -> (f64, f64) {
        let sum = |family: &str| -> f64 {
            delta
                .metrics
                .iter()
                .filter(|sample| sample.family == family)
                .map(|sample| sample.value)
                .sum()
        };
        (
            sum("oracle_query_files_scanned_total"),
            sum("oracle_query_bytes_scanned_total"),
        )
    }

    /// An agent without gateway payload authority cannot read any leaf of a
    /// sensitive Variant column, and the refusal happens before any read.
    ///
    /// A real gateway call is captured into `bifrost.gateway.calls`. An agent
    /// holding payload-read authority reads `request_payload ->> 'model'`, and
    /// an agent holding only query read reads `call_id`; both scan storage.
    /// The query-only agent is then refused every shape that reaches a
    /// payload leaf: a `->>` projection, a `->` chain, a predicate-only use,
    /// and `to_json` of the response payload. Each refusal is
    /// `WYRD_VALA_403_QUERY_FORBIDDEN` with no rows, and its telemetry window
    /// records no scanned file or byte.
    ///
    /// # Errors
    ///
    /// Returns server, capture, MCP transport, telemetry, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when a permitted read fails or scans nothing, or a payload read
    /// without authority is not refused before any scan.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn sensitive_variant_leaf_is_denied_before_io() -> Result<(), McpJourneyError> {
        let (_telemetry_guard, telemetry) = shared_process_telemetry_for_test()?;
        let gateway = GatewayCapture::start().await?;
        gateway.capture_call().await?;
        // Capture is staged on the Scribe outbox after each call returns;
        // flush only once both calls (the answered one and the refused one)
        // are staged, so the flush settles them into storage and the
        // permitted reads below come from storage rather than the live tail.
        // Each test is its own process, so the absolute count is this test's.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while telemetry
            .snapshot()?
            .iter()
            .filter(|sample| {
                sample.family == "wyrd_gateway_capture_total"
                    && sample.labels.get("outcome").map(String::as_str) == Some("staged")
            })
            .map(|sample| sample.value)
            .sum::<f64>()
            < 2.0
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "both gateway calls are staged within 30 s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        gateway.server.flush_bifrost().await?;
        let server = &gateway.server;
        let payload_reader = agent_with_permissions(
            server,
            "payload_reader",
            &[
                Permission::bifrost_query_read(),
                Permission::gateway_payload_read(),
            ],
        )
        .await?;
        let metadata_reader = agent_with_permissions(
            server,
            "metadata_reader",
            &[Permission::bifrost_query_read()],
        )
        .await?;

        for (case, agent, sql) in [
            (
                "payload leaf with authority",
                &payload_reader,
                "SELECT request_payload ->> 'model' AS model FROM bifrost.gateway.calls \
                 WHERE request_payload ->> 'model' IS NOT NULL",
            ),
            (
                "metadata without payload authority",
                &metadata_reader,
                "SELECT call_id FROM bifrost.gateway.calls",
            ),
        ] {
            let window = telemetry.checkpoint()?;
            let result = structured(
                agent
                    .call_tool(query(serde_json::json!({"sql": sql})))
                    .await?,
            )?;
            let (files, bytes) = oracle_scans(&telemetry.delta_since(&window)?);
            assert!(
                result["rows"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty()),
                "{case} returns the captured call: {result}"
            );
            assert!(
                files > 0.0 && bytes > 0.0,
                "{case} reads storage: {files} files, {bytes} bytes"
            );
        }

        for (case, sql) in [
            (
                "->> projection",
                "SELECT request_payload ->> 'model' AS model FROM bifrost.gateway.calls",
            ),
            (
                "-> chain",
                "SELECT to_json(request_payload -> 'messages' -> 0) AS first FROM bifrost.gateway.calls",
            ),
            (
                "predicate only",
                "SELECT call_id FROM bifrost.gateway.calls \
                 WHERE request_payload ->> 'model' = 'openai/gpt-4o'",
            ),
            (
                "to_json of the response",
                "SELECT to_json(response_payload) AS body FROM bifrost.gateway.calls",
            ),
        ] {
            let window = telemetry.checkpoint()?;
            let refusal = problem(
                metadata_reader
                    .call_tool(query(serde_json::json!({"sql": sql})))
                    .await?,
            )?;
            let (files, bytes) = oracle_scans(&telemetry.delta_since(&window)?);
            assert_eq!(
                refusal["code"],
                serde_json::json!("WYRD_VALA_403_QUERY_FORBIDDEN"),
                "{case}: {refusal}"
            );
            assert!(
                refusal.get("rows").is_none(),
                "{case} returns no rows: {refusal}"
            );
            assert_eq!(
                (files, bytes),
                (0.0, 0.0),
                "{case} is refused before any read"
            );
        }

        payload_reader.cancel().await?;
        metadata_reader.cancel().await?;
        gateway.server.shutdown().await?;
        Ok(())
    }

    /// The retired verification contracts are unknown to an agent: a stale
    /// `evals` role cannot obtain a token, no tool names the retired Eval
    /// workflow, and a stale development registration of
    /// `bifrost.eval.result_items` is listed nowhere and refused for describe and
    /// query exactly as a never-existing namespace is, while the current table
    /// still answers.
    ///
    /// # Errors
    ///
    /// Returns fixture, SQL, transport, tool-call, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when a retired contract is accepted, a refusal differs from the
    /// never-existing namespace's, or the current table does not answer.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn retired_verification_contracts_are_refused() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let fixture = seed_query_fixture(&server, "mcp-retired").await?;
        for action in ["run", "invoke"] {
            let role = format!("evals_{action}");
            server
                .seed_role(
                    &role,
                    &[serde_json::json!({"resource": "evals", "action": action, "scope": "all"})],
                )
                .await?;
            let stale = server.bootstrap_service(&role, &[&role]).await?;
            assert!(
                server
                    .exchange_api_key(stale.api_key().ok_or("a service carries a key")?)
                    .await
                    .is_err(),
                "a stale {role} grant obtains no token"
            );
        }

        let mut conn = server.tenant_conn_for(server.data_tenant_id()).await?;
        let stale = sqlx::query(
            "INSERT INTO vala.bifrost_tables (data_tenant_id,table_uid,fqn,fingerprint,status,\
             physical_layout,origin,sub_principal_id,act_principal_id) \
             SELECT data_tenant_id,decode(md5(fqn),'hex'),'bifrost.eval.result_items',fingerprint,\
             status,physical_layout,origin,sub_principal_id,act_principal_id \
             FROM vala.bifrost_tables WHERE fqn = $1",
        )
        .bind(&fixture.table)
        .execute(&mut **conn.transaction())
        .await?;
        conn.commit().await?;
        assert_eq!(stale.rows_affected(), 1, "the stale registration seeds");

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
        assert!(
            tools.iter().all(|tool| !tool
                .name
                .split(['.', '_'])
                .any(|word| word == "eval" || word == "evals")),
            "no tool names the retired Eval workflow"
        );
        let listed = structured(
            client
                .call_tool(CallToolRequestParams::new("bifrost.list_tables"))
                .await?,
        )?;
        assert!(
            listed["tables"]
                .as_array()
                .ok_or("list_tables returns a tables array")?
                .iter()
                .all(|table| table["namespace"] != "bifrost.eval"),
            "a stale registration is never listed: {listed}"
        );
        for name in ["result_items", "observations"] {
            let mut refusals = Vec::new();
            for namespace in ["bifrost.eval", "bifrost.absent"] {
                let described = client
                    .call_tool(
                        CallToolRequestParams::new("bifrost.describe_table").with_arguments(
                            serde_json::json!({"namespace": namespace, "name": name})
                                .as_object()
                                .ok_or("describe arguments are an object")?
                                .clone(),
                        ),
                    )
                    .await;
                let described = match described {
                    Ok(result) => problem(result)?["code"].clone(),
                    Err(error) => serde_json::json!(error.to_string().replace(namespace, "_")),
                };
                let queried = problem(
                    client
                        .call_tool(query(
                            serde_json::json!({"sql": format!("SELECT * FROM {namespace}.{name}")}),
                        ))
                        .await?,
                )?;
                assert!(
                    queried.get("rows").is_none(),
                    "{namespace}.{name}: {queried}"
                );
                refusals.push((described, queried["code"].clone()));
            }
            assert_eq!(refusals[0], refusals[1], "{name}");
        }
        structured(
            client
                .call_tool(query(
                    serde_json::json!({"sql": format!("SELECT * FROM {}", fixture.table)}),
                ))
                .await?,
        )?;

        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent checks a `WHERE` filter with `bifrost.validate_predicate`
    /// before using it.
    ///
    /// A predicate over the table's own columns comes back normalized;
    /// another shape, an unknown column, or one past 8 KiB is invalid SQL;
    /// malformed arguments are MCP invalid params; a table outside the
    /// agent's grant is refused without naming its columns; gateway payload
    /// columns need the payload grant; another tenant cannot see the table.
    ///
    /// # Errors
    ///
    /// Returns fixture, MCP, or shutdown failures.
    ///
    /// # Panics
    ///
    /// Panics when an outcome differs from the one described.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn predicates_are_typed_bounded_and_tenant_scoped() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let fixture = seed_query_fixture(&server, "mcp-predicates").await?;
        let (namespace, name) = fixture
            .table
            .rsplit_once('.')
            .ok_or("the fixture table is qualified")?;
        let admin = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(fixture.token.clone().into()),
                    None,
                )?,
                discover(),
            )
            .await?;
        let validate = |namespace: &str, name: &str, expression: &str| {
            CallToolRequestParams::new("bifrost.validate_predicate").with_arguments(
                serde_json::json!({"namespace": namespace, "name": name, "expression": expression})
                    .as_object()
                    .expect("arguments are an object")
                    .clone(),
            )
        };

        for (expression, normalized) in [
            ("id >= 2 and value like 'b%'", "id >= 2 AND value LIKE 'b%'"),
            (
                "value in ('a', 'b') or id is null",
                "value IN ('a', 'b') OR id IS NULL",
            ),
            ("", ""),
        ] {
            let result = structured(
                admin
                    .call_tool(validate(namespace, name, expression))
                    .await?,
            )?;
            assert_eq!(
                result,
                serde_json::json!({ "expression": normalized }),
                "{expression}"
            );
        }
        let over = format!("value = '{}'", "x".repeat(8 * 1024));
        for expression in [
            "id = 1; DELETE FROM t",
            "id IN (SELECT id FROM bifrost.traces.spans)",
            "id = $1",
            "id = 1 /* c */",
            "verdict = 'passed'",
            over.as_str(),
        ] {
            let refusal = problem(
                admin
                    .call_tool(validate(namespace, name, expression))
                    .await?,
            )?;
            assert_eq!(
                refusal["code"], "WYRD_VALA_400_QUERY_INVALID_SQL",
                "{expression}"
            );
        }
        for arguments in [
            serde_json::json!({"namespace": namespace, "name": name}),
            serde_json::json!({"namespace": namespace, "name": name, "expression": "id = 1", "sql": "x"}),
        ] {
            let error = admin
                .call_tool(
                    CallToolRequestParams::new("bifrost.validate_predicate").with_arguments(
                        arguments
                            .as_object()
                            .expect("arguments are an object")
                            .clone(),
                    ),
                )
                .await
                .expect_err("malformed arguments are refused");
            assert!(
                matches!(error, ServiceError::McpError(ref error) if error.code == ErrorCode::INVALID_PARAMS),
                "{error}"
            );
        }

        let logs_only: Permission = serde_json::from_value(serde_json::json!({
            "resource": "bifrost_query",
            "action": "read",
            "scope": { "bifrost": { "schema": { "catalog": "bifrost", "schema": "logs" } } },
        }))?;
        let scoped = agent_with_permissions(&server, "mcp_logs_reader", &[logs_only]).await?;
        structured(
            scoped
                .call_tool(validate("bifrost.logs", "records", "severity_number >= 17"))
                .await?,
        )?;
        let refusal = problem(
            scoped
                .call_tool(validate(namespace, name, "valeu = 'a'"))
                .await?,
        )?;
        assert_eq!(refusal["code"], "WYRD_VALA_403_QUERY_FORBIDDEN");
        let text = refusal.to_string();
        assert!(!text.contains("value") && !text.contains("valeu"), "{text}");

        let metadata = agent_with_permissions(
            &server,
            "mcp_predicate_metadata",
            &[Permission::bifrost_query_read()],
        )
        .await?;
        let payload = agent_with_permissions(
            &server,
            "mcp_predicate_payload",
            &[
                Permission::bifrost_query_read(),
                Permission::gateway_payload_read(),
            ],
        )
        .await?;
        let on_payload = validate("bifrost.gateway", "calls", "request_payload IS NOT NULL");
        let refusal = problem(metadata.call_tool(on_payload.clone()).await?)?;
        assert_eq!(refusal["code"], "WYRD_VALA_400_QUERY_INVALID_SQL");
        structured(
            metadata
                .call_tool(validate("bifrost.gateway", "calls", "run_id IS NOT NULL"))
                .await?,
        )?;
        structured(payload.call_tool(on_payload).await?)?;

        let tenant = server.seed_tenant("mcp-predicates-other").await?;
        let other = server
            .bootstrap_service_in_tenant(tenant, "mcp_predicates_other", &["admin"])
            .await?;
        let other_token = server
            .exchange_api_key(other.api_key().ok_or("a service carries a key")?)
            .await?;
        let other = ()
            .serve_with_lifecycle(
                transport(
                    &server,
                    ResolvedCredential::BearerToken(other_token.into()),
                    None,
                )?,
                discover(),
            )
            .await?;
        let refusal = problem(other.call_tool(validate(namespace, name, "id = 1")).await?)?;
        assert_eq!(refusal["code"], "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND");

        for agent in [admin, scoped, metadata, payload, other] {
            agent.cancel().await?;
        }
        server.shutdown().await?;
        Ok(())
    }

    /// Connect one MCP client whose principal holds exactly `permissions`.
    ///
    /// # Errors
    ///
    /// Returns role-seeding, bootstrap, token-exchange, or transport failures.
    async fn agent_with_permissions(
        server: &WyrdTestServer,
        role: &str,
        permissions: &[wyrd_runtime::Permission],
    ) -> Result<rmcp::service::RunningService<rmcp::service::RoleClient, ()>, McpJourneyError> {
        server.seed_role(role, permissions).await?;
        let bootstrap = server.bootstrap_service(role, &[role]).await?;
        let token = server
            .exchange_api_key(bootstrap.api_key().ok_or("a service carries a key")?)
            .await?;
        Ok(()
            .serve_with_lifecycle(
                transport(server, ResolvedCredential::BearerToken(token.into()), None)?,
                discover(),
            )
            .await?)
    }
}
