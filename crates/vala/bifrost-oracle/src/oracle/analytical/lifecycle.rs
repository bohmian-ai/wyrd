//! Leader and follower Analytical graph lifecycle, participant grants,
//! connection leases, and cleanup coordination.

use super::{
    AdmittedQueryGuard, AnalyticalAttemptGuard, AnalyticalAttemptKey, AnalyticalAttemptNumber,
    AnalyticalAttemptOutcome, AnalyticalAttemptRelease, AnalyticalDestination, AnalyticalGraphKey,
    AnalyticalGraphLifecycleOwners, AnalyticalGraphMetricFold, AnalyticalGraphRef,
    AnalyticalParticipantCut, AnalyticalStageIngress, AnalyticalSupervisor, Arc, AuthorizedStage,
    BifrostError, CancellationToken, DataFusionQueryId, DispatchCandidate, GraphLeaseRequest,
    HashMap, Instant, OnceLock, OraclePeerTransportDirectory, ParticipantGrant, PublicQueryId,
    QueryId, ReservationId, ReservationRejected, ReserveNodeSlotsRequest, StageId, TaskId, Url,
    Uuid, WaitForCancellationFutureOwned, fmt,
};

/// Leader-side ownership of every participant grant one attempt holds.
///
/// A follower holds its graph grant exactly as long as the admit stream this
/// leader opened stays open, so this owner *is* the grants: dropping it closes
/// every stream, and each follower releases its slot, query runtime, and spill
/// directory and cancels any graph it built on the grant. Nothing needs an
/// acknowledgement and nothing waits for an expiry.
#[derive(Default)]
pub struct AnalyticalParticipantGrants {
    /// Every grant a participant accepted for this attempt.
    grants: Vec<ParticipantGrant>,
}

impl fmt::Debug for AnalyticalParticipantGrants {
    /// Reports how many grants are held without rendering them.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalParticipantGrants")
            .field("held", &self.grants.len())
            .finish()
    }
}

/// One leader graph's whole lifecycle, owned directly by its leader stream.
///
/// There is no lifecycle task and no supervisor-held handle: this value lives
/// inside the query's admission guard, so the leader stream is the graph's one
/// owner and nothing it owns can outlive that stream. Reservation runs inline
/// when selection becomes final, and settlement runs inline at the stream's
/// terminal.
///
/// Dropping this value before settlement reaches a verdict revokes, before
/// `Drop` returns, everything this node can revoke: the graph moves to
/// `Draining`, its cancellation fires, every participant grant is dropped — each follower observes its admit stream end and cancels
/// what it built on the grant — and the attempt's local drivers are aborted.
/// The graph, and with it the query envelope, is then released in place.
/// Remote IO already in flight when the grants drop has no consumer left and
/// may complete after that.
pub(in crate::oracle) struct AnalyticalGraphLifecycle {
    /// The graph every reservation and retained release belongs to.
    graph: AnalyticalGraphKey,
    /// Supervisor the graph's registry entry and retained cleanup live in.
    supervisor: Arc<AnalyticalSupervisor>,
    /// Directory every reserve is issued through.
    transports: Option<Arc<OraclePeerTransportDirectory>>,
    /// Frozen remote participants, already excluding this coordinator.
    remote: Vec<(Url, DispatchCandidate)>,
    /// The exact reserve request every participant receives.
    request: ReserveNodeSlotsRequest,
    /// The graph-owned cell the complete cut is published into.
    participants: Arc<OnceLock<Arc<AnalyticalParticipantCut>>>,
    /// The participant grants, reserved at most once and held until revoked.
    ///
    /// `None` both before reservation and after a refusal or revocation;
    /// [`Self::reserved`] tells them apart. Held by value and only touched
    /// through `&mut self`, so the leader stream owns every grant outright.
    grants: Option<AnalyticalParticipantGrants>,
    /// Whether a reservation round has completed, granted or refused.
    ///
    /// Kept so a repeated publish after a refusal refuses again instead of
    /// charging any follower a second time.
    reserved: bool,
    /// The graph's own attempt, joined by settlement and aborted by drop.
    attempt: Option<AnalyticalAttemptGuard>,
    /// The graph's own cancellation child, shared with every descendant.
    ///
    /// Held rather than resolved per use so a peer call can be interrupted
    /// after the graph entry has already moved to `Draining`, which is the
    /// exact window a cancelled reservation has to survive.
    cancel: CancellationToken,
    /// The absolute monotonic bound covering reserve, cleanup, and settlement.
    ///
    /// The query's own admission deadline, not a second timer: one envelope has
    /// one deadline, and every peer RPC this graph issues ends by it.
    deadline: Instant,
    /// Whether settlement reached its verdict, leaving `Drop` nothing to revoke.
    ///
    /// Set only once every remaining settlement step is synchronous, so a
    /// settlement dropped at any await still takes the revocation path.
    settled: bool,
}

impl fmt::Debug for AnalyticalGraphLifecycle {
    /// Reports whether the cut is published without rendering it.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalGraphLifecycle")
            .field("graph", &self.graph)
            .field("published", &self.participants.get().is_some())
            .field("settled", &self.settled)
            .finish_non_exhaustive()
    }
}

/// Detail one graph records when its physical metric fold outlives the deadline.
///
/// The deadline arrived before this node could confirm what a peer did, so the
/// graph is retained rather than reported clean.
const METRIC_FOLD_EXPIRED: &str =
    "Oracle analytical distributed metrics did not settle before the graph deadline";

/// Detail one graph records when the follower-metric rewrite itself fails.
///
/// Distinct from the deadline detail because the two are distinguishable and
/// operationally different: a timeout says a peer never answered, a refusal
/// says the dependency could not build the metric-carrying plan at all. Both
/// retain the graph; only this one names an error the dependency reported.
const METRIC_FOLD_REFUSED: &str = "Oracle analytical distributed metric rewrite failed";

impl AnalyticalGraphLifecycle {
    /// Composes one graph's stream-owned lifecycle over its registered entry.
    ///
    /// Nothing is reserved and nothing is spawned here. The graph guard is
    /// disarmed because from this point the lifecycle alone decides whether the
    /// graph is released: settlement releases it once its owners are confirmed
    /// returned, and drop revokes them and hands the envelope to a bounded
    /// release, so a guard's own `Drop` must not return the envelope early.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the graph is not
    /// registered, and [`BifrostError::Internal`] when the graph lock is
    /// poisoned.
    pub(in crate::oracle) fn start(
        graph: AnalyticalGraphKey,
        supervisor: Arc<AnalyticalSupervisor>,
        transports: Option<Arc<OraclePeerTransportDirectory>>,
        remote: Vec<(Url, DispatchCandidate)>,
        request: ReserveNodeSlotsRequest,
        deadline: Instant,
        owners: AnalyticalGraphLifecycleOwners,
    ) -> Result<Self, BifrostError> {
        let AnalyticalGraphLifecycleOwners {
            attempt,
            graph_guard,
        } = owners;
        let cancel = supervisor
            .graph_cancellation(graph)?
            .ok_or(BifrostError::QueryExecutionFailed)?;
        if let Some(guard) = graph_guard {
            guard.retain();
        }
        Ok(Self {
            graph,
            supervisor,
            transports,
            remote,
            request,
            participants: Arc::new(OnceLock::new()),
            grants: None,
            reserved: false,
            attempt,
            cancel,
            deadline,
            settled: false,
        })
    }

    /// Returns the cell every channel this attempt resolves reads its cut from.
    #[must_use]
    pub(in crate::oracle) fn participants(&self) -> Arc<OnceLock<Arc<AnalyticalParticipantCut>>> {
        Arc::clone(&self.participants)
    }

    /// Stores the admission owner on the graph itself, synchronously.
    ///
    /// The graph outlives every caller that could hold the permit, so the graph
    /// is where it belongs: a cleanup that cannot be confirmed keeps the entry,
    /// and keeps the query's admission charged with it.
    ///
    /// # Errors
    ///
    /// Returns the guard unchanged when the graph is gone or already retains a
    /// permit, so a refused transfer leaves the caller holding it rather than
    /// losing the query's admission.
    pub(super) fn retain_admission(
        &self,
        admitted: AdmittedQueryGuard,
    ) -> Result<(), Box<AdmittedQueryGuard>> {
        self.supervisor.retain_admission(self.graph, admitted)
    }

    /// Stores this graph's physical-metric fold on the graph entry itself.
    ///
    /// # Errors
    ///
    /// Returns the supervisor's refusal unchanged when the graph is not
    /// registered active or already retains a fold.
    pub(super) fn retain_metric_fold(
        &self,
        fold: AnalyticalGraphMetricFold,
    ) -> Result<(), BifrostError> {
        self.supervisor.retain_metric_fold(self.graph, fold)
    }

    /// Reserves the participant cut once and returns when it is published.
    ///
    /// Called exactly where selection becomes irreversible: after the physical
    /// plan is known to be supported and to carry an exchange, and before the
    /// first stage is dispatched. Repeat calls are idempotent — the grants cell
    /// is initialized once and every later call reads its verdict — so an
    /// orchestration that re-enters this before dispatch cannot charge a
    /// follower twice. Cancelling the returned future mid-round drops every
    /// grant that round took and leaves the lifecycle unreserved.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the graph is no
    /// longer active, and [`BifrostError::QueryAdmissionRejected`] when a
    /// participant declined, the placement could not be retried within the
    /// deadline or cancellation, or the cut could not be frozen.
    pub(in crate::oracle) async fn publish_participants(&mut self) -> Result<(), BifrostError> {
        self.supervisor.ensure_graph_active(self.graph)?;
        if !self.reserved {
            self.grants = self.reserve().await;
            self.reserved = true;
        }
        if self.grants.is_some() {
            Ok(())
        } else {
            Err(BifrostError::QueryAdmissionRejected)
        }
    }

    /// Folds this graph's retained physical metrics inside its own deadline.
    ///
    /// The follower fold is unbounded on its own — upstream reports task
    /// metrics only once every coordinator channel closes — so a peer that
    /// never answers would otherwise hold settlement open forever. The graph's
    /// absolute deadline already covers execution, cleanup, and settlement, so
    /// it covers this too, and an expiry is a distributed execution failure
    /// rather than a silently zeroed metric.
    ///
    /// A graph that never distributed retains no fold and settles unchanged.
    ///
    /// A rewrite the dependency refuses is the same class of failure: the
    /// coordinator never obtained the plan that carries the executed stages'
    /// counters, so there is nothing to publish and no unexecuted plan may
    /// stand in for it.
    ///
    /// # Errors
    ///
    /// Returns the detail recorded against the graph when the fold does not
    /// complete before the deadline, or when the follower-metric rewrite
    /// itself fails.
    async fn fold_physical_metrics(&mut self) -> Result<(), String> {
        let Some(fold) = self.supervisor.take_metric_fold(self.graph) else {
            return Ok(());
        };
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let Ok(folded) = tokio::time::timeout(remaining, fold.settle()).await else {
            return Err(METRIC_FOLD_EXPIRED.to_owned());
        };
        let evidence = folded.map_err(|error| format!("{METRIC_FOLD_REFUSED}: {error}"))?;
        if let Some(evidence) = &evidence {
            super::super::telemetry::record_output_sort_spill(
                evidence.spill_count,
                evidence.spilled_bytes,
                evidence.spilled_rows,
            );
        }
        // Recorded whether or not the plan carried an output sort: a settled
        // graph is the fact a test-tier caller waits on, and a plan without a
        // sort settles just as completely as one with it.
        #[cfg(feature = "test-support")]
        self.supervisor.record_settlement(evidence);
        Ok(())
    }

    /// Performs the one cleanup sequence and returns its verdict.
    ///
    /// The order is the invariant, and this is the only place it exists: move
    /// the graph out of `Active` so nothing new is admitted, cancel unless the
    /// graph succeeded, join the attempt and every driver it retained, drop its
    /// unfolded plan and every participant grant, release the graph, and only
    /// then release the admission owner. The pinned distributed executor releases every
    /// partition stream it opened when the root stream ends or is dropped. Cleanup that cannot be confirmed
    /// leaves every unresolved owner in the `Draining` entry and returns the
    /// failure, so a success terminal is unreachable and readiness stays false.
    ///
    /// Cancel-safe: every owner not yet returned stays in `self` until its step
    /// completes, so dropping this future at any await leaves `Drop` to revoke
    /// exactly what remains.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] carrying the recorded detail when the
    /// metric fold, the attempt join, or the bounded graph release fails; the
    /// graph is then retained as draining.
    pub(in crate::oracle) async fn settle(
        &mut self,
        outcome: AnalyticalAttemptOutcome,
    ) -> Result<Option<AnalyticalAttemptRelease>, BifrostError> {
        let _ = self.supervisor.begin_draining(self.graph);
        if outcome != AnalyticalAttemptOutcome::Success {
            self.cancel.cancel();
        }
        // Folded first, and only for a success terminal: the physical evidence
        // this publishes describes rows a caller actually received, and an
        // abandoned graph has no follower metrics coming. It runs before the
        // attempt is joined so spill evidence is in hand before success is
        // returned and the graph is removed.
        let mut failure = if outcome == AnalyticalAttemptOutcome::Success {
            self.fold_physical_metrics().await.err()
        } else {
            None
        };
        let mut release = None;
        if let Some(attempt) = self.attempt.take() {
            match attempt.finish(outcome) {
                Ok(settled) => release = Some(settled),
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(error.to_string());
                    }
                }
            }
        }
        // An unfolded graph's fold still owns the executed root plan, whose
        // nodes keep reservations past their streams (a `CollectLeft` hash
        // join's build side), so it is dropped before the envelope is
        // released. A folded graph already took it.
        drop(self.supervisor.take_metric_fold(self.graph));
        // Closing every admit stream is the release: each follower drops its
        // grant and cancels whatever it built on it.
        drop(self.grants.take());
        let mut running_query = None;
        if failure.is_none() {
            #[cfg(feature = "test-support")]
            analytical_cleanup_pause_for_test().hold().await;
            // Removing the entry drops the envelope and only then the
            // admission permit it retained, so the counters that wake the next
            // query are returned last.
            match self.supervisor.release_graph(self.graph) {
                Ok(owner) => running_query = owner,
                Err(error) => failure = Some(error.to_string()),
            }
        }
        // Every step below is synchronous, so nothing is left for `Drop`.
        self.settled = true;
        // Retired only here, after every attempt, participant,
        // runtime, and admission owner joined: the public entry
        // describes the graph, so it outlives the stream that settled it.
        if let Some(mut owner) = running_query {
            owner.finish(if outcome == AnalyticalAttemptOutcome::Success {
                wyrd_spec::vala::api::QueryTerminalOutcome::Success
            } else {
                wyrd_spec::vala::api::QueryTerminalOutcome::Failed
            });
        }
        match failure {
            None => Ok(release),
            Some(detail) => {
                tracing::error!(
                    public_query_id = %self.graph.public_query_id,
                    datafusion_query_id = %self.graph.datafusion_query_id,
                    detail,
                    "Oracle analytical graph cleanup did not complete"
                );
                // Retained, never released: the graph keeps every owner it
                // still holds — its envelope and its admission permit included
                // — so the residue stays attributable to this node.
                self.supervisor
                    .retain_graph_cleanup(self.graph, detail.clone());
                Err(BifrostError::Internal { detail })
            }
        }
    }

    /// Admits every remote participant and publishes the complete cut once.
    ///
    /// The cell is set only after the last participant has accepted and the
    /// destination map has been frozen with the follower-minted grant
    /// identities, so a partial cut is never observable and no dispatch can
    /// address a participant that has not agreed to hold the envelope.
    ///
    /// A participant that refuses ends the round: every grant the round took is
    /// dropped at once, the leader waits for the refusal's retry hint within
    /// the graph's deadline and cancellation (see
    /// [`super::super::dispatcher::wait_for_peer_capacity`]), and places the graph
    /// again. Only this leader retries; a participant never waits for it.
    ///
    /// Returns `None` when a participant failed ambiguously, a refusal could
    /// not be retried within the deadline or cancellation, or the cut could
    /// not be frozen. Every grant taken is already dropped by then.
    ///
    /// # Panics
    ///
    /// Panics only if freezing an empty participant cut fails, which cannot
    /// happen: an empty cut names no plaintext endpoint and cannot exceed the
    /// participant bound.
    async fn reserve(&mut self) -> Option<AnalyticalParticipantGrants> {
        if self.remote.is_empty() {
            let _ = self.participants.set(Arc::new(
                AnalyticalParticipantCut::freeze(HashMap::new())
                    .unwrap_or_else(|_| unreachable!("an empty cut always freezes")),
            ));
            return Some(AnalyticalParticipantGrants::default());
        }
        let Some(transports) = self.transports.clone() else {
            tracing::error!(
                "Oracle analytical leader has no peer transport to reserve participants through"
            );
            return None;
        };
        loop {
            let mut grants = AnalyticalParticipantGrants {
                grants: Vec::with_capacity(self.remote.len()),
            };
            let destinations = match self.reserve_round(&transports, &mut grants).await {
                Ok(destinations) => destinations,
                Err(None) => return None,
                Err(Some(rejected)) => {
                    // Dropped before waiting, so no peer holds capacity for a
                    // round that will not run.
                    drop(grants);
                    if super::super::dispatcher::wait_for_peer_capacity(
                        rejected,
                        self.deadline,
                        &self.cancel,
                    )
                    .await
                    {
                        continue;
                    }
                    tracing::warn!(
                        "Oracle analytical graph stopped retrying participant capacity at its deadline or cancellation"
                    );
                    return None;
                }
            };
            let cut = match AnalyticalParticipantCut::freeze(destinations) {
                Ok(cut) => cut,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "Oracle analytical leader could not freeze its participant cut"
                    );
                    return None;
                }
            };
            let _ = self.participants.set(Arc::new(cut));
            return Some(grants);
        }
    }

    /// Admits every remote participant once, recording each grant.
    ///
    /// Every accepted grant is pushed onto `grants` as it arrives, so whatever
    /// ends the round, the caller holds exactly what was taken and dropping it
    /// releases all of it.
    ///
    /// # Errors
    ///
    /// Returns `Err(Some(rejected))` when a participant refused at stream
    /// accept, carrying its retry hint, and `Err(None)` for cancellation,
    /// deadline expiry, or any transport or contract failure, none of which is
    /// retried as capacity.
    async fn reserve_round(
        &mut self,
        transports: &OraclePeerTransportDirectory,
        grants: &mut AnalyticalParticipantGrants,
    ) -> Result<HashMap<Url, AnalyticalDestination>, Option<ReservationRejected>> {
        let mut destinations = HashMap::with_capacity(self.remote.len());
        for (url, candidate) in &self.remote {
            let grant = Self::reserve_candidate(
                &self.cancel,
                self.deadline,
                &self.request,
                transports,
                url,
                candidate,
            )
            .await?;
            destinations.insert(
                url.clone(),
                AnalyticalDestination {
                    node_id: candidate.node_id,
                    fence: candidate.worker_fence,
                    reservation_id: grant.reservation_id().as_uuid().to_string(),
                },
            );
            grants.grants.push(grant);
        }
        Ok(destinations)
    }

    /// Reserves a single remote participant within the graph's cancellation
    /// token and absolute envelope deadline.
    ///
    /// Takes only the `Sync` reservation fields rather than `&self` so the
    /// enclosing future remains `Send` without requiring `ParticipantGrant`
    /// streams stored on [`Self`] to be `Sync`.
    ///
    /// # Errors
    ///
    /// Returns `Err(Some(rejected))` when the participant refused at stream
    /// accept with a retry hint, and `Err(None)` on cancellation, deadline
    /// expiry, or transport failure.
    async fn reserve_candidate(
        cancel: &CancellationToken,
        deadline: Instant,
        request: &ReserveNodeSlotsRequest,
        transports: &OraclePeerTransportDirectory,
        url: &Url,
        candidate: &DispatchCandidate,
    ) -> Result<ParticipantGrant, Option<ReservationRejected>> {
        // Bounded on both edges: the graph's cancellation ends admission
        // the moment the attempt is gone, and the envelope's own absolute
        // deadline ends it when a participant never answers.
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tracing::warn!(
                    node_id = ?candidate.node_id,
                    url = %url,
                    "Oracle analytical graph was cancelled while admitting a participant"
                );
                Err(None)
            }
            answered = tokio::time::timeout_at(
                deadline,
                transports.reserve_graph(candidate, request.clone()),
            ) => Self::classify_reserve_outcome(url, candidate, answered),
        }
    }

    /// Classifies a timed participant reservation attempt into an accepted
    /// grant, a retryable capacity refusal, or a terminal admission failure.
    ///
    /// # Errors
    ///
    /// Returns `Err(Some(rejected))` on capacity refusal and `Err(None)` on
    /// transport error or deadline expiry.
    fn classify_reserve_outcome(
        url: &Url,
        candidate: &DispatchCandidate,
        answered: Result<
            Result<
                Result<ParticipantGrant, ReservationRejected>,
                super::super::dispatcher::DispatchError,
            >,
            tokio::time::error::Elapsed,
        >,
    ) -> Result<ParticipantGrant, Option<ReservationRejected>> {
        match answered {
            Ok(Ok(Ok(grant))) => Ok(grant),
            Ok(Ok(Err(rejected))) => {
                tracing::info!(
                    node_id = ?candidate.node_id,
                    url = %url,
                    retry_after_ms = rejected.retry_after_ms,
                    "Oracle analytical participant refused a graph grant at stream accept"
                );
                Err(Some(rejected))
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    node_id = ?candidate.node_id,
                    url = %url,
                    error = %error,
                    "Oracle analytical participant failed a graph grant"
                );
                Err(None)
            }
            Err(_) => {
                tracing::warn!(
                    node_id = ?candidate.node_id,
                    url = %url,
                    "Oracle analytical participant did not answer a graph grant in time"
                );
                Err(None)
            }
        }
    }
}

impl Drop for AnalyticalGraphLifecycle {
    /// Revokes everything an unsettled graph still owns before returning.
    ///
    /// The leader stream that owned this value is gone — a consumer walked
    /// away, a raw stream drop, or a settlement dropped mid-await — so no
    /// consumer can receive data from this graph any more. In order and
    /// without awaiting: the graph stops admitting work, its cancellation
    /// fires, every participant grant is dropped (which
    /// revokes each follower), the attempt is abandoned (which aborts every
    /// local driver), the retained metric fold is discarded, and the graph is
    /// released. A child still being torn down returns its bytes through the
    /// shared memory root as it frees them.
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Err(error) = self.supervisor.begin_draining(self.graph) {
            tracing::error!(
                %error,
                public_query_id = %self.graph.public_query_id,
                "Oracle analytical graph could not begin draining on drop"
            );
        }
        self.cancel.cancel();
        drop(self.grants.take());
        drop(self.attempt.take());
        drop(self.supervisor.take_metric_fold(self.graph));
        match self.supervisor.release_graph(self.graph) {
            Ok(owner) => {
                if let Some(mut owner) = owner {
                    owner.finish(wyrd_spec::vala::api::QueryTerminalOutcome::Failed);
                }
            }
            Err(error) => {
                tracing::error!(
                    %error,
                    public_query_id = %self.graph.public_query_id,
                    "Oracle analytical dropped graph could not return its envelope"
                );
                self.supervisor
                    .retain_graph_cleanup(self.graph, error.to_string());
            }
        }
    }
}

/// Follower ownership of one graph, held for one open coordinator call.
///
/// Dropping it is the release signal: the drop hands the graph to the
/// ingress's settlement driver once its last connection closes. The lease also
/// carries the graph's cancellation the other way, so a graph that settles
/// first ends the coordinator call that holds it.
pub struct AnalyticalConnectionLease {
    /// Follower ingress that owns the graph this lease keeps alive.
    pub(super) ingress: Arc<AnalyticalStageIngress>,
    /// Graph this lease is one open connection for.
    pub(super) graph: AnalyticalGraphKey,
    /// The graph's own cancellation, cancelled on every settlement path.
    pub(super) cancel: CancellationToken,
}

impl AnalyticalConnectionLease {
    /// Resolves once the graph this call holds has settled.
    ///
    /// Settlement cancels the graph unconditionally, so this is the one signal
    /// the coordinator call's request body ends on. Upstream drops the stage's
    /// cached task data, and every reservation in it, only when that body ends.
    pub(crate) fn graph_settled(&self) -> WaitForCancellationFutureOwned {
        self.cancel.clone().cancelled_owned()
    }
}

impl fmt::Debug for AnalyticalConnectionLease {
    /// Reports the graph without rendering the ingress.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalConnectionLease")
            .field("graph", &self.graph)
            .finish_non_exhaustive()
    }
}

impl Drop for AnalyticalConnectionLease {
    /// Closes this connection's share of the graph's follower ownership.
    ///
    /// Synchronous and non-blocking by construction: it decrements under the
    /// ingress's graph mutex and, at zero, hands the graph to the ingress's own
    /// settlement driver. It never spawns a detached task, never blocks on
    /// cleanup, and never releases the graph itself, so a dropped connection
    /// cannot outlive or race the owner that must join it.
    fn drop(&mut self) {
        if let Err(error) = self.ingress.close_connection(self.graph) {
            tracing::warn!(
                error = %error,
                "Oracle analytical follower could not close a stage connection"
            );
        }
    }
}

/// Projects the supervised attempt identity from one authorized stage operation.
///
/// Every field comes from the verified claims, never from the wire framing, so
/// a graph, stage, task, or attempt the signature did not cover cannot be
/// addressed.
///
/// # Errors
///
/// Returns [`BifrostError::QueryPeerSecurity`] when the verified claims carry an
/// identity or attempt ordinal that is not representable — a forged third
/// attempt among them.
pub(super) fn attempt_key(
    authorized: &AuthorizedStage,
) -> Result<AnalyticalAttemptKey, BifrostError> {
    let claims = &authorized.claims;
    let public_query_id =
        Uuid::from_slice(&claims.public_query_id).map_err(|_| BifrostError::QueryPeerSecurity)?;
    let datafusion_query_id = Uuid::from_slice(&claims.datafusion_query_id)
        .map_err(|_| BifrostError::QueryPeerSecurity)?;
    let attempt = u8::try_from(claims.attempt)
        .ok()
        .and_then(AnalyticalAttemptNumber::from_u8)
        .ok_or(BifrostError::QueryPeerSecurity)?;
    let stage = StageId::new(
        usize::try_from(claims.stage_id).map_err(|_| BifrostError::QueryPeerSecurity)?,
    );
    let task = if claims.has_task {
        Some(TaskId::new(
            usize::try_from(claims.task_id).map_err(|_| BifrostError::QueryPeerSecurity)?,
        ))
    } else {
        None
    };
    Ok(AnalyticalAttemptKey::new(
        PublicQueryId::from_uuid(public_query_id),
        DataFusionQueryId::from_uuid(datafusion_query_id),
        stage,
        task,
        attempt,
    ))
}

/// Projects the graph-lease ownership tuple from one authorized stage operation.
///
/// Every field comes from the verified claims. The reservation identity in
/// particular is signed, so a coordinator cannot point a graph at a reservation
/// it was not granted, and the query identity is derived from the same claims
/// the graph key itself came from, so the reservation and the graph can only
/// ever be checked against each other.
///
/// # Errors
///
/// Returns [`BifrostError::QueryPeerSecurity`] when the claims carry a
/// reservation identity that is not a well-formed reservation UUID.
pub(super) fn graph_lease_request(
    authorized: &AuthorizedStage,
    graph: AnalyticalGraphKey,
) -> Result<GraphLeaseRequest, BifrostError> {
    let reservation_id = Uuid::parse_str(&authorized.claims.reservation_id)
        .map(ReservationId::new)
        .map_err(|_| BifrostError::QueryPeerSecurity)?;
    Ok(GraphLeaseRequest {
        reservation_id,
        graph: AnalyticalGraphRef {
            public_query_id: graph.public_query_id.as_uuid(),
            datafusion_query_id: graph.datafusion_query_id.as_uuid(),
        },
        query_id: QueryId::new(graph.public_query_id.as_uuid()),
    })
}

/// Builds the stable internal error for a poisoned ingress ownership lock.
pub(super) fn poisoned_ingress() -> BifrostError {
    BifrostError::Internal {
        detail: "Oracle analytical stage ingress lock is poisoned".to_owned(),
    }
}

/// One-shot pause held immediately before a clean Analytical graph release.
///
/// A journey needs a window in which every owner is still held but cleanup has
/// already begun, which is otherwise unobservable: the release is a single
/// synchronous step. Arming this pause stops exactly one graph on that step
/// until the test releases it, so status, ownership, and readiness can be read
/// while the query is genuinely mid-cleanup.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
pub struct AnalyticalCleanupPause {
    /// Whether one graph should still be stopped before its release.
    armed: std::sync::atomic::AtomicBool,
    /// Whether a graph has reached the pause.
    entered: std::sync::atomic::AtomicBool,
    /// Wakes a waiter once a graph reaches the pause.
    entered_notify: tokio::sync::Notify,
    /// Wakes the paused graph once the test releases it.
    release_notify: tokio::sync::Notify,
}

#[cfg(feature = "test-support")]
impl AnalyticalCleanupPause {
    /// Arms the pause for the next graph that reaches a clean release.
    pub fn arm(&self) {
        self.entered
            .store(false, std::sync::atomic::Ordering::Release);
        self.armed.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Waits until a graph is stopped on its release step.
    pub async fn wait_entered(&self) {
        while !self.entered.load(std::sync::atomic::Ordering::Acquire) {
            self.entered_notify.notified().await;
        }
    }

    /// Releases the paused graph and disarms the pause.
    pub fn release(&self) {
        self.armed
            .store(false, std::sync::atomic::Ordering::Release);
        self.release_notify.notify_waiters();
    }

    /// Stops one armed graph here, consuming the arming exactly once.
    ///
    /// Unarmed graphs pass straight through, so production release behavior is
    /// unchanged when nothing is testing it.
    pub(in crate::oracle) async fn hold(&self) {
        if !self.armed.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let released = self.release_notify.notified();
        tokio::pin!(released);
        self.entered
            .store(true, std::sync::atomic::Ordering::Release);
        self.entered_notify.notify_waiters();
        released.await;
    }
}

/// Process-wide cleanup pause shared by the test harness and the lifecycle.
#[cfg(feature = "test-support")]
pub(super) static ANALYTICAL_CLEANUP_PAUSE: OnceLock<std::sync::Arc<AnalyticalCleanupPause>> =
    OnceLock::new();

/// Returns the process-wide Analytical cleanup pause.
#[cfg(feature = "test-support")]
#[must_use]
pub fn analytical_cleanup_pause_for_test() -> std::sync::Arc<AnalyticalCleanupPause> {
    std::sync::Arc::clone(
        ANALYTICAL_CLEANUP_PAUSE
            .get_or_init(|| std::sync::Arc::new(AnalyticalCleanupPause::default())),
    )
}
