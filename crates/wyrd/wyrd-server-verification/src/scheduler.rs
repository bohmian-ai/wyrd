//! Turns due binding schedules and expired pending groups into Verifier
//! runs.
//!
//! [`VerificationScheduler`] lists tenants with a due scheduled binding
//! through the operator pool, then decides each tenant's due bindings one
//! occurrence per short tenant transaction: [`VerifierExecutionQueue::claim_due`]
//! locks the occurrence with `SKIP LOCKED`, [`BackgroundAuthority`] resolves
//! the owner/SYSTEM authority a run would be accepted under, and
//! [`VerifierExecutionQueue::settle_due`] decides it. A tick that calls for
//! no new run moves the cursor and commits. A run is prepared, never
//! written: the transaction rolls back, [`DriftEngine::select`] freezes its
//! observation population, and its schedule input record is staged with
//! its [`Queued`] admission through `Verification::submit_history`, on the
//! queue and Scribe slots reserved before the claim: the execution's admitted
//! input pins the window and its population, or a group's selection, as
//! revision zero, and the admission selects it. Only once Scribe
//! acknowledges that record does the queue writer admit the run and move the
//! expected cursor in one transaction, so no run is claimable before its
//! input is durable. An occurrence whose Verifier could never record its
//! run is skipped, moving the cursor; such a group is refused, consuming the
//! activity it was selected from.
//!
//! In a process hosting Verifier blocks a separate group loop hands expired
//! pending groups off through [`GroupPoller`]: per item it takes one permit
//! of the shared execution capacity and the same two slots, then in one
//! short transaction claims the pending row with
//! [`VerifierExecutionQueue::claim_due_group`] and pins one snapshot. A new
//! snapshot is prepared and staged like a scheduled run, its admission
//! consuming the pending row's generation, so newer activity stays pending;
//! an existing snapshot consumes the row and commits. The permit is
//! released at handoff, before any Verifier runs. An inactive owner or a
//! rejected owner authority is recorded as one terminal errored group
//! execution in that same transaction, which also consumes the row. A
//! retryable failure rolls back and ends that tenant's group pass, leaving
//! the item pending.
//!
//! A candidate whose occurrence was already decided comes back from the queue
//! writer through its claim. A third loop reports it, reading what was
//! published only when the queue no longer holds the original execution, so
//! that read delays neither the writer nor either other loop. A scheduled
//! candidate takes one of [`SCHEDULED_CANDIDATES`] places before anything is
//! read or staged for it and keeps it until then, so replays awaiting their
//! report are bounded by leaving later occurrences due, never by dropping one.
//!
//! An in-flight set keeps this process from preparing a source again
//! while its staged candidate is outstanding: each claim is held by the
//! candidate's Scribe write and queued admission and released when the
//! admission is written, its replay is reported, or its input record is lost.
//! Another process may still prepare the same source; moving the expected
//! cursor, and the queue's snapshot dedupe, admit at most one run, and the
//! loser's input record stays an unreferenced row. A crash before admission
//! loses nothing durable: the source stays due and is prepared again.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use vala_verify_history::{GroupSelector, HistoryKey, ScheduleSelector};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, GroupId};
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_spec::verification::state::ExecutionIdentity;
use wyrd_spec::verification::{DriftWindow, VerificationError};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::verifier_executions::{
    Admission, DueBinding, DueGroup, DueSettlement, ExecutionAuthority, GroupedAdmission, Prepared,
    QueueCounts, ScheduleOutcome, ScheduleSkip, ScheduleTick, ScheduledAdmission,
    VerifierExecutionQueue,
};
use wyrd_sql::{OperatorPool, SqlError, TenantConn, WyrdPostgres};

use super::authority::{AuthorityRefusal, BackgroundAuthority};
use super::cache::{Db, Target};
use super::control::service::admission_instant;
use super::drift::DriftEngine;
use super::groups::{GroupInput, GroupPollError, GroupPoller};
use super::history::FrameOwner;
use super::prior::PriorOccurrences;
use super::runtime::SubmissionCapacity;
use super::submissions::Queued;
use wyrd_server_auth::tenant_policy::TenantPolicies;

#[cfg(any(test, feature = "test-support"))]
use super::CapabilityCrash;
#[cfg(any(test, feature = "test-support"))]
use super::health::RuntimeCapability;

/// Tenants examined per scheduler pass, most overdue first.
const TENANTS_PER_PASS: i64 = 64;

/// Occurrences or pending groups one tenant may hand off per pass before the
/// next tenant runs.
const TICKS_PER_TENANT: usize = 32;

/// Most scheduled candidates outstanding at once, from before one is prepared
/// until it is admitted, lost, or its replay is reported.
const SCHEDULED_CANDIDATES: usize = 1_024;

/// Most replayed candidates one pass reports, which keeps the statement naming
/// their occurrences well within Oracle's SQL size limit.
const REPLAYS_PER_PASS: usize = 64;

/// One handoff of an expired pending group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupHandoff {
    /// The pinned snapshot was staged as this group execution, admitted, and
    /// the pending generation consumed, once Scribe acknowledges its input.
    Enqueued(ExecutionId),
    /// An identical snapshot's group execution already existed.
    AlreadyEnqueued(ExecutionId),
    /// The owner was inactive or refused; this terminal errored group
    /// execution records why, with nothing evaluated.
    Errored(ExecutionId),
}

/// A due source this process prepares work from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Source {
    /// One scheduled binding's due occurrence.
    Binding(DataTenantId, BindingId),
    /// One binding's pending group.
    Group(DataTenantId, BindingId, GroupId),
}

/// The sources this process has staged candidates for that are not yet
/// admitted, reported or lost. Each entry's candidate reserved its place first:
/// a queue slot and, for a schedule, one of [`SCHEDULED_CANDIDATES`].
///
/// The queue writer hands a replayed candidate back through the claim it
/// holds; the next replay pass takes and reports them, so nobody waits.
#[derive(Debug, Default)]
struct InFlightSet {
    /// The claimed sources.
    sources: Mutex<HashSet<Source>>,
    /// Replayed candidates no pass has reported yet, each still holding its
    /// claim.
    replayed: Mutex<Vec<Replay>>,
}

impl InFlightSet {
    /// Claim `source`, holding `place` with it, or `None` when a candidate of
    /// it is outstanding.
    fn claim(
        self: &Arc<Self>,
        source: Source,
        place: Option<OwnedSemaphorePermit>,
    ) -> Option<Arc<InFlight>> {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(source.clone())
            .then(|| {
                Arc::new(InFlight {
                    source,
                    set: Arc::downgrade(self),
                    _place: place,
                })
            })
    }

    /// The claimed sources of `tenant` matching `pick`, which the next claim
    /// passes over.
    fn claimed<T>(&self, pick: impl Fn(&Source) -> Option<T>) -> Vec<T> {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(pick)
            .collect()
    }

    /// Take the oldest candidate handed back and the others that share its
    /// report, at most [`REPLAYS_PER_PASS`]; empty when none waits.
    fn take_replayed(&self) -> Vec<Replay> {
        let mut waiting = self.replayed.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.is_empty() {
            return Vec::new();
        }
        let oldest = waiting.remove(0);
        let mut room = REPLAYS_PER_PASS - 1;
        let (mut taken, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *waiting)
            .into_iter()
            .partition(|other| {
                let shares = room > 0 && oldest.shares_report(other);
                room -= usize::from(shares);
                shares
            });
        *waiting = rest;
        taken.push(oldest);
        taken
    }
}

/// One candidate whose occurrence was decided earlier, awaiting its report,
/// with only what recovering its original execution takes.
///
/// Dropping it is its report: it is counted then, as resolved or not, whether
/// a pass finished with it or its scheduler stopped first. Its claim is
/// released after that.
#[derive(Debug)]
struct Replay {
    /// The binding's tenant.
    tenant: DataTenantId,
    /// The occurrence's binding, due time and candidate execution.
    occurrence: ScheduleTick,
    /// The candidate execution.
    candidate: ExecutionId,
    /// The occurrence's window.
    window: DriftWindow,
    /// The authority it was prepared under, which its original is read for.
    authority: ExecutionAuthority,
    /// The occurrence's original execution, once known.
    original: Option<ExecutionId>,
    /// The claim kept until it is reported.
    _claim: Arc<InFlight>,
}

impl Replay {
    /// Whether one pass reports `other` too: both originals are known, or both
    /// are looked up for the same accountable owner, delegation included, so
    /// one statement may ask for them.
    fn shares_report(&self, other: &Self) -> bool {
        let (mine, theirs) = (&self.authority, &other.authority);
        self.original.is_some() == other.original.is_some()
            && self.tenant == other.tenant
            && mine.attribution() == theirs.attribution()
            && mine.authority().delegation_chain == theirs.authority().delegation_chain
    }

    /// The tick reporting it as it stands.
    fn tick(&self) -> ScheduleTick {
        ScheduleTick {
            outcome: ScheduleOutcome::Replayed {
                candidate: self.candidate,
                original: self.original,
            },
            ..self.occurrence
        }
    }
}

impl Drop for Replay {
    /// Counts its tick, logging one still without its original.
    fn drop(&mut self) {
        if self.original.is_none() {
            tracing::warn!(
                tenant = %self.tenant,
                binding_id = %self.occurrence.binding_id,
                execution_id = %self.candidate,
                "scheduled occurrence was already decided and its execution is not visible"
            );
        }
        count_tick(&self.tick());
    }
}

/// One process-local claim on a due source, shared by its candidate's
/// Scribe write and queued admission and released when the last drops: once
/// the admission is written, its input record is lost, or the candidate is
/// abandoned before staging. A replayed candidate keeps it until reported.
#[derive(Debug)]
pub struct InFlight {
    /// The claimed source.
    source: Source,
    /// The set the claim is released from. Weak because that set holds the
    /// claims of its unreported replays.
    set: Weak<InFlightSet>,
    /// A scheduled candidate's place among [`SCHEDULED_CANDIDATES`]; `None`
    /// for a group.
    _place: Option<OwnedSemaphorePermit>,
}

impl InFlight {
    /// Hand `admission` of `tenant` back to its producer with this claim: its
    /// occurrence was decided earlier, by `live` if the queue still holds that
    /// execution. Never waits. Once its scheduler is gone it is reported as it
    /// stands.
    pub(crate) fn replayed(
        self: &Arc<Self>,
        tenant: DataTenantId,
        admission: &ScheduledAdmission,
        live: Option<ExecutionId>,
    ) {
        let candidate = admission.job.execution_id;
        let replay = Replay {
            tenant,
            occurrence: admission.tick(ScheduleOutcome::Enqueued(candidate)),
            candidate,
            window: admission.window,
            authority: admission.job.authority().clone(),
            original: live,
            _claim: Arc::clone(self),
        };
        if let Some(set) = self.set.upgrade() {
            set.replayed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(replay);
        }
    }
}

impl Drop for InFlight {
    /// Releases the claim when its last holder drops: removes the source from
    /// the shared in-flight set so a later poll may claim it again. A poisoned
    /// set is recovered, since removing one entry cannot leave it torn.
    fn drop(&mut self) {
        if let Some(set) = self.set.upgrade() {
            set.sources
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.source);
        }
    }
}

/// What one claimed source's transaction decided, reported as `O`.
enum Step<'c, O> {
    /// Settled without new work; the connection commits it.
    Settled(TenantConn<'c>, O),
    /// New work and its claim, rolled back, to stage.
    Candidate(O, Box<SelectedHistory>),
}

/// A candidate and the first revision of its history.
struct SelectedHistory {
    /// The execution to admit.
    admission: Admission,
    /// The claim on its due source.
    claim: Arc<InFlight>,
    /// Where its history is stored, fixing its admission instant.
    key: HistoryKey,
    /// Who its history is stored for.
    owner: FrameOwner,
    /// The exact Verifier and subject it runs.
    target: Arc<Target>,
    /// The frozen selection it is admitted with.
    input: vala_verify_history::Admission,
}

impl SelectedHistory {
    /// `admission` of `target` over `source`, for its group and owner root
    /// `scope`, admitted now and readable through `parent`.
    fn new(
        tenant: DataTenantId,
        parent: &CardUid,
        target: Arc<Target>,
        (group_id, owner_card_uid): (Option<GroupId>, Option<CardUid>),
        source: vala_verify_history::Source,
        admission: Admission,
        claim: Arc<InFlight>,
    ) -> Self {
        let input = vala_verify_history::Admission {
            identity: ExecutionIdentity {
                verifier: target.verifier.clone(),
                subject: target.subject.clone(),
                deployment_environment: None,
                group_id,
                owner_card_uid,
            },
            inputs: BTreeMap::new(),
            routes: BTreeMap::new(),
            source: Some(source),
        };
        Self {
            key: HistoryKey {
                tenant,
                execution: admission.execution_id(),
                admission_at: admission_instant(),
            },
            owner: FrameOwner::of_input(parent.clone(), admission.attribution(), &input),
            input,
            admission,
            claim,
            target,
        }
    }

    /// `admission` of the occurrence `due`, over `selector`, admitted now.
    fn scheduled(
        tenant: DataTenantId,
        due: &DueBinding,
        target: Arc<Target>,
        admission: ScheduledAdmission,
        claim: Arc<InFlight>,
        selector: ScheduleSelector,
    ) -> Self {
        Self::new(
            tenant,
            &due.card_uid,
            target,
            (None, admission.job.owner_card_uid()),
            vala_verify_history::Source::Schedule(selector),
            Admission::Scheduled(admission),
            claim,
        )
    }

    /// `admission` of the pending group `due`, over `selector`, admitted now.
    fn grouped(
        tenant: DataTenantId,
        due: &DueGroup,
        target: Arc<Target>,
        admission: GroupedAdmission,
        claim: Arc<InFlight>,
        selector: GroupSelector,
    ) -> Self {
        Self::new(
            tenant,
            &due.card_uid,
            target,
            (Some(due.group_id.clone()), admission.job.owner_card_uid()),
            vala_verify_history::Source::Group(selector),
            Admission::Grouped(admission),
            claim,
        )
    }
}

/// What became of one candidate offered as a history.
enum Staging {
    /// Staged, to be admitted once acknowledged.
    Staged,
    /// Its occurrence can never be recorded and was skipped.
    Skipped(ScheduleTick),
    /// Its group can never be recorded; this terminal execution says so.
    Refused(ExecutionId),
    /// Not staged; its source stays due.
    Due,
}

/// The group loop's snapshot reader and the shared execution capacity each
/// handoff takes one permit of.
struct Groups {
    /// Pins and enqueues one pending group's snapshot.
    poller: GroupPoller,
    /// Execution capacity shared with the runner's claim loop.
    capacity: Arc<Semaphore>,
}

/// Owner of the binding-schedule loop.
pub struct VerificationScheduler {
    /// Wyrd Postgres owner that opens every tenant-scoped schedule transaction.
    postgres: WyrdPostgres,
    /// Operator pool for the cross-tenant due list and queue depth.
    operator: OperatorPool,
    /// Queue policies and transitions.
    queue: VerifierExecutionQueue,
    /// Resolves the owner/SYSTEM authority each scheduled run is accepted under.
    authority: BackgroundAuthority,
    /// Freezes each scheduled run's observation population.
    drift: DriftEngine,
    /// What was published of occurrences whose execution left the queue.
    prior: PriorOccurrences,
    /// The process tenant policy cache each tenant's new scheduled work is
    /// admitted against.
    policies: Arc<TenantPolicies>,
    /// Idle wait between passes.
    poll_interval: Duration,
    /// Pending group handoff, present only where Verifier blocks are hosted.
    groups: Option<Groups>,
    /// Sources whose staged candidates are outstanding.
    in_flight: Arc<InFlightSet>,
    /// The places of outstanding scheduled candidates, taken before one is
    /// prepared.
    candidates: Arc<Semaphore>,
    /// Test-only crash switch.
    #[cfg(any(test, feature = "test-support"))]
    crash: Option<CapabilityCrash>,
    /// Test-only: treat every claimed pending group as overdue.
    #[cfg(any(test, feature = "test-support"))]
    overdue: bool,
}

impl VerificationScheduler {
    /// Build a scheduler over the Wyrd Postgres owner, the operator pool, the
    /// queue, the background authority resolver, the Drift engine that
    /// freezes each scheduled run's population, and the tenant policy cache
    /// that admits each tenant's new scheduled work.
    ///
    /// The scheduler carries no clock: every due decision is PostgreSQL's, and
    /// `poll_interval` is only this process's idle wait between passes.
    #[must_use]
    pub fn new(
        postgres: WyrdPostgres,
        operator: OperatorPool,
        queue: VerifierExecutionQueue,
        authority: BackgroundAuthority,
        drift: DriftEngine,
        policies: Arc<TenantPolicies>,
        poll_interval: Duration,
    ) -> Self {
        Self {
            postgres,
            operator,
            queue,
            authority,
            prior: PriorOccurrences::new(drift.state().clone()),
            drift,
            policies,
            poll_interval,
            groups: None,
            in_flight: Arc::default(),
            candidates: Arc::new(Semaphore::new(SCHEDULED_CANDIDATES)),
            #[cfg(any(test, feature = "test-support"))]
            crash: None,
            #[cfg(any(test, feature = "test-support"))]
            overdue: false,
        }
    }

    /// Also hand off expired pending groups through `poller`, taking one
    /// permit of `capacity`, the execution capacity the runner's claim loop
    /// shares, per handoff.
    #[must_use]
    pub fn with_groups(mut self, poller: GroupPoller, capacity: Arc<Semaphore>) -> Self {
        self.groups = Some(Groups { poller, capacity });
        self
    }

    /// Let `crash` panic this scheduler's loop.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_crash(mut self, crash: CapabilityCrash) -> Self {
        self.crash = Some(crash);
        self
    }

    /// Treat every claimed pending group as more than five minutes past due.
    ///
    /// A group's due time is also its selection cutoff, so a test cannot age
    /// a group past the incomplete-snapshot bound without excluding the rows
    /// it wrote; this reaches that bound's error over current rows.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_overdue_groups(mut self) -> Self {
        self.overdue = true;
        self
    }

    /// Hold at most `places` outstanding scheduled candidates, so a test can
    /// fill them.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_candidate_places(mut self, places: usize) -> Self {
        self.candidates = Arc::new(Semaphore::new(places));
        self
    }

    /// Claim `admission` of `tenant` and hand it back as the queue writer does
    /// when it finds the occurrence decided and its execution gone.
    ///
    /// # Panics
    /// Panics when no place is free or its binding is already claimed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn hand_back_unresolved(&self, tenant: DataTenantId, admission: &ScheduledAdmission) {
        let place = Arc::clone(&self.candidates).try_acquire_owned();
        self.in_flight
            .claim(
                Source::Binding(tenant, admission.binding_id),
                Some(place.expect("a place is free")),
            )
            .expect("the binding is unclaimed")
            .replayed(tenant, admission, None);
    }

    /// The plan of the statement a replay pass asks for `admissions` with, all
    /// of one owner of `tenant`, run to its end.
    ///
    /// # Errors
    /// Returns why the read failed.
    ///
    /// # Panics
    /// Panics when `admissions` is empty or the tenant has no lifecycle table.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn plan_replays(
        &self,
        tenant: DataTenantId,
        admissions: &[ScheduledAdmission],
    ) -> Result<String, String> {
        let occurrences: Vec<_> = admissions
            .iter()
            .map(|one| (one.binding_id, one.window))
            .collect();
        let authority = admissions[0].job.authority();
        self.prior.plan(tenant, authority, &occurrences).await
    }

    /// Run the cron loop, the replay loop and, where groups are hosted, the
    /// group loop until `stop` is cancelled.
    ///
    /// Each loop finishes its pass before sleeping the poll interval, so slow
    /// group snapshot or published reads never delay cron occurrences. A failed pass is
    /// logged and retried on the next interval; the loops only return on
    /// `stop`.
    ///
    /// The depth report and the idle wait race `stop` directly. A pass
    /// observes `stop` only at its occurrence linearization point (see
    /// [`Self::pass`]), so every occurrence has a known outcome when the loop
    /// returns: rolled back, or committed and admitted before closure.
    ///
    /// # Panics
    /// Panics under `test-support` when a test armed a scheduler crash.
    ///
    /// # Cancellation
    /// Cancellation before an occurrence's commit is selected rolls it back;
    /// a selected commit is awaited to its result before the loop returns.
    pub async fn run(self: Arc<Self>, stop: CancellationToken) {
        tokio::join!(
            self.cron_loop(&stop),
            self.group_loop(&stop),
            self.replay_loop(&stop)
        );
    }

    /// Run cron passes every poll interval until `stop` is cancelled.
    ///
    /// # Panics
    /// Panics under `test-support` when a test armed a scheduler crash.
    ///
    /// # Cancellation
    /// As [`Self::run`].
    async fn cron_loop(&self, stop: &CancellationToken) {
        loop {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(crash) = &self.crash {
                crash.check(RuntimeCapability::Scheduler);
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                reported = self.report_depth() => if let Err(error) = reported {
                    tracing::warn!(%error, "verification queue depth read failed");
                }
            }
            if let Err(error) = self.pass(stop).await {
                tracing::warn!(%error, "verification scheduler pass failed");
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(self.poll_interval) => {}
            }
        }
    }

    /// Run group passes every poll interval until `stop` is cancelled; a
    /// process hosting no groups returns at once.
    ///
    /// # Cancellation
    /// As [`Self::run`].
    async fn group_loop(&self, stop: &CancellationToken) {
        if self.groups.is_none() {
            return;
        }
        loop {
            if let Err(error) = self.group_pass(stop).await {
                tracing::warn!(%error, "verification group pass failed");
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(self.poll_interval) => {}
            }
        }
    }

    /// Run replay passes until `stop` is cancelled, waiting the poll interval
    /// whenever one finds nothing to report. Those still waiting then are
    /// reported as they stand, without a lookup.
    ///
    /// # Cancellation
    /// As [`Self::replay_pass`].
    async fn replay_loop(&self, stop: &CancellationToken) {
        loop {
            if !self.replay_pass(stop).await.is_empty() {
                continue;
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(self.poll_interval) => {}
            }
        }
    }

    /// Report the oldest candidate the queue writer handed back to this
    /// scheduler, naming the execution its occurrence first had, together with
    /// others of the same owner.
    ///
    /// The queue already named the live ones. The rest are looked up in what
    /// was published, in one statement under the one authority they were
    /// prepared with, so a pass never reads for two owners; another owner's
    /// wait for the next pass. Nothing is changed: one that nothing published
    /// names, because it lags, failed to read, or disagrees, is reported
    /// unresolved, since absence never proves it was not admitted. A pass with
    /// nothing to look up reads nothing.
    ///
    /// Each candidate's claim and place are released once it is reported.
    ///
    /// # Cancellation
    /// Once `stop` is cancelled the lookup is abandoned and its candidates are
    /// reported as they stand.
    #[tracing::instrument(name = "verification.schedule.pass", skip_all, fields(pass = "replay"))]
    pub async fn replay_pass(&self, stop: &CancellationToken) -> Vec<ScheduleTick> {
        let mut replays = self.in_flight.take_replayed();
        if let Some(Replay {
            tenant,
            authority,
            original: None,
            ..
        }) = replays.first()
        {
            let tenant = *tenant;
            let occurrences: Vec<_> = replays
                .iter()
                .map(|one| (one.occurrence.binding_id, one.window))
                .collect();
            let published = tokio::select! {
                biased;
                () = stop.cancelled() => Ok(BTreeMap::new()),
                published = self.prior.published(tenant, authority, &occurrences) => published,
            };
            match published {
                Ok(published) => {
                    for (position, execution) in published {
                        replays[position].original = Some(execution);
                    }
                }
                Err(error) => {
                    tracing::warn!(%tenant, %error, "published schedule occurrences could not be read");
                }
            }
        }
        replays.iter().map(Replay::tick).collect()
    }

    /// Schedule every due occurrence PostgreSQL considers due until `stop` is
    /// cancelled.
    ///
    /// Returns the ticks committed. Each tenant gets at most
    /// [`TICKS_PER_TENANT`] occurrences per pass, so one tenant's backlog
    /// cannot starve another's schedule; a tenant whose transaction fails is
    /// logged and skipped without stopping the pass. No tenant or occurrence
    /// starts once `stop` is cancelled.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the cross-tenant due list cannot be read.
    ///
    /// # Cancellation
    /// See [`Self::schedule_tenant`]: cancellation rolls back an uncommitted
    /// occurrence and never interrupts a selected commit.
    #[tracing::instrument(name = "verification.schedule.pass", skip_all, fields(pass = "cron"))]
    pub async fn pass(&self, stop: &CancellationToken) -> Result<Vec<ScheduleTick>, SqlError> {
        let started = Instant::now();
        let tenants = tokio::select! {
            biased;
            () = stop.cancelled() => return Ok(Vec::new()),
            tenants = self.queue.tenants_with_due_bindings(&self.operator, TENANTS_PER_PASS) => tenants,
        };
        let tenants = match tenants {
            Ok(tenants) => tenants,
            Err(error) => return record_pass("cron", started, Err(SqlError::from(error))),
        };
        let mut ticks = Vec::new();
        for tenant in tenants {
            if stop.is_cancelled() {
                break;
            }
            if let Err(error) = self.schedule_tenant(tenant, stop, &mut ticks).await {
                tracing::warn!(%tenant, %error, "tenant verification schedule failed");
            }
        }
        record_pass("cron", started, Ok(ticks))
    }

    /// Hand off every expired pending group PostgreSQL considers due until
    /// `stop` is cancelled, returning each committed handoff's outcome.
    ///
    /// Visits at most [`TENANTS_PER_PASS`] most-overdue tenants and hands off
    /// at most [`TICKS_PER_TENANT`] groups per tenant, sequentially. A tenant
    /// whose handoff fails is logged and skipped without stopping the pass. A
    /// process hosting no groups hands off nothing.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the cross-tenant due list cannot be read.
    ///
    /// # Cancellation
    /// As [`Self::pass`].
    #[tracing::instrument(name = "verification.schedule.pass", skip_all, fields(pass = "group"))]
    pub async fn group_pass(
        &self,
        stop: &CancellationToken,
    ) -> Result<Vec<GroupHandoff>, SqlError> {
        let Some(groups) = &self.groups else {
            return Ok(Vec::new());
        };
        let started = Instant::now();
        let tenants = tokio::select! {
            biased;
            () = stop.cancelled() => return Ok(Vec::new()),
            tenants = self.queue.tenants_with_due_groups(&self.operator, TENANTS_PER_PASS) => tenants,
        };
        let tenants = match tenants {
            Ok(tenants) => tenants,
            Err(error) => return record_pass("group", started, Err(SqlError::from(error))),
        };
        let mut handed = Vec::new();
        for tenant in tenants {
            if stop.is_cancelled() {
                break;
            }
            if let Err(error) = self
                .hand_off_groups(groups, tenant, stop, &mut handed)
                .await
            {
                tracing::warn!(%tenant, %error, "tenant group handoff failed");
            }
        }
        record_pass("group", started, Ok(handed))
    }

    /// Decide up to [`TICKS_PER_TENANT`] due occurrences of `tenant`, one
    /// transaction each, appending every tick to `ticks`.
    ///
    /// Each occurrence first takes one of [`SCHEDULED_CANDIDATES`] places and
    /// reserves one Scribe outbox slot and one queue slot; none ends the
    /// tenant's pass before any claim, leaving its occurrences due. A staged
    /// candidate keeps its place until it is admitted, lost, or its replay is
    /// reported. Bindings with an
    /// outstanding candidate are passed over. A settled tick commits. A run
    /// is claimed in flight, rolled back, its population selected, and its
    /// input record staged with its admission, reported as
    /// [`ScheduleOutcome::Enqueued`]; a failed selection releases the claim,
    /// leaving the occurrence due, and ends the tenant's pass.
    ///
    /// Committing a settled tick or staging a candidate is the occurrence's
    /// linearization point. Everything before it races `stop`; if `stop`
    /// wins, the dropped transaction rolls back and the method returns. A
    /// selected commit is awaited without cancellation, so its result is
    /// always known, and no later occurrence starts when `stop` arrived
    /// meanwhile.
    ///
    /// # Errors
    /// Returns [`SqlError`] when a tenant transaction fails; earlier ticks
    /// stay committed or staged.
    ///
    /// # Cancellation
    /// Cancellation before the linearization point rolls back the
    /// in-progress occurrence; a selected commit completes before returning.
    async fn schedule_tenant(
        &self,
        tenant: DataTenantId,
        stop: &CancellationToken,
        ticks: &mut Vec<ScheduleTick>,
    ) -> Result<(), SqlError> {
        let Some(rejected) = self.admit(tenant).await else {
            return Ok(());
        };
        let verification = self.drift.verification();
        for _ in 0..TICKS_PER_TENANT {
            let Ok(place) = Arc::clone(&self.candidates).try_acquire_owned() else {
                tracing::warn!(%tenant, "every scheduled candidate place is taken; occurrences stay due");
                return Ok(());
            };
            let Ok(capacity) = verification.reserve_submission() else {
                tracing::warn!(%tenant, "the Scribe or queue outbox share is full; occurrences stay due");
                return Ok(());
            };
            let skip = self.in_flight.claimed(|source| match source {
                Source::Binding(owner, binding) if *owner == tenant => Some(*binding),
                _ => None,
            });
            let applied = async {
                let mut conn = self.postgres.tenant_conn(tenant).await?;
                let Some(due) = self.queue.claim_due(&mut conn, &skip).await? else {
                    return Ok::<_, SqlError>(None);
                };
                let authority = match due.owner() {
                    _ if rejected.is_some() => Err(ScheduleSkip::BudgetRejected),
                    Some((owner, root)) => self
                        .authority
                        .resolve(&mut conn, owner, root)
                        .await?
                        .map_err(|_| ScheduleSkip::AuthorityUnavailable),
                    None => Err(ScheduleSkip::AuthorityUnavailable),
                };
                let prepared = due.clone();
                let admitted = match authority {
                    Ok(authority) => {
                        let target = verification
                            .verifier_cards()
                            .resolve(
                                Db::Conn(conn.transaction()),
                                tenant,
                                &due.verifier_card_uid,
                                &due.card_uid,
                            )
                            .await?;
                        match target {
                            Ok(target) => Ok((authority, target)),
                            Err(refusal) => Err(ScheduleSkip::Refused(refusal)),
                        }
                    }
                    Err(skip) => Err(skip),
                };
                let (authority, target) = match admitted {
                    Ok((authority, target)) => (Ok(authority), Some(target)),
                    Err(skip) => (Err(skip), None),
                };
                let admission = match self.queue.settle_due(&mut conn, due, authority).await? {
                    DueSettlement::Settled(tick) => return Ok(Some(Step::Settled(conn, tick))),
                    DueSettlement::Candidate(admission) => *admission,
                };
                // Only an accepted authority, which has its target, is admitted.
                let Some(target) = target else {
                    return Ok(None);
                };
                let Some(claim) = self
                    .in_flight
                    .claim(Source::Binding(tenant, admission.binding_id), Some(place))
                else {
                    return Ok(None);
                };
                drop(conn);
                let tick = admission.tick(ScheduleOutcome::Enqueued(admission.job.execution_id));
                match self.selector(tenant, &prepared, &admission).await {
                    Ok(selector) => Ok(Some(Step::Candidate(
                        tick,
                        Box::new(SelectedHistory::scheduled(
                            tenant, &prepared, target, admission, claim, selector,
                        )),
                    ))),
                    Err(error) => {
                        tracing::warn!(%tenant, binding_id = %prepared.binding_id, %error, "scheduled population selection failed; the occurrence stays due");
                        Ok(None)
                    }
                }
            };
            let applied = tokio::select! {
                biased;
                () = stop.cancelled() => return Ok(()),
                applied = applied => applied?,
            };
            let tick = match applied {
                None => return Ok(()),
                Some(Step::Settled(conn, tick)) => {
                    conn.commit().await?;
                    tick
                }
                Some(Step::Candidate(tick, history)) => {
                    match self.submit_history(tenant, capacity, *history).await? {
                        Staging::Staged => tick,
                        Staging::Skipped(skipped) => skipped,
                        Staging::Refused(_) | Staging::Due => return Ok(()),
                    }
                }
            };
            count_tick(&tick);
            ticks.push(tick);
            if stop.is_cancelled() {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Stage the first revision of `history` and admit it once Scribe
    /// acknowledges every frame.
    ///
    /// A source no execution can record is settled instead, because selecting
    /// it again would change nothing: an occurrence is skipped, moving its
    /// cursor, and a group is refused, consuming only the activity it was
    /// selected from. One the outboxes have no room for stays due.
    ///
    /// # Errors
    /// Returns [`SqlError`] when that settlement cannot be committed; the
    /// source then stays due.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    async fn submit_history(
        &self,
        tenant: DataTenantId,
        capacity: SubmissionCapacity,
        history: SelectedHistory,
    ) -> Result<Staging, SqlError> {
        let SelectedHistory {
            admission,
            claim,
            key,
            owner,
            target,
            input,
        } = history;
        let queued = Queued {
            admission: admission.clone(),
            claim: Some(claim),
            reply: None,
            confirmation: None,
        };
        let verification = self.drift.verification();
        let Err(error) =
            verification.submit_history(|| Ok(capacity), key, &owner, &target.spec, &input, queued)
        else {
            return Ok(Staging::Staged);
        };
        tracing::warn!(%tenant, execution_id = %key.execution, %error, "a due source was not staged");
        if !matches!(error, WyrdError::VerificationInputTooLarge { .. }) {
            return Ok(Staging::Due);
        }
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let settled = match &admission {
            Admission::Scheduled(admission) => Staging::Skipped(
                self.queue
                    .skip_scheduled(&mut conn, admission, ScheduleSkip::InputTooLarge)
                    .await?,
            ),
            Admission::Grouped(admission) => self
                .queue
                .refuse_grouped(&mut conn, admission, &VerificationError::from(&error))
                .await?
                .map_or(Staging::Due, Staging::Refused),
            Admission::Submitted(_) | Admission::PullRequest(_) => Staging::Due,
        };
        conn.commit().await?;
        Ok(settled)
    }

    /// Freeze the population of `admission`, the run prepared for `due`.
    ///
    /// # Errors
    /// Returns the selection read's failure.
    async fn selector(
        &self,
        tenant: DataTenantId,
        due: &DueBinding,
        admission: &ScheduledAdmission,
    ) -> Result<ScheduleSelector, String> {
        let window = admission.window;
        let record_ids = self
            .drift
            .select(tenant, admission.job.authority(), &due.card_uid, &window)
            .await?;
        Ok(ScheduleSelector { window, record_ids })
    }

    /// Hand off up to [`TICKS_PER_TENANT`] expired pending groups of
    /// `tenant`, one transaction each, appending every outcome to `handed`.
    ///
    /// Each item first takes one permit of the shared execution capacity and
    /// reserves one queue slot and one Scribe outbox slot; no permit or slot
    /// ends the tenant's pass before any claim or read. Groups with an
    /// outstanding candidate are passed over. The transaction claims one
    /// pending row and decides it through [`Self::hand_off`]: a settled item
    /// consumes the row and commits; a new snapshot is claimed in flight,
    /// rolled back, and staged with its admission, which consumes the row's
    /// generation once Scribe acknowledges its input. The connection and
    /// permit are released before any Verifier runs. An item `hand_off`
    /// leaves pending rolls back and ends the tenant's pass, so the same
    /// oldest row is not reclaimed until the next pass.
    ///
    /// # Errors
    /// Returns [`SqlError`] when a tenant transaction fails; earlier handoffs
    /// stay committed or staged.
    ///
    /// # Cancellation
    /// As [`Self::schedule_tenant`]: cancellation before the linearization
    /// point rolls back the in-progress handoff.
    async fn hand_off_groups(
        &self,
        groups: &Groups,
        tenant: DataTenantId,
        stop: &CancellationToken,
        handed: &mut Vec<GroupHandoff>,
    ) -> Result<(), SqlError> {
        let Some(rejected) = self.admit(tenant).await else {
            return Ok(());
        };
        let verification = self.drift.verification();
        for _ in 0..TICKS_PER_TENANT {
            let Ok(_permit) = groups.capacity.try_acquire() else {
                return Ok(());
            };
            let Ok(capacity) = verification.reserve_submission() else {
                tracing::warn!(%tenant, "the Scribe or queue outbox share is full; groups stay pending");
                return Ok(());
            };
            let skip = self.in_flight.claimed(|source| match source {
                Source::Group(owner, binding, group) if *owner == tenant => {
                    Some((*binding, group.clone()))
                }
                _ => None,
            });
            let started = Instant::now();
            let applied = async {
                let mut conn = self.postgres.tenant_conn(tenant).await?;
                let Some(due) = self.queue.claim_due_group(&mut conn, &skip).await? else {
                    return Ok::<_, SqlError>(None);
                };
                #[cfg(any(test, feature = "test-support"))]
                let due = DueGroup {
                    overdue: due.overdue || self.overdue,
                    ..due
                };
                match self
                    .hand_off(groups, &mut conn, &due, rejected.as_ref())
                    .await?
                {
                    None => {
                        conn.rollback().await?;
                        Ok(None)
                    }
                    Some(Ok(handoff)) => {
                        self.queue.consume_group(&mut conn, &due).await?;
                        Ok(Some(Step::Settled(conn, handoff)))
                    }
                    Some(Err((admission, input))) => {
                        let source = Source::Group(tenant, due.binding_id, due.group_id.clone());
                        let Some(claim) = self.in_flight.claim(source, None) else {
                            conn.rollback().await?;
                            return Ok(None);
                        };
                        conn.rollback().await?;
                        let handoff = GroupHandoff::Enqueued(admission.job.execution_id);
                        Ok(Some(Step::Candidate(
                            handoff,
                            Box::new(SelectedHistory::grouped(
                                tenant,
                                &due,
                                input.target,
                                admission,
                                claim,
                                input.selector,
                            )),
                        )))
                    }
                }
            };
            let applied = tokio::select! {
                biased;
                () = stop.cancelled() => return Ok(()),
                applied = applied => applied,
            };
            let handoff = match applied {
                Ok(Some(Step::Settled(conn, handoff))) => {
                    record_pass("group_handoff", started, conn.commit().await)?;
                    handoff
                }
                Ok(Some(Step::Candidate(handoff, history))) => {
                    let staged = self.submit_history(tenant, capacity, *history).await;
                    match record_pass("group_handoff", started, staged)? {
                        Staging::Staged => handoff,
                        Staging::Refused(execution) => GroupHandoff::Errored(execution),
                        Staging::Skipped(_) | Staging::Due => return Ok(()),
                    }
                }
                other => return record_pass("group_handoff", started, other.map(drop)),
            };
            metrics::counter!(
                wyrd_server_foundation::metrics::VERIFICATION_SCHEDULE_TICKS_TOTAL,
                "outcome" => group_label(handoff)
            )
            .increment(1);
            handed.push(handoff);
            if stop.is_cancelled() {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Decide the claimed pending group `due` on `conn`: a settled handoff
    /// whose row the caller consumes, a prepared new snapshot and its
    /// selection to stage, or `None` to leave it pending.
    ///
    /// An active owner's recovered authority pins and prepares one snapshot
    /// (or finds the identical snapshot's execution), read as the tenant's
    /// SYSTEM principal. An inactive owner or a rejected owner authority is
    /// recorded through [`VerifierExecutionQueue::refuse_group`] as one
    /// terminal errored execution, serving the owner's stored principal and
    /// recorded by SYSTEM, as is a snapshot still incomplete (a result
    /// visible without its input or history) more than five minutes past due, with
    /// `WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` naming the executions.
    /// Everything else is a Wyrd-side blockage that is
    /// traced and leaves the group pending: an owner with no Card-bound
    /// principal, a tenant without SYSTEM, unavailable authority, a non-auth
    /// enqueue refusal, a failed, refused or degraded read, or an
    /// incomplete snapshot not yet five minutes past due.
    ///
    /// # Errors
    /// Returns [`SqlError`] when a statement fails, including the refusal's
    /// insert; the caller's transaction is then unusable and rolls back.
    async fn hand_off(
        &self,
        groups: &Groups,
        conn: &mut TenantConn<'_>,
        due: &DueGroup,
        rejected: Option<&WyrdError>,
    ) -> Result<Option<Result<GroupHandoff, (GroupedAdmission, GroupInput)>>, SqlError> {
        let pending = |label: &'static str, reason: &dyn std::fmt::Display| {
            metrics::counter!(
                wyrd_server_foundation::metrics::VERIFICATION_GROUP_HANDOFFS_BLOCKED_TOTAL,
                "reason" => label
            )
            .increment(1);
            tracing::warn!(
                binding_id = %due.binding_id,
                group_id = %due.group_id,
                %reason,
                "group handoff blocked; the group stays pending"
            );
            None
        };
        let Some(owner) = due.owner else {
            return Ok(pending(
                "no_owner_principal",
                &"the owner family has no runtime account",
            ));
        };
        let Some(system) = system_principal_id(conn)
            .await
            .map_err(SqlError::Query)?
            .map(PrincipalId::new)
        else {
            return Ok(pending(
                "no_system_principal",
                &"the tenant has no SYSTEM principal",
            ));
        };
        let refusal = 'refusal: {
            if !due.active {
                break 'refusal WyrdError::CredentialRevoked {
                    message: "the binding owner is not runtime-active".to_owned(),
                    details: serde_json::json!({}),
                };
            }
            let authority = match self
                .authority
                .resolve(conn, owner, &due.owner_card_uid)
                .await?
            {
                Ok(authority) => authority,
                Err(AuthorityRefusal::Rejected(error)) => break 'refusal error,
                Err(AuthorityRefusal::Unavailable) => {
                    return Ok(pending(
                        "authority_unavailable",
                        &"the owner authority is unavailable",
                    ));
                }
            };
            if let Some(rejected) = rejected {
                break 'refusal rejected.clone();
            }
            match groups
                .poller
                .poll(conn, &self.queue, due, &authority, system)
                .await
            {
                Ok(Prepared::Candidate(candidate)) => return Ok(Some(Err(candidate))),
                Ok(Prepared::Existing(id)) => {
                    return Ok(Some(Ok(GroupHandoff::AlreadyEnqueued(id))));
                }
                Ok(Prepared::Refused(refusal)) => {
                    return Ok(pending("enqueue_refused", &format!("{refusal:?}")));
                }
                Err(GroupPollError::Sql(error)) => return Err(error),
                Err(GroupPollError::Incomplete(executions)) if due.overdue => {
                    let ids: Vec<_> = executions.iter().map(ToString::to_string).collect();
                    break 'refusal WyrdError::VerificationSnapshotIncomplete {
                        message: format!(
                            "group snapshot still saw results without their inputs or histories \
                             more than five minutes past due for executions {}",
                            ids.join(", ")
                        ),
                        details: serde_json::json!({ "execution_ids": executions }),
                    };
                }
                Err(error @ GroupPollError::Read(_)) => {
                    return Ok(pending("snapshot_read", &error));
                }
                Err(error @ GroupPollError::Incomplete(_)) => {
                    return Ok(pending("snapshot_incomplete", &error));
                }
            }
        };
        let execution = self
            .queue
            .refuse_group(conn, due, owner, system, &VerificationError::from(&refusal))
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    binding_id = %due.binding_id,
                    group_id = %due.group_id,
                    %error,
                    "recording the group refusal failed; the group stays pending"
                );
            })?;
        tracing::info!(
            binding_id = %due.binding_id,
            group_id = %due.group_id,
            %execution,
            reason = %refusal,
            "group refused; recorded a terminal errored execution"
        );
        Ok(Some(Ok(GroupHandoff::Errored(execution))))
    }

    /// Admits `tenant`'s new scheduled work against its Bifrost ingress
    /// budget, whose results every scheduled run writes.
    ///
    /// Returns `Some(None)` to admit, `Some(Some(refusal))` when the tenant's
    /// policy refuses its new work this pass, and `None` when the policy cannot
    /// be read, which leaves the work due.
    async fn admit(&self, tenant: DataTenantId) -> Option<Option<WyrdError>> {
        match self
            .policies
            .decide(
                Some(&self.operator),
                tenant,
                &[BudgetedResource::BifrostIngress],
            )
            .await
        {
            Ok(decision) => Some(decision.err()),
            Err(error) => {
                tracing::warn!(%tenant, %error, "tenant policy unavailable; scheduled work stays due");
                None
            }
        }
    }

    /// Publish the cross-tenant queue depth gauges.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the depth query fails.
    async fn report_depth(&self) -> Result<(), SqlError> {
        let depth = self.queue.queue_depth(&self.operator).await?;
        record_depth("executions", depth.executions);
        record_depth("dispatches", depth.dispatches);
        Ok(())
    }
}

/// Set the depth gauge of one queue's three non-terminal states.
///
/// Counts saturate at `u32::MAX`, far above any real queue depth.
fn record_depth(queue: &'static str, counts: QueueCounts) {
    for (status, count) in [
        ("pending", counts.pending),
        ("retrying", counts.retrying),
        ("running", counts.running),
    ] {
        metrics::gauge!(
            wyrd_server_foundation::metrics::VERIFICATION_QUEUE_DEPTH,
            "queue" => queue,
            "status" => status
        )
        .set(f64::from(u32::try_from(count).unwrap_or(u32::MAX)));
    }
}

/// Record one scheduler pass or handoff of `pass` begun at `started` into
/// the schedule-pass histogram, labelled by whether `result` succeeded, and
/// return `result` unchanged so the caller can propagate it with `?`.
///
/// # Errors
/// Returns `result`'s own error untouched.
fn record_pass<T>(
    pass: &'static str,
    started: Instant,
    result: Result<T, SqlError>,
) -> Result<T, SqlError> {
    metrics::histogram!(
        wyrd_server_foundation::metrics::VERIFICATION_SCHEDULE_PASS_SECONDS,
        "pass" => pass,
        "outcome" => if result.is_ok() { "ok" } else { "error" }
    )
    .record(started.elapsed().as_secs_f64());
    result
}

/// Stable telemetry label of one committed group handoff.
const fn group_label(handoff: GroupHandoff) -> &'static str {
    match handoff {
        GroupHandoff::Enqueued(_) => "group_enqueued",
        GroupHandoff::AlreadyEnqueued(_) => "group_already_enqueued",
        GroupHandoff::Errored(_) => "group_errored",
    }
}

/// Count one reported tick by its outcome.
fn count_tick(tick: &ScheduleTick) {
    metrics::counter!(
        wyrd_server_foundation::metrics::VERIFICATION_SCHEDULE_TICKS_TOTAL,
        "outcome" => tick_label(tick.outcome)
    )
    .increment(1);
}

/// Stable telemetry label of one schedule outcome.
const fn tick_label(outcome: ScheduleOutcome) -> &'static str {
    match outcome {
        ScheduleOutcome::Enqueued(_) => "enqueued",
        ScheduleOutcome::Replayed {
            original: Some(_), ..
        } => "replayed",
        ScheduleOutcome::Replayed { original: None, .. } => "unresolved",
        ScheduleOutcome::Skipped(ScheduleSkip::Missed) => "missed",
        ScheduleOutcome::Skipped(ScheduleSkip::Inactive) => "inactive",
        ScheduleOutcome::Skipped(ScheduleSkip::AuthorityUnavailable) => "authority_unavailable",
        ScheduleOutcome::Skipped(ScheduleSkip::Refused(_)) => "refused",
        ScheduleOutcome::Skipped(ScheduleSkip::InvalidSchedule) => "invalid_schedule",
        ScheduleOutcome::Skipped(ScheduleSkip::BudgetRejected) => "budget_rejected",
        ScheduleOutcome::Skipped(ScheduleSkip::InputTooLarge) => "input_too_large",
    }
}

#[cfg(test)]
mod tests {
    //! Scheduler pass telemetry.

    use super::*;

    /// A pass is timed under its `pass` with the outcome of its result, and
    /// the result passes through unchanged.
    ///
    /// # Panics
    /// Panics when a result changes or a labelled sample is missing.
    #[test]
    fn passes_are_timed_by_pass_and_outcome() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        assert_eq!(record_pass("cron", Instant::now(), Ok(3)).ok(), Some(3));
        let failed: Result<(), _> = Err(SqlError::from(sqlx::Error::RowNotFound));
        assert!(record_pass("group_handoff", Instant::now(), failed).is_err());
        let rendered = handle.render();
        for (pass, outcome) in [("cron", "ok"), ("group_handoff", "error")] {
            let sample = format!(
                "{}_count{{pass=\"{pass}\",outcome=\"{outcome}\"}} 1",
                wyrd_server_foundation::metrics::VERIFICATION_SCHEDULE_PASS_SECONDS
            );
            assert!(
                rendered.contains(&sample),
                "{sample} missing from {rendered}"
            );
        }
    }
}
