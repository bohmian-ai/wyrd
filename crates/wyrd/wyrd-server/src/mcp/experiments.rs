//! Experiment tracking over MCP.
//!
//! Typed projections of the same operations HTTP serves: the read tools get
//! a Run, search Runs, page one metric's history and list a Run's named
//! outputs; the write tools start, resume, record on and end a Run.
//! Authorization, audit, tenancy, retry identity and error mapping stay with
//! [`Tracking`], so this module only parses arguments and projects answers.

use rmcp::model::{CallToolResult, Tool};
use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_runtime::permission::{Action, Resource};
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    EndRunRequest, MetricHistoryQuery, MetricPoint, Page, RecordRunRequest, RecordRunResponse,
    ResumedRun, RunArtifact, RunArtifactsQuery, RunQuery, RunRecord, RunSummary, StartRunRequest,
};
use wyrd_spec::vala::ids::RunId;

use super::principals::{parse_args, tool};
use super::{WyrdMcpHandler, structured};
use crate::components::auth::Caller;
use crate::components::experiments::service::Tracking;

/// Wire name of the Run read.
pub(super) const GET_RUN: &str = "experiments.get_run";

/// Wire name of the Run search.
pub(super) const SEARCH_RUNS: &str = "experiments.search_runs";

/// Wire name of the metric history read.
pub(super) const GET_METRIC_HISTORY: &str = "experiments.get_metric_history";

/// Wire name of the named output listing.
pub(super) const LIST_ARTIFACTS: &str = "experiments.list_artifacts";

/// Wire name of the Run start.
pub(super) const START: &str = "experiments.start";

/// Wire name of the Run resume.
pub(super) const RESUME: &str = "experiments.resume";

/// Wire name of the recording batch.
pub(super) const RECORD: &str = "experiments.record";

/// Wire name of the Run end.
pub(super) const END: &str = "experiments.end";

/// Every tracking tool, read and write.
pub(super) const TOOLS: [&str; 8] = [
    GET_RUN,
    SEARCH_RUNS,
    GET_METRIC_HISTORY,
    LIST_ARTIFACTS,
    START,
    RESUME,
    RECORD,
    END,
];

/// Arguments naming one Run.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    /// Run id returned by `experiments.start` or `experiments.search_runs`.
    run_id: RunId,
}

/// Arguments of a tool about one Run: the HTTP path's Run and the HTTP body
/// or query beside it.
///
/// Only the advertised shape: [`for_run`] decodes the arguments so the body
/// keeps refusing members it does not know.
#[derive(JsonSchema)]
struct ForRun<T> {
    /// Run id returned by `experiments.start` or `experiments.search_runs`.
    #[expect(dead_code, reason = "the field shapes the advertised schema")]
    run_id: RunId,
    /// The operation's own members.
    #[serde(flatten)]
    #[expect(dead_code, reason = "the field shapes the advertised schema")]
    body: T,
}

/// Arguments of `experiments.get_metric_history`: the HTTP path and query.
#[derive(JsonSchema)]
struct MetricHistoryArgs {
    /// Metric name, as recorded.
    #[expect(dead_code, reason = "the field shapes the advertised schema")]
    name: String,
    /// The Run and the page.
    #[serde(flatten)]
    #[expect(dead_code, reason = "the field shapes the advertised schema")]
    page: ForRun<MetricHistoryQuery>,
}

/// Split `tool`'s arguments into the Run they name and the operation's own
/// members, decoded exactly as the HTTP body or query.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when `run_id` is absent or malformed or
/// the remaining members are not a valid `T`.
fn for_run<T: DeserializeOwned>(
    arguments: Option<JsonMap<String, JsonValue>>,
    tool: &str,
) -> Result<(RunId, T), WyrdError> {
    let mut arguments = arguments.unwrap_or_default();
    let run: RunArgs = parse_args(
        arguments
            .remove("run_id")
            .map(|run_id| JsonMap::from_iter([("run_id".to_owned(), run_id)])),
        tool,
    )?;
    Ok((run.run_id, parse_args(Some(arguments), tool)?))
}

/// The read tools every authenticated caller may be shown.
#[must_use]
pub(super) fn descriptors_unscoped() -> Vec<Tool> {
    vec![
        tool::<RunArgs, RunRecord>(
            GET_RUN,
            "Read an Experiment Run",
            "Read one Run: its exact Experiment, status, labels, parameters, the latest point \
             of each metric series, producing source and associated Cards. recording is \
             complete only once a finished Run's whole history is readable; pending means \
             values may still arrive, so poll again. A Run becomes readable shortly after its \
             start is accepted; until then the read answers 404 run not found, so retry. \
             Reading never starts or resumes a Run. Requires cards:read.",
            true,
        ),
        tool::<RunQuery, Page<RunSummary>>(
            SEARCH_RUNS,
            "Search Experiment Runs",
            "Find Runs where every given filter holds: experiment (a name or exact reference), \
             statuses, labels and parameters by equality, metrics by comparison (eq, ne, lt, \
             le, gt, ge) of each series' latest value, optionally for an exact Model or Data \
             context, associated cards with optional role and context, source repository and \
             commit, and parent_run_id. A Run without a metric satisfies no comparison on it. \
             The latest finished Run comes first unless sort orders by started_at, ended_at \
             or a metric with a direction; missing values sort last. For the latest finished \
             result pass statuses [finished] and include_pending false. Pass next_cursor back \
             as cursor with the same query to continue; limit defaults to 50, at most 200. \
             Requires cards:read.",
            true,
        ),
        tool::<MetricHistoryArgs, Page<MetricPoint>>(
            GET_METRIC_HISTORY,
            "Read a Run's metric history",
            "Page every recorded sample of one metric of a Run in the order it was accepted, \
             each with its value, step, observation time and exact Model and Data context. \
             Narrow to one context with model or data as Kind/name@version. Pass next_cursor \
             back as cursor to continue; limit defaults to 50, at most 200. Requires \
             cards:read.",
            true,
        ),
        tool::<ForRun<RunArtifactsQuery>, Page<RunArtifact>>(
            LIST_ARTIFACTS,
            "List a Run's outputs",
            "Page the Cards a Run recorded as outputs under logical paths, the current \
             selection of each path first; path narrows to a prefix and history also lists \
             earlier selections. Each item names the exact Card to read with cards.get; no \
             bytes are returned. Requires cards:read.",
            true,
        ),
    ]
}

/// The write tools shown only to a caller who may write Cards.
///
/// A planning convenience, not the boundary: [`Tracking`] authorizes and
/// audits each operation when the tool is named directly.
#[must_use]
pub(super) fn write_descriptors() -> Vec<Tool> {
    vec![
        tool::<StartRunRequest, RunSummary>(
            START,
            "Start an Experiment Run",
            "Start one fresh Run in an Experiment named by experiment: a name selects the \
             latest active version and declares a minimal Experiment when none exists; an \
             exact reference is used as given. idempotency_key is a UUID you choose: \
             repeating the call with the same key and content returns the same Run, and the \
             same key with other content is refused (409 request conflict). Requires \
             cards:write.",
            false,
        ),
        tool::<RunArgs, ResumedRun>(
            RESUME,
            "Resume an unfinished Run",
            "Continue recording on a Run that has not ended, keeping its metadata, parameters \
             and outputs. Returns the Run with contexts: the Model and Data Cards it has \
             associated, which are the only contexts a later metric may name. Only one writer \
             records on a Run at a time; an ended Run is refused (409 run closed). Requires \
             cards:write.",
            false,
        ),
        tool::<ForRun<RecordRunRequest>, RecordRunResponse>(
            RECORD,
            "Record on a running Run",
            "Record one batch on a running Run: metrics (each with its observation timestamp), \
             parameters (each value typed, as {type: int, value: 8}), labels, a description \
             change and Card associations, accepted as a whole or not at all. A parameter \
             keeps its first value (409 parameter conflict otherwise), and a metric's model or \
             data context must already be associated with the Run. idempotency_key is a UUID \
             you choose per batch: repeating the same batch records nothing twice, and the \
             same key with other content is refused (409 request conflict). Accepted records \
             are durable and become readable shortly after. Requires cards:write.",
            false,
        ),
        tool::<ForRun<EndRunRequest>, RunSummary>(
            END,
            "End a Run",
            "End a running Run as finished, failed or killed. Ending again with the status the \
             Run has returns the ended Run; another status is refused (409 status conflict), \
             and any later record or resume is refused (409 run closed). Requires \
             cards:write.",
            false,
        ),
    ]
}

/// Whether this caller's token carries any `cards:write` grant.
///
/// Coarse admission only: [`Tracking`] still authorizes each call.
pub(super) fn may_record(caller: &Caller) -> bool {
    caller
        .principal
        .effective_permissions
        .covers_operation(&Resource::Cards, &Action::Write)
}

impl WyrdMcpHandler {
    /// Run the tracking tool `name`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for malformed arguments and every
    /// error of the named [`Tracking`] operation.
    pub(super) async fn mcp_experiments(
        &self,
        name: &str,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let tracking = Tracking::new(&self.state, &caller);
        match name {
            GET_RUN => {
                let args: RunArgs = parse_args(arguments, name)?;
                structured(&tracking.get(&args.run_id).await?)
            }
            SEARCH_RUNS => {
                let query: RunQuery = parse_args(Some(arguments.unwrap_or_default()), name)?;
                structured(&tracking.search(&query).await?)
            }
            GET_METRIC_HISTORY => {
                let mut arguments = arguments.unwrap_or_default();
                let Some(JsonValue::String(metric)) = arguments.remove("name") else {
                    return Err(WyrdError::Validation {
                        message: format!("{name} requires the metric name"),
                        details: serde_json::json!({ "tool": name }),
                    });
                };
                let (run_id, query): (_, MetricHistoryQuery) = for_run(Some(arguments), name)?;
                structured(&tracking.metric_history(&run_id, &metric, &query).await?)
            }
            LIST_ARTIFACTS => {
                let (run_id, query): (_, RunArtifactsQuery) = for_run(arguments, name)?;
                structured(&tracking.artifacts(&run_id, &query).await?)
            }
            START => {
                let request: StartRunRequest = parse_args(arguments, name)?;
                structured(&tracking.start(&request).await?)
            }
            RESUME => {
                let args: RunArgs = parse_args(arguments, name)?;
                structured(&tracking.resume(&args.run_id).await?)
            }
            RECORD => {
                let (run_id, request): (_, RecordRunRequest) = for_run(arguments, name)?;
                structured(&tracking.record(&run_id, &request).await?)
            }
            _ => {
                let (run_id, request): (_, EndRunRequest) = for_run(arguments, name)?;
                structured(&tracking.end(&run_id, &request).await?)
            }
        }
    }
}
