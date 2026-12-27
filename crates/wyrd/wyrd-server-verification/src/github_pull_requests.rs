//! Pull-request admission into the Verifier queue, and failed-delivery
//! recovery.
//!
//! A signature-verified `pull_request` delivery for a tenant's connected,
//! selected repository is admitted in three steps, each owned elsewhere:
//!
//! 1. [`GithubConnections::pull_request`] mints a narrowed installation
//!    token for the installation the delivery was routed by, then takes the
//!    PR's lock, reads the database observation time and GitHub's current
//!    state of the PR while holding it. The delivered payload only says
//!    which PR to look at: an old delivery never makes old source current,
//!    and a later delivery of the same PR waits until this one decided.
//! 2. Still under the PR's lock, and only while the tenant's connection is
//!    at the revision the token was minted under, it decides on that state:
//!    an observation older than the PR's newest is obsolete; a closed or
//!    draft PR cancels its unfinished work; a source the newest generation
//!    already reviews replays it; any other open source becomes a new
//!    generation, frozen per `pull_request` binding of the selected
//!    Repository with the selecting declaration's accountable principal,
//!    and supersedes the older one, which is deactivated outright when the
//!    selected policy binds nothing. Every outcome commits before anything
//!    else happens.
//! 3. Each reserved execution's input record is staged on the Scribe outbox
//!    under a batch identity derived from its execution ID, and the queue
//!    writer activates it only after Scribe acknowledges the record. The
//!    delivery is answered only once every activation committed, so a
//!    non-2xx answer leaves GitHub's delivery failed and redeliverable, and
//!    a redelivery replays the same reserved executions. Once every
//!    activation committed, the generation's rows of
//!    `bifrost.github.pull_request_reviews`, one per execution, are staged
//!    as first-wins frames that nothing waits for: PR history never holds
//!    back admission, input records or activation. On a queue that selects
//!    progress the input is the execution's history, activation selects it as
//!    revision zero, and a reserved execution whose Verifier could never
//!    record its run is settled as errored instead.
//!
//! GitHub never redelivers a failed delivery itself.
//! [`GithubConnections::recover_deliveries`] scans the App's own delivery
//! log and asks GitHub to redeliver each recent delivery that never got a
//! 2xx answer, so recovery always replays GitHub's original delivery.

use std::collections::BTreeMap;
use std::sync::Mutex;

use bifrost_oracle::tables::github::{AdmissionDisposition, FrozenMember, PullRequestReview};
use tokio::sync::oneshot;
use uuid::Uuid;
use vala_verify_history::HistoryKey;
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, CardPermissionScope};
use wyrd_spec::error::WyrdError;
use wyrd_spec::github_connection::{
    GithubPullRequestReviewRequest, GithubPullRequestReviewResponse,
};
use wyrd_spec::ids::{CardName, CardUid, ExecutionId, IdempotencyKey, RepositoryId};
use wyrd_spec::verification::VerificationError;
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_spec::verification::execution::{PullRequestActivation, PullRequestRef};
use wyrd_spec::verification::state::ExecutionIdentity;
use wyrd_sql::queries::cards::{card_scopes, repository_family_name, selected_repository};
use wyrd_sql::queries::verifier_executions::{
    Admission, Admitted, PullRequestAdmission, PullRequestCause, PullRequestEnd,
    PullRequestExecution, PullRequestGeneration, PullRequestKey, PullRequestPins,
    PullRequestTarget, SubmissionOutcome, VerifierExecutionQueue,
};

use crate::authority::{AuthorityRefusal, BackgroundAuthority};
use crate::domain_state::VerificationState;
use crate::history::FrameOwner;
use crate::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use crate::submissions::{AdmissionReply, Queued};
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_github::app::{GithubApp, PullRequestBody, unavailable};
use wyrd_server_github::connections::{GithubConnections, InstallationAccess};
use wyrd_server_outbox::{ScribeTable, ScribeWrite, stage_cancelled};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::github_installations::GithubSlotBinding;

/// Audit operation of a pull-request admission's `verifier:run` check.
const ADMIT: &str = "verification.pull_request.admit";

/// The audited operation of an explicit fresh-review request.
const REVIEW: &str = "github_connection.review_pull_request";

/// The audited resource of a review request for PR `number` of
/// `repository_id`.
fn review_resource(repository_id: &RepositoryId, number: u64) -> String {
    format!("pull_request:{repository_id}#{number}")
}

/// What asks for a PR observation to be decided.
#[derive(Clone, Copy)]
enum Admitting<'r> {
    /// A provider delivery with this id, of an event that `cause`d it.
    Delivery {
        /// The delivery's id.
        id: &'r str,
        /// The delivered action.
        cause: PullRequestCause,
    },
    /// An explicit fresh-review request by `caller` under `key`.
    Request {
        /// The authenticated requester.
        caller: &'r Caller,
        /// The request's idempotency key.
        key: &'r str,
    },
}

impl Admitting<'_> {
    /// The answer when the observation admits nothing for `reason`: no
    /// work for a delivery, [`WyrdError::GithubPullRequestNotReviewable`]
    /// for a request.
    ///
    /// # Errors
    /// Returns the refusal for a request.
    fn nothing<T>(self, reason: &str) -> Result<Option<T>, WyrdError> {
        match self {
            Self::Delivery { .. } => Ok(None),
            Self::Request { .. } => Err(WyrdError::GithubPullRequestNotReviewable {
                message: format!("the pull request cannot be reviewed now: {reason}"),
                details: serde_json::json!({ "reason": reason }),
            }),
        }
    }
}

use wyrd_server_github::PullRequestEvent;

/// What GitHub's current state of a PR asks for.
#[derive(Debug, PartialEq, Eq)]
enum Observed {
    /// An open, ready PR under review at this source.
    Source {
        /// The PR's title.
        title: String,
        /// The base repository's `owner/name`.
        full_name: String,
        /// Base branch and commit.
        base: PullRequestRef,
        /// Head branch and commit.
        head: PullRequestRef,
        /// Head repository; `None` once a fork is deleted.
        head_repository_id: Option<RepositoryId>,
    },
    /// A PR that ended or went back to draft.
    Ended(PullRequestEnd),
}

impl Observed {
    /// Classify GitHub's current `body`.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub reported a
    /// repository id Wyrd cannot hold or an open PR without its base
    /// repository's name.
    fn of(body: PullRequestBody) -> Result<Self, WyrdError> {
        if body.state != "open" {
            return Ok(Self::Ended(PullRequestEnd::Closed));
        }
        if body.draft {
            return Ok(Self::Ended(PullRequestEnd::Draft));
        }
        let head_repository_id = body
            .head
            .repo
            .map(|repo| RepositoryId::new(repo.id.to_string()))
            .transpose()
            .map_err(|_| unavailable("the pull request read"))?;
        let full_name = body
            .base
            .repo
            .and_then(|repo| repo.full_name)
            .ok_or_else(|| unavailable("the pull request read"))?;
        Ok(Self::Source {
            title: body.title,
            full_name,
            base: PullRequestRef {
                ref_name: body.base.ref_name,
                sha: body.base.sha,
            },
            head: PullRequestRef {
                ref_name: body.head.ref_name,
                sha: body.head.sha,
            },
            head_repository_id,
        })
    }
}

/// Pull-request admission into the Verifier queue.
pub struct GithubPullRequests<'a> {
    /// Shared server state holding connections, verification, and Postgres.
    state: &'a VerificationState,
}

impl<'a> GithubPullRequests<'a> {
    /// Construct a pull-request workflow runner over `state`.
    #[must_use]
    pub const fn new(state: &'a VerificationState) -> Self {
        Self { state }
    }

    /// Borrow the underlying [`GithubConnections`] service.
    fn connections(&self) -> GithubConnections<'a> {
        self.state.github_connections()
    }

    /// The configured App.
    fn app(&self) -> Result<&'a GithubApp, WyrdError> {
        self.connections().app()
    }

    /// Open a tenant connection for `tenant`.
    async fn conn(&self, tenant: DataTenantId) -> Result<TenantConn<'a>, WyrdError> {
        self.connections().conn(tenant).await
    }

    /// Acquire a repository-scoped installation token and its slot binding.
    async fn installation_access(
        &self,
        tenant: DataTenantId,
        installation: Option<i64>,
        repository_id: u64,
    ) -> Result<InstallationAccess, WyrdError> {
        self.connections()
            .installation_access(tenant, installation, repository_id)
            .await
    }

    /// Lock `conn`'s tenant connection slot and verify it is still at `binding`.
    async fn hold_binding(
        conn: &mut TenantConn<'_>,
        binding: GithubSlotBinding,
    ) -> Result<(), WyrdError> {
        GithubConnections::hold_binding(conn, binding).await
    }
    /// Admit `event`, delivery `delivery_id` for `tenant` routed by its
    /// `installation`, into the Verifier queue, returning once every
    /// execution it owes was durably admitted.
    ///
    /// See the [module](self) for the steps. An event that cannot change the
    /// PR's source, a repository the connection no longer reaches, one
    /// without a selected Repository, and an obsolete observation owe no
    /// work and return at once. A binding whose accountable principal may
    /// not run its Verifier settles `errored` with the refusal and runs
    /// nothing.
    ///
    /// One tenant connection and the PR's lock are held across GitHub's one
    /// deadline-bounded PR read; other PRs take other locks, and no
    /// connection-slot or execution row is locked while GitHub answers.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub cannot report
    /// the PR, [`WyrdError::GithubConnectionConflict`]
    /// (`connection_changed`) when the tenant's connection changed while
    /// GitHub answered, [`WyrdError::ServiceUnavailable`] when the
    /// accountable authority cannot be decided now, this process queues no
    /// Verifier work, or an admission was lost before it committed, the
    /// staging refusal, or a registry error. Each leaves the delivery
    /// retryable.
    #[tracing::instrument(skip(self, app, event), fields(operation = "github_connection.pull_request", %tenant, number = event.number))]
    pub async fn pull_request(
        &self,
        app: &GithubApp,
        tenant: DataTenantId,
        installation: i64,
        delivery_id: &str,
        event: &PullRequestEvent,
    ) -> Result<Vec<ExecutionId>, WyrdError> {
        let Some(cause) = event.cause() else {
            return Ok(Vec::new());
        };
        let host = app.settings().host();
        let repository_id = RepositoryId::new(event.repository.id.to_string())
            .map_err(|_| unavailable("the pull request event"))?;
        let key = PullRequestKey {
            host: &host,
            repository_id: &repository_id,
            number: event.number,
        };
        let access = match self
            .installation_access(tenant, Some(installation), event.repository.id)
            .await
        {
            Ok(access) => access,
            Err(
                WyrdError::GithubRepositoryInaccessible { .. }
                | WyrdError::GithubNotConnected { .. },
            ) => {
                tracing::info!("the connection no longer reaches the repository; nothing admitted");
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let admitted = self
            .admit(
                app,
                tenant,
                key,
                access,
                Admitting::Delivery {
                    id: delivery_id,
                    cause,
                },
            )
            .await?;
        Ok(admitted
            .map(|(_, executions)| executions)
            .unwrap_or_default())
    }

    /// Admit a fresh review of one connected pull request by its selected
    /// Repository's whole `pull_request` binding set, as `caller` requested
    /// under `key`, and return the accepted generation and every member
    /// once each is durably admitted or settled.
    ///
    /// The caller needs `cards:read`, then `verifier:run` on every selected
    /// Verifier; members still run under
    /// the selecting declaration's accountable authority. A distinct key
    /// admits a new generation even at the PR's unchanged source and
    /// supersedes the older one. A retry of the same key for the same PR,
    /// concurrent or after a restart, returns the generation it admitted,
    /// even after the PR moved on, and never reactivates superseded work.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubRequestInvalid`] for another host or a
    /// non-numeric repository id, the permission denial,
    /// [`WyrdError::GithubPullRequestNotReviewable`] for a missing, closed
    /// or draft PR or a policy binding no pull requests, the connection
    /// errors of [`Self::installation_access`], and the retryable errors of
    /// [`Self::pull_request`]. None accepts any work.
    #[tracing::instrument(skip(self, caller, key), fields(operation = REVIEW, number = request.number))]
    pub async fn review_pull_request(
        &self,
        caller: &Caller,
        request: &GithubPullRequestReviewRequest,
        key: &IdempotencyKey,
    ) -> Result<GithubPullRequestReviewResponse, WyrdError> {
        let app = self.app()?;
        let host = app.settings().host();
        let invalid = |message: &str| WyrdError::GithubRequestInvalid {
            message: message.to_owned(),
            details: serde_json::json!({ "host": host }),
        };
        if request.host != host {
            return Err(invalid(
                "the request names a host this server is not connected to",
            ));
        }
        let repository = request
            .repository_id
            .as_str()
            .parse::<u64>()
            .map_err(|_| invalid("repository_id is not a GitHub repository id"))?;
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            &Permission::card_read(),
            REVIEW,
            &review_resource(&request.repository_id, request.number),
        )?;
        let tenant = caller.data_tenant_id;
        let access = self.installation_access(tenant, None, repository).await?;
        let key_of = PullRequestKey {
            host: &host,
            repository_id: &request.repository_id,
            number: request.number,
        };
        let (generation, executions) = self
            .admit(
                app,
                tenant,
                key_of,
                access,
                Admitting::Request {
                    caller,
                    key: key.as_str(),
                },
            )
            .await?
            .ok_or_else(|| WyrdError::internal("an accepted review admitted no generation"))?;
        Ok(GithubPullRequestReviewResponse {
            generation,
            executions,
        })
    }

    /// Decide one observation of the PR `key` under its lock, as the
    /// [module](self) describes, for a provider delivery or an explicit
    /// review request, and hand the decided generation off.
    ///
    /// A delivery replays a current generation that already reviews the
    /// source and returns `None` when it owes no work. A request first
    /// replays the generation its key admitted, then never replays a
    /// source, and refuses, without changing state, every outcome that
    /// would admit nothing.
    ///
    /// # Errors
    /// The errors of [`Self::pull_request`] and
    /// [`Self::review_pull_request`].
    async fn admit(
        &self,
        app: &GithubApp,
        tenant: DataTenantId,
        key: PullRequestKey<'_>,
        access: InstallationAccess,
        admitting: Admitting<'_>,
    ) -> Result<Option<(Uuid, Vec<ExecutionId>)>, WyrdError> {
        let InstallationAccess { token, binding, .. } = access;
        let queue = VerifierExecutionQueue::default();
        let mut conn = self.conn(tenant).await?;
        queue
            .lock_pull_request(&mut conn, key)
            .await
            .map_err(registry_db_error)?;
        if let Admitting::Request {
            caller,
            key: request_key,
        } = admitting
            && let Some(generation) = queue
                .requested_pull_request(&mut conn, key, request_key)
                .await
                .map_err(registry_db_error)?
        {
            let uids: Vec<CardUid> = generation
                .executions
                .iter()
                .map(|execution| execution.verifier_card_uid.clone())
                .collect();
            let scopes = card_scopes(&mut conn, &uids).await?;
            conn.commit().await.map_err(registry_db_error)?;
            for uid in &uids {
                self.may_request(caller, scopes.get(uid), key)?;
            }
            tracing::info!("the review request replays the generation its key admitted");
            let executions = self.hand_off(tenant, &generation).await?;
            return Ok(Some((generation.pins.generation, executions)));
        }
        let observed_at = queue
            .observe_pull_request(&mut conn)
            .await
            .map_err(registry_db_error)?;
        let current = app
            .pull_request(
                &token,
                key.repository_id
                    .as_str()
                    .parse()
                    .map_err(|_| unavailable("the pull request key"))?,
                key.number,
            )
            .await?;
        drop(token);
        let Some(current) = current else {
            conn.commit().await.map_err(registry_db_error)?;
            tracing::info!("GitHub no longer shows the pull request; nothing admitted");
            return admitting.nothing("not_found");
        };
        let observed = Observed::of(current)?;
        Self::hold_binding(&mut conn, binding).await?;
        let history = queue
            .lock_pull_request(&mut conn, key)
            .await
            .map_err(registry_db_error)?;
        if history.obsolete(observed_at) {
            conn.commit().await.map_err(registry_db_error)?;
            tracing::info!("a newer observation of the pull request already decided it");
            return match admitting {
                Admitting::Delivery { .. } => Ok(None),
                Admitting::Request { .. } => Err(WyrdError::ServiceUnavailable {
                    message: "a concurrent observation decided the pull request; retry the request"
                        .to_owned(),
                    details: serde_json::json!({}),
                }),
            };
        }
        let (base, head, head_repository_id, title, full_name) = match observed {
            Observed::Ended(end) => {
                if let Admitting::Request { .. } = admitting {
                    conn.commit().await.map_err(registry_db_error)?;
                    return admitting.nothing(match end {
                        PullRequestEnd::Draft => "draft",
                        PullRequestEnd::Closed | PullRequestEnd::Superseded => "closed",
                    });
                }
                let cancelled = queue
                    .deactivate_pull_request(&mut conn, key, observed_at, end)
                    .await
                    .map_err(registry_db_error)?;
                let occurred_at = chrono::Utc::now();
                conn.commit().await.map_err(registry_db_error)?;
                tracing::info!(
                    ?end,
                    cancelled = cancelled.len(),
                    "pull request deactivated"
                );
                stage_cancelled(
                    self.state.bifrost.scribe_outbox(),
                    tenant,
                    cancelled,
                    occurred_at,
                );
                return Ok(None);
            }
            Observed::Source {
                title,
                full_name,
                base,
                head,
                head_repository_id,
            } => (base, head, head_repository_id, title, full_name),
        };
        let (delivery_id, request_key, requester, cause) = match admitting {
            Admitting::Delivery { id, cause } => (Some(id.to_owned()), None, None, cause),
            Admitting::Request { caller, key } => (
                None,
                Some(key.to_owned()),
                Some(caller),
                PullRequestCause::FreshReview,
            ),
        };
        let pins = PullRequestPins {
            source: PullRequestActivation {
                host: key.host.to_owned(),
                repository_id: key.repository_id.clone(),
                number: key.number,
                base,
                head,
                head_repository_id,
            },
            generation: Uuid::now_v7(),
            delivery_id,
            request_key,
            cause,
            title,
            full_name,
        };
        let mut fenced = Vec::new();
        let replay = requester.is_none()
            && history.current.as_ref().is_some_and(|generation| {
                !generation.deactivated && generation.reviews(&pins.source)
            });
        if !replay {
            let targets = match self.targets(&mut conn, tenant, key, requester).await? {
                Some(targets) => targets,
                None if requester.is_some() => {
                    conn.commit().await.map_err(registry_db_error)?;
                    return admitting.nothing("no_bindings");
                }
                None => {
                    let superseded = queue
                        .deactivate_pull_request(
                            &mut conn,
                            key,
                            observed_at,
                            PullRequestEnd::Superseded,
                        )
                        .await
                        .map_err(registry_db_error)?;
                    let occurred_at = chrono::Utc::now();
                    conn.commit().await.map_err(registry_db_error)?;
                    tracing::info!(
                        superseded = superseded.len(),
                        "no selected Repository binds this repository's pull requests"
                    );
                    stage_cancelled(
                        self.state.bifrost.scribe_outbox(),
                        tenant,
                        superseded,
                        occurred_at,
                    );
                    return Ok(None);
                }
            };
            let Admitted {
                outcome: (reserved, superseded),
                cancelled,
            } = queue
                .reserve_pull_request(&mut conn, &pins, observed_at, &targets)
                .await
                .map_err(registry_db_error)?;
            tracing::info!(
                reserved = reserved.len(),
                superseded = superseded.len(),
                "pull request generation admitted"
            );
            fenced = superseded;
            fenced.extend(cancelled);
        }
        let generation = queue
            .lock_pull_request(&mut conn, key)
            .await
            .map_err(registry_db_error)?
            .current;
        let occurred_at = chrono::Utc::now();
        conn.commit().await.map_err(registry_db_error)?;
        stage_cancelled(
            self.state.bifrost.scribe_outbox(),
            tenant,
            fenced,
            occurred_at,
        );
        match generation {
            Some(generation) => {
                let executions = self.hand_off(tenant, &generation).await?;
                Ok(Some((generation.pins.generation, executions)))
            }
            None => Ok(None),
        }
    }

    /// Decide, and audit, that `caller` may request a review run by
    /// Verifier `verifier` of PR `key`: `verifier:run` on the Verifier's
    /// exact registered scope.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationTargetNotFound`] for a Verifier with
    /// no registered Card, and [`WyrdError::PermissionDeniedRbac`] for the
    /// denial.
    fn may_request(
        &self,
        caller: &Caller,
        verifier: Option<&CardPermissionScope>,
        key: PullRequestKey<'_>,
    ) -> Result<(), WyrdError> {
        let verifier = verifier.ok_or_else(unregistered_verifier)?;
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            &Permission::verifier_run(verifier.clone()),
            REVIEW,
            &review_resource(key.repository_id, key.number),
        )
    }

    /// The frozen target of every `pull_request` binding of the Repository
    /// selected for `repository_id`, each under the selecting declaration's
    /// accountable principal; `None` when no Repository is selected or it
    /// binds no pull requests.
    ///
    /// A `requester` of an explicit review must first hold
    /// [`Self::may_request`] for every binding's Verifier, or nothing is
    /// admitted. The principal's current authority is then resolved once
    /// and `verifier:run` is decided, and audited, for each binding's
    /// Verifier; a refusal becomes that binding's settled error. `tenant`'s
    /// Bifrost ingress budget is admitted once for the review, and an
    /// exhausted rejecting budget is every binding's settled error.
    ///
    /// # Errors
    /// Returns the requester's permission denial,
    /// [`WyrdError::ServiceUnavailable`] when the authority or the tenant
    /// policy cannot be decided now, or a registry error.
    async fn targets(
        &self,
        conn: &mut wyrd_sql::TenantConn<'_>,
        tenant: DataTenantId,
        key: PullRequestKey<'_>,
        requester: Option<&Caller>,
    ) -> Result<Option<Vec<PullRequestTarget>>, WyrdError> {
        let Some(name) = repository_family_name(conn, key.repository_id.as_str()).await? else {
            return Ok(None);
        };
        let name = CardName::new(name).map_err(|error| WyrdError::internal(error.to_string()))?;
        let Some(selected) = selected_repository(conn, &name).await? else {
            return Ok(None);
        };
        let bindings = VerifierExecutionQueue::default()
            .pull_request_bindings(conn, &selected.uid)
            .await
            .map_err(registry_db_error)?;
        if bindings.is_empty() {
            return Ok(None);
        }
        let uids: Vec<CardUid> = bindings
            .iter()
            .map(|binding| binding.verifier_card_uid.clone())
            .collect();
        let scopes = card_scopes(conn, &uids).await?;
        if let Some(caller) = requester {
            for uid in &uids {
                self.may_request(caller, scopes.get(uid), key)?;
            }
        }
        let principal = wyrd_runtime::principal::PrincipalId::new(selected.principal);
        let issuer = self
            .state
            .auth
            .tenant_issuer(self.state.bifrost.scribe_outbox());
        let authority = match BackgroundAuthority::new(issuer)
            .accountable(conn, principal)
            .await
            .map_err(wyrd_server_auth::errors::store_unavailable)?
        {
            Ok(authority) => Ok(authority),
            Err(AuthorityRefusal::Rejected(error)) => Err(error),
            Err(AuthorityRefusal::Unavailable) => {
                return Err(WyrdError::ServiceUnavailable {
                    message: "the pull request's accountable authority cannot be decided now"
                        .to_owned(),
                    details: serde_json::json!({}),
                });
            }
        };
        // Each review's results are Bifrost rows; an exhausted rejecting
        // ingress budget settles every binding refused, as a permission
        // refusal does, and an unreadable policy leaves the review to retry.
        let budget = self
            .state
            .decide(
                tenant,
                &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
            )
            .await?;
        let refused = |error: &WyrdError| VerificationError {
            code: error.code().to_owned(),
            message: error.to_string(),
        };
        Ok(Some(
            bindings
                .into_iter()
                .map(|binding| {
                    let authority = match &authority {
                        Ok(authority) => {
                            let caller = Caller::accepted(
                                authority.authority(),
                                authority.attribution().act_principal_id,
                            );
                            scopes
                                .get(&binding.verifier_card_uid)
                                .ok_or_else(unregistered_verifier)
                                .and_then(|scope| {
                                    audit::authorize(
                                        &self.state.auth,
                                        self.state.bifrost.scribe_outbox(),
                                        &caller,
                                        &Permission::verifier_run(scope.clone()),
                                        ADMIT,
                                        &format!("binding:{}", binding.binding_id),
                                    )
                                })
                                .and_then(|()| budget.clone())
                                .map(|()| authority.clone())
                                .map_err(|error| (authority.attribution(), refused(&error)))
                        }
                        Err(error) => Err((Attribution::direct(principal), refused(error))),
                    };
                    PullRequestTarget {
                        binding_id: binding.binding_id,
                        authority,
                    }
                })
                .collect(),
        ))
    }

    /// Stage the input record of every still-reserved, refused or cancelled
    /// execution of `generation`, wait until the queue writer activated or
    /// durably retained each, then stage the generation's review rows.
    ///
    /// The outbox hands a queued execution to its queue only once the whole
    /// write holding its input record completes, so the review rows are
    /// staged after every activation and never awaited: PR history can delay
    /// or fail nothing the handoff waits for. A handoff that stops earlier
    /// records no rows until a replay completes it; a replay offers
    /// identical rows under the same batch identities, even when no input
    /// remains to stage, and Scribe keeps each once.
    ///
    /// A cancelled member may have been superseded before its handoff was
    /// retained, so a replay of its generation, such as a retried review
    /// request key, retains it then; its activation is a no-op. An active
    /// member was activated only after its record was retained, so it is
    /// not staged again.
    ///
    /// Each record is built from the generation's stored pins and
    /// observation time only, so a replay stages byte-identical rows under
    /// the same batch identities and Scribe keeps each once. A refused
    /// member also stages its `errored` status at the observation time; its
    /// activation is a no-op, so it never becomes runnable.
    ///
    /// # Errors
    /// Returns [`WyrdError::ServiceUnavailable`] when this process queues no
    /// Verifier work or an admission was lost before it committed, the
    /// staging refusal, or an internal error for an unencodable record.
    async fn hand_off(
        &self,
        tenant: DataTenantId,
        generation: &PullRequestGeneration,
    ) -> Result<Vec<ExecutionId>, WyrdError> {
        let unretained = || {
            generation.executions.iter().filter(|execution| {
                execution.reserved
                    || execution.refused
                    || execution.status == VerificationExecutionStatus::Cancelled
            })
        };
        let executions: Vec<ExecutionId> = generation
            .executions
            .iter()
            .map(|execution| execution.execution_id)
            .collect();
        if unretained().next().is_none() {
            self.record_review(tenant, generation);
            return Ok(executions);
        }
        let unavailable = || WyrdError::ServiceUnavailable {
            message: "the pull request was not admitted; GitHub may redeliver it".to_owned(),
            details: serde_json::json!({}),
        };
        let scribe = self.state.bifrost.scribe_outbox();
        if !scribe.sink().reaches_scribe() {
            return Err(unavailable());
        }
        let replies = if self.state.postgres.wyrd().selects_progress() {
            self.stage_histories(tenant, generation).await?
        } else {
            self.stage_records(tenant, generation, unretained())?
        };
        for execution in unretained().filter(|execution| execution.refused) {
            self.stage_status(tenant, generation, execution, execution.status);
        }
        for admitted in replies {
            admitted.await.map_err(|_lost| unavailable())?;
        }
        self.record_review(tenant, generation);
        Ok(executions)
    }

    /// Stage the input record of each of `members` and return where its
    /// admission is answered.
    ///
    /// # Errors
    /// Returns the staging refusal, with nothing staged, or an internal error
    /// for an unencodable record.
    fn stage_records<'g>(
        &self,
        tenant: DataTenantId,
        generation: &PullRequestGeneration,
        members: impl Iterator<Item = &'g PullRequestExecution>,
    ) -> Result<Vec<oneshot::Receiver<SubmissionOutcome>>, WyrdError> {
        // Every member's capacity is held before any input is staged, so a
        // full outbox refuses the generation whole.
        let reserved = members
            .map(|execution| Ok((execution, self.state.verification.reserve_submission()?)))
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let mut replies = Vec::with_capacity(reserved.len());
        for (execution, capacity) in reserved {
            let row = ResultPayloadBuilder::new(
                ResultRun {
                    execution_id: execution.execution_id,
                    run_id: None,
                    // The inputs row records no Verifier version.
                    verifier_version: "",
                    card_uid: &execution.card_uid,
                    subject: execution.subject.as_ref(),
                    owner_card_uid: Some(&execution.owner_card_uid),
                    group_id: None,
                    deployment_environment: None,
                    binding_id: Some(execution.binding_id),
                    trigger: None,
                    window: None,
                },
                &execution.verifier_card_uid,
                generation.observed_at,
                generation.observed_at,
            )
            .inputs(InputRecord::PullRequest(&generation.pins.source))
            .map_err(|error| WyrdError::internal(error.to_string()))?;
            let (reply, admitted) = AdmissionReply::channel();
            self.state.verification.submit(
                capacity,
                tenant,
                row,
                Queued {
                    admission: Admission::PullRequest(PullRequestAdmission {
                        execution_id: execution.execution_id,
                        attribution: execution.attribution,
                        input: None,
                    }),
                    claim: None,
                    reply: Some(reply),
                },
            );
            replies.push(admitted);
        }
        Ok(replies)
    }

    /// Stage the first revision of every still-reserved member's history,
    /// which pins the generation's source, and return where each admission is
    /// answered.
    ///
    /// A refused or cancelled member can never be activated, so it gets no
    /// history. A reserved member whose target no longer resolves, or whose
    /// Verifier could never record its run, settles `errored` without one.
    /// The generation's observation time is every member's admission instant,
    /// so a replay stages identical frames.
    ///
    /// # Errors
    /// Returns the staging refusal, or a registry error when a target cannot
    /// be read or a refusal cannot be committed. The members left reserved
    /// are staged again by a replay.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    async fn stage_histories(
        &self,
        tenant: DataTenantId,
        generation: &PullRequestGeneration,
    ) -> Result<Vec<oneshot::Receiver<SubmissionOutcome>>, WyrdError> {
        let verification = &self.state.verification;
        let reserved: Vec<_> = generation
            .executions
            .iter()
            .filter(|e| e.reserved)
            .collect();
        let pairs: Vec<_> = reserved
            .iter()
            .map(|e| (e.verifier_card_uid.clone(), e.card_uid.clone()))
            .collect();
        let targets = verification
            .verifier_cards()
            .resolve_all(self.state.postgres.wyrd(), tenant, &pairs)
            .await
            .map_err(registry_db_error)?;
        let mut runnable = Vec::new();
        let mut refused = Vec::new();
        for (execution, target) in reserved.into_iter().zip(targets) {
            match target {
                Ok(target) => runnable.push((execution, target)),
                Err(refusal) => refused.push((execution, refusal.error())),
            }
        }
        // As the ordinary handoff, all capacity is held before any staging.
        let runnable = runnable
            .into_iter()
            .map(|(execution, target)| Ok((execution, target, verification.reserve_submission()?)))
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let mut replies = Vec::with_capacity(runnable.len());
        for (execution, target, capacity) in runnable {
            let input = vala_verify_history::Admission {
                identity: ExecutionIdentity {
                    verifier: target.verifier.clone(),
                    subject: target.subject.clone(),
                    deployment_environment: None,
                    group_id: None,
                    owner_card_uid: Some(execution.owner_card_uid.clone()),
                },
                inputs: BTreeMap::new(),
                routes: BTreeMap::new(),
                source: Some(vala_verify_history::Source::PullRequest(
                    generation.pins.source.clone(),
                )),
            };
            let key = HistoryKey {
                tenant,
                execution: execution.execution_id,
                admission_at: generation.observed_at,
            };
            let owner =
                FrameOwner::of_input(execution.card_uid.clone(), execution.attribution, &input);
            let (reply, admitted) = AdmissionReply::channel();
            let queued = Queued {
                admission: Admission::PullRequest(PullRequestAdmission {
                    execution_id: execution.execution_id,
                    attribution: execution.attribution,
                    input: None,
                }),
                claim: None,
                reply: Some(reply),
            };
            match verification.submit_history(capacity, key, &owner, &target.spec, &input, queued) {
                Ok(()) => replies.push(admitted),
                Err(error @ WyrdError::VerificationInputTooLarge { .. }) => refused.push((
                    execution,
                    VerificationError {
                        code: error.code().to_owned(),
                        message: error.to_string(),
                    },
                )),
                Err(error) => return Err(error),
            }
        }
        self.refuse_reserved(tenant, generation, &refused).await?;
        Ok(replies)
    }

    /// Settle each of `refused`, still reserved, `errored` with its error and
    /// stage the status of those this call settled.
    ///
    /// # Errors
    /// Returns a registry error when the settlement cannot be committed.
    async fn refuse_reserved(
        &self,
        tenant: DataTenantId,
        generation: &PullRequestGeneration,
        refused: &[(&PullRequestExecution, VerificationError)],
    ) -> Result<(), WyrdError> {
        if refused.is_empty() {
            return Ok(());
        }
        let errors: Vec<_> = refused
            .iter()
            .map(|(execution, error)| (execution.execution_id, error.clone()))
            .collect();
        let mut conn = self
            .state
            .postgres
            .wyrd()
            .tenant_conn(tenant)
            .await
            .map_err(registry_db_error)?;
        let settled = VerifierExecutionQueue::default()
            .refuse_reserved_pull_requests(&mut conn, &errors)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        for (execution, _) in refused {
            if settled.contains(&execution.execution_id) {
                let errored = VerificationExecutionStatus::Errored;
                self.stage_status(tenant, generation, execution, errored);
            }
        }
        Ok(())
    }

    /// Stage `execution`'s `status` at `generation`'s observation time.
    fn stage_status(
        &self,
        tenant: DataTenantId,
        generation: &PullRequestGeneration,
        execution: &PullRequestExecution,
        status: VerificationExecutionStatus,
    ) {
        self.state.bifrost.scribe_outbox().stage(
            tenant,
            ScribeWrite::status(
                execution.execution_id,
                &execution.verifier_card_uid,
                &execution.card_uid,
                status,
                None,
                execution.attribution,
                generation.observed_at,
            ),
        );
    }

    /// Stage `generation`'s `bifrost.github.pull_request_reviews` rows, one
    /// per admitted execution, without waiting for any.
    ///
    /// Each row is built from the generation's stored pins and frozen
    /// references alone and staged as its own first-wins frame keyed by its
    /// execution, so every replay offers identical rows and Scribe keeps
    /// each once. Recording is best effort: an unencodable generation, a
    /// full outbox or an unreachable Scribe loses the rows, which the outbox
    /// counts, and never fails or delays admission.
    fn record_review(&self, tenant: DataTenantId, generation: &PullRequestGeneration) {
        let rows = match review_rows(generation) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(error = %error, "the pull request review rows were not recorded");
                return;
            }
        };
        let scribe = self.state.bifrost.scribe_outbox();
        for (execution, row) in generation.executions.iter().zip(rows) {
            scribe.stage(
                tenant,
                ScribeWrite::Fenced {
                    table: ScribeTable::PullRequestReviews,
                    batch: execution.execution_id.as_uuid(),
                    row,
                    attribution: execution.attribution,
                    activity: None,
                    acked: Mutex::new(None),
                },
            );
        }
    }

    /// Ask GitHub to redeliver failed deliveries via [`GithubConnections`].
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubNotConfigured`] or
    /// [`WyrdError::GithubUnavailable`] when the log cannot be read.
    pub async fn recover_deliveries(&self) -> Result<usize, WyrdError> {
        self.connections().recover_deliveries().await
    }
}

/// The `bifrost.github.pull_request_reviews` rows of `generation`, one per
/// execution in its order, built from its stored pins, frozen references and
/// executions alone, so every replay builds identical rows.
///
/// # Errors
/// Returns an internal error when a row does not fit the table.
fn review_rows(
    generation: &PullRequestGeneration,
) -> Result<Vec<bifrost_oracle::tables::staged::StagedRow>, WyrdError> {
    let source = &generation.pins.source;
    let members = generation
        .executions
        .iter()
        .map(|execution| FrozenMember {
            execution_id: execution.execution_id.to_string(),
            verifier: &execution.verifier,
            disposition: if execution.refused {
                AdmissionDisposition::Refused
            } else {
                AdmissionDisposition::Reserved
            },
            refusal: execution
                .refusal
                .as_ref()
                .map(|error| (error.code.as_str(), error.message.as_str())),
        })
        .collect();
    PullRequestReview {
        host: &source.host,
        repository_id: source.repository_id.as_str(),
        pr_number: i64::try_from(source.number)
            .map_err(|_| WyrdError::internal("a pull request number beyond i64"))?,
        head_sha: &source.head.sha,
        title: &generation.pins.title,
        full_name: &generation.pins.full_name,
        admission_cause: generation.pins.cause.as_str(),
        generation: generation.pins.generation.to_string(),
        observed_at_micros: generation.observed_at.timestamp_micros(),
        repository: &generation.repository,
        request_key: generation.pins.request_key.as_deref(),
        delivery_id: generation.pins.delivery_id.as_deref(),
        members,
    }
    .rows()
    .map_err(|error| WyrdError::internal(format!("pull request review row: {error}")))
}

/// The refusal of a binding or review whose Verifier has no registered Card,
/// so no exact scope can authorize running it.
fn unregistered_verifier() -> WyrdError {
    WyrdError::VerificationTargetNotFound {
        message: "the bound Verifier has no registered Card in this tenant".to_owned(),
        details: serde_json::json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The event `action` with `changes`.
    ///
    /// # Panics
    /// Panics when `changes` does not decode as an event's changes.
    fn event(action: &str, changes: serde_json::Value) -> PullRequestEvent {
        serde_json::from_value(serde_json::json!({
            "action": action,
            "number": 7,
            "repository": {"id": 1},
            "changes": changes,
        }))
        .expect("the event decodes")
    }

    /// Open, reopen, ready, new head, base change, draft conversion and
    /// close are observed, each recording its own action as the cause;
    /// metadata-only edits and other actions are not.
    ///
    /// # Panics
    /// Panics when an action's eligibility or cause differs.
    #[test]
    fn only_source_and_lifecycle_actions_are_observed() {
        for action in [
            "opened",
            "reopened",
            "ready_for_review",
            "synchronize",
            "converted_to_draft",
            "closed",
        ] {
            assert_eq!(
                event(action, serde_json::json!({}))
                    .cause()
                    .map(PullRequestCause::as_str),
                Some(action)
            );
        }
        assert_eq!(
            event(
                "edited",
                serde_json::json!({"base": {"ref": {"from": "main"}}})
            )
            .cause(),
            Some(PullRequestCause::Edited)
        );
        assert_eq!(
            event("edited", serde_json::json!({"title": {"from": "old"}})).cause(),
            None
        );
        for action in ["labeled", "assigned", "review_requested", "locked"] {
            assert_eq!(
                event(action, serde_json::json!({})).cause(),
                None,
                "{action}"
            );
        }
    }

    /// GitHub's current state, not the delivered action, decides: closed
    /// ends, an open draft ends as draft, and an open ready PR is reviewed
    /// at its current base, head and head repository.
    ///
    /// # Panics
    /// Panics when a state is classified otherwise.
    #[test]
    fn current_provider_state_decides_the_observation() {
        let body = |state: &str, draft: bool| -> PullRequestBody {
            serde_json::from_value(serde_json::json!({
                "state": state,
                "draft": draft,
                "title": "Add a feature",
                "base": {"ref": "main", "sha": "b", "repo": {"id": 1, "full_name": "acme/app"}},
                "head": {"ref": "feature", "sha": "h", "repo": {"id": 9}},
            }))
            .expect("the body decodes")
        };
        assert_eq!(
            Observed::of(body("closed", false)).expect("classifies"),
            Observed::Ended(PullRequestEnd::Closed)
        );
        assert_eq!(
            Observed::of(body("closed", true)).expect("classifies"),
            Observed::Ended(PullRequestEnd::Closed)
        );
        assert_eq!(
            Observed::of(body("open", true)).expect("classifies"),
            Observed::Ended(PullRequestEnd::Draft)
        );
        assert_eq!(
            Observed::of(body("open", false)).expect("classifies"),
            Observed::Source {
                title: "Add a feature".to_owned(),
                full_name: "acme/app".to_owned(),
                base: PullRequestRef {
                    ref_name: "main".to_owned(),
                    sha: "b".to_owned()
                },
                head: PullRequestRef {
                    ref_name: "feature".to_owned(),
                    sha: "h".to_owned()
                },
                head_repository_id: Some(RepositoryId::new("9").expect("valid")),
            }
        );
    }
}
