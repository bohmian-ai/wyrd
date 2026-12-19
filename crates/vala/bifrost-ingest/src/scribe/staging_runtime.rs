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
    DirectMember, RecoveredKey, ScribeHotStage, StagedLsnRange, StagedMember, StagedMemberFacts,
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
        Ok(self.lock_assembly()?.backlog_of(table_name))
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
        let staged = self.stager.encode_runs(request)?;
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
        let published = self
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
            })
            .await?;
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
    /// While a [`StagingHold`] is open no generation publishes directly, so
    /// every one it freezes stages as a member.
    #[must_use]
    pub fn publishes_directly(&self, frozen: &crate::scribe::memtable::FrozenMemtable) -> bool {
        self.staging_holds.load(Ordering::Acquire) == 0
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
        let facts = StagedMemberFacts::new(
            &key,
            member,
            request.origin.wal,
            rows,
            raw_bytes,
            request.ready_at,
        );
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
            })
            .await?;
        Self::record_committed_claim(artifacts);
        #[cfg(any(test, feature = "test-support"))]
        self.record_published_claim(&direct.claim, &published);
        Ok(published)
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
mod tests {
    use std::path::Path;

    use super::*;
    use arrow::array::{RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use wyrd_spec::ids::DataTenantId;

    use crate::catalog::TableRef;
    use crate::namespaces::BifrostNamespace;
    use crate::scribe::assembly::StagedMemberId;
    use crate::scribe::hot_stage::StagedLsnRange;
    use crate::scribe::member_stager::StagedMemberOrigin;
    use crate::scribe::memtable::FrozenMemtable;
    use crate::scribe::persistence::{
        PersistenceFaults, ScribePublicationReconciler, ScribeStageMover,
    };
    use crate::scribe::seal_key::SealKey;
    use crate::stream_identity::{NodeId, WriterEpoch};

    /// Physical schema the fixture member is staged and merged under.
    pub(super) fn runtime_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        )]))
    }

    /// Freezes one bucket of `rows` rows for the fixture tenant and shard.
    ///
    /// # Panics
    ///
    /// Panics when the fixture timestamps cannot form a batch under the runtime
    /// schema.
    pub(super) fn frozen_member(tenant: DataTenantId, rows: i64, shard: u8) -> FrozenMemtable {
        let schema = runtime_schema();
        let record = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(
                TimestampMicrosecondArray::from_iter_values(
                    (0..rows).map(|row| row * 2 + i64::from(shard)),
                )
                .with_timezone("+00:00"),
            )],
        )
        .expect("fixture member batch");
        let arrow_bytes = crate::scribe::memory::retained_arrow_bytes(&record);
        FrozenMemtable {
            seal_id: u64::from(shard),
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "staged_runtime"),
                crate::test_support::day_partition(2026, 7, 14),
            ),
            shard_id: usize::from(shard),
            schema,
            batches: vec![record].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes,
            charge: Arc::default(),
        }
    }

    /// Builds the publisher the runtime owns, over lazy and in-memory owners.
    ///
    /// The fixture never reaches the fenced transaction, so the pool is opened
    /// lazily and never connected: what the test exercises is the lifecycle up
    /// to assembly, which is exactly the part that owns no durable catalog.
    pub(super) fn publisher(
        stage: Arc<ScribeHotStage>,
        wal_root: &Path,
        node: NodeId,
    ) -> ClaimPublisher {
        let operator = std::sync::Arc::new(object_store::memory::InMemory::new());
        ClaimPublisher::new(
            stage,
            ScribeStageMover::new(wal_root, operator),
            ScribePublicationReconciler::new(
                sqlx::PgPool::connect_lazy("postgres://unused/unused")
                    .expect("lazy pool")
                    .into(),
                StreamIdentity::new(node, WriterEpoch::new(1)),
                PersistenceFaults::default(),
            ),
        )
    }

    /// A frozen bucket becomes a durable member, that member becomes a claim
    /// this runtime can merge under the context it was staged with, and taking
    /// the claim removes the member from the ready index so no second claim can
    /// publish the same rows.
    #[tokio::test]
    async fn a_staged_member_becomes_a_claim_the_runtime_assembles() {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        let scratch = root.path().join("objects");
        for path in [&stage_root, &wal_root, &scratch] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xc1a1));
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(stage, &wal_root, node_id),
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls"),
        );

        let tenant = DataTenantId::new_v7();
        let schema = runtime_schema();
        let layout = crate::tables::hourly_test_layout(schema.as_ref());
        let frozen = frozen_member(tenant, 1_024, 1);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let staged = runtime
            .encode_member(
                StageMemberRequest {
                    frozen: &frozen,
                    binding: &binding,
                    layout: &layout,
                    origin: StagedMemberOrigin {
                        node_id,
                        writer_epoch: WriterEpoch::new(1),
                        shard: 1,
                        generation: 7,
                        wal: StagedLsnRange { min: 10, max: 19 },
                    },
                    memory: crate::resources::ScribeResources::for_test(),
                    ready_at: chrono::Utc::now(),
                },
                ClaimContext {
                    schema: Arc::clone(&schema),
                    layout: layout.clone(),
                    sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                    binding: binding.clone(),
                },
            )
            .expect("member stages");
        assert_eq!(staged.member(), StagedMemberId::new(1, 7));
        let key = staged.key().clone();
        runtime
            .register_member(staged)
            .await
            .expect("member becomes durable and ready");

        let claim = runtime
            .take_residue(&key, ClaimCause::PartitionClosed)
            .expect("residue claim")
            .expect("the ready member is claimable");
        assert_eq!(claim.rows(), 1_024);
        assert!(
            runtime
                .take_residue(&key, ClaimCause::PartitionClosed)
                .expect("second residue claim")
                .is_none(),
            "a claimed member must not be claimable a second time"
        );

        let runs = runtime.gather(&claim).await.expect("claim runs");
        let assembled = runtime
            .assemble(
                &claim,
                AssembleRequest {
                    runs: &runs,
                    destination: crate::scribe::parquet_writer::ArtifactDestination::Local(
                        &scratch,
                    ),
                    memory: crate::resources::ScribeResources::for_test(),
                },
            )
            .expect("claim assembles under its staged context");
        assert_eq!(assembled.rows, 1_024);
        assert_eq!(
            assembled.artifacts.iter().count(),
            1,
            "a claim under the target closes as one object"
        );
        assert!(
            claim_object_base(
                &claim,
                runs.wal(),
                &runtime.context_for(&key).expect("context")
            )
            .expect("claim object base")
            .contains(&claim.id().to_string()),
            "objects are named after the claim that produced them"
        );
    }

    /// What restart restores is exactly what the volume proves: a durable
    /// member reappears as ready, its runs still carry the physical schema its
    /// key fingerprints, and a fresh runtime over the same namespace can
    /// therefore rebuild the encoding context without trusting memory that did
    /// not survive.
    #[tokio::test]
    async fn a_staged_member_survives_as_the_facts_restore_rebuilds_from() {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xe3a3));
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls"),
        );

        let tenant = DataTenantId::new_v7();
        let schema = runtime_schema();
        let layout = crate::tables::hourly_test_layout(schema.as_ref());
        let frozen = frozen_member(tenant, 512, 3);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let staged = runtime
            .encode_member(
                StageMemberRequest {
                    frozen: &frozen,
                    binding: &binding,
                    layout: &layout,
                    origin: StagedMemberOrigin {
                        node_id,
                        writer_epoch: WriterEpoch::new(1),
                        shard: 3,
                        generation: 11,
                        wal: StagedLsnRange { min: 30, max: 39 },
                    },
                    memory: crate::resources::ScribeResources::for_test(),
                    ready_at: chrono::Utc::now(),
                },
                ClaimContext {
                    schema: Arc::clone(&schema),
                    layout: layout.clone(),
                    sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                    binding: binding.clone(),
                },
            )
            .expect("member stages");
        let key = staged.key().clone();
        runtime
            .register_member(staged)
            .await
            .expect("member becomes durable and ready");
        drop(runtime);

        let recovered = ScribeHotStage::new(stage_root)
            .recover(&HashSet::new())
            .await
            .expect("the staged namespace validates");
        let members = &recovered.get(&key).expect("the durable key survived").ready;
        assert_eq!(
            members.len(),
            1,
            "one unclaimed member was staged under the key"
        );
        let member = &members[0];
        assert_eq!(member.member(), StagedMemberId::new(3, 11));
        let run = member.run_paths().first().expect("the member names a run");
        let on_disk = crate::scribe::member_stager::preflight_run(run, key.tenant())
            .expect("the run carries its schema");
        assert_eq!(
            crate::parquet::footer::schema_fingerprint(on_disk.schema.as_ref()),
            key.schema_fingerprint(),
            "the schema restore reads back is the schema the key names"
        );
    }

    /// Members that reach neither target nor dwell are invisible to
    /// [`ScribeStagingRuntime::take_claim`] but are exactly what an explicit
    /// flush must settle, so every ready key is reachable as residue and each key stops
    /// being ready once its residue is claimed.
    #[tokio::test]
    async fn drain_reaches_every_ready_key_target_and_dwell_would_hold() {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xd2a2));
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(stage, &wal_root, node_id),
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls"),
        );

        let schema = runtime_schema();
        let layout = crate::tables::hourly_test_layout(schema.as_ref());
        let staged_at = chrono::Utc::now();
        let mut keys = Vec::new();
        for (shard, generation) in [(1_u8, 7_u64), (2, 8)] {
            let tenant = DataTenantId::new_v7();
            let frozen = frozen_member(tenant, 256, shard);
            let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
                .expect("tenant binding");
            let staged = runtime
                .encode_member(
                    StageMemberRequest {
                        frozen: &frozen,
                        binding: &binding,
                        layout: &layout,
                        origin: StagedMemberOrigin {
                            node_id,
                            writer_epoch: WriterEpoch::new(1),
                            shard: shard.into(),
                            generation,
                            wal: StagedLsnRange {
                                min: u64::from(shard) * 10,
                                max: u64::from(shard) * 10 + 9,
                            },
                        },
                        memory: crate::resources::ScribeResources::for_test(),
                        ready_at: staged_at,
                    },
                    ClaimContext {
                        schema: Arc::clone(&schema),
                        layout: layout.clone(),
                        sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                        binding: binding.clone(),
                    },
                )
                .expect("member stages");
            keys.push(staged.key().clone());
            runtime
                .register_member(staged)
                .await
                .expect("member becomes durable and ready");
        }

        assert!(
            runtime
                .take_claim(staged_at)
                .expect("due claim query")
                .is_none(),
            "neither key reached its target or its dwell"
        );
        let ready = runtime.ready_keys().expect("ready keys");
        assert_eq!(ready.len(), 2, "both durable members are still unpublished");
        for key in &keys {
            assert!(ready.contains(key), "every ready key is reachable by drain");
        }

        let mut claimed_rows = 0;
        for key in &ready {
            let claim = runtime
                .take_residue(key, ClaimCause::Drain)
                .expect("residue claim")
                .expect("a ready key yields its residue");
            claimed_rows += claim.rows();
        }
        assert_eq!(claimed_rows, 512, "drain claims every staged row");
        assert!(
            runtime.ready_keys().expect("ready keys").is_empty(),
            "a swept key is no longer ready"
        );
    }

    /// The staged backlog counts ready and claimed members from real ownership.
    ///
    /// A durable member is live once registered; taking a claim moves it into
    /// the claim without shrinking the backlog, and only opens one outstanding
    /// claim. Each value is read from the assembler that owns the members.
    ///
    /// # Panics
    ///
    /// Panics when staging fails or the backlog disagrees with the members and
    /// claims the runtime actually holds.
    #[tokio::test(flavor = "current_thread")]
    async fn staged_backlog_counts_ready_and_claimed_members() {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xd2a3));
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let hot_sources = Arc::new(ScribeHotSourceRegistry::new());
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(stage, &wal_root, node_id),
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls"),
        )
        .with_hot_sources(Arc::clone(&hot_sources));

        let schema = runtime_schema();
        let layout = crate::tables::hourly_test_layout(schema.as_ref());
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_member(tenant, 256, 1);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        hot_sources
            .register_memtable(
                &frozen.seal_key,
                crate::scribe::hot_source::GenerationOrdinal::new(1, 7),
            )
            .expect("the generation registers as memtable-authoritative");
        let staged = runtime
            .encode_member(
                StageMemberRequest {
                    frozen: &frozen,
                    binding: &binding,
                    layout: &layout,
                    origin: StagedMemberOrigin {
                        node_id,
                        writer_epoch: WriterEpoch::new(1),
                        shard: 1,
                        generation: 7,
                        wal: StagedLsnRange { min: 10, max: 19 },
                    },
                    memory: crate::resources::ScribeResources::for_test(),
                    ready_at: chrono::Utc::now(),
                },
                ClaimContext {
                    schema: Arc::clone(&schema),
                    layout: layout.clone(),
                    sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                    binding: binding.clone(),
                },
            )
            .expect("member stages");
        let key = staged.key().clone();
        runtime
            .register_member(staged)
            .await
            .expect("member becomes durable and ready");

        let staged_backlog = runtime.backlog(None).expect("staged backlog");
        assert_eq!(
            staged_backlog.live_members, 1,
            "one durable member is staged and none has been published"
        );
        assert!(staged_backlog.live_bytes > 0);
        assert_eq!(staged_backlog.outstanding_claims, 0);

        let claim = runtime
            .take_residue(&key, ClaimCause::Drain)
            .expect("the ready key releases a residue claim")
            .expect("a residue claim is due");
        let claimed = runtime.backlog(None).expect("claimed backlog");
        assert_eq!(
            claimed.live_members, 1,
            "taking a claim does not publish its member"
        );
        assert_eq!(claimed.live_bytes, staged_backlog.live_bytes);
        assert_eq!(
            claimed.outstanding_claims, 1,
            "the claim is outstanding until it settles"
        );
        assert_eq!(claim.members().len(), 1);
    }

    /// A claim is retryable only while no publisher drives it.
    ///
    /// A take hands its claim out already driven, so a concurrent retry sweep
    /// never sees a claim still in flight. Once that drive ends without
    /// settling, waiters for a claim slot are woken and the identical claim is
    /// offered for retry to exactly one sweep. A full budget meanwhile is
    /// typed backpressure, not an internal failure.
    ///
    /// # Panics
    ///
    /// Panics when staging fails, a driven claim is offered for retry, the
    /// released claim is not offered exactly once, or budget exhaustion is not
    /// reported as [`ClaimTakeError::BudgetExhausted`].
    #[tokio::test]
    async fn a_claim_is_retryable_only_while_no_publisher_drives_it() {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xd21e));
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(stage, &wal_root, node_id),
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 1)
                .expect("assembler controls"),
        );
        let now = chrono::Utc::now();
        let (first, _) =
            stage_durable_members(&runtime, DataTenantId::new_v7(), node_id, 1..=1, now).await;
        let (second, _) =
            stage_durable_members(&runtime, DataTenantId::new_v7(), node_id, 1..=1, now).await;

        let claim = runtime
            .take_residue(&first, ClaimCause::Drain)
            .expect("the ready key releases a residue claim")
            .expect("a residue claim is due");
        assert!(
            runtime.retryable_claims().expect("retry sweep").is_empty(),
            "a claim still in flight is never offered for retry"
        );
        assert!(
            matches!(
                runtime.take_residue(&second, ClaimCause::Drain),
                Err(ClaimTakeError::BudgetExhausted { budget: 1 })
            ),
            "a full claim budget is typed backpressure"
        );

        let id = claim.id();
        let released = runtime.claim_released();
        assert!(!runtime.drives_no_claims());
        drop(claim);
        released.await;
        assert!(runtime.drives_no_claims());
        let retried = runtime.retryable_claims().expect("retry sweep");
        assert_eq!(
            retried.iter().map(|claim| claim.id()).collect::<Vec<_>>(),
            vec![id],
            "the unsettled claim is retried under its original identity"
        );
        assert!(
            runtime
                .retryable_claims()
                .expect("second retry sweep")
                .is_empty(),
            "a retried claim is driven by its one retrier"
        );
    }

    /// Concurrent registration, claim, and settlement leave the published
    /// staged gauges equal to the assembler's final ownership.
    ///
    /// Persistence workers share one runtime, so registrations, claim takes,
    /// and settlements race. Four workers each stage members under fresh
    /// tenants and take and settle whatever claim is due, all reporting into
    /// one recorder. Once every member has been claimed and settled, the four
    /// scraped gauges must equal `backlog()` — zero members, bytes, oldest
    /// time, and claims — rather than whichever detached snapshot published
    /// last.
    ///
    /// # Panics
    ///
    /// Panics when staging, claiming, or settlement fails, or when the gauges
    /// disagree with the runtime's final backlog.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_transitions_publish_the_final_backlog() {
        const WORKERS: usize = 4;
        const ROUNDS: usize = 8;
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xc0c0));
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(stage, &wal_root, node_id),
            StagingAssemblerConfig::new(
                512 * 1024 * 1024,
                std::time::Duration::from_mins(5),
                WORKERS,
            )
            .expect("assembler controls"),
        );
        let ready_at = chrono::Utc::now() - chrono::Duration::minutes(10);
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        let handle = tokio::runtime::Handle::current();
        let settle_due = |runtime: &ScribeStagingRuntime| -> usize {
            let mut settled = 0;
            while let Some(claim) = runtime
                .take_claim(chrono::Utc::now())
                .expect("a due claim is taken")
            {
                settled += claim.members().len();
                runtime.settle(claim.id()).expect("the claim settles");
            }
            settled
        };

        let settled = std::thread::scope(|scope| {
            let workers = (0..WORKERS)
                .map(|_| {
                    scope.spawn(|| {
                        let _metrics = metrics::set_default_local_recorder(&recorder);
                        let mut settled = 0;
                        for _ in 0..ROUNDS {
                            handle.block_on(stage_durable_members(
                                &runtime,
                                DataTenantId::new_v7(),
                                node_id,
                                1..=1,
                                ready_at,
                            ));
                            settled += settle_due(&runtime);
                        }
                        settled
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worker completes"))
                .sum::<usize>()
        });
        let _metrics = metrics::set_default_local_recorder(&recorder);
        let settled = settled + settle_due(&runtime);
        assert_eq!(settled, WORKERS * ROUNDS, "every staged member settled");

        let backlog = runtime.backlog(None).expect("final backlog");
        assert_eq!(backlog, StagingBacklog::default());
        let gauges = recorder.snapshot().gauges;
        for family in [
            "bifrost_scribe_staging_live_members",
            "bifrost_scribe_staging_live_bytes",
            "bifrost_scribe_staging_oldest_member_timestamp_seconds",
            "bifrost_scribe_staging_outstanding_claims",
        ] {
            assert_eq!(
                gauges.get(family).copied(),
                Some(0.0),
                "{family} ends at the runtime's final backlog"
            );
        }
    }

    /// Stages one member per shard of one partition through `runtime` and
    /// drives each to durable, ready state at `ready_at`, returning the shared
    /// assembly key and the staged member ids in shard order.
    ///
    /// Recovery owners need a claim whose members can be moved into different
    /// terminal states independently, so the fixture stages real members rather
    /// than synthesising stage entries.
    ///
    /// # Panics
    ///
    /// Panics when a member fails to resolve its binding, encode, or register,
    /// or when the members do not share one assembly key.
    pub(super) async fn stage_durable_members(
        runtime: &ScribeStagingRuntime,
        tenant: DataTenantId,
        node_id: NodeId,
        shards: std::ops::RangeInclusive<u8>,
        ready_at: DateTime<Utc>,
    ) -> (ScribeAssemblyKey, Vec<StagedMemberId>) {
        let schema = &runtime_schema();
        let layout = &crate::tables::hourly_test_layout(schema.as_ref());
        let mut key = None;
        let mut member_ids = Vec::new();
        for shard in shards {
            let frozen = frozen_member(tenant, 64, shard);
            let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
                .expect("tenant binding");
            let staged = runtime
                .encode_member(
                    StageMemberRequest {
                        frozen: &frozen,
                        binding: &binding,
                        layout,
                        origin: StagedMemberOrigin {
                            node_id,
                            writer_epoch: WriterEpoch::new(1),
                            shard: u16::from(shard),
                            generation: u64::from(shard),
                            wal: StagedLsnRange {
                                min: u64::from(shard) * 10,
                                max: u64::from(shard) * 10 + 9,
                            },
                        },
                        memory: crate::resources::ScribeResources::for_test(),
                        ready_at,
                    },
                    ClaimContext {
                        schema: Arc::clone(schema),
                        layout: layout.clone(),
                        sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                        binding: binding.clone(),
                    },
                )
                .expect("member stages");
            key.get_or_insert_with(|| staged.key().clone());
            member_ids.push(staged.member());
            runtime
                .register_member(staged)
                .await
                .expect("member becomes durable and ready");
        }
        (key.expect("one assembly key"), member_ids)
    }

    /// Asserts recovery left no hot-source authority behind for any member of
    /// the restored claim.
    ///
    /// A surviving authority would let a reader serve rows from a member the
    /// claim already retired, so every generation ordinal must resolve to
    /// `None` once restore completes.
    ///
    /// # Panics
    ///
    /// Panics when an authority lookup fails or still names a live authority.
    fn assert_no_restored_authority_survives(
        hot_sources: &ScribeHotSourceRegistry,
        key: &ScribeAssemblyKey,
        member_ids: &[StagedMemberId],
    ) {
        let seal_key = key.seal_key();
        for member in member_ids {
            assert_eq!(
                hot_sources
                    .authority(
                        &seal_key,
                        crate::scribe::hot_source::GenerationOrdinal::new(
                            member.shard(),
                            member.generation(),
                        ),
                    )
                    .expect("authority lookup"),
                None
            );
        }
    }

    /// Records `member_ids` as one committed claim, the durable state a crash
    /// after the fenced commit and before any removal leaves.
    ///
    /// # Panics
    ///
    /// Panics when the stage refuses the formation or the commit.
    pub(super) async fn commit_claim(
        stage: &ScribeHotStage,
        key: &ScribeAssemblyKey,
        claim: StagingClaimId,
        member_ids: &[StagedMemberId],
    ) {
        stage
            .form_claim(key, claim, member_ids, None)
            .await
            .expect("the claim forms");
        stage
            .commit_claim(
                key,
                claim,
                member_ids,
                None,
                crate::scribe::hot_stage::ClaimCommit {
                    file_list_commit_key: "node:10:49".to_owned(),
                    published_object_identities: vec![format!("objects/{claim}/hot-0.parquet")],
                },
            )
            .await
            .expect("the commit records");
    }

    /// Crashes a committed four-member claim inside its removal, then proves
    /// restart retires it.
    ///
    /// The claim record names the commit, and the first `retired` members are
    /// already removed. With `half_removed`, the next two survivors are left
    /// the way a crash inside one member's removal leaves it: one has lost a
    /// run, the other every run. Restart must retire every survivor without
    /// republishing, and leave no claim to resume, no member directory, no
    /// claim record, and no authority.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot stage or drive the claim, or when
    /// recovery republishes, leaves a resumable claim, leaves a member
    /// directory or claim record, or leaves a restored authority alive.
    async fn recovers_claim_interrupted_inside_its_removal(retired: usize, half_removed: bool) {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xba7));
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let config = || {
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls")
        };
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            config(),
        );
        let tenant = DataTenantId::new_v7();
        let (key, member_ids) =
            stage_durable_members(&runtime, tenant, node_id, 1..=4, chrono::Utc::now()).await;
        let claim = runtime
            .take_residue(&key, ClaimCause::Drain)
            .expect("residue claim")
            .expect("four members form one claim");
        commit_claim(&stage, &key, claim.id(), &member_ids).await;
        for member in &member_ids[..retired] {
            std::fs::remove_dir_all(stage.member_directory(&key, *member))
                .expect("members removed before the crash");
        }
        if half_removed {
            half_remove(&stage.member_directory(&key, member_ids[retired]), false);
            half_remove(&stage.member_directory(&key, member_ids[retired + 1]), true);
        }
        let claim_id = claim.id();
        drop(claim);
        drop(runtime);

        let hot_sources = Arc::new(ScribeHotSourceRegistry::new());
        let recovered = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            config(),
        )
        .with_hot_sources(Arc::clone(&hot_sources));
        let pool: OperatorPool = sqlx::PgPool::connect_lazy("postgres://unused/unused")
            .expect("lazy pool")
            .into();
        assert_eq!(
            recovered
                .restore(&pool, &HashSet::new())
                .await
                .expect("claim recovers"),
            0,
            "a committed claim is retired, never republished"
        );
        assert!(
            recovered
                .resumable_claims()
                .expect("claim index")
                .is_empty()
        );
        assert!(
            stage
                .claim_record(&key, claim_id)
                .await
                .expect("the claim record reads")
                .is_none(),
            "the retired claim's record is removed"
        );
        assert_claim_fully_retired(&stage, &hot_sources, &key, &member_ids).await;
    }

    /// Asserts a restarted stage kept nothing of a retired claim: no staged
    /// member, no member directory, and no hot-source authority.
    ///
    /// # Panics
    ///
    /// Panics when the stage cannot be rescanned, a member survives the
    /// rescan or left its directory behind, or an authority is still live.
    async fn assert_claim_fully_retired(
        stage: &ScribeHotStage,
        hot_sources: &ScribeHotSourceRegistry,
        key: &ScribeAssemblyKey,
        member_ids: &[StagedMemberId],
    ) {
        assert!(
            stage
                .recover(&HashSet::new())
                .await
                .expect("stage rescans")
                .is_empty()
        );
        for member in member_ids {
            assert!(
                !stage.member_directory(key, *member).exists(),
                "member {member:?} left its directory behind"
            );
        }
        assert_no_restored_authority_survives(hot_sources, key, member_ids);
    }

    /// Removes runs from one member directory the way a crash inside its
    /// removal can leave it: every run when `all`, otherwise only the first.
    ///
    /// # Panics
    ///
    /// Panics when the directory cannot be listed or a run cannot be removed.
    fn half_remove(directory: &Path, all: bool) {
        let mut runs: Vec<_> = std::fs::read_dir(directory)
            .expect("member directory lists")
            .map(|entry| entry.expect("member directory entry").path())
            .collect();
        runs.sort();
        let removed = if all { runs.len() } else { 1 };
        for run in &runs[..removed] {
            std::fs::remove_file(run).expect("crash removes the run");
        }
    }

    /// A claim that crashed after recording its commit, before any member was
    /// removed, retires on restart.
    ///
    /// # Panics
    ///
    /// Panics when recovery leaves the claim, its bytes, or its authority.
    #[tokio::test]
    async fn a_claim_crashed_after_its_cleanup_step_retires_on_restart() {
        recovers_claim_interrupted_inside_its_removal(0, false).await;
    }

    /// A claim that crashed partway through its batched removal retires its
    /// surviving members on restart.
    ///
    /// # Panics
    ///
    /// Panics when recovery leaves the claim, its bytes, or its authority.
    #[tokio::test]
    async fn a_claim_crashed_inside_its_batched_removal_retires_on_restart() {
        recovers_claim_interrupted_inside_its_removal(2, false).await;
    }

    /// A claim that crashed inside one member's removal — a member left with
    /// some of its runs, another with none — retires every survivor on restart
    /// instead of refusing to start.
    ///
    /// # Panics
    ///
    /// Panics when recovery refuses a half-removed member or leaves the
    /// claim, its bytes, a member directory, or its authority.
    #[tokio::test]
    async fn a_claim_crashed_inside_one_member_removal_retires_on_restart() {
        recovers_claim_interrupted_inside_its_removal(1, true).await;
    }

    /// A live claim refused inside its removal is finished by its next driver,
    /// without a restart and without republishing.
    ///
    /// Four members are staged under a pod authority registry. Retried with no
    /// claim record, and again with a record that names no commit, the claim
    /// is not finished: nothing proves a commit, so it must publish again. The
    /// record then names the commit with every authority on the published
    /// object, and the removal is interrupted the way a refused attempt leaves
    /// it: one member removed and released, one with no runs left but still
    /// registered, one missing a run, one left whole. The retried claim must finish —
    /// every survivor retired, every authority released, its slot back in the
    /// budget — through the lazy, never-connected pool, which proves nothing
    /// was committed again.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot stage or drive the claim, when the
    /// pre-commit claim is finished, or when the committed claim is not
    /// finished, keeps its slot, or leaves a member, directory, or authority.
    #[tokio::test]
    async fn a_live_claim_refused_inside_its_removal_finishes_without_republication() {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xf1e));
        let tenant = DataTenantId::new_v7();
        let seal_key = frozen_member(tenant, 1, 1).seal_key;
        let hot_sources = Arc::new(ScribeHotSourceRegistry::new());
        for shard in 1..=4_u8 {
            hot_sources
                .register_memtable(
                    &seal_key,
                    crate::scribe::hot_source::GenerationOrdinal::new(
                        u16::from(shard),
                        u64::from(shard),
                    ),
                )
                .expect("memtable generation registers");
        }
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 1)
                .expect("assembler controls"),
        )
        .with_hot_sources(Arc::clone(&hot_sources));
        let (key, member_ids) =
            stage_durable_members(&runtime, tenant, node_id, 1..=4, chrono::Utc::now()).await;
        drop(
            runtime
                .take_residue(&key, ClaimCause::Drain)
                .expect("residue claim")
                .expect("four members form one claim"),
        );
        let mut retried = runtime.retryable_claims().expect("retry sweep");
        let claim = retried.pop().expect("the refused claim is retried");
        assert!(
            !runtime
                .finish_committed(&claim)
                .await
                .expect("pre-commit claim reads"),
            "a claim with no record publishes again"
        );
        stage
            .form_claim(&key, claim.id(), &member_ids, None)
            .await
            .expect("the claim forms");
        assert!(
            !runtime
                .finish_committed(&claim)
                .await
                .expect("formed claim reads"),
            "a claim whose record names no commit publishes again"
        );

        interrupt_committed_removal(&stage, &hot_sources, &key, &member_ids, &claim.id()).await;
        assert!(
            runtime
                .finish_committed(&claim)
                .await
                .expect("the committed claim finishes"),
            "a claim whose record names the commit is finished, not republished"
        );
        drop(claim);
        assert!(runtime.resumable_claims().expect("claim index").is_empty());
        assert_eq!(
            runtime.backlog(None).expect("backlog").outstanding_claims,
            0,
            "the finished claim returns its slot to the budget"
        );
        assert_claim_fully_retired(&stage, &hot_sources, &key, &member_ids).await;
    }

    /// Leaves a claim the way a publication refused inside its removal does.
    ///
    /// The claim record names the commit and every member's authority is on
    /// the committed object, exactly as publication orders it. Then only part
    /// of the removal happens: the first member is removed and released, the
    /// second loses every run but keeps its authority, the third loses one
    /// run, and the fourth is untouched.
    ///
    /// # Panics
    ///
    /// Panics when the stage refuses the commit or removal, or the registry
    /// refuses an advance or release.
    async fn interrupt_committed_removal(
        stage: &ScribeHotStage,
        hot_sources: &ScribeHotSourceRegistry,
        key: &ScribeAssemblyKey,
        member_ids: &[StagedMemberId],
        claim: &StagingClaimId,
    ) {
        let seal_key = key.seal_key();
        let ordinal = |member: &StagedMemberId| {
            crate::scribe::hot_source::GenerationOrdinal::new(member.shard(), member.generation())
        };
        stage
            .commit_claim(
                key,
                *claim,
                member_ids,
                None,
                crate::scribe::hot_stage::ClaimCommit {
                    file_list_commit_key: "node:10:49".to_owned(),
                    published_object_identities: vec![format!("objects/{claim}/hot-0.parquet")],
                },
            )
            .await
            .expect("the commit records");
        for member in member_ids {
            hot_sources
                .advance(
                    &seal_key,
                    ordinal(member),
                    crate::scribe::hot_source::HotAuthority::Published {
                        object_keys: vec![format!("objects/{claim}/hot-0.parquet")],
                    },
                )
                .expect("authority moves to the committed object");
        }
        std::fs::remove_dir_all(stage.member_directory(key, member_ids[0]))
            .expect("the refused attempt removed one member");
        hot_sources
            .release(&seal_key, ordinal(&member_ids[0]))
            .expect("and released its authority");
        half_remove(&stage.member_directory(key, member_ids[1]), true);
        half_remove(&stage.member_directory(key, member_ids[2]), false);
    }

    /// Freezes one generation of `batches` for `tenant` under their shared schema.
    fn frozen_generation(tenant: DataTenantId, batches: Vec<RecordBatch>) -> FrozenMemtable {
        let schema = batches[0].schema();
        let arrow_bytes = batches
            .iter()
            .map(crate::scribe::memory::retained_arrow_bytes)
            .sum();
        FrozenMemtable {
            seal_id: 1,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "staged_runtime"),
                crate::test_support::day_partition(2026, 7, 14),
            ),
            shard_id: 1,
            schema,
            batches: batches.into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes,
            charge: Arc::default(),
        }
    }

    /// Encodes `frozen` as a direct claim with the target set to its raw size.
    ///
    /// Returns the scratch the sealed objects live in and the objects.
    fn encode_direct_at_raw_size(
        frozen: &FrozenMemtable,
        memory: &crate::resources::ScribeResources,
        variant_layouts: &Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    ) -> (tempfile::TempDir, BoundedParquetArtifactSet) {
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        let scratch = root.path().join("objects");
        for path in [&stage_root, &wal_root, &scratch] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xd1ec));
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let target = u64::try_from(frozen.arrow_bytes).expect("raw size fits u64");
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(stage, &wal_root, node_id),
            StagingAssemblerConfig::new(target, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls"),
        )
        .with_variant_layouts(Arc::clone(variant_layouts));
        {
            let _held = runtime.hold_staging();
            assert!(
                !runtime.publishes_directly(frozen),
                "a staging hold stages every frozen generation, whatever its size"
            );
        }
        assert!(runtime.publishes_directly(frozen));
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let binding =
            TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
                .expect("tenant binding");
        let direct = runtime
            .direct_claim(
                &StageMemberRequest {
                    frozen,
                    binding: &binding,
                    layout: &layout,
                    origin: StagedMemberOrigin {
                        node_id,
                        writer_epoch: WriterEpoch::new(1),
                        shard: 1,
                        generation: 7,
                        wal: StagedLsnRange { min: 10, max: 19 },
                    },
                    memory: memory.clone(),
                    ready_at: chrono::Utc::now(),
                },
                ClaimContext {
                    schema: Arc::clone(&frozen.schema),
                    layout: layout.clone(),
                    sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                    binding: binding.clone(),
                },
            )
            .expect("direct claim");
        let artifacts = runtime
            .encode_direct(
                &direct,
                frozen,
                crate::scribe::parquet_writer::ArtifactDestination::Local(&scratch),
                memory.clone(),
            )
            .expect("direct claim encodes");
        (root, artifacts)
    }

    /// Reads every row of one sealed object in file order.
    fn read_object(path: &Path) -> RecordBatch {
        let batches = crate::vortex::SealedRun::open_recovered(path)
            .expect("sealed object")
            .into_batches(None, 8192)
            .expect("object reader")
            .collect::<Result<Vec<_>, _>>()
            .expect("object rows");
        arrow::compute::concat_batches(&batches[0].schema(), &batches).expect("object batch")
    }

    /// A target-size key whose rows span two candidates publishes one object in sort order.
    ///
    /// The two stored batches hold 65,536 even and 65,536 odd event times, so
    /// the key's sort order interleaves them and neither batch is a sorted
    /// slice of the object.
    #[tokio::test]
    async fn a_direct_claim_publishes_one_globally_sorted_object() {
        let schema = runtime_schema();
        let batch = |parity: i64| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(
                    TimestampMicrosecondArray::from_iter_values(
                        (0..65_536_i64).map(|row| row * 2 + parity),
                    )
                    .with_timezone("+00:00"),
                )],
            )
            .expect("fixture batch")
        };
        let frozen = frozen_generation(DataTenantId::new_v7(), vec![batch(1), batch(0)]);

        let (_root, artifacts) = encode_direct_at_raw_size(
            &frozen,
            &crate::resources::ScribeResources::for_test(),
            &Arc::default(),
        );

        assert_eq!(
            artifacts.len(),
            1,
            "a direct claim publishes exactly one object"
        );
        let object = read_object(artifacts[0].local_file().expect("local artifact"));
        let times = object
            .column(0)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("event times");
        assert_eq!(
            times.values().to_vec(),
            (0..131_072_i64).collect::<Vec<_>>(),
            "the object holds every row in physical sort order"
        );
    }

    /// A cold target-size key with a consistent Variant shape publishes a shredded object.
    ///
    /// No layout is cached for the table, so the generation is canonical; the
    /// object's layout comes from the claim's own sample, and the process
    /// learns it for later generations.
    #[tokio::test]
    async fn a_direct_claim_shreds_its_object_with_a_sampled_layout() {
        let json: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from_iter_values(
            (0..2_000).map(|row| format!(r#"{{"status":{row},"route":"api"}}"#)),
        ));
        let variant: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&json)
            .expect("valid JSON")
            .into();
        let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage casts to the stored shape");
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                    false,
                ),
                wyrd_types::variant::variant_field("v", true),
            ])),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values(0..2_000).with_timezone("+00:00"),
                ),
                variant,
            ],
        )
        .expect("variant batch");
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_generation(tenant, vec![batch]);
        let memory = crate::resources::ScribeResources::for_test();

        let variant_layouts = Arc::default();
        let (_root, artifacts) = encode_direct_at_raw_size(&frozen, &memory, &variant_layouts);

        assert_eq!(artifacts.len(), 1);
        let object = crate::vortex::SealedRun::open_recovered(
            artifacts[0].local_file().expect("local artifact"),
        )
        .expect("sealed object");
        let shredded = object
            .footer()
            .compressed_field_sizes()
            .expect("the footer attributes field sizes")
            .iter()
            .any(|(path, _)| {
                matches!(
                    crate::vortex::evidence::field_names(path).as_slice(),
                    ["v", _, "typed_value"]
                )
            });
        assert!(
            shredded,
            "the final object is shredded with the claim's sampled layout"
        );
        assert!(
            variant_layouts
                .physical_for_test(tenant, &frozen.seal_key.table)
                .is_some(),
            "the learned layout is installed for later generations"
        );
    }
}

/// Postgres-backed recovery proofs for the staged backlog gauges.
#[cfg(test)]
mod pg_tests {
    use std::path::Path;

    use super::tests::{commit_claim, publisher, runtime_schema, stage_durable_members};
    use super::*;
    use crate::stream_identity::NodeId;
    use num_traits::ToPrimitive as _;

    /// Registers the control row recovery re-resolves the fixture recipe from.
    async fn register_control_row(database: &wyrd_dev_fixtures::pg::PgFixture) {
        let table = crate::catalog::TableRef::new(
            crate::namespaces::BifrostNamespace::Bifrost,
            "staged_runtime",
        );
        let fqn = table.fqn();
        let schema = runtime_schema();
        let mut conn = database
            .vala_postgres()
            .tenant_conn(database.data_tenant_id())
            .await
            .expect("fixture tenant connection");
        vala_sql::queries::olap_catalog::upsert_table(
            &mut conn,
            uuid::Uuid::now_v7().as_bytes(),
            &fqn,
            &[0_u8; 32],
            &serde_json::to_value(crate::tables::hourly_test_layout(schema.as_ref()).to_wire())
                .expect("fixture layout encodes"),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("register the fixture control row");
        conn.commit().await.expect("commit the fixture control row");
    }

    /// Recovers `stage` and returns its durable members' count and encoded
    /// bytes, ready and claimed alike.
    ///
    /// # Panics
    ///
    /// Panics when the stage does not recover.
    async fn durable_member_totals(stage: &ScribeHotStage) -> (usize, u64) {
        let durable = stage
            .recover(&HashSet::new())
            .await
            .expect("durable members");
        let durable = durable
            .values()
            .flat_map(|recovered| {
                recovered
                    .ready
                    .iter()
                    .chain(recovered.claims.iter().flat_map(|claim| &claim.members))
            })
            .collect::<Vec<_>>();
        let bytes = durable
            .iter()
            .map(|member| member.encoded_bytes())
            .sum::<u64>();
        (durable.len(), bytes)
    }

    /// Restoration publishes the recovered staged backlog before Scribe serves.
    ///
    /// Two members are claimed durably and two more stay ready. A replacement
    /// runtime over the retained namespace restores them under a fresh,
    /// isolated recorder: the staged gauges are absent before the actual
    /// asynchronous restore and afterwards equal the durable members' count,
    /// encoded bytes, oldest persisted ready time, and outstanding claim.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot stage, claim, or restore, or when the
    /// published gauges disagree with the durable members.
    #[tokio::test(flavor = "current_thread")]
    async fn restored_stage_republishes_backlog() {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        register_control_row(&database).await;
        let tenant = database.data_tenant_id();
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0xb4c7));
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let config =
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls");
        let oldest = DateTime::from_timestamp(1_780_000_000, 0).expect("fixture ready time");
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            config,
        );
        let (key, _) = stage_durable_members(&runtime, tenant, node_id, 1..=2, oldest).await;
        let claim = runtime
            .take_residue(&key, ClaimCause::Drain)
            .expect("residue claim")
            .expect("two ready members form one claim");
        runtime
            .gather(&claim)
            .await
            .expect("the claim's membership becomes durable");
        stage_durable_members(
            &runtime,
            tenant,
            node_id,
            3..=4,
            oldest + chrono::Duration::seconds(60),
        )
        .await;
        drop(runtime);

        let (durable_members, durable_bytes) = durable_member_totals(&stage).await;
        assert_eq!(durable_members, 4);

        let replacement = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            config,
        );
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        let _metrics = metrics::set_default_local_recorder(&recorder);
        let staged_families = [
            "bifrost_scribe_staging_live_members",
            "bifrost_scribe_staging_live_bytes",
            "bifrost_scribe_staging_oldest_member_timestamp_seconds",
            "bifrost_scribe_staging_outstanding_claims",
        ];
        let before = recorder.snapshot();
        assert!(
            staged_families
                .iter()
                .all(|family| !before.gauges.contains_key(*family)),
            "no staged gauge exists before restoration"
        );

        let restored = replacement
            .restore(database.operator_pool(), &HashSet::new())
            .await
            .expect("staged namespace restores");
        assert_eq!(restored, durable_members);

        let after = recorder.snapshot();
        let gauge = |family: &str| after.gauges.get(family).copied();
        assert_eq!(
            gauge("bifrost_scribe_staging_live_members"),
            durable_members.to_f64()
        );
        assert_eq!(
            gauge("bifrost_scribe_staging_live_bytes"),
            durable_bytes.to_f64()
        );
        assert_eq!(
            gauge("bifrost_scribe_staging_oldest_member_timestamp_seconds"),
            oldest.timestamp().to_f64()
        );
        assert_eq!(
            gauge("bifrost_scribe_staging_outstanding_claims"),
            Some(1.0)
        );
    }

    /// Builds a publisher whose fenced transaction runs against `pool`.
    ///
    /// # Panics
    ///
    /// Panics when the in-memory object-store operator cannot be built.
    fn fenced_publisher(
        stage: Arc<ScribeHotStage>,
        wal_root: &Path,
        node: NodeId,
        pool: OperatorPool,
    ) -> ClaimPublisher {
        let operator = std::sync::Arc::new(object_store::memory::InMemory::new());
        ClaimPublisher::new(
            stage,
            crate::scribe::persistence::ScribeStageMover::new(wal_root, operator),
            crate::scribe::persistence::ScribePublicationReconciler::new(
                pool,
                StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1)),
                crate::scribe::persistence::PersistenceFaults::default(),
            ),
        )
    }

    /// Gathers, merges, and publishes one claim the way persistence does.
    ///
    /// # Errors
    ///
    /// Returns the first gather, merge, or publication refusal.
    ///
    /// # Panics
    ///
    /// Panics outside a multi-threaded Tokio runtime: the merge streams its
    /// objects from a blocking section, as the persistence lane does.
    async fn publish_claim_once(
        runtime: &ScribeStagingRuntime,
        claim: &StagingClaim,
        node: NodeId,
    ) -> Result<PublishedClaim, ScribeError> {
        let runs = runtime.gather(claim).await?;
        let remote = runtime.remote_objects();
        let assembled = tokio::task::block_in_place(|| {
            runtime.assemble(
                claim,
                AssembleRequest {
                    runs: &runs,
                    destination: crate::scribe::parquet_writer::ArtifactDestination::Remote(
                        &remote,
                    ),
                    memory: crate::resources::ScribeResources::for_test(),
                },
            )
        })?;
        runtime
            .publish(
                claim,
                &runs,
                &assembled,
                StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1)),
            )
            .await
    }

    /// A claim whose record was formed and whose commit never landed
    /// publishes once a restarted runtime resumes it.
    ///
    /// The first runtime's node holds no publication fence, so its fenced
    /// transaction is refused after the claim record was formed — the state a
    /// crash between formation and the commit leaves. A restarted runtime
    /// over the same namespace, now fenced, restores the claim under its
    /// original identity and must carry it through the commit.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot stage or claim, when the unfenced attempt
    /// commits, or when the resumed claim does not publish and retire.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_claim_stranded_in_publishing_publishes_after_restart() {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        register_control_row(&database).await;
        let tenant = database.data_tenant_id();
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::generate();
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let config =
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls");
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            fenced_publisher(
                Arc::clone(&stage),
                &wal_root,
                node_id,
                database.operator_pool().clone(),
            ),
            config,
        );
        let (key, member_ids) =
            stage_durable_members(&runtime, tenant, node_id, 1..=2, chrono::Utc::now()).await;
        let claim = runtime
            .take_residue(&key, ClaimCause::Drain)
            .expect("residue claim")
            .expect("two ready members form one claim");
        publish_claim_once(&runtime, &claim, node_id)
            .await
            .expect_err("an unfenced node cannot commit the claim");
        assert!(
            stage
                .claim_record(&key, claim.id())
                .await
                .expect("the claim record reads")
                .is_some_and(|record| record.commit().is_none()),
            "the refused claim stays formed without a commit"
        );
        assert_eq!(member_ids.len(), 2);
        drop(runtime);

        let superuser = database.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO vala.cluster_nodes (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at) VALUES ($1,$2,'scribe','127.0.0.1:1',$3,now(),now())",
        )
        .bind(wyrd_spec::DataTenantId::SYSTEM_OWNER.as_uuid())
        .bind(node_id.as_uuid())
        .bind(1_i64)
        .execute(&superuser)
        .await
        .expect("register the restarted node's publication fence");
        let restarted = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            fenced_publisher(
                Arc::clone(&stage),
                &wal_root,
                node_id,
                database.operator_pool().clone(),
            ),
            config,
        );
        restarted
            .restore(database.operator_pool(), &HashSet::new())
            .await
            .expect("the stranded claim restores");
        let resumed = restarted
            .resumable_claims()
            .expect("claim index")
            .pop()
            .expect("the stranded claim is outstanding");
        assert_eq!(resumed.id(), claim.id(), "the claim resumes as itself");
        publish_claim_once(&restarted, &resumed, node_id)
            .await
            .expect("the resumed claim publishes");
        assert!(
            stage
                .recover(&HashSet::new())
                .await
                .expect("stage rescans")
                .is_empty()
        );
        assert!(
            restarted
                .resumable_claims()
                .expect("claim index")
                .is_empty()
        );
    }

    /// A key that holds a finished claim's leftovers beside a live member
    /// restores, and only the live member comes back.
    ///
    /// The finished claim crashed after its record named the commit, so
    /// restore retires those members before it rebuilds the key. A live member
    /// staged afterwards under the same key must still restore: its encoding
    /// context has to come from runs restore keeps, never from runs it has
    /// just removed. The leftovers outnumber the live member four to one, so
    /// the namespace scan usually lists a retired member first.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot stage or drive the claim, when restore
    /// refuses the key, or when anything but the live member survives it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_key_with_finished_claim_leftovers_and_a_live_member_restores() {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        register_control_row(&database).await;
        let tenant = database.data_tenant_id();
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::new(uuid::Uuid::from_u128(0x1ef7));
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let config =
            StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
                .expect("assembler controls");
        let runtime = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            config,
        );
        let (key, finished) =
            stage_durable_members(&runtime, tenant, node_id, 1..=4, chrono::Utc::now()).await;
        let claim = runtime
            .take_residue(&key, ClaimCause::Drain)
            .expect("residue claim")
            .expect("four members form one claim");
        commit_claim(&stage, &key, claim.id(), &finished).await;
        let (live_key, live) =
            stage_durable_members(&runtime, tenant, node_id, 5..=5, chrono::Utc::now()).await;
        assert_eq!(
            live_key, key,
            "the live member shares the finished claim's key"
        );
        drop(claim);
        drop(runtime);

        let restarted = ScribeStagingRuntime::new(
            Arc::clone(&stage),
            publisher(Arc::clone(&stage), &wal_root, node_id),
            config,
        );
        let restored = restarted
            .restore(database.operator_pool(), &HashSet::new())
            .await
            .expect("a key with finished-claim leftovers beside a live member restores");
        assert_eq!(restored, 1, "only the live member is restored");
        let survivors = stage.recover(&HashSet::new()).await.expect("stage rescans");
        let kept: Vec<_> = survivors
            .get(&key)
            .expect("the live member's key survives")
            .ready
            .iter()
            .map(StagedMember::member)
            .collect();
        assert_eq!(kept, live, "the finished claim's members are retired");
        assert_eq!(restarted.ready_keys().expect("ready index"), vec![key]);
    }
}
