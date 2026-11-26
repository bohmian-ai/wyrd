//! Tenant table expiration policies from the command line.
//!
//! Each verb is one call to the server's expiration routes and prints the
//! server's view as JSON. Setting or clearing a policy deletes nothing; Forge
//! applies the horizon on its next background maintenance pass.

use std::process::ExitCode;

use clap::{Args, Subcommand};
use reqwest::Method;
use wyrd_spec::vala::expiration::{
    ExpirationHorizon, PutTableExpirationRequest, TableExpirationList, TableExpirationView,
};

use crate::card::print_json;
use crate::error::WyrdCliError;
use crate::principal::credential::TenantEndpoint;

/// Expiration verbs inside one tenant.
#[derive(Debug, Subcommand)]
pub enum ExpirationCommand {
    /// List one page of the tenant's expirable tables with each policy and
    /// the horizon in force (GET /v1/bifrost/expiration); pass the printed
    /// `next_cursor` as `--cursor` for the next page.
    List(ListArgs),
    /// Read one table's expiration (GET /v1/bifrost/tables/{namespace}/{name}/expiration).
    Get(TableArgs),
    /// Set one table's horizon (PUT /v1/bifrost/tables/{namespace}/{name}/expiration).
    Set(SetArgs),
    /// Clear one table's policy, leaving its declared default if any
    /// (DELETE /v1/bifrost/tables/{namespace}/{name}/expiration).
    Clear(TableArgs),
}

/// Select one page of the expirable-table listing.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Page size, 1–200; the server pages by 100 when absent.
    #[arg(long, value_name = "N")]
    pub limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    #[arg(long, value_name = "CURSOR")]
    pub cursor: Option<String>,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// Address one table.
#[derive(Debug, Args)]
pub struct TableArgs {
    /// Fully-qualified table name, for example `bifrost.datasets.events`.
    #[arg(long, value_name = "FQN")]
    pub table: String,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// Set one table's horizon in whole UTC days or calendar months.
#[derive(Debug, Args)]
pub struct SetArgs {
    /// Table and deployment.
    #[command(flatten)]
    pub table: TableArgs,
    /// Expire whole partitions older than this many days.
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "months",
        required_unless_present = "months"
    )]
    pub days: Option<u32>,
    /// Expire whole partitions older than this many calendar months.
    #[arg(long, value_name = "N")]
    pub months: Option<u32>,
}

/// The server route of one table's expiration policy.
///
/// # Errors
/// Returns [`WyrdCliError::InvalidArgument`] when `table` has no `.` before
/// its name.
fn policy_path(table: &str) -> Result<String, WyrdCliError> {
    let (namespace, name) = table
        .rsplit_once('.')
        .filter(|(namespace, name)| !namespace.is_empty() && !name.is_empty())
        .ok_or_else(|| WyrdCliError::InvalidArgument {
            field: "table".to_owned(),
            value: table.to_owned(),
            expected: "a fully-qualified table name such as bifrost.datasets.events".to_owned(),
        })?;
    Ok(format!("/v1/bifrost/tables/{namespace}/{name}/expiration"))
}

/// Dispatch one expiration verb.
///
/// # Errors
/// Returns [`WyrdCliError::InvalidArgument`] for a malformed table name,
/// client-construction errors, and the server's stable Wyrd error when the
/// caller is unauthorized, the table is unknown or retained, or the horizon is
/// refused.
pub async fn dispatch(command: ExpirationCommand) -> Result<ExitCode, WyrdCliError> {
    let server =
        |endpoint: &TenantEndpoint| crate::client::from_global(Some(endpoint.server.as_str()));
    let printed = match command {
        ExpirationCommand::List(args) => {
            let query = {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if let Some(limit) = args.limit {
                    query.append_pair("limit", &limit.to_string());
                }
                if let Some(cursor) = &args.cursor {
                    query.append_pair("cursor", cursor);
                }
                query.finish()
            };
            let path = if query.is_empty() {
                "/v1/bifrost/expiration".to_owned()
            } else {
                format!("/v1/bifrost/expiration?{query}")
            };
            print_json(
                &server(&args.endpoint)?
                    .request_json::<(), TableExpirationList>(Method::GET, &path, None)
                    .await?,
            )
        }
        ExpirationCommand::Get(args) => print_json(
            &server(&args.endpoint)?
                .request_json::<(), TableExpirationView>(
                    Method::GET,
                    &policy_path(&args.table)?,
                    None,
                )
                .await?,
        ),
        ExpirationCommand::Set(args) => {
            // Clap requires exactly one of `--days` and `--months`.
            let horizon = args.months.map_or_else(
                || ExpirationHorizon::days(args.days.unwrap_or_default()),
                ExpirationHorizon::months,
            );
            print_json(
                &server(&args.table.endpoint)?
                    .request_json::<_, TableExpirationView>(
                        Method::PUT,
                        &policy_path(&args.table.table)?,
                        Some(&PutTableExpirationRequest { horizon }),
                    )
                    .await?,
            )
        }
        ExpirationCommand::Clear(args) => print_json(
            &server(&args.endpoint)?
                .request_json::<(), TableExpirationView>(
                    Method::DELETE,
                    &policy_path(&args.table)?,
                    None,
                )
                .await?,
        ),
    };
    printed.map(|()| ExitCode::SUCCESS)
}
