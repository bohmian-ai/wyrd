//! `wyrd execution` inspection, cancellation, approval decisions, and
//! finding feedback of one Verifier execution.
//!
//! Each verb is one call on the shared [`wyrd_client::verify::Execution`]
//! handle and prints the server's typed response as JSON. Pages, producer
//! selection, authorization, and cancellation stay on the server; a refusal
//! keeps its stable Wyrd error.

use std::process::ExitCode;

use clap::{Args, Subcommand};
use serde_json::Value;
use wyrd_client::WyrdClient;
use wyrd_client::verify::{
    ApprovalDecision, Execution, ExecutionPageQuery, PublicationName, PublicationSelector, TaskId,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ApprovalId, ExecutionId};
use wyrd_spec::verification::feedback::{
    FindingAssessment, FindingFeedbackQuery, FindingTarget, SaveFindingFeedbackRequest,
};

use crate::card::print_json;
use crate::error::WyrdCliError;

/// One queued execution's inspection and cancellation against one server.
#[derive(Debug, Args)]
pub struct ExecutionCommand {
    /// Wyrd server base URL. Credentials resolve from the environment or
    /// client configuration, never from arguments.
    #[arg(long, env = "WYRD_SERVER_URL", global = true)]
    pub server: Option<String>,
    /// Verb to run.
    #[command(subcommand)]
    pub verb: ExecutionVerb,
}

/// Execution verbs; reads need `verifier:read`, cancel needs `verifier:run`,
/// and approve or reject need `verifier:approve` on the execution's Verifier.
/// Feedback reads need `executions:read` and saves also `executions:write`
/// on the execution's parent.
#[derive(Debug, Clone, Subcommand)]
pub enum ExecutionVerb {
    /// Read the execution's lifecycle status, terminal error, and result.
    Status(ExecutionArg),
    /// List one page of the execution's invocation attempts.
    Invocations(PageArgs),
    /// List one page of the execution's publications, without content.
    Publications(PageArgs),
    /// Read one publication of an exact producer attempt.
    Publication(PublicationArgs),
    /// Plan the download of a file publication, or of one listed `--path` of
    /// a directory publication.
    Download(PublicationArgs),
    /// Cancel the execution durably; repeating answers its current status.
    Cancel(ExecutionArg),
    /// Approve one pending approval occurrence and print the durable
    /// receipt; the same execution continues.
    Approve(ApprovalArgs),
    /// Reject one pending approval occurrence and print the durable
    /// receipt; the same execution continues with the rejection.
    Reject(ApprovalArgs),
    /// Read your assessment of one code review finding and one page of
    /// other authors'.
    Feedback(FeedbackArgs),
    /// Save your assessment of one code review finding and print it as
    /// stored; repeating the same assessment and note replays it.
    Assess(AssessArgs),
}

/// Address one finding of the execution's selected code review report, as
/// `review` in `wyrd verify details` names it.
#[derive(Debug, Clone, Args)]
pub struct FindingArgs {
    /// Completed execution that holds the report.
    #[command(flatten)]
    pub execution: ExecutionArg,
    /// Step whose output holds the report.
    #[arg(long, value_name = "ID")]
    pub step_id: TaskId,
    /// Zero-based fan-out item holding the report; omitted for none.
    #[arg(long)]
    pub item_index: Option<u32>,
    /// Report-local finding ID.
    #[arg(long)]
    pub finding: String,
}

/// Read feedback on one finding.
#[derive(Debug, Clone, Args)]
pub struct FeedbackArgs {
    /// The finding.
    #[command(flatten)]
    pub finding: FindingArgs,
    /// Other authors' assessments per page; the server defaults to 50 and
    /// allows at most 100.
    #[arg(long)]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page.
    #[arg(long)]
    pub cursor: Option<String>,
}

/// Save an assessment of one finding.
#[derive(Debug, Clone, Args)]
pub struct AssessArgs {
    /// The finding.
    #[command(flatten)]
    pub finding: FindingArgs,
    /// `correct`, `incorrect`, or `not_actionable`.
    #[arg(long, value_parser = assessment)]
    pub assessment: FindingAssessment,
    /// Plain-text note of at most 2000 characters.
    #[arg(long)]
    pub note: Option<String>,
    /// `revision` of your assessment as last read; omitted for a first save.
    #[arg(long)]
    pub expected_revision: Option<u64>,
}

/// Parse an assessment name.
///
/// # Errors
/// Returns the accepted names for any other value.
fn assessment(name: &str) -> Result<FindingAssessment, String> {
    FindingAssessment::parse(name)
        .ok_or_else(|| "expected correct, incorrect, or not_actionable".to_owned())
}

impl FindingArgs {
    /// The finding these arguments address.
    fn target(&self) -> FindingTarget {
        FindingTarget {
            step: self.step_id.clone(),
            item: self.item_index,
            finding: self.finding.clone(),
        }
    }
}

/// Address one approval occurrence and state why.
#[derive(Debug, Clone, Args)]
pub struct ApprovalArgs {
    /// Execution that waits for the decision.
    #[command(flatten)]
    pub execution: ExecutionArg,
    /// A pending occurrence's `approval_id` from `wyrd execution status`.
    #[arg(long, value_name = "UUID")]
    pub approval_id: ApprovalId,
    /// Why, recorded with the decision; repeat it exactly to replay.
    #[arg(long)]
    pub reason: Option<String>,
}

/// Address one execution.
#[derive(Debug, Clone, Args)]
pub struct ExecutionArg {
    /// Execution `submit` returned.
    #[arg(long, value_name = "UUID")]
    pub execution_id: ExecutionId,
}

/// Address one page of one listing.
#[derive(Debug, Clone, Args)]
pub struct PageArgs {
    /// Execution to list.
    #[command(flatten)]
    pub execution: ExecutionArg,
    /// Entries per page; the server defaults to 50 and allows at most 200.
    #[arg(long)]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of this same listing.
    #[arg(long)]
    pub cursor: Option<String>,
}

/// Address one publication by its exact producer attempt.
#[derive(Debug, Clone, Args)]
pub struct PublicationArgs {
    /// Execution that retains it.
    #[command(flatten)]
    pub execution: ExecutionArg,
    /// Producing step or requirement.
    #[arg(long, value_name = "ID")]
    pub step_id: TaskId,
    /// Publication name within that attempt.
    #[arg(long)]
    pub name: PublicationName,
    /// One-based invocation attempt.
    #[arg(long)]
    pub attempt: u32,
    /// Zero-based fan-out item; omitted for none.
    #[arg(long)]
    pub item_index: Option<u32>,
    /// Zero-based loop iteration; omitted for none.
    #[arg(long)]
    pub iteration_index: Option<u32>,
    /// File within a directory publication; only a download takes it.
    #[arg(long)]
    pub path: Option<String>,
}

impl PageArgs {
    /// The page query these arguments select.
    fn query(&self) -> ExecutionPageQuery {
        ExecutionPageQuery {
            limit: self.limit,
            cursor: self.cursor.clone(),
        }
    }
}

impl PublicationArgs {
    /// The producer selector these arguments select.
    fn selector(&self) -> PublicationSelector {
        PublicationSelector {
            attempt: self.attempt,
            item_index: self.item_index,
            iteration_index: self.iteration_index,
            path: self.path.clone(),
        }
    }
}

impl ExecutionVerb {
    /// The execution this verb addresses.
    fn id(&self) -> ExecutionId {
        match self {
            Self::Status(arg) | Self::Cancel(arg) => arg.execution_id,
            Self::Approve(args) | Self::Reject(args) => args.execution.execution_id,
            Self::Invocations(page) | Self::Publications(page) => page.execution.execution_id,
            Self::Publication(publication) | Self::Download(publication) => {
                publication.execution.execution_id
            }
            Self::Feedback(args) => args.finding.execution.execution_id,
            Self::Assess(args) => args.finding.execution.execution_id,
        }
    }
}

/// Run one execution verb and return the JSON `wyrd execution` prints.
///
/// The in-process form of `wyrd execution <verb>`. The request runs as
/// `client`, or, when it is omitted, as the ambient credential chain.
///
/// # Errors
/// Returns a `WYRD_CLIENT_*` error when the client cannot be built, or the
/// server's stable validation, permission, not-found, or availability error.
pub async fn execution(
    verb: ExecutionVerb,
    client: Option<WyrdClient>,
) -> Result<Value, WyrdError> {
    run(verb, &crate::client::explicit_or_ambient(client)?).await
}

/// Run `verb` over an assembled `client`.
///
/// # Errors
/// Returns the server's stable error for the call.
async fn run(verb: ExecutionVerb, client: &WyrdClient) -> Result<Value, WyrdError> {
    let execution = Execution::connect_with(verb.id(), client).await?;
    let value = match &verb {
        ExecutionVerb::Status(_) => serde_json::to_value(execution.status().await?),
        ExecutionVerb::Invocations(page) => {
            serde_json::to_value(execution.invocations(&page.query()).await?)
        }
        ExecutionVerb::Publications(page) => {
            serde_json::to_value(execution.publications(&page.query()).await?)
        }
        ExecutionVerb::Publication(args) => serde_json::to_value(
            execution
                .publication(&args.step_id, &args.name, &args.selector())
                .await?,
        ),
        ExecutionVerb::Download(args) => serde_json::to_value(
            execution
                .download(&args.step_id, &args.name, &args.selector())
                .await?,
        ),
        ExecutionVerb::Cancel(_) => serde_json::to_value(execution.cancel().await?),
        ExecutionVerb::Approve(args) => serde_json::to_value(
            execution
                .decide(
                    args.approval_id,
                    ApprovalDecision::Approved,
                    args.reason.clone(),
                )
                .await?,
        ),
        ExecutionVerb::Reject(args) => serde_json::to_value(
            execution
                .decide(
                    args.approval_id,
                    ApprovalDecision::Rejected,
                    args.reason.clone(),
                )
                .await?,
        ),
        ExecutionVerb::Feedback(args) => {
            let target = args.finding.target();
            let query = FindingFeedbackQuery {
                step: target.step,
                item: target.item,
                finding: target.finding,
                limit: args.limit,
                cursor: args.cursor.clone(),
            };
            serde_json::to_value(execution.finding_feedback(&query).await?)
        }
        ExecutionVerb::Assess(args) => serde_json::to_value(
            execution
                .save_finding_feedback(&SaveFindingFeedbackRequest {
                    target: args.finding.target(),
                    assessment: args.assessment,
                    note: args.note.clone(),
                    expected_revision: args.expected_revision,
                })
                .await?,
        ),
    };
    value.map_err(|error| WyrdError::Internal {
        message: format!("an execution response did not serialize: {error}"),
        details: Value::Null,
    })
}

impl ExecutionCommand {
    /// Dispatch the verb and print its response.
    ///
    /// # Errors
    /// Returns client-construction errors and the server's stable error.
    pub async fn dispatch(self) -> Result<ExitCode, WyrdCliError> {
        let client = crate::client::from_global(self.server.as_deref())?;
        let value = run(self.verb, &client)
            .await
            .map_err(|source| WyrdCliError::Server { source })?;
        print_json(&value).map(|()| ExitCode::SUCCESS)
    }
}
