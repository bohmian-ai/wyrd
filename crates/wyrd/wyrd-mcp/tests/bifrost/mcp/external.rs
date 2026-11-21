//! Tier-1 journey: a tenant registers an external MCP server and Wyrd reaches it.
//!
//! The remote server is a real `rmcp` Streamable HTTP server on its own
//! listener, independent of the Wyrd test server. The tenant declares the
//! checked-in `Mcp` Card through the public SDK; Wyrd's registered connection
//! then discovers and calls the remote tool, with no restart and no tool
//! definition copied into Wyrd.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, InitializeResult,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use serde_json::json;

use crate::connectivity::McpJourneyError;

/// The endpoint the checked-in Card names; a journey points it at its fixture.
const CHECKED_IN_URL: &str = "https://mlflow.internal.example/mcp";

/// The remote server's one tool, defined only here: Wyrd holds no copy.
const REMOTE_TOOL: &str = "search_runs";

/// A remote tool that never answers; only cancellation ends it.
const HANGING_TOOL: &str = "hang";

/// A controlled remote MCP server that counts the tool calls it serves.
#[derive(Clone, Default)]
pub(crate) struct RemoteMcp {
    /// Tool calls this server answered.
    calls: Arc<AtomicUsize>,
    /// Signalled each time a [`HANGING_TOOL`] call is released.
    released: Arc<tokio::sync::Notify>,
}

/// Signals its server when the hanging call that holds it ends.
struct Released(Arc<tokio::sync::Notify>);

impl Drop for Released {
    /// Record that the remote server let go of the call.
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Serve a plain HTTP endpoint that answers every request with `status` and,
/// when given, a `Location` header; return its URL and its request counter.
///
/// # Errors
///
/// Returns an error when the listener cannot be bound.
pub(crate) async fn counting_endpoint(
    status: axum::http::StatusCode,
    location: Option<String>,
) -> Result<(String, Arc<AtomicUsize>), McpJourneyError> {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let router = axum::Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let headers: Vec<_> = location
            .iter()
            .map(|target| (axum::http::header::LOCATION, target.clone()))
            .collect();
        std::future::ready((status, axum::response::AppendHeaders(headers)))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok((url, hits))
}

impl RemoteMcp {
    /// The input schema this server alone publishes for [`REMOTE_TOOL`].
    fn input_schema() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "experiment": { "type": "string" } },
            "required": ["experiment"],
        })
    }

    /// Tool calls this server answered.
    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Serve this server at `/mcp` on an ephemeral loopback port and return
    /// its endpoint URL. The listener lives until the test runtime ends.
    ///
    /// # Errors
    ///
    /// Returns an error when the listener cannot be bound.
    pub(crate) async fn serve(&self) -> Result<String, McpJourneyError> {
        let remote = self.clone();
        let service = StreamableHttpService::new(
            move || Ok(remote.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().nest_service("/mcp", service)).await
        });
        Ok(url)
    }
}

impl RemoteMcp {
    /// The catalog: the one remote tool with its schema.
    fn listing() -> ListToolsResult {
        let schema = Self::input_schema()
            .as_object()
            .cloned()
            .unwrap_or_default();
        ListToolsResult::with_all_items(vec![Tool::new(
            REMOTE_TOOL,
            "Search the runs of one experiment.",
            schema,
        )])
    }

    /// Answer [`REMOTE_TOOL`] with the experiment it was asked about.
    ///
    /// # Errors
    ///
    /// Returns invalid parameters for any other tool name.
    fn answer(&self, request: &CallToolRequestParams) -> Result<CallToolResponse, ErrorData> {
        if request.name != REMOTE_TOOL {
            return Err(ErrorData::invalid_params("unknown tool", None));
        }
        let served = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let experiment = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("experiment"))
            .cloned();
        Ok(CallToolResult::structured(json!({
            "experiment": experiment,
            "served_by": "remote-mlflow-fixture",
            "served": served,
        }))
        .into())
    }
}

impl ServerHandler for RemoteMcp {
    /// Advertise the tools capability.
    fn get_info(&self) -> ServerInfo {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
    }

    /// Publish [`Self::listing`].
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(Self::listing()))
    }

    /// Serve [`Self::answer`]; a [`HANGING_TOOL`] call first waits until the
    /// caller cancels it.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name == HANGING_TOOL {
            let _released = Released(Arc::clone(&self.released));
            context.ct.cancelled().await;
        }
        self.answer(&request)
    }
}

/// Write the checked-in `Mcp` Card into `dir` with its endpoint pointed at
/// `url`, and return the file to declare.
///
/// # Errors
///
/// Returns an error when the fixture cannot be read or the copy written.
pub(crate) fn card_at(dir: &Path, url: &str) -> Result<std::path::PathBuf, McpJourneyError> {
    let checked_in = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/cards/external_mcp/mlflow.yaml"
    ))?;
    assert!(
        checked_in.contains(CHECKED_IN_URL),
        "fixture names its endpoint"
    );
    let path = dir.join("mlflow.yaml");
    std::fs::write(&path, checked_in.replace(CHECKED_IN_URL, url))?;
    Ok(path)
}

/// The Postgres-backed half of the external registration journey.
mod pg_tests {
    use super::{CHECKED_IN_URL, HANGING_TOOL, REMOTE_TOOL, RemoteMcp, card_at, counting_endpoint};
    use crate::connectivity::{McpJourneyError, client, discover, structured, transport};

    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use secrecy::ExposeSecret as _;
    use serde_json::json;
    use wyrd_client::cards::{CardSelector, Cards};
    use wyrd_client::transport::credential::ResolvedCredential;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::registry::DeclarationOutcomeKind;
    use wyrd_testing::WyrdTestServer;

    /// A tenant declares the checked-in `Mcp` Card against a running server;
    /// the registered connection then discovers the remote server's own tool
    /// schema and a call returns the remote server's own result.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, declaration, or connection failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn a_runtime_registration_reaches_the_remote_server() -> Result<(), McpJourneyError> {
        let server = WyrdTestServer::start_bound().await?;
        let remote = RemoteMcp::default();
        let url = remote.serve().await?;
        let admin = server
            .bootstrap_service("external-mcp-admin", &["admin"])
            .await?;
        let key = admin.api_key().ok_or("administrator has a machine key")?;
        let credential = ResolvedCredential::ApiKey(key.expose_secret().to_owned().into());
        let cards = Cards::connect_with(&client(&server, credential)?).await?;
        let dir = tempfile::tempdir()?;

        let receipt = Box::pin(cards.declare_from_path(card_at(dir.path(), &url)?)).await?;

        assert_eq!(receipt.root.kind, CardKind::Mcp);
        assert_eq!(receipt.root.name.as_str(), "mlflow");
        assert_eq!(receipt.root.version.as_str(), "1.0.0");
        let external = &server.state().external_mcp;
        let tools = external
            .tools(server.data_tenant_id(), &receipt.root)
            .await?;
        assert_eq!(tools.len(), 1, "the catalog is exactly the remote server's");
        assert_eq!(tools[0].name, REMOTE_TOOL);
        assert_eq!(
            serde_json::Value::Object(tools[0].input_schema.as_ref().clone()),
            RemoteMcp::input_schema(),
            "the schema is the one only the remote server defines",
        );

        let arguments = json!({ "experiment": "churn" });
        let result = external
            .call(
                server.data_tenant_id(),
                &receipt.root,
                CallToolRequestParams::new(REMOTE_TOOL)
                    .with_arguments(arguments.as_object().cloned().unwrap_or_default()),
            )
            .await?;
        assert_eq!(
            result.structured_content,
            Some(json!({
                "experiment": "churn",
                "served_by": "remote-mlflow-fixture",
                "served": 1,
            })),
        );
        assert_eq!(remote.calls(), 1, "the remote server answered the call");
        Ok(())
    }

    /// A deployment registers the Card through `[[mcp.registrations]]`: after
    /// boot the registry holds the same exact Card a runtime declaration
    /// produces and the same connection owner reaches the server. Declaring
    /// the identical document again adds nothing, changed content at that
    /// identity conflicts, and a new version is declared normally. HTTP and
    /// MCP registry reads project the one document.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, declaration, or read failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn a_startup_registration_is_the_card_a_runtime_declaration_makes()
    -> Result<(), McpJourneyError> {
        let remote = RemoteMcp::default();
        let url = remote.serve().await?;
        let dir = tempfile::tempdir()?;
        let card = card_at(dir.path(), &url)?;
        let server = WyrdTestServer::builder()
            .with_mcp_registrations(vec![card.clone()])
            .start_bound()
            .await?;
        let admin = server
            .bootstrap_service("external-mcp-operator", &["admin"])
            .await?;
        let key = admin.api_key().ok_or("administrator has a machine key")?;
        let credential = ResolvedCredential::ApiKey(key.expose_secret().to_owned().into());
        let cards = Cards::connect_with(&client(&server, credential.clone())?).await?;
        let name = wyrd_spec::ids::CardName::new("mlflow")?;

        // Startup alone registered it: nothing has been declared at runtime.
        let registered = cards
            .get(CardSelector::named(CardKind::Mcp, name.clone()))
            .await?;
        assert_eq!(registered.metadata.name, name);
        assert_eq!(
            serde_json::to_value(&registered.spec)?,
            json!({
                "description": "Experiment tracking server reached over MCP.",
                "transport": "http",
                "url": url,
            }),
        );

        // The identical runtime declaration is that same Card, not a second.
        let again = Box::pin(cards.declare_from_path(&card)).await?;
        assert_eq!(again.outcomes.len(), 1);
        assert_eq!(
            again.outcomes[0].outcome,
            DeclarationOutcomeKind::IdempotentNoop,
            "a pinned identical document is a no-op",
        );
        assert_eq!(again.root.version.as_str(), "1.0.0");
        let tools = server
            .state()
            .external_mcp
            .tools(server.data_tenant_id(), &again.root)
            .await?;
        assert_eq!(tools[0].name, REMOTE_TOOL);

        // Changed content at the same identity conflicts.
        let authored = std::fs::read_to_string(&card)?;
        let changed = dir.path().join("changed.yaml");
        std::fs::write(
            &changed,
            authored.replace("Experiment tracking server", "Another server"),
        )?;
        let refused = Box::pin(cards.declare_from_path(&changed))
            .await
            .expect_err("changed content at a registered identity conflicts");
        assert_eq!(refused.code(), "WYRD_REGISTRY_409_SPEC_DRIFT");

        // A new version follows ordinary declaration.
        let next = dir.path().join("next.yaml");
        std::fs::write(&next, authored.replace("1.0.0", "1.1.0"))?;
        let declared = Box::pin(cards.declare_from_path(&next)).await?;
        assert_eq!(
            declared.outcomes[0].outcome,
            DeclarationOutcomeKind::Declared
        );
        assert_eq!(declared.root.version.as_str(), "1.1.0");
        let versions = cards
            .list(wyrd_spec::registry::ListCardsRequest {
                kind: Some(CardKind::Mcp),
                name: Some(name),
                version_range: None,
                status: None,
                filter: None,
                include_prerelease: false,
                limit: None,
                cursor: None,
            })
            .await?;
        assert_eq!(versions.items.len(), 2, "one Card per declared version");

        // The MCP registry read projects the same document as HTTP.
        let agent =
            ().serve_with_lifecycle(transport(&server, credential, None)?, discover())
                .await?;
        let read = structured(
            agent
                .call_tool(
                    CallToolRequestParams::new("cards.get").with_arguments(
                        json!({ "card_ref": {
                            "kind": "Mcp", "name": "mlflow", "version": "1.0.0",
                        } })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    ),
                )
                .await?,
        )?;
        assert_eq!(
            read["card"]["spec"],
            serde_json::to_value(&registered.spec)?
        );
        assert!(!url.contains(CHECKED_IN_URL));
        Ok(())
    }

    /// Two tenants register the same Card name against different servers, one
    /// at startup and one at runtime. Each reaches only its own server and a
    /// tenant without the registration reaches none. A transport redirect is
    /// not followed, and an abandoned call is cancelled at the remote server
    /// while the connection stays usable.
    ///
    /// # Errors
    ///
    /// Returns server startup, bootstrap, declaration, or connection failures.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the Postgres-backed Bifrost journey lane"]
    async fn registrations_stay_inside_their_tenant_and_destination() -> Result<(), McpJourneyError>
    {
        let (ours, theirs) = (RemoteMcp::default(), RemoteMcp::default());
        let (our_dir, their_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let our_card = card_at(our_dir.path(), &ours.serve().await?)?;
        let their_card = card_at(their_dir.path(), &theirs.serve().await?)?;
        let server = WyrdTestServer::builder()
            .with_mcp_registrations(vec![our_card.clone()])
            .start_bound()
            .await?;
        let external = &server.state().external_mcp;
        let search = || {
            CallToolRequestParams::new(REMOTE_TOOL).with_arguments(
                json!({ "experiment": "churn" })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let admin = server.bootstrap_service("our-operator", &["admin"]).await?;
        let key = admin.api_key().ok_or("administrator has a machine key")?;
        let our_cards = Cards::connect_with(&client(
            &server,
            ResolvedCredential::ApiKey(key.expose_secret().to_owned().into()),
        )?)
        .await?;
        let registration = Box::pin(our_cards.declare_from_path(&our_card)).await?.root;

        // Another tenant cannot use the startup registration at all.
        let other = server.seed_tenant("other-tenant").await?;
        let foreign = external
            .tools(other, &registration)
            .await
            .expect_err("a foreign registration does not resolve");
        assert!(
            matches!(foreign, WyrdError::RegistryCardNotFound { .. }),
            "{foreign:?}"
        );

        // Its own runtime registration of the same name reaches its own server.
        let their_admin = server
            .bootstrap_service_in_tenant(other, "their-operator", &["admin"])
            .await?;
        let their_key = their_admin
            .api_key()
            .ok_or("administrator has a machine key")?;
        let their_cards = Cards::connect_with(&client(
            &server,
            ResolvedCredential::ApiKey(their_key.expose_secret().to_owned().into()),
        )?)
        .await?;
        let their_registration = Box::pin(their_cards.declare_from_path(&their_card))
            .await?
            .root;
        external.call(other, &their_registration, search()).await?;
        assert_eq!((ours.calls(), theirs.calls()), (0, 1));
        external
            .call(server.data_tenant_id(), &registration, search())
            .await?;
        assert_eq!((ours.calls(), theirs.calls()), (1, 1));

        // A transport redirect is refused: its target never sees a request.
        let (target, target_hits) = counting_endpoint(axum::http::StatusCode::OK, None).await?;
        let (redirecting, redirect_hits) =
            counting_endpoint(axum::http::StatusCode::TEMPORARY_REDIRECT, Some(target)).await?;
        let redirect_dir = tempfile::tempdir()?;
        let redirect_card = card_at(redirect_dir.path(), &redirecting)?;
        std::fs::write(
            &redirect_card,
            std::fs::read_to_string(&redirect_card)?.replace("1.0.0", "2.0.0"),
        )?;
        let redirected = Box::pin(our_cards.declare_from_path(&redirect_card))
            .await?
            .root;
        let refused = external
            .tools(server.data_tenant_id(), &redirected)
            .await
            .expect_err("a redirecting endpoint is not a usable MCP server");
        assert!(
            matches!(refused, WyrdError::UpstreamFailure { .. }),
            "{refused:?}"
        );
        assert!(redirect_hits.load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Abandoning a call cancels it at the remote server and leaves the
        // connection usable.
        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            external.call(
                server.data_tenant_id(),
                &registration,
                CallToolRequestParams::new(HANGING_TOOL),
            ),
        )
        .await;
        assert!(abandoned.is_err(), "the hanging call never answers");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(10), ours.released.notified())
                .await
                .is_ok(),
            "the remote server was told to let the call go",
        );
        external
            .call(server.data_tenant_id(), &registration, search())
            .await?;
        assert_eq!(ours.calls(), 2);
        Ok(())
    }
}
