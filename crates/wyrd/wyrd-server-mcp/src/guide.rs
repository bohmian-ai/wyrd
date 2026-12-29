//! Static onboarding and investigation guidance, and the guided setup
//! prompt; all authorized evidence remains in the owning tools.

use rmcp::model::{
    CallToolResult, ErrorData, GetPromptRequestParams, GetPromptResult, Prompt, PromptMessage,
    Role, Tool,
};
use serde_json::{Map, Value, json};
use wyrd_spec::error::WyrdError;
use wyrd_spec::mcp::{
    GuideExample, GuideRequest, GuideResponse, GuideTopic, SETUP_PROMPT_NAME, setup_prompt,
};

use crate::structured;
use wyrd_server_http::mcp_schema::{parse_args, tool};

/// Wire name of authenticated, tenant-independent workflow guidance.
pub(super) const GUIDE: &str = "wyrd.guide";

/// Advertise one closed, typed read-only guide to every authenticated caller.
pub(super) fn descriptor() -> Tool {
    tool::<GuideRequest, GuideResponse>(
        GUIDE,
        "Guide Wyrd onboarding or an investigation",
        "Explain the start onboarding workflow, or the overview, cards, verification, or \
         bifrost_sql investigation workflows, with bounded tool examples. Contains no tenant data and grants no permissions. Replace example \
         placeholders with exact discovered identifiers; an example naming wyrd.read passes {operation, arguments}, and wyrd.describe_operation returns that operation's exact schema.",
        true,
    )
}

/// Describe the argument-free `setup` prompt, labelled with this release.
pub(super) fn prompt_descriptor() -> Prompt {
    Prompt::new(
        SETUP_PROMPT_NAME,
        Some(format!(
            "Wyrd {} guided setup: add Wyrd to the current project and confirm one stored verification. Instruction text only; it grants no permission and runs nothing.",
            env!("CARGO_PKG_VERSION")
        )),
        None,
    )
}

/// Return the release's setup prompt as one user message.
///
/// The text is the same [`setup_prompt`] projection `wyrd init` prints for
/// this release. Reading it executes no step and reads no tenant state.
///
/// # Errors
/// Returns invalid parameters for any other prompt name or for arguments,
/// which this prompt does not take.
pub(super) fn prompt(request: &GetPromptRequestParams) -> Result<GetPromptResult, ErrorData> {
    if request.name != SETUP_PROMPT_NAME {
        return Err(ErrorData::invalid_params(
            format!(
                "unknown prompt `{}`; the only prompt is `{SETUP_PROMPT_NAME}`",
                request.name
            ),
            None,
        ));
    }
    if request
        .arguments
        .as_ref()
        .is_some_and(|arguments| !arguments.is_empty())
    {
        return Err(ErrorData::invalid_params(
            format!("the `{SETUP_PROMPT_NAME}` prompt takes no arguments"),
            None,
        ));
    }
    Ok(GetPromptResult::new(vec![PromptMessage::new_text(
        Role::User,
        setup_prompt(env!("CARGO_PKG_VERSION")),
    )])
    .with_description(prompt_descriptor().description.unwrap_or_default()))
}

/// Decode a topic and return bounded static guidance without reading tenant state.
///
/// # Errors
/// Returns invalid-argument or response-serialization errors.
pub(super) fn invoke(arguments: Option<Map<String, Value>>) -> Result<CallToolResult, WyrdError> {
    let request: GuideRequest = parse_args(arguments, GUIDE)?;
    structured(&response(request.topic))
}

/// Build a tool example from a statically authored argument object.
///
/// # Panics
/// Panics if a source example passes a non-object argument value.
fn example(tool: &str, purpose: &str, arguments: Value) -> GuideExample {
    let Value::Object(arguments) = arguments else {
        panic!("guide examples are tool argument objects");
    };
    GuideExample {
        tool: tool.to_owned(),
        purpose: purpose.to_owned(),
        arguments,
    }
}

/// An example invoking on-demand read `operation` through `wyrd.read`.
fn read_example(operation: &str, purpose: &str, arguments: Value) -> GuideExample {
    example(
        super::discovery::READ,
        purpose,
        json!({ "operation": operation, "arguments": arguments }),
    )
}

/// A bounded SQL example uses Oracle's existing result ceilings.
fn sql_example(purpose: &str, sql: &str) -> GuideExample {
    example(
        "bifrost.query",
        purpose,
        json!({
            "sql": sql, "deadline_ms": 10000, "max_rows": 100, "max_bytes": 65536,
        }),
    )
}

/// Explain a closed workflow using exact tool and schema names.
///
/// `start` names CLI commands and SDK operations as text, because MCP neither
/// declares Cards, pulls bundles, uploads files, nor ingests application data;
/// its examples call only shipped read tools.
fn response(topic: GuideTopic) -> GuideResponse {
    let (steps, examples) = match topic {
        GuideTopic::Start => (
            vec![
                "Wyrd verifies an application you own in three steps: Declare its components and Verifiers with the wyrd CLI, Observe it with a Wyrd SDK inside the application, and Verify its behavior through the SDK or this MCP server. MCP teaches, reads Cards and evidence, and runs verification. It does not declare Cards, pull bundles, upload files, or ingest application telemetry or rows; use a shell for those.",
                "Read the docs before writing code. llms.txt is the page index and llms-full.txt the full text, including every embedded YAML and code example, both under the docs base /wyrd/ (published at https://docs.bohmian.ai/wyrd/; a locally served docs build uses the same paths). Follow get-started/setup/, then get-started/quickstart/, the simplest example, then get-started/what-can-i-build/ to choose the workflow for the problem: a policy document judged by an Agent that mounts an uploaded Artifact, agent evaluation, long-running workflows verified step by step and as a group, runtime verify or submit, observability, or scheduled drift. Then follow the build-and-verify Declare, Observe, and Verify pages it links. Stable error codes and remediation are listed at api/errors/.",
                "Setup: the person installs the wyrd CLI, supplies PostgreSQL, and runs wyrd init in a terminal or background job they own, waiting for readiness; wyrd init --format json prints one readiness line and keeps serving. The MCP prompt setup, and wyrd init --print-prompt, give the guided first-verification steps. Do not start, stop, or restart that server yourself. It saves the endpoint and an administrator credential that the CLI and SDKs resolve with no arguments. wyrd mcp install --host <host> --format json connects a host without writing a credential into its configuration; the host must reload or reconnect afterwards.",
                "Declare: map the application to one Service Card YAML file with components (an alias and a ref) for its Agent, Prompt, and Model Cards, tables with a JSON schema for each kind of custom row, and verified_by bindings to Verifier Cards. A gateway deployment and model string such as openai/gpt-4o is a route, not a Model Card; declare a Model Card only for model artifacts you own, through its existing artifact workflow, before referring to it. Run wyrd declare <dir> --check --format json, which validates the local files and never contacts the server, then wyrd declare <dir> --format json. Repeating an unchanged declaration is idempotent. The receipt's root is the Service's exact identity; declaring returns no secret and grants no authority.",
                "Read and pull: wyrd get --kind Service --name <name> --version <version>, or cards.get here, reads one Card envelope. wyrd pull --kind Service --uid <root_uid> --output-dir .wyrd-bundle, or the SDK's Cards.pull, writes the complete bundle the application loads. A --metadata-only bundle is inspectable but not runnable.",
                "Observe: install the Python SDK (uv add \"wyrd-ai[otel]\", plus agents or gateway for those integrations), the Rust wyrd-ai crate, or the TypeScript wyrd-ai package. Load the bundle with WyrdState.from_path, call configure (which installs telemetry in Python and TypeScript; Rust calls wyrd_ai::otel::start_telemetry) and start_bifrost, open state.run() for each unit of work, write rows with run.bifrost.write(row), which targets the Service's table when it declares exactly one (with several, bind one with state.use_table_by_name(<table>) or name it per call with run.bifrost.write_to(<table>, row)), matching the declared schema, use run.for_card(<alias>) for a component's view, and call state.shutdown() before exit to flush buffered rows and spans. Writing buffers rows; a row becomes queryable only after the server publishes it.",
                "Verify: run.observe.verify(<verifier>, <slot>=value) returns a judgment within the server deadline; a failed verdict is a result, not an error, and dispatches no Operator. run.observe.submit(...) queues the work and returns an execution; poll it from any process with verify.Execution.connect(execution_id).status() or verification.get_execution until it is completed, errored, or timed_out. Here, verification.execute and verification.enqueue take the same inline inputs and require verifier:run on the Verifier. A path on your machine is not server-readable; send file evidence from the SDK, such as verify.File. Drift Verifiers run only on their binding schedule.",
                "Done means server evidence, not your own output: read the Service and its Verifier bindings with cards.get, query your custom table and bifrost.traces.spans by run_id with bifrost.query, and read each judgment from bifrost.verification.executions, where result_id IS NOT NULL. Use the cards, verification, and bifrost_sql topics for those reads. Report refusals, empty results, and failed queries as they are.",
            ],
            vec![
                example(
                    "cards.list",
                    "Find the declared Service's exact versions",
                    json!({ "kind": "Service", "name": "<service_name>", "limit": 20 }),
                ),
                example(
                    "verification.get_execution",
                    "Poll a submitted verification to a terminal status",
                    json!({ "execution_id": "<execution_id>" }),
                ),
                example(
                    GUIDE,
                    "Learn evidence queries",
                    json!({ "topic": "bifrost_sql" }),
                ),
            ],
        ),
        GuideTopic::Overview => (
            vec![
                "tools/list advertises the direct tools wyrd.guide, cards.list, cards.get, bifrost.list_tables, bifrost.describe_table, bifrost.query, and verification.get_execution. Every other operation, such as execution details and history, publications, Experiments, principals, Operator and GitHub connections, and gateway administration, is found with wyrd.search_operations (query words, namespace, or effect), inspected with wyrd.describe_operation for its exact input_schema, and called with wyrd.read or, for a caller with a write scope, wyrd.write as {operation, arguments}. Discovery does not grant permission; a call can still be refused.",
                "For a Service name, start with cards.list. For a request or trace, discover and describe Bifrost tables. For a Verifier execution, read verification.get_execution. Choose the investigation path from the evidence.",
                "Use wyrd.guide topic start to declare, observe, and verify an application, and topics cards, verification, and bifrost_sql for those investigations. Search operations for principal credentials, Operator connections, and gateway administration.",
                "Cite exact Card UIDs and versions, result IDs, table names, and returned rows. State empty evidence, uncertainty, refusals, and failed queries explicitly.",
            ],
            vec![
                example(
                    GUIDE,
                    "Learn bounded SQL",
                    json!({ "topic": "bifrost_sql" }),
                ),
                example(
                    super::discovery::SEARCH,
                    "Find execution history operations",
                    json!({ "query": "execution invocations", "namespace": "verification" }),
                ),
                example(
                    super::discovery::DESCRIBE,
                    "Read one operation's exact argument schema",
                    json!({ "operation": "verification.get_execution_details" }),
                ),
            ],
        ),
        GuideTopic::Cards => (
            vec![
                "Call cards.list with kind/name or other advertised filters. Read metadata summaries, select an explicit version, and follow next_cursor unchanged to continue the same filtered list. There is no fuzzy search or implicit newest version.",
                "Call cards.get with the selected card_ref, including its version, or with kind and card_uid; pass exactly one form. It requires cards:read and returns the full Card.",
                "Use Service spec.components and declared tables to establish scope. card.relationships.outbound_refs holds the exact Cards a Card references, each in its edge's ref field; follow them with cards.lookup, which reads up to 1000 exact refs in one call, or cards.get by card_ref. A Card read never lists the Cards referencing it: cards.related with direction inbound pages them, 50 per page with next_cursor.",
                "A principal is an authenticated identity and a Card is a versioned component. Do not substitute principal IDs for Card UIDs. Missing and foreign-tenant Cards are indistinguishable; stop or narrow the question on refusal.",
            ],
            vec![
                example(
                    "cards.list",
                    "Find exact Service versions",
                    json!({ "kind": "Service", "name": "<service_name>", "limit": 20 }),
                ),
                example(
                    "cards.get",
                    "Read the selected version or relationship",
                    json!({ "card_ref": { "kind": "Service", "name": "<service_name>", "version": "1.0.0" } }),
                ),
            ],
        ),
        GuideTopic::Verification => (
            vec![
                "Only verification.get_execution is a direct tool; call the other verification operations named here through wyrd.read or wyrd.write as {operation, arguments}, after wyrd.describe_operation shows their exact arguments. Read the owner Card's status.verification.binding_ids and call verification.get_binding for the exact owner, subject, Verifier, readiness, and last_execution_id.",
                "Call verification.get_execution for execution status, its result, execution errors, and Operator dispatches. A failed judgment differs from an execution failure. Pending, errored, and timed-out executions do not establish a completed judgment. A just-enqueued execution may read as not found until the queue accepts it. Its result is the compact decision: the verdict and each requirement's outcome, reason, actual, citations, data, and detail. Call verification.get_execution_details only to read what a completed execution ran: each requirement's authored check and provenance, its steps, and its pinned evidence.",
                "Persisted judgment history lives in Bifrost SQL: query bifrost.verification.executions by result_id, or by exact subject_card_uid or workload_card_uid within a suitable time window. It holds one row per execution in its latest published status, so keep only judgments with result_id IS NOT NULL. The summary holds no payload: bifrost.verification.execution_history holds it by kind. Read requirement and step detail, including Drift feature scores, from output where kind = 'output' by matching result_id, and what the execution was given, or the window, group or pull request selected for it, from inputs where kind = 'input' by matching execution_id. The history shows only the kinds you are granted.",
                "subject_card_uid identifies the Card verified, workload_card_uid the owner Service, and verifier_card_uid the Verifier; sub_principal_id and act_principal_id record who the work was for and who performed it. Verification details follow table query permission. Gateway request/response payload columns additionally require gateway_payload:read. Empty evidence is not proof of a passing judgment.",
                "verification.execute and verification.enqueue require verifier:run on the Verifier and take the same inline inputs. verification.execute returns the judgment directly and dispatches no Operator. verification.enqueue accepts the work with 202 and an execution_id; poll verification.get_execution. File inputs are referenced by digest: verification.evidence returns an upload_id and plan for each file the tenant lacks; the SDK or HTTP client sends the bytes as the plan says and completes the upload with POST /v1/tenants/{tenantKey}/cards/upload/{upload_id}/complete; a local path is not server-readable. Drift Verifiers judge windows and run only on their binding schedule.",
                "A Repository's pull_request bindings queue one execution per binding when GitHub delivers an opened, reopened, ready_for_review, synchronize, or base-changing edited event for a ready pull request; drafts and other edits queue nothing. The execution's pull_request field pins the number, base and head ref and commit, and head repository; the generation every execution admitted together shares and the delivery_id or review request_key that admitted it are recorded on each execution's row of bifrost.github.pull_request_reviews. github_connection.review_pull_request asks for a fresh review at the current head under an idempotency_key: a new key admits and returns a new generation and supersedes the older one, a retried key returns the same generation. Every member keeps its pins in inputs of its kind = 'input' row of bifrost.verification.execution_history, with admission_at set to its generation's observation time; the current set is the latest generation, complete only when every member has a record. A newer head commit or base branch cancels unfinished work with error code pull_request_superseded, also after an empty policy; closing, draft conversion, and lost repository access cancel with pull_request_closed, pull_request_draft, and repository_access_lost. An errored execution right after admission means the declaring principal can no longer run the Verifier. Reading a pull request's execution, its results and its evidence needs executions:read on the Repository, its trusted parent; no grant on the Verifier is needed.",
                "A Verifier input declared deferred: true arrives later as published evidence. A pull request execution whose deferred input has not been published reads as status waiting with the input names in waiting; its independent work keeps running and it keeps its original deadline, timing out if the evidence never arrives. verification.publish_evidence supplies one input for a repository owner/name at one full commit SHA (tags.commit); every Verifier subscribed to that input on the repository, or already executing for that commit, receives it and its waiting executions resume. Publishing the same content again replays the receipt; different content is refused as an evidence conflict, and with no subscriber the call is refused as unmatched and nothing is kept.",
                "A Verifier step with action {kind: approval, message} waits for a person. The execution reads as status waiting and lists each reached occurrence in approvals with its approval_id, step_id, message and status pending; independent work keeps running, and the occurrence expires with the execution's original deadline (no actor). verification.decide_approval approves or rejects one pending occurrence with an optional reason and needs verifier:approve on the execution's Verifier and executions:read on its trusted parent, the Repository for pull request work; the receipt returns once the decision is durable and the same execution continues. The step's output is the receipt, so a requirement asserting steps.<id>.output.status equals approved passes only an approval; a rejection fails it as a verdict. The same decision and reason by the same person replays; anything else is refused as approval not pending.",
            ],
            vec![
                read_example(
                    "verification.get_binding",
                    "Read a discovered binding",
                    json!({ "binding_id": "<binding_id>" }),
                ),
                example(
                    "verification.get_execution",
                    "Read an execution's status and result",
                    json!({ "execution_id": "<execution_id>" }),
                ),
                read_example(
                    "verification.get_execution_details",
                    "Read what a completed execution ran",
                    json!({ "execution_id": "<execution_id>" }),
                ),
                sql_example(
                    "Find recent subject judgments",
                    "SELECT result_id, verifier_card_uid, verdict, subject_card_uid FROM bifrost.verification.executions WHERE subject_card_uid = '<subject_card_uid>' AND result_id IS NOT NULL AND ended_at >= TIMESTAMP '2026-01-01 00:00:00' AND ended_at < TIMESTAMP '2027-01-01 00:00:00' ORDER BY ended_at DESC LIMIT 20",
                ),
            ],
        ),
        GuideTopic::BifrostSql => (
            vec![
                "Call bifrost.list_tables, then bifrost.describe_table for every table used. Inspect field names and types, including correlation fields. Qualify table names exactly as namespace.name from discovery; do not guess a custom table's fields.",
                "Use a single DataFusion SELECT with explicit projections, suitable time bounds, and LIMIT. bifrost.query accepts sql and optional params (ordered scalar binds for $1..$n), deadline_ms, max_rows, max_bytes. Replace placeholders with discovered identifiers and adjust the example time windows.",
                "Inspect columns once, map positional rows to their column order, and inspect terminal. Treat isError or a failed terminal as failure; do not use incomplete rows as a complete answer. Result ceilings refuse oversized results rather than truncating them.",
                "Correlate telemetry using described trace_id/span_id and time columns. For verification, use exact subject/owner Card UIDs, then result_id to inspect judgment detail in the output rows of bifrost.verification.execution_history. Use only tables and payload columns the caller is authorized to read.",
                "The custom-table example assumes discovery describes id and value. A Service declares custom tables in bifrost.datasets; replace the qualified name and projection with the actual declared schema.",
            ],
            vec![
                example(
                    "bifrost.list_tables",
                    "Discover authorized table names",
                    json!({}),
                ),
                example(
                    "bifrost.describe_table",
                    "Read telemetry fields and types",
                    json!({ "namespace": "bifrost.traces", "name": "spans" }),
                ),
                read_example(
                    "bifrost.validate_predicate",
                    "Check a WHERE filter before using it",
                    json!({ "namespace": "bifrost.logs", "name": "records", "expression": "severity_number >= 17" }),
                ),
                sql_example(
                    "Correlate an error log to its trace span",
                    "SELECT l.severity_text, l.event_name, s.name, s.status_code FROM bifrost.logs.records l JOIN bifrost.traces.spans s ON l.trace_id = s.trace_id AND l.span_id = s.span_id WHERE s.trace_id = X'<trace_id>' AND s.start_time_unix_nano >= TIMESTAMP '2026-01-01T00:00:00Z' AND s.start_time_unix_nano < TIMESTAMP '2027-01-01T00:00:00Z' LIMIT 20",
                ),
                sql_example(
                    "Read a completed judgment",
                    "SELECT result_id, execution_id, status, verdict, subject_card_uid FROM bifrost.verification.executions WHERE result_id = '<result_id>' LIMIT 20",
                ),
                sql_example(
                    "Read a judgment's requirement and step detail",
                    "SELECT r.result_id, r.verdict, o.output FROM bifrost.verification.executions r JOIN bifrost.verification.execution_history o ON o.result_id = r.result_id WHERE r.result_id = '<result_id>' LIMIT 20",
                ),
                sql_example(
                    "Read a described custom table",
                    "SELECT id, value FROM <custom_table> WHERE id >= 1 ORDER BY id LIMIT 20",
                ),
            ],
        ),
    };
    GuideResponse {
        topic,
        steps: steps.into_iter().map(str::to_owned).collect(),
        examples,
    }
}
