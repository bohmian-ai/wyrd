//! Inspection and cancellation of executions.
//!
//! Where the queue selects progress, a published end is read alone and only
//! an execution without one asks its queue row; see
//! [`VerificationControl::selected`]. Elsewhere,
//! inspection reads a queued execution from its accepted state, with or
//! without a queue row, and a direct execution, which has no state, from its
//! published `direct` input record and result. The Verifier is the queue
//! row's while one exists, else the one the state or the direct result
//! recorded. A read authorizes `executions:read` on the execution's trusted
//! parent before anything is returned, so a grant scoped to one Card family
//! inspects only its executions, and deleting a Card never hides the
//! history retained under it. Invocation and publication history is queued-only: a
//! direct execution has none and those reads answer not found. Cancellation
//! needs the queue row and authorizes `verifier:run` on its Verifier. An
//! absent or other-tenant execution is the same not-found.
//! Invocation and publication pages read the execution's accepted state at a
//! cut their first page fixes, so a listing neither skips nor repeats entries
//! while the execution progresses, and never returns publication content. A
//! state that cannot be read now is unavailable, never empty.

use base64::Engine as _;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_runtime::permission::{Action, PermissionScope, Resource};
use wyrd_spec::error::WyrdError;

use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::ids::{ApprovalId, ExecutionId, SlotName, VerificationResultId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::storage::{DownloadInitResponse, StorageBackendKind};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::execution::{
    ApprovalOccurrenceState, ApprovalReceipt, ApprovalStatus, CancelExecutionResponse,
    EXECUTION_PAGE_DEFAULT, EXECUTION_PAGE_MAX, ExecutionInvocation, ExecutionPageQuery,
    GithubDelivery, HistoryProjection, InputDeclaration, InvocationPage, InvocationProgress,
    InvocationSettlement, OutcomeDetails, Publication, PublicationContent, PublicationFile,
    PublicationPage, PublicationSelector, PublicationSummary, PullRequestActivation, Speculation,
    StepResult,
};
use wyrd_spec::verification::state::{
    AcceptedPublication, ExecutionIdentity, ExecutionState, InvocationRecord, RecordedApproval,
};
use wyrd_spec::verification::{
    PublicationName, TaskId, VerificationError, VerificationExecutionStatus, VerificationVerdict,
};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::cards::get_card_for_reconciliation;
use wyrd_sql::queries::verifier_executions::ExecutionStatus;
use wyrd_storage::error::StorageError;
use wyrd_storage::tenant_path::ValidatedPath;

use super::{GET_EXECUTION, HISTORY_TABLES, RECORD_TABLES, VerificationControl};
use crate::approvals::ApprovalDecisions;
use crate::cache::exact_ref;
use crate::github_delivery::outcomes::OutcomeKey;
use crate::github_delivery::{GithubDeliveries, undelivered};
use crate::hosted::publications::published_object;
use crate::inputs::{DirectResult, InputOrigin, InputResolver};
use crate::published::{Found, Published, PublishedReader, Summary};
use crate::state;
use vala_verify::StateError;
use vala_verify_history::{
    Admission, Disposition, Footprint, GroupSelector, History, HistoryError, Terminal,
};
use wyrd_runtime::resources::ByteCharge;
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_outbox::ScribeWrite;
use wyrd_server_registry::storage::inventory::ObjectInventory;
use wyrd_server_registry::storage::routes::minting_storage_caller;

/// Audit operation of an invocation page read.
const LIST_INVOCATIONS: &str = "verification.execution.invocations";

/// Audit operation of a publication page read.
const LIST_PUBLICATIONS: &str = "verification.execution.publications";

/// Audit operation of one publication read.
const READ_PUBLICATION: &str = "verification.execution.publication";

/// Audit operation of one publication file download plan.
const DOWNLOAD_PUBLICATION: &str = "verification.execution.publication.download";

/// Audit operation of one publication file's local bytes.
const READ_PUBLICATION_CONTENT: &str = "verification.execution.publication.content";

/// Audit operation of one execution input file download.
const DOWNLOAD_INPUT: &str = "verification.execution.input.download";

/// Result of downloading an execution's [`InputDeclaration::File`] input:
/// either a direct local byte stream or a presigned cloud redirect URL.
pub(crate) enum InputDownload {
    /// Local storage backend byte stream and exact byte length.
    Stream {
        /// Byte stream of the stored file.
        stream: BoxStream<'static, Result<Bytes, StorageError>>,
        /// Exact length in bytes.
        len: u64,
    },
    /// Presigned download URL on cloud storage backends.
    Redirect(String),
}

/// Audit operation of a cancellation.
const CANCEL: &str = "verification.execution.cancel";

/// Longest cursor accepted, in bytes.
const CURSOR_MAX_BYTES: usize = 2048;

/// The position a page resumes at, bound to its tenant, execution, and
/// listing.
#[derive(Serialize, Deserialize)]
struct Cursor {
    /// Tenant the listing was read in.
    t: Uuid,
    /// Execution listed.
    e: Uuid,
    /// The listing: `invocations` or `publications`.
    l: String,
    /// The listing's cut.
    c: i64,
    /// Sequence of the last entry returned.
    a: i64,
}

/// Where a page of one listing starts.
#[derive(Debug, Clone, Copy)]
struct PagePosition {
    /// The listing's cut: the state sequence its first page saw.
    through: i64,
    /// The sequence of the last entry already returned; `0` before any.
    after: i64,
}

/// The validation refusal naming `field`.
fn invalid(message: &str, field: &str) -> WyrdError {
    WyrdError::Validation {
        message: message.to_owned(),
        details: serde_json::json!({ "field": field }),
    }
}

/// The page size and resume position `query` asks for in `listing` of
/// `execution` in `tenant`; `None` starts a new listing.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a limit outside 1–200 or a cursor
/// that is empty, oversized, malformed, or bound to another tenant,
/// execution, or listing.
fn position(
    query: &ExecutionPageQuery,
    tenant: Uuid,
    execution: ExecutionId,
    listing: &str,
) -> Result<(u32, Option<PagePosition>), WyrdError> {
    let limit = query.limit.unwrap_or(EXECUTION_PAGE_DEFAULT);
    if !(1..=EXECUTION_PAGE_MAX).contains(&limit) {
        return Err(invalid("limit must be between 1 and 200", "limit"));
    }
    let position = query
        .cursor
        .as_deref()
        .map(|raw| {
            (!raw.is_empty() && raw.len() <= CURSOR_MAX_BYTES)
                .then(|| {
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(raw)
                        .ok()
                })
                .flatten()
                .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
                .filter(|cursor| {
                    cursor.t == tenant && cursor.e == execution.as_uuid() && cursor.l == listing
                })
                .map(|cursor| PagePosition {
                    through: cursor.c,
                    after: cursor.a,
                })
                .ok_or_else(|| invalid("cursor is not a continuation of this listing", "cursor"))
        })
        .transpose()?;
    Ok((limit, position))
}

/// Keep at most `limit` of the `entries` of a listing at `position`, or at a
/// new cut of `state` when `None`, and the cursor continuing after them when
/// more remain.
fn page<T>(
    entries: impl IntoIterator<Item = (i64, T)>,
    state: &ExecutionState,
    position: Option<PagePosition>,
    limit: u32,
    tenant: Uuid,
    execution: ExecutionId,
    listing: &str,
) -> (Vec<T>, Option<String>) {
    let position = position.unwrap_or(PagePosition {
        through: state.sequence,
        after: 0,
    });
    let through = position.through;
    let limit = limit as usize;
    let mut entries: Vec<_> = entries
        .into_iter()
        .filter(|(sequence, _)| *sequence > position.after && *sequence <= through)
        .take(limit + 1)
        .collect();
    let more = entries.len() > limit;
    entries.truncate(limit);
    let next_cursor = entries.last().filter(|_| more).map(|(after, _)| {
        let cursor = Cursor {
            t: tenant,
            e: execution.as_uuid(),
            l: listing.to_owned(),
            c: through,
            a: *after,
        };
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&cursor).unwrap_or_default())
    });
    (
        entries.into_iter().map(|(_, entry)| entry).collect(),
        next_cursor,
    )
}

/// One invocation attempt's public progress, with the disposition `state`
/// recorded for its step.
fn invocation(state: &ExecutionState, entry: InvocationRecord) -> ExecutionInvocation {
    let (progress, reason) = match entry.settlement {
        None => (InvocationProgress::Started, None),
        Some(InvocationSettlement::Action { result, .. }) => (
            InvocationProgress::Action {
                status: result.status,
            },
            result.reason,
        ),
        Some(InvocationSettlement::Requirement { result }) => (
            InvocationProgress::Requirement {
                outcome: result.result.outcome,
            },
            Some(result.result.reason),
        ),
    };
    ExecutionInvocation {
        speculation: state.speculation(&entry.producer.step_id),
        producer: entry.producer,
        progress,
        reason,
    }
}

/// One execution's inspected status from its accepted `state`, its queue
/// row's status while one exists, whether it is published direct work, and
/// whether an approval it reached is still undecided; see
/// [`Retained::status`].
///
/// A selected outcome reads as completed only once its queue row commits
/// completion, in the transaction that also records its Operator
/// dispatches, so a caller never sees `completed` with dispatches still to
/// come; with no queue row the selection alone completes it.
fn execution_status(
    state: &ExecutionState,
    queued: Option<VerificationExecutionStatus>,
    direct: bool,
    undecided: bool,
) -> VerificationExecutionStatus {
    if direct {
        return VerificationExecutionStatus::Completed;
    }
    if state.terminal.is_some() {
        return queued.unwrap_or(VerificationExecutionStatus::Completed);
    }
    if let Some(failure) = &state.failure {
        return failure.status;
    }
    queued.map_or(
        VerificationExecutionStatus::Running,
        |status| match status {
            VerificationExecutionStatus::Pending | VerificationExecutionStatus::Retrying
                if !state.waiting.is_empty() || undecided =>
            {
                VerificationExecutionStatus::Waiting
            }
            status => status,
        },
    )
}

/// One execution as an authorized inspection read it.
pub(super) struct Retained {
    /// Its queue row, while one exists.
    pub(super) queued: Option<ExecutionStatus>,
    /// Its accepted revision; 0 before any.
    pub(super) revision: i64,
    /// Its accepted state.
    pub(super) state: ExecutionState,
    /// The record reader it was read through.
    pub(super) query: wyrd_server_bifrost::AuthorizedQueryRunner,
    /// A direct execution's published result and exact identity; `None` for
    /// a queued execution, whose `state` holds both.
    pub(super) direct: Option<(VerificationResultId, ExecutionIdentity)>,
    /// The accepted decision of each approval occurrence `state` recorded
    /// that has one.
    pub(super) decisions: BTreeMap<ApprovalId, ApprovalReceipt>,
    /// With no queue row, the terminal status and sanitized error its
    /// newest retained `status` event recorded; `None` while a queue row
    /// exists, for direct work, or when no terminal status is visible.
    pub(super) settled: Option<(VerificationExecutionStatus, Option<VerificationError>)>,
    /// The trusted authorization parent the read was authorized against;
    /// `None` for delivery's own unauthorized read.
    pub(super) parent: Option<CardPermissionScope>,
    /// Where its input and outcome are read from.
    pub(super) source: Source,
    /// With no queue row consulted, what its published summary says of it.
    pub(super) summary: Option<Summary>,
    /// What the state and input of a selected history occupy, charged while
    /// they are held.
    _memory: Option<ByteCharge>,
}

/// Where an inspected execution's input and outcome are read from.
pub(super) enum Source {
    /// Records of their own, read by identity.
    Records,
    /// The selected history, already read with the state.
    History {
        /// The admitted input; `None` when none was activated.
        admission: Option<Box<Admission>>,
        /// The application Run judged, when it named one.
        run_id: Option<RunId>,
        /// The GitHub delivery of a `pull_request` execution, pending while
        /// no outcome of what is selected is visible; `None` for any other.
        delivery: Option<GithubDelivery>,
    },
}

/// One authorized inspection, as it is decided and audited.
struct Inspecting<'c> {
    /// Who asks.
    caller: &'c Caller,
    /// The execution.
    execution_id: ExecutionId,
    /// The audited operation.
    operation: &'c str,
    /// The audited resource.
    resource: String,
    /// `read`, or `approve` for an approval decision.
    action: Action,
}

impl Inspecting<'_> {
    /// Whether nothing is decided, only read.
    fn reading(&self) -> bool {
        self.action == Action::Read
    }
}

impl Retained {
    /// The execution whose row `queued` selects `history`, when it selects
    /// one, as `query` read it, with no approval decision read yet.
    ///
    /// The status and any failure are the row's. An outcome the history
    /// selected is kept only once the row completed with it.
    ///
    /// # Errors
    /// Returns [`StateError::Corrupt`] when the row completed with another
    /// result than its history holds.
    fn of_row(
        queued: ExecutionStatus,
        history: Option<Box<History>>,
        delivery: Option<GithubDelivery>,
        query: AuthorizedQueryRunner,
    ) -> Result<Self, StateError> {
        let (mut revision, mut state, mut admission) = (0, ExecutionState::fresh(), None);
        let mut memory = None;
        if let Some(history) = history {
            revision = history.chain.selected().revision;
            (state, admission) = (history.state, Some(history.admission));
            memory = Some(history.memory);
        }
        state.failure = None;
        if queued.state.status != VerificationExecutionStatus::Completed {
            state.terminal = None;
        } else if state.terminal.as_ref().map(|end| end.result_id) != queued.result_id {
            return Err(StateError::Corrupt(
                "the completed row's result is not the one its history holds".to_owned(),
            ));
        }
        Ok(Self {
            source: Source::History {
                admission: admission.map(Box::new),
                run_id: queued.run_id.clone(),
                delivery: queued
                    .state
                    .pull_request
                    .is_some()
                    .then(|| delivery.unwrap_or_else(undelivered)),
            },
            parent: queued.card_scope.clone(),
            queued: Some(queued),
            revision,
            state,
            query,
            direct: None,
            decisions: BTreeMap::new(),
            settled: None,
            summary: None,
            _memory: memory,
        })
    }

    /// The execution's status: the outcome its state selected, read as
    /// completed once its queue row, if any, commits completion; else the
    /// failure its state retained; else `waiting` for a queued execution parked on deferred inputs or an
    /// undecided approval, else its queue status or, once the queue row is
    /// gone, its retained terminal status, else `running`, since a state
    /// with none of them belongs to work still in flight.
    pub(super) fn status(&self) -> VerificationExecutionStatus {
        execution_status(
            &self.state,
            self.queued
                .as_ref()
                .map(|queued| queued.state.status)
                .or_else(|| self.settled.as_ref().map(|(status, _)| *status)),
            self.direct.is_some(),
            self.undecided(),
        )
    }

    /// The deferred inputs a `waiting` execution is parked for; empty in
    /// every other status.
    pub(super) fn waiting(&self) -> std::collections::BTreeSet<wyrd_spec::ids::SlotName> {
        if self.status() == VerificationExecutionStatus::Waiting {
            self.state.waiting.clone()
        } else {
            std::collections::BTreeSet::new()
        }
    }

    /// Whether the execution is unfinished: pending, retrying, running, or
    /// waiting.
    fn open(&self) -> bool {
        matches!(
            self.status(),
            VerificationExecutionStatus::Pending
                | VerificationExecutionStatus::Retrying
                | VerificationExecutionStatus::Running
                | VerificationExecutionStatus::Waiting
        )
    }

    /// The tasks an unfinished execution holds for deferred inputs not yet
    /// consumed; empty once it ended, however it ended, so a cancelled or
    /// superseded execution never reports a wait its engine left behind.
    pub(super) fn input_waits(&self) -> Vec<wyrd_spec::verification::execution::InputWait> {
        if self.open() {
            self.state.input_waits.clone()
        } else {
            Vec::new()
        }
    }

    /// Whether the execution may have Operator dispatches that were not read
    /// with it: a queue that selects progress reads them by themselves. A
    /// binding's execution gets them in the commit that ends it, so an
    /// unfinished one has none.
    pub(super) fn dispatched(&self) -> bool {
        let bound = self.summary.as_ref().is_none_or(|summary| summary.bound);
        matches!(self.source, Source::History { .. }) && bound && !self.open()
    }

    /// Whether an approval occurrence the execution recorded has no
    /// accepted decision and may still get one.
    fn undecided(&self) -> bool {
        self.state.approvals.iter().any(|recorded| {
            !self.decisions.contains_key(&recorded.approval_id) && !self.withdrawn(recorded)
        })
    }

    /// Whether `recorded` was reached speculatively and its guard then
    /// discarded or blocked the step, so no decision of it is ever used.
    pub(super) fn withdrawn(&self, recorded: &RecordedApproval) -> bool {
        matches!(
            self.state.speculation(&recorded.occurrence.step),
            Speculation::Discarded | Speculation::Blocked
        )
    }

    /// Every approval occurrence the execution recorded, in the order it
    /// reached them, with its accepted decision; an undecided occurrence is
    /// `pending` while the execution is unfinished and its step was not
    /// withdrawn, and otherwise `expired`, with no actor.
    pub(super) fn approvals(&self) -> Vec<ApprovalOccurrenceState> {
        let open = self.open();
        self.state
            .approvals
            .iter()
            .map(|recorded| {
                let decided = self.decisions.get(&recorded.approval_id);
                let occurrence = &recorded.occurrence;
                ApprovalOccurrenceState {
                    approval_id: recorded.approval_id,
                    step_id: occurrence.step.clone(),
                    item: occurrence.item,
                    iteration: occurrence.iteration,
                    message: occurrence.message.clone(),
                    status: match decided {
                        Some(receipt) => receipt.status,
                        None if open && !self.withdrawn(recorded) => ApprovalStatus::Pending,
                        None => ApprovalStatus::Expired,
                    },
                    actor_id: decided.and_then(|receipt| receipt.actor_id),
                    decided_at: decided.and_then(|receipt| receipt.decided_at),
                    reason: decided.and_then(|receipt| receipt.reason.clone()),
                }
            })
            .collect()
    }

    /// The selected result's application Run and outcome decoded as `O`,
    /// with the evidence it judged; `None` without a selected result or while
    /// its records are not visible.
    ///
    /// # Errors
    /// The errors of [`InputResolver::result`], and an internal error when
    /// the recorded outcome does not decode as `O`.
    pub(super) async fn outcome<O: serde::de::DeserializeOwned>(
        &self,
    ) -> Result<Option<(Option<RunId>, O)>, WyrdError> {
        let Source::History {
            admission, run_id, ..
        } = &self.source
        else {
            return match self.result_id() {
                Some(result_id) => {
                    InputResolver::new(&self.query, None)
                        .result(result_id)
                        .await
                }
                None => Ok(None),
            };
        };
        let (Some(selected), Some(admission)) = (&self.state.terminal, admission) else {
            return Ok(None);
        };
        let mut outcome = selected.outcome.clone();
        // A declared input wins over a slot the engine added.
        outcome.evidence.extend(admission.inputs.clone());
        let decoded = serde_json::to_value(outcome).and_then(serde_json::from_value);
        let decoded = decoded.map_err(|error| {
            WyrdError::internal(format!("the recorded outcome is invalid: {error}"))
        })?;
        Ok(Some((run_id.clone(), decoded)))
    }

    /// The selection a group execution was admitted with, where its history
    /// pins it.
    pub(super) fn selection(&self) -> Option<&GroupSelector> {
        match &self.source {
            Source::History {
                admission: Some(admission),
                ..
            } => match &admission.source {
                Some(vala_verify_history::Source::Group(selector)) => Some(selector),
                _ => None,
            },
            _ => None,
        }
    }

    /// Charge `memory` for what [`Self::outcome`] copies of a selected
    /// history: at most two forms of its outcome and declared evidence at once.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when they do not fit now, and
    /// [`StateError::Corrupt`] when they do not encode.
    pub(super) fn charge_outcome(&self, memory: &mut ByteCharge) -> Result<(), StateError> {
        let (
            Some(selected),
            Source::History {
                admission: Some(admission),
                ..
            },
        ) = (&self.state.terminal, &self.source)
        else {
            return Ok(());
        };
        let corrupt = |error: serde_json::Error| StateError::Corrupt(error.to_string());
        let outcome = Footprint::of(&selected.outcome).map_err(corrupt)?;
        let inputs = Footprint::of(&admission.inputs).map_err(corrupt)?;
        memory
            .try_grow(2 * (outcome.decoded + inputs.decoded))
            .map_err(HistoryError::from)?;
        Ok(())
    }

    /// The execution's exact identity, from its state or direct result.
    pub(super) fn identity(&self) -> Option<&ExecutionIdentity> {
        self.state
            .identity
            .as_ref()
            .or(self.direct.as_ref().map(|(_, identity)| identity))
    }

    /// The execution's selected result, from its state or direct result.
    pub(super) fn result_id(&self) -> Option<VerificationResultId> {
        self.state
            .terminal
            .as_ref()
            .map(|selected| selected.result_id)
            .or(self.direct.as_ref().map(|(result_id, _)| *result_id))
    }
}

/// One queued `pull_request` execution as GitHub delivery presents it.
pub(crate) struct Presented {
    /// The PR source it was admitted for.
    pub(crate) activation: PullRequestActivation,
    /// Its accepted revision; 0 before any.
    pub(crate) revision: i64,
    /// Its status, as inspection reports it.
    pub(crate) status: VerificationExecutionStatus,
    /// What a `waiting` execution waits for, one line each; empty otherwise.
    pub(crate) waiting: String,
    /// A completed execution's verdict and final step results.
    pub(crate) outcome: Option<(VerificationVerdict, Vec<StepResult>)>,
    /// Its queue row.
    pub(crate) queued: ExecutionStatus,
    /// The record reader it was read through.
    pub(crate) query: wyrd_server_bifrost::AuthorizedQueryRunner,
    /// Where the queue selects progress, the identity its outcome is
    /// recorded under.
    pub(crate) key: Option<OutcomeKey>,
}

/// The not-found refusal of an execution the caller's tenant does not hold.
pub(super) fn execution_not_found(execution_id: ExecutionId) -> WyrdError {
    WyrdError::VerificationExecutionNotFound {
        message: "no verification execution with this ID in the caller's tenant".to_owned(),
        details: serde_json::json!({ "execution_id": execution_id }),
    }
}

impl<'a> VerificationControl<'a> {
    /// Refuse, and audit the refusal, when `caller` holds no `resource`
    /// grant for `action` at any scope, before anything is read.
    ///
    /// A caller who may never inspect or cancel cannot learn which
    /// execution IDs exist.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without any such grant.
    pub(super) fn require_operation(
        &self,
        caller: &Caller,
        resource_kind: Resource,
        action: Action,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        if caller
            .principal
            .effective_permissions
            .covers_operation(&resource_kind, &action)
        {
            return Ok(());
        }
        let any = Permission {
            resource: resource_kind,
            action,
            scope: PermissionScope::All,
        };
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            &any,
            operation,
            resource,
        )
    }

    /// Open the caller's tenant transaction, read queued `execution_id`, and
    /// authorize Verifier `action` on its Verifier for `operation`.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without the grant,
    /// [`WyrdError::VerificationExecutionNotFound`] when the tenant has no
    /// such queued execution, and a registry error when a read fails.
    async fn authorized(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        action: Action,
        operation: &str,
    ) -> Result<(TenantConn<'a>, ExecutionStatus), WyrdError> {
        let resource = format!("verification.execution:{execution_id}");
        self.require_operation(
            caller,
            Resource::Verifier,
            action.clone(),
            operation,
            &resource,
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let status = self
            .queue
            .execution_status(&mut conn, execution_id)
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| execution_not_found(execution_id))?;
        let verifier = status
            .verifier_scope
            .clone()
            .ok_or_else(|| execution_not_found(execution_id))?;
        let required = Permission {
            resource: Resource::Verifier,
            action,
            scope: PermissionScope::Card(verifier),
        };
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            &required,
            operation,
            &resource,
        )?;
        Ok((conn, status))
    }

    /// Read `execution_id`'s queue row, when it still has one, and its
    /// accepted state and revision as the tenant's SYSTEM principal serving
    /// `caller`, then authorize `operation` before returning either. An
    /// execution with no accepted revision yet has fresh state at revision
    /// 0. `query` is the record reader.
    ///
    /// Inspection passes `read`, which needs `executions:read` on the
    /// execution's trusted parent: the verified Card, which is the
    /// Repository for pull-request work. An approval decision passes
    /// `approve`, which needs `verifier:approve` on the exact Verifier and
    /// then the same parent read. Both scopes come from the registered queue
    /// row Cards, the accepted identity, or the direct result's exact Cards;
    /// an unprovable one is not found.
    ///
    /// Where the queue selects progress, [`Self::selected`] reads it instead.
    ///
    /// An execution with neither a queue row nor accepted state is read as
    /// direct work through its published `direct` result and both exact
    /// Cards; until they are visible, or once a Card is gone, it is not found.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when a decision lacks a
    /// grant, [`WyrdError::VerificationExecutionNotFound`] when the tenant has
    /// neither a queue row nor an accepted state for the execution or a
    /// reader cannot read its trusted parent, a
    /// registry error when a read fails, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the accepted state
    /// cannot be read now.
    pub(super) async fn retained(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        operation: &str,
        action: Action,
    ) -> Result<Retained, WyrdError> {
        let read = Inspecting {
            caller,
            execution_id,
            operation,
            resource: format!("verification.execution:{execution_id}"),
            action,
        };
        let prefilter = if read.reading() {
            Resource::Executions
        } else {
            Resource::Verifier
        };
        self.require_operation(
            caller,
            prefilter,
            read.action.clone(),
            operation,
            &read.resource,
        )?;
        if self.state.postgres.wyrd().selects_progress() {
            // Boxed: every record operation awaits this read.
            return Box::pin(self.selected(&read)).await;
        }
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let queued = self
            .queue
            .execution_status(&mut conn, execution_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let query = self
            .records(caller.data_tenant_id, Some(caller), &RECORD_TABLES)
            .await?;
        let records = InputResolver::new(&query, None);
        let (revision, state) = accepted(execution_id, queued.as_ref(), &records).await?;
        let mut direct = None;
        let exact = |reference: &CardRef| {
            reference
                .uid
                .clone()
                .map(|uid| CardPermissionScope::exact(reference, uid))
        };
        // The trusted scopes come from the queue row's registered Cards, or
        // the accepted identity, or the published direct result's exact
        // Cards, or, for queued work that never checkpointed, its input
        // record's subject; never from caller input. An unprovable one hides
        // the execution.
        let (verifier, parent) = match (&queued, &state.identity) {
            (Some(queued), _) => (queued.verifier_scope.clone(), queued.card_scope.clone()),
            (None, Some(identity)) => (exact(&identity.verifier), exact(&identity.subject)),
            (None, None) => match records.direct(execution_id).await? {
                Some(found) => {
                    let found = self.direct_identity(caller, execution_id, found).await?;
                    let scopes = (exact(&found.1.verifier), exact(&found.1.subject));
                    direct = Some(found);
                    scopes
                }
                // Settled queued work is only read, so it needs no Verifier
                // scope.
                None => (None, records.parent(execution_id).await?),
            },
        };
        let Some(parent) = parent else {
            return Err(execution_not_found(execution_id));
        };
        self.authorize_action(&read, verifier)?;
        self.authorize_parent(&read, &parent)?;
        let decisions = self.decided(&read, &query, &state).await?;
        let settled = if queued.is_none() && direct.is_none() {
            records.settled(execution_id).await?.filter(|(status, _)| {
                matches!(
                    status,
                    VerificationExecutionStatus::Completed
                        | VerificationExecutionStatus::Cancelled
                        | VerificationExecutionStatus::TimedOut
                        | VerificationExecutionStatus::Errored
                )
            })
        } else {
            None
        };
        Ok(Retained {
            queued,
            revision,
            state,
            query,
            direct,
            decisions,
            settled,
            parent: Some(parent),
            source: Source::Records,
            summary: None,
            _memory: None,
        })
    }

    /// Require `read`'s action on the execution's exact `verifier`; reading
    /// needs none.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without the grant, and
    /// [`WyrdError::VerificationExecutionNotFound`] when the Verifier is not
    /// provable.
    fn authorize_action(
        &self,
        read: &Inspecting<'_>,
        verifier: Option<CardPermissionScope>,
    ) -> Result<(), WyrdError> {
        if read.reading() {
            return Ok(());
        }
        let verifier = verifier.ok_or_else(|| execution_not_found(read.execution_id))?;
        let required = Permission {
            resource: Resource::Verifier,
            action: read.action.clone(),
            scope: PermissionScope::Card(verifier),
        };
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            read.caller,
            &required,
            read.operation,
            &read.resource,
        )
    }

    /// Require `executions:read` on the execution's trusted `parent`, which
    /// reading and deciding an approval both need.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] for a decision, and for a
    /// reader the same [`WyrdError::VerificationExecutionNotFound`] an unknown
    /// execution gives; the denial is audited either way.
    fn authorize_parent(
        &self,
        read: &Inspecting<'_>,
        parent: &CardPermissionScope,
    ) -> Result<(), WyrdError> {
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            read.caller,
            &Permission::executions_read(parent.clone()),
            read.operation,
            &read.resource,
        )
        .map_err(|error| {
            if read.reading() {
                execution_not_found(read.execution_id)
            } else {
                error
            }
        })
    }

    /// The accepted decision of each approval occurrence `state` recorded
    /// that has one.
    ///
    /// # Errors
    /// Returns the query error when the decisions cannot be read.
    async fn decided(
        &self,
        read: &Inspecting<'_>,
        query: &AuthorizedQueryRunner,
        state: &ExecutionState,
    ) -> Result<BTreeMap<ApprovalId, ApprovalReceipt>, WyrdError> {
        let approvals: Vec<ApprovalId> = state
            .approvals
            .iter()
            .map(|recorded| recorded.approval_id)
            .collect();
        ApprovalDecisions::new(self.state, read.caller.data_tenant_id)
            .decided(
                &InputResolver::new(query, None),
                read.execution_id,
                &approvals,
            )
            .await
    }

    /// Read an execution of a queue that selects progress.
    ///
    /// Its published records and stored history are read in one statement. A
    /// published end is final whatever the queue still holds, so it answers by
    /// itself and, with the reader's identities cached, without PostgreSQL.
    /// Otherwise the queue row decides, in one statement of its own, before
    /// the history it selects is taken from the same read.
    ///
    /// # Errors
    /// The errors of [`Self::retained`].
    async fn selected(&self, read: &Inspecting<'_>) -> Result<Retained, WyrdError> {
        let tenant = read.caller.data_tenant_id;
        let query = self
            .records(tenant, Some(read.caller), &HISTORY_TABLES)
            .await?;
        let found = PublishedReader::new(&query, tenant, self.state.resources.memory())
            .read(
                read.execution_id,
                |parent| self.authorize_parent(read, parent),
                || self.queued(read),
            )
            .await?;
        match found {
            Some(Found::Published(published)) => self.published(read, *published, query).await,
            Some(Found::Queued {
                row,
                history,
                delivery,
            }) => self.live(read, *row, history, delivery, query).await,
            None => Err(execution_not_found(read.execution_id)),
        }
    }

    /// The queue row of `read`'s execution, whose registered Cards are
    /// authorized; `None` when the queue holds none.
    ///
    /// # Errors
    /// The errors of [`Self::retained`].
    async fn queued(&self, read: &Inspecting<'_>) -> Result<Option<ExecutionStatus>, WyrdError> {
        let mut conn = self
            .state
            .registry_tenant_conn(read.caller.data_tenant_id)
            .await?;
        let queued = self
            .queue
            .execution_row(&mut conn, read.execution_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let Some(queued) = queued else {
            return Ok(None);
        };
        let Some(parent) = &queued.card_scope else {
            return Err(execution_not_found(read.execution_id));
        };
        self.authorize_action(read, queued.verifier_scope.clone())?;
        self.authorize_parent(read, parent)?;
        Ok(Some(queued))
    }

    /// `query`, or the reader of every record when `state` recorded an
    /// approval, whose decisions are records of their own.
    ///
    /// # Errors
    /// The errors of [`Self::records`].
    async fn beside(
        &self,
        read: &Inspecting<'_>,
        query: AuthorizedQueryRunner,
        state: &ExecutionState,
    ) -> Result<AuthorizedQueryRunner, WyrdError> {
        if state.approvals.is_empty() {
            return Ok(query);
        }
        let caller = read.caller;
        self.records(caller.data_tenant_id, Some(caller), &RECORD_TABLES)
            .await
    }

    /// Serve an execution whose row `queued`, its Cards authorized, selects
    /// `history`, when it selects one.
    ///
    /// The status and any failure are the row's. An outcome the history
    /// selected is returned only once the row completed with it; until then,
    /// or when something else ended the execution, it stays private.
    ///
    /// # Errors
    /// The errors of [`Self::retained`].
    async fn live(
        &self,
        read: &Inspecting<'_>,
        queued: ExecutionStatus,
        history: Option<Box<History>>,
        delivery: Option<GithubDelivery>,
        query: AuthorizedQueryRunner,
    ) -> Result<Retained, WyrdError> {
        let mut retained = Retained::of_row(queued, history, delivery, query)?;
        retained.query = self.beside(read, retained.query, &retained.state).await?;
        retained.decisions = self.decided(read, &retained.query, &retained.state).await?;
        Ok(retained)
    }

    /// Serve `found`, whose recorded parent was already authorized, as it was
    /// published, with no queue row.
    ///
    /// Approval decisions are records of their own, read only for a status
    /// read, which reports them, and for a decision, which may replay one.
    ///
    /// # Errors
    /// The errors of [`Self::retained`].
    async fn published(
        &self,
        read: &Inspecting<'_>,
        found: Published,
        query: AuthorizedQueryRunner,
    ) -> Result<Retained, WyrdError> {
        let error = match found.lifecycle.terminal {
            Some(Terminal {
                disposition: Disposition::Stopped(error),
                ..
            }) => Some(error),
            _ => None,
        };
        let revision = found
            .history
            .as_ref()
            .map_or(0, |history| history.chain.selected().revision);
        let (mut state, admission, memory) = found.history.map_or_else(
            || (ExecutionState::fresh(), None, None),
            |history| {
                let admission = Some(history.admission);
                (history.state, admission, Some(history.memory))
            },
        );
        state.failure = None;
        let identity = admission.as_ref().map(|input| input.identity.clone());
        self.authorize_action(
            read,
            identity.as_ref().and_then(|identity| {
                let uid = identity.verifier.uid.clone()?;
                Some(CardPermissionScope::exact(&identity.verifier, uid))
            }),
        )?;
        let direct = if found.origin == InputOrigin::Direct {
            state
                .terminal
                .as_ref()
                .map(|end| end.result_id)
                .zip(identity)
        } else {
            None
        };
        let (query, decisions) = if read.operation == GET_EXECUTION || !read.reading() {
            let query = self.beside(read, query, &state).await?;
            let decisions = self.decided(read, &query, &state).await?;
            (query, decisions)
        } else {
            (query, BTreeMap::new())
        };
        Ok(Retained {
            queued: None,
            revision,
            state,
            query,
            direct,
            decisions,
            settled: Some((found.lifecycle.status, error)),
            parent: Some(found.parent),
            source: Source::History {
                admission: admission.map(Box::new),
                run_id: found.run_id,
                delivery: (found.origin == InputOrigin::PullRequest)
                    .then(|| found.delivery.unwrap_or_else(undelivered)),
            },
            summary: Some(found.summary),
            _memory: memory,
        })
    }

    /// What GitHub delivery presents of `tenant`'s queued `pull_request`
    /// execution `execution_id`, read as [`Self::retained`] reads it but as
    /// the tenant's SYSTEM principal serving no caller, with no
    /// authorization: delivery is server work on the execution's own
    /// accepted state. `None` when the execution has no queue row or is not
    /// a `pull_request` execution, and on the queue that selects progress when
    /// an outcome is already recorded for what the row selects, which that one
    /// history statement answers before anything else is read.
    ///
    /// A completed execution also carries its selected result's verdict and
    /// final step results, read from its retained records, never recomputed.
    ///
    /// # Errors
    /// Returns a registry error when a read fails, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the accepted state,
    /// an accepted decision, or the selected result cannot be read now.
    pub(crate) async fn presented(
        &self,
        tenant: wyrd_spec::DataTenantId,
        execution_id: ExecutionId,
    ) -> Result<Option<Presented>, WyrdError> {
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let queued = self
            .queue
            .execution_row(&mut conn, execution_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let Some(activation) = queued
            .as_ref()
            .and_then(|queued| queued.state.pull_request.clone())
        else {
            return Ok(None);
        };
        let key = queued
            .as_ref()
            .and_then(|queued| OutcomeKey::queued(tenant, execution_id, queued));
        let mut retained = match queued {
            Some(queued) if key.is_some() => {
                let query = self.records(tenant, None, &HISTORY_TABLES).await?;
                let (queued, history, delivery) =
                    PublishedReader::new(&query, tenant, self.state.resources.memory())
                        .beside(execution_id, queued)
                        .await?;
                if delivery.is_some() {
                    return Ok(None);
                }
                let mut retained = Retained::of_row(queued, history, None, query)?;
                if !retained.state.approvals.is_empty() {
                    retained.query = self.records(tenant, None, &RECORD_TABLES).await?;
                }
                retained
            }
            queued => {
                let query = self.records(tenant, None, &RECORD_TABLES).await?;
                let records = InputResolver::new(&query, None);
                let (revision, state) = accepted(execution_id, queued.as_ref(), &records).await?;
                Retained {
                    queued,
                    revision,
                    state,
                    query,
                    direct: None,
                    decisions: BTreeMap::new(),
                    settled: None,
                    parent: None,
                    source: Source::Records,
                    summary: None,
                    _memory: None,
                }
            }
        };
        let approvals: Vec<ApprovalId> = retained
            .state
            .approvals
            .iter()
            .map(|recorded| recorded.approval_id)
            .collect();
        retained.decisions = ApprovalDecisions::new(self.state, tenant)
            .decided(
                &InputResolver::new(&retained.query, None),
                execution_id,
                &approvals,
            )
            .await?;
        let status = retained.status();
        let waiting = retained
            .waiting()
            .iter()
            .map(|slot| format!("Waiting for evidence `{slot}`.\n"))
            .chain(
                retained
                    .approvals()
                    .into_iter()
                    .filter(|approval| approval.status == ApprovalStatus::Pending)
                    .map(|approval| {
                        format!(
                            "Waiting for approval of step `{}`: {}\n",
                            approval.step_id.as_str(),
                            approval.message
                        )
                    }),
            )
            .collect();
        let mut outcome = None;
        if status == VerificationExecutionStatus::Completed && retained.result_id().is_some() {
            let (_, details) = retained
                .outcome::<OutcomeDetails>()
                .await?
                .ok_or(BifrostError::QueryVisibilityUnavailable)?;
            outcome = Some((details.verdict, details.steps));
        }
        let Some(queued) = retained.queued else {
            return Ok(None);
        };
        Ok(Some(Presented {
            activation,
            revision: retained.revision,
            status,
            waiting,
            outcome,
            queued,
            query: retained.query,
            key,
        }))
    }

    /// The result and exact identity of direct execution `execution_id`
    /// from its published `found` summary, reading both Cards in the
    /// caller's tenant with their retained tombstones, so a deleted subject
    /// or Verifier keeps the execution's exact original identity. Public Card
    /// reads still hide deleted definitions.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationExecutionNotFound`] when either Card
    /// was never registered in the tenant, and a registry error when a read
    /// fails.
    async fn direct_identity(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        found: DirectResult,
    ) -> Result<(VerificationResultId, ExecutionIdentity), WyrdError> {
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let mut card = async |uid| match get_card_for_reconciliation(&mut conn, uid).await {
            Ok(row) => Ok(exact_ref(&row)),
            Err(WyrdError::RegistryCardNotFound { .. }) => Err(execution_not_found(execution_id)),
            Err(error) => Err(error),
        };
        let verifier = card(&found.verifier_card_uid).await?;
        let subject = card(&found.card_uid).await?;
        drop(conn);
        Ok((
            found.result_id,
            ExecutionIdentity {
                verifier,
                subject,
                deployment_environment: found.deployment_environment,
                group_id: found.group_id,
                owner_card_uid: None,
            },
        ))
    }

    /// Read and authorize `execution_id` as [`Self::retained`] does.
    ///
    /// # Errors
    /// The errors of [`Self::retained`].
    async fn accepted(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        operation: &str,
    ) -> Result<(VerificationExecutionStatus, i64, ExecutionState), WyrdError> {
        let retained = self
            .retained(caller, execution_id, operation, Action::Read)
            .await?;
        if retained.direct.is_some() {
            return Err(execution_not_found(execution_id));
        }
        Ok((retained.status(), retained.revision, retained.state))
    }

    /// One page of `execution_id`'s invocation attempts, its status,
    /// and the accepted state revision it was read at.
    ///
    /// Progress is read from the accepted execution state, so every revision
    /// Scribe accepted is current.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a bad limit or cursor, and the
    /// errors of [`Self::retained`].
    pub async fn invocations(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        query: &ExecutionPageQuery,
    ) -> Result<InvocationPage, WyrdError> {
        let tenant = caller.data_tenant_id.as_uuid();
        let (limit, position) = position(query, tenant, execution_id, "invocations")?;
        let (status, revision, state) = self
            .accepted(caller, execution_id, LIST_INVOCATIONS)
            .await?;
        let (items, next_cursor) = page(
            state
                .invocations
                .iter()
                .filter(|record| !record.released)
                .map(|record| (record.sequence, record.clone())),
            &state,
            position,
            limit,
            tenant,
            execution_id,
            "invocations",
        );
        Ok(InvocationPage {
            execution_id,
            status,
            items: items
                .into_iter()
                .map(|entry| invocation(&state, entry))
                .collect(),
            next_cursor,
            history: HistoryProjection {
                acknowledged: u64::try_from(revision).unwrap_or_default(),
                pending: 0,
                failed: 0,
            },
        })
    }

    /// One page of `execution_id`'s publication names, without content.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a bad limit or cursor, and the
    /// errors of [`Self::retained`].
    pub async fn publications(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        query: &ExecutionPageQuery,
    ) -> Result<PublicationPage, WyrdError> {
        let tenant = caller.data_tenant_id.as_uuid();
        let (limit, position) = position(query, tenant, execution_id, "publications")?;
        let (_, _, state) = self
            .accepted(caller, execution_id, LIST_PUBLICATIONS)
            .await?;
        let (items, next_cursor) = page(
            state.publications.iter().map(|accepted| {
                let publication = &accepted.publication;
                (
                    accepted.sequence,
                    PublicationSummary {
                        name: publication.name.clone(),
                        kind: publication.content.kind(),
                        producer: publication.producer.clone(),
                        speculation: state.speculation(&publication.producer.step_id),
                    },
                )
            }),
            &state,
            position,
            limit,
            tenant,
            execution_id,
            "publications",
        );
        Ok(PublicationPage {
            execution_id,
            items,
            next_cursor,
        })
    }

    /// The publication `name` of `step`'s invocation attempt `selector`
    /// names, with its value or manifest.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a zero attempt or a `path`, which
    /// only a download takes,
    /// [`WyrdError::VerificationPublicationNotFound`] when the attempt
    /// published no such name, and the errors of [`Self::retained`].
    pub async fn publication(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        step: &TaskId,
        name: &PublicationName,
        selector: &PublicationSelector,
    ) -> Result<Publication, WyrdError> {
        if selector.path.is_some() {
            return Err(invalid("only a publication download takes a path", "path"));
        }
        self.select(caller, execution_id, step, name, selector, READ_PUBLICATION)
            .await
            .map(|stored| stored.publication)
    }

    /// A download plan for one file of a file or directory publication: the
    /// file publication's only file, or the directory's regular file at
    /// `selector.path`.
    ///
    /// Cloud backends answer with a presigned URL. The local backend has
    /// none, so its plan points at [`Self::content`]'s root-relative route,
    /// which authorizes `executions:read` on the trusted parent again rather
    /// than the Card read the local blob route requires.
    ///
    /// # Errors
    /// The errors of [`Self::file`] and the storage planning error.
    pub async fn download(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        step: &TaskId,
        name: &PublicationName,
        selector: &PublicationSelector,
    ) -> Result<DownloadInitResponse, WyrdError> {
        let (object, file) = self
            .file(
                caller,
                execution_id,
                step,
                name,
                selector,
                DOWNLOAD_PUBLICATION,
            )
            .await?;
        let storage_caller = minting_storage_caller(self.state.registry(), caller).await?;
        let mut plan = wyrd_storage::service::download_plan(
            &self.state.storage,
            &storage_caller,
            &object,
            self.state.storage.presign_ttl_secs(),
            file.size_bytes,
            base64::engine::general_purpose::STANDARD.encode(file.sha256.as_bytes()),
        )
        .await?;
        if self.state.storage.backend() == StorageBackendKind::Local {
            let mount = storage_caller.tenant_mount()?;
            plan.plan.get_url = content_url(&mount, execution_id, step, name, selector);
        }
        Ok(plan)
    }

    /// The bytes of the publication file `selector` names, streamed from the
    /// local backend; the URL of a local download plan.
    ///
    /// # Errors
    /// The errors of [`Self::file`], and the storage error when the object
    /// cannot be opened or the backend is not local.
    pub(crate) async fn content(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        step: &TaskId,
        name: &PublicationName,
        selector: &PublicationSelector,
    ) -> Result<(BoxStream<'static, Result<Bytes, StorageError>>, u64), WyrdError> {
        let (object, _) = self
            .file(
                caller,
                execution_id,
                step,
                name,
                selector,
                READ_PUBLICATION_CONTENT,
            )
            .await?;
        wyrd_storage::service::download_local_object(&self.state.storage, &object).await
    }

    /// Download one file input declared on `execution_id`: streams bytes on the
    /// local storage backend, or hands back a presigned redirect URL on cloud
    /// backends.
    ///
    /// Authorizes `executions:read` on the execution's trusted parent, works
    /// for both queued and direct executions, and resolves the stored evidence
    /// object by `(tenant, sha256, size_bytes)` from the execution's recorded
    /// input declaration.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationExecutionNotFound`] when the execution
    /// or its input record is absent or hidden by parent scope,
    /// [`WyrdError::Validation`] when `slot` is absent or not an
    /// [`InputDeclaration::File`], [`WyrdError::Internal`] when the retained
    /// declaration is malformed, and query-visibility, registry, or storage
    /// errors when backing reads fail.
    pub(crate) async fn download_input(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        slot: &SlotName,
    ) -> Result<InputDownload, WyrdError> {
        let retained = self
            .retained(caller, execution_id, DOWNLOAD_INPUT, Action::Read)
            .await?;
        let absent = || invalid("execution has no such input slot", "slot");
        let decl = match retained.source {
            Source::History { admission, .. } => admission
                .ok_or_else(|| execution_not_found(execution_id))?
                .inputs
                .remove(slot)
                .ok_or_else(absent)?,
            Source::Records => {
                let row = InputResolver::new(&retained.query, None)
                    .record(execution_id)
                    .await?
                    .ok_or_else(|| execution_not_found(execution_id))?;
                let raw = row.inputs.get(slot.as_str()).ok_or_else(absent)?;
                serde_json::from_value(raw.clone()).map_err(|error| {
                    WyrdError::internal(format!("malformed input declaration: {error}"))
                })?
            }
        };
        let InputDeclaration::File {
            sha256, size_bytes, ..
        } = decl
        else {
            return Err(invalid("input slot is not a file declaration", "slot"));
        };
        let object = ObjectInventory::new(self.state.registry())
            .file_object(caller.data_tenant_id, &sha256, size_bytes)
            .await?
            .ok_or_else(|| {
                WyrdError::from(wyrd_spec::error::WyrdStorageError::ObjectNotFound {
                    storage_path: format!("execution/{execution_id}/inputs/{slot}"),
                })
            })?;
        if self.state.storage.backend() == StorageBackendKind::Local {
            let (stream, len) =
                wyrd_storage::service::download_local_object(&self.state.storage, &object).await?;
            Ok(InputDownload::Stream { stream, len })
        } else {
            let plan = wyrd_storage::service::download_plan(
                &self.state.storage,
                &minting_storage_caller(self.state.registry(), caller).await?,
                &object,
                self.state.storage.presign_ttl_secs(),
                size_bytes,
                base64::engine::general_purpose::STANDARD.encode(sha256.as_bytes()),
            )
            .await?;
            Ok(InputDownload::Redirect(plan.plan.get_url))
        }
    }

    /// Authorize `operation` on the publication `selector` names and locate
    /// its one file: the file publication's only file, or the directory's
    /// regular file at `selector.path`, through the completed File
    /// descriptor its acceptance kept, never an inventory lookup.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a JSON publication, a path on a
    /// file publication, or a directory path its manifest does not list;
    /// [`WyrdError::Internal`] for a descriptor that does not match its
    /// manifest file; and the errors of [`Self::publication`].
    async fn file(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        step: &TaskId,
        name: &PublicationName,
        selector: &PublicationSelector,
        operation: &str,
    ) -> Result<(ValidatedPath, PublicationFile), WyrdError> {
        let stored = self
            .select(caller, execution_id, step, name, selector, operation)
            .await?;
        let path = selector.path.as_deref();
        let found = match stored.publication.content {
            PublicationContent::File { manifest } if path.is_none() => {
                manifest.files.into_iter().zip(stored.objects).next()
            }
            PublicationContent::File { .. } => {
                return Err(invalid(
                    "a file publication downloads without a path",
                    "path",
                ));
            }
            PublicationContent::Directory { manifest } if path.is_some() => manifest
                .files
                .into_iter()
                .zip(stored.objects)
                .find(|(file, _)| Some(file.path.as_str()) == path),
            PublicationContent::Directory { .. } => {
                return Err(invalid(
                    "a directory publication download names one of its manifest's files",
                    "path",
                ));
            }
            PublicationContent::Json { .. } => {
                return Err(invalid(
                    "a JSON publication is read through its value, not downloaded",
                    "name",
                ));
            }
        };
        let (file, object) =
            found.ok_or_else(|| invalid("the publication manifest lists no such file", "path"))?;
        let object = published_object(caller.data_tenant_id, &file, &object)?;
        Ok((object, file))
    }

    /// Read and authorize the publication `selector` names for `operation`.
    ///
    /// # Errors
    /// The errors of [`Self::publication`].
    async fn select(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        step: &TaskId,
        name: &PublicationName,
        selector: &PublicationSelector,
        operation: &str,
    ) -> Result<AcceptedPublication, WyrdError> {
        if selector.attempt == 0 {
            return Err(invalid("attempt is one-based", "attempt"));
        }
        let (_, _, state) = self.accepted(caller, execution_id, operation).await?;
        state
            .publications
            .into_iter()
            .find(|stored| {
                let publication = &stored.publication;
                publication.producer.step_id == *step
                    && publication.name == *name
                    && publication.producer.attempt == selector.attempt
                    && publication.producer.item_index == selector.item_index
                    && publication.producer.iteration_index == selector.iteration_index
            })
            .ok_or_else(|| WyrdError::VerificationPublicationNotFound {
                message: "the execution has no such publication of this producer attempt"
                    .to_owned(),
                details: serde_json::json!({
                    "execution_id": execution_id,
                    "step_id": step,
                    "name": name,
                    "attempt": selector.attempt,
                    "item_index": selector.item_index,
                    "iteration_index": selector.iteration_index,
                }),
            })
    }

    /// Cancel queued `execution_id` and answer its status after the
    /// cancellation fence commits.
    ///
    /// Unfinished work settles `cancelled` with its terminal delivery due.
    /// Once that commits, its `cancelled` status row is staged on the Scribe
    /// outbox without waiting, unless its queue publishes the change itself, and a `pull_request` execution's GitHub
    /// delivery of the cancellation starts in the background. Settled work
    /// keeps its status, result, and publications, so a repeat answers the
    /// current status and stages nothing.
    ///
    /// # Errors
    /// [`WyrdError::VerificationWrongTarget`] on a target that does not run
    /// queued work, the errors of [`Self::retained`] for `verifier:run`, and
    /// a registry error when the update or commit fails.
    pub async fn cancel(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
    ) -> Result<CancelExecutionResponse, WyrdError> {
        self.state.settings.role.require_queued(CANCEL)?;
        let (mut conn, _) = self
            .authorized(caller, execution_id, Action::Run, CANCEL)
            .await?;
        let cancelled = self
            .queue
            .cancel(&mut conn, execution_id)
            .await
            .map_err(registry_db_error)?;
        let status = self
            .queue
            .execution_status(&mut conn, execution_id)
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| execution_not_found(execution_id))?;
        let occurred_at = chrono::Utc::now();
        conn.commit().await.map_err(registry_db_error)?;
        if cancelled && !self.state.postgres.wyrd().selects_progress() {
            self.state.bifrost.scribe_outbox().stage(
                caller.data_tenant_id,
                ScribeWrite::status(
                    execution_id,
                    &status.verifier_card_uid,
                    &status.card_uid,
                    VerificationExecutionStatus::Cancelled,
                    status.state.error.as_ref(),
                    status.attribution,
                    occurred_at,
                ),
            );
        }
        if cancelled && status.state.pull_request.is_some() {
            GithubDeliveries::spawn(self.state.clone(), caller.data_tenant_id, execution_id);
        }
        Ok(CancelExecutionResponse {
            execution_id,
            status: status.state.status,
        })
    }
}

/// The root-relative content route, under the tenant product `mount`, of the
/// publication file `selector` names, which a local download plan hands out.
/// Step and name are URL-safe by validation; the selector is form-encoded.
fn content_url(
    mount: &str,
    execution_id: ExecutionId,
    step: &TaskId,
    name: &PublicationName,
    selector: &PublicationSelector,
) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("attempt", &selector.attempt.to_string());
    if let Some(item) = selector.item_index {
        query.append_pair("item_index", &item.to_string());
    }
    if let Some(iteration) = selector.iteration_index {
        query.append_pair("iteration_index", &iteration.to_string());
    }
    if let Some(path) = &selector.path {
        query.append_pair("path", path);
    }
    format!(
        "{mount}/verification/executions/{execution_id}/publications/{}/{}/content?{}",
        step.as_str(),
        name.as_str(),
        query.finish()
    )
}

/// The accepted revision and state of `execution_id`, fresh at revision 0
/// with no read when its queue row `queued` proves no claim ever leased it,
/// since only a lease holder writes execution state. Without a queue row
/// the state is recovered: retained history may outlive the row.
///
/// # Errors
/// As [`state::accepted`].
async fn accepted(
    execution_id: ExecutionId,
    queued: Option<&ExecutionStatus>,
    records: &InputResolver<'_>,
) -> Result<(i64, ExecutionState), StateError> {
    if queued.is_some_and(|queued| !queued.claimed) {
        return Ok((0, ExecutionState::fresh()));
    }
    state::accepted(execution_id, records).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use wyrd_spec::ids::VerificationResultId;
    use wyrd_spec::verification::VerificationVerdict;
    use wyrd_spec::verification::execution::ExecutedOutcome;
    use wyrd_spec::verification::state::TerminalSelection;

    /// An execution whose outcome is selected reads as completed only once
    /// its queue row commits completion, the transaction that also records
    /// its dispatches; with no queue row, the selection alone completes it.
    #[test]
    fn a_selected_outcome_completes_only_with_its_queue_row() {
        let state = ExecutionState {
            terminal: Some(TerminalSelection {
                result_id: VerificationResultId::new_v7(),
                started_at: chrono::Utc::now(),
                ended_at: chrono::Utc::now(),
                outcome: ExecutedOutcome {
                    verdict: VerificationVerdict::Passed,
                    requirements: Vec::new(),
                    steps: Vec::new(),
                    evidence: BTreeMap::new(),
                },
            }),
            ..ExecutionState::default()
        };
        let status = |queued| execution_status(&state, queued, false, false);
        assert_eq!(
            status(Some(VerificationExecutionStatus::Running)),
            VerificationExecutionStatus::Running
        );
        assert_eq!(
            status(Some(VerificationExecutionStatus::Completed)),
            VerificationExecutionStatus::Completed
        );
        assert_eq!(status(None), VerificationExecutionStatus::Completed);
    }
}
