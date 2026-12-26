//! Workspace deletion: an administrator's request and its undo, operator
//! holds, and the background removal that follows.
//!
//! The request and the undo are browser operations of a human administrator
//! only, so no CLI, MCP tool or SDK method exists for them. Holds, and approving
//! the erasure of a workspace whose unpaid subscription reached review, are an
//! operator's, on the platform plane.
//!
//! Every decision is also written outside the database, as one object per
//! revision, before anything irreversible relies on it. A server that starts
//! against a restored database first puts back the decisions the restore lost,
//! so a removed workspace never returns and a pending one keeps its fence and
//! its original deadline.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::{Extension, Json};
use http::StatusCode;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;
use vala_sql::queries::tenant_removal::{RETAINED_TABLES, remove_tenant_tables};
use wyrd_auth::mail::EmailAddress;
use wyrd_runtime::Permission;
use wyrd_server_auth::cookies::RecentHumanLogin;
use wyrd_server_auth::tenant_policy::unavailable;
use wyrd_server_auth::{Caller, audit};
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_http::{WyrdErrorResponse, path_rejection};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::subscription::SubscriptionPlan;
use wyrd_spec::workspace_deletion::{
    OperatorWorkspaceDeletion, PlaceWorkspaceHoldRequest, RECOVERY_DAYS, RequestWorkspaceDeletion,
    WorkspaceDeletion, WorkspaceDeletionBlock, WorkspaceDeletionState, WorkspaceDeletionStatus,
    WorkspaceHold,
};
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::subscriptions;
use wyrd_sql::queries::workspace_deletions::{
    self as deletions, DeletionDecision, DeletionOrigin, DeletionState, Reapplied, RemovalStart,
    RequestOutcome, WorkspaceDeletionRow,
};
use wyrd_storage::{StorageHandle, ValidatedPath};

use super::routes::{decide, decoded, platform};
use crate::state::PlatformState;

/// How often each API replica looks for due deletions.
const PASS_INTERVAL: Duration = Duration::from_secs(15);

/// How long one pass holds a deletion; also the wait after a failed pass.
const LEASE: Duration = Duration::from_mins(5);

/// Wait before checking again that removal left nothing, long enough for a
/// write that was already under way to land and be found.
const RECHECK: Duration = Duration::from_mins(1);

/// Wait before trying again to tell an administrator or to pass a block.
const RETRY: Duration = Duration::from_mins(5);

/// Wait before looking whether an administrator verified an address meanwhile.
const UNREACHABLE: Duration = Duration::from_hours(1);

/// Longest a pending deletion goes unread.
const IDLE: Duration = Duration::from_hours(24);

/// Where decisions are kept in the journal's store, apart from every tenant's
/// objects.
const JOURNAL: &str = "workspace-deletions";

/// Longest accepted hold reason, in characters.
const MAX_REASON: usize = 500;

/// Owns workspace deletion for the process: the decision journal, the live
/// stores a removal empties, and what a stopped subscription falls back to.
pub struct WorkspaceDeletions {
    /// Pooled PostgreSQL access.
    postgres: Arc<ServerPostgres>,
    /// The deployment's object store, which removal empties.
    storage: Arc<StorageHandle>,
    /// Where decisions are kept, outside everything a restore rolls back;
    /// without one no deletion is accepted.
    journal: Option<Arc<StorageHandle>>,
    /// How long backups keep data, when the deployment said.
    backup_retention: Option<Duration>,
    /// The free plan of a deployment that sells plans.
    free_plan: Option<SubscriptionPlan>,
}

impl std::fmt::Debug for WorkspaceDeletions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceDeletions")
            .field("backup_retention", &self.backup_retention)
            .finish_non_exhaustive()
    }
}

impl WorkspaceDeletions {
    /// Builds the owner over the deployment's stores. `journal` survives what a
    /// restore rolls back, so it is never `storage` itself. Without one
    /// [`Self::request`] refuses, because a restore could bring back what it
    /// deleted.
    #[must_use]
    pub const fn new(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        journal: Option<Arc<StorageHandle>>,
        backup_retention: Option<Duration>,
        free_plan: Option<SubscriptionPlan>,
    ) -> Self {
        Self {
            postgres,
            storage,
            journal,
            backup_retention,
            free_plan,
        }
    }

    /// The store that keeps decisions.
    ///
    /// # Errors
    /// Returns `Conflict` when the deployment configured none.
    fn journal(&self) -> Result<&StorageHandle, WyrdError> {
        self.journal.as_deref().ok_or_else(|| WyrdError::Conflict {
            message: "this deployment cannot delete a workspace yet: its operator must set \
                      WYRD_DELETION_JOURNAL_URL, so that restoring a backup cannot bring the \
                      workspace back"
                .to_owned(),
            details: json!({ "reason": "deletion_journal_not_configured" }),
        })
    }

    /// The operator pool every deletion write uses.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the deployment has none.
    fn operator(&self) -> Result<OperatorPool, WyrdError> {
        self.postgres
            .operator_pool()
            .ok_or_else(|| unavailable("platform control plane is not configured"))
    }

    /// Records `tenant`'s deletion and stops its renewals in one transaction,
    /// then keeps the decision outside the database.
    ///
    /// `recovery` is `None` only for an erasure an operator approved after
    /// review, which cannot be undone and shares the removal from there on.
    ///
    /// # Errors
    /// Returns `Validation` when `name` is not the workspace's name,
    /// `Conflict` when it is not in ordinary use, the deployment has no
    /// journal, or a hold or a payment stands against an approved erasure, and
    /// `ServiceUnavailable` when the store fails; none of them changes anything. Returns `ServiceUnavailable` with reason
    /// `not_recorded` when the workspace stopped but the journal could not be
    /// written: a restore could still lose the request, so it is not confirmed.
    pub async fn request(
        &self,
        tenant: DataTenantId,
        by: Uuid,
        name: &str,
        recovery: Option<Duration>,
    ) -> Result<(), WyrdError> {
        self.journal()?;
        let operator = self.operator()?;
        let mut conn = operator
            .begin_platform_audited()
            .await
            .map_err(unavailable)?;
        // The policy row first, as every billing write takes it.
        if let Some(free) = &self.free_plan {
            subscriptions::stop_renewal(&mut conn, tenant, by, free)
                .await
                .map_err(unavailable)?;
        }
        match deletions::request(&mut conn, tenant, by, name, recovery)
            .await
            .map_err(unavailable)?
        {
            RequestOutcome::Requested(row) => {
                conn.commit().await.map_err(unavailable)?;
                tracing::info!(%tenant, origin = ?row.origin, "workspace deletion recorded");
            }
            RequestOutcome::NameMismatch => {
                return Err(WyrdError::Validation {
                    message: "the typed name is not this workspace's name".to_owned(),
                    details: json!({ "field": "workspace_name" }),
                });
            }
            RequestOutcome::Unavailable => {
                return Err(WyrdError::Conflict {
                    message: "this workspace is already being deleted or is not in use".to_owned(),
                    details: json!({ "field": "tenant_id", "reason": "not_active" }),
                });
            }
            RequestOutcome::Blocked(by) => {
                return Err(WyrdError::Conflict {
                    message: "this workspace cannot be erased: a hold is in force, or a payment \
                              settled or may still settle"
                        .to_owned(),
                    details: json!({ "field": "tenant_id", "reason": "blocked", "blocked_by": by }),
                });
            }
        }
        self.keep(&operator, tenant).await
    }

    /// Undoes `tenant`'s deletion while it still can be, then keeps that
    /// decision outside the database. Renewals stay off.
    ///
    /// # Errors
    /// Returns `Conflict` when there is nothing left to undo and
    /// `ServiceUnavailable` when the store fails, or with reason
    /// `not_recorded` when the undo could not be written to the journal yet.
    pub async fn restore(&self, tenant: DataTenantId, by: Uuid) -> Result<(), WyrdError> {
        let operator = self.operator()?;
        let mut conn = operator
            .begin_platform_audited()
            .await
            .map_err(unavailable)?;
        if deletions::restore(&mut conn, tenant, by)
            .await
            .map_err(unavailable)?
            .is_none()
        {
            return Err(WyrdError::Conflict {
                message: "this workspace has no deletion that can still be undone".to_owned(),
                details: json!({ "reason": "not_recoverable" }),
            });
        }
        conn.commit().await.map_err(unavailable)?;
        tracing::info!(%tenant, "workspace deletion undone");
        self.keep(&operator, tenant).await
    }

    /// Reads `tenant`'s latest deletion.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails, and with reason
    /// `not_recorded` while the latest decision is not in the journal: a
    /// restore could still lose it, so it is never shown as fact.
    async fn latest(
        &self,
        tenant: DataTenantId,
    ) -> Result<Option<(WorkspaceDeletionRow, bool)>, WyrdError> {
        let latest = deletions::deletion(&self.operator()?, tenant)
            .await
            .map_err(unavailable)?;
        match latest {
            Some((row, _)) if row.journaled_revision < row.revision => Err(not_recorded()),
            latest => Ok(latest),
        }
    }

    /// Writes `tenant`'s latest decision to the journal and records that it is
    /// there; a decision already there is left alone. Entries are create-only,
    /// one object per revision. Nothing is confirmed to a caller, and nothing
    /// irreversible starts, before this succeeds; the background pass repeats
    /// it after a failure.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable`, with reason `not_recorded` when the
    /// journal cannot be written or holds another decision at this revision.
    async fn keep(&self, operator: &OperatorPool, tenant: DataTenantId) -> Result<(), WyrdError> {
        let mut conn = operator
            .begin_platform_audited()
            .await
            .map_err(unavailable)?;
        let decision = deletions::decision(&mut conn, tenant)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        let Some(decision) = decision else {
            return Ok(());
        };
        let revision = decision.deletion.revision;
        if decision.deletion.journaled_revision >= revision {
            return Ok(());
        }
        let failed = |error: &dyn std::fmt::Display| {
            tracing::warn!(%tenant, revision, %error, "a deletion decision is not in the journal yet");
            not_recorded()
        };
        let journal = self.journal()?;
        let path = entry(tenant, format!("{JOURNAL}/{tenant}/{revision:020}.json"));
        let bytes = serde_json::to_vec(&decision).map_err(unavailable)?;
        let created = journal
            .create_object(&path, bytes)
            .await
            .map_err(|error| failed(&error))?;
        if !created {
            // An earlier attempt whose answer was lost, unless the database
            // was restored without this journal and went its own way since.
            let bytes = journal
                .get_object(&path)
                .await
                .map_err(|error| failed(&error))?;
            let kept: DeletionDecision =
                serde_json::from_slice(&bytes).map_err(|error| failed(&error))?;
            if !kept.same_as(&decision) {
                return Err(failed(&"it holds another decision at this revision"));
            }
        }
        deletions::journaled(operator, tenant, revision)
            .await
            .map_err(unavailable)
    }

    /// Puts back every decision this database lost to a restore. Boot calls it
    /// before any role starts or any request is admitted, and repeating it
    /// changes nothing.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the journal or the database cannot be
    /// read or written, and `Internal` for an unreadable entry. The server must
    /// not start then: it could serve a workspace that was deleted.
    // ponytail: reads one object per workspace ever deleted on every start;
    // compact the journal if that ever slows a start down.
    pub async fn reapply(&self) -> Result<(), WyrdError> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        let operator = self.operator()?;
        let mut latest = BTreeMap::new();
        for key in journal
            .list_objects(&entry(DataTenantId::SYSTEM_OWNER, JOURNAL.to_owned()))
            .await
            .map_err(unavailable)?
        {
            let unreadable = || WyrdError::Internal {
                message: "the deletion journal holds an entry that cannot be read".to_owned(),
                details: json!({ "entry": key }),
            };
            // `workspace-deletions/{tenant}/{revision}.json`
            let tenant: DataTenantId = key
                .split('/')
                .nth(1)
                .and_then(|tenant| tenant.parse().ok())
                .ok_or_else(unreadable)?;
            let known = latest.entry(tenant).or_insert_with(String::new);
            if *known < key {
                *known = key;
            }
        }
        for (tenant, key) in latest {
            let bytes = journal
                .get_object(&entry(tenant, key.clone()))
                .await
                .map_err(unavailable)?;
            let decision: DeletionDecision =
                serde_json::from_slice(&bytes).map_err(|error| WyrdError::Internal {
                    message: "the deletion journal holds an entry that cannot be read".to_owned(),
                    details: json!({ "entry": key, "reason": error.to_string() }),
                })?;
            let mut conn = operator
                .begin_platform_audited()
                .await
                .map_err(unavailable)?;
            let reapplied = deletions::reapply(&mut conn, &decision)
                .await
                .map_err(unavailable)?;
            if reapplied == Reapplied::Nothing {
                continue;
            }
            if reapplied == Reapplied::Request
                && let Some(free) = &self.free_plan
                && matches!(
                    decision.deletion.state,
                    DeletionState::Pending | DeletionState::Restored
                )
            {
                let by = decision.deletion.requested_by;
                subscriptions::stop_renewal(&mut conn, tenant, by, free)
                    .await
                    .map_err(unavailable)?;
            }
            conn.commit().await.map_err(unavailable)?;
            tracing::warn!(
                %tenant,
                state = ?decision.deletion.state,
                revision = decision.deletion.revision,
                "put back a workspace deletion the database had lost"
            );
        }
        Ok(())
    }

    /// Takes every deletion with work due one step further.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the due list cannot be read. One
    /// workspace's failure is logged and leaves it due again after [`LEASE`].
    pub async fn pass(&self, state: &PlatformState) -> Result<(), WyrdError> {
        let operator = self.operator()?;
        while let Some(claimed) = deletions::claim(&operator, LEASE)
            .await
            .map_err(unavailable)?
        {
            let tenant = DataTenantId::new(claimed.data_tenant_id).map_err(unavailable)?;
            if let Err(error) = self.advance(state, &operator, tenant, &claimed).await {
                tracing::warn!(%tenant, %error, "workspace deletion pass failed");
            }
        }
        Ok(())
    }

    /// Takes one claimed deletion one step further: keeps its decision, tells
    /// administrators, starts removal once permitted, or removes what is left.
    /// Removal of an approved erasure starts only right after the billing
    /// authority was asked again whether the workspace paid, and commits with
    /// the first removed rows: an interruption before that leaves the deletion
    /// pending, and the next pass asks again. A payment found withdraws the
    /// approval.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when a store fails, or the billing authority
    /// cannot say whether a workspace approved for erasure paid; what was done
    /// stays done and the next pass continues.
    async fn advance(
        &self,
        state: &PlatformState,
        operator: &OperatorPool,
        tenant: DataTenantId,
        claimed: &WorkspaceDeletionRow,
    ) -> Result<(), WyrdError> {
        if claimed.journaled_revision < claimed.revision
            && let Err(error) = self.keep(operator, tenant).await
        {
            // Somebody may be waiting for the confirmation, so not a whole lease.
            deletions::look_again(operator, claimed, PASS_INTERVAL)
                .await
                .map_err(unavailable)?;
            return Err(error);
        }
        let next = match claimed.state {
            DeletionState::Restored | DeletionState::Removed => return Ok(()),
            DeletionState::Pending => {
                let untold = self.notify(state, operator, tenant, claimed).await?;
                if claimed.origin == DeletionOrigin::OperatorApproval {
                    let billing = state.subscriptions.as_ref().ok_or_else(|| {
                        unavailable("no billing authority can say whether the workspace paid")
                    })?;
                    match billing.recheck_review(state, tenant).await {
                        // No longer under review: `start_removal` withdraws it.
                        Ok(()) | Err(WyrdError::Conflict { .. }) => {}
                        Err(error) => return Err(error),
                    }
                }
                let mut conn = operator
                    .begin_platform_audited()
                    .await
                    .map_err(unavailable)?;
                let start = deletions::start_removal(&mut conn, tenant, claimed.revision)
                    .await
                    .map_err(unavailable)?;
                if matches!(start, RemovalStart::Started(_)) {
                    remove_tenant_tables(&mut conn, tenant)
                        .await
                        .map_err(unavailable)?;
                }
                conn.commit().await.map_err(unavailable)?;
                match start {
                    RemovalStart::Withdrawn(_) => {
                        tracing::warn!(%tenant, "the workspace paid, so its approved erasure is withdrawn");
                        return self.keep(operator, tenant).await;
                    }
                    // The next claim removes the rest, after this decision is kept.
                    RemovalStart::Started(_) => {
                        tracing::info!(%tenant, "workspace removal started");
                        return Ok(());
                    }
                    RemovalStart::Blocked(by) => {
                        tracing::info!(%tenant, ?by, "workspace removal is waiting");
                        RETRY
                    }
                    RemovalStart::NotDue => untold.unwrap_or(IDLE),
                }
            }
            DeletionState::Removing => {
                let mut conn = operator
                    .begin_platform_audited()
                    .await
                    .map_err(unavailable)?;
                let tables = remove_tenant_tables(&mut conn, tenant)
                    .await
                    .map_err(unavailable)?;
                conn.commit().await.map_err(unavailable)?;
                let rows = deletions::remove_rows(operator, tenant)
                    .await
                    .map_err(unavailable)?;
                let retained = RETAINED_TABLES.map(|table| format!("system/{table}"));
                let objects = self
                    .storage
                    .remove_tenant_objects(tenant, &retained)
                    .await
                    .map_err(unavailable)?;
                tracing::info!(%tenant, tables, rows, objects, "workspace removal pass");
                if tables + rows + objects == 0 {
                    let mut conn = operator
                        .begin_platform_audited()
                        .await
                        .map_err(unavailable)?;
                    deletions::finish_removal(&mut conn, tenant, self.backup_retention)
                        .await
                        .map_err(unavailable)?;
                    conn.commit().await.map_err(unavailable)?;
                    tracing::info!(%tenant, "workspace removed from every live store");
                    return Ok(());
                }
                RECHECK
            }
        };
        deletions::look_again(operator, claimed, next)
            .await
            .map_err(unavailable)
    }

    /// Emails every administrator not yet told of the request and returns
    /// how long to wait before trying those left, `None` once nobody is. An
    /// erasure without recovery tells nobody. Without a mail relay everybody is
    /// still to be told, and is once the operator configures one while the
    /// deletion is pending. An administrator without a verified address is
    /// counted in the log and told once they have one; until then the request is
    /// never recorded as announced to all.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails. An undelivered
    /// message is logged and retried by the next pass.
    async fn notify(
        &self,
        state: &PlatformState,
        operator: &OperatorPool,
        tenant: DataTenantId,
        claimed: &WorkspaceDeletionRow,
    ) -> Result<Option<Duration>, WyrdError> {
        let (None, Some(recover_until)) = (claimed.notified_at, claimed.recover_until) else {
            return Ok(None);
        };
        let Some(mail) = &state.auth.application_mail else {
            return Ok(Some(RETRY));
        };
        let Some((slug, name)) = self
            .postgres
            .wyrd()
            .tenant_directory_entry(tenant)
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        let page = state
            .auth
            .public_origin
            .join(&format!("/t/{slug}"))
            .map_err(unavailable)?;
        let mut told = Vec::new();
        let mut again = None;
        let mut unreachable = 0_u32;
        for (user, address) in deletions::administrators_to_notify(operator, tenant)
            .await
            .map_err(unavailable)?
        {
            let Some(address) = address else {
                unreachable += 1;
                continue;
            };
            let sent = match EmailAddress::parse(&address, "address") {
                Ok(to) => {
                    mail.send_workspace_deletion(&to, &name, page.as_str(), recover_until)
                        .await
                }
                Err(error) => Err(error),
            };
            match sent {
                Ok(()) => told.push(user),
                Err(error) => {
                    tracing::warn!(%tenant, %user, %error, "an administrator was not told of the deletion yet");
                    again = Some(RETRY);
                }
            }
        }
        let nobody = again.is_none() && told.is_empty() && claimed.notified.is_empty();
        if unreachable > 0 || nobody {
            tracing::warn!(
                %tenant,
                unreachable,
                "administrators without a verified address were not told of the deletion, or \
                 nobody was"
            );
            again = again.or(Some(UNREACHABLE));
        }
        deletions::notified(operator, claimed, &told, again.is_none())
            .await
            .map_err(unavailable)?;
        Ok(again)
    }
}

/// A decision that took effect here but is not yet safe from a restore.
fn not_recorded() -> WyrdError {
    WyrdError::ServiceUnavailable {
        message: "the workspace changed, but the change is not recorded outside the database yet, \
                  so it is not confirmed; it is retried in the background, so read it again shortly"
            .to_owned(),
        details: json!({ "reason": "not_recorded" }),
    }
}

/// The journal object at `key`.
fn entry(tenant: DataTenantId, key: String) -> ValidatedPath {
    ValidatedPath {
        relative_path: key.clone(),
        full: key,
        data_tenant_id: tenant,
        card_uid: String::new(),
    }
}

/// Runs a deletion pass at startup and then every [`PASS_INTERVAL`] until
/// `shutdown`. All progress is in the stores, so a restart continues it.
pub async fn workspace_deletion_worker(state: PlatformState, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(PASS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            pass = state.deletions.pass(&state) => {
                if let Err(error) = pass {
                    tracing::warn!(%error, "workspace deletion pass could not read its work");
                }
            }
        }
    }
}

/// The workspace's own deletion routes for the `/v1` tenant mount.
pub fn workspace_deletion_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(read_deletion, request_deletion))
        .routes(routes!(restore_workspace))
        .with_state(state)
}

/// Operator deletion and hold routes for the platform plane.
pub fn platform_deletion_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(read_operator_deletion, approve_erasure))
        .routes(routes!(place_hold, release_hold))
        .with_state(state)
}

/// Requires the caller to administer the whole workspace: its policy, which
/// carries billing, and its members. Each permission is audited.
///
/// # Errors
/// Returns `PermissionDeniedRbac` for the first permission the caller lacks.
fn administer(state: &PlatformState, caller: &Caller, operation: &str) -> Result<(), WyrdError> {
    for required in [Permission::policy_write(), Permission::users_manage()] {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            caller,
            &required,
            operation,
            "workspace",
        )?;
    }
    Ok(())
}

/// The status an administrator sees after a read or a change, from a session
/// that did or did not sign in recently.
///
/// # Errors
/// Returns `ServiceUnavailable` when the store fails.
async fn status(
    state: &PlatformState,
    tenant: DataTenantId,
    recent_login: bool,
) -> Result<Json<WorkspaceDeletionStatus>, WyrdError> {
    let (_, workspace_name) = state
        .postgres
        .wyrd()
        .tenant_directory_entry(tenant)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| unavailable("tenant is not in the directory"))?;
    let deletion = state.deletions.latest(tenant).await?;
    let emails_administrators = match &state.auth.application_mail {
        Some(mail) => mail.configured().await?,
        None => false,
    };
    Ok(Json(WorkspaceDeletionStatus {
        tenant_id: tenant,
        workspace_name,
        recovery_days: RECOVERY_DAYS,
        recent_login,
        emails_administrators,
        deletion: deletion.map(|(row, recoverable)| view(&row, recoverable)),
    }))
}

/// One stored deletion as its readers see it.
fn view(row: &WorkspaceDeletionRow, recoverable: bool) -> WorkspaceDeletion {
    WorkspaceDeletion {
        state: match row.state {
            DeletionState::Pending => WorkspaceDeletionState::Pending,
            DeletionState::Restored => WorkspaceDeletionState::Restored,
            DeletionState::Removing => WorkspaceDeletionState::Removing,
            DeletionState::Removed => WorkspaceDeletionState::Removed,
        },
        requested_at: row.requested_at,
        recover_until: row.recover_until,
        recoverable,
        restored_at: row.restored_at,
        removing_at: row.removing_at,
        removed_at: row.removed_at,
        copies_expire_at: row.copies_expire_at,
    }
}

/// Read what deleting this workspace means and where its deletion stands.
///
/// It is one of the few operations a workspace being deleted still answers.
///
/// # Errors
/// Returns a stable Wyrd error without `policy:write` and `users:manage`, or
/// when the store is unavailable.
#[utoipa::path(
    get,
    path = "/tenant/deletion",
    responses(
        (status = 200, description = "The workspace's identity and latest deletion", body = WorkspaceDeletionStatus),
        (status = 401, description = "The request carried no usable session or access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal does not administer the workspace \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or the latest decision is not \
          recorded outside the database yet (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.deletion.read"))]
async fn read_deletion(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    recent: Option<Extension<RecentHumanLogin>>,
) -> Result<Json<WorkspaceDeletionStatus>, WyrdErrorResponse> {
    administer(&state, &caller, "tenant.deletion.read")?;
    Ok(status(&state, caller.data_tenant_id, recent.is_some()).await?)
}

/// Schedule this workspace's permanent deletion.
///
/// The workspace stops at once: its keys, tokens, sessions, scheduled work and
/// plan renewals. Administrators can undo it for 30 days; after that its data
/// is removed. Only a person who signed in within the last five minutes, and
/// who repeats the workspace's exact name and id, can ask.
///
/// # Errors
/// Returns a stable Wyrd error for a body that does not decode or names
/// another workspace, without both permissions or a recent sign-in, when the
/// workspace is already being deleted, or when the store is unavailable.
#[utoipa::path(
    post,
    path = "/tenant/deletion",
    request_body = RequestWorkspaceDeletion,
    responses(
        (status = 201, description = "The workspace has stopped and its deletion is scheduled", body = WorkspaceDeletionStatus),
        (status = 400, description = "The body does not decode, or its id or name is not this \
          workspace's (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable session or access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal does not administer the workspace, or did not \
          sign in as a person within five minutes (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 409, description = "The workspace is already being deleted, or the deployment \
          has no deletion journal (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or the latest decision is not \
          recorded outside the database yet (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.deletion.request"))]
async fn request_deletion(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    recent: Option<Extension<RecentHumanLogin>>,
    body: Result<Json<RequestWorkspaceDeletion>, JsonRejection>,
) -> Result<(StatusCode, Json<WorkspaceDeletionStatus>), WyrdErrorResponse> {
    administer(&state, &caller, "tenant.deletion.request")?;
    if recent.is_none() {
        return Err(WyrdError::RecentLoginRequired {
            message: "sign in again within five minutes to delete this workspace".to_owned(),
            details: json!({}),
        }
        .into());
    }
    let request = decoded(body)?;
    let tenant = caller.data_tenant_id;
    if request.tenant_id != tenant {
        return Err(WyrdError::Validation {
            message: "the request names another workspace".to_owned(),
            details: json!({ "field": "tenant_id" }),
        }
        .into());
    }
    let recovery = Duration::from_hours(24 * u64::from(RECOVERY_DAYS));
    state
        .deletions
        .request(
            tenant,
            caller.principal.id.as_uuid(),
            &request.workspace_name,
            Some(recovery),
        )
        .await?;
    Ok((StatusCode::CREATED, status(&state, tenant, true).await?))
}

/// Undo this workspace's scheduled deletion before its recovery ends.
///
/// The workspace accepts work again. Its paid renewals stay off until an
/// administrator chooses a plan, and data that expired meanwhile stays gone.
///
/// # Errors
/// Returns a stable Wyrd error without both permissions, when the deletion can
/// no longer be undone, or when the store is unavailable.
#[utoipa::path(
    post,
    path = "/tenant/deletion/restore",
    responses(
        (status = 200, description = "The workspace accepts work again", body = WorkspaceDeletionStatus),
        (status = 401, description = "The request carried no usable session or access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal does not administer the workspace \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "No deletion can still be undone \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or the latest decision is not \
          recorded outside the database yet (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.deletion.restore"))]
async fn restore_workspace(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    recent: Option<Extension<RecentHumanLogin>>,
) -> Result<Json<WorkspaceDeletionStatus>, WyrdErrorResponse> {
    administer(&state, &caller, "tenant.deletion.restore")?;
    let tenant = caller.data_tenant_id;
    state
        .deletions
        .restore(tenant, caller.principal.id.as_uuid())
        .await?;
    Ok(status(&state, tenant, recent.is_some()).await?)
}

/// Read one tenant's deletion, what keeps its removal waiting, and its holds.
///
/// # Errors
/// Returns a stable Wyrd error without `tenants:read` or when the platform
/// store is unavailable.
#[utoipa::path(
    get,
    path = "/platform/tenants/{tenant_id}/deletion",
    params(("tenant_id" = DataTenantId, Path, description = "Tenant whose deletion to read")),
    responses(
        (status = 200, description = "The tenant's deletion and holds", body = OperatorWorkspaceDeletion),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant reading not granted (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable, or the latest decision \
          is not recorded outside the database yet (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller))]
async fn read_operator_deletion(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
) -> Result<Json<OperatorWorkspaceDeletion>, WyrdErrorResponse> {
    let Path(tenant) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let authz = platform(&state)?;
    decide(&authz, &caller, &Permission::tenant_read(), tenant)
        .await?
        .commit()
        .await
        .map_err(unavailable)?;
    Ok(operator_status(&state, tenant).await?)
}

/// `tenant`'s deletion and holds as an operator sees them after a read or a
/// change.
///
/// # Errors
/// Returns `ServiceUnavailable` when the store fails or the latest decision is
/// not in the journal yet.
async fn operator_status(
    state: &PlatformState,
    tenant: DataTenantId,
) -> Result<Json<OperatorWorkspaceDeletion>, WyrdError> {
    let deletion = state.deletions.latest(tenant).await?;
    let holds = deletions::holds(&state.deletions.operator()?, tenant)
        .await
        .map_err(unavailable)?;
    Ok(Json(OperatorWorkspaceDeletion {
        tenant_id: tenant,
        blocked_by: deletion
            .iter()
            .flat_map(|(row, _)| &row.blocked_by)
            .map(|block| match block.as_str() {
                "hold" => WorkspaceDeletionBlock::Hold,
                "subscription" => WorkspaceDeletionBlock::Subscription,
                _ => WorkspaceDeletionBlock::Payment,
            })
            .collect(),
        deletion: deletion.map(|(row, recoverable)| view(&row, recoverable)),
        holds: holds
            .into_iter()
            .map(|hold| WorkspaceHold {
                hold_id: hold.hold_id,
                reason: hold.reason,
                placed_by: hold.placed_by,
                placed_at: hold.placed_at,
            })
            .collect(),
    }))
}

/// Approve erasing one workspace whose unpaid subscription reached review.
///
/// Nonpayment never erases anything by itself: day 90 only refers the workspace
/// here. The billing authority is asked again first, and a workspace that paid,
/// reopened or is held is left as it was. Once approved it stops at once and its
/// data is removed as after any deletion, but without the 30 days a workspace's
/// own request leaves to undo it.
///
/// # Errors
/// Returns a stable Wyrd error without recent proof or `tenants:write`, on a
/// deployment without a billing authority or deletion journal, when the
/// workspace is not waiting for review, paid or is held, or when the store or
/// the billing authority is unavailable.
#[utoipa::path(
    post,
    path = "/platform/tenants/{tenant_id}/deletion",
    params(("tenant_id" = DataTenantId, Path, description = "Tenant to erase after review")),
    responses(
        (status = 201, description = "The workspace has stopped for good and its removal is under \
          way; nothing can undo it", body = OperatorWorkspaceDeletion),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session or recent proof required \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant administration not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "The workspace is not waiting for review of an unpaid \
          subscription, a payment settled or may still, a hold is in force, it is already being \
          deleted, or the deployment has no billing authority or deletion journal \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The platform store or the billing authority is unavailable, \
          or the decision is not recorded outside the database yet \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller))]
async fn approve_erasure(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
) -> Result<(StatusCode, Json<OperatorWorkspaceDeletion>), WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path(tenant) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let authz = platform(&state)?;
    decide(&authz, &caller, &Permission::tenant_create(), tenant)
        .await?
        .commit()
        .await
        .map_err(unavailable)?;
    let Some(billing) = &state.subscriptions else {
        return Err(WyrdError::Conflict {
            message: "this deployment sells no subscriptions, so no workspace awaits review of an \
                      unpaid one"
                .to_owned(),
            details: json!({ "reason": "billing_not_configured" }),
        }
        .into());
    };
    state.deletions.journal()?;
    billing.recheck_review(&state, tenant).await?;
    let (_, name) = state
        .postgres
        .wyrd()
        .tenant_directory_entry(tenant)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| unavailable("tenant is not in the directory"))?;
    let by = caller.context.principal_id().as_uuid();
    state.deletions.request(tenant, by, &name, None).await?;
    Ok((StatusCode::CREATED, operator_status(&state, tenant).await?))
}

/// Keep one tenant's data from being removed until this hold is released.
///
/// The caller chooses `hold_id`, so sending the same request again places no
/// second hold. A hold never fences the workspace or extends its recovery.
///
/// # Errors
/// Returns a stable Wyrd error for an invalid body, without recent proof or
/// `tenants:write`, when removal already began, no such tenant exists or the
/// hold was already used, or when the platform store is unavailable.
#[utoipa::path(
    put,
    path = "/platform/tenants/{tenant_id}/holds/{hold_id}",
    params(
        ("tenant_id" = DataTenantId, Path, description = "Tenant to hold"),
        ("hold_id" = Uuid, Path, description = "Identity the caller chose for this hold")
    ),
    request_body = PlaceWorkspaceHoldRequest,
    responses(
        (status = 204, description = "The hold is in force"),
        (status = 400, description = "A path identifier is not a valid UUID, the body does not \
          decode, or the reason is not 1 to 500 characters (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session or recent proof required \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant administration not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "Removal already began, there is no such tenant, or the hold \
          was already released (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable, or the latest decision \
          is not recorded outside the database yet (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller, body))]
async fn place_hold(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    path: Result<Path<(DataTenantId, Uuid)>, PathRejection>,
    body: Result<Json<PlaceWorkspaceHoldRequest>, JsonRejection>,
) -> Result<StatusCode, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path((tenant, hold)) = path.map_err(|rejection| path_rejection(&rejection))?;
    let request = decoded(body)?;
    let reason = request.reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON {
        return Err(WyrdError::Validation {
            message: "a hold needs a reason of 1 to 500 characters".to_owned(),
            details: json!({ "field": "reason" }),
        }
        .into());
    }
    let authz = platform(&state)?;
    let mut decision = decide(&authz, &caller, &Permission::tenant_create(), tenant).await?;
    let by = caller.context.principal_id().as_uuid();
    let placed = deletions::place_hold(&mut decision, tenant, hold, by, reason)
        .await
        .map_err(unavailable)?;
    decision.commit().await.map_err(unavailable)?;
    let operator = state.deletions.operator()?;
    if !placed
        && !deletions::holds(&operator, tenant)
            .await
            .map_err(unavailable)?
            .iter()
            .any(|held| held.hold_id == hold)
    {
        return Err(WyrdError::Conflict {
            message: "this workspace cannot be held: its removal began, it does not exist, or \
                      this hold was already released"
                .to_owned(),
            details: json!({ "field": "hold_id" }),
        }
        .into());
    }
    state.deletions.keep(&operator, tenant).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Release one hold. A deletion whose recovery already ended then proceeds.
///
/// # Errors
/// Returns a stable Wyrd error without recent proof or `tenants:write`, for a
/// hold that is not in force, or when the platform store is unavailable.
#[utoipa::path(
    delete,
    path = "/platform/tenants/{tenant_id}/holds/{hold_id}",
    params(
        ("tenant_id" = DataTenantId, Path, description = "Held tenant"),
        ("hold_id" = Uuid, Path, description = "Hold to release")
    ),
    responses(
        (status = 204, description = "The hold is released"),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session or recent proof required \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant administration not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such hold is in force (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable, or the latest decision \
          is not recorded outside the database yet (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller))]
async fn release_hold(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    path: Result<Path<(DataTenantId, Uuid)>, PathRejection>,
) -> Result<StatusCode, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path((tenant, hold)) = path.map_err(|rejection| path_rejection(&rejection))?;
    let authz = platform(&state)?;
    let mut decision = decide(&authz, &caller, &Permission::tenant_create(), tenant).await?;
    let by = caller.context.principal_id().as_uuid();
    let released = deletions::release_hold(&mut decision, tenant, hold, by)
        .await
        .map_err(unavailable)?;
    decision.commit().await.map_err(unavailable)?;
    if !released {
        return Err(WyrdError::NotFound {
            message: "no such hold is in force".to_owned(),
            details: json!({ "resource": "workspace_hold" }),
        }
        .into());
    }
    state
        .deletions
        .keep(&state.deletions.operator()?, tenant)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
