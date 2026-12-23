//! Saved queries, charts and dashboards from the command line.
//!
//! Every verb is one call through `wyrd_client::Analytics`. Saves, shares and
//! runs read their request body from a JSON or YAML file or stdin, as the
//! HTTP contract defines it; responses are the server's views, printed as
//! JSON. A refused run is printed as its `outcome`, not a failure.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};
use wyrd_client::analytics::{
    Analytics, AnalyticsAssetId, AnalyticsAssetKind, AssetPageQuery, CardName, CardUid,
    ExecuteDashboardRequest, ExecutionSelections, ListAnalyticsAssetsQuery, ListAssetAccessQuery,
    RoleBindingId,
};

use crate::card::print_json;
use crate::error::WyrdCliError;
use crate::operator_connection::read_body;
use crate::principal::credential::TenantEndpoint;

/// What an analytics body is called in a decode refusal.
const ANALYTICS_BODY: &str = "an analytics request body";

/// Saved analytics verbs inside one tenant.
#[derive(Debug, Subcommand)]
pub enum AnalyticsCommand {
    /// List the queries, charts and dashboards you may read.
    List(ListArgs),
    /// Read one asset at its current or an exact revision.
    Get(GetArgs),
    /// List one page of one asset's immutable revisions, newest first.
    Revisions(PageArgs),
    /// List one page of readable references to one asset, and how many
    /// references in unreadable assets are hidden.
    References(PageArgs),
    /// Show one asset's maintainer, association and one page of grants.
    Access(PageArgs),
    /// Save a new asset from a `CreateAnalyticsAssetRequest` body.
    Create(BodyArgs),
    /// Save a new revision from an `UpdateAnalyticsAssetRequest` body.
    Update(AssetBodyArgs),
    /// Copy one readable revision from a `CopyAnalyticsAssetRequest` body.
    Copy(AssetBodyArgs),
    /// Archive one asset; existing pins keep working.
    Archive(IdArgs),
    /// Share one asset from a `GrantAssetAccessRequest` body.
    Grant(AssetBodyArgs),
    /// Revoke one explicit grant.
    Revoke(RevokeArgs),
    /// Reassign the maintainer from a `SetMaintainerRequest` body.
    SetMaintainer(AssetBodyArgs),
    /// Run one query or chart from an `ExecuteAnalyticsRequest` body.
    Run(BodyArgs),
    /// Run one dashboard, optionally from an `ExecuteDashboardRequest` body.
    RunDashboard(RunDashboardArgs),
    /// Run an unsaved dashboard from an `ExecuteDashboardDefinitionRequest`
    /// body; nothing is stored.
    RunDashboardDefinition(BodyArgs),
}

/// List filters.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only this kind: query, chart or dashboard.
    #[arg(long, value_parser = parse_kind)]
    pub kind: Option<AnalyticsAssetKind>,
    /// Only assets associated with this Service family.
    #[arg(long, value_name = "NAME")]
    pub service_family: Option<CardName>,
    /// Only assets of this exact Service version's family, as viewed in it.
    #[arg(long, value_name = "UID")]
    pub service_uid: Option<CardUid>,
    /// Include archived assets.
    #[arg(long)]
    pub include_archived: bool,
    /// The previous page's `next_cursor`; the first page when absent.
    #[arg(long, value_name = "CURSOR")]
    pub after: Option<String>,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// Address one asset.
#[derive(Debug, Args)]
pub struct IdArgs {
    /// Asset to act on.
    #[arg(long, value_name = "UUID")]
    pub id: AnalyticsAssetId,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// Read one asset.
#[derive(Debug, Args)]
pub struct GetArgs {
    /// Asset and deployment.
    #[command(flatten)]
    pub asset: IdArgs,
    /// Exact revision; the current one when absent.
    #[arg(long)]
    pub revision: Option<u32>,
}

/// Read one page of one asset's revisions, references or access.
#[derive(Debug, Args)]
pub struct PageArgs {
    /// Asset and deployment.
    #[command(flatten)]
    pub asset: IdArgs,
    /// The previous page's `next_cursor`; the first page when absent.
    #[arg(long, value_name = "CURSOR")]
    pub after: Option<String>,
}

/// A request body read from a file or stdin.
#[derive(Debug, Args)]
pub struct BodyArgs {
    /// JSON or YAML request body; `-` reads stdin.
    #[arg(long, value_name = "PATH")]
    pub body_file: PathBuf,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// Address one asset with a request body.
#[derive(Debug, Args)]
pub struct AssetBodyArgs {
    /// Asset to act on.
    #[arg(long, value_name = "UUID")]
    pub id: AnalyticsAssetId,
    /// Request body and deployment.
    #[command(flatten)]
    pub body: BodyArgs,
}

/// Revoke one grant.
#[derive(Debug, Args)]
pub struct RevokeArgs {
    /// Asset and deployment.
    #[command(flatten)]
    pub asset: IdArgs,
    /// Grant binding id from `wyrd analytics access`.
    #[arg(long, value_name = "UUID")]
    pub binding_id: RoleBindingId,
}

/// Run one dashboard.
#[derive(Debug, Args)]
pub struct RunDashboardArgs {
    /// Dashboard and deployment.
    #[command(flatten)]
    pub asset: IdArgs,
    /// JSON or YAML `ExecuteDashboardRequest`; every panel with the default
    /// range when absent.
    #[arg(long, value_name = "PATH")]
    pub body_file: Option<PathBuf>,
}

/// Parse `query`, `chart` or `dashboard`.
///
/// # Errors
/// Returns a message naming the accepted kinds.
fn parse_kind(value: &str) -> Result<AnalyticsAssetKind, String> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(|_| "expected query, chart or dashboard".to_owned())
}

/// Connect the analytics handle for `endpoint`.
///
/// # Errors
/// Returns client-construction errors and a refused credential exchange.
async fn connect(endpoint: &TenantEndpoint) -> Result<Analytics, WyrdCliError> {
    crate::client::analytics(endpoint.server.as_str()).await
}

/// Dispatch one analytics verb.
///
/// # Errors
/// Returns [`WyrdCliError::Io`] when a body cannot be read,
/// [`WyrdCliError::InvalidArgument`] when it does not match its contract,
/// client-construction errors, and the server's stable Wyrd error when the
/// request is refused.
pub async fn dispatch(command: AnalyticsCommand) -> Result<ExitCode, WyrdCliError> {
    match command {
        AnalyticsCommand::List(args) => {
            let query = ListAnalyticsAssetsQuery {
                kind: args.kind,
                service_family: args.service_family,
                service_uid: args.service_uid,
                include_archived: args.include_archived,
                after: args.after,
            };
            print_json(&connect(&args.endpoint).await?.list(&query).await?)
        }
        AnalyticsCommand::Get(GetArgs { asset, revision }) => {
            let analytics = connect(&asset.endpoint).await?;
            match revision {
                Some(revision) => print_json(&analytics.revision(&asset.id, revision).await?),
                None => print_json(&analytics.get(&asset.id).await?),
            }
        }
        AnalyticsCommand::Revisions(PageArgs { asset, after }) => print_json(
            &connect(&asset.endpoint)
                .await?
                .revisions(&asset.id, &AssetPageQuery { after })
                .await?,
        ),
        AnalyticsCommand::References(PageArgs { asset, after }) => print_json(
            &connect(&asset.endpoint)
                .await?
                .references(&asset.id, &AssetPageQuery { after })
                .await?,
        ),
        AnalyticsCommand::Access(PageArgs { asset, after }) => print_json(
            &connect(&asset.endpoint)
                .await?
                .access(&asset.id, &ListAssetAccessQuery { after })
                .await?,
        ),
        AnalyticsCommand::Create(args) => {
            let request = read_body(&args.body_file, ANALYTICS_BODY)?;
            print_json(&connect(&args.endpoint).await?.create(&request).await?)
        }
        AnalyticsCommand::Update(args) => {
            let request = read_body(&args.body.body_file, ANALYTICS_BODY)?;
            let analytics = connect(&args.body.endpoint).await?;
            print_json(&analytics.update(&args.id, &request).await?)
        }
        AnalyticsCommand::Copy(args) => {
            let request = read_body(&args.body.body_file, ANALYTICS_BODY)?;
            let analytics = connect(&args.body.endpoint).await?;
            print_json(&analytics.copy(&args.id, &request).await?)
        }
        AnalyticsCommand::Archive(args) => {
            print_json(&connect(&args.endpoint).await?.archive(&args.id).await?)
        }
        AnalyticsCommand::Grant(args) => {
            let request = read_body(&args.body.body_file, ANALYTICS_BODY)?;
            let analytics = connect(&args.body.endpoint).await?;
            print_json(&analytics.grant(&args.id, &request).await?)
        }
        AnalyticsCommand::Revoke(RevokeArgs { asset, binding_id }) => {
            let analytics = connect(&asset.endpoint).await?;
            print_json(&analytics.revoke(&asset.id, &binding_id).await?)
        }
        AnalyticsCommand::SetMaintainer(args) => {
            let request = read_body(&args.body.body_file, ANALYTICS_BODY)?;
            let analytics = connect(&args.body.endpoint).await?;
            print_json(&analytics.set_maintainer(&args.id, &request).await?)
        }
        AnalyticsCommand::Run(args) => {
            let request = read_body(&args.body_file, ANALYTICS_BODY)?;
            print_json(&connect(&args.endpoint).await?.execute(&request).await?)
        }
        AnalyticsCommand::RunDashboard(RunDashboardArgs { asset, body_file }) => {
            let request: ExecuteDashboardRequest = match body_file {
                Some(path) => read_body(&path, ANALYTICS_BODY)?,
                None => ExecuteDashboardRequest {
                    revision: None,
                    panels: None,
                    selections: ExecutionSelections::default(),
                    variable_text: BTreeMap::new(),
                },
            };
            let analytics = connect(&asset.endpoint).await?;
            print_json(&analytics.execute_dashboard(&asset.id, &request).await?)
        }
        AnalyticsCommand::RunDashboardDefinition(args) => {
            let request = read_body(&args.body_file, ANALYTICS_BODY)?;
            let analytics = connect(&args.endpoint).await?;
            print_json(&analytics.execute_dashboard_definition(&request).await?)
        }
    }
    .map(|()| ExitCode::SUCCESS)
}
