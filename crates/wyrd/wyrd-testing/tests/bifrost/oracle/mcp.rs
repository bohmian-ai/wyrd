//! Tier-1 journey: an agent runs a distributed analytical query over MCP.
//!
//! Everything else in this binary drives Oracle through the typed public
//! surfaces. This module drives it the way an agent actually does — an `rmcp`
//! client against one pod's real `/mcp` endpoint on a live four-pod peer
//! topology — because that is the only path where discovery, the closed input
//! bounds, the single settled result, and Oracle's own path selection have to
//! agree at once. The MCP adapter contributes no plan hint, so an Analytical
//! result here is Oracle's decision reaching an agent unchanged.

use rmcp::model::{CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest};
use rmcp::service::PeerRequestOptions;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use wyrd_server_foundation::ServerTarget;
use wyrd_testing::WyrdTestServer;

use crate::peer_cluster::PeerCluster;
use crate::support::{JourneyError, await_baseline};

/// Pod index that plans, admits, and coordinates every query.
const COORDINATOR: usize = 0;

/// Pod indices that can only be reached as remote execution followers.
const PEER_FOLLOWERS: [usize; 2] = [1, 2];

/// Pod index that owns ingest and publication for the fixture tables.
const PEER_SCRIBE: usize = 3;

/// Rows written into each fixture table.
const FIXTURE_ROWS: i64 = 12;

/// Distinct `filter_key` groups the fixture rows fall into.
const FIXTURE_GROUPS: i64 = 3;

/// Exchange one provisioned API key for the bearer `/mcp` accepts.
///
/// The exchange runs over the pod's real public listener rather than in
/// process, so the credential an agent presents to MCP is one the deployment
/// actually issued.
///
/// # Errors
///
/// Returns the transport error, or a description when the pod serves no
/// public HTTP listener, the auth route refuses the key, or it answers with a
/// body that is not a token response.
async fn bearer(
    node: &WyrdTestServer,
    api_key: &secrecy::SecretString,
) -> Result<String, JourneyError> {
    use secrecy::ExposeSecret as _;

    let base_url = node
        .base_url()
        .ok_or("the pod serves no public HTTP listener")?;
    let response = reqwest::Client::new()
        .post(format!("{base_url}/auth/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", api_key.expose_secret()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(format!("token exchange failed with {status}: {body}").into());
    }
    let token: wyrd_spec::auth::TokenResponse = serde_json::from_str(&body)?;
    Ok(token.access_token.expose().to_owned())
}

/// Build one MCP client transport against a pod's `/mcp` endpoint.
///
/// Wyrd's public edge reads the caller's JWT from `x-wyrd-access-token`, not
/// from `Authorization`, so the journey attaches it the way every other Wyrd
/// client does.
///
/// # Errors
///
/// Returns an error when the pod serves no public HTTP listener or the bearer
/// cannot be encoded as a header value.
fn transport(
    node: &WyrdTestServer,
    bearer: &str,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, JourneyError> {
    let base_url = node
        .base_url()
        .ok_or("the pod serves no public HTTP listener")?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(format!("{base_url}/mcp"));
    config.allow_stateless = true;
    config.custom_headers.insert(
        http::HeaderName::from_static("x-wyrd-access-token"),
        http::HeaderValue::from_str(&format!("Bearer {bearer}"))?,
    );
    Ok(StreamableHttpClientTransport::with_client(
        reqwest::Client::new(),
        config,
    ))
}

/// The session-free lifecycle Wyrd's `/mcp` endpoint speaks.
fn discover() -> rmcp::ClientLifecycleMode {
    rmcp::ClientLifecycleMode::Discover {
        preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
    }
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

/// Read one tool call's structured content, failing on a tool-level error.
///
/// # Errors
///
/// Returns the structured Wyrd problem when the call reported `is_error`, and
/// a description when it carried no structured content at all.
fn structured(result: CallToolResult) -> Result<serde_json::Value, JourneyError> {
    let content = result
        .structured_content
        .ok_or("a Wyrd MCP tool returns structured content")?;
    if result.is_error == Some(true) {
        return Err(format!("tool call failed: {content}").into());
    }
    Ok(content)
}

/// Read the canonical Wyrd problem from a call that must have failed.
///
/// # Errors
///
/// Returns a description when the call succeeded or carried no problem.
fn problem(result: CallToolResult) -> Result<serde_json::Value, JourneyError> {
    let content = result
        .structured_content
        .ok_or("a failed Wyrd MCP tool returns its structured problem")?;
    if result.is_error != Some(true) {
        return Err(format!("tool call unexpectedly succeeded: {content}").into());
    }
    Ok(content)
}

mod pg_tests {
    use rmcp::ClientServiceExt as _;

    use super::{
        COORDINATOR, CallToolRequest, CallToolRequestParams, ClientRequest, FIXTURE_GROUPS,
        FIXTURE_ROWS, JourneyError, PEER_FOLLOWERS, PEER_SCRIBE, PeerCluster, PeerRequestOptions,
        ServerTarget, await_baseline, bearer, discover, problem, query, structured, transport,
    };

    /// An agent joins three tables it discovered and gets one Analytical result.
    ///
    /// # Panics
    ///
    /// Panics when the MCP analytical journey cannot be driven to its claims.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
    async fn agent_runs_three_table_analytical_query_through_mcp() {
        prove_analytical_mcp_journey()
            .await
            .expect("MCP analytical journey");
    }

    /// Drives discovery, the distributed join, both ceilings, repairs, and
    /// cancellation against one live four-pod peer topology.
    ///
    /// # Errors
    ///
    /// Returns the first claim that broke.
    ///
    /// # Panics
    /// Panics if a ceiling result precedes retained cleanup, ownership is not
    /// charged during the hold, or a refusal includes partial rows.
    async fn prove_analytical_mcp_journey() -> Result<(), JourneyError> {
        let mut cluster = PeerCluster::start(&[
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostIngest,
        ])
        .await?;
        let api_key = cluster
            .provision_public_api_key("mcp-analytical-agent")
            .await?;

        let tables: Vec<String> = (0..3)
            .map(|index| format!("mcp_join_{index}_{}", uuid::Uuid::now_v7().simple()))
            .collect();
        for table in &tables {
            cluster.register_table(PEER_SCRIBE, table).await?;
            cluster
                .ingest_rows(PEER_SCRIBE, table, 0, FIXTURE_ROWS, FIXTURE_GROUPS)
                .await?;
        }
        for index in [
            COORDINATOR,
            PEER_FOLLOWERS[0],
            PEER_FOLLOWERS[1],
            PEER_SCRIBE,
        ] {
            cluster.refresh_snapshot(index).await?;
        }

        let baseline: Vec<_> = [COORDINATOR, PEER_FOLLOWERS[0], PEER_FOLLOWERS[1]]
            .into_iter()
            .map(|index| Ok((index, cluster.ownership_snapshot(index)?)))
            .collect::<Result<_, JourneyError>>()?;
        let leases_before: Vec<u64> = PEER_FOLLOWERS
            .iter()
            .map(|index| Ok(cluster.graph_leases(*index)?.0))
            .collect::<Result<_, JourneyError>>()?;
        let polls_before = cluster.peer_body_polls();

        let token = bearer(cluster.server(COORDINATOR)?, &api_key).await?;
        let client =
            ().serve_with_lifecycle(transport(cluster.server(COORDINATOR)?, &token)?, discover())
                .await?;

        // The agent learns the three tables and their columns from the catalog
        // alone: nothing below names a column this discovery did not return.
        let listed = structured(
            client
                .call_tool(CallToolRequestParams::new("bifrost.list_tables"))
                .await?,
        )?;
        let listed_names: Vec<&str> = listed["tables"]
            .as_array()
            .ok_or("list_tables returns a tables array")?
            .iter()
            .filter_map(|table| table["name"].as_str())
            .collect();
        for table in &tables {
            if !listed_names.contains(&table.as_str()) {
                return Err(format!("{table} was not discoverable: {listed_names:?}").into());
            }
        }
        for table in &tables {
            let described = structured(
                client
                    .call_tool(
                        CallToolRequestParams::new("bifrost.describe_table").with_arguments(
                            serde_json::json!({"namespace": "bifrost.bifrost", "name": table})
                                .as_object()
                                .ok_or("describe arguments are an object")?
                                .clone(),
                        ),
                    )
                    .await?,
            )?;
            let columns: Vec<&str> = described["user_fields"]
                .as_array()
                .ok_or("describe returns the stored user field list")?
                .iter()
                .filter_map(|field| field["name"].as_str())
                .collect();
            if !columns.contains(&"filter_key") || !columns.contains(&"id") {
                return Err(format!("{table} did not describe its join keys: {columns:?}").into());
            }
        }

        // A bounded three-table equi-join with a fixed-width aggregation, and
        // no path selector of any kind.
        let join_sql = format!(
            "SELECT a.filter_key, COUNT(*) AS matched \
             FROM bifrost.bifrost.{0} a \
             JOIN bifrost.bifrost.{1} b ON a.filter_key = b.filter_key \
             JOIN bifrost.bifrost.{2} c ON a.filter_key = c.filter_key \
             GROUP BY a.filter_key ORDER BY a.filter_key",
            tables[0], tables[1], tables[2]
        );
        let joined = structured(
            client
                .call_tool(query(serde_json::json!({"sql": join_sql, "max_rows": 100})))
                .await?,
        )?;
        if joined["terminal"]["query_class"] != serde_json::json!("analytical") {
            return Err(format!("Oracle did not select Analytical: {joined}").into());
        }
        if joined["terminal"]["outcome"] != serde_json::json!("success") {
            return Err(
                format!("the analytical join did not settle successfully: {joined}").into(),
            );
        }
        let rows = joined["rows"]
            .as_array()
            .ok_or("a successful query returns positional rows")?;
        if rows.len() != usize::try_from(FIXTURE_GROUPS)? {
            return Err(format!("expected {FIXTURE_GROUPS} grouped rows, saw {rows:?}").into());
        }
        if joined["terminal"]["row_count"] != serde_json::json!(rows.len()) {
            return Err(format!("the terminal row count disagrees with the rows: {joined}").into());
        }
        let per_group = FIXTURE_ROWS / FIXTURE_GROUPS;
        let expected_matched = per_group * per_group * per_group;
        for row in rows {
            if row[1] != serde_json::json!(expected_matched) {
                return Err(format!("expected {expected_matched} matches per group: {row}").into());
            }
        }

        // Real remote stages ran on both followers; a leader-local rewrite
        // would have leased no follower graph and polled no peer body.
        for (offset, index) in PEER_FOLLOWERS.into_iter().enumerate() {
            let activated = cluster.graph_leases(index)?.0;
            if activated <= leases_before[offset] {
                return Err(format!(
                    "follower {index} leased no graph: {activated} activations, was {}",
                    leases_before[offset]
                )
                .into());
            }
        }
        let polls = cluster.peer_body_polls();
        if polls <= polls_before {
            return Err(
                format!("no peer body was polled: {polls} polls, was {polls_before}").into(),
            );
        }

        // A ceiling error remains pending through real cleanup, including a
        // Scribe ingress whose cancellation must reach its remote Oracle.
        for endpoint in [COORDINATOR, PEER_SCRIBE] {
            for (index, before) in &baseline {
                await_baseline(&cluster, *index, *before).await?;
            }
            let leader = if endpoint == COORDINATOR {
                COORDINATOR
            } else {
                baseline
                    .iter()
                    .map(|(index, _)| *index)
                    .min_by_key(|index| cluster.node_id(*index).as_uuid())
                    .ok_or("no Oracle candidate")?
            };
            let token = bearer(cluster.server(endpoint)?, &api_key).await?;
            let ingress =
                ().serve_with_lifecycle(transport(cluster.server(endpoint)?, &token)?, discover())
                    .await?;
            cluster.arm_cleanup_pause();
            let peer = ingress.peer().clone();
            let arguments =
                query(serde_json::json!({"sql": join_sql, "max_rows": 1, "deadline_ms": 15_000}));
            let result = tokio::spawn(async move { peer.call_tool(arguments).await });
            cluster.await_cleanup_paused().await?;
            tokio::time::sleep(std::time::Duration::from_millis(2_200)).await;
            let premature = result.is_finished();
            let held = cluster.ownership_snapshot(leader)?;
            cluster.release_cleanup_pause();
            let refusal =
                problem(tokio::time::timeout(std::time::Duration::from_secs(10), result).await???)?;
            for (index, before) in &baseline {
                await_baseline(&cluster, *index, *before).await?;
            }
            ingress.cancel().await?;
            assert!(
                !premature,
                "MCP final result preceded owner settlement at endpoint {endpoint}"
            );
            assert!(
                held.leader_graphs > 0 && held.root_query_active,
                "cleanup still owns its graph and grant"
            );
            assert_eq!(refusal["code"], "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE");
            assert!(refusal.get("rows").is_none() && refusal.get("columns").is_none());
        }

        // Repairs and both ceilings refuse before or instead of a partial result.
        for (case, arguments, code) in [
            (
                "malformed sql",
                serde_json::json!({"sql": "SELECT FROM WHERE"}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "unsupported statement",
                serde_json::json!({"sql": format!("DELETE FROM bifrost.bifrost.{}", tables[0])}),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
            ),
            (
                "row ceiling",
                serde_json::json!({"sql": join_sql.clone(), "max_rows": 1}),
                "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
            ),
            (
                "byte ceiling",
                serde_json::json!({"sql": join_sql.clone(), "max_bytes": 1}),
                "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
            ),
            // A logical and a physical plan exceed one row.
            (
                "explained row ceiling",
                serde_json::json!({"sql": format!("EXPLAIN {join_sql}"), "max_rows": 1}),
                "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
            ),
            (
                "analyzed byte ceiling",
                serde_json::json!({"sql": format!("EXPLAIN ANALYZE {join_sql}"), "max_bytes": 1}),
                "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
            ),
        ] {
            let refusal = problem(client.call_tool(query(arguments)).await?)?;
            if refusal["code"] != serde_json::json!(code) {
                return Err(format!("{case}: expected {code}, saw {refusal}").into());
            }
            if refusal.get("rows").is_some() || refusal.get("columns").is_some() {
                return Err(format!("{case} returned a partial result: {refusal}").into());
            }
        }

        // Pause a real activated follower before source IO, so ordinary fast
        // completion cannot masquerade as cancellation.
        for (index, before) in &baseline {
            await_baseline(&cluster, *index, *before).await?;
        }
        let paused = PEER_FOLLOWERS[0];
        cluster.arm_execute_pause(paused)?;
        let handle = client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(query(
                    serde_json::json!({"sql": join_sql, "max_rows": 100}),
                ))),
                PeerRequestOptions::no_options(),
            )
            .await?;
        cluster.await_execute_paused(paused).await?;
        let family = "oracle_query_duration_seconds";
        let labels = std::collections::BTreeMap::from([
            ("class".to_owned(), "analytical".to_owned()),
            ("outcome".to_owned(), "cancelled".to_owned()),
        ]);
        let before_cancel = cluster.metric_totals_labeled(&[family], &labels)?[family];
        handle.cancel(None).await?;
        for (index, before) in baseline {
            await_baseline(&cluster, index, before).await?;
        }
        let after_cancel = cluster.metric_totals_labeled(&[family], &labels)?[family];
        if after_cancel <= before_cancel {
            return Err(
                "the active MCP query did not record Analytical cancellation before disconnect"
                    .into(),
            );
        }
        client.cancel().await?;
        cluster.shutdown().await?;
        Ok(())
    }

    /// An agent profiles one query and reopens that same execution from
    /// query history, and a reader without history authority is refused.
    ///
    /// # Panics
    ///
    /// Panics when the MCP profile journey cannot be driven to its claims.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
    async fn agent_profiles_a_query_and_reopens_it_through_mcp() {
        prove_profile_mcp_journey()
            .await
            .expect("MCP profile journey");
    }

    /// Drives [`agent_profiles_a_query_and_reopens_it_through_mcp`].
    ///
    /// # Errors
    ///
    /// Returns the first claim that broke.
    async fn prove_profile_mcp_journey() -> Result<(), JourneyError> {
        let server = wyrd_testing::WyrdTestServer::builder()
            .start_bound()
            .await?;
        let tenant = server.data_tenant_id();
        server
            .ensure_builtin_table_for_test(tenant, "traces", "spans")
            .await?;
        server
            .seed_role(
                "profile_mcp_reader",
                &[wyrd_runtime::Permission {
                    resource: wyrd_runtime::Resource::BifrostQuery,
                    action: wyrd_runtime::Action::Read,
                    scope: wyrd_runtime::PermissionScope::All,
                }],
            )
            .await?;
        let mut agents = Vec::new();
        for (name, role) in [
            ("profile-mcp-agent", "admin"),
            ("profile-mcp-stranger", "profile_mcp_reader"),
        ] {
            let wyrd_testing::Bootstrap::Machine { api_key, .. } = server
                .bootstrap_service_in_tenant(tenant, name, &[role])
                .await?
            else {
                return Err("machine bootstrap returned a user".into());
            };
            let token = bearer(&server, &api_key).await?;
            agents.push(
                ().serve_with_lifecycle(transport(&server, &token)?, discover())
                    .await?,
            );
        }
        let reopen = |request_id: &serde_json::Value| {
            CallToolRequestParams::new("wyrd.read").with_arguments(
                serde_json::json!({
                    "operation": "bifrost.query_profile",
                    "arguments": { "request_id": request_id }
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            )
        };

        let profiled = structured(
            agents[0]
                .call_tool(query(serde_json::json!({
                    "sql": "SELECT COUNT(*) AS spans FROM bifrost.traces.spans WHERE name <> $1",
                    "params": ["secret_bind_value"],
                    "profile": true,
                })))
                .await?,
        )?;
        let profile = &profiled["terminal"]["profile"];
        if profile["outcome"] != "success" || profile["nodes"].as_array().is_none_or(Vec::is_empty)
        {
            return Err(
                format!("the profiled terminal carried no executed graph: {profile}").into(),
            );
        }
        if profile.to_string().contains("secret_bind_value") {
            return Err("the profile rendered a bound value".into());
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
        let reopened = loop {
            let outcome = agents[0].call_tool(reopen(&profile["request_id"])).await?;
            if outcome.is_error != Some(true) {
                break structured(outcome)?;
            }
            let refusal = problem(outcome)?;
            if refusal["code"] != "WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND"
                || tokio::time::Instant::now() >= deadline
            {
                return Err(format!("the profile was never reopenable: {refusal}").into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };
        if &reopened["profile"] != profile {
            return Err(format!("reopen returned {reopened}, not the terminal profile").into());
        }
        let plain = structured(
            agents[0]
                .call_tool(query(serde_json::json!({
                    "sql": "SELECT COUNT(*) AS spans FROM bifrost.traces.spans",
                })))
                .await?,
        )?;
        if !plain["terminal"]["profile"].is_null() {
            return Err("an unprofiled query reported a profile".into());
        }

        let refused = problem(agents[1].call_tool(reopen(&profile["request_id"])).await?)?;
        if refused["code"] != "WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN" {
            return Err(format!("a stranger reopened the profile: {refused}").into());
        }
        for agent in agents {
            agent.cancel().await?;
        }
        server.shutdown().await?;
        Ok(())
    }

    /// Headless SDK and MCP read equivalence: both surfaces return the exact
    /// same Card UID, table listing, three ordered parameterized rows with
    /// terminal count, and identical RBAC refusal for a cards-only caller.
    ///
    /// # Panics
    /// Panics if SDK and MCP diverge on any authorized read or refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires Postgres; proves headless SDK and MCP parity without the retired MCP App"]
    async fn sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal() {
        use arrow::array::{Array, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use secrecy::ExposeSecret;
        use std::sync::Arc;
        use wyrd_client::WyrdClient;
        use wyrd_client::bifrost::{Bifrost, BifrostOptions, Correlation, TableConfig};
        use wyrd_client::cards::{CardSelector, Cards};
        use wyrd_client::config::ClientConfig;
        use wyrd_client::transport::{GrpcConfig, HttpConfig};
        use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam, RegisterOutcome};
        use wyrd_testing::server::WyrdTestServerBuilder;

        let server = WyrdTestServerBuilder::default()
            .start_bound()
            .await
            .expect("server starts");
        let base_url = server.base_url().expect("base url").to_owned();
        let grpc_url = server.grpc_url().expect("grpc url");
        let tenant = server.data_tenant_id();

        let admin_service = server
            .bootstrap_service_in_tenant(tenant, "mcp-parity-admin", &["admin"])
            .await
            .expect("admin service");
        let admin_secret = admin_service.api_key().expect("admin key");
        let admin_key = admin_secret.expose_secret().to_owned();

        server
            .seed_role(
                "mcp_parity_cards_only",
                &[wyrd_runtime::Permission::card_read()],
            )
            .await
            .expect("seed cards-only role");
        let cards_only_service = server
            .bootstrap_service_in_tenant(
                tenant,
                "mcp-parity-cards-only",
                &["mcp_parity_cards_only"],
            )
            .await
            .expect("cards-only service");
        let cards_only_secret = cards_only_service.api_key().expect("cards-only key");
        let cards_only_key = cards_only_secret.expose_secret().to_owned();
        let admin_token = bearer(&server, admin_secret).await.expect("admin token");

        let make_client = |key: &str| {
            WyrdClient::with_config(ClientConfig {
                grpc: GrpcConfig {
                    endpoint: grpc_url.clone(),
                    ..GrpcConfig::default()
                },
                http: HttpConfig {
                    base_url: base_url.clone(),
                    ..HttpConfig::default()
                },
                credential: Some(secrecy::SecretString::from(key.to_owned())),
                ..ClientConfig::default()
            })
            .expect("wyrd client")
        };
        let sdk_admin = make_client(&admin_key);
        let cards_sdk = Cards::connect_with(&sdk_admin).await.expect("cards sdk");
        let card_dir = tempfile::tempdir().expect("card dir");
        let card_file = card_dir.path().join("parity-prompt.yaml");
        std::fs::write(
            &card_file,
            "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: mcp-parity-prompt\n  version: \"1.0.0\"\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: \"hello {{name}}\"\n",
        )
        .expect("write card");
        let receipt = cards_sdk
            .declare_from_path(&card_file)
            .await
            .expect("declare card");
        let expected_uid = receipt.root.uid.as_ref().expect("card uid").to_string();

        let table_fqn = format!(
            "bifrost.datasets.mcp_parity_{}",
            uuid::Uuid::now_v7().simple()
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("label", DataType::Utf8, false),
            Field::new("score", DataType::Int64, false),
        ]));
        let bifrost_sdk = Bifrost::connect_with(
            &sdk_admin,
            BifrostOptions {
                table: Some(TableConfig::from_arrow(&table_fqn, schema).expect("table cfg")),
                ..BifrostOptions::default()
            },
        )
        .await
        .expect("bifrost sdk");
        assert_eq!(
            bifrost_sdk.register().await.expect("register table"),
            RegisterOutcome::Created
        );
        for (label, score) in [("alpha", 42_i64), ("beta", 99_i64), ("gamma", 7_i64)] {
            bifrost_sdk
                .insert(
                    serde_json::to_vec(&serde_json::json!({ "label": label, "score": score }))
                        .expect("row json"),
                    Correlation::default(),
                )
                .expect("insert row");
        }
        bifrost_sdk.flush().await.expect("flush rows");
        server.flush_bifrost().await.expect("server flush");

        // 1. SDK authorized reads: Card UID, table listing, 3 ordered parameterized rows.
        let sdk_card = cards_sdk
            .get(CardSelector::Exact(receipt.root.clone()))
            .await
            .expect("sdk cards.get");
        assert_eq!(
            sdk_card
                .metadata
                .uid
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some(expected_uid.as_str())
        );
        let sdk_tables = bifrost_sdk.list_tables().await.expect("sdk list_tables");
        assert!(
            sdk_tables
                .iter()
                .any(|t| format!("{}.{}", t.namespace, t.name) == table_fqn),
            "SDK table list missing {table_fqn}: {sdk_tables:?}"
        );
        let sql =
            format!("SELECT label, score FROM {table_fqn} WHERE score >= $1 ORDER BY label ASC");
        let mut sdk_stream = bifrost_sdk
            .query(&BifrostQueryRequest {
                sql: sql.clone(),
                params: vec![QueryParam::Int(1)],
                deadline_ms: Some(30_000),
                profile: false,
                row_limit: None,
            })
            .await
            .expect("sdk parameterized query");
        let mut sdk_rows = Vec::new();
        while let Some(batch) = sdk_stream.next_batch().await.expect("sdk batch") {
            let labels = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("label col");
            let scores = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("score col");
            for idx in 0..batch.num_rows() {
                sdk_rows.push((labels.value(idx).to_owned(), scores.value(idx)));
            }
        }
        let sdk_terminal = sdk_stream
            .terminal()
            .expect("SDK query stream received a validated terminal frame");
        assert_eq!(
            sdk_terminal.outcome,
            wyrd_spec::vala::api::QueryTerminalOutcome::Success,
            "SDK query terminal must succeed (not degraded): {sdk_terminal:?}"
        );
        assert_eq!(sdk_terminal.row_count, 3);
        assert_eq!(
            sdk_rows,
            vec![
                ("alpha".to_owned(), 42),
                ("beta".to_owned(), 99),
                ("gamma".to_owned(), 7),
            ]
        );

        // 2. MCP authorized reads match SDK identically.
        let mcp_admin = ()
            .serve_with_lifecycle(
                transport(&server, &admin_token).expect("mcp transport"),
                discover(),
            )
            .await
            .expect("mcp admin connects");
        let mcp_card = structured(
            mcp_admin
                .call_tool(
                    CallToolRequestParams::new("cards.get").with_arguments(
                        serde_json::json!({ "kind": "Prompt", "card_uid": expected_uid })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    ),
                )
                .await
                .expect("mcp cards.get"),
        )
        .expect("mcp card json");
        assert_eq!(
            mcp_card["card"]["metadata"]["uid"].as_str(),
            Some(expected_uid.as_str()),
            "{mcp_card}"
        );

        let mcp_tables = structured(
            mcp_admin
                .call_tool(CallToolRequestParams::new("bifrost.list_tables"))
                .await
                .expect("mcp list_tables"),
        )
        .expect("mcp tables json");
        assert!(
            mcp_tables["tables"]
                .as_array()
                .expect("mcp tables array")
                .iter()
                .any(|t| {
                    format!(
                        "{}.{}",
                        t["namespace"].as_str().unwrap_or(""),
                        t["name"].as_str().unwrap_or("")
                    ) == table_fqn
                }),
            "MCP table list missing {table_fqn}: {mcp_tables}"
        );

        let mcp_query = structured(
            mcp_admin
                .call_tool(query(serde_json::json!({
                    "sql": sql,
                    "params": [1],
                })))
                .await
                .expect("mcp query"),
        )
        .expect("mcp query json");
        assert_eq!(mcp_query["terminal"]["outcome"], "success");
        assert_eq!(mcp_query["terminal"]["row_count"], 3);
        let mcp_rows: Vec<(String, i64)> = mcp_query["rows"]
            .as_array()
            .expect("mcp rows")
            .iter()
            .map(|r| {
                (
                    r[0].as_str().expect("label").to_owned(),
                    r[1].as_i64().expect("score"),
                )
            })
            .collect();
        assert_eq!(mcp_rows, sdk_rows);

        // 3. Cards-only principal: succeeds on cards.get, refused with RBAC on bifrost.query in BOTH SDK and MCP.
        let sdk_cards_only = make_client(&cards_only_key);
        let cards_only_sdk_cards = Cards::connect_with(&sdk_cards_only)
            .await
            .expect("cards-only cards sdk");
        let co_card = cards_only_sdk_cards
            .get(CardSelector::Exact(receipt.root.clone()))
            .await
            .expect("cards-only reads card");
        assert_eq!(
            co_card
                .metadata
                .uid
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some(expected_uid.as_str())
        );
        let co_bifrost = Bifrost::connect_with(&sdk_cards_only, BifrostOptions::default())
            .await
            .expect("cards-only bifrost sdk");
        let sdk_err = co_bifrost
            .query(&BifrostQueryRequest {
                sql: format!("SELECT label, score FROM {table_fqn}"),
                params: Vec::new(),
                deadline_ms: Some(30_000),
                profile: false,
                row_limit: None,
            })
            .await
            .err()
            .expect("cards-only SDK query must be refused");
        match &sdk_err {
            wyrd_client::bifrost::BifrostClientError::Transport(transport) => {
                assert_eq!(
                    transport.code(),
                    "WYRD_PERMISSION_403_DENIED_RBAC",
                    "cards-only SDK refusal must carry exact RBAC problem code: {transport:?}"
                );
            }
            other => panic!("expected Transport RBAC refusal from SDK, got: {other:?}"),
        }

        let cards_only_token = bearer(&server, cards_only_secret)
            .await
            .expect("cards-only token");
        let mcp_cards_only = ()
            .serve_with_lifecycle(
                transport(&server, &cards_only_token).expect("mcp cards-only transport"),
                discover(),
            )
            .await
            .expect("mcp cards-only connects");
        let mcp_refused = problem(
            mcp_cards_only
                .call_tool(query(serde_json::json!({
                    "sql": format!("SELECT label, score FROM {table_fqn}"),
                })))
                .await
                .expect("mcp query call returns problem"),
        )
        .expect("mcp refusal problem");
        assert_eq!(
            mcp_refused["code"], "WYRD_PERMISSION_403_DENIED_RBAC",
            "{mcp_refused}"
        );

        mcp_cards_only
            .cancel()
            .await
            .expect("cancel mcp cards-only");
        mcp_admin.cancel().await.expect("cancel mcp admin");
        bifrost_sdk.shutdown().await.expect("shutdown bifrost");
        server.shutdown().await.expect("shutdown server");
    }
}
