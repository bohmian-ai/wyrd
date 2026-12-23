//! Experiment tracking over MCP, sharing canonical descriptors and argument
//! decoding owned by [`wyrd_server_registry`].

use rmcp::model::CallToolResult;
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_runtime::permission::{Action, Resource};
use wyrd_server_auth::Caller;
use wyrd_server_http::mcp_schema::parse_args;
use wyrd_server_registry::experiments::service::Tracking;
pub(crate) use wyrd_server_registry::mcp_tools::experiments::{
    GET_METRIC_HISTORY, GET_RUN, LIST_ARTIFACTS, RECORD, RESUME, RunArgs, SEARCH_RUNS, START,
    TOOLS, descriptors_unscoped, for_run, write_descriptors,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    EndRunRequest, MetricHistoryQuery, RecordRunRequest, RunArtifactsQuery, RunQuery,
    StartRunRequest,
};

use crate::{WyrdMcpHandler, structured};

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
        let tracking = Tracking::new(&self.state.registry, &caller);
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
