//! Saved analytics over MCP.
//!
//! Typed projections of the same [`Analytics`] operations HTTP serves. Reads
//! and executions are advertised to every caller and authorized per asset;
//! saves and sharing appear only to a caller holding `bifrost_query:read`,
//! which every save requires, and the operation authorizes and audits again
//! when one is named directly.

use rmcp::model::{CallToolResult, Tool};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_runtime::Permission;
use wyrd_spec::analytics::{
    AnalyticsAsset, AnalyticsAssetList, AnalyticsAssetSummary, AnalyticsExecution, AssetAccessList,
    AssetReferenceList, AssetRevisionList, CopyAnalyticsAssetRequest, CreateAnalyticsAssetRequest,
    DashboardExecution, ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest,
    ExecuteDashboardRequest, GrantAssetAccessRequest, ListAnalyticsAssetsQuery,
    SetMaintainerRequest, UpdateAnalyticsAssetRequest,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{AnalyticsAssetId, RoleBindingId};

use super::principals::{parse_args, tool};
use super::{WyrdMcpHandler, structured};
use crate::components::analytics::Analytics;
use crate::components::auth::Caller;

/// Wire name of the asset listing.
const LIST: &str = "analytics.list";
/// Wire name of the asset read.
const GET: &str = "analytics.get";
/// Wire name of the revision listing.
const REVISIONS: &str = "analytics.revisions";
/// Wire name of the reference listing.
const REFERENCES: &str = "analytics.references";
/// Wire name of the access listing.
const ACCESS: &str = "analytics.access";
/// Wire name of one query or chart execution.
const EXECUTE: &str = "analytics.execute";
/// Wire name of one dashboard execution.
const EXECUTE_DASHBOARD: &str = "analytics.execute_dashboard";
/// Wire name of one unsaved dashboard definition's execution.
const EXECUTE_DASHBOARD_DEFINITION: &str = "analytics.execute_dashboard_definition";
/// Wire name of asset creation.
const CREATE: &str = "analytics.create";
/// Wire name of a new revision.
const UPDATE: &str = "analytics.update";
/// Wire name of asset copy.
const COPY: &str = "analytics.copy";
/// Wire name of archive.
const ARCHIVE: &str = "analytics.archive";
/// Wire name of an access grant.
const GRANT: &str = "analytics.grant";
/// Wire name of a grant revocation.
const REVOKE: &str = "analytics.revoke";
/// Wire name of maintainer reassignment.
const SET_MAINTAINER: &str = "analytics.set_maintainer";

/// Every analytics tool name, read and write, for dispatch.
pub(super) const TOOLS: [&str; 15] = [
    LIST,
    GET,
    REVISIONS,
    REFERENCES,
    ACCESS,
    EXECUTE,
    EXECUTE_DASHBOARD,
    EXECUTE_DASHBOARD_DEFINITION,
    CREATE,
    UPDATE,
    COPY,
    ARCHIVE,
    GRANT,
    REVOKE,
    SET_MAINTAINER,
];

/// Arguments addressing one asset.
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
}

/// Arguments of `analytics.get`.
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// Exact revision; the current one when absent.
    #[serde(default)]
    revision: Option<u32>,
}

/// Arguments carrying the HTTP body under `request`, keeping the root a
/// plain object for tool-calling consumers.
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BodyArgs<T> {
    /// The HTTP request body.
    request: T,
}

/// Arguments addressing one asset with the HTTP body under `request`.
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AssetBodyArgs<T> {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// The HTTP request body.
    request: T,
}

/// Arguments of `analytics.revisions`, `analytics.references` and
/// `analytics.access`: one asset and the page of its collection to read.
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PageArgs {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// The previous page's `next_cursor`; the first page when absent.
    #[serde(default)]
    after: Option<String>,
}

/// Arguments of `analytics.revoke`.
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RevokeArgs {
    /// Asset id from `analytics.list`.
    id: AnalyticsAssetId,
    /// Grant binding id from `analytics.access`.
    binding_id: RoleBindingId,
}

/// The read and execution tools every authenticated caller may be shown.
#[must_use]
pub(super) fn descriptors_unscoped() -> Vec<Tool> {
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

/// The save and sharing tools shown only to a caller holding `bifrost_query:read`.
#[must_use]
pub(super) fn write_descriptors() -> Vec<Tool> {
    vec![
        tool::<BodyArgs<CreateAnalyticsAssetRequest>, AnalyticsAsset>(
            CREATE,
            "Save a query, chart or dashboard",
            "Save one new asset at revision 1. It is private to the caller unless associated \
             with a Service family, which requires Card write on that family. Requires \
             bifrost_query:read.",
            false,
        ),
        tool::<AssetBodyArgs<UpdateAnalyticsAssetRequest>, AnalyticsAsset>(
            UPDATE,
            "Save a new revision",
            "Save a new immutable revision from base_revision. A stale base is refused with \
             details.current_revision; reread, merge and retry.",
            false,
        ),
        tool::<AssetBodyArgs<CopyAnalyticsAssetRequest>, AnalyticsAsset>(
            COPY,
            "Copy an asset",
            "Copy one readable revision into a new asset the caller maintains.",
            false,
        ),
        tool::<IdArgs, AnalyticsAssetSummary>(
            ARCHIVE,
            "Archive an asset",
            "Archive one asset: it can no longer be newly placed, and existing pins keep \
             working.",
            false,
        ),
        tool::<AssetBodyArgs<GrantAssetAccessRequest>, AssetAccessList>(
            GRANT,
            "Share an asset",
            "Grant an account or group read, edit or manage on one asset. A private pinned \
             dependency is refused unless include_dependencies shares it too.",
            false,
        ),
        tool::<RevokeArgs, AssetAccessList>(
            REVOKE,
            "Revoke a share",
            "Revoke one explicit grant; it applies to the next request.",
            false,
        ),
        tool::<AssetBodyArgs<SetMaintainerRequest>, AnalyticsAssetSummary>(
            SET_MAINTAINER,
            "Reassign an asset's maintainer",
            "Reassign who maintains one asset. Requires managing the asset.",
            false,
        ),
    ]
}

/// Whether this caller's token carries `bifrost_query:read`, which every save requires.
pub(super) fn may_save(caller: &Caller) -> bool {
    caller
        .principal
        .effective_permissions
        .contains(&Permission::bifrost_query_read())
}

/// Decode `arguments`, treating absent arguments as an empty object.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming the tool when they do not match.
fn args<T: DeserializeOwned>(
    arguments: Option<JsonMap<String, JsonValue>>,
    tool: &str,
) -> Result<T, WyrdError> {
    parse_args(Some(arguments.unwrap_or_default()), tool)
}

impl WyrdMcpHandler {
    /// Dispatch one analytics tool by wire name.
    ///
    /// `name` is one of [`TOOLS`]; the caller routes only those here.
    ///
    /// # Errors
    /// Returns a Wyrd error when the arguments are invalid or the owning
    /// [`Analytics`] operation refuses or fails.
    pub(super) async fn mcp_analytics(
        &self,
        name: &str,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let analytics = Analytics::new(&self.state, &caller);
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
            EXECUTE_DASHBOARD_DEFINITION => {
                let BodyArgs { request } = args(arguments, name)?;
                structured(&analytics.execute_dashboard_definition(request).await?)
            }
            CREATE => {
                let BodyArgs { request } = args(arguments, name)?;
                structured(&analytics.create(request).await?)
            }
            UPDATE => {
                let AssetBodyArgs { id, request } = args(arguments, name)?;
                structured(&analytics.update(id.as_uuid(), request).await?)
            }
            COPY => {
                let AssetBodyArgs { id, request } = args(arguments, name)?;
                structured(&analytics.copy(id.as_uuid(), request).await?)
            }
            ARCHIVE => {
                let IdArgs { id } = args(arguments, name)?;
                structured(&analytics.archive(id.as_uuid()).await?)
            }
            GRANT => {
                let AssetBodyArgs { id, request } = args(arguments, name)?;
                structured(&analytics.grant(id.as_uuid(), request).await?)
            }
            REVOKE => {
                let RevokeArgs { id, binding_id } = args(arguments, name)?;
                structured(&analytics.revoke(id.as_uuid(), binding_id).await?)
            }
            _ => {
                let AssetBodyArgs { id, request } = args(arguments, SET_MAINTAINER)?;
                structured(&analytics.set_maintainer(id.as_uuid(), request).await?)
            }
        }
    }
}
