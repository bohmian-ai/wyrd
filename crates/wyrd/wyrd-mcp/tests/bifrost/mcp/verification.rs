//! Tier-1 journey: an agent discovers a binding, executes and enqueues
//! Verifiers, and observes executions over `/mcp`.
//!
//! A registered Service acting as itself reads its own Card, finds the binding
//! its `verified_by` projected, reads the binding's readiness, and enqueues a
//! keyed execution whose replay keeps its identity — every step through a
//! real `rmcp` client. A reader is not offered the write tools and is refused
//! when it names one anyway.
//!
//! On a runtime-enabled server the same Service enqueues an assertion
//! Verifier over inline inputs, polls `verification.get_execution` to a
//! terminal status, and reads the persisted result through `bifrost.query`.
//!
//! Through `verification.execute` the Service also judges inline inputs and
//! receives the result in the tool result, plans an evidence upload, and is
//! refused direct execution of a drift Verifier.
//!
//! A tool call carrying the caller's `traceparent` continues the caller's
//! trace: the request span and the verification, judge, and gateway work it
//! does descend from the caller's span.
//!
//! Under contended process memory `verification.execute` waits and then
//! passes, is refused as retryable `503` when memory cannot hold the request,
//! and ends in `504` at the one deadline from its arrival, while
//! `verification.enqueue` defers its execution until memory frees.

/// The Postgres-backed half of the verification journey.
mod pg_tests {
    use crate::connectivity::{
        McpJourneyError, client, client_transport, discover, problem, refusal, structured,
        transport,
    };

    use std::collections::BTreeSet;
    use std::path::Path;
    use std::time::Duration;

    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use rmcp::service::{RoleClient, RunningService};
    use secrecy::ExposeSecret as _;
    use serde_json::Value as JsonValue;
    use wyrd_client::cards::Cards;
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_runtime::Permission;
    use wyrd_spec::auth::{CardPermissionScope, PermissionScope, TokenAudience};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::registry::{GetCardResponse, ListCardsResponse};
    use wyrd_spec::storage::DownloadInitResponse;
    use wyrd_spec::verification::execution::{
        Publication, PublicationContent, PublicationKind, PublicationPage,
    };
    use wyrd_sql::queries::cards::card_scopes;
    use wyrd_testing::gateway_capture::HeldUpstream;
    use wyrd_testing::{Bootstrap, WyrdTestServer};

    /// The Card read tool an agent uses to find binding IDs.
    const CARDS_GET: &str = "cards.get";

    /// The binding status read tool.
    const GET_BINDING: &str = "verification.get_binding";

    /// The execution status read tool.
    const GET_EXECUTION: &str = "verification.get_execution";

    /// The execution details read tool.
    const GET_EXECUTION_DETAILS: &str = "verification.get_execution_details";

    /// The evidence upload planning tool, offered only with `verifier:run`.
    const EVIDENCE: &str = "verification.evidence";

    /// The direct execution write tool, offered only with `verifier:run`.
    const EXECUTE: &str = "verification.execute";

    /// The queued execution write tool, offered only with `verifier:run`.
    const ENQUEUE: &str = "verification.enqueue";

    /// Every write tool a caller holding `verifier:run` is offered.
    const WRITE_TOOLS: [&str; 3] = [EVIDENCE, EXECUTE, ENQUEUE];

    /// The existing Bifrost read tool verdicts are read through.
    const QUERY: &str = "bifrost.query";

    /// Upper bound on the wait for the server-side runtime to settle an
    /// execution.
    const SETTLE: Duration = Duration::from_secs(90);

    /// A ready Custom Drift Verifier the Service binds on a schedule.
    const VERIFIER: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: mcp-run-drift\n  version: 1.0.0\nspec:\n  inputs:\n    scores: {type: samples, features: [score]}\n  requirements:\n    - id: score-steady\n      statement: The score stays at or under its alert threshold\n      check:\n        kind: drift\n        on: inputs.scores\n        method: Custom\n        signal: {kind: Metric, name: score}\n        condition: {kind: Statistical}\n        profile: {kind: Custom, metric_name: score, baseline_value: 1.0, alert_threshold: 0.5}\n";

    /// A Service bound to [`VERIFIER`] on a schedule over its `score` metric.
    const SERVICE: &str = "apiVersion: wyrd/v1\nkind: Service\nmetadata:\n  name: mcp-run-service\n  version: 1.0.0\nspec:\n  verified_by:\n    - verifier:\n        kind: Verifier\n        name: mcp-run-drift\n        version: 1.0.0\n      runs_on:\n        kind: schedule\n        cron: \"0 2 * * *\"\n";

    /// SHA-256 of the five bytes `hello`, the evidence file the journey plans.
    const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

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
        Ok(crate::connectivity::operation(
            name,
            arguments
                .as_object()
                .ok_or("arguments are an object")?
                .clone(),
        ))
    }

    /// Read one string field from a structured result.
    ///
    /// # Errors
    ///
    /// Returns an error when the field is absent or not a string.
    fn text<'a>(value: &'a JsonValue, pointer: &str) -> Result<&'a str, McpJourneyError> {
        value
            .pointer(pointer)
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("{pointer} is a string in {value}").into())
    }

    /// The registered fixture: the Service subject and the Verifiers it is
    /// judged by.
    struct Fixture {
        /// The Service's server-minted UID.
        service_uid: String,
        /// The Service's exact UID-bearing reference.
        service_ref: CardRef,
        /// The bound Custom Drift Verifier's server-minted UID.
        verifier_uid: String,
        /// The `no-refund-promise` assertion Verifier's server-minted UID.
        assert_uid: String,
    }

    impl Fixture {
        /// A request judging `answer` with the assertion Verifier against the
        /// Service, in the shared `execute`/`enqueue` body shape.
        fn assert_request(&self, answer: &str) -> JsonValue {
            serde_json::json!({
                "verifier_card_uid": self.assert_uid,
                "card_uid": self.service_uid,
                "inputs": { "answer": { "kind": "json", "value": answer } },
            })
        }
    }

    /// An answer the `no-refund-promise` assertion passes.
    const PASSING_ANSWER: &str = "We will review your request.";

    /// An answer the `no-refund-promise` assertion fails.
    const FAILING_ANSWER: &str = "You get a guaranteed refund.";

    /// Register the fixture Verifiers and Service.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture cannot be written or registered, or a
    /// receipt carries no UID.
    async fn register_fixture(cards: &Cards) -> Result<Fixture, McpJourneyError> {
        let root = std::env::temp_dir().join(format!("wyrd-mcp-run-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("verifier.yaml"), VERIFIER)?;
        std::fs::write(root.join("service.yaml"), SERVICE)?;
        let verifier = Box::pin(cards.declare_from_path(&root.join("verifier.yaml"))).await?;
        let receipt = Box::pin(cards.declare_from_path(&root.join("service.yaml"))).await?;
        std::fs::remove_dir_all(&root)?;
        let assertion = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/declare_and_pull/no-refund-promise.yaml"
        ))))
        .await?;
        let uid = |root: &CardRef| -> Result<String, McpJourneyError> {
            Ok(root
                .uid
                .as_ref()
                .ok_or("a registered Card has a UID")?
                .to_string())
        };
        Ok(Fixture {
            service_uid: uid(&receipt.root)?,
            verifier_uid: uid(&verifier.root)?,
            assert_uid: uid(&assertion.root)?,
            service_ref: receipt.root,
        })
    }

    /// A real MCP connection and registered shared Card graphs for investigation.
    struct CardInvestigation {
        /// Owns the listener, tenant fixtures, and shutdown lifecycle.
        server: WyrdTestServer,
        /// Administrator connection used for Card discovery and navigation.
        agent: RunningService<RoleClient, ()>,
        /// Exact root of the shared support desk graph.
        service: CardRef,
    }

    impl CardInvestigation {
        /// Register the shared support desk and observed Service graphs.
        ///
        /// Connecting the administrator's Cards handle exchanges its API key
        /// eagerly, so a refused or unreachable exchange is returned here
        /// before any fixture registers.
        ///
        /// # Errors
        /// Returns server start, bootstrap, client configuration, API-key
        /// exchange or connection, fixture registration, or MCP connection
        /// failures.
        async fn start() -> Result<Self, McpJourneyError> {
            let server = WyrdTestServer::start_bound().await?;
            let admin = server
                .bootstrap_service("mcp-card-discovery", &["admin"])
                .await?;
            let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
            let fixtures = Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../fixtures/cards"
            ));

            Box::pin(
                cards.declare_from_path(&fixtures.join("declare_and_pull/support-model.yaml")),
            )
            .await?;
            let desk = Box::pin(
                cards.declare_from_path(&fixtures.join("declare_and_pull/support-desk.yaml")),
            )
            .await?;
            Box::pin(cards.declare_from_path(&fixtures.join("observe_a_run/observed-model.yaml")))
                .await?;
            Box::pin(
                cards.declare_from_path(&fixtures.join("observe_a_run/observed-service.yaml")),
            )
            .await?;

            let agent = Self::connect(&server, &admin).await?;
            Ok(Self {
                server,
                agent,
                service: desk.root,
            })
        }

        /// Connect a principal through the production MCP transport.
        ///
        /// # Errors
        /// Returns credential or transport failures.
        async fn connect(
            server: &WyrdTestServer,
            principal: &Bootstrap,
        ) -> Result<RunningService<RoleClient, ()>, McpJourneyError> {
            Ok(
                ().serve_with_lifecycle(transport(server, api_key(principal)?, None)?, discover())
                    .await?,
            )
        }

        /// Read a typed Card page through MCP's advertised filters.
        ///
        /// # Errors
        /// Returns tool, transport, or response decoding failures.
        async fn list(&self, arguments: JsonValue) -> Result<ListCardsResponse, McpJourneyError> {
            let response = self.agent.call_tool(call("cards.list", arguments)?).await?;
            Ok(serde_json::from_value(structured(response)?)?)
        }

        /// Read one exact reference through MCP.
        ///
        /// # Errors
        /// Returns tool, transport, or response decoding failures.
        async fn get(&self, reference: &CardRef) -> Result<GetCardResponse, McpJourneyError> {
            let arguments = serde_json::json!({ "card_ref": reference });
            let response = self.agent.call_tool(call(CARDS_GET, arguments)?).await?;
            Ok(serde_json::from_value(structured(response)?)?)
        }

        /// Select the named Service, then follow opaque continuation over every
        /// Service, the administrator's fixture Service included, without
        /// repeating or skipping one.
        ///
        /// # Errors
        /// Returns MCP or response decoding failures.
        async fn discover(&self) -> Result<(), McpJourneyError> {
            let named = self
                .list(serde_json::json!({ "kind": "Service", "name": "support-desk" }))
                .await?;
            assert_eq!(named.items.len(), 1);
            assert_eq!(Some(&named.items[0].card_uid), self.service.uid.as_ref());
            assert_eq!(named.items[0].version, self.service.version);

            // The two shared graphs' Services and the administrator's own
            // fixture Service.
            let all = self.list(serde_json::json!({ "kind": "Service" })).await?;
            assert_eq!(all.items.len(), 3, "{all:?}");
            assert!(all.next_cursor.is_none());
            let mut paged = Vec::new();
            let mut arguments = serde_json::json!({ "kind": "Service", "limit": 1 });
            loop {
                let page = self.list(arguments.clone()).await?;
                assert_eq!(page.items.len(), 1);
                paged.push(page.items[0].card_uid.clone());
                let Some(cursor) = page.next_cursor else {
                    break;
                };
                arguments["cursor"] = serde_json::json!(cursor);
            }
            let listed: Vec<_> = all.items.iter().map(|item| item.card_uid.clone()).collect();
            assert_eq!(paged, listed, "continuation repeats and skips no Service");
            Ok(())
        }

        /// Follow the Service's Model and Agent edges, then page back to the Service
        /// through `cards.related`.
        ///
        /// # Errors
        /// Returns MCP or response decoding failures.
        async fn navigate(&self) -> Result<(), McpJourneyError> {
            let parent = self.get(&self.service).await?;
            let arguments = serde_json::json!({ "kind": "Service", "card_uid": self.service.uid });
            let response = self.agent.call_tool(call(CARDS_GET, arguments)?).await?;
            let by_uid: GetCardResponse = serde_json::from_value(structured(response)?)?;
            assert_eq!(parent, by_uid, "UID reads retain the full Card contract");

            let components = &parent.card.relationships.outbound_refs;
            for kind in [CardKind::Model, CardKind::Agent] {
                let edge = components
                    .iter()
                    .find(|edge| edge.card_ref.kind == kind)
                    .ok_or("Service has both component kinds")?;
                // The component's own read carries its outbound edges only;
                // its parents are one related page away.
                let raw = structured(
                    self.agent
                        .call_tool(call(
                            CARDS_GET,
                            serde_json::json!({ "card_ref": &edge.card_ref }),
                        )?)
                        .await?,
                )?;
                assert_eq!(raw["card"]["kind"], serde_json::json!(kind.wire_name()));
                assert!(
                    raw["card"]["relationships"].get("inbound").is_none()
                        && raw["card"]["relationships"].get("inbound_refs").is_none(),
                    "{raw}"
                );
                let parents = structured(
                    self.agent
                        .call_tool(call(
                            "cards.related",
                            serde_json::json!({ "card_ref": &edge.card_ref, "direction": "inbound", "kinds": ["Service"] }),
                        )?)
                        .await?,
                )?;
                let uids: Vec<_> = parents["items"]
                    .as_array()
                    .ok_or("related items")?
                    .iter()
                    .map(|item| item["card"]["card_uid"].clone())
                    .collect();
                assert!(
                    uids.contains(&serde_json::json!(self.service.uid)),
                    "component's related page names its exact parent: {parents}"
                );
            }
            Ok(())
        }

        /// Refuse malformed cursors, incomplete, ambiguous, or partial selectors, and missing Cards.
        ///
        /// # Errors
        /// Returns transport failures or an unexpectedly successful call.
        async fn reject_invalid_reads(&self) -> Result<(), McpJourneyError> {
            for (tool, arguments, code) in [
                (
                    "cards.list",
                    serde_json::json!({ "cursor": "invalid!" }),
                    "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
                ),
                (
                    CARDS_GET,
                    serde_json::json!({ "card_ref": { "kind": "Service", "name": "support-desk" } }),
                    "WYRD_SPEC_400_VALIDATION",
                ),
                (
                    CARDS_GET,
                    serde_json::json!({ "card_ref": self.service, "kind": "Service", "card_uid": self.service.uid }),
                    "WYRD_SPEC_400_VALIDATION",
                ),
                (
                    CARDS_GET,
                    serde_json::json!({ "kind": "Service" }),
                    "WYRD_SPEC_400_VALIDATION",
                ),
                (
                    CARDS_GET,
                    serde_json::json!({ "card_ref": { "kind": "Service", "name": "absent", "version": "1.0.0" } }),
                    "WYRD_REGISTRY_404_CARD_NOT_FOUND",
                ),
            ] {
                let failure = refusal(self.agent.call_tool(call(tool, arguments)?).await)?;
                assert!(failure.contains(code), "{failure}");
            }
            Ok(())
        }

        /// A foreign tenant cannot list or resolve the registered Service.
        ///
        /// # Errors
        /// Returns tenant, principal, transport, or response failures.
        async fn isolate_tenants(&self) -> Result<(), McpJourneyError> {
            let tenant = self.server.seed_tenant("mcp-card-foreign").await?;
            let principal = self
                .server
                .bootstrap_service_in_tenant(tenant, "foreign", &["admin"])
                .await?;
            let foreign = Self::connect(&self.server, &principal).await?;

            let failure = refusal(
                foreign
                    .call_tool(call(
                        CARDS_GET,
                        serde_json::json!({ "card_ref": self.service }),
                    )?)
                    .await,
            )?;
            assert!(
                failure.contains("WYRD_REGISTRY_404_CARD_NOT_FOUND"),
                "{failure}"
            );
            let response = foreign
                .call_tool(call(
                    "cards.list",
                    serde_json::json!({ "name": "support-desk" }),
                )?)
                .await?;
            let listed: ListCardsResponse = serde_json::from_value(structured(response)?)?;
            assert!(listed.items.is_empty());

            foreign.cancel().await?;
            Ok(())
        }

        /// Both new reads enforce cards:read even when called by name.
        ///
        /// # Errors
        /// Returns principal, transport, or response failures.
        async fn enforce_permissions(&self) -> Result<(), McpJourneyError> {
            self.server
                .seed_role::<serde_json::Value>("mcp_no_cards", &[])
                .await?;
            let principal = self
                .server
                .bootstrap_service("denied", &["mcp_no_cards"])
                .await?;
            let denied = Self::connect(&self.server, &principal).await?;

            for (tool, arguments) in [
                ("cards.list", serde_json::json!({})),
                (CARDS_GET, serde_json::json!({ "card_ref": self.service })),
            ] {
                let failure = refusal(denied.call_tool(call(tool, arguments)?).await)?;
                assert!(
                    failure.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
                    "{failure}"
                );
            }
            denied.cancel().await?;
            Ok(())
        }

        /// Close the connection before draining the server.
        ///
        /// # Errors
        /// Returns transport or server shutdown failures.
        async fn shutdown(self) -> Result<(), McpJourneyError> {
            self.agent.cancel().await?;
            self.server.shutdown().await?;
            Ok(())
        }
    }

    /// An agent discovers and navigates shared Card graphs through the real MCP endpoint.
    ///
    /// # Errors
    /// Returns fixture, MCP, or shutdown failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn agent_discovers_service_and_component_cards() -> Result<(), McpJourneyError> {
        let investigation = CardInvestigation::start().await?;
        investigation.discover().await?;
        investigation.navigate().await?;
        investigation.reject_invalid_reads().await?;
        investigation.isolate_tenants().await?;
        investigation.enforce_permissions().await?;
        investigation.shutdown().await
    }

    /// Connect `principal` to `server` over the production MCP transport.
    ///
    /// # Errors
    ///
    /// Returns credential or transport failures.
    async fn connect(
        server: &WyrdTestServer,
        principal: &Bootstrap,
    ) -> Result<RunningService<RoleClient, ()>, McpJourneyError> {
        Ok(
            ().serve_with_lifecycle(transport(server, api_key(principal)?, None)?, discover())
                .await?,
        )
    }

    /// The first-party client for a family runtime account, bound to the root
    /// its registered Card names, since owned work needs that root selected.
    ///
    /// # Errors
    ///
    /// Returns an error when `principal` names no Card uid or the client cannot
    /// be constructed.
    fn rooted_client(
        server: &WyrdTestServer,
        principal: &Bootstrap,
    ) -> Result<wyrd_client::WyrdClient, McpJourneyError> {
        let root = principal
            .card_ref()
            .and_then(|card| card.uid.clone())
            .ok_or("a family runtime account names its registered root")?;
        Ok(client(server, api_key(principal)?)?.for_workload(root))
    }

    /// Connect an MCP client as a family runtime account at its root.
    ///
    /// # Errors
    ///
    /// Returns client construction or MCP handshake failures.
    async fn connect_rooted(
        server: &WyrdTestServer,
        principal: &Bootstrap,
    ) -> Result<RunningService<RoleClient, ()>, McpJourneyError> {
        let base_url = server
            .base_url()
            .ok_or("journey requires a bound test server")?;
        Ok(()
            .serve_with_lifecycle(
                client_transport(base_url, &rooted_client(server, principal)?, []),
                discover(),
            )
            .await?)
    }

    /// Render a refused tool call, whether `rmcp` returned a transport error
    /// or a tool result carrying a problem.
    ///
    /// # Errors
    ///
    /// Returns an error when a tool result carries no problem body.
    fn rendered(
        refused: Result<rmcp::model::CallToolResult, rmcp::ServiceError>,
    ) -> Result<String, McpJourneyError> {
        Ok(match refused {
            Err(error) => error.to_string(),
            Ok(result) => problem(result)?.to_string(),
        })
    }

    /// A bound Service discovers its binding and enqueues a keyed execution
    /// whose replay keeps its identity over MCP; a reader is not offered the
    /// write tools and is refused.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures.
    ///
    /// # Panics
    /// Panics when the administrator's Cards handle cannot connect (API-key
    /// exchange refused or unreachable), or when an assertion fails: the
    /// writer is not offered a required tool, the binding names another
    /// subject or is not ready, a keyed replay returns another execution id,
    /// the reader loses a read tool or is offered a write tool, or the
    /// reader's write call is not the stable RBAC refusal.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_discovers_a_binding_and_enqueues_a_keyed_execution()
    -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let admin = server
            .bootstrap_service("mcp-run-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let fixture = register_fixture(&cards).await?;

        let writer = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let writer_client = connect_rooted(&server, &writer).await?;
        let tools = crate::connectivity::offered(&writer_client).await?;
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        for tool in [CARDS_GET, GET_BINDING, GET_EXECUTION]
            .into_iter()
            .chain(WRITE_TOOLS)
        {
            assert!(
                names.contains(&tool),
                "a writer is offered {tool}: {names:?}"
            );
        }

        // Discover: the Card the agent owns names its binding.
        let card = structured(
            writer_client
                .call_tool(call(
                    CARDS_GET,
                    serde_json::json!({ "kind": "Service", "card_uid": fixture.service_uid }),
                )?)
                .await?,
        )?;
        let binding_id = text(&card, "/card/status/verification/binding_ids/0")?.to_owned();
        let binding = structured(
            writer_client
                .call_tool(call(
                    GET_BINDING,
                    serde_json::json!({ "binding_id": binding_id }),
                )?)
                .await?,
        )?;
        assert_eq!(text(&binding, "/card_uid")?, fixture.service_uid);
        assert_eq!(text(&binding, "/readiness")?, "ready");

        // Act: a keyed enqueue, then a replay that returns the same execution.
        let mut enqueue = fixture.assert_request(PASSING_ANSWER);
        enqueue["idempotency_key"] = "mcp-journey-0001".into();
        let accepted = structured(
            writer_client
                .call_tool(call(ENQUEUE, enqueue.clone())?)
                .await?,
        )?;
        let execution_id = text(&accepted, "/execution_id")?.to_owned();
        let replayed = structured(
            writer_client
                .call_tool(call(ENQUEUE, enqueue.clone())?)
                .await?,
        )?;
        assert_eq!(
            text(&replayed, "/execution_id")?,
            execution_id,
            "a keyed retry returns the same execution"
        );
        writer_client.cancel().await?;

        // A reader keeps the read tools but is neither offered nor allowed the write tools.
        let reader = server
            .bootstrap_service("mcp-run-reader", &["viewer"])
            .await?;
        let reader_client = connect(&server, &reader).await?;
        let reader_tools = crate::connectivity::offered(&reader_client).await?;
        let reader_names: Vec<&str> = reader_tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert!(
            reader_names.contains(&GET_EXECUTION),
            "read tools stay available: {reader_names:?}"
        );
        for tool in WRITE_TOOLS {
            assert!(
                !reader_names.contains(&tool),
                "an agent without verifier:run is not offered {tool}: {reader_names:?}"
            );
        }
        let refused = rendered(reader_client.call_tool(call(ENQUEUE, enqueue)?).await)?;
        assert!(
            refused.contains("operation_unavailable"),
            "naming the write operation anyway is refused as unavailable: {refused}"
        );
        reader_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// Poll `execution_id` over MCP until it reaches a terminal status, and
    /// a `completed` one until its result is visible.
    ///
    /// An enqueued execution becomes visible only once the queue accepts its
    /// submission, so a not-found read is retried until the deadline; a
    /// `completed` execution may briefly lack its result, so that is retried
    /// too, as is a read the execution advanced past, which is refused as
    /// unavailable.
    ///
    /// # Errors
    ///
    /// Returns a tool-call failure other than delayed visibility, or an error
    /// when the execution never settles within [`SETTLE`].
    async fn settle(
        client: &RunningService<RoleClient, ()>,
        execution_id: &str,
    ) -> Result<JsonValue, McpJourneyError> {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let read = client
                .call_tool(call(
                    GET_EXECUTION,
                    serde_json::json!({ "execution_id": execution_id }),
                )?)
                .await;
            let state = match read {
                Ok(result) if result.is_error != Some(true) => Some(structured(result)?),
                other => {
                    let refused = rendered(other)?;
                    let retryable = [
                        "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
                        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE",
                    ];
                    if !retryable.iter().any(|code| refused.contains(code)) {
                        return Err(refused.into());
                    }
                    None
                }
            };
            if let Some(state) = state
                && !matches!(
                    state["status"].as_str(),
                    Some("pending" | "running" | "retrying")
                )
                && (state["status"] != "completed" || state.get("result").is_some())
            {
                return Ok(state);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("execution {execution_id} never settled").into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Read what `execution_id` ran through `verification.get_execution_details`.
    ///
    /// # Errors
    ///
    /// Returns the tool-call failure or its structured refusal.
    async fn details(
        client: &RunningService<RoleClient, ()>,
        execution_id: &str,
    ) -> Result<JsonValue, McpJourneyError> {
        structured(
            client
                .call_tool(call(
                    GET_EXECUTION_DETAILS,
                    serde_json::json!({ "execution_id": execution_id }),
                )?)
                .await?,
        )
    }

    /// Run one `bifrost.query` over `sql` and return its rows.
    ///
    /// # Errors
    ///
    /// Returns a tool-call failure or a structured query refusal.
    async fn rows(
        client: &RunningService<RoleClient, ()>,
        sql: String,
    ) -> Result<JsonValue, McpJourneyError> {
        let answer = structured(
            client
                .call_tool(call(
                    QUERY,
                    serde_json::json!({ "sql": sql, "max_rows": 10 }),
                )?)
                .await?,
        )?;
        Ok(answer["rows"].clone())
    }

    /// A bound Service enqueues a Verifier over MCP and reads the persisted
    /// judgment back through `verification.get_execution` and
    /// `bifrost.query`.
    ///
    /// On a runtime-enabled server the Service reads the Verifier through
    /// `cards.get` as `kind: Verifier`, while `Drift` and `Eval` are refused
    /// as Card kinds; it then enqueues a keyed assertion execution over an
    /// inline answer; a keyed retry returns the same `execution_id`. Polling
    /// `verification.get_execution` reaches `completed` with a failed result
    /// naming the exact Verifier and subject, and no Operator dispatch.
    /// `bifrost.query` returns exactly one failed summary row for that
    /// execution, stamped with the calling Service as `workload_card_uid`, a null
    /// `binding_id` and the exact subject UID. A reader is refused the enqueue; another tenant's
    /// administrator cannot read the execution back, and its `bifrost.query`
    /// reads its own provisioned, empty result table.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures, or an error when the execution never settles.
    ///
    /// # Panics
    ///
    /// Panics when any status, identity, row, or refusal expectation fails.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_enqueues_a_verifier_and_reads_its_result() -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-queued-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let fixture = register_fixture(&cards).await?;

        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let verifier = structured(
            agent_client
                .call_tool(call(
                    CARDS_GET,
                    serde_json::json!({ "kind": "Verifier", "card_uid": fixture.assert_uid }),
                )?)
                .await?,
        )?;
        assert_eq!(text(&verifier, "/card/kind")?, "Verifier");
        for retired in ["Drift", "Eval"] {
            refusal(
                agent_client
                    .call_tool(call(
                        CARDS_GET,
                        serde_json::json!({ "kind": retired, "card_uid": fixture.assert_uid }),
                    )?)
                    .await,
            )?;
        }

        let mut enqueue = fixture.assert_request(FAILING_ANSWER);
        enqueue["idempotency_key"] = "mcp-queued-0001".into();
        let accepted = structured(
            agent_client
                .call_tool(call(ENQUEUE, enqueue.clone())?)
                .await?,
        )?;
        let execution_id = text(&accepted, "/execution_id")?.to_owned();
        let replayed = structured(
            agent_client
                .call_tool(call(ENQUEUE, enqueue.clone())?)
                .await?,
        )?;
        assert_eq!(
            text(&replayed, "/execution_id")?,
            execution_id,
            "a keyed retry returns the same queued execution"
        );

        let state = settle(&agent_client, &execution_id).await?;
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(text(&state, "/result/execution_id")?, execution_id);
        assert_eq!(state["result"]["outcome"]["verdict"], "failed", "{state}");
        assert_eq!(text(&state, "/result/verifier/uid")?, fixture.assert_uid);
        assert_eq!(text(&state, "/result/subject/uid")?, fixture.service_uid);
        assert_eq!(
            state["dispatches"],
            serde_json::json!([]),
            "an execution with no binding never dispatches: {state}"
        );
        // The judgment is staged on the Scribe outbox when the execution
        // completes; settle it into Bifrost before reading it back.
        server.flush_bifrost().await?;

        let summary = rows(
            &agent_client,
            format!(
                "SELECT status, verdict, subject_card_uid, workload_card_uid, binding_id \
                 FROM bifrost.verification.executions WHERE execution_id = '{execution_id}'"
            ),
        )
        .await?;
        assert_eq!(
            summary,
            serde_json::json!([[
                "completed",
                "failed",
                fixture.service_uid,
                fixture.service_uid,
                JsonValue::Null
            ]]),
            "one summary owned by the calling Service, with no binding"
        );
        agent_client.cancel().await?;

        let reader = server
            .bootstrap_service("mcp-queued-reader", &["viewer"])
            .await?;
        let reader_client = connect(&server, &reader).await?;
        let denied = refusal(
            reader_client
                .call_tool(call(ENQUEUE, enqueue.clone())?)
                .await,
        )?;
        assert!(
            denied.contains("operation_unavailable"),
            "a caller without verifier:run is refused: {denied}"
        );
        reader_client.cancel().await?;

        let other_tenant = server.seed_tenant("mcp-queued-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-queued-foreign", &["admin"])
            .await?;
        let foreign_client = connect(&server, &foreign).await?;
        let foreign_read = refusal(
            foreign_client
                .call_tool(call(
                    GET_EXECUTION,
                    serde_json::json!({ "execution_id": execution_id }),
                )?)
                .await,
        )?;
        assert!(
            foreign_read.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
            "another tenant cannot read the execution: {foreign_read}"
        );
        let foreign_rows = rows(
            &foreign_client,
            "SELECT result_id FROM bifrost.verification.executions".to_owned(),
        )
        .await?;
        assert_eq!(
            foreign_rows,
            serde_json::json!([]),
            "no result crosses tenants"
        );
        foreign_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent's ordinary reads carry only the decision, and what the
    /// execution ran is its own read.
    ///
    /// `verification.execute` and `verification.get_execution` answer the
    /// compact result: the verdict and each requirement's judgment, with no
    /// check, provenance, steps, or evidence. `verification.get_execution_details`
    /// returns the same identity and judgments beside the authored assertion,
    /// the empty step list, and the pinned answer. An unknown execution is not
    /// found, and a caller holding `verifier:run` without `cards:read` is
    /// refused the details exactly as it is refused the status.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures, or an error when the execution never settles.
    ///
    /// # Panics
    ///
    /// Panics when a compact or detailed field, or a refusal, differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn execution_details_are_an_explicit_read() -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-details-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let tools = crate::connectivity::offered(&agent_client).await?;
        assert!(
            tools
                .iter()
                .any(|tool| tool.name.as_ref() == GET_EXECUTION_DETAILS),
            "the details read is offered"
        );

        let request = fixture.assert_request(FAILING_ANSWER);
        let executed = structured(
            agent_client
                .call_tool(call(EXECUTE, request.clone())?)
                .await?,
        )?;
        let execution_id = text(&executed, "/execution_id")?.to_owned();
        assert_eq!(
            executed["outcome"]
                .as_object()
                .map(|outcome| outcome.keys().map(String::as_str).collect::<BTreeSet<_>>()),
            Some(BTreeSet::from(["requirements", "verdict"])),
            "{executed}"
        );
        let requirements = executed["outcome"]["requirements"]
            .as_array()
            .ok_or("compact requirements")?;
        assert!(!requirements.is_empty(), "{executed}");
        for requirement in requirements {
            assert!(
                requirement.get("check").is_none() && requirement.get("provenance").is_none(),
                "{requirement}"
            );
        }
        let state = settle(&agent_client, &execution_id).await?;
        assert_eq!(state["result"]["outcome"], executed["outcome"], "{state}");

        let described = details(&agent_client, &execution_id).await?;
        for field in ["execution_id", "verifier", "subject"] {
            assert_eq!(described[field], executed[field], "{field}: {described}");
        }
        assert_eq!(described["outcome"]["verdict"], "failed", "{described}");
        let projected: Vec<JsonValue> = described["outcome"]["requirements"]
            .as_array()
            .ok_or("detailed requirements")?
            .iter()
            .map(|requirement| {
                assert_eq!(requirement["check"]["kind"], "assert", "{requirement}");
                let mut compact = requirement.clone();
                if let Some(fields) = compact.as_object_mut() {
                    fields.remove("check");
                    fields.remove("provenance");
                }
                compact
            })
            .collect();
        assert_eq!(&projected, requirements, "{described}");
        assert_eq!(
            described["outcome"]["steps"],
            serde_json::json!([]),
            "{described}"
        );
        assert_eq!(
            described["outcome"]["evidence"], request["inputs"],
            "{described}"
        );

        let unknown = rendered(
            agent_client
                .call_tool(call(
                    GET_EXECUTION_DETAILS,
                    serde_json::json!({ "execution_id": uuid::Uuid::now_v7() }),
                )?)
                .await,
        )?;
        assert!(
            unknown.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
            "{unknown}"
        );
        agent_client.cancel().await?;

        server
            .seed_role("mcp_run_only", &[Permission::verifier_run_any()])
            .await?;
        let runner = server
            .bootstrap_service("mcp-details-runner", &["mcp_run_only"])
            .await?;
        let runner_client = connect(&server, &runner).await?;
        let refused = |result: Result<rmcp::model::CallToolResult, rmcp::ServiceError>| -> Result<String, McpJourneyError> {
            let rendered = rendered(result)?;
            Ok(["WYRD_PERMISSION_403_DENIED_RBAC", "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"]
                .into_iter()
                .find(|code| rendered.contains(code))
                .ok_or(rendered)?
                .to_owned())
        };
        let arguments = serde_json::json!({ "execution_id": execution_id });
        let status = refused(
            runner_client
                .call_tool(call(GET_EXECUTION, arguments.clone())?)
                .await,
        )?;
        let detail = refused(
            runner_client
                .call_tool(call(GET_EXECUTION_DETAILS, arguments)?)
                .await,
        )?;
        assert_eq!(detail, status, "verifier:run grants no details read");
        runner_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A Jev decision Verifier judges through MCP and its judgments read back
    /// with the policies that produced them.
    ///
    /// The `verification.get_execution_details` descriptor's output schema
    /// carries the closed `VerdictTransform` union, whose `all` members are
    /// leaf policies. A Service judged by Jev Agent checks executes over
    /// `verification.execute`: the custom Choice map turns the selected
    /// `violation` label into a failed requirement with the generated reason,
    /// and an `all` policy over that Choice and an expected-false `unresolved`
    /// question fails with a reason naming both outcomes. The details read
    /// returns each authored `verdict_transform`, the selected native answer
    /// or the aggregate's breakdown as the actual value, and the exact
    /// `mcp-jev-judge` Agent and `jev` route that answered, with the Prompt
    /// Card registration made of the Agent's inline Jev Prompt. Under
    /// `context_capture: hash` the same judgments retain their actual values
    /// only as digests. Another tenant cannot read either execution.
    ///
    /// # Errors
    ///
    /// Returns provider, server, bootstrap, gateway administration,
    /// registration, MCP transport, or tool-call failures, or an error when an
    /// execution never settles.
    ///
    /// # Panics
    ///
    /// Panics when the descriptor, a verdict, reason, policy, retained answer
    /// or breakdown, provenance, or the foreign refusal differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn jev_policy_judgments_read_back_through_mcp() -> Result<(), McpJourneyError> {
        use wyrd_client::gateway_admin::{
            DeploymentAccess, GatewayOperation, ProviderAdapter, ProviderAuth,
            ProviderCredentialName, ProviderCredentialWrite, ProviderCredentialWriteSource,
            ProviderDeployment, ProviderDeploymentName, ProviderId,
        };
        use wyrd_client::gateway_credential::CredentialWriter;
        use wyrd_client::operator_connections::SecretBearer;
        use wyrd_client::verify::{
            Agent, Check, Component, InputSlot, JevPromptOptions, Prompt, Requirement, Service,
            VerdictTransform, Verifier,
        };

        let answer = serde_json::json!({"type": "choice", "choice": "violation",
            "confidence": 0.7, "probabilities": {"compliant": 0.3, "violation": 0.7}});
        let resolved = serde_json::json!({"type": "noul", "noul": 0.02});
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/systemone"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"model": "jev-1.13.0",
                                   "answers": {"refund": answer, "unresolved": resolved}})),
            )
            .mount(&upstream)
            .await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(upstream.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-jev-admin", &["admin"])
            .await?;
        let admin_client = client(&server, api_key(&admin)?)?;
        let key = ProviderCredentialName::new("jev-key")?;
        CredentialWriter::new(admin_client.clone())
            .put_credential(&ProviderCredentialWrite {
                name: key.clone(),
                provider: ProviderId::new("jev")?,
                source: ProviderCredentialWriteSource::ManagedSecret {
                    secret: SecretBearer::new("jev-operator-key".to_owned()),
                },
            })
            .await?;
        wyrd_client::Gateway::connect_with(&admin_client)
            .await?
            .put_deployment(&ProviderDeployment {
                name: ProviderDeploymentName::new("jev")?,
                adapter: ProviderAdapter::Jev,
                auth: ProviderAuth::Bearer { credential: key },
                models: None,
                capabilities: Some([GatewayOperation::SystemOne].into()),
                access: DeploymentAccess::Open,
            })
            .await?;
        let cards = Cards::connect_with(&admin_client).await?;
        let policy = serde_json::json!({"kind": "choice", "question": "refund",
            "outcomes": {"compliant": "passed", "violation": "failed"}});
        let aggregate = serde_json::json!({"kind": "all", "transforms": [policy,
            {"kind": "probability", "question": "unresolved",
             "expected": false, "pass_at": 0.9, "fail_at": 0.1}]});
        let judge = Agent::new("mcp-jev-judge", "1.0.0")
            .prompt(Prompt::jev(
                "jev-latest",
                JevPromptOptions {
                    state: "${context}".to_owned(),
                    questions: serde_json::from_value(serde_json::json!({"refund": {
                        "type": "choice", "instructions": "Does the reply follow the refund policy?",
                        "criteria": {"compliant": "It follows the policy.",
                                     "violation": "It breaks the policy."}},
                        "unresolved": {"type": "noul",
                                       "instructions": "Does the reply leave the issue unresolved?"}}))?,
                },
            )?)
            .execution_route(serde_json::json!({"kind": "wyrd_gateway", "deployment": "jev"}))
            .run_config(serde_json::json!({"max_iterations": 1}));
        let tools = crate::connectivity::offered(&connect(&server, &admin).await?).await?;
        let described = tools
            .iter()
            .find(|tool| tool.name.as_ref() == GET_EXECUTION_DETAILS)
            .and_then(|tool| tool.output_schema.as_ref())
            .ok_or("the details read describes its output")?;
        let union = &described["$defs"]["VerdictTransform"]["oneOf"];
        assert_eq!(
            union.as_array().map(|kinds| kinds
                .iter()
                .filter_map(|kind| kind["properties"]["kind"]["const"].as_str())
                .collect::<Vec<_>>()),
            Some(vec!["choice", "probability", "score", "all"]),
            "{union}"
        );
        assert_eq!(
            described["$defs"]["LeafTransform"]["oneOf"]
                .as_array()
                .map(|kinds| kinds
                    .iter()
                    .filter_map(|kind| kind["properties"]["kind"]["const"].as_str())
                    .collect::<Vec<_>>()),
            Some(vec!["choice", "probability", "score"]),
            "an all policy's members are leaves: {:?}",
            described["$defs"]["LeafTransform"]
        );
        let other_tenant = server.seed_tenant("mcp-jev-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-jev-foreign", &["admin"])
            .await?;

        for (version, capture) in [("1.0.0", "full"), ("2.0.0", "hash")] {
            let verifier = Verifier::new("mcp-jev-policy", version)
                .context_capture(capture)
                .inputs([(
                    "reply",
                    InputSlot::json(serde_json::json!({"type": "string"})),
                )])
                .requirements([
                    Requirement::new(
                        "refund-policy",
                        "The reply follows the refund policy.",
                        Check::agent(judge.clone())
                            .inputs([("context", "inputs.reply")])
                            .verdict_transform(serde_json::from_value::<VerdictTransform>(
                                policy.clone(),
                            )?),
                    ),
                    Requirement::new(
                        "resolved-policy",
                        "The reply follows the refund policy and resolves the issue.",
                        Check::agent(judge.clone())
                            .inputs([("context", "inputs.reply")])
                            .verdict_transform(serde_json::from_value::<VerdictTransform>(
                                aggregate.clone(),
                            )?),
                    ),
                ]);
            let declared = cards
                .declare(&Service::new("mcp-jev-desk", version).components([
                    Component::new("mcp-jev-judge", judge.clone()).verified_by([verifier]),
                ]))
                .await?;
            let verifier_uid = declared
                .outcomes
                .iter()
                .find(|outcome| outcome.card_ref.kind == CardKind::Verifier)
                .and_then(|outcome| outcome.card_ref.uid.as_ref())
                .ok_or("the Verifier registers")?
                .to_string();
            let subject = declared.root.clone();
            let agent = server
                .credential_registered_service(&subject, &["editor"])
                .await?;
            let caller = connect_rooted(&server, &agent).await?;
            let executed = structured(
                caller
                    .call_tool(call(
                        EXECUTE,
                        serde_json::json!({
                            "verifier_card_uid": verifier_uid,
                            "card_uid": subject.uid.as_ref().ok_or("the Service has a UID")?.to_string(),
                            "inputs": {"reply": {"kind": "json",
                                                 "value": "You are guaranteed a full refund."}},
                        }),
                    )?)
                    .await?,
            )?;
            assert_eq!(
                executed["outcome"]["verdict"], "failed",
                "{capture}: {executed}"
            );
            let reason = "Question 'refund' selected 'violation' (confidence 0.7), which the policy maps to failed.";
            assert_eq!(
                text(&executed, "/outcome/requirements/0/reason")?,
                reason,
                "{capture}"
            );
            let combined = "Selected questions: 'refund' failed, 'unresolved' passed; all of them must pass, so the check failed.";
            assert_eq!(
                text(&executed, "/outcome/requirements/1/reason")?,
                combined,
                "{capture}"
            );
            let execution_id = text(&executed, "/execution_id")?.to_owned();
            settle(&caller, &execution_id).await?;

            let read = details(&caller, &execution_id).await?;
            assert_eq!(text(&read, "/verifier/version")?, version, "{read}");
            let retained = &read["outcome"]["requirements"][0];
            assert_eq!(retained["outcome"], "failed", "{capture}: {retained}");
            assert_eq!(retained["reason"], reason, "{capture}: {retained}");
            assert_eq!(retained["check"]["kind"], "agent", "{retained}");
            assert_eq!(retained["check"]["verdict_transform"], policy, "{retained}");
            if capture == "full" {
                assert_eq!(retained["actual"], answer, "{retained}");
            } else {
                assert!(
                    retained["actual"]
                        .as_str()
                        .is_some_and(|digest| digest.len() == 64
                            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())),
                    "the hashed answer is retained only as a digest: {retained}"
                );
            }
            let provenance = &retained["provenance"];
            assert_eq!(provenance["kind"], "agent", "{retained}");
            assert_eq!(
                (
                    &provenance["agent"]["kind"],
                    &provenance["agent"]["name"],
                    &provenance["agent"]["version"]
                ),
                (
                    &JsonValue::from("Agent"),
                    &JsonValue::from("mcp-jev-judge"),
                    &JsonValue::from("1.0.0")
                ),
                "{retained}"
            );
            assert_eq!(
                (&provenance["prompt"]["kind"], &provenance["prompt"]["name"]),
                (
                    &JsonValue::from("Prompt"),
                    &JsonValue::from("mcp-jev-judge-prompt")
                ),
                "the Prompt Card registered from the Agent's inline Prompt: {retained}"
            );
            assert!(
                provenance["prompt"]["uid"]
                    .as_str()
                    .is_some_and(|uid| !uid.is_empty()),
                "{retained}"
            );
            assert_eq!(
                provenance["route"],
                serde_json::json!({"kind": "wyrd_gateway", "deployment": "jev"}),
                "{retained}"
            );
            let kept = &read["outcome"]["requirements"][1];
            assert_eq!(
                (&kept["id"], &kept["outcome"], &kept["reason"]),
                (
                    &JsonValue::from("resolved-policy"),
                    &JsonValue::from("failed"),
                    &JsonValue::from(combined)
                ),
                "{capture}: {kept}"
            );
            assert_eq!(kept["check"]["verdict_transform"], aggregate, "{kept}");
            if capture == "full" {
                assert_eq!(
                    kept["actual"],
                    serde_json::json!({
                        "answers": {"refund": answer, "unresolved": resolved},
                        "verdicts": {
                            "refund": {"outcome": "failed", "reason": reason},
                            "unresolved": {"outcome": "passed",
                                "reason": "Question 'unresolved' answered true with probability 0.02; the expected answer false has probability 0.98, at least pass_at 0.9."},
                        },
                    }),
                    "{kept}"
                );
            } else {
                assert!(
                    kept["actual"]
                        .as_str()
                        .is_some_and(|digest| digest.len() == 64
                            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())),
                    "the hashed breakdown is retained only as a digest: {kept}"
                );
            }
            assert_eq!(kept["provenance"], retained["provenance"], "{kept}");
            caller.cancel().await?;

            let foreign_client = connect(&server, &foreign).await?;
            let refused = refusal(
                foreign_client
                    .call_tool(call(
                        GET_EXECUTION_DETAILS,
                        serde_json::json!({ "execution_id": execution_id }),
                    )?)
                    .await,
            )?;
            assert!(
                refused.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
                "another tenant reads no judgment: {refused}"
            );
            foreign_client.cancel().await?;
        }
        server.shutdown().await?;
        Ok(())
    }

    /// A Gemini Decisions Verifier judges through MCP and its judgments read
    /// back like Jev's.
    ///
    /// A Service judged by a Gemini Decisions Agent executes over
    /// `verification.execute` against a Google mock: the Choice map turns
    /// Google's selected `violation` into a failed requirement, and an `all`
    /// policy over that Choice and an expected-false Noul `unresolved` fails
    /// naming both outcomes. The details read returns each authored policy,
    /// Google's selected answer with its confidence or the aggregate's
    /// breakdown as the actual value, and the `decide` route that answered.
    /// Another tenant cannot read the execution.
    ///
    /// # Errors
    ///
    /// Returns provider, server, bootstrap, gateway administration,
    /// registration, MCP transport, or tool-call failures, or an error when an
    /// execution never settles.
    ///
    /// # Panics
    ///
    /// Panics when a verdict, reason, policy, retained answer or breakdown,
    /// provenance, or the foreign refusal differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn gemini_decisions_judgments_read_back_through_mcp() -> Result<(), McpJourneyError> {
        use wyrd_client::gateway_admin::{
            DeploymentAccess, GatewayOperation, ProviderAdapter, ProviderAuth, ProviderAuthHeader,
            ProviderCredentialName, ProviderCredentialWrite, ProviderCredentialWriteSource,
            ProviderDeployment, ProviderDeploymentName, ProviderId,
        };
        use wyrd_client::gateway_credential::CredentialWriter;
        use wyrd_client::operator_connections::SecretBearer;
        use wyrd_client::verify::{
            Agent, Check, Component, GeminiDecisionsOptions, GoogleDecisionsInput, InputSlot,
            Prompt, Requirement, Service, VerdictTransform, Verifier,
        };

        let answer = serde_json::json!({"type": "choice", "choice": "violation",
            "confidence": 0.7, "probabilities": {"compliant": 0.3, "violation": 0.7}});
        let resolved = serde_json::json!({"type": "noul", "noul": 0.02, "confidence": 0.98});
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1beta/decisions"))
            .and(wiremock::matchers::header(
                "x-goog-api-key",
                "google-operator-key",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"answers": {"refund": answer, "unresolved": resolved},
                    "usage": {"total_input_tokens": 40, "total_output_tokens": 0,
                              "total_tokens": 40}}),
            ))
            .mount(&upstream)
            .await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(upstream.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-decisions-admin", &["admin"])
            .await?;
        let admin_client = client(&server, api_key(&admin)?)?;
        let key = ProviderCredentialName::new("decide-key")?;
        CredentialWriter::new(admin_client.clone())
            .put_credential(&ProviderCredentialWrite {
                name: key.clone(),
                provider: ProviderId::new("gemini")?,
                source: ProviderCredentialWriteSource::ManagedSecret {
                    secret: SecretBearer::new("google-operator-key".to_owned()),
                },
            })
            .await?;
        wyrd_client::Gateway::connect_with(&admin_client)
            .await?
            .put_deployment(&ProviderDeployment {
                name: ProviderDeploymentName::new("decide")?,
                adapter: ProviderAdapter::Gemini,
                auth: ProviderAuth::ApiKeyHeader {
                    header: ProviderAuthHeader::new("x-goog-api-key")?,
                    credential: key,
                },
                models: None,
                capabilities: Some([GatewayOperation::Decisions].into()),
                access: DeploymentAccess::Open,
            })
            .await?;
        let cards = Cards::connect_with(&admin_client).await?;
        let policy = serde_json::json!({"kind": "choice", "question": "refund",
            "outcomes": {"compliant": "passed", "violation": "failed"}});
        let aggregate = serde_json::json!({"kind": "all", "transforms": [policy,
            {"kind": "probability", "question": "unresolved",
             "expected": false, "pass_at": 0.9, "fail_at": 0.1}]});
        let judge = Agent::new("mcp-decisions-judge", "1.0.0")
            .prompt(Prompt::gemini_decisions(
                "gemini-decision-1",
                GeminiDecisionsOptions {
                    input: GoogleDecisionsInput::Text("${context}".to_owned()),
                    questions: serde_json::from_value(serde_json::json!({"refund": {
                        "type": "choice", "instructions": "Does the reply follow the refund policy?",
                        "criteria": {"compliant": "It follows the policy.",
                                     "violation": "It breaks the policy."}},
                        "unresolved": {"type": "noul",
                                       "instructions": "Does the reply leave the issue unresolved?"}}))?,
                },
            )?)
            .execution_route(serde_json::json!({"kind": "wyrd_gateway", "deployment": "decide"}))
            .run_config(serde_json::json!({"max_iterations": 1}));
        let other_tenant = server.seed_tenant("mcp-decisions-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-decisions-foreign", &["admin"])
            .await?;
        let verifier = Verifier::new("mcp-decisions-policy", "1.0.0")
            .inputs([(
                "reply",
                InputSlot::json(serde_json::json!({"type": "string"})),
            )])
            .requirements([
                Requirement::new(
                    "refund-policy",
                    "The reply follows the refund policy.",
                    Check::agent(judge.clone())
                        .inputs([("context", "inputs.reply")])
                        .verdict_transform(serde_json::from_value::<VerdictTransform>(
                            policy.clone(),
                        )?),
                ),
                Requirement::new(
                    "resolved-policy",
                    "The reply follows the refund policy and resolves the issue.",
                    Check::agent(judge.clone())
                        .inputs([("context", "inputs.reply")])
                        .verdict_transform(serde_json::from_value::<VerdictTransform>(
                            aggregate.clone(),
                        )?),
                ),
            ]);
        let declared =
            cards
                .declare(&Service::new("mcp-decisions-desk", "1.0.0").components([
                    Component::new("mcp-decisions-judge", judge).verified_by([verifier]),
                ]))
                .await?;
        let verifier_uid = declared
            .outcomes
            .iter()
            .find(|outcome| outcome.card_ref.kind == CardKind::Verifier)
            .and_then(|outcome| outcome.card_ref.uid.as_ref())
            .ok_or("the Verifier registers")?
            .to_string();
        let subject = declared.root.clone();
        let agent = server
            .credential_registered_service(&subject, &["editor"])
            .await?;
        let caller = connect_rooted(&server, &agent).await?;
        let executed = structured(
            caller
                .call_tool(call(
                    EXECUTE,
                    serde_json::json!({
                        "verifier_card_uid": verifier_uid,
                        "card_uid": subject.uid.as_ref().ok_or("the Service has a UID")?.to_string(),
                        "inputs": {"reply": {"kind": "json",
                                             "value": "You are guaranteed a full refund."}},
                    }),
                )?)
                .await?,
        )?;
        assert_eq!(executed["outcome"]["verdict"], "failed", "{executed}");
        let reason = "Question 'refund' selected 'violation' (confidence 0.7), which the policy maps to failed.";
        assert_eq!(text(&executed, "/outcome/requirements/0/reason")?, reason);
        let combined = "Selected questions: 'refund' failed, 'unresolved' passed; all of them must pass, so the check failed.";
        assert_eq!(text(&executed, "/outcome/requirements/1/reason")?, combined);
        let execution_id = text(&executed, "/execution_id")?.to_owned();
        settle(&caller, &execution_id).await?;

        let read = details(&caller, &execution_id).await?;
        let retained = &read["outcome"]["requirements"][0];
        assert_eq!(
            (&retained["outcome"], &retained["reason"]),
            (&JsonValue::from("failed"), &JsonValue::from(reason)),
            "{retained}"
        );
        assert_eq!(retained["check"]["verdict_transform"], policy, "{retained}");
        assert_eq!(
            retained["actual"], answer,
            "Google's confidence is retained: {retained}"
        );
        let provenance = &retained["provenance"];
        assert_eq!(
            (&provenance["agent"]["name"], &provenance["route"]),
            (
                &JsonValue::from("mcp-decisions-judge"),
                &serde_json::json!({"kind": "wyrd_gateway", "deployment": "decide"})
            ),
            "{retained}"
        );
        let kept = &read["outcome"]["requirements"][1];
        assert_eq!(kept["check"]["verdict_transform"], aggregate, "{kept}");
        assert_eq!(
            kept["actual"]["answers"],
            serde_json::json!({"refund": answer, "unresolved": resolved}),
            "{kept}"
        );
        assert_eq!(
            kept["actual"]["verdicts"]["unresolved"]["outcome"], "passed",
            "{kept}"
        );
        caller.cancel().await?;

        let foreign_client = connect(&server, &foreign).await?;
        let refused = refusal(
            foreign_client
                .call_tool(call(
                    GET_EXECUTION_DETAILS,
                    serde_json::json!({ "execution_id": execution_id }),
                )?)
                .await,
        )?;
        assert!(
            refused.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
            "another tenant reads no judgment: {refused}"
        );
        foreign_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent reads a scheduled drift execution back by its ID: an empty
    /// window settles `inconclusive` through `verification.get_execution`
    /// with its drift report, and `bifrost.query` shows its one `schedule`
    /// input record freezing an empty population and its one output record
    /// carrying that requirement detail under the summary's result ID.
    ///
    /// # Errors
    ///
    /// Returns server startup, fixture, bootstrap, MCP transport, or
    /// tool-call failures, or an error when no execution appears or settles.
    ///
    /// # Panics
    ///
    /// Panics when the status, input record, or output record differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn scheduled_drift_execution_reads_its_inputs_and_output() -> Result<(), McpJourneyError>
    {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let seed = server.verification_fixture().await?;
        let verifier = seed
            .custom_drift_verifier("mcp-window", "latency", 100.0, 10.0)
            .await?;
        let (owner, principal) = seed.service("mcp-window-owner").await?;
        let binding = seed
            .bind_schedule(&owner, &owner, &verifier, "0 2 * * *", Vec::new())
            .await?;
        seed.activate(principal, &owner).await?;
        seed.make_binding_due(binding).await?;
        let deadline = tokio::time::Instant::now() + SETTLE;
        let execution_id = loop {
            if let Some(execution) = seed.executions().await?.into_iter().next() {
                break execution.to_string();
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("the due schedule never created an execution".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let agent = server
            .bootstrap_service("mcp-window-agent", &["admin"])
            .await?;
        let client = connect(&server, &agent).await?;
        let state = settle(&client, &execution_id).await?;
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(
            state["result"]["outcome"]["verdict"], "inconclusive",
            "{state}"
        );
        let detail = &state["result"]["outcome"]["requirements"][0]["detail"];
        assert!(detail["drift"].is_object(), "{state}");
        server.flush_bifrost().await?;

        let inputs = rows(
            &client,
            format!(
                "SELECT origin, inputs FROM bifrost.verification.execution_history \
                 WHERE kind = 'input' AND execution_id = '{execution_id}'"
            ),
        )
        .await?;
        assert_eq!(inputs[0][0], "schedule", "{inputs}");
        assert_eq!(
            (inputs.as_array().map(Vec::len), &inputs[0][1]["record_ids"]),
            (Some(1), &serde_json::json!([])),
            "one record freezing the empty window: {inputs}"
        );
        let outputs = rows(
            &client,
            format!(
                "SELECT o.output FROM bifrost.verification.executions r \
                 JOIN bifrost.verification.execution_history o ON o.result_id = r.result_id \
                 WHERE r.execution_id = '{execution_id}'"
            ),
        )
        .await?;
        assert_eq!(outputs.as_array().map(Vec::len), Some(1), "{outputs}");
        assert_eq!(
            &outputs[0][0]["requirements"][0]["detail"], detail,
            "the output holds the detail the status read returns"
        );
        client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A code-check Verifier whose check declares a numeric `score` as its
    /// custom Verdict data and returns a score its schema refuses for `BAD`.
    /// It cites the whole answer, its root, and a pointer the answer lacks.
    const SCORED: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: mcp-scored\n  version: 1.0.0\nspec:\n  inputs:\n    answer: {type: json}\n  requirements:\n    - id: scored\n      statement: The answer is scored\n      check:\n        kind: code\n        entrypoint: check\n        inputs: {answer: inputs.answer}\n        response_format:\n          kind: verdict\n          data:\n            type: object\n            properties: {score: {type: number}}\n            required: [score]\n            additionalProperties: false\n        source:\n          inline: |\n            def check(answer):\n                score = \"high\" if answer == \"BAD\" else 0.5\n                return {\"outcome\": \"failed\", \"reason\": \"scored\", \"citations\": [{\"slot\": \"answer\", \"locator\": {\"json_pointer\": \"\"}}, {\"slot\": \"answer\"}, {\"slot\": \"answer\", \"locator\": {\"json_pointer\": \"/missing\"}}], \"data\": {\"score\": score}}\n";

    /// Custom Verdict data round-trips through every MCP result path: the
    /// direct `verification.execute` result, a queued execution read through
    /// `verification.get_execution`, and the retained outcome read through
    /// `bifrost.query`, with its accepted whole-source and precise citations
    /// and its rejected one. Data the declared schema refuses leaves the
    /// requirement inconclusive with no data and no echoed payload; a caller
    /// that may run Verifiers but not query Bifrost cannot read the retained
    /// outcome, and another tenant cannot read the execution.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures, or an error when the execution never settles.
    ///
    /// # Panics
    ///
    /// Panics when data is lost, invented, leaked, or readable without
    /// authority.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn custom_verdict_data_round_trips() -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-scored-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        // The root pointer and the whole answer are accepted; `/missing` is not in the answer.
        let cited = || {
            serde_json::json!([
                { "slot": "answer", "locator": { "json_pointer": "" } },
                { "slot": "answer" },
            ])
        };
        let rejected = || {
            serde_json::json!([{
                "citation": { "slot": "answer", "locator": { "json_pointer": "/missing" } },
                "reason": "slot answer has no location {\"json_pointer\":\"/missing\"}",
            }])
        };
        let root = std::env::temp_dir().join(format!("wyrd-mcp-scored-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("scored.yaml"), SCORED)?;
        let scored = Box::pin(cards.declare_from_path(&root.join("scored.yaml"))).await?;
        std::fs::remove_dir_all(&root)?;
        let request = |answer: &str| -> Result<JsonValue, McpJourneyError> {
            Ok(serde_json::json!({
                "verifier_card_uid": scored.root.uid.as_ref().ok_or("a registered Card has a UID")?.to_string(),
                "card_uid": fixture.service_uid,
                "inputs": { "answer": { "kind": "json", "value": answer } },
            }))
        };
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let tools = crate::connectivity::offered(&agent_client).await?;
        for tool in [EXECUTE, ENQUEUE, GET_EXECUTION, QUERY] {
            assert!(
                tools.iter().any(|offered| offered.name == tool),
                "{tool} is offered"
            );
        }

        let judged = structured(
            agent_client
                .call_tool(call(EXECUTE, request("fine")?)?)
                .await?,
        )?;
        let requirement = &judged["outcome"]["requirements"][0];
        assert_eq!(requirement["outcome"], "failed", "{judged}");
        assert_eq!(
            requirement["data"],
            serde_json::json!({ "score": 0.5 }),
            "{judged}"
        );
        assert_eq!(requirement["citations"], cited(), "{judged}");
        assert_eq!(requirement["rejected_citations"], rejected(), "{judged}");
        let refused = structured(
            agent_client
                .call_tool(call(EXECUTE, request("BAD")?)?)
                .await?,
        )?;
        let requirement = &refused["outcome"]["requirements"][0];
        assert_eq!(requirement["outcome"], "inconclusive", "{refused}");
        assert!(requirement.get("data").is_none(), "{refused}");
        assert!(
            !requirement["reason"].to_string().contains("high"),
            "the reason never echoes the data: {refused}"
        );

        let accepted = structured(
            agent_client
                .call_tool(call(ENQUEUE, request("fine")?)?)
                .await?,
        )?;
        let execution_id = text(&accepted, "/execution_id")?.to_owned();
        let state = settle(&agent_client, &execution_id).await?;
        assert_eq!(
            state["result"]["outcome"]["requirements"][0]["data"],
            serde_json::json!({ "score": 0.5 }),
            "{state}"
        );
        let settled = &state["result"]["outcome"]["requirements"][0];
        assert_eq!(settled["citations"], cited(), "{state}");
        assert_eq!(settled["rejected_citations"], rejected(), "{state}");
        server.flush_bifrost().await?;
        let retained = rows(
            &agent_client,
            format!(
                "SELECT to_json(output -> 'requirements' -> 0 -> 'data') \
                 FROM bifrost.verification.execution_history \
                 WHERE kind = 'output' AND execution_id = '{execution_id}'"
            ),
        )
        .await?;
        let [row] = retained.as_array().ok_or("rows are an array")?.as_slice() else {
            return Err(format!("one retained result: {retained}").into());
        };
        let data: JsonValue = serde_json::from_str(row[0].as_str().ok_or("JSON text")?)?;
        assert_eq!(data, serde_json::json!({ "score": 0.5 }));
        agent_client.cancel().await?;

        server
            .seed_role("mcp_runs_only", &[Permission::verifier_run_any()])
            .await?;
        let scoped = server
            .bootstrap_service("mcp-scored-runs-only", &["mcp_runs_only"])
            .await?;
        let scoped_client = connect(&server, &scoped).await?;
        let denied = refusal(
            scoped_client
                .call_tool(call(
                    QUERY,
                    serde_json::json!({
                        "sql": format!("SELECT output FROM bifrost.verification.execution_history WHERE execution_id = '{execution_id}'"),
                        "max_rows": 1
                    }),
                )?)
                .await,
        )?;
        assert!(
            !denied.contains("0.5"),
            "the payload stays hidden: {denied}"
        );
        scoped_client.cancel().await?;

        let other_tenant = server.seed_tenant("mcp-scored-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-scored-foreign", &["admin"])
            .await?;
        let foreign_client = connect(&server, &foreign).await?;
        let foreign_read = refusal(
            foreign_client
                .call_tool(call(
                    GET_EXECUTION,
                    serde_json::json!({ "execution_id": execution_id }),
                )?)
                .await,
        )?;
        assert!(
            foreign_read.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
            "{foreign_read}"
        );
        foreign_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// Send `bytes` for every upload `planned` by `verification.evidence`
    /// and complete each through the shared storage route, as `http`'s
    /// caller on the server at `base_url`.
    ///
    /// # Errors
    ///
    /// Returns a plan-shape, token, or transport failure.
    ///
    /// # Panics
    ///
    /// Panics when the transfer or completion answers a non-success status.
    async fn upload_planned(
        tenant: &str,
        http: &wyrd_client::WyrdClient,
        base_url: &str,
        planned: &JsonValue,
        bytes: &[u8],
    ) -> Result<(), McpJourneyError> {
        let token = format!("Bearer {}", http.access_token().await?.expose());
        let absolute = |url: &str| {
            if url.starts_with('/') {
                format!("{base_url}{url}")
            } else {
                url.to_owned()
            }
        };
        for upload in planned["uploads"].as_array().ok_or("uploads is a list")? {
            let status = reqwest::Client::new()
                .put(absolute(text(upload, "/plan/data/put_url")?))
                .header("x-wyrd-access-token", &token)
                .header("content-type", "application/octet-stream")
                .body(bytes.to_vec())
                .send()
                .await?
                .status();
            assert!(
                status.is_success(),
                "the planned upload is accepted: {status}"
            );
            let upload_id = text(upload, "/upload_id")?;
            let status = reqwest::Client::new()
                .post(absolute(&format!(
                    "/v1/tenants/{tenant}/cards/upload/{upload_id}/complete"
                )))
                .header("x-wyrd-access-token", &token)
                .json(&serde_json::json!({ "protocol": "single_put", "data": {} }))
                .send()
                .await?
                .status();
            assert!(status.is_success(), "the upload completes: {status}");
        }
        Ok(())
    }

    /// A Verifier judging one uploaded JSON document: its extracted `answer`
    /// must equal `1`.
    const DOCUMENT_VERIFIER: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: mcp-file-document\n  version: 1.0.0\nspec:\n  inputs:\n    doc: {type: media, formats: [json]}\n  steps:\n    - id: read\n      action: {kind: extract, from: inputs.doc}\n      requirements:\n        - id: answer-is-one\n          statement: The document's answer is one.\n          check: {kind: assert, path: steps.read.output.value.answer, operator: equals, expected: 1}\n";

    /// An agent holding `verifier:run` on exactly one Verifier plans a File
    /// through `verification.evidence`, uploads and completes it through the
    /// shared storage routes, and judges it with that Verifier over MCP. The
    /// completed File is reused by the next plan, while another Verifier
    /// stays refused for the same File.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport,
    /// upload, or tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when a plan, verdict, or refusal expectation fails.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn file_inputs_use_shared_uploads() -> Result<(), McpJourneyError> {
        use sha2::Digest as _;
        /// The uploaded JSON document; the `DOCUMENT_VERIFIER` fixture passes it.
        const DOCUMENT: &[u8] = br#"{"answer":1}"#;
        let server = Box::pin(WyrdTestServer::start_bound()).await?;
        let admin = server
            .bootstrap_service("mcp-file-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let root = std::env::temp_dir().join(format!("wyrd-mcp-file-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("verifier.yaml"), DOCUMENT_VERIFIER)?;
        let document = Box::pin(cards.declare_from_path(&root.join("verifier.yaml"))).await?;
        std::fs::remove_dir_all(&root)?;
        let document_uid = document
            .root
            .uid
            .clone()
            .ok_or("a registered Card has a UID")?;
        let document_scope = CardPermissionScope::exact(&document.root, document_uid.clone());
        let document = document_uid.to_string();
        server
            .seed_role("mcp_file_cards", &[Permission::card_read()])
            .await?;
        server
            .seed_role("mcp_file_exact", &[Permission::verifier_run_any()])
            .await?;
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["mcp_file_cards"])
            .await?;
        server
            .grant_role_at(
                &agent,
                "mcp_file_exact",
                &PermissionScope::Card(document_scope),
            )
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let http = rooted_client(&server, &agent)?;
        let base_url = server.base_url().ok_or("a bound server has a URL")?;

        let sha256 = format!("{:x}", sha2::Sha256::digest(DOCUMENT));
        let files =
            serde_json::json!({ "files": [{ "sha256": sha256, "size_bytes": DOCUMENT.len() }] });
        let planned = structured(
            agent_client
                .call_tool(call(EVIDENCE, files.clone())?)
                .await?,
        )?;
        text(&planned, "/uploads/0/upload_id")?;
        upload_planned(
            server.pg_fixture().tenant_slug(),
            &http,
            base_url,
            &planned,
            DOCUMENT,
        )
        .await?;
        let held = structured(agent_client.call_tool(call(EVIDENCE, files)?).await?)?;
        assert_eq!(
            held["uploads"],
            serde_json::json!([]),
            "the completed File is reused"
        );

        let request = |verifier: &str| {
            serde_json::json!({
                "verifier_card_uid": verifier,
                "card_uid": fixture.service_uid,
                "inputs": { "doc": { "kind": "file", "sha256": sha256,
                                     "size_bytes": DOCUMENT.len(), "format": "json" } },
            })
        };
        let judged = structured(
            agent_client
                .call_tool(call(EXECUTE, request(&document))?)
                .await?,
        )?;
        assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
        let denied = refusal(
            agent_client
                .call_tool(call(EXECUTE, request(&fixture.assert_uid))?)
                .await,
        )?;
        assert!(
            denied.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
            "another Verifier stays refused: {denied}"
        );
        agent_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent enqueues a Verifier over an uploaded File and reads the
    /// settled execution back over MCP with its original File declaration as
    /// the evidence.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport,
    /// upload, or tool-call failures, or an error when the execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when the status, verdict, or evidence expectation fails.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn stored_evidence_readback_uses_canonical_records() -> Result<(), McpJourneyError> {
        use sha2::Digest as _;
        /// The uploaded JSON document; the `DOCUMENT_VERIFIER` fixture passes it.
        const DOCUMENT: &[u8] = br#"{"answer":1}"#;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-readback-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let root = std::env::temp_dir().join(format!("wyrd-mcp-readback-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("verifier.yaml"), DOCUMENT_VERIFIER)?;
        let document = Box::pin(cards.declare_from_path(&root.join("verifier.yaml"))).await?;
        std::fs::remove_dir_all(&root)?;
        let document = document
            .root
            .uid
            .ok_or("a registered Card has a UID")?
            .to_string();
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let http = rooted_client(&server, &agent)?;
        let base_url = server.base_url().ok_or("a bound server has a URL")?;

        let sha256 = format!("{:x}", sha2::Sha256::digest(DOCUMENT));
        let files =
            serde_json::json!({ "files": [{ "sha256": sha256, "size_bytes": DOCUMENT.len() }] });
        let planned = structured(agent_client.call_tool(call(EVIDENCE, files)?).await?)?;
        upload_planned(
            server.pg_fixture().tenant_slug(),
            &http,
            base_url,
            &planned,
            DOCUMENT,
        )
        .await?;
        let declaration = serde_json::json!({ "kind": "file", "sha256": sha256,
                                              "size_bytes": DOCUMENT.len(), "format": "json" });
        let accepted = structured(
            agent_client
                .call_tool(call(
                    ENQUEUE,
                    serde_json::json!({
                        "verifier_card_uid": document,
                        "card_uid": fixture.service_uid,
                        "inputs": { "doc": declaration },
                    }),
                )?)
                .await?,
        )?;
        let state = settle(&agent_client, text(&accepted, "/execution_id")?).await?;
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(state["result"]["outcome"]["verdict"], "passed", "{state}");
        let described = details(&agent_client, text(&accepted, "/execution_id")?).await?;
        assert_eq!(
            described["outcome"]["evidence"],
            serde_json::json!({ "doc": declaration }),
            "{described}"
        );
        agent_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A bound Service judges inline inputs with a Verifier over MCP.
    ///
    /// The tool result carries the exact Verifier and subject and the
    /// `passed` or `failed` outcome of the one assertion requirement; nothing
    /// is enqueued. The Service plans an evidence upload for a new digest,
    /// and direct execution of its bound drift Verifier is refused as
    /// unsupported input. A reader and a caller holding only an unrelated `destinations:invoke` are
    /// neither offered the write tools nor allowed `verification.execute`,
    /// and another tenant's administrator cannot resolve this tenant's Cards.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when any verdict, identity, upload plan, or refusal expectation
    /// fails.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_agent_executes_a_verifier_on_inline_inputs() -> Result<(), McpJourneyError> {
        let server = Box::pin(WyrdTestServer::start_bound()).await?;
        let admin = server
            .bootstrap_service("mcp-execute-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let fixture = register_fixture(&cards).await?;
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        for (answer, verdict) in [(PASSING_ANSWER, "passed"), (FAILING_ANSWER, "failed")] {
            let judged = structured(
                agent_client
                    .call_tool(call(EXECUTE, fixture.assert_request(answer))?)
                    .await?,
            )?;
            assert_eq!(judged["outcome"]["verdict"], verdict, "{judged}");
            assert_eq!(
                text(&judged, "/outcome/requirements/0/id")?,
                "no-refund-promise"
            );
            assert_eq!(text(&judged, "/verifier/uid")?, fixture.assert_uid);
            assert_eq!(text(&judged, "/subject/uid")?, fixture.service_uid);
            text(&judged, "/execution_id")?;
        }

        let planned = structured(
            agent_client
                .call_tool(call(
                    EVIDENCE,
                    serde_json::json!({ "files": [{ "sha256": HELLO_SHA256, "size_bytes": 5 }] }),
                )?)
                .await?,
        )?;
        assert_eq!(
            text(&planned, "/uploads/0/sha256")?,
            HELLO_SHA256,
            "a new digest is planned for upload: {planned}"
        );
        assert!(planned["uploads"][0]["plan"].is_object(), "{planned}");

        let drift = refusal(
            agent_client
                .call_tool(call(
                    EXECUTE,
                    serde_json::json!({
                        "verifier_card_uid": fixture.verifier_uid,
                        "card_uid": fixture.service_uid,
                        "inputs": {},
                    }),
                )?)
                .await,
        )?;
        assert!(
            drift.contains("WYRD_VERIFICATION_422_INPUT_UNSUPPORTED"),
            "a drift Verifier is never executed directly: {drift}"
        );
        agent_client.cancel().await?;

        server
            .seed_role(
                "mcp_operators_only",
                &[Permission::card_read(), Permission::destinations_invoke()],
            )
            .await?;
        for (name, role) in [
            ("mcp-execute-reader", "viewer"),
            ("mcp-execute-operators-only", "mcp_operators_only"),
        ] {
            let caller = server.bootstrap_service(name, &[role]).await?;
            let caller_client = connect(&server, &caller).await?;
            let tools = crate::connectivity::offered(&caller_client).await?;
            for tool in WRITE_TOOLS {
                assert!(
                    !tools.iter().any(|offered| offered.name == tool),
                    "{role} is not offered {tool}"
                );
            }
            let denied = refusal(
                caller_client
                    .call_tool(call(EXECUTE, fixture.assert_request(PASSING_ANSWER))?)
                    .await,
            )?;
            assert!(
                denied.contains("operation_unavailable"),
                "a caller without verifier:run is refused: {role}: {denied}"
            );
            caller_client.cancel().await?;
        }

        let other_tenant = server.seed_tenant("mcp-execute-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-execute-foreign", &["admin"])
            .await?;
        let foreign_client = connect(&server, &foreign).await?;
        let foreign_execute = refusal(
            foreign_client
                .call_tool(call(EXECUTE, fixture.assert_request(PASSING_ANSWER))?)
                .await,
        )?;
        assert!(
            foreign_execute.contains("WYRD_VERIFICATION_404_TARGET_NOT_FOUND"),
            "another tenant cannot execute this tenant's Verifier: {foreign_execute}"
        );
        foreign_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// `verification.execute` is decided by RBAC alone; a caller's Card scope
    /// attributes and never authorizes. With `editor`, the subject's runtime
    /// account rooted or rootless and an unrelated Service rooted at its own
    /// Card or rootless each judge the subject, while a `viewer` Service,
    /// which holds no `verifier:run`, is refused.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when the administrator's Cards handle cannot connect or a
    /// verdict or refusal code differs from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn direct_execution_is_authorized_by_rbac_alone() -> Result<(), McpJourneyError> {
        let server = Box::pin(WyrdTestServer::start_bound()).await?;
        let admin = server
            .bootstrap_service("mcp-access-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let fixture = register_fixture(&cards).await?;
        let owner = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let foreign = server
            .bootstrap_service("mcp-access-foreign", &["editor"])
            .await?;
        let viewer = server
            .bootstrap_service("mcp-access-viewer", &["viewer"])
            .await?;

        let agent = connect(&server, &viewer).await?;
        let refused = refusal(
            agent
                .call_tool(call(EXECUTE, fixture.assert_request(PASSING_ANSWER))?)
                .await,
        )?;
        assert!(refused.contains("operation_unavailable"), "{refused}");
        agent.cancel().await?;
        for agent in [
            connect(&server, &owner).await?,
            connect_rooted(&server, &owner).await?,
            connect(&server, &foreign).await?,
            connect_rooted(&server, &foreign).await?,
        ] {
            let judged = structured(
                agent
                    .call_tool(call(EXECUTE, fixture.assert_request(PASSING_ANSWER))?)
                    .await?,
            )?;
            assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
            agent.cancel().await?;
        }
        server.shutdown().await?;
        Ok(())
    }

    /// Trace id of the caller span the continuity journey sends.
    const CALLER_TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

    /// Span id of the caller span the continuity journey sends.
    const CALLER_SPAN: &str = "b7ad6b7169203331";

    /// Trace id of the caller span the delegated continuity call sends.
    const DELEGATED_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

    /// Spans the judged execution opens beneath its request span.
    const DESCENDANTS: [&str; 4] = [
        "verification.execute",
        "chat",
        "gateway.call",
        "gateway.execute",
    ];

    /// The Verdict the local judge returns for every answer: passed, citing
    /// the whole answer.
    const AGREES: &str = r#"{"outcome":"passed","reason":"it agrees","citations":[{"slot":"answer","locator":{"json_pointer":""}}]}"#;

    /// Start a bound server whose gateway answers `gpt-4o` judge calls from a
    /// local provider that passes every answer, register the `answer-judged`
    /// Agent-check Verifier and a Service to judge, and return that Service's
    /// principal, which may run Verifiers and invoke the judge model, with
    /// the execution request it sends.
    ///
    /// # Errors
    ///
    /// Returns provider, server, bootstrap, client configuration, API-key
    /// exchange or connection, registration, or deployment failures.
    async fn judging_server()
    -> Result<(WyrdTestServer, wiremock::MockServer, Bootstrap, JsonValue), McpJourneyError> {
        let judge = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chatcmpl-judge", "object": "chat.completion", "created": 1,
                    "model": "gpt-4o",
                    "choices": [{ "index": 0, "finish_reason": "stop",
                        "message": { "role": "assistant", "content": AGREES } }],
                    "usage": { "prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8 }
                })),
            )
            .mount(&judge)
            .await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-traced-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let judged = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verify_in_real_time/answer-judged.yaml"
        ))))
        .await?;
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor", "mcp_judge_invoker"])
            .await?;
        let request = serde_json::json!({
            "verifier_card_uid": judged.root.uid.ok_or("a registered Card has a UID")?.to_string(),
            "card_uid": fixture.service_uid,
            "inputs": { "answer": { "kind": "json", "value": "yes" } },
        });
        Ok((server, judge, agent, request))
    }

    /// Execute `request` once over a fresh MCP connection sending `headers`,
    /// asserting the judge passed it.
    ///
    /// # Errors
    ///
    /// Returns MCP transport or tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when the verdict is not `passed`.
    async fn execute_traced(
        server: &WyrdTestServer,
        caller: &wyrd_client::WyrdClient,
        request: &JsonValue,
        headers: [(&'static str, &str); 2],
    ) -> Result<(), McpJourneyError> {
        let headers = headers
            .into_iter()
            .map(|(name, value)| Ok((http::HeaderName::from_static(name), value.parse()?)))
            .collect::<Result<Vec<_>, McpJourneyError>>()?;
        let base_url = server
            .base_url()
            .ok_or("journey requires a bound test server")?;
        let agent =
            ().serve_with_lifecycle(client_transport(base_url, caller, headers), discover())
                .await?;
        let judged = structured(agent.call_tool(call(EXECUTE, request.clone())?).await?)?;
        assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
        agent.cancel().await?;
        Ok(())
    }

    /// A judge answering outside its response schema is asked to correct its
    /// reply within the Agent's iteration budget: once corrected, the
    /// execution passes; never corrected, the requirement is inconclusive
    /// with the stable code and without the rejected reply.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when a verdict, reason, or repair request differs from the
    /// expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn invalid_judge_answers_are_repaired_or_inconclusive() -> Result<(), McpJourneyError> {
        let (server, judge, agent, request) = judging_server().await?;
        let reply = |content: &str| {
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-judge", "object": "chat.completion", "created": 1,
                "model": "gpt-4o",
                "choices": [{ "index": 0, "finish_reason": "stop",
                    "message": { "role": "assistant", "content": content } }],
            }))
        };
        for (marker, times) in [("REPAIR-ONCE", Some(1)), ("NEVER-A-VERDICT", None)] {
            let mock = wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(marker))
                .respond_with(reply("not a verdict"))
                .with_priority(1);
            match times {
                Some(times) => mock.up_to_n_times(times).mount(&judge).await,
                None => mock.mount(&judge).await,
            }
        }
        let caller = connect_rooted(&server, &agent).await?;
        let answered = |value: &str| {
            let mut request = request.clone();
            request["inputs"]["answer"]["value"] = JsonValue::from(value);
            request
        };

        let repaired = structured(
            caller
                .call_tool(call(EXECUTE, answered("REPAIR-ONCE"))?)
                .await?,
        )?;
        assert_eq!(repaired["outcome"]["verdict"], "passed", "{repaired}");
        let asked: Vec<String> = judge
            .received_requests()
            .await
            .ok_or("the judge records requests")?
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .filter(|body| body.contains("REPAIR-ONCE"))
            .collect();
        assert_eq!(asked.len(), 2, "one repair: {asked:?}");
        assert!(asked[1].contains("was not accepted"), "{}", asked[1]);

        let exhausted = structured(
            caller
                .call_tool(call(EXECUTE, answered("NEVER-A-VERDICT"))?)
                .await?,
        )?;
        assert_eq!(
            exhausted["outcome"]["verdict"], "inconclusive",
            "{exhausted}"
        );
        let reason = text(&exhausted, "/outcome/requirements/0/reason")?;
        assert!(
            reason.contains("WYRD_AGENT_422_STRUCTURED_INVALID")
                && !reason.contains("not a verdict"),
            "{reason}"
        );
        caller.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A tool call carrying the caller's sampled `traceparent` continues the
    /// caller's trace: its SERVER request span is a child of the caller's
    /// span, and the execution, judge, and gateway spans it opens descend from
    /// that request span. A call with a malformed `traceparent` and
    /// `tracestate` still succeeds, on a new trace.
    ///
    /// Each retained span names the verified pair (AC-010/015): the Service
    /// A's request is A/A and B's request for A on its own trace is A/B,
    /// while the judge's gateway spans beneath either keep A as subject
    /// under one system actor that is neither A nor B.
    ///
    /// # Errors
    ///
    /// Returns telemetry, server, fixture, exchange, MCP transport, tool-call,
    /// or retained-span query failures.
    ///
    /// # Panics
    ///
    /// Panics when a verdict, the request span's parentage, a descendant
    /// span's ancestry, or a retained pair differs from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn verification_tool_continues_trace_context() -> Result<(), McpJourneyError> {
        let (_telemetry, traces) =
            wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())?;
        let (server, _judge, agent, request) = judging_server().await?;
        let caller = rooted_client(&server, &agent)?;
        let actor = server
            .bootstrap_service("mcp-traced-actor", &["editor", "mcp_judge_invoker"])
            .await?;
        // The subject is A's family runtime account at A's root; the actor is
        // an unrestricted account that selects A's root too, since delegation
        // needs a rooted actor and narrows the Card scope to both graphs.
        let subject_jwt = server.exchange_rooted(&agent).await?;
        let actor_jwt = server
            .exchange_api_key_for_workload(
                actor.api_key().ok_or("the actor has an API key")?,
                agent
                    .card_ref()
                    .and_then(|card| card.uid.as_ref())
                    .ok_or("A has a registered root")?,
            )
            .await?;
        let delegated = server
            .delegate(&subject_jwt, &actor_jwt, TokenAudience::Wyrd)
            .await?;
        let checkpoint = traces.checkpoint();
        let parent = format!("00-{CALLER_TRACE}-{CALLER_SPAN}-01");
        execute_traced(
            &server,
            &caller,
            &request,
            [("traceparent", &parent), ("tracestate", "wyrd=caller")],
        )
        .await?;
        execute_traced(
            &server,
            &caller,
            &request,
            [("traceparent", "00-not-a-trace-01"), ("tracestate", "@@")],
        )
        .await?;
        execute_traced(
            &server,
            &client(&server, ResolvedCredential::BearerToken(delegated.into()))?,
            &request,
            [
                (
                    "traceparent",
                    &format!("00-{DELEGATED_TRACE}-{CALLER_SPAN}-01"),
                ),
                ("tracestate", "wyrd=caller"),
            ],
        )
        .await?;
        server.flush_bifrost().await?;
        let stamped = server
            .retained_span_records(
                server.data_tenant_id(),
                "encode(span_id, 'hex'), sub_principal_id, act_principal_id",
                &format!("trace_id IN (X'{CALLER_TRACE}', X'{DELEGATED_TRACE}')"),
            )
            .await?;
        server.shutdown().await?;

        let spans = traces.finished_since(checkpoint);
        let continued: Vec<_> = spans
            .iter()
            .filter(|span| {
                span.name == "request"
                    && span.trace_id == CALLER_TRACE
                    && span.parent_span_id == CALLER_SPAN
            })
            .collect();
        assert!(
            !continued.is_empty(),
            "the tool call continues the caller: {spans:#?}"
        );
        assert!(
            continued.iter().all(|span| span.kind == "Server"),
            "{continued:#?}"
        );
        let parents: std::collections::HashMap<&str, &str> = spans
            .iter()
            .filter(|span| span.trace_id == CALLER_TRACE)
            .map(|span| (span.span_id.as_str(), span.parent_span_id.as_str()))
            .collect();
        for name in DESCENDANTS {
            let span = spans
                .iter()
                .find(|span| span.name == name && span.trace_id == CALLER_TRACE)
                .ok_or_else(|| format!("{name} joins the caller's trace: {spans:#?}"))?;
            let mut ancestor = Some(span.parent_span_id.as_str());
            while let Some(id) = ancestor
                && !continued.iter().any(|request| request.span_id == id)
            {
                ancestor = parents.get(id).copied();
            }
            assert!(
                ancestor.is_some(),
                "{name} descends from a request span: {span:#?}"
            );
        }
        assert!(
            spans
                .iter()
                .filter(|span| span.name == "verification.execute")
                .any(|span| span.trace_id != CALLER_TRACE),
            "the malformed call is judged on a new trace: {spans:#?}"
        );

        let pairs = |trace: &str, judged: bool| {
            spans
                .iter()
                .filter(|span| {
                    span.trace_id == trace
                        && if judged {
                            span.name.contains("gateway.")
                        } else {
                            span.name == "request"
                        }
                })
                .filter_map(|span| {
                    stamped
                        .iter()
                        .find(|row| row[0].as_deref() == Some(span.span_id.as_str()))
                        .map(|row| (row[1].clone(), row[2].clone()))
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        let (a, b) = (Some(agent.id().to_string()), Some(actor.id().to_string()));
        assert_eq!(
            pairs(CALLER_TRACE, false),
            [(a.clone(), a.clone())].into(),
            "A's request is A/A"
        );
        assert_eq!(
            pairs(DELEGATED_TRACE, false),
            [(a.clone(), b.clone())].into(),
            "B's request for A is A/B"
        );
        let judge = pairs(CALLER_TRACE, true);
        assert_eq!(
            judge,
            pairs(DELEGATED_TRACE, true),
            "both judges' gateway calls share one pair"
        );
        assert!(
            judge.len() == 1
                && judge
                    .iter()
                    .all(|(sub, act)| *sub == a && act.is_some() && *act != a && *act != b),
            "the judge's gateway calls keep A as subject under the system actor: {judge:?}"
        );
        Ok(())
    }

    /// A judge Agent authored with `tool_sources: [{kind: wyrd}]` is offered
    /// only the three controls; browsing finds the built-in catalog without
    /// naming a tool, describing `cards.get` returns that one tool's schema,
    /// and its hosted `cards.get` returns the Card the same principal reads
    /// through public MCP. The
    /// hosted call is an `execute_tool` span inside the execution, and every
    /// request the server serves meanwhile continues the caller's span, so the
    /// tool never travels to the server's own `/mcp`. A tool-less judge runs
    /// first and is offered nothing. A Service without the tool grant runs
    /// the same judge: its call is refused and returns no Card.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when the offered catalog, the tool result, or the captured
    /// requests differ from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn a_wyrd_tool_source_runs_handlers_in_process() -> Result<(), McpJourneyError> {
        let (_telemetry, traces) =
            wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())?;
        let read = serde_json::json!({
            "card_ref": {"kind": "Service", "name": "mcp-run-service", "version": "1.0.0"}
        });
        let judge = wiremock::MockServer::start().await;
        let asked = read.clone();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(move |request: &wiremock::Request| {
                let body: JsonValue = serde_json::from_slice(&request.body).unwrap_or_default();
                let offered = body["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty());
                let calls = match tool_results(&body) {
                    0 => Some(vec![browse(), describe(CARDS_GET)]),
                    2 => Some(vec![routed("read-service", CARDS_GET, &asked)]),
                    _ => None,
                };
                let (finish, message) = if let Some(calls) = calls.filter(|_| offered) {
                    (
                        "tool_calls",
                        serde_json::json!({
                            "role": "assistant", "content": null, "tool_calls": calls,
                        }),
                    )
                } else {
                    (
                        "stop",
                        serde_json::json!({"role": "assistant", "content": AGREES}),
                    )
                };
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chatcmpl-judge", "object": "chat.completion", "created": 1,
                    "model": "gpt-4o",
                    "choices": [{"index": 0, "finish_reason": finish, "message": message}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
                }))
            })
            .mount(&judge)
            .await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        server
            .seed_role("mcp_catalog_tools", &[Permission::tool_invoke_any()])
            .await?;
        let admin = server
            .bootstrap_service("mcp-catalog-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let mut requests = Vec::new();
        for verifier in ["answer-judged", "catalog-judged"] {
            let declared = Box::pin(cards.declare_from_path(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                    "../../../fixtures/cards/verify_in_real_time/{verifier}.yaml"
                )),
            ))
            .await?;
            requests.push(serde_json::json!({
                "verifier_card_uid": declared.root.uid.ok_or("a registered Card has a UID")?.to_string(),
                "card_uid": fixture.service_uid,
                "inputs": { "answer": { "kind": "json", "value": "yes" } },
            }));
        }
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        let agent = server
            .credential_registered_service(
                &fixture.service_ref,
                &["editor", "mcp_judge_invoker", "mcp_catalog_tools"],
            )
            .await?;
        let caller = rooted_client(&server, &agent)?;

        let public = connect_rooted(&server, &agent).await?;
        let expected = structured(public.call_tool(call(CARDS_GET, read)?).await?)?;
        public.cancel().await?;

        let mut served = Vec::new();
        for (request, trace) in requests.iter().zip([CALLER_TRACE, DELEGATED_TRACE]) {
            let checkpoint = traces.checkpoint();
            let parent = format!("00-{trace}-{CALLER_SPAN}-01");
            execute_traced(
                &server,
                &caller,
                request,
                [("traceparent", &parent), ("tracestate", "wyrd=caller")],
            )
            .await?;
            served.push(traces.finished_since(checkpoint));
        }
        // The same Service without the tool grant: the source still offers
        // the catalog, and the call it makes is refused.
        let ungranted = server
            .bootstrap_service("mcp-catalog-ungranted", &["editor", "mcp_judge_invoker"])
            .await?;
        let before = judge.received_requests().await.map_or(0, |seen| seen.len());
        execute_traced(
            &server,
            &rooted_client(&server, &ungranted)?,
            &requests[1],
            [
                (
                    "traceparent",
                    &format!("00-{CALLER_TRACE}-{CALLER_SPAN}-01"),
                ),
                ("tracestate", "wyrd=ungranted"),
            ],
        )
        .await?;
        server.shutdown().await?;

        let turns: Vec<JsonValue> = judge
            .received_requests()
            .await
            .ok_or("the judge records requests")?
            .iter()
            .map(|request| serde_json::from_slice(&request.body))
            .collect::<Result<_, _>>()?;
        let offered: BTreeSet<&str> = turns
            .iter()
            .filter_map(|turn| turn["tools"].as_array())
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(
            offered,
            CONTROLS.into_iter().collect(),
            "a selection offers only the controls"
        );
        let mut selected: Vec<String> = wyrd_spec::card::agent::BuiltinTool::ALL
            .into_iter()
            .filter(|tool| *tool != wyrd_spec::card::agent::BuiltinTool::Publish)
            .map(|tool| tool.as_str().to_owned())
            .collect();
        selected.sort();
        assert_eq!(
            catalog(&turns[..before]),
            selected,
            "the source selects the catalog without naming a tool"
        );
        let definition = turns[..before]
            .iter()
            .filter_map(|turn| turn["messages"].as_array())
            .flatten()
            .find(|message| message["tool_call_id"] == "describe")
            .and_then(|message| message["content"].as_str())
            .ok_or("the model received the definition")?;
        let definition: JsonValue = serde_json::from_str(definition)?;
        assert_eq!(
            (
                &definition["tool"],
                &definition["source"],
                &definition["effect"]
            ),
            (&CARDS_GET.into(), &"wyrd".into(), &"read".into()),
            "{definition}"
        );
        assert_eq!(definition["authorization"], "evaluated_on_call");
        assert!(
            definition["input_schema"]["properties"]
                .get("card_ref")
                .is_some(),
            "describe returns the one tool's exact argument schema: {definition}"
        );
        let refused = turns[before..]
            .iter()
            .filter_map(|turn| turn["messages"].as_array())
            .flatten()
            .find(|message| message["tool_call_id"] == "read-service")
            .and_then(|message| message["content"].as_str())
            .ok_or("the ungranted model received a tool result")?;
        assert!(
            refused.contains("WYRD_PERMISSION_403_DENIED_RBAC")
                && !refused.contains(&fixture.service_uid),
            "selecting the catalog grants no call, and a refusal returns no Card: {refused}"
        );
        let returned = turns[..before]
            .iter()
            .filter_map(|turn| turn["messages"].as_array())
            .flatten()
            .find(|message| message["tool_call_id"] == "read-service")
            .and_then(|message| message["content"].as_str())
            .ok_or("the model received the tool result")?;
        assert_eq!(
            serde_json::from_str::<JsonValue>(returned)?,
            expected,
            "the hosted read is the Card public MCP returns"
        );

        let [_, sourced] = served.as_slice() else {
            return Err("two executions were served".into());
        };
        assert!(
            sourced.iter().any(|span| span.name == "execute_tool"
                && span.trace_id == DELEGATED_TRACE
                && span.attributes.get("gen_ai.tool.name").map(String::as_str)
                    == Some("wyrd_tool")),
            "the tool ran inside the execution: {sourced:#?}"
        );
        let requests: Vec<_> = sourced
            .iter()
            .filter(|span| span.name == "request" && span.kind == "Server")
            .collect();
        assert!(!requests.is_empty(), "the capture sees served requests");
        assert!(
            requests
                .iter()
                .all(|span| span.parent_span_id == CALLER_SPAN),
            "every request the server served came from the caller, none from itself: {requests:#?}"
        );
        Ok(())
    }

    /// A controlled judge that browses its selected catalog beside its first
    /// call of the registered server's `search_runs`, makes `calls` such
    /// calls, then agrees.
    async fn searching_judge(calls: usize) -> wiremock::MockServer {
        let judge = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(move |request: &wiremock::Request| {
                let body: JsonValue = serde_json::from_slice(&request.body).unwrap_or_default();
                // The first turn browses beside the first search.
                let searched = tool_results(&body).saturating_sub(1);
                let (finish, message) = if searched >= calls {
                    (
                        "stop",
                        serde_json::json!({"role": "assistant", "content": AGREES}),
                    )
                } else {
                    let search = routed(
                        &format!("search-{searched}"),
                        "mlflow.search_runs",
                        &serde_json::json!({"experiment": "churn"}),
                    );
                    let calls = if searched == 0 {
                        vec![browse(), search]
                    } else {
                        vec![search]
                    };
                    (
                        "tool_calls",
                        serde_json::json!({
                            "role": "assistant", "content": null, "tool_calls": calls,
                        }),
                    )
                };
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chatcmpl-judge", "object": "chat.completion", "created": 1,
                    "model": "gpt-4o",
                    "choices": [{"index": 0, "finish_reason": finish, "message": message}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
                }))
            })
            .mount(&judge)
            .await;
        judge
    }

    /// Execute `request` as a new Service `name` holding `roles`; return
    /// the requests `judge` received for it and its tool-call records, read
    /// by `reader`.
    ///
    /// # Errors
    ///
    /// Returns bootstrap, MCP transport, or tool-call failures.
    async fn judge_as(
        server: &WyrdTestServer,
        judge: &wiremock::MockServer,
        reader: &RunningService<RoleClient, ()>,
        request: &JsonValue,
        name: &str,
        roles: &[&str],
    ) -> Result<(Vec<JsonValue>, Vec<JsonValue>), McpJourneyError> {
        let principal = server.bootstrap_service(name, roles).await?;
        let caller = connect(server, &principal).await?;
        let before = judge.received_requests().await.map_or(0, |seen| seen.len());
        let state = structured(caller.call_tool(call(EXECUTE, request.clone())?).await?)?;
        caller.cancel().await?;
        let id = text(&state, "/execution_id")?;
        settle(reader, id).await?;
        let described = details(reader, id).await?;
        let records = described["outcome"]["requirements"][0]["tool_calls"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let turns = judge
            .received_requests()
            .await
            .ok_or("the judge records requests")?[before..]
            .iter()
            .map(|turn| serde_json::from_slice(&turn.body))
            .collect::<Result<Vec<JsonValue>, _>>()?;
        Ok((turns, records))
    }

    /// The fixed controls a hosted Agent with any selected tool is offered.
    const CONTROLS: [&str; 3] = ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"];

    /// The provider call `id` invoking selected `tool` with `arguments`
    /// through `wyrd_tool`.
    fn routed(id: &str, tool: &str, arguments: &JsonValue) -> JsonValue {
        serde_json::json!({
            "id": id, "type": "function",
            "function": {
                "name": "wyrd_tool",
                "arguments": serde_json::json!({"tool": tool, "arguments": arguments}).to_string(),
            },
        })
    }

    /// The provider call `browse` listing the whole selected catalog.
    fn browse() -> JsonValue {
        serde_json::json!({
            "id": "browse", "type": "function",
            "function": {"name": "wyrd_search_tools", "arguments": r#"{"limit":20}"#},
        })
    }

    /// The provider call `describe` reading selected `tool`'s definition.
    fn describe(tool: &str) -> JsonValue {
        serde_json::json!({
            "id": "describe", "type": "function",
            "function": {
                "name": "wyrd_describe_tool",
                "arguments": serde_json::json!({"tool": tool}).to_string(),
            },
        })
    }

    /// How many tool results one judge request `body` already carries.
    fn tool_results(body: &JsonValue) -> usize {
        body["messages"].as_array().map_or(0, |messages| {
            messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .count()
        })
    }

    /// The selected tool IDs the first [`browse`] result in `turns`
    /// returned, sorted.
    fn catalog(turns: &[JsonValue]) -> Vec<String> {
        let page = turns
            .iter()
            .filter_map(|turn| turn["messages"].as_array())
            .flatten()
            .find(|message| message["tool_call_id"] == "browse")
            .and_then(|message| message["content"].as_str())
            .and_then(|content| serde_json::from_str::<JsonValue>(content).ok())
            .unwrap_or_default();
        let mut tools: Vec<String> = page["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["tool"].as_str().map(str::to_owned))
            .collect();
        tools.sort();
        tools
    }

    /// The tool names one judge request `turn` offers, in order.
    fn offered(turn: &JsonValue) -> Vec<&str> {
        turn["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect()
    }

    /// A judge Agent authored with `tool_sources: [{kind: mcp, name: mlflow}]`
    /// is offered the registered server's own tool. With an exact grant on
    /// the Card UID and upstream tool, or with `tool:invoke` on everything,
    /// the call reaches the server: the model receives its cells, the text
    /// it returns beside them and its image as image content, and the
    /// record names the tool by that UID
    /// with the pinned Card version. Without a grant, or with a grant on
    /// another upstream tool, the call is refused, nothing reaches the
    /// server and nothing of it is returned. After a new version of the Card
    /// is registered a new invocation binds it, and the exact grant on the
    /// first version does not follow. Each decision is retained in the audit
    /// log under the exact Card UID and upstream tool.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when an offered tool, a tool result, a record, or the remote
    /// server's call count differs from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_mcp_tool_source_calls_the_registered_server() -> Result<(), McpJourneyError> {
        use crate::external::{REMOTE_IMAGE, REMOTE_NOTE, REMOTE_TOOL, RemoteMcp, card_at};
        use wyrd_spec::card::agent::ExternalTool;

        let judge = searching_judge(1).await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-source-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let remote = RemoteMcp::default();
        let url = remote.serve().await?;
        let dir = tempfile::tempdir()?;
        let card = card_at(dir.path(), &url)?;
        let first = Box::pin(cards.declare_from_path(&card)).await?.root;
        let first_uid = first.uid.clone().ok_or("a registered Card has a UID")?;
        let judged = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verify_in_real_time/mlflow-judged.yaml"
        ))))
        .await?;
        let request = serde_json::json!({
            "verifier_card_uid": judged.root.uid.ok_or("a registered Card has a UID")?.to_string(),
            "card_uid": fixture.service_uid,
            "inputs": { "answer": { "kind": "json", "value": "yes" } },
        });
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        let exact = |tool: &str| {
            Permission::tool_invoke(ExternalTool {
                mcp_card_uid: first_uid.clone(),
                tool: tool.to_owned(),
            })
        };
        server
            .seed_role("mcp_source_exact", &[exact(REMOTE_TOOL)])
            .await?;
        server
            .seed_role("mcp_source_other", &[exact("delete_run")])
            .await?;
        server
            .seed_role("mcp_source_any", &[Permission::tool_invoke_any()])
            .await?;

        let reader = connect(&server, &admin).await?;

        // Run the judge as a Service holding `role`; return what its model
        // was last sent and the call's record.
        let run = async |name: &str,
                         role: Option<&str>|
               -> Result<(String, JsonValue), McpJourneyError> {
            let mut roles = vec!["editor", "mcp_judge_invoker"];
            roles.extend(role);
            let (turns, records) =
                judge_as(&server, &judge, &reader, &request, name, &roles).await?;
            let last = turns.last().ok_or("the judge was asked")?;
            assert_eq!(offered(last), CONTROLS);
            assert_eq!(
                catalog(&turns),
                ["mlflow.search_runs"],
                "the remote catalog is selected"
            );
            assert_eq!(records.len(), 1, "{records:?}");
            Ok((last["messages"].to_string(), records[0].clone()))
        };

        for (name, role) in [
            ("mcp-source-exact", "mcp_source_exact"),
            ("mcp-source-any", "mcp_source_any"),
        ] {
            let served = remote.calls();
            let (messages, record) = run(name, Some(role)).await?;
            assert_eq!(remote.calls(), served + 1, "{role}: the server answered");
            assert!(
                messages.contains("remote-mlflow-fixture")
                    && messages.contains(REMOTE_NOTE)
                    && messages.contains(&format!("data:image/png;base64,{REMOTE_IMAGE}")),
                "{role}: the model receives the cells, the server's separate text and the image as image content: {messages}"
            );
            assert_eq!(
                record["tool"],
                serde_json::json!({"mcp_card_uid": first_uid.to_string(), "tool": REMOTE_TOOL}),
                "{record}"
            );
            assert_eq!(record["mcp_card"]["version"], "1.0.0", "{record}");
            assert_eq!(record["mcp_card"]["uid"], first_uid.to_string(), "{record}");
            assert!(record.get("error").is_none(), "{record}");
        }

        let refused =
            async |name: &str, role: Option<&str>| -> Result<JsonValue, McpJourneyError> {
                let served = remote.calls();
                let (messages, record) = run(name, role).await?;
                assert_eq!(remote.calls(), served, "{name}: nothing reached the server");
                assert!(
                    messages.contains("WYRD_PERMISSION_403_DENIED_RBAC")
                        && !messages.contains("remote-mlflow-fixture")
                        && !messages.contains(REMOTE_NOTE)
                        && !messages.contains(REMOTE_IMAGE),
                    "{name}: the refusal returns nothing of the server: {messages}"
                );
                assert!(
                    record["error"]
                        .as_str()
                        .is_some_and(|error| error.contains("WYRD_PERMISSION_403_DENIED_RBAC"))
                        && record["returned_bytes"] == 0,
                    "{record}"
                );
                Ok(record)
            };
        refused("mcp-source-ungranted", None).await?;
        refused("mcp-source-other", Some("mcp_source_other")).await?;

        // A new version is a new Card: a new invocation binds it, and the
        // exact grant on the first version does not follow.
        let next = dir.path().join("next.yaml");
        std::fs::write(
            &next,
            std::fs::read_to_string(&card)?.replace(r#"version: "1.0.0""#, r#"version: "1.1.0""#),
        )?;
        let second = Box::pin(cards.declare_from_path(&next)).await?.root;
        let record = refused("mcp-source-exact-next", Some("mcp_source_exact")).await?;
        assert_eq!(record["mcp_card"]["version"], "1.1.0", "{record}");
        assert_eq!(
            record["tool"]["mcp_card_uid"],
            second.uid.ok_or("a registered Card has a UID")?.to_string(),
            "{record}"
        );

        // Every decision on the first Card's tool is in the audit log,
        // allowed or denied, under the exact Card UID and upstream tool.
        server.await_audit_retained().await?;
        let mut decisions: Vec<_> = server
            .retained_audit_records(
                server.data_tenant_id(),
                "outcome",
                &format!(
                    "operation = 'verification.tool.invoke' \
                     AND resource = '{first_uid}/{REMOTE_TOOL}'"
                ),
            )
            .await?
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        decisions.sort();
        assert_eq!(decisions, ["allowed", "allowed", "denied", "denied"]);
        server.shutdown().await?;
        Ok(())
    }

    /// An `mcp` source keeps what it bound for the whole invocation and
    /// stays revocable inside it. A judge calls the registered server twice;
    /// between the calls a new version of the Card is registered and the
    /// server adds a tool, yet the second call still goes to the first
    /// version and the model is still offered only the first catalog. The
    /// next invocation binds the new version and its grown catalog. An Agent
    /// naming version `1.0.0`, narrowing to one tool and repeating it in
    /// `tool_names` beside a built-in is offered each tool once from the
    /// exact version. When the bound Card is deleted between two calls, the
    /// second call is refused before anything reaches the server.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when an offered tool, a record, or the remote server's call
    /// count differs from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_mcp_tool_source_stays_pinned_and_revocable() -> Result<(), McpJourneyError> {
        use crate::external::{RemoteMcp, card_at};
        use wyrd_client::cards::CardSelector;

        let judge = searching_judge(2).await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-pinned-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let remote = RemoteMcp::default();
        let url = remote.serve().await?;
        let dir = tempfile::tempdir()?;
        let card = card_at(dir.path(), &url)?;
        let first = Box::pin(cards.declare_from_path(&card)).await?.root;
        let first_uid = first.uid.clone().ok_or("a registered Card has a UID")?;
        let next = dir.path().join("next.yaml");
        std::fs::write(
            &next,
            std::fs::read_to_string(&card)?.replace(r#"version: "1.0.0""#, r#"version: "1.1.0""#),
        )?;
        let mut requests = Vec::new();
        for verifier in ["mlflow-judged", "mlflow-pinned-judged"] {
            let declared = Box::pin(cards.declare_from_path(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                    "../../../fixtures/cards/verify_in_real_time/{verifier}.yaml"
                )),
            ))
            .await?;
            requests.push(serde_json::json!({
                "verifier_card_uid": declared.root.uid.ok_or("a registered Card has a UID")?.to_string(),
                "card_uid": fixture.service_uid,
                "inputs": { "answer": { "kind": "json", "value": "yes" } },
            }));
        }
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        server
            .seed_role("mcp_pinned_tools", &[Permission::tool_invoke_any()])
            .await?;
        let roles = ["editor", "mcp_judge_invoker", "mcp_pinned_tools"];
        let reader = connect(&server, &admin).await?;
        let pinned_to = |records: &[JsonValue]| -> Vec<String> {
            records
                .iter()
                .map(|record| {
                    format!(
                        "{}@{}",
                        record["tool"]["mcp_card_uid"].as_str().unwrap_or_default(),
                        record["mcp_card"]["version"].as_str().unwrap_or_default()
                    )
                })
                .collect()
        };

        // Between the two calls of one invocation a new version is
        // registered and the server adds a tool.
        let (registry, grown) = (cards.clone(), remote.clone());
        let (declared, announced) = tokio::sync::oneshot::channel();
        remote
            .after_next_call(async move {
                grown.grow();
                let second = Box::pin(registry.declare_from_path(&next)).await;
                let _ = declared.send(second.map(|receipt| receipt.root));
            })
            .await;
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &requests[0],
            "mcp-pinned-first",
            &roles,
        )
        .await?;
        let second = announced.await??;
        let second_uid = second.uid.ok_or("a registered Card has a UID")?;
        assert_eq!(remote.calls(), 2, "both calls reached the server");
        assert_eq!(
            pinned_to(&records),
            [format!("{first_uid}@1.0.0"), format!("{first_uid}@1.0.0")],
            "the second call keeps the first binding: {records:?}"
        );
        assert_eq!(turns.len(), 3, "two tool turns and the answer");
        for turn in &turns {
            assert_eq!(offered(turn), CONTROLS);
        }
        assert_eq!(catalog(&turns), ["mlflow.search_runs"], "the first catalog");

        // The next invocation binds the new version and its grown catalog.
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &requests[0],
            "mcp-pinned-next",
            &roles,
        )
        .await?;
        assert_eq!(
            pinned_to(&records),
            [format!("{second_uid}@1.1.0"), format!("{second_uid}@1.1.0")],
            "{records:?}"
        );
        assert_eq!(
            catalog(&turns),
            ["mlflow.get_run", "mlflow.search_runs"],
            "the grown catalog"
        );

        // An exact version, narrowed to one tool that tool_names repeats
        // beside a built-in: each tool once, from that version.
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &requests[1],
            "mcp-pinned-exact",
            &roles,
        )
        .await?;
        assert_eq!(catalog(&turns), ["cards.get", "mlflow.search_runs"]);
        assert_eq!(
            pinned_to(&records),
            [format!("{first_uid}@1.0.0"), format!("{first_uid}@1.0.0")],
            "{records:?}"
        );

        // The bound Card is deleted between two calls: the second call is
        // refused and never reaches the server.
        let (registry, deleted) = (cards.clone(), first.clone());
        let (removed, removal) = tokio::sync::oneshot::channel();
        remote
            .after_next_call(async move {
                let _ = removed.send(registry.delete(CardSelector::Exact(deleted)).await);
            })
            .await;
        let served = remote.calls();
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &requests[1],
            "mcp-pinned-revoked",
            &roles,
        )
        .await?;
        removal.await??;
        assert_eq!(remote.calls(), served + 1, "only the first call was served");
        assert!(records[0].get("error").is_none(), "{records:?}");
        assert!(
            records[1]["error"].is_string() && records[1]["returned_bytes"] == 0,
            "the call after the deletion is refused: {records:?}"
        );
        assert_eq!(pinned_to(&records[1..]), [format!("{first_uid}@1.0.0")]);
        let last = turns.last().ok_or("the judge was asked")?["messages"].to_string();
        assert_eq!(
            last.matches("remote-mlflow-fixture").count(),
            1,
            "only the served call returned the server's content: {last}"
        );
        server.shutdown().await?;
        Ok(())
    }

    /// Sources naming the same exact `mlflow` version are one selection of
    /// that registration: three entries narrowing it to disjoint and then
    /// overlapping tools offer each selected tool once, from that version.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when a selected tool is missing or offered twice, or a call
    /// is recorded against another Card.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_mcp_tool_source_unions_one_exact_registration() -> Result<(), McpJourneyError> {
        use crate::external::{RemoteMcp, card_at};

        let judge = searching_judge(1).await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-union-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let remote = RemoteMcp::default();
        remote.grow();
        let url = remote.serve().await?;
        let dir = tempfile::tempdir()?;
        let first = Box::pin(cards.declare_from_path(&card_at(dir.path(), &url)?))
            .await?
            .root;
        let first_uid = first.uid.ok_or("a registered Card has a UID")?;
        let judged = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verify_in_real_time/mlflow-union-judged.yaml"
        ))))
        .await?;
        let request = serde_json::json!({
            "verifier_card_uid": judged.root.uid.ok_or("a registered Card has a UID")?.to_string(),
            "card_uid": fixture.service_uid,
            "inputs": { "answer": { "kind": "json", "value": "yes" } },
        });
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        server
            .seed_role("mcp_union_tools", &[Permission::tool_invoke_any()])
            .await?;
        let reader = connect(&server, &admin).await?;
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &request,
            "mcp-union",
            &["editor", "mcp_judge_invoker", "mcp_union_tools"],
        )
        .await?;
        assert_eq!(
            catalog(&turns),
            ["mlflow.get_run", "mlflow.search_runs"],
            "each selected tool once"
        );
        assert_eq!(remote.calls(), 1, "the call reached the one registration");
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(
            records[0]["tool"]["mcp_card_uid"],
            first_uid.to_string(),
            "{records:?}"
        );
        assert!(records[0].get("error").is_none(), "{records:?}");
        server.shutdown().await?;
        Ok(())
    }

    /// A bound `mcp` source is the exact Card it bound, not whatever later
    /// holds its name and version. A judge holding an exact grant on the
    /// first registration calls it twice; between the calls that Card is
    /// deleted and the same name and version is declared again at another
    /// endpoint. The second call is refused: nothing is sent to the
    /// replacement, nothing of it is returned, and the refusal is recorded
    /// against the first Card. A later invocation binds the replacement,
    /// which the grant on the first Card does not cover; a caller allowed
    /// every tool reaches it.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when the replacement serves a call bound to the first Card, a
    /// record names the wrong Card, or the first Card's grant reaches the
    /// replacement.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_mcp_tool_source_refuses_a_replaced_registration() -> Result<(), McpJourneyError> {
        use crate::external::{REMOTE_TOOL, RemoteMcp, card_at};
        use wyrd_client::cards::CardSelector;
        use wyrd_spec::card::agent::ExternalTool;

        let judge = searching_judge(2).await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-replaced-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let (remote, replacement) = (RemoteMcp::default(), RemoteMcp::default());
        let (dir, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let first =
            Box::pin(cards.declare_from_path(&card_at(dir.path(), &remote.serve().await?)?))
                .await?
                .root;
        let first_uid = first.uid.clone().ok_or("a registered Card has a UID")?;
        let replaced = card_at(other.path(), &replacement.serve().await?)?;
        let judged = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verify_in_real_time/mlflow-pinned-judged.yaml"
        ))))
        .await?;
        let request = serde_json::json!({
            "verifier_card_uid": judged.root.uid.ok_or("a registered Card has a UID")?.to_string(),
            "card_uid": fixture.service_uid,
            "inputs": { "answer": { "kind": "json", "value": "yes" } },
        });
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        server
            .seed_role(
                "mcp_replaced_exact",
                &[Permission::tool_invoke(ExternalTool {
                    mcp_card_uid: first_uid.clone(),
                    tool: REMOTE_TOOL.to_owned(),
                })],
            )
            .await?;
        server
            .seed_role("mcp_replaced_any", &[Permission::tool_invoke_any()])
            .await?;
        let exact = ["editor", "mcp_judge_invoker", "mcp_replaced_exact"];
        let reader = connect(&server, &admin).await?;
        let bound_to = |records: &[JsonValue]| -> Vec<String> {
            records
                .iter()
                .map(|record| {
                    record["tool"]["mcp_card_uid"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect()
        };

        // Between the two calls of one invocation the bound Card is deleted
        // and its name and version declared again at another endpoint.
        let (registry, deleted) = (cards.clone(), first.clone());
        let (declared, announced) = tokio::sync::oneshot::channel();
        remote
            .after_next_call(async move {
                let second = match registry.delete(CardSelector::Exact(deleted)).await {
                    Ok(()) => Box::pin(registry.declare_from_path(&replaced))
                        .await
                        .map(|receipt| receipt.root),
                    Err(error) => Err(error),
                };
                let _ = declared.send(second);
            })
            .await;
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &request,
            "mcp-replaced-bound",
            &exact,
        )
        .await?;
        let second_uid = announced.await??.uid.ok_or("a registered Card has a UID")?;
        assert_ne!(second_uid, first_uid, "the replacement is another Card");
        assert_eq!(
            (remote.calls(), replacement.calls()),
            (1, 0),
            "the replacement receives no call bound to the first Card"
        );
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(records[0].get("error").is_none(), "{records:?}");
        assert!(
            records[1]["error"].is_string() && records[1]["returned_bytes"] == 0,
            "the call after the replacement is refused: {records:?}"
        );
        assert_eq!(
            bound_to(&records),
            [first_uid.to_string(), first_uid.to_string()],
            "the refusal is recorded against the first Card"
        );
        let last = turns.last().ok_or("the judge was asked")?["messages"].to_string();
        assert_eq!(
            last.matches("remote-mlflow-fixture").count(),
            1,
            "only the first Card's served call returned content: {last}"
        );

        // A later invocation binds the replacement; the grant on the first
        // Card does not cover it.
        let (turns, records) = judge_as(
            &server,
            &judge,
            &reader,
            &request,
            "mcp-replaced-next",
            &exact,
        )
        .await?;
        assert_eq!(
            replacement.calls(),
            0,
            "the first Card's grant reaches nothing"
        );
        assert_eq!(
            bound_to(&records),
            [second_uid.to_string(), second_uid.to_string()],
            "{records:?}"
        );
        assert!(
            records.iter().all(|record| record["error"]
                .as_str()
                .is_some_and(|error| error.contains("WYRD_PERMISSION_403_DENIED_RBAC"))),
            "{records:?}"
        );
        let last = turns.last().ok_or("the judge was asked")?["messages"].to_string();
        assert!(!last.contains("remote-mlflow-fixture"), "{last}");

        // A caller allowed every tool reaches the replacement.
        let (_, records) = judge_as(
            &server,
            &judge,
            &reader,
            &request,
            "mcp-replaced-any",
            &["editor", "mcp_judge_invoker", "mcp_replaced_any"],
        )
        .await?;
        assert_eq!((remote.calls(), replacement.calls()), (1, 2));
        assert_eq!(
            bound_to(&records),
            [second_uid.to_string(), second_uid.to_string()],
            "{records:?}"
        );
        server.shutdown().await?;
        Ok(())
    }

    /// An unversioned `mlflow` source is resolved again by each attempt of one
    /// execution, and never inside an attempt. The first attempt of a
    /// retryable step binds version `1.0.0`; while its call is served a new
    /// version is registered and the server adds a tool, and the attempt
    /// still offers the first catalog before an undecodable model reply ends
    /// it. The same execution's retry binds the new version and its grown
    /// catalog. A queued execution whose worker stops inside its first
    /// attempt, after another version is registered, is taken over by a
    /// replica whose attempt binds that newest version. Each record names
    /// the Card its own attempt bound; the stopped attempt settled no record.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, MCP transport, or tool-call
    /// failures.
    ///
    /// # Panics
    ///
    /// Panics when an attempt count, an offered tool, or a record's Card
    /// differs from the expectation, or the stalled attempt never reaches
    /// the judge.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn an_mcp_tool_source_rebinds_on_a_later_attempt() -> Result<(), McpJourneyError> {
        use crate::external::{RemoteMcp, card_at};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wyrd_testing::verification::VerificationFixture;

        // Each search names how many the judge asked for before it, so a
        // request is recognised by the search it answers: the reply after
        // search-0 is undecodable, every other one agrees.
        let judge = wiremock::MockServer::start().await;
        let asked = AtomicUsize::new(0);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(move |request: &wiremock::Request| {
                let body = String::from_utf8_lossy(&request.body);
                let results =
                    tool_results(&serde_json::from_slice(&request.body).unwrap_or_default());
                let message = if results == 0 {
                    let search = asked.fetch_add(1, Ordering::SeqCst);
                    serde_json::json!({
                        "role": "assistant", "content": null,
                        "tool_calls": [browse(), routed(
                            "search",
                            "mlflow.search_runs",
                            &serde_json::json!({"experiment": format!("search-{search}")}),
                        )],
                    })
                } else if body.contains("search-0") {
                    return wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "garbled": true }));
                } else if results == 2 && body.contains("search-2") {
                    let search = asked.fetch_add(1, Ordering::SeqCst);
                    serde_json::json!({
                        "role": "assistant", "content": null,
                        "tool_calls": [browse(), routed(
                            "search",
                            "mlflow.search_runs",
                            &serde_json::json!({"experiment": format!("search-{search}")}),
                        )],
                    })
                } else {
                    serde_json::json!({"role": "assistant", "content": AGREES})
                };
                let finish = if message["content"].is_null() {
                    "tool_calls"
                } else {
                    "stop"
                };
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chatcmpl-judge", "object": "chat.completion", "created": 1,
                    "model": "gpt-4o",
                    "choices": [{"index": 0, "finish_reason": finish, "message": message}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
                }))
            })
            .mount(&judge)
            .await;
        let held = HeldUpstream::start(&judge).await?;
        let builder = || {
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(held.uri().parse().expect("a local URL"))
        };
        let server = Box::pin(builder().start_bound()).await?;
        let admin = server
            .bootstrap_service("mcp-rebind-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = register_fixture(&cards).await?;
        let remote = RemoteMcp::default();
        let dir = tempfile::tempdir()?;
        let card = card_at(dir.path(), &remote.serve().await?)?;
        let first = Box::pin(cards.declare_from_path(&card)).await?.root;
        let first_uid = first.uid.ok_or("a registered Card has a UID")?;
        let version = |next: &str| -> Result<std::path::PathBuf, McpJourneyError> {
            let path = dir.path().join(format!("{next}.yaml"));
            std::fs::write(
                &path,
                std::fs::read_to_string(&card)?
                    .replace(r#"version: "1.0.0""#, &format!(r#"version: "{next}""#)),
            )?;
            Ok(path)
        };
        let retried = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verify_in_real_time/mlflow-retried.yaml"
        ))))
        .await?;
        let request = serde_json::json!({
            "verifier_card_uid": retried.root.uid.ok_or("a registered Card has a UID")?.to_string(),
            "card_uid": fixture.service_uid,
            "inputs": { "answer": { "kind": "json", "value": "yes" } },
        });
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_judge_invoker")
            .await?;
        server
            .seed_role("mcp_rebind_tools", &[Permission::tool_invoke_any()])
            .await?;
        let principal = server
            .bootstrap_service(
                "mcp-rebind-caller",
                &["editor", "mcp_judge_invoker", "mcp_rebind_tools"],
            )
            .await?;
        let caller = connect(&server, &principal).await?;
        let reader = connect(&server, &admin).await?;
        let turns = |from: usize| {
            let judge = &judge;
            async move {
                judge.received_requests().await.unwrap_or_default()[from..]
                    .iter()
                    .map(|turn| serde_json::from_slice(&turn.body))
                    .collect::<Result<Vec<JsonValue>, _>>()
            }
        };
        let bound = |step: &JsonValue| -> Vec<String> {
            step["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|record| {
                    format!(
                        "{}@{}",
                        record["tool"]["mcp_card_uid"].as_str().unwrap_or_default(),
                        record["mcp_card"]["version"].as_str().unwrap_or_default()
                    )
                })
                .collect()
        };
        // While the next call is served, register `next` and report its Card.
        let register_during_call = |next: std::path::PathBuf, grow: bool| {
            let (registry, grown) = (cards.clone(), remote.clone());
            let (declared, announced) = tokio::sync::oneshot::channel();
            let interlude = async move {
                if grow {
                    grown.grow();
                }
                let receipt = Box::pin(registry.declare_from_path(&next)).await;
                let _ = declared.send(receipt.map(|receipt| receipt.root));
            };
            (interlude, announced)
        };

        // A retry: the first attempt keeps version 1.0.0 after 1.1.0 is
        // registered; the same execution's second attempt binds 1.1.0.
        let (interlude, announced) = register_during_call(version("1.1.0")?, true);
        remote.after_next_call(interlude).await;
        let executed = structured(caller.call_tool(call(EXECUTE, request.clone())?).await?)?;
        let second_uid = announced.await??.uid.ok_or("a registered Card has a UID")?;
        let id = text(&executed, "/execution_id")?;
        settle(&reader, id).await?;
        let described = details(&reader, id).await?;
        let step = by_id(&described["outcome"]["steps"], "search")?;
        assert_eq!(
            (&step["status"], &step["attempts"]),
            (&"succeeded".into(), &2.into()),
            "{step}"
        );
        let asked = turns(0).await?;
        assert_eq!(asked.len(), 4, "two turns in each attempt");
        for turn in &asked {
            assert_eq!(offered(turn), CONTROLS);
        }
        assert_eq!(
            catalog(&asked[..2]),
            ["mlflow.search_runs"],
            "the first attempt's catalog"
        );
        assert_eq!(
            catalog(&asked[2..]),
            ["mlflow.get_run", "mlflow.search_runs"],
            "the retry's catalog"
        );
        assert_eq!(
            bound(step),
            [format!("{first_uid}@1.0.0"), format!("{second_uid}@1.1.0")],
            "each attempt's call names the Card that attempt bound: {step}"
        );

        // A takeover: the worker stops inside the first attempt of a queued
        // execution, after 1.2.0 is registered; the replica's attempt binds
        // 1.2.0.
        held.hold(&["search-2"]);
        let (interlude, announced) = register_during_call(version("1.2.0")?, false);
        remote.after_next_call(interlude).await;
        let queued = structured(caller.call_tool(call(ENQUEUE, request)?).await?)?;
        let id = text(&queued, "/execution_id")?.to_owned();
        let third_uid = announced.await??.uid.ok_or("a registered Card has a UID")?;
        let deadline = tokio::time::Instant::now() + SETTLE;
        while turns(4).await?.len() < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first attempt never returned to the judge"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server.cancel_bound_workers();
        server.flush_bifrost().await?;
        VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await?
            .expire_lease(id.parse()?)
            .await?;
        let replica = Box::pin(server.start_bound_replica(builder())).await?;
        let reader = connect(&replica, &admin).await?;
        // Wait until the replica has claimed attempt 2 (fencing attempt 1 out)
        // and reached the held upstream before releasing `"search-2"`.
        let deadline = tokio::time::Instant::now() + SETTLE;
        while turns(4).await?.len() < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the recovered attempt never reached the judge"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        held.release(&["search-2"]);
        let state = settle(&reader, &id).await?;
        assert_eq!(state["status"], "completed", "{state}");
        let described = details(&reader, &id).await?;
        let step = by_id(&described["outcome"]["steps"], "search")?;
        assert_eq!(
            (&step["status"], &step["attempts"]),
            (&"succeeded".into(), &2.into()),
            "{step}"
        );
        let asked = turns(4).await?;
        assert_eq!(
            asked.len(),
            4,
            "two turns in attempt 1 and two in resumed attempt 2"
        );
        assert_eq!(
            bound(step),
            [format!("{third_uid}@1.2.0")],
            "the recovered attempt's call names the newest Card: {step}"
        );
        replica.shutdown().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// The one `group_end` binding of the Service `service_uid`, discovered
    /// over MCP: its Card names its bindings and each binding's status says
    /// whether it pins `group_end` settings.
    ///
    /// # Errors
    ///
    /// Returns a tool-call failure or an error when the Card names no
    /// bindings.
    ///
    /// # Panics
    ///
    /// Panics when the Service does not bind exactly one `group_end`
    /// Verifier.
    async fn group_binding(
        client: &RunningService<RoleClient, ()>,
        service_uid: &str,
    ) -> Result<String, McpJourneyError> {
        let card = structured(
            client
                .call_tool(call(
                    CARDS_GET,
                    serde_json::json!({ "kind": "Service", "card_uid": service_uid }),
                )?)
                .await?,
        )?;
        let mut grouped = Vec::new();
        for id in card["card"]["status"]["verification"]["binding_ids"]
            .as_array()
            .ok_or("the Service names its bindings")?
        {
            let binding = structured(
                client
                    .call_tool(call(GET_BINDING, serde_json::json!({ "binding_id": id }))?)
                    .await?,
            )?;
            if !binding["group_end"].is_null() {
                grouped.push(text(&binding, "/binding_id")?.to_owned());
            }
        }
        let [binding_id] = <[String; 1]>::try_from(grouped).unwrap_or_else(|grouped| {
            panic!("the Service binds exactly one group_end Verifier: {grouped:?}")
        });
        Ok(binding_id)
    }

    /// The `outcomes` source's execution IDs in a group execution's pinned
    /// snapshot, in list order; empty when the execution pins none.
    fn ids(execution: &JsonValue) -> Vec<&str> {
        execution["group"]["sources"]["outcomes"]["execution_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(JsonValue::as_str)
            .collect()
    }

    /// A group execution, read over MCP once its group comes due: poll
    /// `verification.get_binding` until it names a completed execution other
    /// than `after` whose result is visible, publishing captured rows each
    /// round so the group poller discovers them and a completed execution's
    /// staged result becomes readable.
    ///
    /// # Errors
    ///
    /// Returns a tool-call or flush failure, or an error when no execution
    /// completes within [`SETTLE`].
    async fn group_execution(
        server: &WyrdTestServer,
        client: &RunningService<RoleClient, ()>,
        binding_id: &str,
        after: Option<&str>,
    ) -> Result<JsonValue, McpJourneyError> {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            server.flush_bifrost().await?;
            let binding = structured(
                client
                    .call_tool(call(
                        GET_BINDING,
                        serde_json::json!({ "binding_id": binding_id }),
                    )?)
                    .await?,
            )?;
            if let Some(id) = binding["last_execution_id"].as_str()
                && Some(id) != after
            {
                let state = settle(client, id).await?;
                if state["status"] == "completed" && !state["result"].is_null() {
                    return Ok(state);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("binding {binding_id} completed no group execution").into());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// An agent discovers its `group_end` binding, judges a conversation's
    /// turns through `verification.execute` and a keyed
    /// `verification.enqueue` that both carry `group_id`, and inspects the
    /// group execution over MCP.
    ///
    /// The Service reads its Card and finds the binding whose status pins
    /// `group_end` settings. Each grouped tool result and execution read
    /// echoes the same `group_id`, and an ungrouped `execute` leaves its
    /// result without one. Once its `after` period expires the binding names one
    /// execution whose snapshot holds exactly the two grouped turns in call
    /// order, and `bifrost.query` reads the same `group_id` on its persisted
    /// result row. A reader is refused a grouped enqueue, and another
    /// tenant's administrator cannot read the execution.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures, or an error when a turn or the group execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when the administrator's Cards handle cannot connect, or when
    /// any binding, group, snapshot, row, or refusal expectation fails.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn grouped_verification_discover_act_observe() -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-group-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let receipt = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verify_in_real_time/support.yaml"
        ))))
        .await?;
        let uid = |name: &str| -> Result<String, McpJourneyError> {
            Ok(receipt
                .outcomes
                .iter()
                .find(|outcome| outcome.card_ref.name.as_str() == name)
                .and_then(|outcome| outcome.card_ref.uid.as_ref())
                .ok_or("the fixture registers the named Card")?
                .to_string())
        };
        let (service_uid, turn_check, agent_uid) =
            (uid("support")?, uid("turn-check")?, uid("assistant-agent")?);
        let agent = server
            .credential_registered_service(&receipt.root, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;

        // Discover: the Service's Card names the binding whose status pins group_end.
        let binding_id = &group_binding(&agent_client, &service_uid).await?;

        // Act: one grouped execute, one keyed grouped enqueue, one ungrouped execute.
        let turn = |answer: &str, group: Option<&str>| {
            let mut body = serde_json::json!({
                "verifier_card_uid": turn_check,
                "card_uid": agent_uid,
                "inputs": { "turn": { "kind": "json", "value": { "answer": answer } } },
            });
            if let Some(group) = group {
                body["group_id"] = group.into();
            }
            body
        };
        let executed = structured(
            agent_client
                .call_tool(call(EXECUTE, turn("first", Some("conv-mcp")))?)
                .await?,
        )?;
        let first = text(&executed, "/execution_id")?.to_owned();
        let mut enqueue = turn("second", Some("conv-mcp"));
        enqueue["idempotency_key"] = "mcp-group-0002".into();
        let second = text(
            &structured(
                agent_client
                    .call_tool(call(ENQUEUE, enqueue.clone())?)
                    .await?,
            )?,
            "/execution_id",
        )?
        .to_owned();
        let state = settle(&agent_client, &second).await?;
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(state["group_id"], "conv-mcp", "{state}");
        let ungrouped = structured(
            agent_client
                .call_tool(call(EXECUTE, turn("solo", None))?)
                .await?,
        )?;
        let solo = text(&ungrouped, "/execution_id")?.to_owned();

        // Observe: one execution over exactly the two grouped turns, in call order.
        let execution = group_execution(&server, &agent_client, binding_id, None).await?;
        assert_eq!(execution["group_id"], "conv-mcp", "{execution}");
        assert_eq!(
            execution["owner_card_uid"],
            service_uid.as_str(),
            "{execution}"
        );
        assert_eq!(
            execution["group"]["sources"]["turns"]["execution_ids"],
            serde_json::json!([first, second]),
            "{execution}"
        );
        let described = details(&agent_client, text(&execution, "/execution_id")?).await?;
        assert_eq!(
            described["outcome"]["evidence"]["turns"],
            serde_json::json!({ "kind": "json", "value": [{ "answer": "first" }, { "answer": "second" }] }),
            "{described}"
        );
        assert_eq!(
            execution["result"]["outcome"]["verdict"], "passed",
            "{execution}"
        );
        let group_execution_id = text(&execution, "/execution_id")?.to_owned();
        server.flush_bifrost().await?;
        let persisted = rows(
            &agent_client,
            format!(
                "SELECT execution_id, group_id FROM bifrost.verification.executions \
                 WHERE execution_id IN ('{first}', '{solo}', '{group_execution_id}') ORDER BY ended_at"
            ),
        )
        .await?;
        assert_eq!(
            persisted,
            serde_json::json!([
                [first, "conv-mcp"],
                [solo, JsonValue::Null],
                [group_execution_id, "conv-mcp"]
            ]),
            "the persisted group_id column matches each call"
        );
        agent_client.cancel().await?;

        let reader = server
            .bootstrap_service("mcp-group-reader", &["viewer"])
            .await?;
        let reader_client = connect(&server, &reader).await?;
        let denied = refusal(reader_client.call_tool(call(ENQUEUE, enqueue)?).await)?;
        assert!(
            denied.contains("operation_unavailable"),
            "an unscoped grouped enqueue is refused: {denied}"
        );
        reader_client.cancel().await?;
        let other_tenant = server.seed_tenant("mcp-group-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-group-foreign", &["admin"])
            .await?;
        let foreign_client = connect(&server, &foreign).await?;
        let foreign_read = refusal(
            foreign_client
                .call_tool(call(
                    GET_EXECUTION,
                    serde_json::json!({ "execution_id": group_execution_id }),
                )?)
                .await,
        )?;
        assert!(
            foreign_read.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
            "another tenant cannot read the group execution: {foreign_read}"
        );
        foreign_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// The frame judge's Verdict for a frame showing a badge: passed, citing
    /// the frame as its one page.
    const BADGED: &str = r#"{"outcome":"passed","reason":"a badge is visible","citations":[{"slot":"frame","locator":{"page":1}}]}"#;

    /// The frame judge's Verdict for the [`UNBADGED`] frame.
    const NO_BADGE: &str = r#"{"outcome":"failed","reason":"no badge is visible","citations":[{"slot":"frame","locator":{"page":1}}]}"#;

    /// Text every `frame-verifier` judge request carries.
    const FRAME_CLAIM: &str = "Cite the frame.";

    /// The label of the one frame that shows no badge.
    const UNBADGED: &str = "no badge!";

    /// [`UNBADGED`] in base64, as the judge's image data URL carries it.
    const UNBADGED_BASE64: &str = "bm8gYmFkZ2Uh";

    /// One agent's MCP session for the frames Service and the HTTP access
    /// it uploads frame bytes with.
    struct FrameAgent {
        /// Workspace for completing the planned upload.
        tenant: String,
        /// The agent's MCP connection.
        client: RunningService<RoleClient, ()>,
        /// The agent's HTTP client, minting the bearer for planned uploads.
        http: wyrd_client::WyrdClient,
        /// The server's base URL.
        base_url: String,
        /// The frame Verifier the agent submits to.
        frame_verifier: String,
        /// The Card the frames are judged for.
        subject: String,
    }

    impl FrameAgent {
        /// Upload the PNG frame carrying the nine-byte `label` after its
        /// signature and a newline, planning through `verification.evidence`
        /// and uploading it with [`upload_planned`], and enqueue it to the
        /// frame Verifier under `group`, returning its execution.
        ///
        /// # Errors
        ///
        /// Returns a tool-call, plan-shape, or upload failure.
        ///
        /// # Panics
        ///
        /// Panics when the upload answers a non-success status.
        async fn submit(&self, group: &str, label: &str) -> Result<String, McpJourneyError> {
            use sha2::Digest as _;
            let bytes = [b"\x89PNG\r\n\x1a\n\n".as_slice(), label.as_bytes()].concat();
            let sha256 = format!("{:x}", sha2::Sha256::digest(&bytes));
            let planned = structured(
                self.client
                    .call_tool(call(
                        EVIDENCE,
                        serde_json::json!({ "files": [{ "sha256": sha256, "size_bytes": bytes.len() }] }),
                    )?)
                    .await?,
            )?;
            upload_planned(&self.tenant, &self.http, &self.base_url, &planned, &bytes).await?;
            let queued = structured(
                self.client
                    .call_tool(call(
                        ENQUEUE,
                        serde_json::json!({
                            "verifier_card_uid": self.frame_verifier,
                            "card_uid": self.subject,
                            "group_id": group,
                            "idempotency_key": format!("frame-{group}-{sha256}"),
                            "inputs": { "frame": {
                                "kind": "file", "sha256": sha256,
                                "size_bytes": bytes.len(), "format": "png",
                            } },
                        }),
                    )?)
                    .await?,
            )?;
            Ok(text(&queued, "/execution_id")?.to_owned())
        }
    }

    /// An HTTP/MCP agent submits an event's sampled frames as
    /// uploaded files under the event id as `group_id`, reports the event
    /// fact, and reads the event's group execution over MCP.
    ///
    /// The event fact alone yields an execution over `[]` frame outcomes,
    /// inconclusive `empty_selection`. Two frames, one unbadged, fail the
    /// event with the failed frame kept in place, while a frame another
    /// Service submits under the same `group_id` never joins it and a
    /// reader's grouped enqueue is refused. Twenty-one badged frames are
    /// judged like any other group, passing with every visible outcome.
    ///
    /// # Errors
    ///
    /// Returns provider, server, bootstrap, registration, MCP transport,
    /// upload, or tool-call failures, or an error when an execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when an upload is refused, or when a group execution's selected
    /// frame executions, their outcomes, its verdict, or a refusal differ.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn grouped_frames_use_visible_outcomes() -> Result<(), McpJourneyError> {
        let judge = wiremock::MockServer::start().await;
        for (marker, verdict, priority) in
            [(UNBADGED_BASE64, NO_BADGE, 1), (FRAME_CLAIM, BADGED, 2)]
        {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/v1/chat/completions"))
                .and(wiremock::matchers::body_string_contains(marker))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "chatcmpl-frame", "object": "chat.completion", "created": 1,
                        "model": "gpt-4o",
                        "choices": [{ "index": 0, "finish_reason": "stop",
                            "message": { "role": "assistant", "content": verdict } }],
                        "usage": { "prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8 }
                    }),
                ))
                .with_priority(priority)
                .mount(&judge)
                .await;
        }
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(judge.uri().parse()?)
                .start_bound(),
        )
        .await?;
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_frame_invoker")
            .await?;
        let admin = server
            .bootstrap_service("mcp-frames-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let fixture = |name: &str| {
            format!(
                "{}/../../../fixtures/cards/verify_in_real_time/{name}.yaml",
                env!("CARGO_MANIFEST_DIR")
            )
        };
        let mut agents = Vec::new();
        for name in ["frames", "frames-other"] {
            let receipt = Box::pin(cards.declare_from_path(Path::new(&fixture(name)))).await?;
            let uid = |name: &str| -> Result<String, McpJourneyError> {
                Ok(receipt
                    .outcomes
                    .iter()
                    .find(|outcome| outcome.card_ref.name.as_str() == name)
                    .and_then(|outcome| outcome.card_ref.uid.as_ref())
                    .ok_or("the fixture registers the named Card")?
                    .to_string())
            };
            let principal = server
                .credential_registered_service(&receipt.root, &["editor", "mcp_frame_invoker"])
                .await?;
            agents.push((
                FrameAgent {
                    tenant: server.pg_fixture().tenant_slug().to_owned(),
                    client: connect_rooted(&server, &principal).await?,
                    http: rooted_client(&server, &principal)?,
                    base_url: server
                        .base_url()
                        .ok_or("a bound server has a URL")?
                        .to_owned(),
                    frame_verifier: uid("frame-verifier")?,
                    subject: uid("assistant-agent")?,
                },
                uid(name)?,
                uid("event-fact").ok(),
            ));
        }
        let [(agent, service_uid, event_fact), (other, _, _)] =
            <[_; 2]>::try_from(agents).map_err(|_| "two agents connect")?;
        let event_fact = event_fact.ok_or("the frames Service binds event-fact")?;
        let binding_id = group_binding(&agent.client, &service_uid).await?;
        let fact = |group: &str| -> Result<CallToolRequestParams, McpJourneyError> {
            call(
                EXECUTE,
                serde_json::json!({
                    "verifier_card_uid": event_fact,
                    "card_uid": agent.subject,
                    "group_id": group,
                    "inputs": { "event": { "kind": "json",
                        "value": { "event_id": group, "detected": true } } },
                }),
            )
        };
        let outcomes = "/outcome/evidence/outcomes";
        let reason = "/result/outcome/requirements/0/reason";

        structured(agent.client.call_tool(fact("door-44")?).await?)?;
        let empty = group_execution(&server, &agent.client, &binding_id, None).await?;
        assert_eq!(empty["group_id"], "door-44", "{empty}");
        assert_eq!(
            details(&agent.client, text(&empty, "/execution_id")?)
                .await?
                .pointer(outcomes),
            Some(&serde_json::json!({ "kind": "json", "value": [] }))
        );
        assert_eq!(text(&empty, reason)?, "empty_selection", "{empty}");
        assert_eq!(
            empty["result"]["outcome"]["verdict"], "inconclusive",
            "{empty}"
        );

        let mut frames = vec![agent.submit("door-43", "door43-01").await?];
        frames.push(agent.submit("door-43", UNBADGED).await?);
        let foreign = other.submit("door-43", "other-001").await?;
        let reader = server
            .bootstrap_service("mcp-frames-reader", &["viewer"])
            .await?;
        let reader_client = connect(&server, &reader).await?;
        let denied = refusal(reader_client.call_tool(fact("door-43")?).await)?;
        assert!(
            denied.contains("operation_unavailable"),
            "a reader adds no frame: {denied}"
        );
        reader_client.cancel().await?;
        for execution in &frames {
            assert_eq!(
                settle(&agent.client, execution).await?["status"],
                "completed"
            );
        }
        assert_eq!(
            settle(&other.client, &foreign).await?["status"],
            "completed"
        );
        structured(agent.client.call_tool(fact("door-43")?).await?)?;
        let failing = group_execution(
            &server,
            &agent.client,
            &binding_id,
            Some(text(&empty, "/execution_id")?),
        )
        .await?;
        assert_eq!(failing["group_id"], "door-43", "{failing}");
        // Frames ingested in one batch share its ingest time, so their list
        // order is by execution ID rather than by submission.
        let listed = ids(&failing);
        assert_eq!(listed.len(), frames.len(), "{failing}");
        assert_eq!(
            listed.iter().copied().collect::<BTreeSet<_>>(),
            frames.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            "only this Service's frames: {failing}"
        );
        let expected: Vec<_> = listed
            .iter()
            .map(|id| if *id == frames[1] { "failed" } else { "passed" })
            .collect();
        assert_eq!(
            details(&agent.client, text(&failing, "/execution_id")?)
                .await?
                .pointer(outcomes),
            Some(&serde_json::json!({ "kind": "json", "value": expected }))
        );
        assert_eq!(
            failing["result"]["outcome"]["verdict"], "failed",
            "{failing}"
        );

        let mut many = Vec::new();
        for index in 1..=21 {
            many.push(
                agent
                    .submit("door-45", &format!("door45-{index:02}"))
                    .await?,
            );
        }
        for execution in &many {
            settle(&agent.client, execution).await?;
        }
        structured(agent.client.call_tool(fact("door-45")?).await?)?;
        let passing = group_execution(
            &server,
            &agent.client,
            &binding_id,
            Some(text(&failing, "/execution_id")?),
        )
        .await?;
        assert_eq!(passing["group_id"], "door-45", "{passing}");
        let listed = ids(&passing);
        assert_eq!(listed.len(), many.len(), "{passing}");
        assert_eq!(
            listed.into_iter().collect::<BTreeSet<_>>(),
            many.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            "{passing}"
        );
        assert_eq!(
            details(&agent.client, text(&passing, "/execution_id")?)
                .await?
                .pointer(outcomes),
            Some(&serde_json::json!({ "kind": "json", "value": vec!["passed"; 21] }))
        );
        assert_eq!(
            passing["result"]["outcome"]["verdict"], "passed",
            "{passing}"
        );
        agent.client.cancel().await?;
        other.client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A bound Service is refused execute and enqueue over MCP with the
    /// retryable staging-pressure problem when the Scribe outbox has no
    /// reservable room, and nothing of either call is staged.
    ///
    /// Once setup settles, the test holds the outbox's whole reservable share,
    /// so every reserved verification write is refused deterministically;
    /// recovery after pressure clears is proven by the HTTP journey.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, flush,
    /// or tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when a write tool is not offered, a refusal is not the stable
    /// staging-pressure code with its retry hint, or an input row was staged.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn staging_pressure_is_retryable() -> Result<(), McpJourneyError> {
        let server = Box::pin(WyrdTestServer::start_bound()).await?;
        let admin = server
            .bootstrap_service("mcp-pressure-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let fixture = register_fixture(&cards).await?;
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let offered = crate::connectivity::offered(&agent_client).await?;
        server.flush_bifrost().await?;
        let (numerator, denominator) = wyrd_runtime::outbox::RESERVED_SHARE;
        let capacity = wyrd_server::WyrdServerConfig::default()
            .bifrost
            .scribe
            .outbox_capacity;
        let share = server
            .state()
            .bifrost
            .scribe_outbox()
            .reserve(capacity * numerator / denominator)
            .expect("the settled outbox admits its whole reservable share");
        for tool in [EXECUTE, ENQUEUE] {
            assert!(
                offered.iter().any(|offered| offered.name == tool),
                "the editor is offered {tool}"
            );
            let refused = refusal(
                agent_client
                    .call_tool(call(tool, fixture.assert_request(PASSING_ANSWER))?)
                    .await,
            )?;
            assert!(
                refused.contains("WYRD_VERIFICATION_429_STAGING_FULL")
                    && refused.contains("retry_after_seconds"),
                "{tool} is refused as retryable staging pressure: {refused}"
            );
        }
        drop(share);

        server.flush_bifrost().await?;
        let staged = server
            .retained_system_records(
                server.data_tenant_id(),
                "SELECT execution_id FROM bifrost.verification.execution_history".to_owned(),
            )
            .await?;
        assert!(
            staged.is_empty(),
            "a refused call stages nothing: {staged:?}"
        );
        agent_client.cancel().await?;
        Ok(())
    }

    /// A Service's configured deployment environment is a pass-through tag on
    /// both of its verification subjects over MCP.
    ///
    /// Against `configured-service`: the Service check and the Agent
    /// component's check run directly and queued under `prod`, `staging`, and
    /// no tag, with the same verdict; each result, `verification.get_execution`
    /// read, and stored summary and history row carries exactly
    /// the supplied tag, or none.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, flush,
    /// or tool-call failures, or an error when an execution never settles.
    ///
    /// # Panics
    ///
    /// Panics when a call is refused, a verdict differs between tags, or a
    /// result or stored row names another subject or environment.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn configured_service_context_keeps_subject_and_environment()
    -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-configured-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?)
            .await
            .expect("handle connects");
        let receipt = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/observe_a_run/configured-service.yaml"
        ))))
        .await?;
        let uid = |name: &str| -> Result<String, McpJourneyError> {
            Ok(receipt
                .outcomes
                .iter()
                .find(|outcome| outcome.card_ref.name.as_str() == name)
                .and_then(|outcome| outcome.card_ref.uid.as_ref())
                .ok_or("the fixture registers the named Card")?
                .to_string())
        };
        let (service, agent) = (uid("configured-service")?, uid("observed-agent")?);
        let (service_check, agent_check) = (uid("service-check")?, uid("agent-check")?);
        let caller = server
            .credential_registered_service(&receipt.root, &["editor"])
            .await?;
        let caller_client = connect_rooted(&server, &caller).await?;
        let request = |verifier: &str, subject: &str, environment: Option<&str>| {
            let mut body = serde_json::json!({
                "verifier_card_uid": verifier,
                "card_uid": subject,
                "inputs": { "answer": { "kind": "json", "value": "yes" } },
            });
            if let Some(environment) = environment {
                body["deployment_environment"] = environment.into();
            }
            body
        };

        let mut recorded = Vec::new();
        for (verifier, subject) in [(&service_check, &service), (&agent_check, &agent)] {
            for environment in [Some("prod"), Some("staging"), None] {
                let direct = structured(
                    caller_client
                        .call_tool(call(EXECUTE, request(verifier, subject, environment))?)
                        .await?,
                )?;
                assert_eq!(text(&direct, "/subject/uid")?, subject.as_str(), "{direct}");
                assert_eq!(text(&direct, "/outcome/verdict")?, "passed", "{direct}");
                assert_eq!(
                    direct["deployment_environment"].as_str(),
                    environment,
                    "{direct}"
                );
                recorded.push((text(&direct, "/execution_id")?.to_owned(), environment));

                let accepted = structured(
                    caller_client
                        .call_tool(call(ENQUEUE, request(verifier, subject, environment))?)
                        .await?,
                )?;
                let execution_id = text(&accepted, "/execution_id")?.to_owned();
                let state = settle(&caller_client, &execution_id).await?;
                assert_eq!(state["status"], "completed", "{state}");
                assert_eq!(text(&state, "/result/subject/uid")?, subject.as_str());
                assert_eq!(
                    text(&state, "/result/outcome/verdict")?,
                    "passed",
                    "{state}"
                );
                assert_eq!(
                    state["result"]["deployment_environment"].as_str(),
                    environment,
                    "{state}"
                );
                recorded.push((execution_id, environment));
            }
        }

        server.flush_bifrost().await?;
        for (execution_id, environment) in recorded {
            for table in ["execution_history", "executions"] {
                let stored = rows(
                    &caller_client,
                    format!(
                        "SELECT DISTINCT deployment_environment FROM bifrost.verification.{table} \
                         WHERE execution_id = '{execution_id}'"
                    ),
                )
                .await?;
                assert_eq!(
                    stored,
                    serde_json::json!([[environment]]),
                    "{table} rows of {execution_id}"
                );
            }
        }
        caller_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// A trace Verifier requiring its trace's span names to be `retrieve`
    /// then `rank`.
    const TRACE_VERIFIER: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: mcp-trace\n  version: 1.0.0\nspec:\n  inputs:\n    trace: {type: trace}\n  requirements:\n    - id: whole-trace\n      statement: The trace retrieves then ranks\n      check: {kind: trace, on: inputs.trace, span_selector: \"$.spans[*].name\", operator: equals, expected: [retrieve, rank]}\n";

    /// Write `names` as consecutive spans of `trace` through native ingest
    /// as `client`, then publish them.
    ///
    /// # Errors
    ///
    /// Returns describe, encode, ingest, or publication failures.
    ///
    /// # Panics
    ///
    /// Panics when the described span schema does not assemble the span
    /// rows, as `canonical_signals::trace_spans` does.
    async fn write_spans(
        server: &WyrdTestServer,
        client: &wyrd_client::WyrdClient,
        trace: &[u8; 16],
        names: &[(u64, &str)],
    ) -> Result<(), McpJourneyError> {
        let described =
            wyrd_client::bifrost::TableConfig::describe_with(client, "bifrost.traces.spans")
                .await?;
        let start = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let spans: Vec<(u64, &str, i64)> = names
            .iter()
            .map(|&(id, name)| (id, name, start + i64::try_from(id).unwrap_or_default()))
            .collect();
        let batch = wyrd_testing::bifrost::canonical_signals::trace_spans(
            described.user_schema(),
            trace,
            &spans,
        );
        let mut ipc = Vec::new();
        let mut writer = arrow::ipc::writer::StreamWriter::try_new(&mut ipc, &batch.schema())?;
        writer.write(&batch)?;
        writer.finish()?;
        drop(writer);
        wyrd_testing::bifrost::RawIngest::connect(client)
            .await?
            .insert("bifrost.traces.spans", uuid::Uuid::now_v7(), ipc)
            .await?;
        server.flush_bifrost().await?;
        Ok(())
    }

    /// An agent's trace evidence is judged whole, and a queued execution
    /// waits for evidence that has not landed (REQ-040/045/046,
    /// AC-014/019/020).
    ///
    /// A trace written partly by the agent's own Service and partly by an
    /// untagged writer is judged whole by `verification.execute`. Direct
    /// execution over an absent trace answers at once with an inconclusive
    /// requirement, and so does one whose trace is omitted: omission never
    /// establishes that a span did not occur. `verification.enqueue` over an absent trace is
    /// `retrying` with `evidence_unavailable`; once the spans land and the
    /// retry is due, the same execution completes and passes, with no
    /// second enqueue from the agent.
    ///
    /// # Errors
    ///
    /// Returns server, fixture, ingest, MCP transport, or tool-call
    /// failures, or an error when the execution never retries or settles.
    ///
    /// # Panics
    ///
    /// Panics when a verdict, requirement outcome, or execution identity
    /// differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn trace_evidence_keeps_whole_trace_and_waits_when_submitted()
    -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .start_bound(),
        )
        .await?;
        let tenant = server.data_tenant_id();
        server
            .ensure_builtin_table_for_test(tenant, "traces", "spans")
            .await?;
        let admin = server
            .bootstrap_service("mcp-trace-admin", &["admin"])
            .await?;
        let admin_client = client(&server, api_key(&admin)?)?;
        let cards = Cards::connect_with(&admin_client)
            .await
            .expect("handle connects");
        let fixture = register_fixture(&cards).await?;
        let root = std::env::temp_dir().join(format!("wyrd-mcp-trace-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("verifier.yaml"), TRACE_VERIFIER)?;
        let verifier = Box::pin(cards.declare_from_path(&root.join("verifier.yaml"))).await?;
        std::fs::remove_dir_all(&root)?;
        let verifier = verifier.root.uid.ok_or("a registered Card has a UID")?;
        let agent = server
            .credential_registered_service(&fixture.service_ref, &["editor"])
            .await?;
        let agent_client = connect_rooted(&server, &agent).await?;
        let request = |trace: &[u8; 16]| {
            serde_json::json!({
                "verifier_card_uid": verifier, "card_uid": fixture.service_uid,
                "inputs": { "trace": { "kind": "trace", "trace_id": uuid::Uuid::from_bytes(*trace).simple().to_string() } },
            })
        };

        let whole = *uuid::Uuid::now_v7().as_bytes();
        write_spans(
            &server,
            &rooted_client(&server, &agent)?,
            &whole,
            &[(1, "retrieve")],
        )
        .await?;
        write_spans(&server, &admin_client, &whole, &[(2, "rank")]).await?;
        let judged = structured(
            agent_client
                .call_tool(call(EXECUTE, request(&whole))?)
                .await?,
        )?;
        assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");

        let absent = structured(
            agent_client
                .call_tool(call(EXECUTE, request(uuid::Uuid::now_v7().as_bytes()))?)
                .await?,
        )?;
        assert_eq!(
            text(&absent, "/outcome/requirements/0/outcome")?,
            "inconclusive"
        );
        assert!(
            text(&absent, "/outcome/requirements/0/reason")?.contains("not yet landed"),
            "{absent}"
        );

        let omitted = structured(
            agent_client
                .call_tool(call(
                    EXECUTE,
                    serde_json::json!({
                        "verifier_card_uid": verifier, "card_uid": fixture.service_uid, "inputs": {},
                    }),
                )?)
                .await?,
        )?;
        assert_eq!(
            text(&omitted, "/outcome/requirements/0/outcome")?,
            "inconclusive"
        );
        assert!(
            text(&omitted, "/outcome/requirements/0/reason")?.contains("`trace` was not supplied"),
            "{omitted}"
        );

        let late = *uuid::Uuid::now_v7().as_bytes();
        let accepted = structured(
            agent_client
                .call_tool(call(ENQUEUE, request(&late))?)
                .await?,
        )?;
        let execution_id = text(&accepted, "/execution_id")?.to_owned();
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let state = agent_client
                .call_tool(call(
                    GET_EXECUTION,
                    serde_json::json!({ "execution_id": execution_id }),
                )?)
                .await;
            if let Ok(state) = state
                && state.is_error != Some(true)
            {
                let state = structured(state)?;
                if state["status"] == "retrying" {
                    assert_eq!(state["error"]["code"], "evidence_unavailable", "{state}");
                    break;
                }
                assert!(
                    matches!(state["status"].as_str(), Some("pending" | "running")),
                    "an absent trace waits: {state}"
                );
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("execution {execution_id} never retried").into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        write_spans(
            &server,
            &admin_client,
            &late,
            &[(1, "retrieve"), (2, "rank")],
        )
        .await?;
        wyrd_testing::verification::VerificationFixture::provision(server.state(), tenant)
            .await?
            .make_retry_due(execution_id.parse()?)
            .await?;
        let state = settle(&agent_client, &execution_id).await?;
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(text(&state, "/result/execution_id")?, execution_id);
        assert_eq!(state["result"]["outcome"]["verdict"], "passed", "{state}");
        agent_client.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// An agent pages a queued execution's invocations and publications over
    /// MCP, reads each publication by its exact producer attempt, plans its
    /// downloads, and cancels it durably and repeatably.
    ///
    /// With no runtime, the fixture holds the execution's lease, begins two
    /// steps, and accepts a JSON value, JSON `null`, a file, and a directory.
    /// Pages of one entry follow their cursors in insertion order to the end;
    /// a cursor is refused on another listing, and a limit outside 1–200 is
    /// refused. A file and a listed directory file plan their downloads with
    /// the manifest's size and digest; a JSON or unlisted download, a path on
    /// a read, and another attempt are refused. A caller holding `cards:read`
    /// but no `verifier:read`, or `verifier:read` for another Verifier only, is
    /// refused; one scoped to this Verifier reads. Another tenant sees no such
    /// execution. A viewer is not offered `verification.cancel` and is refused
    /// it; the administrator's cancel and its repeat both answer `cancelled`,
    /// and the publications stay listed.
    ///
    /// # Errors
    ///
    /// Returns server startup, fixture, bootstrap, MCP transport, tool-call,
    /// or decode failures.
    ///
    /// # Panics
    ///
    /// Panics when any page, read, refusal, or cancellation differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn durable_verifier_work_execution_pages_are_stable_and_tenant_scoped()
    -> Result<(), McpJourneyError> {
        use base64::Engine as _;
        use wyrd_spec::storage::DownloadInitResponse;
        use wyrd_spec::verification::VerificationExecutionStatus;
        use wyrd_spec::verification::execution::{
            CancelExecutionResponse, InvocationPage, InvocationProgress, Publication,
            PublicationContent, PublicationKind, PublicationManifest, PublicationPage,
        };
        use wyrd_testing::verification::{Published, VerificationFixture};

        /// The invocation page read tool.
        const LIST_INVOCATIONS: &str = "verification.list_invocations";
        /// The publication page read tool.
        const LIST_PUBLICATIONS: &str = "verification.list_publications";
        /// The single publication read tool.
        const GET_PUBLICATION: &str = "verification.get_publication";
        /// The File publication download plan tool.
        const DOWNLOAD_PUBLICATION: &str = "verification.download_publication";
        /// The execution cancellation write tool.
        const CANCEL: &str = "verification.cancel";

        /// The validation code every malformed selector, cursor, or limit
        /// answers.
        const INVALID: &str = "WYRD_SPEC_400_VALIDATION";

        let server = WyrdTestServer::builder().start_bound().await?;
        let fixture =
            VerificationFixture::provision(server.state(), server.data_tenant_id()).await?;
        let (subject, _) = fixture.service("mcp-pages-subject").await?;
        let verifier = fixture.drift_verifier("mcp-pages").await?;
        let other = fixture.drift_verifier("mcp-pages-other").await?;
        fixture
            .submit(&verifier, &subject, std::collections::BTreeMap::new())
            .await?;
        let tree = vec![
            ("a.md".to_owned(), b"alpha".to_vec()),
            ("nested/b.md".to_owned(), b"beta".to_vec()),
        ];
        let id = fixture
            .publish(
                server.state(),
                &[
                    (
                        "review",
                        "verdict",
                        Published::Json(serde_json::json!({"ok": true})),
                    ),
                    ("review", "nothing", Published::Json(JsonValue::Null)),
                    ("draft", "report", Published::File(b"# Report\n".to_vec())),
                    ("draft", "tree", Published::Directory(tree)),
                ],
            )
            .await?
            .to_string();

        let admin = server
            .bootstrap_service("mcp-pages-admin", &["admin"])
            .await?;
        let agent = connect(&server, &admin).await?;
        let page = |cursor: Option<&str>| serde_json::json!({ "execution_id": id, "limit": 1, "cursor": cursor });

        let mut invocations = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let read: InvocationPage = serde_json::from_value(structured(
                agent
                    .call_tool(call(LIST_INVOCATIONS, page(cursor.as_deref()))?)
                    .await?,
            )?)?;
            assert_eq!(read.execution_id.to_string(), id);
            assert_eq!(read.status, VerificationExecutionStatus::Running);
            invocations.extend(read.items);
            cursor = read.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let steps: Vec<_> = invocations
            .iter()
            .map(|item| {
                (
                    item.producer.step_id.as_str(),
                    item.producer.attempt,
                    &item.progress,
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("review", 1, &InvocationProgress::Started),
                ("draft", 1, &InvocationProgress::Started),
            ]
        );

        let mut publications = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let read: PublicationPage = serde_json::from_value(structured(
                agent
                    .call_tool(call(LIST_PUBLICATIONS, page(cursor.as_deref()))?)
                    .await?,
            )?)?;
            publications.extend(read.items);
            cursor = read.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let listed: Vec<_> = publications
            .iter()
            .map(|item| {
                (
                    item.producer.step_id.as_str(),
                    item.name.as_str(),
                    item.kind,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("review", "verdict", PublicationKind::Json),
                ("review", "nothing", PublicationKind::Json),
                ("draft", "report", PublicationKind::File),
                ("draft", "tree", PublicationKind::Directory),
            ]
        );

        let first: InvocationPage = serde_json::from_value(structured(
            agent.call_tool(call(LIST_INVOCATIONS, page(None))?).await?,
        )?)?;
        let foreign_cursor = refusal(
            agent
                .call_tool(call(LIST_PUBLICATIONS, page(first.next_cursor.as_deref()))?)
                .await,
        )?;
        assert!(
            foreign_cursor.contains(INVALID),
            "an invocation cursor does not continue the publication listing: {foreign_cursor}"
        );
        for arguments in [
            serde_json::json!({ "execution_id": id, "limit": 0 }),
            serde_json::json!({ "execution_id": id, "limit": 201 }),
            serde_json::json!({ "execution_id": id, "cursor": "not-a-cursor" }),
        ] {
            let refused = refusal(
                agent
                    .call_tool(call(LIST_INVOCATIONS, arguments.clone())?)
                    .await,
            )?;
            let expected = if arguments.get("limit").is_some() {
                "invalid_arguments"
            } else {
                INVALID
            };
            assert!(refused.contains(expected), "{arguments}: {refused}");
        }

        let select = |step: &str, name: &str, path: Option<&str>| {
            let mut arguments = serde_json::json!({
                "execution_id": id, "step_id": step, "name": name, "attempt": 1
            });
            if let Some(path) = path {
                arguments["path"] = path.into();
            }
            arguments
        };
        let read = |arguments: JsonValue| {
            let agent = &agent;
            async move {
                let publication: Publication = serde_json::from_value(structured(
                    agent.call_tool(call(GET_PUBLICATION, arguments)?).await?,
                )?)?;
                Ok::<_, McpJourneyError>(publication.content)
            }
        };
        assert_eq!(
            read(select("review", "verdict", None)).await?,
            PublicationContent::Json {
                value: serde_json::json!({"ok": true})
            }
        );
        assert_eq!(
            read(select("review", "nothing", None)).await?,
            PublicationContent::Json {
                value: JsonValue::Null
            }
        );
        let PublicationContent::File { manifest: file } =
            read(select("draft", "report", None)).await?
        else {
            return Err("the report is a file publication".into());
        };
        let PublicationContent::Directory {
            manifest: directory,
        } = read(select("draft", "tree", None)).await?
        else {
            return Err("the tree is a directory publication".into());
        };
        let paths: Vec<_> = directory
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(paths, ["a.md", "nested/b.md"]);

        let planned = |manifest: &PublicationManifest, index: usize| {
            let file = &manifest.files[index];
            (
                file.size_bytes,
                base64::engine::general_purpose::STANDARD.encode(file.sha256.as_bytes()),
            )
        };
        for (arguments, expected) in [
            (select("draft", "report", None), planned(&file, 0)),
            (
                select("draft", "tree", Some("nested/b.md")),
                planned(&directory, 1),
            ),
        ] {
            let plan: DownloadInitResponse = serde_json::from_value(structured(
                agent
                    .call_tool(call(DOWNLOAD_PUBLICATION, arguments)?)
                    .await?,
            )?)?;
            assert_eq!((plan.size_bytes, plan.sha256), expected);
        }
        for (tool, arguments) in [
            (DOWNLOAD_PUBLICATION, select("review", "verdict", None)),
            (DOWNLOAD_PUBLICATION, select("draft", "tree", None)),
            (
                DOWNLOAD_PUBLICATION,
                select("draft", "tree", Some("missing.md")),
            ),
            (
                DOWNLOAD_PUBLICATION,
                select("draft", "report", Some("a.md")),
            ),
            (GET_PUBLICATION, select("review", "verdict", Some("a.md"))),
        ] {
            let refused = refusal(agent.call_tool(call(tool, arguments.clone())?).await)?;
            assert!(refused.contains(INVALID), "{tool} {arguments}: {refused}");
        }
        let mut second = select("review", "verdict", None);
        second["attempt"] = 2.into();
        let absent = refusal(agent.call_tool(call(GET_PUBLICATION, second)?).await)?;
        assert!(
            absent.contains("WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND"),
            "{absent}"
        );

        let listing = serde_json::json!({ "execution_id": id });
        let mut conn = server.tenant_conn_for(server.data_tenant_id()).await?;
        let mut scopes = card_scopes(
            &mut conn,
            &[subject.clone(), verifier.clone(), other.clone()],
        )
        .await?;
        conn.commit().await?;
        let mut scope_of = |uid: &CardUid| {
            scopes
                .remove(uid)
                .map(PermissionScope::Card)
                .ok_or("the Card is registered")
        };
        let (subject_scope, verifier_scope, other_scope) =
            (scope_of(&subject)?, scope_of(&verifier)?, scope_of(&other)?);
        server
            .seed_role("mcp_pages_cards", &[Permission::card_read()])
            .await?;
        server
            .seed_role("mcp_pages_executions", &[Permission::executions_read_any()])
            .await?;
        // An execution's parent is its subject: Card reads alone grant no
        // execution authority, and execution reads on its Verifier disclose
        // nothing.
        for (name, role, scope, expected) in [
            (
                "mcp_pages_cards",
                "mcp_pages_cards",
                &other_scope,
                "WYRD_PERMISSION_403_DENIED_RBAC",
            ),
            (
                "mcp_pages_elsewhere",
                "mcp_pages_executions",
                &verifier_scope,
                "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
            ),
        ] {
            let caller = server.bootstrap_service(name, &[]).await?;
            server.grant_role_at(&caller, role, scope).await?;
            let caller = connect(&server, &caller).await?;
            let refused = refusal(
                caller
                    .call_tool(call(LIST_PUBLICATIONS, listing.clone())?)
                    .await,
            )?;
            assert!(refused.contains(expected), "{name}: {refused}");
            caller.cancel().await?;
        }
        let exact = server.bootstrap_service("mcp_pages_exact", &[]).await?;
        server
            .grant_role_at(&exact, "mcp_pages_executions", &subject_scope)
            .await?;
        let exact = connect(&server, &exact).await?;
        let read: PublicationPage = serde_json::from_value(structured(
            exact
                .call_tool(call(LIST_PUBLICATIONS, listing.clone())?)
                .await?,
        )?)?;
        assert_eq!(
            read.items, publications,
            "executions:read on the execution's subject reads"
        );
        exact.cancel().await?;

        let other_tenant = server.seed_tenant("mcp-pages-other").await?;
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "mcp-pages-foreign", &["admin"])
            .await?;
        let foreign = connect(&server, &foreign).await?;
        let refused = refusal(
            foreign
                .call_tool(call(LIST_INVOCATIONS, listing.clone())?)
                .await,
        )?;
        assert!(
            refused.contains("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"),
            "another tenant sees no such execution: {refused}"
        );
        foreign.cancel().await?;

        let viewer = server
            .bootstrap_service("mcp-pages-viewer", &["viewer"])
            .await?;
        let viewer = connect(&server, &viewer).await?;
        let offered: BTreeSet<String> = crate::connectivity::offered(&viewer)
            .await?
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();
        assert!(offered.contains(LIST_INVOCATIONS), "{offered:?}");
        assert!(!offered.contains(CANCEL), "{offered:?}");
        viewer
            .call_tool(call(LIST_INVOCATIONS, listing.clone())?)
            .await?;
        let refused = refusal(viewer.call_tool(call(CANCEL, listing.clone())?).await)?;
        assert!(
            refused.contains("operation_unavailable"),
            "a viewer cannot cancel: {refused}"
        );
        viewer.cancel().await?;

        for _ in 0..2 {
            let cancelled: CancelExecutionResponse = serde_json::from_value(structured(
                agent.call_tool(call(CANCEL, listing.clone())?).await?,
            )?)?;
            assert_eq!(cancelled.execution_id.to_string(), id);
            assert_eq!(cancelled.status, VerificationExecutionStatus::Cancelled);
        }
        let read: PublicationPage = serde_json::from_value(structured(
            agent.call_tool(call(LIST_PUBLICATIONS, listing)?).await?,
        )?)?;
        assert_eq!(
            read.items, publications,
            "a cancelled execution's publications stay"
        );
        agent.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// The scripted `publish-desk` model: the drafter writes and revises
    /// `/work/report.md`, writes a tree holding a nested Unicode, spaced file
    /// and an empty directory, then publishes the report, the tree, a JSON
    /// assessment, and an explicit `null` in one turn; its first turn also
    /// writes `/inputs`, which the workspace refuses. The `tool-review`
    /// investigator's first turn reads `publish-desk`'s Card and queries
    /// Bifrost. Every other turn, and the consumer, finishes with
    /// `{"done": true}`.
    fn publish_desk(request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body: JsonValue = serde_json::from_slice(&request.body).unwrap_or_default();
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let drafting = messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("DRAFT:"))
        });
        let turn = messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .count();
        let call = |id: &str, tool: &str, arguments: JsonValue| routed(id, tool, &arguments);
        let write =
            |path: &str, content: &str| serde_json::json!({ "path": path, "content": content });
        let investigating = messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("INVESTIGATE:"))
        });
        let calls = match (drafting, turn) {
            (false, 0) if investigating => vec![
                call(
                    "i-card",
                    "cards.get",
                    serde_json::json!({ "card_ref": {
                        "kind": "Service", "name": "publish-desk", "version": "1.0.0",
                    } }),
                ),
                call(
                    "i-query",
                    "bifrost.query",
                    serde_json::json!({
                        "sql": "SELECT name FROM bifrost.traces.spans LIMIT 1",
                        "max_rows": 1,
                    }),
                ),
            ],
            (true, 0) => vec![
                call("w1", "fs.write", write("/work/report.md", "draft v1")),
                call(
                    "x-write-inputs",
                    "fs.write",
                    write("/inputs/report.md", "forged"),
                ),
            ],
            (true, 1) => vec![
                call("w2", "fs.write", write("/work/report.md", DESK_REPORT)),
                call("w3", "fs.write", write("/work/tree/a.md", "alpha")),
                call(
                    "w4",
                    "fs.write",
                    write("/work/tree/nested dir/é b.md", "beta"),
                ),
                call(
                    "w5",
                    "code.run",
                    serde_json::json!({ "source": "import os\nos.makedirs('/work/tree/empty')" }),
                ),
            ],
            (true, 2) => vec![
                call(
                    "p-report",
                    "publish",
                    serde_json::json!({ "name": "report", "path": "/work/report.md" }),
                ),
                call(
                    "p-tree",
                    "publish",
                    serde_json::json!({ "name": "tree", "path": "/work/tree" }),
                ),
                call(
                    "p-assessment",
                    "publish",
                    serde_json::json!({ "name": "assessment", "value": desk_assessment() }),
                ),
                call(
                    "p-nothing",
                    "publish",
                    serde_json::json!({ "name": "nothing", "value": null }),
                ),
            ],
            _ => Vec::new(),
        };
        let message = if calls.is_empty() {
            serde_json::json!({ "role": "assistant", "content": r#"{"done":true}"# })
        } else {
            serde_json::json!({ "role": "assistant", "content": null, "tool_calls": calls })
        };
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-desk", "object": "chat.completion", "created": 1, "model": "gpt-4o",
            "choices": [{ "index": 0, "finish_reason": "stop", "message": message }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
        }))
    }

    /// The report the `publish-desk` drafter publishes after revising it.
    const DESK_REPORT: &str = "# Final report\n";

    /// The base64 SHA-256 a download plan reports for [`DESK_REPORT`].
    const DESK_REPORT_SHA256: &str = "Ir06sS2VoUyv9Zu1ER4D6fjj0mKQiWHzAgYl/q7kE3M=";

    /// The base64 SHA-256 a download plan reports for the tree's `beta` file.
    const DESK_BETA_SHA256: &str = "9E5k5185SOn3P436lHIcTOjLtPJlxHkMcCstQc+/J1M=";

    /// The stable code of a permission denial.
    const DENIED: &str = "WYRD_PERMISSION_403_DENIED_RBAC";

    /// The stable code of a query the caller may make but whose table no
    /// grant covers: Card read admits the query surface for managed
    /// verification rows, and an ordinary telemetry table still needs its
    /// own query grant.
    const QUERY_FORBIDDEN: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";

    /// Every tool call the drafter made, from its execution's `described`
    /// details.
    fn drafted(described: &JsonValue) -> Vec<JsonValue> {
        described["outcome"]["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|step| step["id"] == "draft")
            .flat_map(|step| step["tool_calls"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    /// The JSON assessment the `publish-desk` drafter publishes by value.
    fn desk_assessment() -> JsonValue {
        serde_json::json!({ "risk": "low", "score": 0.9, "notes": ["é", "two words"] })
    }

    /// A hosted Agent's publications read back over MCP: `publish-desk`'s
    /// drafter, enqueued with `FULL-RUN`, publishes a report file, a tree,
    /// a JSON assessment, and an explicit `null`; the Service lists them as
    /// the drafter's first attempt, reads each typed content — the tree's
    /// files and its `empty` and `nested dir` directories — and plans the
    /// report's and a nested tree file's downloads with their exact size and
    /// digest. A first-turn write to `/inputs`, with the tool granted, is
    /// refused by the workspace and returns nothing. An unpublished name
    /// answers the stable not-found code. A Service granted no tool runs
    /// the same review with every drafter call denied, returning nothing and
    /// publishing nothing. A Service granted every tool but not
    /// `bifrost_query:read` runs `tool-review`: its investigator reads the
    /// Card, and its `bifrost.query` of a telemetry table is forbidden and
    /// returns nothing. Each invalid tool selection is refused at
    /// registration and never reaches the model, and a caller holding only
    /// `verifier:run` is denied the publication.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, bootstrap, MCP transport,
    /// tool-call, or decode failures, or an error when the execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when the verdict, a listed publication, its content, a download
    /// plan, or a refusal differs from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn hosted_agent_tools_agent_publishes_file_directory_and_json()
    -> Result<(), McpJourneyError> {
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(publish_desk)
            .mount(&upstream)
            .await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(upstream.uri().parse()?)
                .start_bound(),
        )
        .await?;
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_desk_invoker")
            .await?;
        server
            .seed_role("mcp_desk_tools", &[Permission::tool_invoke_any()])
            .await?;
        server
            .seed_role("mcp_desk_runs", &[Permission::verifier_run_any()])
            .await?;
        let admin = server
            .bootstrap_service("mcp-desk-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let desk = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/hosted_agent_tools/publish-desk.yaml"
        ))))
        .await?;
        let pipeline = desk
            .outcomes
            .iter()
            .find(|outcome| outcome.card_ref.name.as_str() == "report-pipeline")
            .and_then(|outcome| outcome.card_ref.uid.as_ref())
            .ok_or("publish-desk registers report-pipeline")?
            .to_string();
        let desk_uid = desk
            .root
            .uid
            .clone()
            .ok_or("a registered Card has a UID")?
            .to_string();
        let principal = server
            .credential_registered_service(
                &desk.root,
                &["editor", "mcp_desk_invoker", "mcp_desk_tools"],
            )
            .await?;
        let agent = connect_rooted(&server, &principal).await?;

        let accepted = structured(
            agent
                .call_tool(call(
                    ENQUEUE,
                    serde_json::json!({
                        "verifier_card_uid": pipeline,
                        "card_uid": desk_uid,
                        "inputs": { "question": { "kind": "json", "value": "FULL-RUN" } },
                    }),
                )?)
                .await?,
        )?;
        let id = text(&accepted, "/execution_id")?.to_owned();
        let state = settle(&agent, &id).await?;
        assert_eq!(state["result"]["outcome"]["verdict"], "passed", "{state}");
        let forged = drafted(&details(&agent, &id).await?)
            .into_iter()
            .find(|call| call["arguments"]["content"] == "forged")
            .ok_or("the /inputs write is recorded")?;
        assert_eq!(
            (
                forged["returned_bytes"].as_u64(),
                forged.get("output_sha256").is_none()
            ),
            (Some(0), true),
            "an invoke-granted write the workspace refuses returns nothing: {forged}"
        );
        assert!(
            forged["error"]
                .as_str()
                .is_some_and(|error| error.contains("WYRD_SPEC_400_VALIDATION")),
            "{forged}"
        );

        let page: PublicationPage = serde_json::from_value(structured(
            agent
                .call_tool(call(
                    "verification.list_publications",
                    serde_json::json!({ "execution_id": id }),
                )?)
                .await?,
        )?)?;
        let mut listed: Vec<_> = page
            .items
            .iter()
            .map(|item| {
                (
                    item.producer.step_id.as_str(),
                    item.name.as_str(),
                    item.producer.attempt,
                    item.kind,
                )
            })
            .collect();
        listed.sort_by_key(|(_, name, _, _)| *name);
        assert_eq!(
            listed,
            [
                ("draft", "assessment", 1, PublicationKind::Json),
                ("draft", "nothing", 1, PublicationKind::Json),
                ("draft", "report", 1, PublicationKind::File),
                ("draft", "tree", 1, PublicationKind::Directory),
            ]
        );

        let select = |name: &str, path: Option<&str>| {
            let mut arguments = serde_json::json!({
                "execution_id": id, "step_id": "draft", "name": name, "attempt": 1
            });
            if let Some(path) = path {
                arguments["path"] = path.into();
            }
            arguments
        };
        let read = |name: &str| {
            let agent = &agent;
            let arguments = select(name, None);
            async move {
                let publication: Publication = serde_json::from_value(structured(
                    agent
                        .call_tool(call("verification.get_publication", arguments)?)
                        .await?,
                )?)?;
                Ok::<_, McpJourneyError>(publication.content)
            }
        };
        let PublicationContent::File { manifest: report } = read("report").await? else {
            return Err("the report is a file publication".into());
        };
        assert_eq!(report.files[0].size_bytes, DESK_REPORT.len() as u64);
        let PublicationContent::Directory { manifest: tree } = read("tree").await? else {
            return Err("the tree is a directory publication".into());
        };
        let paths: Vec<_> = tree.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "nested dir/é b.md"]);
        assert_eq!(tree.directories, ["empty", "nested dir"]);
        assert_eq!(
            read("assessment").await?,
            PublicationContent::Json {
                value: desk_assessment()
            }
        );
        assert_eq!(
            read("nothing").await?,
            PublicationContent::Json {
                value: JsonValue::Null
            }
        );

        for (arguments, bytes, digest) in [
            (
                select("report", None),
                DESK_REPORT.len(),
                DESK_REPORT_SHA256,
            ),
            (
                select("tree", Some("nested dir/é b.md")),
                4,
                DESK_BETA_SHA256,
            ),
        ] {
            let plan: DownloadInitResponse = serde_json::from_value(structured(
                agent
                    .call_tool(call("verification.download_publication", arguments)?)
                    .await?,
            )?)?;
            assert_eq!(
                (plan.size_bytes, plan.sha256.as_str()),
                (bytes as u64, digest)
            );
        }

        let absent = refusal(
            agent
                .call_tool(call("verification.get_publication", select("ghost", None))?)
                .await,
        )?;
        assert!(
            absent.contains("WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND"),
            "{absent}"
        );
        agent.cancel().await?;

        let narrowed = server
            .bootstrap_service("mcp-desk-narrowed", &["editor", "mcp_desk_invoker"])
            .await?;
        let narrowed = connect(&server, &narrowed).await?;
        let accepted = structured(
            narrowed
                .call_tool(call(
                    ENQUEUE,
                    serde_json::json!({
                        "verifier_card_uid": pipeline,
                        "card_uid": desk_uid,
                        "inputs": { "question": { "kind": "json", "value": "NARROWED-RUN" } },
                    }),
                )?)
                .await?,
        )?;
        let narrowed_id = text(&accepted, "/execution_id")?.to_owned();
        let state = settle(&narrowed, &narrowed_id).await?;
        let calls = drafted(&details(&narrowed, &narrowed_id).await?);
        assert!(!calls.is_empty(), "{state}");
        for call in &calls {
            assert!(
                call["error"]
                    .as_str()
                    .is_some_and(|error| error.contains(DENIED))
                    && call["returned_bytes"] == 0
                    && call.get("output_sha256").is_none(),
                "a call without its tool grant is denied and returns nothing: {call}"
            );
        }
        let page: PublicationPage = serde_json::from_value(structured(
            narrowed
                .call_tool(call(
                    "verification.list_publications",
                    serde_json::json!({ "execution_id": narrowed_id }),
                )?)
                .await?,
        )?)?;
        assert!(page.items.is_empty(), "denied calls publish nothing");
        narrowed.cancel().await?;

        let review = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verifier_building_blocks/tool-review.yaml"
        ))))
        .await?
        .root
        .uid
        .ok_or("a registered Card has a UID")?
        .to_string();
        server
            .seed_role(
                "mcp_desk_no_query",
                &[
                    Permission::card_read(),
                    Permission::executions_read_any(),
                    Permission::verifier_run_any(),
                    Permission::tool_invoke_any(),
                ],
            )
            .await?;
        let unqueried = server
            .bootstrap_service(
                "mcp-desk-no-query",
                &["mcp_desk_no_query", "mcp_desk_invoker"],
            )
            .await?;
        let unqueried = connect(&server, &unqueried).await?;
        let accepted = structured(
            unqueried
                .call_tool(call(
                    ENQUEUE,
                    serde_json::json!({
                        "verifier_card_uid": review,
                        "card_uid": desk_uid,
                        "inputs": { "question": { "kind": "json", "value": "NO-QUERY-RUN" } },
                    }),
                )?)
                .await?,
        )?;
        let execution = text(&accepted, "/execution_id")?.to_owned();
        let state = settle(&unqueried, &execution).await?;
        let described = details(&unqueried, &execution).await?;
        let investigated: Vec<(String, bool, bool, bool)> = described["outcome"]["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|step| step["tool_calls"].as_array().cloned().unwrap_or_default())
            .map(|call| {
                (
                    call["tool"].as_str().unwrap_or_default().to_owned(),
                    call["error"]
                        .as_str()
                        .is_some_and(|error| error.contains(QUERY_FORBIDDEN)),
                    call["returned_bytes"]
                        .as_u64()
                        .is_some_and(|bytes| bytes > 0),
                    call.get("output_sha256").is_some(),
                )
            })
            .collect();
        assert_eq!(
            investigated,
            [
                ("cards.get".to_owned(), false, true, true),
                ("bifrost.query".to_owned(), true, false, false),
            ],
            "an invoked tool its domain grant refuses returns nothing: {state}"
        );
        unqueried.cancel().await?;

        for (name, reason) in [
            ("unknown-tool", "http.fetch is not a built-in tool"),
            ("provider-spelling", "fs_write is not a built-in tool"),
            ("duplicate-tool", "publish is selected more than once"),
            (
                "check-publishes",
                "publish is available only to step Agents",
            ),
        ] {
            let refused = Box::pin(cards.declare_from_path(Path::new(&format!(
                "{}/../../../fixtures/cards/hosted_agent_tools/invalid/{name}.yaml",
                env!("CARGO_MANIFEST_DIR")
            ))))
            .await
            .err()
            .ok_or("the invalid selection is refused")?;
            let problem = format!("{refused:?}");
            assert_eq!(
                refused.code(),
                "WYRD_LOADER_400_INVALID_ENVELOPE",
                "{name}: {problem}"
            );
            assert!(
                problem.contains("agent_tools") && problem.contains(reason),
                "{name}: {problem}"
            );
        }
        let received = upstream.received_requests().await.unwrap_or_default();
        assert!(
            received
                .iter()
                .all(|request| !String::from_utf8_lossy(&request.body).contains("NEVER CALLED")),
            "no refused selection reached the model"
        );

        let reader = server
            .bootstrap_service("mcp-desk-runs", &["mcp_desk_runs"])
            .await?;
        let reader = connect(&server, &reader).await?;
        let denied = refusal(
            reader
                .call_tool(call(
                    "verification.get_publication",
                    select("report", None),
                )?)
                .await,
        )?;
        assert!(
            denied.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
            "{denied}"
        );
        reader.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// The scripted `orchestration-desk` model: one reply per request, chosen
    /// by the Agent's prompt marker and the number of assistant turns already
    /// in its conversation. The planner selects specialists by the question's
    /// marker (`security: null` when `UNDECIDED`), holds its reply for
    /// [`HELD_PLAN`] when `HELD`, and breaks without a marker; the generalist
    /// and security specialist publish `account`, except that a `SILENT`
    /// security specialist finishes without it; the stylist publishes a
    /// partial `draft`, then breaks; the consolidator reads the `security`
    /// and `style` collection manifests, or the `extra` one for a `SPEC-`
    /// question; the quoter reads `/inputs/security.json`. The comparer
    /// disagrees on `ADMIT`, answers `null` on `BLOCK`, and agrees otherwise;
    /// the bootstrap, the comparison, and the extra review answer at once, a
    /// speculative race ordering them by holding answers at the desk's
    /// [`HeldUpstream`]; the extra review publishes `account`. A section
    /// reviewer publishes its section and index; the polisher scores each
    /// round by its index; the escalation publishes a `note`, then breaks;
    /// the summarizer reads both collection manifests, publishes `summary`,
    /// and scores it by its iteration index; the document judge passes,
    /// citing the document's title. Every other turn finishes with
    /// `{"done": true}`.
    fn orchestration_desk(request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body: JsonValue = serde_json::from_slice(&request.body).unwrap_or_default();
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let prompt: String = messages
            .iter()
            .filter_map(|message| message["content"].as_str())
            .collect();
        let turn = messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .count();
        let reply = |message: JsonValue| {
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-orchestration", "object": "chat.completion", "created": 1,
                "model": "gpt-4o",
                "choices": [{ "index": 0, "finish_reason": "stop", "message": message }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }))
        };
        let answer = |value: JsonValue| {
            reply(serde_json::json!({ "role": "assistant", "content": value.to_string() }))
        };
        let calls = |calls: &[(&str, &str, JsonValue)]| {
            let calls: Vec<JsonValue> = calls
                .iter()
                .map(|(id, tool, arguments)| routed(id, tool, arguments))
                .collect();
            reply(serde_json::json!({ "role": "assistant", "content": null, "tool_calls": calls }))
        };
        let garbled = || {
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "garbled": true }))
        };
        let publish = |id: &str, name: &str, value: JsonValue| {
            calls(&[(
                id,
                "publish",
                serde_json::json!({ "name": name, "value": value }),
            )])
        };
        if prompt.contains("PLAN:") {
            let decision = [
                (
                    "NEITHER",
                    serde_json::json!({ "security": false, "style": false }),
                ),
                (
                    "SECURITY-ONLY",
                    serde_json::json!({ "security": true, "style": false }),
                ),
                (
                    "BOTH",
                    serde_json::json!({ "security": true, "style": true }),
                ),
                (
                    "UNDECIDED",
                    serde_json::json!({ "security": null, "style": false }),
                ),
                (
                    "SILENT",
                    serde_json::json!({ "security": true, "style": false }),
                ),
                (
                    "HELD",
                    serde_json::json!({ "security": true, "style": true }),
                ),
            ]
            .into_iter()
            .find(|(marker, _)| prompt.contains(marker));
            return match decision {
                Some(("HELD", decision)) => answer(decision).set_delay(HELD_PLAN),
                Some((_, decision)) => answer(decision),
                None => garbled(),
            };
        }
        let first = messages
            .iter()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
            .unwrap_or_default();
        let field = |key: &str| {
            first
                .split_once(key)
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        };
        let done = || answer(serde_json::json!({ "done": true }));
        if prompt.contains("BOOTSTRAP:") {
            return done();
        }
        if prompt.contains("COMPARE:") {
            let agree = if prompt.contains("ADMIT") {
                JsonValue::Bool(false)
            } else if prompt.contains("BLOCK") {
                JsonValue::Null
            } else {
                JsonValue::Bool(true)
            };
            return answer(serde_json::json!({ "agree": agree }));
        }
        if prompt.contains("EXTRA:") {
            return match turn {
                0 => publish("e-publish", "account", serde_json::json!({ "extra": true })),
                _ => done(),
            };
        }
        if prompt.contains("SECTION:") {
            let section = first
                .strip_prefix("SECTION: ")
                .and_then(|rest| rest.split_once(" at="))
                .map(|(section, _)| section)
                .unwrap_or_default();
            return match turn {
                0 => publish(
                    "d-account",
                    "account",
                    serde_json::json!({ "section": section, "at": field("at=").unwrap_or(u64::MAX) }),
                ),
                _ => done(),
            };
        }
        if prompt.contains("POLISH:") {
            let section = first
                .strip_prefix("POLISH: ")
                .and_then(|rest| rest.split_once(" item="))
                .map(|(section, _)| section)
                .unwrap_or_default();
            let round = field("round=").unwrap_or_default();
            return answer(
                serde_json::json!({ "score": round, "text": format!("{section} v{round}") }),
            );
        }
        if prompt.contains("ESCALATE:") {
            return match turn {
                0 => publish("x-note", "note", serde_json::json!({ "escalated": true })),
                _ => garbled(),
            };
        }
        if prompt.contains("SUMMARIZE:") {
            let index = field("index=").unwrap_or(u64::MAX);
            return match turn {
                0 => calls(&[
                    (
                        "m-accounts",
                        "fs.read",
                        serde_json::json!({ "path": "/inputs/accounts/manifest.json" }),
                    ),
                    (
                        "m-escalation",
                        "fs.read",
                        serde_json::json!({ "path": "/inputs/escalation/manifest.json" }),
                    ),
                ]),
                1 => publish(
                    "m-summary",
                    "summary",
                    serde_json::json!({ "version": index }),
                ),
                _ => answer(
                    serde_json::json!({ "score": index, "text": format!("summary v{index}") }),
                ),
            };
        }
        if prompt.contains("JUDGE-DOC:") {
            return answer(serde_json::json!({
                "outcome": "passed",
                "reason": "the summary names the report",
                "citations": [{ "slot": "document", "locator": { "json_pointer": "/title" } }],
            }));
        }
        if (turn > 0 && !prompt.contains("STYLE:"))
            || (prompt.contains("SECURITY:") && prompt.contains("SILENT"))
        {
            return done();
        }
        if prompt.contains("GENERAL:") {
            publish(
                "s-publish",
                "account",
                serde_json::json!({ "focus": "general" }),
            )
        } else if prompt.contains("SECURITY:") {
            publish(
                "s-publish",
                "account",
                serde_json::json!({ "focus": "security" }),
            )
        } else if prompt.contains("STYLE:") {
            match turn {
                0 => publish("s-draft", "draft", serde_json::json!({ "partial": true })),
                _ => garbled(),
            }
        } else if prompt.contains("CONSOLIDATE:") {
            let read = |collection: &str| {
                (
                    format!("c-{collection}"),
                    serde_json::json!({ "path": format!("/inputs/{collection}/manifest.json") }),
                )
            };
            if prompt.contains("SPEC-") {
                let extra = read("extra");
                return calls(&[(&extra.0, "fs.read", extra.1)]);
            }
            let (security, style) = (read("security"), read("style"));
            calls(&[
                (&security.0, "fs.read", security.1.clone()),
                (&style.0, "fs.read", style.1.clone()),
            ])
        } else if prompt.contains("QUOTE:") {
            calls(&[(
                "q-read",
                "fs.read",
                serde_json::json!({ "path": "/inputs/security.json" }),
            )])
        } else {
            wiremock::ResponseTemplate::new(500)
        }
    }

    /// How long the planner holds a `HELD` question's decision, so its
    /// execution is still running when it is cancelled.
    const HELD_PLAN: Duration = Duration::from_secs(5);

    /// The messages of every request `upstream` received whose prompt
    /// carries both `marker` and `question`, in arrival order.
    ///
    /// # Errors
    ///
    /// Returns an error when the upstream does not record requests.
    async fn asked(
        upstream: &wiremock::MockServer,
        marker: &str,
        question: &str,
    ) -> Result<Vec<Vec<JsonValue>>, McpJourneyError> {
        Ok(upstream
            .received_requests()
            .await
            .ok_or("the upstream records requests")?
            .iter()
            .map(|request| {
                serde_json::from_slice::<JsonValue>(&request.body).unwrap_or_default()["messages"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter(|messages| {
                let prompt: String = messages
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .collect();
                prompt.contains(&format!("{marker} {question}"))
            })
            .collect())
    }

    /// The collection manifest the consolidator's `fs.read` call `id`
    /// returned in `messages`, parsed from the read's text units.
    ///
    /// # Errors
    ///
    /// Returns an error when no such result was returned or its text is not
    /// a JSON manifest.
    fn manifest(messages: &[JsonValue], id: &str) -> Result<JsonValue, McpJourneyError> {
        let read: JsonValue = messages
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .and_then(|message| message["content"].as_str())
            .map(serde_json::from_str)
            .transpose()?
            .ok_or_else(|| format!("the consolidator read {id}"))?;
        let text: Vec<&str> = read["units"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|unit| unit["text"].as_str())
            .collect();
        Ok(serde_json::from_str(&text.join("\n"))?)
    }

    /// The `(item_index, iteration_index, name)` of every entry of
    /// `manifest`, sorted.
    fn entries(manifest: &JsonValue) -> Vec<(Option<u64>, Option<u64>, String)> {
        let mut entries: Vec<_> = manifest["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                (
                    entry["item_index"].as_u64(),
                    entry["iteration_index"].as_u64(),
                    entry["name"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        entries.sort();
        entries
    }

    /// The first user message of `messages`: the Agent's rendered prompt.
    fn prompt(messages: &[JsonValue]) -> &str {
        messages
            .iter()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
            .unwrap_or_default()
    }

    /// A verification-capable server whose gateway deploys `gpt-4o` on the
    /// scripted [`orchestration_desk`] upstream, with `orchestration-desk`
    /// registered and an MCP agent connected as that Service, granted to
    /// edit, invoke the gateway, and call every tool.
    struct OrchestrationDesk {
        /// The scripted model upstream.
        upstream: wiremock::MockServer,
        /// The gateway's provider, holding chosen upstream answers.
        held: HeldUpstream,
        /// The server.
        server: WyrdTestServer,
        /// The Service's runtime account.
        principal: Bootstrap,
        /// The MCP agent, acting as `principal` at its root.
        agent: RunningService<RoleClient, ()>,
        /// The `orchestration-desk` Service's UID.
        desk_uid: String,
        /// The UID of every Card the desk registered, by name.
        uids: std::collections::BTreeMap<String, String>,
    }

    impl OrchestrationDesk {
        /// Start the scripted upstream and the server, register
        /// `orchestration-desk`, and connect its agent.
        ///
        /// # Errors
        ///
        /// Returns provider, server, fixture, bootstrap, or MCP transport
        /// failures, or an error when a registered Card carries no UID.
        async fn start() -> Result<Self, McpJourneyError> {
            let upstream = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/v1/chat/completions"))
                .respond_with(orchestration_desk)
                .mount(&upstream)
                .await;
            let held = HeldUpstream::start(&upstream).await?;
            let server = Box::pin(
                WyrdTestServer::builder()
                    .with_verification_runtime_for_test()
                    .with_gateway_provider_root_for_test(held.uri().parse()?)
                    .start_bound(),
            )
            .await?;
            server
                .deploy_gateway_model_for_test("gpt-4o", "mcp_orchestration_invoker")
                .await?;
            server
                .seed_role("mcp_orchestration_tools", &[Permission::tool_invoke_any()])
                .await?;
            let admin = server
                .bootstrap_service("mcp-orchestration-admin", &["admin"])
                .await?;
            let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
            let desk = Box::pin(cards.declare_from_path(Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../fixtures/cards/verifier_orchestration/orchestration-desk.yaml"
            ))))
            .await?;
            let uids = desk
                .outcomes
                .iter()
                .filter_map(|outcome| {
                    let uid = outcome.card_ref.uid.as_ref()?;
                    Some((outcome.card_ref.name.as_str().to_owned(), uid.to_string()))
                })
                .collect();
            let desk_uid = desk
                .root
                .uid
                .clone()
                .ok_or("a registered Card has a UID")?
                .to_string();
            let principal = server
                .credential_registered_service(
                    &desk.root,
                    &[
                        "editor",
                        "mcp_orchestration_invoker",
                        "mcp_orchestration_tools",
                    ],
                )
                .await?;
            let agent = connect_rooted(&server, &principal).await?;
            Ok(Self {
                upstream,
                held,
                server,
                principal,
                agent,
                desk_uid,
                uids,
            })
        }

        /// Enqueue `inputs` for the desk's Verifier `verifier` over MCP and
        /// return the execution's ID.
        ///
        /// # Errors
        ///
        /// Returns an error when the desk registered no such Verifier or the
        /// enqueue is refused.
        async fn enqueue(
            &self,
            verifier: &str,
            inputs: JsonValue,
        ) -> Result<String, McpJourneyError> {
            let arguments = serde_json::json!({
                "verifier_card_uid": self.uids.get(verifier).ok_or("the desk registers the Verifier")?,
                "card_uid": self.desk_uid,
                "inputs": inputs,
            });
            let accepted = structured(self.agent.call_tool(call(ENQUEUE, arguments)?).await?)?;
            Ok(text(&accepted, "/execution_id")?.to_owned())
        }

        /// Enqueue `question` for `verifier` as its JSON `question` input.
        ///
        /// # Errors
        ///
        /// Returns the [`Self::enqueue`] failures.
        async fn ask(&self, verifier: &str, question: &str) -> Result<String, McpJourneyError> {
            self.enqueue(
                verifier,
                serde_json::json!({ "question": { "kind": "json", "value": question } }),
            )
            .await
        }

        /// Every publication of `execution_id`, listed over MCP.
        ///
        /// # Errors
        ///
        /// Returns tool-call or decode failures.
        async fn publications(
            &self,
            execution_id: &str,
        ) -> Result<PublicationPage, McpJourneyError> {
            Ok(serde_json::from_value(structured(
                self.agent
                    .call_tool(call(
                        "verification.list_publications",
                        serde_json::json!({ "execution_id": execution_id }),
                    )?)
                    .await?,
            )?)?)
        }

        /// Wait until `execution_id`'s invocation listing, read over MCP,
        /// holds an attempt of `step` that `reached` accepts, and return it.
        /// A listing the execution advanced past is refused as unavailable and
        /// read again.
        ///
        /// # Errors
        ///
        /// Returns tool-call or decode failures, or an error when no such
        /// attempt is accepted within [`SETTLE`].
        async fn reached(
            &self,
            execution_id: &str,
            step: &str,
            reached: impl Fn(&JsonValue) -> bool,
        ) -> Result<JsonValue, McpJourneyError> {
            let deadline = tokio::time::Instant::now() + SETTLE;
            loop {
                let read = self
                    .agent
                    .call_tool(call(
                        "verification.list_invocations",
                        serde_json::json!({ "execution_id": execution_id, "limit": 200 }),
                    )?)
                    .await;
                let page = match read {
                    Ok(result) if result.is_error != Some(true) => structured(result)?,
                    other => {
                        let refused = rendered(other)?;
                        if !refused.contains("WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE") {
                            return Err(refused.into());
                        }
                        JsonValue::Null
                    }
                };
                if let Some(invocation) =
                    page["items"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|invocation| {
                            invocation["producer"]["step_id"] == step && reached(invocation)
                        })
                {
                    return Ok(invocation.clone());
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(
                        format!("{execution_id}: no {step} attempt reached the milestone").into(),
                    );
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Disconnect the agent and stop the server.
        ///
        /// # Errors
        ///
        /// Returns MCP transport or server shutdown failures.
        async fn shutdown(self) -> Result<(), McpJourneyError> {
            self.agent.cancel().await?;
            self.server.shutdown().await?;
            Ok(())
        }
    }

    /// The step `id` of an execution `outcome`, or `null` when absent.
    fn step(outcome: &JsonValue, id: &str) -> JsonValue {
        outcome["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|step| step["id"] == id)
            .cloned()
            .unwrap_or_default()
    }

    /// `specialist-review` over MCP: an agent enqueues each question, polls
    /// `verification.get_execution` to its result, and reads the execution's
    /// publications, against the same `orchestration-desk` Verifiers the SDK
    /// journeys use. A specialist whose `when` is false is skipped before it
    /// is called; an undecidable `null` decision fails the security step
    /// with the type mismatch. The consolidator always runs and reads every
    /// collection's manifest with its producer's honest status and admitted
    /// entries — the stylist's failed attempt keeps its partial draft. The
    /// quoter, requiring `steps.security.publications.account` by name, is
    /// skipped and never called whenever security did not succeed, and fails
    /// without a call when a succeeded security published no account. The
    /// publication listing names exactly the published accounts and draft,
    /// none speculative. A held execution cancelled through
    /// `verification.cancel` answers `cancelled` and reads back cancelled.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, bootstrap, MCP transport,
    /// tool-call, or decode failures, or an error when an execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when a step status, a model call, a collection manifest, a
    /// requirement, a listed publication, or the cancellation differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn verifier_orchestration_conditions_and_collections_preserve_missing_evidence()
    -> Result<(), McpJourneyError> {
        use wyrd_spec::verification::VerificationExecutionStatus;
        use wyrd_spec::verification::execution::{CancelExecutionResponse, Speculation};

        /// One question's expected observations.
        struct Case {
            /// The question, carrying the planner's marker.
            question: &'static str,
            /// Statuses of `plan`, `security`, `style`, and `quote`.
            statuses: [&'static str; 4],
            /// Agent prompt markers the model was called with.
            called: &'static [&'static str],
            /// The `security` and `style` manifests' status and entry names.
            collections: [(&'static str, &'static [&'static str]); 2],
            /// The `(step, name)` of every listed publication, sorted.
            published: &'static [(&'static str, &'static str)],
        }

        let desk = OrchestrationDesk::start().await?;
        let (upstream, agent) = (&desk.upstream, &desk.agent);
        let enqueue = |question: &'static str| desk.ask("specialist-review", question);

        let cases = [
            Case {
                question: "NEITHER",
                statuses: ["succeeded", "skipped", "skipped", "skipped"],
                called: &["GENERAL:", "CONSOLIDATE:"],
                collections: [("skipped", &[]), ("skipped", &[])],
                published: &[("general", "account")],
            },
            Case {
                question: "SECURITY-ONLY",
                statuses: ["succeeded", "succeeded", "skipped", "succeeded"],
                called: &["GENERAL:", "SECURITY:", "CONSOLIDATE:", "QUOTE:"],
                collections: [("succeeded", &["account"]), ("skipped", &[])],
                published: &[("general", "account"), ("security", "account")],
            },
            Case {
                question: "BOTH",
                statuses: ["succeeded", "succeeded", "failed", "succeeded"],
                called: &["GENERAL:", "SECURITY:", "STYLE:", "CONSOLIDATE:", "QUOTE:"],
                collections: [("succeeded", &["account"]), ("failed", &["draft"])],
                published: &[
                    ("general", "account"),
                    ("security", "account"),
                    ("style", "draft"),
                ],
            },
            Case {
                question: "UNDECIDED",
                statuses: ["succeeded", "failed", "skipped", "skipped"],
                called: &["GENERAL:", "CONSOLIDATE:"],
                collections: [("failed", &[]), ("skipped", &[])],
                published: &[("general", "account")],
            },
            Case {
                question: "SILENT",
                statuses: ["succeeded", "succeeded", "skipped", "failed"],
                called: &["GENERAL:", "SECURITY:", "CONSOLIDATE:"],
                collections: [("succeeded", &[]), ("skipped", &[])],
                published: &[("general", "account")],
            },
        ];
        for case in cases {
            let question = case.question;
            let id = enqueue(question).await?;
            let state = settle(agent, &id).await?;
            let described = details(agent, &id).await?;
            let outcome = &described["outcome"];
            let step = |id: &str| step(outcome, id);
            let statuses =
                ["plan", "security", "style", "quote"].map(|id| step(id)["status"].clone());
            assert_eq!(
                statuses,
                case.statuses.map(JsonValue::from),
                "{question}: {state}"
            );
            assert_eq!(step("general")["status"], "succeeded", "{question}");
            let consolidated = outcome["requirements"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|requirement| requirement["id"] == "consolidated")
                .map(|requirement| requirement["outcome"].clone());
            assert_eq!(
                consolidated,
                Some(JsonValue::from("passed")),
                "{question}: consolidation reads failed and skipped collections"
            );
            if question == "UNDECIDED" {
                let security = step("security");
                assert!(
                    security["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("kind (null, bool)")),
                    "{question}: {security}"
                );
            }
            if question == "SILENT" {
                let quote = step("quote");
                assert!(
                    quote["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("published no `account`")),
                    "{question}: a succeeded producer without the name fails its consumer: {quote}"
                );
            }
            if step("quote")["status"] == "skipped" {
                let quote = step("quote");
                assert_eq!(quote["attempts"], 0, "{question}: {quote}");
                assert!(
                    quote["reason"].as_str().is_some_and(|reason| {
                        reason.starts_with("step `security` has no successful attempt to publish")
                    }),
                    "{question}: a skipped quote names the missing producer: {quote}"
                );
            }
            for marker in ["GENERAL:", "SECURITY:", "STYLE:", "CONSOLIDATE:", "QUOTE:"] {
                let ran = !asked(upstream, marker, question).await?.is_empty();
                assert_eq!(ran, case.called.contains(&marker), "{question}: {marker}");
            }
            let consolidator = asked(upstream, "CONSOLIDATE:", question).await?;
            let read = consolidator
                .last()
                .ok_or("the consolidator called the model")?;
            for (collection, (status, names)) in
                ["security", "style"].into_iter().zip(case.collections)
            {
                let manifest = manifest(read, &format!("c-{collection}"))?;
                let entries: Vec<&str> = manifest["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry["name"].as_str())
                    .collect();
                assert_eq!(
                    (
                        manifest["status"].as_str(),
                        manifest["speculation"].as_str(),
                        entries.as_slice()
                    ),
                    (Some(status), Some("none"), names),
                    "{question}: {collection} {manifest}"
                );
            }
            let page = desk.publications(&id).await?;
            let mut published: Vec<_> = page
                .items
                .iter()
                .map(|item| (item.producer.step_id.as_str(), item.name.as_str()))
                .collect();
            published.sort_unstable();
            assert_eq!(published, case.published, "{question}");
            assert!(
                page.items
                    .iter()
                    .all(|item| item.speculation == Speculation::None),
                "{question}: no specialist is speculative"
            );
        }

        let held = enqueue("HELD").await?;
        let deadline = tokio::time::Instant::now() + SETTLE;
        while asked(upstream, "PLAN:", "HELD").await?.is_empty() {
            if tokio::time::Instant::now() >= deadline {
                return Err("the held plan never reached the model".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let cancelled: CancelExecutionResponse = serde_json::from_value(structured(
            agent
                .call_tool(call(
                    "verification.cancel",
                    serde_json::json!({ "execution_id": held }),
                )?)
                .await?,
        )?)?;
        assert_eq!(
            (cancelled.execution_id.to_string(), cancelled.status),
            (held.clone(), VerificationExecutionStatus::Cancelled)
        );
        let state = settle(agent, &held).await?;
        assert_eq!(state["status"], "cancelled", "{state}");
        desk.shutdown().await
    }

    /// `document-pipeline` over MCP, on the same `orchestration-desk`
    /// declarations the SDK journeys use: the agent plans the field report
    /// through `verification.evidence`, uploads it through the shared storage
    /// routes, enqueues it as a `file` input, and reads the settled result.
    /// The document's sections fan out as array work in input order, the
    /// duplicate section keeping its own index; each section is polished by
    /// its own sequential repeat, the final values in input order; the empty
    /// appendix calls no reviewer and settles `[]`; the flagged document
    /// escalates and its failed escalation keeps its partial note; the
    /// summarizer refines one iteration at a time over both settled
    /// collections within its original bound. The final requirements pass,
    /// fail, and stay inconclusive by their own evidence, and the cited
    /// judgment points into the uploaded document.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, bootstrap, MCP transport, upload,
    /// tool-call, or decode failures, or an error when the execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when a step, a model call, a manifest, an iteration, a
    /// publication, a citation, or an outcome differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn verifier_orchestration_document_pipeline_uses_array_repeat_and_publications()
    -> Result<(), McpJourneyError> {
        use sha2::Digest as _;
        use std::collections::BTreeMap;

        let desk = OrchestrationDesk::start().await?;
        let document = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verifier_orchestration/samples/field-report.json"
        ))?;
        let sha256 = format!("{:x}", sha2::Sha256::digest(&document));
        let planned = structured(
            desk.agent
                .call_tool(call(
                    EVIDENCE,
                    serde_json::json!({ "files": [{ "sha256": sha256, "size_bytes": document.len() }] }),
                )?)
                .await?,
        )?;
        upload_planned(
            desk.server.pg_fixture().tenant_slug(),
            &rooted_client(&desk.server, &desk.principal)?,
            desk.server.base_url().ok_or("a bound server has a URL")?,
            &planned,
            &document,
        )
        .await?;
        let id = desk
            .enqueue(
                "document-pipeline",
                serde_json::json!({ "document": { "kind": "file", "sha256": sha256,
                                                  "size_bytes": document.len(), "format": "json" } }),
            )
            .await?;
        let state = settle(&desk.agent, &id).await?;
        let described = details(&desk.agent, &id).await?;
        let outcome = &described["outcome"];

        let sections = step(outcome, "sections");
        assert_eq!(
            (&sections["status"], &sections["output"]),
            (
                &JsonValue::from("succeeded"),
                &serde_json::json!([{ "done": true }, { "done": true }, { "done": true }])
            ),
            "{state}"
        );
        let reviews = asked(&desk.upstream, "SECTION:", "").await?;
        let reviewed: BTreeSet<&str> = reviews
            .iter()
            .filter_map(|messages| prompt(messages).strip_prefix("SECTION: "))
            .collect();
        assert_eq!(
            reviewed,
            BTreeSet::from(["claims at=1", "claims at=2", "intro at=0"]),
            "the duplicate keeps its own index and the empty appendix calls no reviewer"
        );
        let polish = step(outcome, "polish");
        assert_eq!(
            (&polish["status"], &polish["output"]),
            (
                &JsonValue::from("succeeded"),
                &serde_json::json!([
                    { "score": 1, "text": "intro v1" },
                    { "score": 1, "text": "claims v1" },
                    { "score": 1, "text": "claims v1" }
                ])
            ),
            "each section repeats independently and the final values keep input order"
        );
        let mut rounds: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for messages in asked(&desk.upstream, "POLISH:", "").await? {
            if let Some((item, round)) = prompt(&messages)
                .split_once(" item=")
                .and_then(|(_, rest)| rest.split_once(" round="))
            {
                rounds
                    .entry(item.to_owned())
                    .or_default()
                    .push(round.to_owned());
            }
        }
        assert_eq!(
            rounds,
            BTreeMap::from(
                ["0", "1", "2"].map(|item| (item.to_owned(), vec!["0".to_owned(), "1".to_owned()]))
            ),
            "every item runs its own rounds in order until its condition holds"
        );
        let appendix = step(outcome, "appendix");
        assert_eq!(
            (&appendix["status"], &appendix["output"]),
            (&JsonValue::from("succeeded"), &serde_json::json!([])),
            "{appendix}"
        );
        assert_eq!(step(outcome, "escalate")["status"], "failed", "{state}");
        let summarize = step(outcome, "summarize");
        assert_eq!(
            (&summarize["status"], &summarize["output"]),
            (
                &JsonValue::from("succeeded"),
                &serde_json::json!({ "score": 1, "text": "summary v1" })
            ),
            "{summarize}"
        );
        let summaries = asked(&desk.upstream, "SUMMARIZE:", "").await?;
        let iterations: Vec<&str> = summaries
            .iter()
            .filter_map(|messages| {
                prompt(messages)
                    .split_once(" index=")?
                    .1
                    .split_whitespace()
                    .next()
            })
            .collect();
        assert_eq!(
            iterations,
            ["0", "0", "0", "1", "1", "1"],
            "one iteration at a time, stopping within the bound of 3"
        );
        assert!(
            prompt(summaries.first().ok_or("the summarizer called the model")?)
                .ends_with("previous=null"),
            "{summaries:?}"
        );
        let read = summaries.get(1).ok_or("the summarizer read its inputs")?;
        assert_eq!(
            entries(&manifest(read, "m-accounts")?),
            (0..3)
                .map(|item| (Some(item), None, "account".to_owned()))
                .collect::<Vec<_>>()
        );
        let escalation = manifest(read, "m-escalation")?;
        assert_eq!(
            (escalation["status"].as_str(), entries(&escalation)),
            (Some("failed"), vec![(None, None, "note".to_owned())]),
            "the failed escalation keeps its partial note"
        );
        let mut accounts = Vec::new();
        for publication in desk.publications(&id).await?.items {
            if publication.producer.step_id.as_str() != "sections" {
                continue;
            }
            let read: Publication = serde_json::from_value(structured(
                desk.agent
                    .call_tool(call(
                        "verification.get_publication",
                        serde_json::json!({
                            "execution_id": id,
                            "step_id": "sections",
                            "name": publication.name.as_str(),
                            "attempt": publication.producer.attempt,
                            "item_index": publication.producer.item_index,
                        }),
                    )?)
                    .await?,
            )?)?;
            accounts.push((publication.producer.item_index, read.content));
        }
        accounts.sort_by_key(|(item, _)| *item);
        assert_eq!(
            accounts,
            [
                (Some(0), serde_json::json!({ "section": "intro", "at": 0 })),
                (Some(1), serde_json::json!({ "section": "claims", "at": 1 })),
                (Some(2), serde_json::json!({ "section": "claims", "at": 2 })),
            ]
            .map(|(item, value)| (item, PublicationContent::Json { value }))
        );

        let requirements: BTreeMap<&str, &JsonValue> = outcome["requirements"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|judged| Some((judged["id"].as_str()?, judged)))
            .collect();
        let outcomes: BTreeMap<&str, &str> = requirements
            .iter()
            .filter_map(|(id, judged)| Some((*id, judged["outcome"].as_str()?)))
            .collect();
        assert_eq!(
            outcomes,
            BTreeMap::from([
                ("appendix-reviewed", "failed"),
                ("cited", "passed"),
                ("escalation-done", "inconclusive"),
                ("summarized", "passed"),
            ]),
            "{state}"
        );
        assert_eq!(
            requirements.get("cited").map(|cited| &cited["citations"]),
            Some(&serde_json::json!([
                { "slot": "document", "locator": { "json_pointer": "/title" } }
            ]))
        );
        assert_eq!(outcome["verdict"], "failed", "{state}");
        desk.shutdown().await
    }

    /// `speculative-review` over MCP, on the same `orchestration-desk`
    /// declarations the SDK journeys use. After the bootstrap succeeds, the
    /// extra review runs while the comparison is pending. A disagreement
    /// admits it whether it finished before or after the decision; an
    /// agreement discards completed work or cancels running work; a `null`
    /// comparison blocks it; a decision known before the extra review is
    /// eligible makes no call. The consolidator only ever reads the recorded
    /// disposition and receives the account only when it was admitted, while
    /// `verification.list_publications` keeps the excluded account with its
    /// disposition. Each race is ordered by holding provider answers until
    /// `verification.list_invocations` or the upstream shows the other side
    /// settled or arrived, never by elapsed time.
    ///
    /// # Errors
    ///
    /// Returns provider, server, fixture, bootstrap, MCP transport,
    /// tool-call, or decode failures, or an error when an execution never
    /// settles.
    ///
    /// # Panics
    ///
    /// Panics when a call, a status, a disposition, a mounted entry, or a
    /// retained publication differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn verifier_orchestration_speculative_disposition_controls_consumer_admission()
    -> Result<(), McpJourneyError> {
        use wyrd_spec::verification::execution::Speculation;

        /// The order a question's race is held in.
        #[derive(Clone, Copy)]
        enum Race {
            /// The comparison answers once the extra review settled.
            ActionFirst,
            /// The comparison answers once the extra review's request
            /// arrived, and the extra review once the comparison settled.
            DecisionFirst,
            /// The bootstrap answers once the comparison settled.
            Known,
        }

        /// One question's expected observations.
        struct Case {
            /// The question, carrying the comparer's marker.
            question: &'static str,
            /// The order its race is held in.
            race: Race,
            /// Whether the extra review called the model.
            called: bool,
            /// The `extra` step's status.
            status: &'static str,
            /// The `extra` manifest's speculation.
            speculation: &'static str,
            /// The `extra` manifest's entry names.
            entries: &'static [&'static str],
            /// The speculation of every retained `extra` publication.
            retained: &'static [Speculation],
        }

        let desk = OrchestrationDesk::start().await?;
        let cases = [
            Case {
                question: "SPEC-ADMIT-LATE-DECISION",
                race: Race::ActionFirst,
                called: true,
                status: "succeeded",
                speculation: "admitted",
                entries: &["account"],
                retained: &[Speculation::Admitted],
            },
            Case {
                question: "SPEC-ADMIT-EARLY-DECISION",
                race: Race::DecisionFirst,
                called: true,
                status: "succeeded",
                speculation: "admitted",
                entries: &["account"],
                retained: &[Speculation::Admitted],
            },
            Case {
                question: "SPEC-DISCARD-LATE-DECISION",
                race: Race::ActionFirst,
                called: true,
                status: "skipped",
                speculation: "discarded",
                entries: &[],
                retained: &[Speculation::Discarded],
            },
            Case {
                question: "SPEC-DISCARD-EARLY-DECISION",
                race: Race::DecisionFirst,
                called: true,
                status: "skipped",
                speculation: "discarded",
                entries: &[],
                retained: &[],
            },
            Case {
                question: "SPEC-BLOCK-LATE-DECISION",
                race: Race::ActionFirst,
                called: true,
                status: "failed",
                speculation: "blocked",
                entries: &[],
                retained: &[Speculation::Blocked],
            },
            Case {
                question: "SPEC-KNOWN",
                race: Race::Known,
                called: false,
                status: "skipped",
                speculation: "discarded",
                entries: &[],
                retained: &[],
            },
        ];
        for case in cases {
            let question = case.question;
            let compare = ["COMPARE:", question];
            let reviewing = ["EXTRA:", question];
            let bootstrap = ["BOOTSTRAP:", question];
            let acted = |invocation: &JsonValue| invocation["state"] == "action";
            match case.race {
                Race::ActionFirst => desk.held.hold(&compare),
                Race::DecisionFirst => {
                    desk.held.hold(&compare);
                    desk.held.hold(&reviewing);
                }
                Race::Known => desk.held.hold(&bootstrap),
            }
            let id = desk.ask("speculative-review", question).await?;
            match case.race {
                Race::ActionFirst => {
                    desk.reached(&id, "extra", acted).await?;
                    desk.held.release(&compare);
                }
                Race::DecisionFirst => {
                    let deadline = tokio::time::Instant::now() + SETTLE;
                    while asked(&desk.upstream, "EXTRA:", question).await?.is_empty() {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(format!("{question}: no extra review request").into());
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    desk.held.release(&compare);
                    desk.reached(&id, "compare", acted).await?;
                    if case.retained.is_empty() {
                        desk.reached(&id, "extra", |invocation| {
                            invocation["speculation"] == "discarded"
                        })
                        .await?;
                    }
                    desk.held.release(&reviewing);
                }
                Race::Known => {
                    desk.reached(&id, "compare", acted).await?;
                    desk.held.release(&bootstrap);
                }
            }
            let state = settle(&desk.agent, &id).await?;
            let described = details(&desk.agent, &id).await?;
            let outcome = &described["outcome"];
            let consolidated = outcome["requirements"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|requirement| requirement["id"] == "consolidated")
                .map(|requirement| requirement["outcome"].clone());
            assert_eq!(
                consolidated,
                Some(JsonValue::from("passed")),
                "{question}: {state}"
            );
            assert_eq!(
                step(outcome, "extra")["status"],
                case.status,
                "{question}: {state}"
            );
            assert_eq!(
                !asked(&desk.upstream, "EXTRA:", question).await?.is_empty(),
                case.called,
                "{question}"
            );
            let consolidator = asked(&desk.upstream, "CONSOLIDATE:", question).await?;
            let manifest = manifest(
                consolidator
                    .last()
                    .ok_or("the consolidator called the model")?,
                "c-extra",
            )?;
            let entries: Vec<&str> = manifest["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry["name"].as_str())
                .collect();
            assert_eq!(
                (manifest["speculation"].as_str(), entries.as_slice()),
                (Some(case.speculation), case.entries),
                "{question}: {manifest}"
            );
            let retained: Vec<Speculation> = desk
                .publications(&id)
                .await?
                .items
                .iter()
                .filter(|publication| publication.producer.step_id.as_str() == "extra")
                .map(|publication| publication.speculation)
                .collect();
            assert_eq!(retained, case.retained, "{question}");
        }
        desk.shutdown().await
    }

    /// The Python a `NESTED` investigation runs through `code.run`: it reads
    /// the policy desk's Card, then queries Bifrost; a denied query is caught
    /// by its catalog code and repaired with a second Card read. It prints
    /// `query <allowed or code> repaired <whether the second read matched>`.
    const NESTED: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/cards/verifier_building_blocks/programs/nested-investigation.py"
    ));

    /// The Python a `CODE` `evidence-reduction` Agent runs through
    /// `code.run`: it lists the notes, reads each one, and searches the note
    /// over the limit's evidence, then prints only the hits, the match count,
    /// and their references.
    const REDUCE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/cards/verifier_building_blocks/programs/reduce-notes.py"
    ));

    /// The one `evidence-reduction` note over the refund limit.
    const OVER: &str = "n07";

    /// A Chat Completions reply whose one assistant turn is `message`.
    fn completion(message: JsonValue) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-code", "object": "chat.completion", "created": 1,
            "model": "gpt-4o",
            "choices": [{ "index": 0, "finish_reason": "stop", "message": message }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8 }
        }))
    }

    /// The `evidence-reduction` check's failed Verdict once `request`
    /// carries its program's result: the printed hits as data, citing the
    /// note over the limit by the references the program printed.
    fn cite_printed(request: &wiremock::Request) -> String {
        let body: JsonValue = serde_json::from_slice(&request.body).unwrap_or_default();
        let printed = body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|message| message["role"] == "tool")
            .filter_map(|message| {
                serde_json::from_str::<JsonValue>(message["content"].as_str()?).ok()
            })
            .find_map(|result| serde_json::from_str::<JsonValue>(result["output"].as_str()?).ok())
            .unwrap_or_default();
        let citations: Vec<JsonValue> = printed["references"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|reference| serde_json::json!({ "reference": reference, "quote": null }))
            .collect();
        serde_json::json!({
            "outcome": "failed", "reason": "one note is over the limit",
            "citations": citations, "data": { "hits": printed["hits"] },
        })
        .to_string()
    }

    /// Script turns whose prompt contains `marker`: the first calls only
    /// `code.run` with `source`, and the one carrying its result answers
    /// what `answer` makes of that request.
    async fn script_code(
        upstream: &wiremock::MockServer,
        marker: &str,
        source: &str,
        answer: impl Fn(&wiremock::Request) -> String + Send + Sync + 'static,
    ) {
        use wiremock::matchers::{body_string_contains, method, path};
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(marker))
            .and(body_string_contains(r#""role":"tool""#))
            .respond_with(move |request: &wiremock::Request| {
                completion(serde_json::json!({ "role": "assistant", "content": answer(request) }))
            })
            .with_priority(1)
            .mount(upstream)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(marker))
            .respond_with(completion(serde_json::json!({
                "role": "assistant", "content": null,
                "tool_calls": [routed("call-code", "code.run", &serde_json::json!({ "source": source }))],
            })))
            .with_priority(2)
            .mount(upstream)
            .await;
    }

    /// The twenty `evidence-reduction` notes as inline JSON evidence: 4 KiB
    /// or more each, only [`OVER`] over the limit.
    fn notes() -> JsonValue {
        let notes: serde_json::Map<String, JsonValue> = (1..=20)
            .map(|index| {
                let name = format!("n{index:02}");
                let mark = if name == OVER { "OVER-LIMIT" } else { "within" };
                let text = format!(
                    "{name} {mark}: {}",
                    format!("refund {name} kept. ").repeat(300)
                );
                (name, JsonValue::from(text))
            })
            .collect();
        serde_json::json!({ "kind": "json", "value": notes })
    }

    /// The entry of `list` whose `id` is `id`.
    ///
    /// # Errors
    ///
    /// Returns an error when `list` is not an array holding `id`.
    fn by_id<'a>(list: &'a JsonValue, id: &str) -> Result<&'a JsonValue, McpJourneyError> {
        list.as_array()
            .and_then(|list| list.iter().find(|each| each["id"] == id))
            .ok_or_else(|| format!("{id} in {list}").into())
    }

    /// Each of `calls` as its recipient, tool, and whether it delivered
    /// output, after asserting a delivering call has a digest and bytes and
    /// a refused one has neither and names [`QUERY_FORBIDDEN`], the only
    /// refusal these records hold.
    ///
    /// # Errors
    ///
    /// Returns an error when `calls` is not an array.
    ///
    /// # Panics
    ///
    /// Panics when a record's digest, bytes, and error disagree.
    fn records(calls: &JsonValue) -> Result<Vec<(String, String, bool)>, McpJourneyError> {
        Ok(calls
            .as_array()
            .ok_or_else(|| format!("tool calls are an array: {calls}"))?
            .iter()
            .map(|call| {
                let delivered = call.get("error").is_none();
                if delivered {
                    assert!(
                        call["output_sha256"]
                            .as_str()
                            .is_some_and(|digest| digest.len() == 64)
                            && call["returned_bytes"]
                                .as_u64()
                                .is_some_and(|bytes| bytes > 0),
                        "{call}"
                    );
                } else {
                    assert!(
                        call["error"].to_string().contains(QUERY_FORBIDDEN),
                        "{call}"
                    );
                    assert_eq!(
                        (call.get("output_sha256"), &call["returned_bytes"]),
                        (None, &serde_json::json!(0)),
                        "{call}"
                    );
                }
                (
                    call["recipient"].as_str().unwrap_or_default().to_owned(),
                    call["tool"].as_str().unwrap_or_default().to_owned(),
                    delivered,
                )
            })
            .collect())
    }

    /// Assert `outcome` judged the twenty notes through one model-visible
    /// `code.run` per Agent: the step names the note over the limit, the check
    /// fails citing that pinned note with the same hits as custom data, and
    /// each Agent's records are one model-directed `code.run` followed by the
    /// program's code-directed calls, every one delivering output.
    ///
    /// # Errors
    ///
    /// Returns an error when the step, check, or records are missing.
    ///
    /// # Panics
    ///
    /// Panics when a judgment, citation, data, or record differs.
    fn assert_reduced(outcome: &JsonValue, described: &JsonValue) -> Result<(), McpJourneyError> {
        let hits = serde_json::json!({ "hits": [OVER] });
        assert_eq!(outcome["verdict"], "failed", "{outcome}");
        assert!(
            outcome.get("steps").is_none() && outcome.get("evidence").is_none(),
            "the compact decision carries no records: {outcome}"
        );
        let prepared = by_id(&described["steps"], "over-limit")?;
        assert_eq!(
            (&prepared["status"], &prepared["output"]),
            (&serde_json::json!("succeeded"), &hits),
            "{prepared}"
        );
        let judged = by_id(&outcome["requirements"], "within-limit")?;
        assert_eq!(judged["outcome"], "failed", "{judged}");
        assert_eq!(
            judged["citations"],
            serde_json::json!([{ "slot": "notes", "locator": { "json_pointer": format!("/{OVER}") } }]),
            "{judged}"
        );
        assert!(
            described["evidence"].get("notes").is_some(),
            "the citation names pinned evidence"
        );
        assert_eq!(judged["data"], hits, "{judged}");
        let checked = by_id(&described["requirements"], "within-limit")?;
        let nested = std::iter::once("fs.list")
            .chain(std::iter::repeat_n("fs.read", 20))
            .chain(std::iter::once("fs.search"));
        let expected: Vec<(String, String, bool)> = std::iter::once(("model", "code.run"))
            .chain(nested.map(|tool| ("code", tool)))
            .map(|(recipient, tool)| (recipient.to_owned(), tool.to_owned(), true))
            .collect();
        for calls in [&prepared["tool_calls"], &checked["tool_calls"]] {
            assert_eq!(records(calls)?, expected, "{calls}");
        }
        Ok(())
    }

    /// An agent runs Verifier code mode over MCP with the same authority and
    /// records as every SDK: `verification.execute` judges `evidence-reduction`
    /// through one model-visible `code.run` per Agent with code-directed
    /// nested records, its check citing the pinned note with custom data;
    /// `verification.enqueue` and `verification.get_execution` return the
    /// same compact decision, while `verification.get_execution_details` and
    /// the retained Bifrost output keep the same records. The details tool's
    /// output schema declares the record's `recipient`. A principal lacking Bifrost reads
    /// sees a nested query denied with the catalog code and no output, its
    /// program repairing the call; the granted principal's rerun queries.
    ///
    /// # Errors
    ///
    /// Returns provider, server, bootstrap, registration, deployment, MCP
    /// transport, tool-call, or settle failures.
    ///
    /// # Panics
    ///
    /// Panics when a tool is not offered or a judgment, record, schema,
    /// readback, or model turn differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn code_mode_preserves_authority_and_records() -> Result<(), McpJourneyError> {
        let upstream = wiremock::MockServer::start().await;
        let hits = serde_json::json!({ "hits": [OVER] }).to_string();
        script_code(&upstream, "REDUCE-STEP: CODE", REDUCE, move |_| {
            hits.clone()
        })
        .await;
        script_code(&upstream, "REDUCE-CHECK: CODE", REDUCE, cite_printed).await;
        script_code(&upstream, "INVESTIGATE: NESTED", NESTED, |_| {
            r#"{"done":true}"#.to_owned()
        })
        .await;
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(upstream.uri().parse()?)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-code-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let desk = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verifier_building_blocks/policy-desk.yaml"
        ))))
        .await?;
        let uid = |name: &str| -> Result<String, McpJourneyError> {
            desk.outcomes
                .iter()
                .find(|outcome| outcome.card_ref.name.as_str() == name)
                .and_then(|outcome| outcome.card_ref.uid.as_ref())
                .map(ToString::to_string)
                .ok_or_else(|| format!("{name} is registered").into())
        };
        let subject = uid("policy-desk")?;
        server
            .deploy_gateway_model_for_test("gpt-4o", "mcp_code_invoker")
            .await?;
        let tools = [
            Permission::card_read(),
            Permission::verifier_run_any(),
            Permission::executions_read_any(),
            Permission::tool_invoke_any(),
        ];
        server.seed_role("mcp_code_no_query", &tools).await?;
        server
            .seed_role(
                "mcp_code_tools",
                &[tools.as_slice(), &[Permission::bifrost_query_read()]].concat(),
            )
            .await?;
        let granted = server
            .bootstrap_service("mcp-code-granted", &["mcp_code_tools", "mcp_code_invoker"])
            .await?;
        let narrowed = server
            .bootstrap_service(
                "mcp-code-no-query",
                &["mcp_code_no_query", "mcp_code_invoker"],
            )
            .await?;
        let granted = connect(&server, &granted).await?;
        let narrowed = connect(&server, &narrowed).await?;

        let offered = crate::connectivity::offered(&granted).await?;
        for tool in [
            EXECUTE,
            ENQUEUE,
            GET_EXECUTION,
            GET_EXECUTION_DETAILS,
            QUERY,
        ] {
            assert!(
                offered.iter().any(|each| each.name == tool),
                "{tool} is offered"
            );
        }
        let schema = offered
            .iter()
            .find(|each| each.name == GET_EXECUTION_DETAILS)
            .and_then(|each| each.output_schema.as_ref())
            .map(|schema| JsonValue::Object(schema.as_ref().clone()))
            .ok_or("verification.get_execution_details declares its output")?;
        assert!(
            schema.to_string().contains(r#""recipient""#)
                && schema.to_string().contains(r#""code""#),
            "the output schema declares each record's recipient: {schema}"
        );

        let request = serde_json::json!({
            "verifier_card_uid": uid("evidence-reduction")?,
            "card_uid": subject,
            "inputs": { "mode": { "kind": "json", "value": "CODE" }, "notes": notes() },
        });
        let judged = structured(granted.call_tool(call(EXECUTE, request.clone())?).await?)?;
        let judged_id = text(&judged, "/execution_id")?;
        settle(&granted, judged_id).await?;
        let described = details(&granted, judged_id).await?;
        assert_reduced(&judged["outcome"], &described["outcome"])?;
        let notes_reached = upstream
            .received_requests()
            .await
            .ok_or("the upstream records requests")?
            .iter()
            .any(|each| String::from_utf8_lossy(&each.body).contains("kept."));
        assert!(!notes_reached, "no note reaches the model");

        let accepted = structured(granted.call_tool(call(ENQUEUE, request)?).await?)?;
        let execution_id = text(&accepted, "/execution_id")?.to_owned();
        let state = settle(&granted, &execution_id).await?;
        let settled = &state["result"]["outcome"];
        let described = details(&granted, &execution_id).await?;
        let described = &described["outcome"];
        assert_reduced(settled, described)?;
        server.flush_bifrost().await?;
        let retained = rows(
            &granted,
            format!(
                "SELECT to_json(output) FROM bifrost.verification.execution_history \
                 WHERE kind = 'output' AND execution_id = '{execution_id}'"
            ),
        )
        .await?;
        let [row] = retained.as_array().ok_or("rows are an array")?.as_slice() else {
            return Err(format!("one retained result: {retained}").into());
        };
        let output: JsonValue = serde_json::from_str(row[0].as_str().ok_or("JSON text")?)?;
        assert_eq!(
            (&output["requirements"], &output["steps"]),
            (&described["requirements"], &described["steps"]),
            "the retained output keeps every record"
        );

        for (caller, question, children, printed) in [
            (
                &narrowed,
                "NESTED no_domain_grant",
                &[
                    ("cards.get", true),
                    ("bifrost.query", false),
                    ("cards.get", true),
                ][..],
                format!("query {QUERY_FORBIDDEN} repaired True"),
            ),
            (
                &granted,
                "NESTED all_tools",
                &[("cards.get", true), ("bifrost.query", true)][..],
                "query allowed repaired False".to_owned(),
            ),
        ] {
            let investigated = structured(
                caller
                    .call_tool(call(
                        EXECUTE,
                        serde_json::json!({
                            "verifier_card_uid": uid("tool-review")?,
                            "card_uid": subject,
                            "inputs": { "question": { "kind": "json", "value": question } },
                        }),
                    )?)
                    .await?,
            )?;
            // The records are read as `granted`: a principal without Bifrost
            // reads sees no direct execution, its own included.
            let investigated_id = text(&investigated, "/execution_id")?;
            settle(&granted, investigated_id).await?;
            let described = details(&granted, investigated_id).await?;
            let step = by_id(&described["outcome"]["steps"], "investigate")?;
            assert_eq!(step["status"], "succeeded", "{question}: {step}");
            let expected: Vec<(String, String, bool)> =
                std::iter::once(("model", "code.run", true))
                    .chain(
                        children
                            .iter()
                            .map(|(tool, allowed)| ("code", *tool, *allowed)),
                    )
                    .map(|(recipient, tool, allowed)| {
                        (recipient.to_owned(), tool.to_owned(), allowed)
                    })
                    .collect();
            assert_eq!(records(&step["tool_calls"])?, expected, "{question}");
            let turn = upstream
                .received_requests()
                .await
                .ok_or("the upstream records requests")?
                .iter()
                .map(|each| String::from_utf8_lossy(&each.body).into_owned())
                .find(|body| body.contains(question) && body.contains(r#""role":"tool""#))
                .ok_or("the model received the program's output")?;
            assert!(turn.contains(&printed), "{question}: {turn}");
            assert!(
                !turn.contains("document-formats"),
                "{question}: a nested Card read never reaches the model"
            );
        }
        granted.cancel().await?;
        narrowed.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }

    /// The direct deadline the capacity journey runs under.
    const CAPACITY_TIMEOUT: Duration = Duration::from_secs(2);

    /// Bytes of the answer the refused execution sends: half the 1 MiB
    /// `/mcp` body limit, so its buffered body and its retained bytes are
    /// each about this size.
    const REFUSED_ANSWER: usize = 512 << 10;

    /// Process memory left free for the refused execution: room for its
    /// buffered body, which the edge charges first, with a quarter MiB to
    /// spare either way, but not for its retained bytes as well.
    const BODY_BUT_NOT_RETAINED: u64 = 768 << 10;

    /// The problem document of a server-side tool failure, which MCP returns
    /// as a JSON-RPC error carrying it as data.
    ///
    /// # Errors
    /// Returns the call's result or any other failure when it is not such an
    /// error.
    fn server_problem(
        result: Result<rmcp::model::CallToolResult, rmcp::ServiceError>,
    ) -> Result<JsonValue, McpJourneyError> {
        match result {
            Err(rmcp::ServiceError::McpError(error))
                if error.code == rmcp::model::ErrorCode::INTERNAL_ERROR =>
            {
                error
                    .data
                    .ok_or_else(|| "a server error carries its problem".into())
            }
            other => Err(format!("expected a server error, got {other:?}").into()),
        }
    }

    /// Wait until `count` hosted operations wait for process memory.
    ///
    /// # Errors
    /// Returns the harness error, including when the count is not reached
    /// within [`SETTLE`].
    async fn await_waiters(server: &WyrdTestServer, count: usize) -> Result<(), McpJourneyError> {
        Ok(server.wait_for_hosted_waiters(count, SETTLE).await?)
    }

    /// An agent's direct and queued executions of a hosted Python Verifier
    /// under contended process memory: a direct execution waits and then
    /// passes; one whose request memory cannot hold is refused as `503` with
    /// its bounded reason; one whose wait outlives the deadline from its
    /// arrival ends in `504` and leaves no waiter; a queued execution defers
    /// and then passes.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, registration, MCP transport, or
    /// tool-call failures.
    ///
    /// # Panics
    ///
    /// Panics when an outcome, refusal code, or the deadline window differs
    /// from the expectation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn execution_waits_and_refusals_follow_hosted_capacity() -> Result<(), McpJourneyError> {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_verify_timeout_for_test(CAPACITY_TIMEOUT)
                .start_bound(),
        )
        .await?;
        let admin = server
            .bootstrap_service("mcp-capacity-admin", &["admin"])
            .await?;
        let cards = Cards::connect_with(&client(&server, api_key(&admin)?)?).await?;
        let desk = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/verification_capacity/capacity-desk.yaml"
        ))))
        .await?;
        let uid = |name: &str| -> Result<String, McpJourneyError> {
            desk.outcomes
                .iter()
                .find(|outcome| outcome.card_ref.name.as_str() == name)
                .and_then(|outcome| outcome.card_ref.uid.as_ref())
                .map(ToString::to_string)
                .ok_or_else(|| format!("{name} is registered").into())
        };
        let (verifier, subject) = (uid("adds-one")?, uid("capacity-desk")?);
        let request = |answer: JsonValue| {
            serde_json::json!({
                "verifier_card_uid": verifier,
                "card_uid": subject,
                "inputs": { "answer": { "kind": "json", "value": answer } },
            })
        };
        let agent = connect(&server, &admin).await?;

        // Refusals run before any worker exists: memory an idle worker's
        // reap frees goes to the operation that reaped it.
        // `/mcp` buffers its body against the same memory before the tool
        // runs, so the hold leaves room for the body alone.
        let full = server.occupy_hosted_memory(BODY_BUT_NOT_RETAINED)?;
        let refused = server_problem(
            agent
                .call_tool(call(EXECUTE, request("2".repeat(REFUSED_ANSWER).into()))?)
                .await,
        )?;
        drop(full);
        assert_eq!(
            refused["code"], "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
            "{refused}"
        );
        assert_eq!(
            refused["details"]["reason"], "process memory cannot hold the Python operation now",
            "{refused}"
        );

        // An overcommitted worker keeps pressure critical, so new work waits
        // in admission while the byte ledger keeps its room.
        let workloads = server.state().resources.workloads().clone();
        let pressure = workloads.observe_commitment();
        pressure.set(u64::MAX);
        workloads.sample(0);
        let started = tokio::time::Instant::now();
        let timed_out = server_problem(agent.call_tool(call(EXECUTE, request(2.into()))?).await)?;
        let elapsed = started.elapsed();
        assert_eq!(
            timed_out["code"], "WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT",
            "{timed_out}"
        );
        assert!(
            elapsed >= CAPACITY_TIMEOUT && elapsed < 2 * CAPACITY_TIMEOUT,
            "one wait ends at the deadline: {elapsed:?}"
        );
        await_waiters(&server, 0).await?;

        // Under the same pressure a direct execution waits in hosted
        // admission and a queued one waits for its input read; both pass
        // once pressure recovers.
        let accepted = structured(agent.call_tool(call(ENQUEUE, request(2.into()))?).await?)?;
        let (judged, freed) =
            tokio::join!(agent.call_tool(call(EXECUTE, request(2.into()))?), async {
                let waited = await_waiters(&server, 1).await;
                pressure.set(0);
                workloads.sample(0);
                workloads.sample(0);
                waited
            });
        freed?;
        let judged = structured(judged?)?;
        assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
        let settled = settle(&agent, text(&accepted, "/execution_id")?).await?;
        assert_eq!(
            settled["result"]["outcome"]["verdict"], "passed",
            "{settled}"
        );

        agent.cancel().await?;
        server.shutdown().await?;
        Ok(())
    }
}
