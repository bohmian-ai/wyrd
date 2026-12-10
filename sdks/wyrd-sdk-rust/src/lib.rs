//! First-class Rust Wyrd SDK.
//!
//! A thin projection of `wyrd-client`, the sole shared client implementation:
//! client configuration, [`cards::Cards`], [`auth::Principals`],
//! [`platform::Platform`], [`state::WyrdState`],
//! [`operator_connections::OperatorConnections`], [`github::GithubConnection`],
//! and [`Bifrost`], plus the
//! [`WyrdError`] every capability returns. This
//! package adds no transport, validation, registry, storage, or lifecycle
//! behavior of its own, and never enables an owner crate's `python` feature.
//!
//! The projection is enumerated rather than a blanket re-export for one
//! reason: `wyrd_client::gateway_credential` mutates provider credentials —
//! submission, rotation, revocation, and deletion — and only the CLI and the
//! scoped MCP tool may do that. Submission can carry a managed secret
//! outright; revocation and deletion name a credential without saying which
//! source backs it, so neither can be offered here without also offering
//! `ManagedSecret` mutation. Leaving that module off the list below is the whole
//! enforcement: [`Gateway`] has no mutation method to call, so a caller here
//! reads redacted credentials, administers deployments and policies, and
//! invokes the gateway. `check:deps` fails if the module is added
//! back. Add a module to this list only after deciding it belongs on a public
//! SDK. Provider credential writes and Card-scoped key issuance are reachable
//! only as CLI commands. Their in-process form, `cli`, is a test surface
//! behind the `testing` feature and is absent from production builds.
//!
//! The list also holds the projection to the surface every SDK shares
//! (REQ-210): the `wyrd_client::auth` and `storage` modules are left off
//! (this package's [`auth`] is the principal handle,
//! `wyrd_client::principals`): the authentication middleware and the
//! artifact-transfer client are mechanics behind [`WyrdClient`] and
//! [`cards::Cards`]. [`transport`]
//! carries only the endpoint and credential types [`config::ClientConfig`]
//! names. Raw requests, writer internals, and
//! bundle introspection on the re-exported types exist only under
//! `wyrd-client`'s `internal` feature, which this package never enables
//! (`check:deps` fails if it does).
//!
//! Every server-facing handle opens with `connect()`, which resolves the
//! ambient client, or `connect_with(&client)`, which uses the given one; no
//! other construction form is public, and the principal handle lives in
//! [`auth`], not a `principals` module:
//!
//! ```compile_fail
//! use wyrd_ai::principals::Principals;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::Bifrost::from_env;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::Bifrost::connect_with_table;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::Bifrost::connect_with_config;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::bifrost::blocking::Bifrost::from_env;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::bifrost::blocking::Bifrost::connect_with_table;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::bifrost::blocking::Bifrost::connect_with_config;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::cards::Cards::from_env;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::cards::Cards::with_client;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::Gateway::from_env;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::Gateway::with_client;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::auth::Principals::from_env;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::auth::Principals::with_client;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::OperatorConnections::from_env;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::OperatorConnections::with_client;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::Platform::with_client;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::state::WyrdState::from_path_with_client;
//! ```
//!
//! A state is a metadata view: it lists no artifact files.
//!
//! ```compile_fail
//! let _ = wyrd_ai::state::WyrdState::artifacts;
//! ```
//!
//! ```compile_fail
//! let _: Option<wyrd_ai::state::HydratedArtifact> = None;
//! ```
//!
//! ```compile_fail
//! let _ = wyrd_ai::bifrost::TableConfig::describe_from_env;
//! ```

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

pub use wyrd_client::{
    Analytics, Bifrost, Experiments, Gateway, GithubConnection, GlobalConfig, OperatorConnections,
    Platform, Principals, QueueConfig, Rum, Usage, WyrdClient, analytics, bifrost, cards, client,
    config, environment, error, experiments, gateway_admin, github, global_config, observe,
    operator_connections, platform, rum, state, usage, verify,
};

/// Tenant principal administration: the [`auth::Principals`] handle and its
/// wire types.
pub use wyrd_client::principals as auth;

/// Endpoint and credential types the client configuration names.
///
/// Only the types a parity signature uses: [`config::ClientConfig`]'s `grpc`
/// and `http` fields and its `resolve_credential` result. The transports
/// themselves are mechanics behind [`WyrdClient`] and are not projected.
pub mod transport {
    pub use wyrd_client::transport::{GrpcConfig, HttpConfig, ResolvedCredential};
}

/// Stock OpenTelemetry OTLP exporters that authenticate every export with
/// the client's current token.
#[cfg(feature = "otel")]
pub mod otel;

/// In-process `wyrd` CLI commands: a test surface behind the `testing`
/// feature.
///
/// Each function runs the same command implementation as the `wyrd`
/// executable, takes the command's options as typed arguments, returns the
/// value the command prints with `--format json`, and returns a
/// [`WyrdError`] instead of an exit code. A networked
/// command takes an optional [`WyrdClient`] and runs as
/// its principal; omitted, it resolves the server and credential from the
/// ambient chain exactly as the executable does.
#[cfg(feature = "testing")]
pub mod cli {
    pub use wyrd_cli::commands::*;
}

/// The stable, catalogued error every SDK capability returns.
pub use wyrd_spec::error::WyrdError;

/// The JSON crate whose `Value` verification inputs and Observations carry,
/// re-exported so callers build them with `wyrd_ai::serde_json::json!`
/// without a direct dependency.
pub use serde_json;

/// A registered Card envelope, as [`cards::Cards::get`] returns it, and its
/// typed spec.
pub use wyrd_spec::envelope::{Card, Spec};

/// Where an Agent's model calls go, as declared on every Agent Card.
pub use wyrd_spec::ExecutionRoute;

/// A catalog of tools an Agent Card selects through `tool_sources`: Wyrd's
/// own tools, or the tools of a registered Mcp Card. Selecting grants no
/// permission.
pub use wyrd_spec::ToolSource;

/// The identity a [`ToolCallRecord`] names its tool by: a built-in by its
/// wire name, or an external tool by its exact `Mcp` Card UID and upstream
/// name. A `tool:invoke` grant is scoped to the same identity.
pub use wyrd_spec::card::agent::{BuiltinTool, ExternalTool, ToolId};

/// Durable Agent run configuration and context-overflow policy, plus the
/// default context budget (`300_000` tokens), overflow mode (`compact`), and
/// compaction trigger (`90%`).
pub use wyrd_spec::{
    AgentRunConfigSpec, ContextOverflow, DEFAULT_COMPACT_AT_PERCENT, DEFAULT_CONTEXT_OVERFLOW,
    DEFAULT_MAX_CONTEXT_TOKENS,
};

/// The compact result `observe().verify` and `Execution::wait` return: the
/// decided verdict and one judgment per requirement. `Execution::details`
/// returns [`VerificationDetails`]: the same judgments with each exact
/// authored check and provenance, every step, and the pinned evidence.
pub use wyrd_spec::verification::VerificationVerdict;
pub use wyrd_spec::verification::execution::{
    CallProvenance, Citation, Locator, OutcomeDetails, RequirementDetail, RequirementDetails,
    RequirementOutcome, RequirementResult, StepResult, StepStatus, ToolCallRecord, ToolRecipient,
    VerificationDetails, VerificationOutcome, VerificationResult,
};

/// Where `VerificationDetails::review` finds a code review report and how
/// each finding's anchors resolve against retained source.
pub use wyrd_spec::verification::report::{
    AnchorInspection, AnchorRole, AnchorSource, CommentPlacement, FindingInspection, ReportSource,
    ReviewInspection,
};

/// The identity of one queued Verifier execution, as `submit` returns it and
/// `Execution::connect` takes it.
pub use wyrd_spec::ids::ExecutionId;

/// The caller group `observe().group_id` attaches to verify and submit
/// executions, which a `group_end` binding judges together.
pub use wyrd_spec::ids::GroupId;

/// The document or image format a media input slot accepts, declared on a
/// `File` with `with_format` when its path or bytes do not imply it.
pub use skald_spec::MediaFormat;

/// The session an emitted observation belongs to.
pub use wyrd_spec::vala::ids::SessionId;

/// The trace a [`Bifrost::trace_timeline`] read names.
pub use wyrd_spec::vala::ids::TraceId;

/// One canonical span a [`Bifrost::trace_timeline`] read returns.
pub use wyrd_spec::vala::trace::SpanRecord;

/// The outcome the terminal frame of a [`bifrost::QueryResultStream`]
/// reports.
pub use wyrd_spec::vala::api::QueryTerminalOutcome;

/// SDK root re-export shape.
#[cfg(test)]
mod tests {
    use super::bifrost::{CompactionTypeWire, TableConfig};

    /// The SDK root names every composed client capability from `wyrd-client`
    /// and the error they return.
    #[test]
    fn sdk_root_exposes_the_supported_surface() {
        let _ = super::Bifrost::connect;
        let _ = super::Bifrost::connect_with;
        let _ = super::bifrost::blocking::Bifrost::connect;
        let _ = super::bifrost::blocking::Bifrost::connect_with;
        let _ = super::Bifrost::list_tables;
        let _ = super::bifrost::blocking::Bifrost::list_tables;
        let _ = super::bifrost::BifrostOptions::default;
        let _ = super::cards::Cards::connect;
        let _ = super::cards::Cards::connect_with;
        let _ = super::Experiments::connect;
        let _ = super::Experiments::connect_with;
        let _ = super::WyrdClient::experiments;
        let _ = super::experiments::StartRun::exact;
        let _ = super::auth::Principals::connect;
        let _ = super::auth::Principals::connect_with;
        let _ = super::analytics::Analytics::connect;
        let _ = super::analytics::Analytics::connect_with;
        let _ = super::operator_connections::OperatorConnections::connect;
        let _ = super::operator_connections::OperatorConnections::connect_with;
        let _ = super::github::GithubConnection::connect;
        let _ = super::github::GithubConnection::connect_with;
        let _ = super::platform::Platform::connect;
        let _ = super::platform::Platform::connect_with;
        let _ = super::Gateway::connect;
        let _ = super::Gateway::connect_with;
        let _ = |path: &std::path::Path| super::state::WyrdState::from_path(path);
        let _ =
            |path: &std::path::Path, client| super::state::WyrdState::from_path_with(path, client);
        let _ = |path: &'static std::path::Path| super::state::WyrdState::declare(path);
        let _ = |path: &'static std::path::Path, options| {
            super::state::WyrdState::declare_with(path, options)
        };
        let _ = super::state::DeclareOptions::default;
        let _ = |fqn: &'static str| TableConfig::describe(fqn);
        let _ = |client: &'static super::WyrdClient, fqn: &'static str| {
            TableConfig::describe_with(client, fqn)
        };
        let _ = super::WyrdClient::with_config;
        let _ = super::verify::Execution::connect;
        let _ = super::verify::Execution::connect_with;
        let _ = super::verify::Evidence::connect;
        let _ = super::verify::Evidence::connect_with;
        let _ =
            |bytes: Vec<u8>| super::verify::File::bytes(bytes).with_format(super::MediaFormat::Pdf);
        let _ = super::WyrdError::code;
    }

    /// A Rust SDK user selects an external catalog and reads the call it
    /// produced through `wyrd_ai` alone: the record names the exact `Mcp`
    /// Card UID and upstream tool, and a built-in stays its wire name.
    ///
    /// # Panics
    ///
    /// Panics when a record does not decode or names another identity.
    #[test]
    fn sdk_root_names_tool_sources_and_external_tool_identity() {
        use super::{BuiltinTool, ExternalTool, ToolCallRecord, ToolId, ToolSource};

        let source: ToolSource = serde_json::from_value(serde_json::json!({
            "kind": "mcp", "name": "mlflow", "version": "1.0.0", "only": ["search_runs"],
        }))
        .expect("an mcp source decodes");
        assert!(matches!(source, ToolSource::Mcp { .. }));

        let uid = "01890a5d-ac96-774b-bcce-b302099a8057";
        let record = |tool: serde_json::Value| -> ToolCallRecord {
            serde_json::from_value(serde_json::json!({
                "tool": tool, "arguments": {}, "duration_ms": 1, "returned_bytes": 0,
            }))
            .expect("a tool-call record decodes")
        };
        match record(serde_json::json!({ "mcp_card_uid": uid, "tool": "search_runs" })).tool {
            ToolId::External(ExternalTool { mcp_card_uid, tool }) => {
                assert_eq!(
                    (mcp_card_uid.to_string().as_str(), tool.as_str()),
                    (uid, "search_runs")
                );
            }
            ToolId::Builtin(tool) => panic!("an external call is not built-in {tool:?}"),
        }
        assert_eq!(
            record(serde_json::json!("cards.get")).tool,
            ToolId::Builtin(BuiltinTool::CardsGet)
        );
    }

    /// A Rust SDK user names every compaction type and declares it on a
    /// table config through `wyrd_ai::bifrost` alone, with no direct
    /// `wyrd-spec` dependency.
    ///
    /// # Panics
    ///
    /// Panics when the one-column JSON schema is rejected or a config does not
    /// report the compaction type it was given.
    #[test]
    fn sdk_bifrost_names_the_compaction_type() {
        for kind in [
            CompactionTypeWire::Auto,
            CompactionTypeWire::Full,
            CompactionTypeWire::SmallFiles,
            CompactionTypeWire::FilesWithDelete,
        ] {
            let config = TableConfig::from_json_schema(
                "bifrost.datasets.events",
                &serde_json::json!({
                    "type": "object",
                    "properties": {"id": {"type": "string"}},
                    "required": ["id"]
                }),
            )
            .expect("a one-column JSON schema is a valid table config")
            .with_compaction_type(kind);
            assert_eq!(config.compaction_type(), Some(kind));
        }
    }

    /// A Rust SDK user authors default and overridden Agent context budgets
    /// through `wyrd_ai` alone and sees invalid settings rejected.
    ///
    /// # Panics
    ///
    /// Panics when defaults, round-trip spec values, or invalid rejections
    /// disagree with the Agent context-budget contract.
    #[test]
    fn sdk_root_exposes_agent_context_budget_config_and_validation() {
        use super::verify::{Agent, OpenAiChatOptions, openai_chat};
        use super::{
            AgentRunConfigSpec, ContextOverflow, DEFAULT_COMPACT_AT_PERCENT,
            DEFAULT_CONTEXT_OVERFLOW, DEFAULT_MAX_CONTEXT_TOKENS, ExecutionRoute,
        };

        assert_eq!(DEFAULT_MAX_CONTEXT_TOKENS, 300_000);
        assert_eq!(DEFAULT_CONTEXT_OVERFLOW, ContextOverflow::Compact);
        assert_eq!(DEFAULT_COMPACT_AT_PERCENT, 90);

        let prompt = openai_chat(
            "gpt-4o-mini",
            OpenAiChatOptions {
                messages: vec!["Review {{item}}".to_owned()],
                ..Default::default()
            },
        )
        .expect("static prompt is valid");

        let default_agent = Agent::new("default-ctx", Some("1.0.0"))
            .prompt(prompt.clone())
            .execution_route(ExecutionRoute::Native {});
        assert!(default_agent.spec().get("run_config").is_none());
        default_agent.validate().expect("default agent validates");

        let override_config = AgentRunConfigSpec {
            max_context_tokens: Some(64_000),
            context_overflow: Some(ContextOverflow::Stop),
            compact_at_percent: Some(80),
            ..Default::default()
        };
        override_config.validate().expect("valid override passes");

        let overridden = Agent::new("stop-ctx", Some("1.0.0"))
            .prompt(prompt.clone())
            .execution_route(ExecutionRoute::Native {})
            .run_config(override_config);
        assert_eq!(
            overridden.spec()["run_config"],
            serde_json::json!({
                "max_context_tokens": 64_000,
                "context_overflow": "stop",
                "compact_at_percent": 80,
            })
        );
        overridden.validate().expect("overridden agent validates");

        for invalid in [
            AgentRunConfigSpec {
                max_context_tokens: Some(0),
                ..Default::default()
            },
            AgentRunConfigSpec {
                compact_at_percent: Some(0),
                ..Default::default()
            },
            AgentRunConfigSpec {
                compact_at_percent: Some(101),
                ..Default::default()
            },
        ] {
            assert!(invalid.validate().is_err());
            let broken = Agent::new("invalid-ctx", Some("1.0.0"))
                .prompt(prompt.clone())
                .execution_route(ExecutionRoute::Native {})
                .run_config(invalid);
            assert!(broken.validate().is_err());
        }
    }
}
