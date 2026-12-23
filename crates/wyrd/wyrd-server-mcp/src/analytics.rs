//! Saved analytics over MCP.

use rmcp::model::{CallToolResult, Tool};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_server_analytics::analytics::Analytics;
use wyrd_server_auth::Caller;
use wyrd_server_http::mcp_schema::{parse_args, tool};
use wyrd_spec::analytics::{
    AnalyticsAsset, AnalyticsAssetList, AnalyticsExecution, AssetAccessList, AssetReferenceList,
    AssetRevisionList, DashboardExecution, ExecuteAnalyticsRequest,
    ExecuteDashboardDefinitionRequest, ExecuteDashboardRequest, ListAnalyticsAssetsQuery,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::AnalyticsAssetId;

use crate::{WyrdMcpHandler, structured};

/// Tool listing saved analytics assets.
const LIST: &str = "analytics.list";
/// Tool reading one analytics asset.
const GET: &str = "analytics.get";
/// Tool listing an asset's revisions.
const REVISIONS: &str = "analytics.revisions";
/// Tool listing what references an asset.
const REFERENCES: &str = "analytics.references";
/// Tool reading an asset's access.
const ACCESS: &str = "analytics.access";
/// Tool executing a saved query.
const EXECUTE: &str = "analytics.execute";
/// Tool executing a saved dashboard.
const EXECUTE_DASHBOARD: &str = "analytics.execute_dashboard";
/// Tool executing an unsaved dashboard definition.
const EXECUTE_DASHBOARD_DEFINITION: &str = "analytics.execute_dashboard_definition";

/// Every analytics tool name, for dispatch.
pub(super) const TOOLS: [&str; 8] = [
    LIST,
    GET,
    REVISIONS,
    REFERENCES,
    ACCESS,
    EXECUTE,
    EXECUTE_DASHBOARD,
    EXECUTE_DASHBOARD_DEFINITION,
];

#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// Exact revision; the current one when absent.
    #[serde(default)]
    revision: Option<u32>,
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BodyArgs<T> {
    /// The HTTP request body.
    request: T,
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AssetBodyArgs<T> {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// The HTTP request body.
    request: T,
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PageArgs {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// The previous page's `next_cursor`; the first page when absent.
    #[serde(default)]
    after: Option<String>,
}

/// The read and execution tools every authenticated caller may be shown.
#[must_use]
pub(super) fn descriptors() -> Vec<Tool> {
    vec![
        tool::<ListAnalyticsAssetsQuery, AnalyticsAssetList>(
            LIST,
            "List saved analytics",
            "List the saved queries, charts and dashboards this caller may read, most recently \
             updated first, optionally by kind or associated Service family.",
            true,
        ),
        tool::<GetArgs, AnalyticsAsset>(
            GET,
            "Read a saved analytics asset",
            "Read one saved query, chart or dashboard at its current or an exact revision. An \
             asset the caller cannot read is reported as not found.",
            true,
        ),
        tool::<PageArgs, AssetRevisionList>(
            REVISIONS,
            "List an asset's revisions",
            "List one page of at most 50 of one asset's immutable revisions, newest first; pass \
             `next_cursor` as `after` for the next page.",
            true,
        ),
        tool::<PageArgs, AssetReferenceList>(
            REFERENCES,
            "List an asset's references",
            "List one page of at most 50 readable references to one asset from the current \
             revisions of charts and dashboards, by referencing asset id and pinned revision, \
             and how many references in unreadable assets are hidden across all pages; pass \
             `next_cursor` as `after` for the next page.",
            true,
        ),
        tool::<PageArgs, AssetAccessList>(
            ACCESS,
            "Show an asset's access",
            "Show one asset's maintainer, Service association and one page of explicit grants, \
             oldest first; pass `next_cursor` as `after` for the next page. Requires managing \
             the asset.",
            true,
        ),
        tool::<BodyArgs<ExecuteAnalyticsRequest>, AnalyticsExecution>(
            EXECUTE,
            "Run a query or chart",
            "Run one saved or draft query or chart with the caller's own data authority. A \
             refusal, schema mismatch or failure is the returned outcome, never someone else's \
             data.",
            true,
        ),
        tool::<AssetBodyArgs<ExecuteDashboardRequest>, DashboardExecution>(
            EXECUTE_DASHBOARD,
            "Run a dashboard",
            "Run one dashboard's visible panels with the caller's own data authority; each panel \
             carries its own outcome, so one refusal or failure never hides another panel.",
            true,
        ),
        tool::<BodyArgs<ExecuteDashboardDefinitionRequest>, DashboardExecution>(
            EXECUTE_DASHBOARD_DEFINITION,
            "Run a dashboard definition",
            "Run an unsaved dashboard definition's panels with the caller's own data authority, \
             storing nothing; each panel carries its own outcome.",
            true,
        ),
    ]
}

/// Decode tool arguments into their typed shape.
///
/// # Errors
/// Returns the invalid-parameters error when they do not match it.
fn args<T: DeserializeOwned>(
    arguments: Option<JsonMap<String, JsonValue>>,
    tool: &str,
) -> Result<T, WyrdError> {
    parse_args(Some(arguments.unwrap_or_default()), tool)
}

impl WyrdMcpHandler {
    /// Dispatch one analytics tool by wire name.
    pub(super) async fn mcp_analytics(
        &self,
        name: &str,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let analytics = Analytics::new(&self.state.analytics, &caller);
        match name {
            LIST => structured(&analytics.list(&args(arguments, name)?).await?),
            GET => {
                let GetArgs { id, revision } = args(arguments, name)?;
                structured(&analytics.get(id.as_uuid(), revision).await?)
            }
            REVISIONS => {
                let PageArgs { id, after } = args(arguments, name)?;
                structured(&analytics.revisions(id.as_uuid(), after.as_deref()).await?)
            }
            REFERENCES => {
                let PageArgs { id, after } = args(arguments, name)?;
                structured(&analytics.references(id.as_uuid(), after.as_deref()).await?)
            }
            ACCESS => {
                let PageArgs { id, after } = args(arguments, name)?;
                structured(
                    &analytics
                        .access_list(id.as_uuid(), after.as_deref())
                        .await?,
                )
            }
            EXECUTE => {
                let BodyArgs { request } = args(arguments, name)?;
                structured(&analytics.execute(request).await?)
            }
            EXECUTE_DASHBOARD => {
                let AssetBodyArgs { id, request } = args(arguments, name)?;
                structured(&analytics.execute_dashboard(id.as_uuid(), request).await?)
            }
            _ => {
                let BodyArgs { request } = args(arguments, EXECUTE_DASHBOARD_DEFINITION)?;
                structured(&analytics.execute_dashboard_definition(request).await?)
            }
        }
    }
}
