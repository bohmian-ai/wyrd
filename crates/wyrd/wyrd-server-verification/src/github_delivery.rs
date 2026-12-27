//! GitHub delivery of one `pull_request` execution: its one Check and its
//! one `COMMENT` review, rendered from retained evidence by
//! [`Presentation::render`].
//!
//! Delivery runs in the background once the runner settles or parks an
//! execution, and again for every current PR execution when the server
//! starts. It reads only the execution's accepted state, its selected
//! result and the extraction its source was pinned by; it never recomputes
//! verification and never changes the verdict.
//!
//! GitHub REST has no idempotency key, so every write is lookup-before-
//! create: the Check is found by name, head and `external_id` and updated in
//! place, the review by its execution marker and never created twice once
//! found. A waiting delivery only creates the Check and never updates an
//! existing one, so a completed Check never returns to `in_progress`. After an unanswered write the next attempt looks up again first.
//! A write whose answer is lost and which is not visible yet may land twice;
//! that rare duplicate is accepted. Before each lookup, and again
//! between its answer and the write, the repository's current access and the
//! PR's current generation are checked: an execution whose access was removed or whose generation was superseded is
//! recorded `skipped` and never written again.
//!
//! On a queue that selects progress, one outcome is recorded per selected
//! pair in the private `bifrost.verification.execution_history`, under the
//! identity of [`outcomes`], where it selects nothing and is read in the same
//! statement as the history it presents. Everything below holds there too.
//!
//! One outcome is recorded per accepted state revision as a `github_delivery`
//! row of `bifrost.verification.execution_events`, under a batch id derived
//! from the event, execution and revision, so a re-park at the same revision
//! delivers nothing and the first recorded outcome is final. Cancellation
//! settles only the queue row and writes no revision, so a cancelled
//! execution's outcome is a separate `github_delivery_cancelled` row at the
//! same revision: cancelling delivers once more and updates the Check to
//! `cancelled`. Public cancellation starts that delivery; a principal
//! revocation's is delivered by restart recovery. Inspection reads the
//! outcome the current status and revision need; without one it is
//! `pending`.

pub(crate) mod outcomes;

use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use bifrost_oracle::tables::DomainTable;
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::verification::ExecutionEventsTable;
use chrono::Utc;
use secrecy::SecretString;
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_queue::variant::EncodedVariant;
use wyrd_spec::DataTenantId;
use wyrd_spec::envelope::Spec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_spec::verification::execution::{
    GithubDelivery, GithubDeliveryReason, GithubDeliveryStatus, PullRequestActivation, StepResult,
};
use wyrd_spec::verification::report::{ReportSelection, ReportSource, select_report};
use wyrd_sql::queries::cards::get_card_by_uid;
use wyrd_sql::queries::verifier_executions::{PullRequestKey, VerifierExecutionQueue};

use self::outcomes::Outcome;
use crate::control::service::{Presented, VerificationControl};
use crate::domain_state::VerificationState;
use crate::history::HISTORY_TABLE;
use crate::inputs::InputResolver;
use crate::state::STATE_TABLE;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_github::app::{DeliveryFailure, GithubApp};
use wyrd_server_github::presentation::retained_extraction;
use wyrd_server_github::presentation::{
    CheckRun, Completed, Presentation, Review, Settled, review_marker,
};
use wyrd_server_outbox::{ScribeTable, ScribeWrite};

/// The `event` of a delivery outcome row.
const EVENT: &str = "github_delivery";

/// The `event` of a cancelled execution's delivery outcome row.
const CANCELLED_EVENT: &str = "github_delivery_cancelled";

/// Attempts of one Check or review write, and of one whole delivery whose
/// reads are unavailable.
const ATTEMPTS: u32 = 5;

/// Wait after the first unavailable attempt; doubles after each later one.
const BACKOFF: Duration = Duration::from_secs(1);

/// How long recording an outcome may wait for its Scribe acknowledgement.
const RECORD_DEADLINE: Duration = Duration::from_secs(30);

/// How long restart recovery waits before scanning again after a failed
/// scan.
const RECOVERY_RETRY: Duration = Duration::from_secs(60);

/// The schema every outcome row shares: the table's fields, then the
/// workload, subject, and run columns Scribe attributes rows by.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = ExecutionEventsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// Why one delivery attempt did not finish.
enum Halt {
    /// Stop without writing again, recording this reason as `skipped`.
    Skipped(GithubDeliveryReason),
    /// Stop, recording this reason as `failed`.
    Failed(GithubDeliveryReason),
    /// Try again after the failure's wait.
    Again(DeliveryFailure),
}

impl From<DeliveryFailure> for Halt {
    /// A refusal fails delivery for good; every other failure is tried
    /// again.
    fn from(failure: DeliveryFailure) -> Self {
        match failure {
            DeliveryFailure::Refused(status) => {
                tracing::warn!(status, "GitHub refused a delivery write");
                Self::Failed(GithubDeliveryReason::GithubRefused)
            }
            failure => Self::Again(failure),
        }
    }
}

/// One GitHub write of a delivery.
#[derive(Clone, Copy)]
enum Write<'p> {
    /// The execution's Check, updated in place once found.
    Check(&'p CheckRun),
    /// The execution's review, created only while none carries its marker.
    Review(&'p Review),
}

/// The one change a [`Write`]'s lookup found GitHub still needs.
enum Mutation<'p> {
    /// Create the Check, which GitHub does not hold.
    CreateCheck(&'p CheckRun),
    /// Update the Check found under this id in place.
    UpdateCheck(u64, &'p CheckRun),
    /// Create the review, whose marker no review carries.
    CreateReview(&'p Review),
}

impl<'p> Write<'p> {
    /// Look the write's target up with `token`, for `execution_id` on PR
    /// `number` of `repository`, and answer the change it still needs;
    /// `None` when it is already there. A waiting Check is only created,
    /// never updated. Changes nothing on GitHub.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of the lookup.
    async fn needed(
        self,
        app: &GithubApp,
        token: &SecretString,
        execution_id: ExecutionId,
        (repository, number): (u64, u64),
    ) -> Result<Option<Mutation<'p>>, DeliveryFailure> {
        Ok(match self {
            Self::Check(check) => {
                let external = execution_id.to_string();
                let found = app
                    .check_runs(token, repository, &check.head_sha, &check.name)
                    .await?
                    .into_iter()
                    .find(|run| run.external_id.as_deref() == Some(external.as_str()));
                match found {
                    // Waiting only creates the Check: an update could land
                    // after a terminal one and set it back to in_progress.
                    Some(_) if check.status != "completed" => None,
                    Some(run) => Some(Mutation::UpdateCheck(run.id, check)),
                    None => Some(Mutation::CreateCheck(check)),
                }
            }
            Self::Review(review) => {
                let marker = review_marker(execution_id);
                let bodies = app.review_bodies(token, repository, number).await?;
                (!bodies.iter().any(|body| body.contains(&marker)))
                    .then_some(Mutation::CreateReview(review))
            }
        })
    }
}

impl Mutation<'_> {
    /// Make the change on PR `number` of `repository` with `token`.
    ///
    /// Dropping the future after the change was sent does not undo it; the
    /// next attempt's lookup finds whatever landed.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of the change.
    async fn send(
        self,
        app: &GithubApp,
        token: &SecretString,
        (repository, number): (u64, u64),
    ) -> Result<(), DeliveryFailure> {
        match self {
            Self::CreateCheck(check) => app
                .create_check_run(token, repository, check)
                .await
                .map(drop),
            Self::UpdateCheck(id, check) => {
                app.update_check_run(token, repository, id, check).await
            }
            Self::CreateReview(review) => {
                app.create_review(token, repository, number, review).await
            }
        }
    }
}

/// One tenant's GitHub delivery.
pub struct GithubDeliveries<'a> {
    /// Process state: the App, the queue, the Scribe outbox and fences.
    app: &'a VerificationState,
    /// The tenant delivered for.
    tenant: DataTenantId,
}

impl<'a> GithubDeliveries<'a> {
    /// `tenant`'s delivery through `app`.
    pub(crate) const fn new(app: &'a VerificationState, tenant: DataTenantId) -> Self {
        Self { app, tenant }
    }

    /// Deliver `tenant`'s execution `execution_id` in the background,
    /// retrying a delivery whose reads are unavailable a bounded number of
    /// times. Does nothing when this server has no GitHub App.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime.
    pub(crate) fn spawn(app: VerificationState, tenant: DataTenantId, execution_id: ExecutionId) {
        if app.github.is_none() {
            return;
        }
        tokio::spawn(async move {
            GithubDeliveries::new(&app, tenant)
                .deliver_retried(execution_id)
                .await;
        });
    }

    /// Deliver what [`Self::deliver_missing`] finds once, retrying the scan
    /// until it succeeds, then idle until `shutdown`: a supervised worker runs
    /// until shutdown.
    pub async fn recover(app: VerificationState, shutdown: CancellationToken) {
        while let Err(error) = Self::deliver_missing(&app, &shutdown).await {
            tracing::warn!(%error, "GitHub delivery recovery scan failed; retrying");
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(RECOVERY_RETRY) => {}
            }
        }
        shutdown.cancelled().await;
    }

    /// Deliver every current PR execution of every tenant that has no
    /// outcome for its current state, and return once each was tried or
    /// `shutdown` ended the scan between two. Does nothing without an
    /// operator pool.
    ///
    /// # Errors
    /// Returns the registry error of listing the tenants or their executions;
    /// a delivery that fails is logged, not returned.
    // ponytail: one execution at a time; bound a concurrent pool if restart backlogs grow.
    pub async fn deliver_missing(
        app: &VerificationState,
        shutdown: &CancellationToken,
    ) -> Result<(), WyrdError> {
        let Some(operator) = app.postgres.operator_pool() else {
            return Ok(());
        };
        let queue = VerifierExecutionQueue::default();
        let tenants = queue
            .tenants_with_pull_requests(&operator)
            .await
            .map_err(registry_db_error)?;
        for tenant in tenants {
            let mut conn = app.registry_tenant_conn(tenant).await?;
            let executions = queue
                .current_pull_request_executions(&mut conn)
                .await
                .map_err(registry_db_error)?;
            conn.commit().await.map_err(registry_db_error)?;
            for execution_id in executions {
                if shutdown.is_cancelled() {
                    return Ok(());
                }
                GithubDeliveries::new(app, tenant)
                    .deliver_retried(execution_id)
                    .await;
            }
        }
        Ok(())
    }

    /// [`Self::deliver`], tried again with backoff while it fails.
    async fn deliver_retried(&self, execution_id: ExecutionId) {
        let mut wait = BACKOFF;
        for attempt in 1..=ATTEMPTS {
            match Box::pin(self.deliver(execution_id)).await {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(%execution_id, attempt, %error, "GitHub delivery could not run");
                }
            }
            tokio::time::sleep(wait).await;
            wait = wait.saturating_mul(2);
        }
    }

    /// Deliver the current state of `execution_id` unless an outcome is
    /// already recorded for it, then record the outcome.
    ///
    /// Only a settled or waiting `pull_request` execution is delivered;
    /// anything else returns at once.
    ///
    /// # Errors
    /// Returns the read errors of [`VerificationControl::presented`] and
    /// [`Self::recorded`], a registry error when the Verifier cannot be
    /// read, and `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when the
    /// outcome is not acknowledged.
    #[tracing::instrument(skip(self), fields(tenant = %self.tenant))]
    pub(crate) async fn deliver(&self, execution_id: ExecutionId) -> Result<(), WyrdError> {
        let Some(presented) = VerificationControl::new(self.app)
            .presented(self.tenant, execution_id)
            .await?
        else {
            return Ok(());
        };
        if matches!(
            presented.status,
            VerificationExecutionStatus::Pending
                | VerificationExecutionStatus::Retrying
                | VerificationExecutionStatus::Running
        ) {
            return Ok(());
        }
        if presented.key.is_none() {
            let records = InputResolver::new(&presented.query, None);
            let recorded = self
                .recorded(&records, execution_id, presented.revision, presented.status)
                .await?;
            if recorded.is_some() {
                return Ok(());
            }
        }
        let (presentation, report) = self.render(execution_id, &presented).await?;
        let delivery = match self.send(execution_id, &presented, &presentation).await {
            Ok(()) => GithubDelivery {
                status: GithubDeliveryStatus::Delivered,
                reason: presentation.report_error,
                problems: presentation.problems,
            },
            Err(Halt::Skipped(reason)) => GithubDelivery {
                status: GithubDeliveryStatus::Skipped,
                reason: Some(reason),
                problems: Vec::new(),
            },
            Err(Halt::Failed(reason)) => GithubDelivery {
                status: GithubDeliveryStatus::Failed,
                reason: Some(reason),
                problems: presentation.problems,
            },
            Err(Halt::Again(_)) => GithubDelivery {
                status: GithubDeliveryStatus::Failed,
                reason: Some(GithubDeliveryReason::GithubUnavailable),
                problems: presentation.problems,
            },
        };
        tracing::info!(%execution_id, status = ?delivery.status, reason = ?delivery.reason, "GitHub delivery recorded");
        self.record(execution_id, &presented, delivery, report)
            .await
    }

    /// The outcome recorded for `execution_id` in `status` at `revision`,
    /// read through `records`: a cancelled execution's own outcome, else its
    /// revision's; `None` while none is recorded.
    ///
    /// Reads come only from Bifrost. An outcome Scribe accepted but no query
    /// sees yet is `None` here: delivery runs again, its lookup-before-create
    /// updates the same Check and review, and recording the outcome again is
    /// absorbed, or refused when different, under the outcome's batch id, so
    /// the first recorded outcome stays final.
    ///
    /// # Errors
    /// Returns the query error, or an internal error when the row is
    /// malformed.
    pub(crate) async fn recorded(
        &self,
        records: &InputResolver<'_>,
        execution_id: ExecutionId,
        revision: i64,
        status: VerificationExecutionStatus,
    ) -> Result<Option<GithubDelivery>, WyrdError> {
        records
            .delivery(execution_id, revision, event(status))
            .await
    }

    /// What `presented` shows on GitHub: a completed execution's report is
    /// selected from its final step results against its Verifier and
    /// rendered against the extraction among them. With it, which of those
    /// results holds the report, when exactly one does.
    ///
    /// # Errors
    /// Returns a registry error when the Verifier cannot be read.
    async fn render(
        &self,
        execution_id: ExecutionId,
        presented: &Presented,
    ) -> Result<(Presentation, Option<ReportSource>), WyrdError> {
        let mut conn = self.app.registry_tenant_conn(self.tenant).await?;
        let verifier = get_card_by_uid(&mut conn, &presented.queued.verifier_card_uid).await?;
        conn.commit().await.map_err(registry_db_error)?;
        let name = format!("wyrd/{}", verifier.name);
        let (verdict, steps): (_, &[StepResult]) = match &presented.outcome {
            Some((verdict, steps)) => (Some(*verdict), steps),
            None => (None, &[]),
        };
        let selection = match &verifier.spec {
            Spec::Verifier(spec) => select_report(spec, steps),
            _ => ReportSelection::None,
        };
        let extraction = retained_extraction(steps).map(|(_, extraction)| extraction);
        let presentation = Presentation::render(
            &name,
            execution_id,
            &presented.activation.head.sha,
            Settled {
                status: presented.status,
                verdict,
            },
            &presented.waiting,
            Some(Completed {
                selection: &selection,
                extraction: extraction.as_ref(),
            }),
        );
        let report = match selection {
            ReportSelection::One { source, .. } | ReportSelection::Invalid { source, .. } => {
                Some(source)
            }
            ReportSelection::None | ReportSelection::Ambiguous { .. } => None,
        };
        Ok((presentation, report))
    }

    /// Put `presentation` on GitHub: the Check, then the review when there
    /// is one, each lookup-before-create.
    ///
    /// # Errors
    /// Returns the [`Halt`] that stopped delivery.
    async fn send(
        &self,
        execution_id: ExecutionId,
        presented: &Presented,
        presentation: &Presentation,
    ) -> Result<(), Halt> {
        let activation = &presented.activation;
        self.attempt(execution_id, activation, Write::Check(&presentation.check))
            .await?;
        match &presentation.review {
            Some(review) => {
                self.attempt(execution_id, activation, Write::Review(review))
                    .await
            }
            None => Ok(()),
        }
    }

    /// Make `write` on the PR of `activation` at most [`ATTEMPTS`] times,
    /// each through [`Self::write_once`], waiting out each cooldown or
    /// backoff between them.
    ///
    /// Dropping the future mid-attempt leaves any write already sent in
    /// place and records nothing; a later delivery looks it up first.
    ///
    /// # Errors
    /// Returns [`Halt::Skipped`] once access or generation is gone,
    /// [`Halt::Failed`] on a refusal, and the last [`Halt::Again`] once
    /// every attempt was unavailable.
    async fn attempt(
        &self,
        execution_id: ExecutionId,
        activation: &PullRequestActivation,
        write: Write<'_>,
    ) -> Result<(), Halt> {
        let app = self
            .app
            .github
            .as_deref()
            .ok_or(Halt::Skipped(GithubDeliveryReason::AccessRemoved))?;
        let repository = repository(activation)?;
        let mut wait = BACKOFF;
        let mut last = DeliveryFailure::Unavailable;
        for _ in 0..ATTEMPTS {
            let failure = match self
                .write_once(app, execution_id, activation, repository, write)
                .await
            {
                Ok(()) => return Ok(()),
                Err(Halt::Again(failure)) => failure,
                Err(halt) => return Err(halt),
            };
            let pause = if let DeliveryFailure::Cooldown(cooldown) = failure {
                cooldown
            } else {
                let pause = wait;
                wait = wait.saturating_mul(2);
                pause
            };
            last = failure;
            tokio::time::sleep(pause).await;
        }
        Err(Halt::Again(last))
    }

    /// Make `write` once on the PR of `activation` in `repository`, unless
    /// its lookup finds it already there.
    ///
    /// Access and generation are checked before the lookup and again after
    /// it, each time with a fresh token: GitHub may take any time to answer
    /// a lookup, and what was allowed before it may no longer be. No database
    /// lock is held across a GitHub request, so a change that commits once
    /// the write is on its way does not stop it.
    ///
    /// # Errors
    /// Returns the [`Halt`] of [`Self::allowed`], of the lookup or of the
    /// write.
    async fn write_once(
        &self,
        app: &GithubApp,
        execution_id: ExecutionId,
        activation: &PullRequestActivation,
        repository: u64,
        write: Write<'_>,
    ) -> Result<(), Halt> {
        let pull = (repository, activation.number);
        let token = self.allowed(execution_id, activation, repository).await?;
        let Some(mutation) = write.needed(app, &token, execution_id, pull).await? else {
            return Ok(());
        };
        let token = self.allowed(execution_id, activation, repository).await?;
        Ok(mutation.send(app, &token, pull).await?)
    }

    /// A token for `repository`, the repository of `activation`, minted
    /// only while the tenant still has access to it and `execution_id` is
    /// still a member of its PR's current, active generation.
    ///
    /// # Errors
    /// Returns [`Halt::Skipped`] with `access_removed` or `superseded`, and
    /// [`Halt::Again`] when either cannot be read now.
    async fn allowed(
        &self,
        execution_id: ExecutionId,
        activation: &PullRequestActivation,
        repository: u64,
    ) -> Result<SecretString, Halt> {
        let again = |error: &dyn std::fmt::Display| {
            tracing::warn!(%error, "GitHub delivery access or generation cannot be read now");
            Halt::Again(DeliveryFailure::Unavailable)
        };
        let token = match self
            .app
            .github_connections()
            .installation_token(self.tenant, repository)
            .await
        {
            Ok(token) => token,
            Err(
                WyrdError::GithubNotConfigured { .. }
                | WyrdError::GithubNotConnected { .. }
                | WyrdError::GithubRepositoryInaccessible { .. },
            ) => return Err(Halt::Skipped(GithubDeliveryReason::AccessRemoved)),
            Err(error) => return Err(again(&error)),
        };
        let mut conn = self
            .app
            .registry_tenant_conn(self.tenant)
            .await
            .map_err(|error| again(&error))?;
        let history = VerifierExecutionQueue::default()
            .lock_pull_request(
                &mut conn,
                PullRequestKey {
                    host: &activation.host,
                    repository_id: &activation.repository_id,
                    number: activation.number,
                },
            )
            .await
            .map_err(|error| again(&error))?;
        conn.commit().await.map_err(|error| again(&error))?;
        let current = history.current.is_some_and(|generation| {
            !generation.deactivated
                && generation
                    .executions
                    .iter()
                    .any(|execution| execution.execution_id == execution_id)
        });
        if !current {
            return Err(Halt::Skipped(GithubDeliveryReason::Superseded));
        }
        Ok(token)
    }

    /// Record `delivery` as the outcome of `presented`'s current state, of
    /// the report at `report`, and wait for its Scribe acknowledgement. A second record of the same
    /// revision is absorbed or refused by its batch fence; the first stays.
    ///
    /// Once staged, the row is flushed even when this future is dropped or
    /// times out waiting; a delivery that then runs again finds it through
    /// its fence or is absorbed by it.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when the outcome
    /// gets no reserved slot or is not acknowledged in time, and an internal
    /// error when its row cannot be built.
    async fn record(
        &self,
        execution_id: ExecutionId,
        presented: &Presented,
        delivery: GithubDelivery,
        report: Option<ReportSource>,
    ) -> Result<(), WyrdError> {
        let (table, name, batch, row) = if let Some(own) = presented.key {
            let outcome = Outcome {
                delivery,
                result_id: presented.queued.result_id,
                report,
            };
            let row = own
                .row(&outcome, &presented.queued.card_uid)
                .map_err(|error| WyrdError::internal(format!("delivery row: {error}")))?;
            (
                ScribeTable::ExecutionHistory,
                HISTORY_TABLE,
                own.batch(),
                row,
            )
        } else {
            (
                ScribeTable::ExecutionEvents,
                STATE_TABLE,
                key(event(presented.status), execution_id, presented.revision),
                row(execution_id, presented, &delivery)?,
            )
        };
        let writer = || {
            WyrdError::from(BifrostError::WriterUnavailable {
                table: name.to_owned(),
            })
        };
        let deadline = Instant::now() + RECORD_DEADLINE;
        let slot = self
            .app
            .bifrost
            .scribe_outbox()
            .reserve_until(1, deadline)
            .await
            .map_err(|_| writer())?;
        let (sender, acked) = oneshot::channel();
        slot.stage(
            self.tenant,
            ScribeWrite::Fenced {
                table,
                batch,
                row,
                attribution: presented.queued.attribution,
                activity: None,
                acked: Mutex::new(Some(sender)),
            },
        );
        match tokio::time::timeout_at(deadline.into(), acked).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(writer()),
        }
    }
}

/// What inspection reports while no outcome is visible.
pub(crate) const fn undelivered() -> GithubDelivery {
    GithubDelivery {
        status: GithubDeliveryStatus::Pending,
        reason: None,
        problems: Vec::new(),
    }
}

/// The outcome event of an execution in `status`: a cancelled execution
/// has its own, apart from its revision's.
fn event(status: VerificationExecutionStatus) -> &'static str {
    if status == VerificationExecutionStatus::Cancelled {
        CANCELLED_EVENT
    } else {
        EVENT
    }
}

/// The batch identity of the `event` outcome of `execution`'s state at
/// `revision`, apart from every state revision's and the other event's.
fn key(event: &str, execution: ExecutionId, revision: i64) -> Uuid {
    let digest = Sha256::new()
        .chain_update(event.as_bytes())
        .chain_update(execution.as_uuid().as_bytes())
        .chain_update(revision.to_be_bytes())
        .finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// The numeric GitHub repository id of `activation`.
///
/// # Errors
/// Returns [`Halt::Skipped`] with `access_removed` for an id that is not
/// numeric, which no GitHub repository has.
fn repository(activation: &PullRequestActivation) -> Result<u64, Halt> {
    activation
        .repository_id
        .as_str()
        .parse()
        .map_err(|_| Halt::Skipped(GithubDeliveryReason::AccessRemoved))
}

/// `delivery` as the outcome row of `presented`'s current state.
///
/// # Errors
/// Returns an internal error when a value does not fit its column.
fn row(
    execution_id: ExecutionId,
    presented: &Presented,
    delivery: &GithubDelivery,
) -> Result<StagedRow, WyrdError> {
    let text = |value: serde_json::Value| value.as_str().map(str::to_owned);
    let status = text(serde_json::json!(delivery.status));
    let reason = delivery
        .reason
        .and_then(|reason| text(serde_json::json!(reason)));
    let mut value = if delivery.problems.is_empty() {
        None
    } else {
        Some(
            EncodedVariant::from_serialize(&delivery.problems)
                .map_err(|violation| WyrdError::from(violation.into_error("value", 0)))?,
        )
    };
    let (event_id, execution, verifier, subject) = (
        Uuid::now_v7().to_string(),
        execution_id.to_string(),
        presented.queued.verifier_card_uid.to_string(),
        presented.queued.card_uid.to_string(),
    );
    let cells = SCHEMA
        .fields()
        .iter()
        .map(|field| match field.name().as_str() {
            "event_id" => Cell::text(Some(event_id.as_str())),
            "execution_id" => Cell::text(Some(execution.as_str())),
            "sequence" => Cell::Int(Some(presented.revision)),
            "event" => Cell::text(Some(event(presented.status))),
            "status" => Cell::text(status.as_deref()),
            "verifier_card_uid" => Cell::text(Some(verifier.as_str())),
            // The execution's subject, the row's trusted read parent.
            "subject_card_uid" => Cell::text(Some(subject.as_str())),
            "reason" => Cell::text(reason.as_deref()),
            "value" => Cell::Variant(value.take()),
            "occurred_at" => Cell::Micros(Some(Utc::now().timestamp_micros())),
            "item_index" | "iteration_index" | "attempt" | "size_bytes" | "file_count" => {
                Cell::Int(None)
            }
            // Shared dimensions and the workload, subject, and run columns.
            _ => Cell::text(None::<&str>),
        })
        .collect();
    StagedRow::new(Arc::clone(&SCHEMA), cells)
        .map_err(|error| WyrdError::internal(format!("delivery row: {error}")))
}

/// Unit proofs of outcome identity.
#[cfg(test)]
mod tests {
    use wyrd_spec::ids::ExecutionId;

    use super::{CANCELLED_EVENT, EVENT, key};

    /// Proves an outcome's batch identity is stable for one event,
    /// execution and revision and differs for another of any of them.
    ///
    /// # Panics
    /// Panics when two identities that must match differ, or two that must
    /// differ match.
    #[test]
    fn outcome_identity_is_per_event_execution_and_revision() {
        let execution = ExecutionId::new_v7();
        assert_eq!(key(EVENT, execution, 3), key(EVENT, execution, 3));
        assert_ne!(key(EVENT, execution, 3), key(EVENT, execution, 4));
        assert_ne!(key(EVENT, execution, 3), key(CANCELLED_EVENT, execution, 3));
        assert_ne!(
            key(EVENT, execution, 3),
            key(EVENT, ExecutionId::new_v7(), 3)
        );
    }
}
