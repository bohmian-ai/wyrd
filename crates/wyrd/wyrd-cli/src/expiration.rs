//! Tenant table retention from the command line.
//!
//! Each verb is one call to the server's expiration routes and prints the
//! server's view as JSON. A table's exact rule keeps a horizon or explicitly
//! retains; clearing it inherits the tenant default retention, else the
//! table's declared default. Nothing here deletes data; Forge applies the
//! result on its next background maintenance pass.

use std::process::ExitCode;

use clap::{ArgGroup, Args, Subcommand};
use reqwest::Method;
use wyrd_spec::vala::expiration::{
    ExpirationHorizon, PutTableExpirationRequest, TableExpirationList, TableExpirationView,
    TenantDefaultRetention,
};

use crate::card::print_json;
use crate::error::WyrdCliError;
use crate::principal::credential::TenantEndpoint;

/// Expiration verbs inside one tenant.
#[derive(Debug, Subcommand)]
pub enum ExpirationCommand {
    /// List one page of the tenant's expirable tables with each policy and
    /// the horizon in force (GET /v1/tenants/{tenantKey}/bifrost/expiration); pass the printed
    /// `next_cursor` as `--cursor` for the next page.
    List(ListArgs),
    /// Read one table's expiration (GET /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/expiration).
    Get(TableArgs),
    /// Set one table's rule: a horizon, or `--retain` to keep every
    /// partition regardless of the tenant default
    /// (PUT /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/expiration).
    Set(SetArgs),
    /// Clear one table's rule, so it inherits the tenant default, else its
    /// declared default (DELETE /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/expiration).
    Clear(TableArgs),
    /// Read the tenant default retention (GET /v1/tenants/{tenantKey}/bifrost/expiration/default).
    GetDefault(EndpointArgs),
    /// Set the tenant default retention, or `--clear` it
    /// (PUT /v1/tenants/{tenantKey}/bifrost/expiration/default).
    SetDefault(SetDefaultArgs),
}

/// Address the tenant.
#[derive(Debug, Args)]
pub struct EndpointArgs {
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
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

/// Set one table's rule: a horizon in whole UTC days or calendar months, or
/// an explicit retain.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("rule")
        .required(true)
        .multiple(false)
        .args(["days", "months", "retain"])
))]
pub struct SetArgs {
    /// Table and deployment.
    #[command(flatten)]
    pub table: TableArgs,
    /// Expire whole partitions older than this many days.
    #[arg(long, value_name = "N")]
    pub days: Option<u32>,
    /// Expire whole partitions older than this many calendar months.
    #[arg(long, value_name = "N")]
    pub months: Option<u32>,
    /// Keep every partition, overriding the tenant default.
    #[arg(long)]
    pub retain: bool,
}

/// Set the tenant default retention in whole UTC days or calendar months, or
/// clear it.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("default")
        .required(true)
        .multiple(false)
        .args(["days", "months", "clear"])
))]
pub struct SetDefaultArgs {
    /// Expire whole partitions of tables without a rule older than this many
    /// days.
    #[arg(long, value_name = "N")]
    pub days: Option<u32>,
    /// Expire whole partitions of tables without a rule older than this many
    /// calendar months.
    #[arg(long, value_name = "N")]
    pub months: Option<u32>,
    /// Remove the default; tables without a rule keep their declared default.
    #[arg(long)]
    pub clear: bool,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// The horizon `--days` or `--months` names, if either.
fn horizon(days: Option<u32>, months: Option<u32>) -> Option<ExpirationHorizon> {
    months
        .map(ExpirationHorizon::months)
        .or_else(|| days.map(ExpirationHorizon::days))
}

/// The server route of the tenant default retention.
const DEFAULT_PATH: &str = "/v1/bifrost/expiration/default";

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
            // Clap requires exactly one of `--days`, `--months` and `--retain`.
            let horizon = horizon(args.days, args.months);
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
        ExpirationCommand::GetDefault(args) => print_json(
            &server(&args.endpoint)?
                .request_json::<(), TenantDefaultRetention>(Method::GET, DEFAULT_PATH, None)
                .await?,
        ),
        ExpirationCommand::SetDefault(args) => print_json(
            // Clap requires exactly one of `--days`, `--months` and `--clear`.
            &server(&args.endpoint)?
                .request_json::<_, TenantDefaultRetention>(
                    Method::PUT,
                    DEFAULT_PATH,
                    Some(&TenantDefaultRetention {
                        horizon: horizon(args.days, args.months),
                    }),
                )
                .await?,
        ),
    };
    printed.map(|()| ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::ExpirationCommand;

    /// The expiration verbs as the binary parses them.
    #[derive(Debug, Parser)]
    struct Verbs {
        /// The parsed verb.
        #[command(subcommand)]
        command: ExpirationCommand,
    }

    /// Parses `args` after the binary name and the fixed server.
    fn parse(args: &[&str]) -> Result<Verbs, clap::Error> {
        Verbs::try_parse_from(
            ["wyrd"]
                .iter()
                .chain(args)
                .chain(&["--server", "http://127.0.0.1:1"]),
        )
    }

    /// A rule or default write names exactly one choice, so a bare `set`
    /// never stores a retain and a bare `set-default` never clears.
    #[test]
    fn writes_require_exactly_one_choice() {
        let table = ["--table", "bifrost.datasets.events"];
        assert!(parse(&[&["set"][..], &table].concat()).is_err());
        assert!(parse(&[&["set", "--days", "7", "--retain"][..], &table].concat()).is_err());
        assert!(parse(&[&["set", "--retain"][..], &table].concat()).is_ok());
        assert!(parse(&["set-default"]).is_err());
        assert!(parse(&["set-default", "--months", "3", "--clear"]).is_err());
        assert!(parse(&["set-default", "--clear"]).is_ok());
    }
}
