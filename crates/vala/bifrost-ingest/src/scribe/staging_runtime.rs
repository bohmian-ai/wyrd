//! Pod-level owner of the staged-member lifecycle.
//!
//! Freezing a bucket, making it durable, deciding when its rows are worth
//! publishing, merging them with their siblings, and retiring what they
//! replace are five steps with five different owners
//! ([`ScribeMemberStager`], [`ScribeHotStage`], [`StagingAssembler`],
//! [`ClaimAssembler`], [`ClaimPublisher`]). Each is independently testable and
//! none of them knows the order the others run in. This module is the one
//! owner that does: it holds the pod's single staged namespace, its single
//! ready index, and the resolved encoding context each key was staged under,
//! and it exposes the lifecycle as the operations a persistence worker
//! actually performs.
//!
//! The split between blocking and async methods is deliberate and load
//! bearing. [`ScribeStagingRuntime::encode_member`] and
//! [`ScribeStagingRuntime::assemble`] are the CPU-bound halves and belong on
//! the persistence CPU lane; every other method awaits durable IO. The runtime
//! does not own that lane, so it cannot silently move encoding onto a runtime
//! thread that a caller expected to keep responsive.

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use arrow::datatypes::SchemaRef;
use chrono::{DateTime, Utc};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use vala_sql::OperatorPool;

use crate::catalog::TenantTableBinding;
use crate::catalog::layout::PhysicalLayout;
use crate::contracts::ScribeError;
use crate::scribe::assembly::{
    AssemblyError, ClaimCause, ReadyMember, RecoveredMember, ScribeAssemblyKey, StagingAssembler,
    StagingAssemblerConfig, StagingBacklog, StagingClaim, StagingClaimId,
};
use crate::scribe::claim_assembly::{
    AssembleClaimRequest, AssembledClaim, ClaimAssembler, ClaimRuns,
};
use crate::scribe::claim_publication::{ClaimPublisher, PublishClaimRequest, PublishedClaim};
use crate::scribe::hot_source::ScribeHotSourceRegistry;
use crate::scribe::hot_stage::{
    DirectMember, PendingDirectUsage, RecoveredKey, ScribeHotStage, StagedLsnRange, StagedMember,
    StagedMemberFacts,
};
use crate::scribe::member_stager::{ScribeMemberStager, StageMemberRequest, StagedRuns};
use crate::scribe::parquet_writer::BoundedParquetArtifactSet;
use crate::scribe::seal_key::ScribeClaimIdentity;
use crate::stream_identity::StreamIdentity;

/// Everything a claim needs that its key records only as a fingerprint.
///
/// A [`ScribeAssemblyKey`] fixes *which* schema and layout a member was staged
/// under, but it stores digests, not the schema and recipe an encoder needs.
/// Rather than re-resolve the registered recipe at merge time — where a table
/// re-registration would silently change the sort order rows are merged in —
/// the runtime keeps the exact context each key was staged under and merges
/// under that.
#[derive(Debug, Clone)]
pub struct ClaimContext {
    /// Physical schema every member of the key was encoded against.
    pub schema: SchemaRef,
    /// Registered write recipe fixing sort order and partitioning.
    pub layout: PhysicalLayout,
    /// Iceberg sort-order id the members' table version writes under.
    pub sort_order_id: i32,
    /// Tenant-qualified binding the merged objects publish under.
    pub binding: TenantTableBinding,
}

/// Borrowed inputs for assembling one claim into sealed objects.
pub struct AssembleRequest<'a> {
    /// Runs gathered and re-validated for the claim.
    pub runs: &'a ClaimRuns,
    /// Where the sealed objects are written: streamed to object storage in
    /// production.
    pub destination: crate::scribe::parquet_writer::ArtifactDestination<'a>,
    /// Scribe capability that assembly charges materialized batches against.
    pub memory: crate::resources::ScribeResources,
}

/// One target-size generation published as its own claim, without a run.
///
/// Built before the generation is encoded, so its record can be formed first;
/// it carries its own encoding context because the key may never stage a
/// member this runtime would otherwise record one for.
#[derive(Debug, Clone)]
pub struct DirectClaim {
    /// The one-member claim the generation publishes as.
    claim: StagingClaim,
    /// The member's facts and the object base its objects are sealed under.
    member: DirectMember,
    /// Schema, layout, and binding the generation is encoded and published
    /// under.
    context: ClaimContext,
}

impl DirectClaim {
    /// Returns the one-member claim the generation publishes as.
    #[must_use]
    pub const fn claim(&self) -> &StagingClaim {
        &self.claim
    }
}

/// Why a claim could not be taken from the ready index.
///
/// A full claim budget is backpressure, not a failure: every slot belongs to
/// an outstanding claim that a publication will settle or retry, so a caller
/// that meets it either yields until its next pass or waits for
/// [`ScribeStagingRuntime::claim_released`].
#[derive(Debug, thiserror::Error)]
pub enum ClaimTakeError {
    /// A claim is due but every claim slot is held by an outstanding claim.
    #[error("Scribe staging cannot take another claim: all {budget} claim slots are outstanding")]
    BudgetExhausted {
        /// Configured simultaneous-claim ceiling.
        budget: usize,
    },
    /// The ready index is unavailable or refused the claim for another reason.
    #[error(transparent)]
    Failed(#[from] ScribeError),
}

impl From<ClaimTakeError> for ScribeError {
    /// Collapses a refused take into the Scribe error a caller that cannot
    /// wait for a claim slot reports.
    fn from(error: ClaimTakeError) -> Self {
        match error {
            ClaimTakeError::BudgetExhausted { .. } => Self::Internal {
                detail: error.to_string(),
            },
            ClaimTakeError::Failed(error) => error,
        }
    }
}

/// Outstanding claims some caller in this process is currently publishing.
///
/// An outstanding claim outlives the publication that took it: a refused
/// publication leaves the claim, its slot, and its members in place so the
/// identical claim can run again. This set is what tells such a retry apart
/// from a claim still in flight, so no claim is ever driven by two
/// publishers at once. Entries live exactly as long as their [`DrivenClaim`].
#[derive(Debug, Default)]
struct ClaimDrivers {
    /// Identities of the claims currently held by a [`DrivenClaim`].
    driven: Mutex<HashSet<StagingClaimId>>,
    /// Wakes every publisher waiting for a claim slot when a drive ends.
    released: Notify,
}

impl ClaimDrivers {
    /// Takes the exclusive right to publish `claim`, unless another caller
    /// already holds it.
    ///
    /// The set stays consistent across a panic — every critical section is a
    /// single insert, remove, or read — so a poisoned lock is recovered rather
    /// than turned into a refusal that would strand the claim.
    fn drive(self: &Arc<Self>, claim: StagingClaim) -> Option<DrivenClaim> {
        let inserted = self
            .driven
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(claim.id());
        inserted.then(|| DrivenClaim {
            claim,
            drivers: Arc::clone(self),
        })
    }

    /// Ends one drive and wakes every publisher waiting for a claim slot.
    ///
    /// A settled claim has already returned its slot when its drive ends, and a
    /// refused one has just become retryable, so either way a waiter has new
    /// work to look for.
    fn release(&self, claim: StagingClaimId) {
        self.driven
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&claim);
        self.released.notify_waiters();
    }

    /// Returns whether no caller in this process is publishing any claim.
    fn is_idle(&self) -> bool {
        self.driven
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

/// An outstanding claim together with the exclusive right to publish it.
///
/// Handed out by [`ScribeStagingRuntime::take_claim`],
/// [`ScribeStagingRuntime::take_residue`], and
/// [`ScribeStagingRuntime::retryable_claims`]. Dropping it — after the claim
/// settles, after a refusal, or on cancellation — ends the drive, so a claim
/// that did not settle becomes retryable again.
#[derive(Debug)]
pub struct DrivenClaim {
    /// The claim this publisher owns.
    claim: StagingClaim,
    /// Registry the drive is released back to on drop.
    drivers: Arc<ClaimDrivers>,
}

impl Deref for DrivenClaim {
    /// The outstanding claim this drive grants the right to publish.
    type Target = StagingClaim;

    /// Exposes the driven claim's identity, key, and members.
    fn deref(&self) -> &StagingClaim {
        &self.claim
    }
}

impl Drop for DrivenClaim {
    /// Releases the drive so the claim can be retried or its slot reused.
    fn drop(&mut self) {
        self.drivers.release(self.claim.id());
    }
}

/// An open [`ScribeStagingRuntime::hold_staging`]: while it lives, every
/// frozen generation stages as a member. Dropping it, including on
/// cancellation, restores the direct floor.
#[must_use = "the hold ends when it is dropped"]
pub struct StagingHold<'a> {
    /// The runtime whose direct publication the hold suspends.
    runtime: &'a ScribeStagingRuntime,
}

impl Drop for StagingHold<'_> {
    /// Closes the hold; the last one restores direct publication.
    fn drop(&mut self) {
        self.runtime.staging_holds.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Late-bound pod ingress observer slot shared between Scribe admission and
/// persistence-lane canonical usage reconciliation.
type IngressObserverSlot = Arc<std::sync::OnceLock<Arc<dyn crate::usage::IngressBudgetObserver>>>;

/// Owner of one pod's staged members, ready index, and claim lifecycle.
pub struct ScribeStagingRuntime {
    /// Durable staged namespace this pod recovers and serves from.
    stage: Arc<ScribeHotStage>,
    /// Encoder and durable-charge owner for freshly frozen buckets.
    stager: ScribeMemberStager,
    /// Merge owner that re-validates a claim's members before encoding them.
    claims: ClaimAssembler,
    /// Fenced publication and member-retirement owner.
    publisher: ClaimPublisher,
    /// Tenant-fair ready index deciding which members become one object.
    assembly: Mutex<StagingAssembler>,
    /// Outstanding claims a publisher in this process is currently driving.
    drivers: Arc<ClaimDrivers>,
    /// Encoding context recorded for every key that has staged a member.
    contexts: Mutex<HashMap<ScribeAssemblyKey, ClaimContext>>,
    /// Approximate encoded size at which one published object closes.
    target_object_bytes: u64,
    /// Open [`StagingHold`]s: while any is open every frozen generation
    /// stages as a member, whatever its size, so the benchmark stage control
    /// publishes nothing. Production never opens one.
    staging_holds: AtomicUsize,
    /// Pod-wide authority registry, when this runtime belongs to a pod.
    ///
    /// Staging and publication are the two moments a generation's rows change
    /// hands, so this owner is what moves the authority forward. A fixture
    /// runtime built without a pod tracks no authority and none is asked of it.
    hot_sources: Option<Arc<ScribeHotSourceRegistry>>,
    /// Catalog holding the retained revisions recovered keys are rebuilt
    /// under; absent only where every table stays at its initial revision.
    catalog: Option<Arc<crate::catalog::BifrostCatalog>>,
    /// The Scribe's advisory Variant layouts each successful assembly refreshes.
    variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Committed direct claims whose durable claim record still holds unemitted
    /// metered usage awaiting acknowledgement by the usage emitter.
    pending_direct_usage: Mutex<Vec<PendingDirectUsage>>,
    /// Late-bound pod ingress observer and live stream identity, used on the
    /// persistence CPU lane to reconcile append-time O(columns) estimates to
    /// exact canonical [`crate::usage::meter_rows`] totals for live generations.
    ingress_observer: Option<(StreamIdentity, IngressObserverSlot)>,
    /// Read-only record of which shards contributed to each published claim.
    ///
    /// Neither the `file_list` row nor its promotion record names the shard
    /// lanes that produced an object — publication is a fact about rows, not
    /// about which lane froze them. Harnesses that need to prove a real
    /// cross-shard merge occurred read it here instead of inferring it from
    /// object counts.
    #[cfg(any(test, feature = "test-support"))]
    published_claims: Mutex<Vec<PublishedClaimObservation>>,
}

/// Which shards one published claim drew from, and what it published.
///
/// Recorded only under test support. Every object in one entry came from the
/// same merged claim, so an entry naming more than one shard proves each of its
/// objects is the product of a real cross-shard merge.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedClaimObservation {
    /// Object keys the claim committed, in artifact-ordinal order.
    pub object_keys: Vec<String>,
    /// Distinct shard lanes that froze the claim's contributing members.
    pub member_shards: Vec<u16>,
}

impl ScribeStagingRuntime {
    /// Composes the pod's staged lifecycle over one staged namespace.
    #[must_use]
    pub fn new(
        stage: Arc<ScribeHotStage>,
        publisher: ClaimPublisher,
        config: StagingAssemblerConfig,
    ) -> Self {
        Self {
            stage: Arc::clone(&stage),
            stager: ScribeMemberStager::new(Arc::clone(&stage)),
            claims: ClaimAssembler::new(stage),
            publisher,
            assembly: Mutex::new(StagingAssembler::new(config)),
            drivers: Arc::default(),
            contexts: Mutex::new(HashMap::new()),
            target_object_bytes: config.target_file_size_bytes(),
            staging_holds: AtomicUsize::new(0),
            hot_sources: None,
            catalog: None,
            variant_layouts: Arc::default(),
            pending_direct_usage: Mutex::new(Vec::new()),
            ingress_observer: None,
            #[cfg(any(test, feature = "test-support"))]
            published_claims: Mutex::new(Vec::new()),
        }
    }

    /// Binds this runtime to its pod's hot-source authority registry.
    ///
    /// Production wiring calls this before the runtime stages anything, so
    /// every member it makes durable hands its generation's authority over from
    /// the memtable in the same step that makes the rows survivable.
    #[must_use]
    pub fn with_hot_sources(mut self, hot_sources: Arc<ScribeHotSourceRegistry>) -> Self {
        self.publisher.set_hot_sources(Arc::clone(&hot_sources));
        self.hot_sources = Some(hot_sources);
        self
    }

    /// Installs the catalog whose retained revisions recovered keys are
    /// rebuilt under.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Option<Arc<crate::catalog::BifrostCatalog>>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Shares the Scribe's advisory Variant layout cache with this runtime, so
    /// the layouts its claims learn reach the generations its shards open.
    #[must_use]
    pub(crate) fn with_variant_layouts(
        mut self,
        variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    ) -> Self {
        self.variant_layouts = variant_layouts;
        self
    }

    /// Attaches the pod's live ingress budget observer so live generations
    /// metered on the persistence CPU lane reconcile any Variant or nested
    /// append-time estimate delta to the exact canonical byte count.
    #[must_use]
    pub(crate) fn with_ingress_observer(
        mut self,
        actor_stream: StreamIdentity,
        observer: Arc<std::sync::OnceLock<Arc<dyn crate::usage::IngressBudgetObserver>>>,
    ) -> Self {
        self.ingress_observer = Some((actor_stream, observer));
        self
    }

    /// Reconciles the pod's real-time ingress counter when `origin` was
    /// accepted live on this pod and canonical [`crate::usage::meter_rows`]
    /// differs from the append-time O(columns) estimate.
    fn reconcile_live_ingress(
        &self,
        origin: crate::scribe::member_stager::StagedMemberOrigin,
        frozen: &crate::scribe::memtable::FrozenMemtable,
        usage: Option<&crate::usage::UsageSummary>,
    ) {
        let Some((actor_stream, slot)) = &self.ingress_observer else {
            return;
        };
        if origin.node_id != actor_stream.node_id
            || origin.writer_epoch != actor_stream.writer_epoch
        {
            return;
        }
        let Some(summary) = usage else {
            return;
        };
        let Some(observer) = slot.get() else {
            return;
        };
        if !frozen.charge.claim_ingress_reconciliation() {
            return;
        }
        let recorded = frozen.charge.estimated_ingress_by_batch();
        crate::usage::reconcile_live_generation_ingress_with_estimates(
            observer.as_ref(),
            frozen.seal_key.tenant,
            &frozen.seal_key.table,
            &frozen.batches,
            summary,
            recorded,
        );
    }

    /// Locks the assembler that owns the ready index and outstanding claims.
    ///
    /// Every ownership transition — durable registration, claim take,
    /// settlement, and restoration — publishes the staged-backlog gauges from
    /// the guard it mutated through, before releasing it. Publishing under the
    /// same lock orders the gauge writes with the transitions, so a stale
    /// snapshot can never overwrite a later one and the gauges always end at
    /// the members this runtime actually holds.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ready index is poisoned.
    fn lock_assembly(&self) -> Result<MutexGuard<'_, StagingAssembler>, ScribeError> {
        self.assembly
            .lock()
            .map_err(|_| poisoned("staged ready index"))
    }

    /// Returns the staged backlog the assembler currently owns for one
    /// logical table, or for the whole pod when `table_name` is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ready index is poisoned.
    pub fn backlog(&self, table_name: Option<&str>) -> Result<StagingBacklog, ScribeError> {
        let mut backlog = self.lock_assembly()?.backlog_of(table_name);
        let pending = self
            .pending_direct_usage
            .lock()
            .map_err(|_| poisoned("pending direct usage registry"))?;
        for item in pending.iter() {
            if let Some(filter) = table_name
                && item.key.table().name != filter
            {
                continue;
            }
            if let Some(oldest_micros) = item
                .usage
                .entries
                .iter()
                .map(|entry| entry.accepted_at_micros)
                .min()
                && let Some(oldest) = DateTime::from_timestamp_micros(oldest_micros)
            {
                backlog.oldest_unemitted_usage_at = Some(
                    backlog
                        .oldest_unemitted_usage_at
                        .map_or(oldest, |current| current.min(oldest)),
                );
            }
        }
        Ok(backlog)
    }

    /// Encodes one frozen bucket into durable, preflighted local runs.
    ///
    /// This is the blocking half of staging and belongs on the persistence CPU
    /// lane. The context is recorded before the runs are durable rather than
    /// after, so a member that becomes ready can never be claimed under a key
    /// whose schema and layout the runtime cannot name.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the context registry is
    /// unavailable or the member cannot be encoded, fsynced, preflighted, or
    /// charged against the staging volume.
    pub fn encode_member(
        &self,
        request: StageMemberRequest<'_>,
        context: ClaimContext,
    ) -> Result<StagedRuns, ScribeError> {
        let origin = request.origin;
        let frozen = request.frozen;
        let staged = self.stager.encode_runs(request)?;
        self.reconcile_live_ingress(origin, frozen, staged.usage());
        self.contexts
            .lock()
            .map_err(|_| poisoned("staged claim context registry"))?
            .insert(staged.key().clone(), context);
        Ok(staged)
    }

    /// Makes a staged member's runs durable and claimable.
    ///
    /// Returning is the boundary the WAL retires against: the rows survive and
    /// are servable without the segments behind them. The member joins the
    /// ready index only after its directory entry is synced, so a crash
    /// between the two leaves complete runs that recovery restores as Ready
    /// under the ready instant their footer facts carry.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the member cannot be made
    /// durable, the ready index is unavailable, or the member is already
    /// owned — registering it twice would publish its rows twice.
    pub async fn register_member(&self, staged: StagedRuns) -> Result<(), ScribeError> {
        let key = staged.key().clone();
        let member = staged.member();
        let runs = staged.runs().to_vec();
        let bytes = staged.staged_bytes();
        let footers = staged.footers().clone();
        let wal = staged.wal();
        let ready = self.stager.publish_ready(staged).await?;
        {
            let mut assembly = self.lock_assembly()?;
            assembly
                .register_ready(&key, ready)
                .map_err(|error| ScribeError::Internal {
                    detail: format!("register the staged member as ready: {error}"),
                })?;
            assembly.backlog().publish();
        }
        self.advance_authority(
            &key,
            member,
            crate::scribe::hot_source::HotAuthority::StagedRun {
                member,
                runs,
                bytes,
                footers,
                wal: (
                    crate::scribe::wal::WalLsn::new(wal.min),
                    crate::scribe::wal::WalLsn::new(wal.max),
                ),
            },
        )
    }

    /// Moves one member's generation to a later authority in the pod registry.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses the move,
    /// which means the generation is unknown to it or the move is not strictly
    /// forward — either way a reader could be sent to rows that are not there.
    fn advance_authority(
        &self,
        key: &ScribeAssemblyKey,
        member: crate::scribe::assembly::StagedMemberId,
        authority: crate::scribe::hot_source::HotAuthority,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        hot_sources
            .advance(
                &key.seal_key(),
                crate::scribe::hot_source::GenerationOrdinal::new(
                    member.shard(),
                    member.generation(),
                ),
                authority,
            )
            .map_err(|error| ScribeError::Internal {
                detail: format!(
                    "move the authority of staged member {}-{} forward: {error}",
                    member.shard(),
                    member.generation()
                ),
            })?;
        Ok(())
    }

    /// Takes the next claim any tenant is entitled to, if one is due.
    ///
    /// The claim is returned already driven by the caller, under the same
    /// ready-index lock that created it, so no retry can observe it unowned.
    ///
    /// # Errors
    ///
    /// Returns [`ClaimTakeError::BudgetExhausted`] when a key is due while
    /// every claim slot is held, and [`ClaimTakeError::Failed`] when the ready
    /// index is unavailable or refuses the claim. A full budget with nothing
    /// due is not an error; it returns `Ok(None)` like any other idle poll.
    pub fn take_claim(&self, now: DateTime<Utc>) -> Result<Option<DrivenClaim>, ClaimTakeError> {
        let mut assembly = self.lock_assembly()?;
        let claim = assembly
            .next_claim(now)
            .map_err(|error| take_refused("take the next due staging claim", error))?;
        self.drive_taken(&assembly, claim)
    }

    /// Drives a claim the ready index just created and republishes the backlog.
    ///
    /// Runs under the ready-index guard that created the claim.
    ///
    /// # Errors
    ///
    /// Returns [`ClaimTakeError::Failed`] when the fresh claim is already
    /// driven, which would mean the ready index handed out one member set
    /// twice.
    fn drive_taken(
        &self,
        assembly: &StagingAssembler,
        claim: Option<StagingClaim>,
    ) -> Result<Option<DrivenClaim>, ClaimTakeError> {
        let Some(claim) = claim else {
            return Ok(None);
        };
        assembly.backlog().publish();
        let id = claim.id();
        self.drivers.drive(claim).map(Some).ok_or_else(|| {
            ClaimTakeError::Failed(ScribeError::Internal {
                detail: format!("freshly taken staging claim {id} is already being published"),
            })
        })
    }

    /// Returns every outstanding claim under its original durable identity.
    ///
    /// Startup uses this after stage and publication-manifest recovery so
    /// `Claimed` and `Publishing` work re-enters the production publisher
    /// before admission opens. Live callers do not poll this queue because the
    /// worker that took a new claim already owns its execution.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ready-index owner is poisoned.
    pub fn resumable_claims(&self) -> Result<Vec<StagingClaim>, ScribeError> {
        Ok(self
            .assembly
            .lock()
            .map_err(|_| poisoned("staged ready index"))?
            .resumable_claims())
    }

    /// Returns the object storage final objects stream into.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub(crate) fn remote_objects(&self) -> crate::scribe::parquet_writer::RemoteObjects {
        self.publisher.remote_objects()
    }

    /// Drives every outstanding claim no publisher holds.
    ///
    /// An outstanding claim that is not driven is one whose publication was
    /// refused. Its driver resumes it with [`Self::finish_committed`] first:
    /// a claim refused after its fenced commit has only retirement left, and a
    /// claim refused before it re-runs the identical publication — the claim
    /// identity, the publication operation, the uploaded objects, and the
    /// fenced `file_list` transaction are all derived from the member set, so
    /// a replay either commits or recognises its own earlier commit.
    ///
    /// Each claim is marked driven under the ready-index lock, so a claim
    /// another publisher is driving — still in flight, not refused — is never
    /// returned.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ready-index owner is
    /// poisoned.
    pub fn retryable_claims(&self) -> Result<Vec<DrivenClaim>, ScribeError> {
        Ok(self
            .lock_assembly()?
            .resumable_claims()
            .into_iter()
            .filter_map(|claim| self.drivers.drive(claim))
            .collect())
    }

    /// Finishes and settles one retried claim whose fenced commit already
    /// landed, returning `false` when it still has to publish.
    ///
    /// The claim's durable record decides (see
    /// [`ClaimPublisher::finish_committed`]); a committed claim's survivors are
    /// retired and its slot returns to the budget without republishing, so
    /// publication continues without a restart. Commit counters are not
    /// incremented here: they count the attempt that observed the commit.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a record cannot be read, the
    /// survivors contradict a committed claim, retirement is refused, or the
    /// ready index cannot settle the claim. The claim stays outstanding and the
    /// next attempt resumes from what the refusal left durable.
    pub async fn finish_committed(&self, claim: &DrivenClaim) -> Result<bool, ScribeError> {
        if !self.publisher.finish_committed(claim).await? {
            return Ok(false);
        }
        self.settle(claim.id())?;
        Ok(true)
    }

    /// Returns a future that completes when any claim's drive next ends.
    ///
    /// A publisher that found every claim slot held creates this *before* it
    /// asks for a claim, so a release racing that request still wakes it.
    pub fn claim_released(&self) -> Notified<'_> {
        self.drivers.released.notified()
    }

    /// Returns whether no publisher in this process is driving any claim.
    ///
    /// With the budget exhausted and no drive in progress, no release is
    /// coming: every slot belongs to a claim no publisher can run again.
    #[must_use]
    pub fn drives_no_claims(&self) -> bool {
        self.drivers.is_idle()
    }

    /// Takes every ready member of one key as a residue claim.
    ///
    /// Used when waiting for target can no longer pay for itself: the partition
    /// closed, the pod is draining, or pressure requires the staged bytes back.
    ///
    /// The claim is returned already driven by the caller.
    ///
    /// # Errors
    ///
    /// Returns [`ClaimTakeError::BudgetExhausted`] when the key holds ready
    /// members while every claim slot is held, and [`ClaimTakeError::Failed`]
    /// when the ready index is unavailable or refuses the claim.
    pub fn take_residue(
        &self,
        key: &ScribeAssemblyKey,
        cause: ClaimCause,
    ) -> Result<Option<DrivenClaim>, ClaimTakeError> {
        let mut assembly = self.lock_assembly()?;
        let claim = assembly
            .claim_residue(key, cause)
            .map_err(|error| take_refused("take the residue claim for a staged key", error))?;
        self.drive_taken(&assembly, claim)
    }

    /// Raises the registry's reported publication revisions to every one
    /// this node committed in an earlier process.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the revisions cannot be read or the
    /// registry lock is poisoned.
    pub async fn restore_publication_revisions(&self) -> Result<(), ScribeError> {
        self.publisher.restore_publication_revisions().await
    }

    /// Rebuilds the ready and claim indexes from what survived on the volume.
    ///
    /// Startup runs this before admission opens. The staged namespace has
    /// already joined claim records to complete runs (see
    /// [`ScribeHotStage::recover`]), retired committed claims, and discarded
    /// torn members, so what is rebuilt here is the in-memory ownership those
    /// durable facts imply: members named by no claim re-enter the ready
    /// index, and members a claim without a commit names are restored as that
    /// claim under its original identity. `reconciled` names the object bases
    /// startup publication recovery committed, which settles direct claims
    /// that crashed between their durable manifest and their commit record.
    ///
    /// The volume governor's registration scan is the one charge for staged
    /// files that survived; restore never charges them again.
    ///
    /// Each key's encoding context is reconstructed from the same two
    /// authorities the members were staged under: the physical schema is read
    /// from the members' own Parquet runs, and the write recipe is re-resolved
    /// from the registry and then required to reproduce the exact key the
    /// runs' facts carry. A registry that no longer produces that key is
    /// contradictory lineage, not a recoverable difference, so the restore
    /// fails closed rather than merging durable rows under a recipe they were
    /// not written with.
    ///
    /// Returns the number of members restored.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the staged namespace cannot be
    /// recovered, a member's binding, schema, or recipe cannot be
    /// reconstructed, the recovered layout contradicts the key, or the ready
    /// index refuses a duplicate member.
    pub async fn restore(
        &self,
        pool: &OperatorPool,
        reconciled: &HashSet<String>,
    ) -> Result<usize, ScribeError> {
        let recovered =
            self.stage
                .recover(reconciled)
                .await
                .map_err(|error| ScribeError::Internal {
                    detail: format!("recover the staged namespace: {error}"),
                })?;
        let mut restored = 0;
        for (key, recovered) in recovered {
            if !recovered.pending_direct_usage.is_empty() {
                self.pending_direct_usage
                    .lock()
                    .map_err(|_| poisoned("pending direct usage registry"))?
                    .extend(recovered.pending_direct_usage.iter().cloned());
            }
            if recovered.ready.is_empty() && recovered.claims.is_empty() {
                continue;
            }
            self.restore_authorities(&key, &recovered)?;
            let mut members = Vec::new();
            for member in &recovered.ready {
                members.push(RecoveredMember::Ready(ready_member(member)?));
            }
            for claim in &recovered.claims {
                for member in &claim.members {
                    members.push(RecoveredMember::Claimed {
                        claim: claim.claim,
                        member: ready_member(member)?,
                    });
                }
            }
            let kept = recovered
                .ready
                .iter()
                .chain(recovered.claims.iter().flat_map(|claim| &claim.members))
                .collect::<Vec<_>>();
            let context = self.restore_context(pool, &key, &kept).await?;
            restored += members.len();
            self.lock_assembly()?
                .restore(&key, members)
                .map_err(|error| ScribeError::Internal {
                    detail: format!("restore a recovered staged key: {error}"),
                })?;
            self.contexts
                .lock()
                .map_err(|_| poisoned("staged claim context registry"))?
                .insert(key.clone(), context);
        }
        self.lock_assembly()?.backlog().publish();
        Ok(restored)
    }

    /// Installs the staged-run authority of every member recovery kept.
    ///
    /// A member of a claim without a commit is also marked as possibly
    /// committed (see
    /// [`crate::scribe::hot_source::ScribeHotSourceRegistry::begin_publication`]):
    /// an earlier process may have committed the claim without recording it,
    /// so captures refuse the table until the resumed publication settles.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses a restored
    /// authority, which means two members claim the same generation.
    fn restore_authorities(
        &self,
        key: &ScribeAssemblyKey,
        recovered: &RecoveredKey,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        let seal_key = key.seal_key();
        let members = recovered.ready.iter().map(|member| (member, false)).chain(
            recovered
                .claims
                .iter()
                .flat_map(|claim| claim.members.iter().map(|member| (member, true))),
        );
        for (member, claimed) in members {
            let id = member.member();
            let wal = member.wal_range();
            let authority = crate::scribe::hot_source::HotAuthority::StagedRun {
                member: id,
                runs: member.run_paths().to_vec(),
                bytes: member.encoded_bytes(),
                footers: member.footers(),
                wal: (
                    crate::scribe::wal::WalLsn::new(wal.min),
                    crate::scribe::wal::WalLsn::new(wal.max),
                ),
            };
            let generation =
                crate::scribe::hot_source::GenerationOrdinal::new(id.shard(), id.generation());
            hot_sources
                .restore_durable(&seal_key, generation, authority)
                .and_then(|()| {
                    if claimed {
                        hot_sources.begin_publication(&seal_key, &[generation])
                    } else {
                        Ok(())
                    }
                })
                .map_err(|error| ScribeError::Internal {
                    detail: format!(
                        "restore the authority of staged member {}-{}: {error}",
                        id.shard(),
                        id.generation()
                    ),
                })?;
        }
        Ok(())
    }

    /// Reconstructs one recovered key's encoding context, or fails closed.
    ///
    /// The layout is re-resolved from the recipe the members' rows were
    /// accepted under, which their footer facts carry, against the logical schema
    /// reconstructed from the runs' own (possibly shredded) layout, so a later
    /// Bloom or layout alteration never strands them.
    ///
    /// `members` are the members restore keeps; the schema is read from their
    /// runs. The run writer's footer identity and member-fact keys are dropped from
    /// the reconstructed schema, so a resumed claim seals the same bytes as the
    /// claim the live context assembled.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the key names no run to read the
    /// schema from, the binding cannot be resolved, the schema on disk is not
    /// the schema the key fingerprints, the registry has no recipe for the
    /// table, or the resolved recipe does not reproduce the key.
    async fn restore_context(
        &self,
        pool: &OperatorPool,
        key: &ScribeAssemblyKey,
        members: &[&StagedMember],
    ) -> Result<ClaimContext, ScribeError> {
        let run = members
            .iter()
            .flat_map(|member| member.run_paths())
            .next()
            .cloned()
            .ok_or_else(|| ScribeError::Internal {
                detail: "a recovered staged key names no run to read its schema from".to_owned(),
            })?;
        let physical = crate::scribe::member_stager::preflight_run(&run, key.tenant())?.schema;
        let mut schema =
            crate::schema::logical_schema(&physical).map_err(|detail| ScribeError::Internal {
                detail: format!("reconstruct a recovered staged run's logical schema: {detail}"),
            })?;
        for key in [
            crate::parquet::footer::KEY_SCHEMA,
            crate::parquet::footer::KEY_OBJECT,
            crate::parquet::footer::KEY_TENANT,
            crate::scribe::hot_stage::KEY_STAGED_MEMBER,
        ] {
            schema.metadata.remove(key);
        }
        let schema = Arc::new(schema);
        if crate::parquet::footer::schema_fingerprint(schema.as_ref()) != key.schema_fingerprint() {
            return Err(ScribeError::Internal {
                detail: "a recovered staged run's schema is not the schema its key names"
                    .to_owned(),
            });
        }
        let binding =
            TenantTableBinding::resolve((key.tenant(), key.table().clone())).map_err(|error| {
                ScribeError::Internal {
                    detail: format!(
                        "resolve the binding a recovered staged key publishes under: {error}"
                    ),
                }
            })?;
        let recipe = crate::scribe::write_recipe::resolve_write_recipe(
            pool,
            self.catalog.as_deref(),
            &binding,
            &key.seal_key(),
            schema.as_ref(),
        )
        .await?;
        Ok(ClaimContext {
            schema,
            layout: (*recipe.layout).clone(),
            sort_order_id: recipe.sort_order_id,
            binding,
        })
    }

    /// Returns every key that still holds ready, unpublished members.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ready index is unavailable.
    pub fn ready_keys(&self) -> Result<Vec<ScribeAssemblyKey>, ScribeError> {
        Ok(self
            .assembly
            .lock()
            .map_err(|_| poisoned("staged ready index"))?
            .ready_keys())
    }

    /// Re-validates a claim's members and returns its runs in merge order.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a member's runs are missing or
    /// incomplete, or its claim record cannot be written.
    pub async fn gather(&self, claim: &StagingClaim) -> Result<ClaimRuns, ScribeError> {
        self.claims.gather(claim).await
    }

    /// Merges one claim's runs into rolling sealed objects.
    ///
    /// This is the blocking half of assembly and belongs on the persistence CPU
    /// lane. Objects roll at the configured target, so a claim that overshoots
    /// its target publishes several objects rather than one oversized one. A
    /// successful assembly refreshes the process's advisory Variant layout for
    /// the claim's exact tenant, table, and version, so generations opened
    /// later retain their rows in the layout this claim learned.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the key has no recorded encoding
    /// context, a run cannot be decoded, or the merge writes a different number
    /// of rows than the claim's members promised.
    pub fn assemble(
        &self,
        claim: &StagingClaim,
        request: AssembleRequest<'_>,
    ) -> Result<AssembledClaim, ScribeError> {
        let context = self.context_for(claim.key())?;
        let object_base = claim_object_base(claim, request.runs.wal(), &context)?;
        let resources = request.memory.clone();
        let assembled = self.claims.encode(AssembleClaimRequest {
            runs: request.runs,
            schema: Arc::clone(&context.schema),
            layout: &context.layout,
            destination: request.destination,
            object_base: &object_base,
            target_object_bytes: self.target_object_bytes,
            memory: request.memory,
            tenant: context.binding.tenant,
            table_version: claim.key().table_version(),
            partition: claim.key().partition(),
        })?;
        let key = claim.key();
        self.variant_layouts.install(
            &resources,
            (key.tenant(), key.table().clone(), key.table_version()),
            Arc::clone(&context.schema),
            assembled.variant_layout.clone(),
        );
        Ok(assembled)
    }

    /// Publishes one assembled claim, retires its members, and settles it.
    ///
    /// Settlement is last and deliberately so: the claim slot returns to the
    /// budget only after the members are published, retired, and their staged
    /// bytes released, which is what keeps a restarted pod from claiming rows
    /// an interrupted publication may already have written.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the key has no recorded context,
    /// publication fails or is uncertain, the ready index is unavailable, or
    /// the released staged bytes cannot be returned to the governed volume.
    pub async fn publish(
        &self,
        claim: &StagingClaim,
        runs: &ClaimRuns,
        assembled: &AssembledClaim,
        actor_stream: StreamIdentity,
    ) -> Result<PublishedClaim, ScribeError> {
        let context = self.context_for(claim.key())?;
        let object_base = claim_object_base(claim, runs.wal(), &context)?;
        let published = match self
            .publisher
            .publish(PublishClaimRequest {
                claim,
                wal: runs.wal(),
                artifacts: &assembled.artifacts,
                direct: None,
                binding: &context.binding,
                sort_order_id: context.sort_order_id,
                object_base: &object_base,
                actor_stream,
                usage: runs.usage(),
            })
            .await
        {
            Ok(published) => published,
            Err(error) => {
                if error.is_post_commit_usage_failure() {
                    self.lock_assembly()?.mark_awaiting_usage(claim.id());
                }
                return Err(error.into_scribe_error());
            }
        };
        Self::record_committed_claim(&assembled.artifacts);
        #[cfg(any(test, feature = "test-support"))]
        self.record_published_claim(claim, &published);
        self.settle(claim.id())?;
        Ok(published)
    }

    /// Reports whether a frozen generation is large enough to publish as its
    /// own direct claim rather than stage a run and wait for a merge: at least
    /// a quarter of the hot object target. A pod whose memtable cannot hold
    /// every active key at the full target (many tenants) freezes keys below
    /// it; staging those would encode every row twice, while one object of a
    /// quarter target or more is already large enough to publish on its own.
    ///
    /// While a [`StagingHold`] is open, or while Scribe is under memtable
    /// pressure (`under_pressure`), no generation publishes directly so every
    /// frozen generation stages as a member and releases immutable memory
    /// immediately without waiting on usage emission.
    #[must_use]
    pub fn publishes_directly(
        &self,
        frozen: &crate::scribe::memtable::FrozenMemtable,
        under_pressure: bool,
    ) -> bool {
        !under_pressure
            && self.staging_holds.load(Ordering::Acquire) == 0
            && u64::try_from(frozen.arrow_bytes)
                .is_ok_and(|bytes| bytes >= self.target_object_bytes.div_ceil(4))
    }

    /// Opens a hold under which every frozen generation stages as a member
    /// rather than publishing directly, until the returned hold drops.
    ///
    /// Only the benchmark stage control ([`crate::scribe::Scribe::stage_writable`])
    /// opens one, for the freeze and drain it waits on, so its "publish
    /// nothing" contract holds for keys above the direct floor. Holds nest.
    pub fn hold_staging(&self) -> StagingHold<'_> {
        self.staging_holds.fetch_add(1, Ordering::AcqRel);
        StagingHold { runtime: self }
    }

    /// Describes one target-size generation as its own direct claim.
    ///
    /// Pure: nothing is written until [`Self::form_direct`].
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the bucket's counts overflow or
    /// its object base cannot be derived.
    pub fn direct_claim(
        &self,
        request: &StageMemberRequest<'_>,
        context: ClaimContext,
    ) -> Result<DirectClaim, ScribeError> {
        let key = request.assembly_key();
        let member = request.member();
        let (raw_bytes, rows) = request.raw_bytes_and_rows()?;
        let usage = match &request.frozen.usage {
            Some(usage) => Some(usage.clone()),
            None => crate::usage::meter_rows(
                request.frozen.seal_key.tenant,
                &request.frozen.seal_key.table,
                &request.frozen.batches,
            )
            .map_err(|error| ScribeError::Internal {
                detail: format!("meter the direct claim's accepted rows: {error}"),
            })?,
        };
        self.reconcile_live_ingress(request.origin, request.frozen, usage.as_ref());
        let facts = StagedMemberFacts::new(
            &key,
            member,
            request.origin.wal,
            rows,
            raw_bytes,
            request.ready_at,
        )
        .with_usage(usage);
        let claim = StagingClaim::direct(key, member, raw_bytes, rows, request.ready_at);
        let object_base = claim_object_base(&claim, request.origin.wal, &context)?;
        Ok(DirectClaim {
            claim,
            member: DirectMember { facts, object_base },
            context,
        })
    }

    /// Records a direct claim before its generation is encoded or uploaded.
    ///
    /// Returns `true` when an earlier attempt already recorded the claim's
    /// commit, in which case [`Self::finish_direct`] completes it and nothing
    /// is published again.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the record cannot be read,
    /// contradicts the claim, or cannot be written durably.
    pub async fn form_direct(&self, direct: &DirectClaim) -> Result<bool, ScribeError> {
        let claim = &direct.claim;
        let failed = |error: crate::scribe::hot_stage::HotStageError| ScribeError::Internal {
            detail: format!("record direct claim {}: {error}", claim.id()),
        };
        if self
            .stage
            .claim_record(claim.key(), claim.id())
            .await
            .map_err(failed)?
            .is_some_and(|record| record.commit().is_some())
        {
            return Ok(true);
        }
        self.stage
            .form_claim(claim.key(), claim.id(), &[], Some(&direct.member))
            .await
            .map_err(failed)?;
        Ok(false)
    }

    /// Encodes a direct claim's frozen generation into its one sealed final object.
    ///
    /// This is the blocking half and belongs on the persistence CPU lane. The
    /// object's Variant layout is sampled from the frozen batches before the
    /// writer opens, the rows are sorted once over the whole generation, and
    /// a successful encode refreshes the process's advisory layout for the
    /// claim's exact tenant, table, and version, as assembly does.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the sample or the writer refuses the rows.
    pub fn encode_direct(
        &self,
        direct: &DirectClaim,
        frozen: &crate::scribe::memtable::FrozenMemtable,
        destination: crate::scribe::parquet_writer::ArtifactDestination<'_>,
        memory: crate::resources::ScribeResources,
    ) -> Result<BoundedParquetArtifactSet, ScribeError> {
        let variant_layout = crate::scribe::claim_sample::ClaimVariantSample::frozen(
            direct.claim.id(),
            &frozen.batches,
            &direct.context.schema,
        )
        .layout(&memory)?;
        let (artifacts, _) = crate::scribe::parquet_writer::encode_single_object(
            frozen,
            &direct.context.binding,
            crate::scribe::parquet_writer::ArtifactPlan {
                destination,
                object_base: &direct.member.object_base,
                layout: &direct.context.layout,
                first_ordinal: 0,
                target_object_bytes: crate::scribe::parquet_writer::ArtifactPlan::SINGLE_OBJECT,
                tenant: frozen.seal_key.tenant,
                table_version: frozen.seal_key.table_version,
                partition: &frozen.seal_key.partition,
                member_facts: None,
            },
            memory.clone(),
            variant_layout.clone(),
        )?;
        let key = direct.claim.key();
        self.variant_layouts.install(
            &memory,
            (key.tenant(), key.table().clone(), key.table_version()),
            Arc::clone(&direct.context.schema),
            variant_layout,
        );
        Ok(artifacts)
    }

    /// Publishes a direct claim's sealed objects through the fenced commit.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when publication fails or is
    /// uncertain after reconciliation, or the commit cannot be recorded.
    pub async fn publish_direct(
        &self,
        direct: &DirectClaim,
        artifacts: &BoundedParquetArtifactSet,
        actor_stream: StreamIdentity,
    ) -> Result<PublishedClaim, ScribeError> {
        let published = self
            .publisher
            .publish(PublishClaimRequest {
                claim: &direct.claim,
                wal: direct.member.facts.wal_range(),
                artifacts,
                direct: Some(&direct.member),
                binding: &direct.context.binding,
                sort_order_id: direct.context.sort_order_id,
                object_base: &direct.member.object_base,
                actor_stream,
                usage: direct.member.facts.usage(),
            })
            .await
            .map_err(crate::scribe::claim_publication::ClaimPublishError::into_scribe_error)?;
        if let Some(pending) = &published.pending_usage {
            self.pending_direct_usage
                .lock()
                .map_err(|_| poisoned("pending direct usage registry"))?
                .push(pending.clone());
        }
        Self::record_committed_claim(artifacts);
        #[cfg(any(test, feature = "test-support"))]
        self.record_published_claim(&direct.claim, &published);
        Ok(published)
    }

    /// Emits every pending direct-claim usage obligation under its original
    /// deterministic delivery id and retires each claim record only after the
    /// usage emitter acknowledges it.
    ///
    /// Unacknowledged obligations stay both in memory and durable on disk so a
    /// later lifecycle tick or restart retries them without losing or
    /// double-counting usage.
    ///
    /// # Errors
    ///
    /// Returns the first emission or claim-retirement failure after retaining
    /// every unretired obligation for retry.
    pub async fn flush_pending_direct_usage(&self) -> Result<usize, ScribeError> {
        let pending: Vec<PendingDirectUsage> = {
            let mut guard = self
                .pending_direct_usage
                .lock()
                .map_err(|_| poisoned("pending direct usage registry"))?;
            std::mem::take(&mut *guard)
        };
        if pending.is_empty() {
            return Ok(0);
        }
        let mut flushed = 0_usize;
        let mut remaining = Vec::new();
        let mut first_error = None;
        for item in pending {
            let wal = item.direct.facts.wal_range();
            let (Ok(wal_min), Ok(wal_max)) = (i64::try_from(wal.min), i64::try_from(wal.max))
            else {
                let err = ScribeError::Internal {
                    detail: format!(
                        "pending direct claim {} WAL range exceeds i64 bounds",
                        item.claim
                    ),
                };
                first_error.get_or_insert(err);
                remaining.push(item);
                continue;
            };
            match self
                .publisher
                .emit_usage(&item.key, wal_min, wal_max, item.claim, &item.usage)
                .await
            {
                Ok(()) => {
                    if let Err(error) = self
                        .stage
                        .retire_claim(
                            &item.key,
                            item.claim,
                            &[item.direct.facts.member()],
                            Some(&item.direct),
                        )
                        .await
                    {
                        first_error.get_or_insert_with(|| ScribeError::Internal {
                            detail: format!(
                                "retire direct claim {} after usage ack: {error}",
                                item.claim
                            ),
                        });
                        remaining.push(item);
                    } else {
                        flushed += 1;
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                    remaining.push(item);
                }
            }
        }
        if !remaining.is_empty() {
            let mut guard = self
                .pending_direct_usage
                .lock()
                .map_err(|_| poisoned("pending direct usage registry"))?;
            guard.extend(remaining);
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(flushed)
    }

    /// Completes a direct claim whose commit an earlier attempt recorded.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the WAL range cannot be folded
    /// or the record cannot be removed.
    pub async fn finish_direct(&self, direct: &DirectClaim) -> Result<(), ScribeError> {
        let claim = &direct.claim;
        self.stage
            .retire_claim(
                claim.key(),
                claim.id(),
                &[direct.member.facts.member()],
                Some(&direct.member),
            )
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("finish committed direct claim {}: {error}", claim.id()),
            })
    }

    /// Counts one committed claim and the objects it published.
    ///
    /// Runs only after the fenced `file_list` transaction committed, so
    /// `bifrost_scribe_staging_claims_published_total`,
    /// `bifrost_scribe_publication_files_total`, and
    /// `bifrost_scribe_publication_bytes_total` describe committed output, not
    /// attempts. A claim reconciled after a lost commit response is counted
    /// once by the attempt that observed the commit.
    fn record_committed_claim(artifacts: &BoundedParquetArtifactSet) {
        let artifacts = artifacts.as_slice();
        metrics::counter!("bifrost_scribe_staging_claims_published_total").increment(1);
        metrics::counter!("bifrost_scribe_publication_files_total")
            .increment(u64::try_from(artifacts.len()).unwrap_or(u64::MAX));
        metrics::counter!("bifrost_scribe_publication_bytes_total")
            .increment(artifacts.iter().map(|artifact| artifact.file_size).sum());
    }

    /// Records which shards produced the members of one committed claim.
    ///
    /// Deliberately infallible and lock-tolerant: a poisoned observation lock
    /// must never turn a successful publication into a failure, because the
    /// record exists only so a harness can read what already happened.
    #[cfg(any(test, feature = "test-support"))]
    fn record_published_claim(&self, claim: &StagingClaim, published: &PublishedClaim) {
        let mut member_shards: Vec<u16> = claim
            .members()
            .iter()
            .map(|member| member.id().shard())
            .collect();
        member_shards.sort_unstable();
        member_shards.dedup();
        if let Ok(mut observations) = self.published_claims.lock() {
            observations.push(PublishedClaimObservation {
                object_keys: published.object_identities.clone(),
                member_shards,
            });
        }
    }

    /// Returns every claim this runtime has published, in publication order.
    ///
    /// # Panics
    ///
    /// Panics when the observation lock is poisoned, which means a harness
    /// thread already failed while holding it.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn published_claims_for_test(&self) -> Vec<PublishedClaimObservation> {
        self.published_claims
            .lock()
            .expect("staged publication observations are not poisoned")
            .clone()
    }

    /// Returns the claim slot and republishes the staged backlog.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ready index is unavailable
    /// or the claim is unknown.
    fn settle(&self, claim: StagingClaimId) -> Result<(), ScribeError> {
        let mut assembly = self.lock_assembly()?;
        assembly
            .settle_claim(claim)
            .map_err(|error| ScribeError::Internal {
                detail: format!("settle a published staging claim: {error}"),
            })?;
        assembly.backlog().publish();
        Ok(())
    }

    /// Returns the encoding context recorded when the key first staged a member.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry is unavailable or
    /// holds no context for the key. A claim over members this pod never staged
    /// is left alone rather than merged under a re-resolved recipe that may no
    /// longer be the one its rows were written with.
    fn context_for(&self, key: &ScribeAssemblyKey) -> Result<ClaimContext, ScribeError> {
        self.contexts
            .lock()
            .map_err(|_| poisoned("staged claim context registry"))?
            .get(key)
            .cloned()
            .ok_or_else(|| ScribeError::Internal {
                detail: "staged assembly key carries no recorded encoding context".to_owned(),
            })
    }
}

impl std::fmt::Debug for ScribeStagingRuntime {
    /// Names the runtime without exposing its pooled or object-store owners.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScribeStagingRuntime")
            .field("target_object_bytes", &self.target_object_bytes)
            .finish_non_exhaustive()
    }
}

/// Builds the deterministic object base one claim's objects share.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the key's node identity is not a
/// UUID or the claim's WAL union is reversed.
fn claim_object_base(
    claim: &StagingClaim,
    wal: StagedLsnRange,
    context: &ClaimContext,
) -> Result<String, ScribeError> {
    Ok(ScribeClaimIdentity::new(
        &context.binding,
        claim.key().partition().clone(),
        &claim.key().node_id().to_string(),
        claim.key().writer_epoch().as_i64(),
        &claim.id(),
        wal.min,
        wal.max,
    )?
    .object_base())
}

/// Classifies a ready-index refusal to hand out a claim.
///
/// An exhausted claim budget stays typed as backpressure; every other refusal
/// is an internal failure described by `action`.
fn take_refused(action: &str, error: AssemblyError) -> ClaimTakeError {
    match error {
        AssemblyError::ClaimBudgetExhausted { budget } => {
            ClaimTakeError::BudgetExhausted { budget }
        }
        error => ClaimTakeError::Failed(ScribeError::Internal {
            detail: format!("{action}: {error}"),
        }),
    }
}

/// Projects one recovered member into the value the ready index restores.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the member carries no bytes or rows.
fn ready_member(member: &StagedMember) -> Result<ReadyMember, ScribeError> {
    member
        .ready_member()
        .map_err(|error| ScribeError::Internal {
            detail: format!("project a recovered staged member: {error}"),
        })
}

/// Builds the failure describing one poisoned staged-lifecycle owner.
///
/// A poisoned lock means a previous caller panicked while holding staged
/// ownership, so the index or registry may name members that no longer match
/// the volume. Refusing is the conservative outcome: the WAL behind those
/// members is still authoritative.
fn poisoned(owner: &'static str) -> ScribeError {
    ScribeError::Internal {
        detail: format!("{owner} is poisoned and cannot be trusted"),
    }
}

#[cfg(test)]
mod pg_tests;
#[cfg(test)]
mod tests;
