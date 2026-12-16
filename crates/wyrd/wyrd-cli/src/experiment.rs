//! Experiment tracking from the command line.
//!
//! `wyrd experiment start|resume|record|end` each send one typed request
//! document (`--file <path>`, or `-` for stdin) through
//! `wyrd_client::Experiments`, and `get|list|metrics|artifacts` read Runs
//! with the server's paging. Every verb prints the server's typed response
//! as JSON; a refusal keeps its stable Wyrd error. The retry identity is the
//! document's `idempotency_key`, so running a write again with the same
//! document changes nothing.

use std::path::PathBuf;
use std::process::ExitCode;

use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;
use wyrd_client::experiments::{
    MetricHistoryOrder, MetricHistoryQuery, RunArtifactsQuery, RunId, RunQuery, SortDirection,
};

use crate::card::print_json;
use crate::error::WyrdCliError;
use crate::evidence::read_json;
use crate::principal::credential::TenantEndpoint;

/// Experiment tracking verbs; writes need `cards:write`, reads `cards:read`.
#[derive(Debug, Subcommand)]
pub enum ExperimentCommand {
    /// Start one fresh Run from a start request document.
    Start(DocumentArgs),
    /// Check that an unfinished Run can be continued and print it.
    Resume(RunArgs),
    /// Record one batch on a running Run from a record request document.
    Record(RunDocumentArgs),
    /// End a Run from an end request document.
    End(RunDocumentArgs),
    /// Read one Run in full.
    Get(RunArgs),
    /// Search Runs with an optional query document.
    List(ListArgs),
    /// Page one metric's recorded samples of a Run.
    Metrics(MetricsArgs),
    /// Page a Run's named outputs.
    Artifacts(ArtifactsArgs),
}

/// A request document and the server it is sent to.
#[derive(Debug, Args)]
pub struct DocumentArgs {
    /// The typed request as a JSON file, or `-` for stdin.
    #[arg(long, value_name = "PATH")]
    pub file: PathBuf,
    /// The server and ambient credential.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// One Run and the server that holds it.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Run id `start` or `list` printed.
    #[arg(value_name = "RUN_ID")]
    pub run_id: String,
    /// The server and ambient credential.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// One Run and a request document about it.
#[derive(Debug, Args)]
pub struct RunDocumentArgs {
    /// The Run and server.
    #[command(flatten)]
    pub run: RunArgs,
    /// The typed request as a JSON file, or `-` for stdin.
    #[arg(long, value_name = "PATH")]
    pub file: PathBuf,
}

/// One page of a listing.
#[derive(Debug, Args)]
pub struct PageArgs {
    /// Entries per page; the server defaults to 50 and allows at most 200.
    #[arg(long)]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of this same listing.
    #[arg(long)]
    pub cursor: Option<String>,
}

/// `wyrd experiment list` arguments.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// The search query as a JSON file, or `-` for stdin; every Run the
    /// caller may read when omitted.
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,
    /// Page size and continuation, replacing the document's.
    #[command(flatten)]
    pub page: PageArgs,
    /// The server and ambient credential.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// `wyrd experiment metrics` arguments.
#[derive(Debug, Args)]
pub struct MetricsArgs {
    /// The Run and server.
    #[command(flatten)]
    pub run: RunArgs,
    /// Metric name, as recorded.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Earliest observation read, inclusive, as RFC 3339.
    #[arg(long, value_name = "TIME")]
    pub observed_from: Option<DateTime<Utc>>,
    /// Observation the read observations precede, exclusive, as RFC 3339.
    #[arg(long, value_name = "TIME")]
    pub observed_before: Option<DateTime<Utc>>,
    /// Page order: `recorded` (the default), `step` or `observed_at`.
    #[arg(long, value_parser = wire::<MetricHistoryOrder>)]
    pub order: Option<MetricHistoryOrder>,
    /// Direction of the order: `asc` (the default) or `desc`.
    #[arg(long, value_parser = wire::<SortDirection>)]
    pub direction: Option<SortDirection>,
    /// Page size and continuation.
    #[command(flatten)]
    pub page: PageArgs,
}

/// `wyrd experiment artifacts` arguments.
#[derive(Debug, Args)]
pub struct ArtifactsArgs {
    /// The Run and server.
    #[command(flatten)]
    pub run: RunArgs,
    /// Only outputs under this logical path prefix.
    #[arg(long, default_value = "")]
    pub path: String,
    /// Also list earlier selections of each path.
    #[arg(long)]
    pub history: bool,
    /// Page size and continuation.
    #[command(flatten)]
    pub page: PageArgs,
}

impl RunArgs {
    /// The Run these arguments name; the server decides whether it exists.
    fn id(&self) -> RunId {
        RunId::from_string(self.run_id.clone())
    }
}

/// Parse a flag value as the wire name of `T`, so the CLI accepts exactly
/// the values the HTTP query does.
///
/// # Errors
/// Returns the wire decoding failure for a value `T` does not name.
fn wire<T: DeserializeOwned>(value: &str) -> Result<T, serde_json::Error> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
}

/// Read the typed request document at `path`.
///
/// # Errors
/// Returns the errors of [`read_json`], and
/// [`WyrdCliError::InvalidArgument`] when the document is not a valid `T`.
fn request<T: DeserializeOwned>(path: &std::path::Path) -> Result<T, WyrdCliError> {
    serde_json::from_value(read_json(path)?).map_err(|error| WyrdCliError::InvalidArgument {
        field: "--file".to_owned(),
        value: path.display().to_string(),
        expected: format!("a valid request document ({error})"),
    })
}

/// Dispatch one experiment tracking verb and print the server's answer.
///
/// # Errors
/// Returns [`WyrdCliError::Io`] or [`WyrdCliError::InvalidArgument`] for an
/// unreadable or invalid request document, and the shared client's stable
/// error for a refused operation.
pub async fn dispatch(command: ExperimentCommand) -> Result<ExitCode, WyrdCliError> {
    match command {
        ExperimentCommand::Start(args) => {
            let experiments = crate::client::experiments(args.endpoint.server.as_str()).await?;
            print_json(&experiments.start(&request(&args.file)?).await?)
        }
        ExperimentCommand::Resume(args) => {
            let experiments = crate::client::experiments(args.endpoint.server.as_str()).await?;
            print_json(&experiments.resume(&args.id()).await?)
        }
        ExperimentCommand::Record(args) => {
            let experiments = crate::client::experiments(args.run.endpoint.server.as_str()).await?;
            print_json(
                &experiments
                    .record(&args.run.id(), &request(&args.file)?)
                    .await?,
            )
        }
        ExperimentCommand::End(args) => {
            let experiments = crate::client::experiments(args.run.endpoint.server.as_str()).await?;
            print_json(
                &experiments
                    .end(&args.run.id(), &request(&args.file)?)
                    .await?,
            )
        }
        ExperimentCommand::Get(args) => {
            let experiments = crate::client::experiments(args.endpoint.server.as_str()).await?;
            print_json(&experiments.get_run(&args.id()).await?)
        }
        ExperimentCommand::List(args) => {
            let mut query: RunQuery = match &args.file {
                Some(file) => request(file)?,
                None => RunQuery::default(),
            };
            if args.page.limit.is_some() {
                query.limit = args.page.limit;
            }
            if args.page.cursor.is_some() {
                query.cursor = args.page.cursor;
            }
            let experiments = crate::client::experiments(args.endpoint.server.as_str()).await?;
            print_json(&experiments.search_runs(&query).await?)
        }
        ExperimentCommand::Metrics(args) => {
            let query = MetricHistoryQuery {
                observed_from: args.observed_from,
                observed_before: args.observed_before,
                order: args.order,
                direction: args.direction,
                cursor: args.page.cursor,
                limit: args.page.limit,
            };
            let experiments = crate::client::experiments(args.run.endpoint.server.as_str()).await?;
            print_json(
                &experiments
                    .get_metric_history(&args.run.id(), &args.name, &query)
                    .await?,
            )
        }
        ExperimentCommand::Artifacts(args) => {
            let query = RunArtifactsQuery {
                path: args.path,
                history: args.history,
                cursor: args.page.cursor,
                limit: args.page.limit,
            };
            let experiments = crate::client::experiments(args.run.endpoint.server.as_str()).await?;
            print_json(&experiments.list_artifacts(&args.run.id(), &query).await?)
        }
    }
    .map(|()| ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::cli::{Cli, Command};

    use super::ExperimentCommand;

    /// Writes take a Run and one request document; reads take the Run and
    /// the page flags.
    ///
    /// # Panics
    /// Panics when a valid form is refused or an invalid one parses.
    #[test]
    fn verbs_take_a_run_and_a_document_or_page() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["wyrd", "experiment"]
                    .iter()
                    .chain(args)
                    .chain(&["--server", "http://wyrd.test"]),
            )
        };
        let run = "01a1fc00-0000-7000-8000-00000000000a";
        let parsed = parse(&["record", run, "--file", "batch.json"]).expect("a record parses");
        let Command::Experiment(ExperimentCommand::Record(args)) = parsed.command else {
            panic!("experiment record");
        };
        assert_eq!(args.run.run_id, run);
        assert_eq!(args.file, std::path::PathBuf::from("batch.json"));

        let parsed = parse(&["metrics", run, "auc", "--limit", "5", "--cursor", "next"])
            .expect("a metric page parses");
        let Command::Experiment(ExperimentCommand::Metrics(args)) = parsed.command else {
            panic!("experiment metrics");
        };
        assert_eq!((args.name.as_str(), args.page.limit), ("auc", Some(5)));
        assert_eq!(args.page.cursor.as_deref(), Some("next"));

        assert!(parse(&["list"]).is_ok(), "a query document is optional");
        assert!(parse(&["start"]).is_err(), "a start needs its document");
        assert!(
            parse(&["record", run]).is_err(),
            "a record needs its document"
        );
        assert!(parse(&["flush", run]).is_err(), "there is no flush verb");
    }
}
