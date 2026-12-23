//! Claim publication — making one assembled claim's objects authoritative.
//!
//! Assembly produces sealed local objects; this module is what turns them into
//! the rows Oracle reads. The order is the only order that keeps both durable
//! boundaries: the objects are staged and uploaded first, then the fenced
//! `file_list` transaction commits, and only after that commit do the
//! contributing members stop being the live-tail authority for their rows.
//!
//! Nothing here decides *which* members publish. The assembler chose them and
//! [`ClaimAssembler`](crate::scribe::claim_assembly::ClaimAssembler) merged
//! them; this owner carries that decision across the durable boundary and
//! reports what committed so its caller can settle the claim and retire the
//! members' staged bytes.

use crate::scribe::hot_stage::HotStageError;
use std::sync::{Arc, RwLock};

use crate::catalog::TenantTableBinding;
use crate::contracts::ScribeError;
use crate::parquet::object_uploader::VerifiedParquetObject;
use crate::scribe::assembly::{ScribeAssemblyKey, StagedMemberId, StagingClaim};
use crate::scribe::file_list_writer::{self, FileListCommitKey};
use crate::scribe::hot_stage::{
    ClaimCommit, DirectMember, PendingDirectUsage, ScribeHotStage, StagedLsnRange,
};
use crate::scribe::parquet_writer::BoundedParquetArtifactSet;
use crate::scribe::persistence::{
    ScribePublicationOutcome, ScribePublicationReconciler, ScribeStageMover,
};
use crate::stream_identity::StreamIdentity;

/// Borrowed inputs for publishing one assembled claim.
pub struct PublishClaimRequest<'a> {
    /// The claim whose members produced the objects.
    pub claim: &'a StagingClaim,
    /// Union of the members' WAL ranges, which the objects make retirable.
    pub wal: StagedLsnRange,
    /// Sealed objects the claim produced, in publication order.
    pub artifacts: &'a BoundedParquetArtifactSet,
    /// The member a direct claim publishes from the memtable, which has no
    /// run to retire and whose authority the memtable releases once its Arrow
    /// copy is retired.
    pub direct: Option<&'a DirectMember>,
    /// Tenant-qualified physical binding the rows are published under.
    pub binding: &'a TenantTableBinding,
    /// Iceberg sort-order id the claim's table version writes under.
    pub sort_order_id: i32,
    /// Deterministic object prefix the claim's objects were sealed under.
    pub object_base: &'a str,
    /// Fenced writer identity of the pod authorizing the transaction.
    ///
    /// This is the publishing pod, which is not always the pod that produced
    /// the rows: a replacement pod publishes members it replayed under an
    /// earlier epoch.
    pub actor_stream: StreamIdentity,
    /// Combined metered ingress across the claim's members, if any were metered.
    pub usage: Option<&'a crate::usage::UsageSummary>,
}

/// What one committed claim publication left behind.
#[derive(Debug, Clone)]
pub struct PublishedClaim {
    /// Commit key of the fenced `file_list` transaction.
    pub commit_key: FileListCommitKey,
    /// Object identities published, in artifact-ordinal order.
    pub object_identities: Vec<String>,
    /// Staged bytes the retired members released back to the staging volume.
    pub released_bytes: u64,
    /// Why the commit's response was lost, when the rows reconciled as
    /// committed anyway.
    ///
    /// The publication is complete and its members are retired; only the
    /// caller's knowledge of it is uncertain, so the flush that requested it
    /// still fails with this detail after every durable transition has
    /// settled. It is carried as the detail rather than the error so a
    /// published claim stays cloneable.
    pub unacknowledged: Option<String>,
    /// Deferred direct-claim usage obligation retained durably on disk when
    /// immediate usage emission could not complete (for example because the
    /// usage emitter is not yet bound or memtable pressure deferred emission
    /// so the direct generation's immutable memory could release immediately).
    pub pending_usage: Option<PendingDirectUsage>,
}

/// Typed failure returned by [`ClaimPublisher::publish`] distinguishing a
/// post-commit `usage_hourly` emission refusal from pre-commit failures.
#[derive(Debug)]
pub struct ClaimPublishError {
    /// Underlying Scribe error surfaced to the caller.
    error: ScribeError,
    /// True when the claim's `file_list` commit has already landed and only
    /// `usage_hourly` emission failed.
    post_commit_usage_failure: bool,
}

impl ClaimPublishError {
    /// Wraps a non-usage or pre-commit publication failure.
    const fn other(error: ScribeError) -> Self {
        Self {
            error,
            post_commit_usage_failure: false,
        }
    }

    /// Wraps a post-commit `usage_hourly` emission failure.
    const fn post_commit_usage(error: ScribeError) -> Self {
        Self {
            error,
            post_commit_usage_failure: true,
        }
    }

    /// Returns whether the claim already committed to `file_list` and failed
    /// solely during `usage_hourly` emission.
    #[must_use]
    pub const fn is_post_commit_usage_failure(&self) -> bool {
        self.post_commit_usage_failure
    }

    /// Unwraps the underlying [`ScribeError`].
    #[must_use]
    pub fn into_scribe_error(self) -> ScribeError {
        self.error
    }
}

impl From<ScribeError> for ClaimPublishError {
    fn from(error: ScribeError) -> Self {
        Self::other(error)
    }
}

/// Publishes assembled claims and retires the members they replace.
pub struct ClaimPublisher {
    /// Durable staged namespace holding the members being replaced.
    stage: Arc<ScribeHotStage>,
    /// Publication manifest and streamed-object owner.
    mover: ScribeStageMover,
    /// Fenced `file_list` transaction owner.
    reconciler: ScribePublicationReconciler,
    /// Pod authority registry whose leases cleanup waits on, when one is owned.
    hot_sources: Option<Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>>,
    /// Late-bound emitter that writes published `UsageSummary` rows directly
    /// to `bifrost.system.usage_hourly` before retiring staged records.
    usage_emitter: Arc<RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>>,
    /// When true, retiring a metered claim fails closed if `usage_emitter` is
    /// still unbound (prevents startup recovery from dropping usage before the
    /// process outbox emitter is attached).
    require_usage_emitter: bool,
}

impl ClaimPublisher {
    /// Binds the publisher to the staged namespace, uploader, and fenced owner.
    #[must_use]
    pub fn new(
        stage: Arc<ScribeHotStage>,
        mover: ScribeStageMover,
        reconciler: ScribePublicationReconciler,
    ) -> Self {
        Self {
            stage,
            mover,
            reconciler,
            hot_sources: None,
            usage_emitter: Arc::new(RwLock::new(None)),
            require_usage_emitter: false,
        }
    }

    /// Shares `emitter` so [`Self::retire_members`] writes published usage
    /// summaries directly to `bifrost.system.usage_hourly` before retiring
    /// staged records.
    pub fn set_usage_emitter_slot(
        &mut self,
        emitter: Arc<RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>>,
        require: bool,
    ) {
        self.usage_emitter = emitter;
        self.require_usage_emitter = require;
    }

    /// Returns the object storage this publisher's final objects stream into.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub(crate) fn remote_objects(&self) -> crate::scribe::parquet_writer::RemoteObjects {
        self.mover.remote_objects()
    }

    /// Binds the authority registry whose staged leases cleanup must respect.
    ///
    /// A publisher without one still publishes correctly; it simply removes a
    /// member's directory as soon as the fenced transaction commits, which is
    /// only safe where no live-tail reader can be holding those runs.
    pub fn set_hot_sources(
        &mut self,
        hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
    ) {
        self.hot_sources = Some(hot_sources);
    }

    /// Moves every published member's authority to the committed hot objects
    /// and raises the table's reported revision to `publication_revision`.
    ///
    /// This runs between the fenced commit and retirement, and the order is
    /// what makes retirement safe: once a member is `Published` no further
    /// staged lease can be taken for it, so waiting for the leases already held
    /// is a wait that terminates. Advancing after retirement instead would
    /// leave a window in which a reader could lease runs cleanup had removed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses the move,
    /// which means the member's generation is unknown to it or already past
    /// publication — either way retirement must not proceed on that evidence.
    fn advance_published(
        &self,
        request: &PublishClaimRequest<'_>,
        object_identities: &[String],
        publication_revision: i64,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        let key = request.claim.key();
        let seal_key = key.seal_key();
        let object_keys = if object_identities.is_empty() {
            vec![request.object_base.to_owned()]
        } else {
            object_identities.to_vec()
        };
        let transitions = request
            .claim
            .members()
            .iter()
            .map(|member| {
                (
                    crate::scribe::hot_source::GenerationOrdinal::new(
                        member.id().shard(),
                        member.id().generation(),
                    ),
                    crate::scribe::hot_source::HotAuthority::Published {
                        object_keys: object_keys.clone(),
                    },
                )
            })
            .collect::<Vec<_>>();
        hot_sources
            .advance_all_atomic(&seal_key, &transitions, publication_revision)
            .map_err(|error| ScribeError::Internal {
                detail: format!("move complete claim authority to its hot objects: {error}"),
            })
    }

    /// Raises the registry's reported publication revisions to every one
    /// this node has committed.
    ///
    /// Runs where a commit's revision was never advanced in memory: at boot,
    /// before captures are served, and when a committed claim is finished
    /// from its durable records. Without it a capture would stop serving the
    /// committed generations while still reporting a revision a cut lacking
    /// their rows satisfies.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the read fails or the registry lock is
    /// poisoned.
    pub(crate) async fn restore_publication_revisions(&self) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        let revisions = self.reconciler.node_publication_revisions().await?;
        hot_sources
            .restore_publication_revisions(revisions)
            .map_err(|error| ScribeError::Internal {
                detail: format!("restore this node's publication revisions: {error}"),
            })
    }

    /// Reports whether any of `claim`'s generations is still registered
    /// under an authority other than `Published`.
    ///
    /// Such a commit never ran [`Self::advance_published`], so its revision
    /// was never raised in memory and must be read before the generations
    /// are released.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry lock is poisoned.
    fn missed_published_advance(&self, claim: &StagingClaim) -> Result<bool, ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(false);
        };
        let key = claim.key();
        let seal_key = key.seal_key();
        for member in claim.members() {
            let authority = hot_sources
                .authority(
                    &seal_key,
                    crate::scribe::hot_source::GenerationOrdinal::new(
                        member.id().shard(),
                        member.id().generation(),
                    ),
                )
                .map_err(|error| ScribeError::Internal {
                    detail: format!("read a committed claim member's authority: {error}"),
                })?;
            if authority.is_some_and(|authority| {
                !matches!(
                    authority,
                    crate::scribe::hot_source::HotAuthority::Published { .. }
                )
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Marks, or with `begin` false clears, the claim's generations as
    /// possibly committed in the catalog.
    ///
    /// Marked immediately before the fenced commit is attempted, so no live
    /// capture can lease the members' staged runs while the catalog may
    /// already serve the same rows. The advance to `Published` clears the
    /// mark; a commit known not to have landed clears it here; an outcome
    /// that stays unknown leaves it set until recovery settles it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses the mark,
    /// which means a member's generation is unknown to it.
    fn mark_publication(
        &self,
        request: &PublishClaimRequest<'_>,
        begin: bool,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        let key = request.claim.key();
        let seal_key = key.seal_key();
        let generations: Vec<_> = request
            .claim
            .members()
            .iter()
            .map(|member| {
                crate::scribe::hot_source::GenerationOrdinal::new(
                    member.id().shard(),
                    member.id().generation(),
                )
            })
            .collect();
        if begin {
            hot_sources.begin_publication(&seal_key, &generations)
        } else {
            hot_sources.abandon_publication(&seal_key, &generations)
        }
        .map_err(|error| ScribeError::Internal {
            detail: format!("mark the claim's publication in the authority registry: {error}"),
        })
    }

    /// Releases one published member's authority from the pod registry.
    ///
    /// This is the last step of the handover the registry exists to describe:
    /// the catalog now serves the rows, the member's local runs are gone, and
    /// no reader can still be sent to them. Releasing earlier — when the
    /// memtable dropped its Arrow copy, say — would remove the staged-run
    /// authority a live-tail reader still needs.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses the release,
    /// which means the member is unknown to it or nothing durable holds its
    /// rows — either way the publication must not report a clean handover.
    fn release_authority(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        hot_sources
            .release(
                &key.seal_key(),
                crate::scribe::hot_source::GenerationOrdinal::new(
                    member.shard(),
                    member.generation(),
                ),
            )
            .map(|_| ())
            .map_err(|error| ScribeError::Internal {
                detail: format!(
                    "release the authority of published staged member {}-{}: {error}",
                    member.shard(),
                    member.generation()
                ),
            })
    }

    /// Waits for every live-tail read holding one member's runs to finish.
    ///
    /// The member's authority is already `Published` by the time cleanup runs,
    /// so no further lease can be taken and this waits only on reads that were
    /// already in flight.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry lock is poisoned,
    /// which leaves the member's directory in place rather than deleting runs
    /// a reader may still open.
    async fn await_lease_drain(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        hot_sources
            .drain_leases(
                &key.seal_key(),
                crate::scribe::hot_source::GenerationOrdinal::new(
                    member.shard(),
                    member.generation(),
                ),
            )
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!(
                    "wait for the readers of staged member {}-{} to finish: {error}",
                    member.shard(),
                    member.generation()
                ),
            })
    }

    /// Emits `combined` under the deterministic delivery id derived from
    /// `(tenant, node_id, writer_epoch, wal_lsn_min, wal_lsn_max)` through the
    /// bound usage emitter.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the emitter rejects the delivery
    /// or when `require_usage_emitter` is set and no emitter is bound yet.
    pub(crate) async fn emit_usage(
        &self,
        key: &ScribeAssemblyKey,
        wal_lsn_min: i64,
        wal_lsn_max: i64,
        claim: crate::scribe::assembly::StagingClaimId,
        combined: &crate::usage::UsageSummary,
    ) -> Result<(), ScribeError> {
        let emitter = self
            .usage_emitter
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(emitter) = emitter {
            let delivery_id = crate::usage::usage_delivery_id(
                key.tenant(),
                key.node_id().as_uuid(),
                key.writer_epoch().as_i64(),
                wal_lsn_min,
                wal_lsn_max,
            );
            emitter
                .emit(key.tenant(), delivery_id, combined)
                .await
                .map_err(|error| ScribeError::Internal {
                    detail: format!("emit usage delivery {delivery_id} for claim {claim}: {error}"),
                })?;
        } else if self.require_usage_emitter {
            return Err(ScribeError::Internal {
                detail: format!(
                    "usage emitter is not bound yet; deferring retirement of claim {claim}"
                ),
            });
        }
        Ok(())
    }

    /// Publishes one assembled claim and retires its contributing members.
    ///
    /// Every step before the fenced commit is repeatable: the objects were
    /// streamed to their deterministic unpublished keys, which a retry writes
    /// again, and the publication manifest names the same rows. An uncertain commit therefore
    /// leaves the members claimed and the WAL authoritative, which is what a
    /// retry needs to resume the identical publication.
    ///
    /// An uncertain commit is settled here rather than deferred. The identical
    /// fenced full-set transaction is replay-exact, so it is run once more to
    /// learn whether the rows landed. If they did, the claim's members advance
    /// and retire exactly as a certain commit would, because a durable object
    /// serving rows whose generations are still live in memory would let one
    /// reader see those rows from both authorities. The ambiguity is reported
    /// back through [`PublishedClaim::unacknowledged`] rather than as an error
    /// here, so the claim leaves every index and volume exactly as a certain
    /// commit leaves it and the flush still fails for its caller.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the rows cannot be built, staging
    /// or upload fails, the fenced transaction is refused, the commit remains
    /// uncertain after reconciliation, or a member cannot be moved forward
    /// through its durable lifecycle. An uncertain commit that reconciles as
    /// committed is not an error here; it is reported through the returned
    /// claim.
    ///
    /// # Cancellation
    ///
    /// Cancellation before the commit leaves uploaded unpublished objects and
    /// possibly a publication manifest, which restart discards when the rows
    /// never committed.
    /// Cancellation after it leaves members published and their local files
    /// present; retirement is idempotent and resumes.
    pub async fn publish(
        &self,
        request: PublishClaimRequest<'_>,
    ) -> Result<PublishedClaim, ClaimPublishError> {
        let rows = file_list_writer::build_claim_inserts(
            request.claim.key(),
            request.artifacts,
            request.binding,
            request.sort_order_id,
            request.wal,
        )?;
        let verified = ScribeStageMover::streamed_objects(request.artifacts)?;
        validate_promotion_records(&rows, &verified)?;
        let usage = request.usage;
        // The manifest records the stream that produced the rows, not the pod
        // writing it. They are the same stream for a publication this pod also
        // ingested, and they differ for members a replacement pod restored from
        // the WAL: those rows keep the epoch that acknowledged them, which is
        // what replay correlation reads them back by. The current pod's fence
        // still authorizes the transaction below.
        self.mover
            .persist_publication(
                request.object_base,
                StreamIdentity::new(
                    request.claim.key().node_id(),
                    request.claim.key().writer_epoch(),
                ),
                &rows,
                usage,
            )
            .await?;
        self.mark_publication(&request, true)?;
        let (outcome, ambiguity) = match self.reconciler.publish(&rows, usage).await {
            ScribePublicationOutcome::Committed(outcome) => (outcome, None),
            ScribePublicationOutcome::KnownNotCommitted(error) => {
                self.mark_publication(&request, false)?;
                return Err(ClaimPublishError::other(error));
            }
            ScribePublicationOutcome::UnknownCommitOutcome(error) => {
                // The transaction may already hold these rows. Leaving that
                // undecided is the one outcome this pod cannot carry: a
                // committed object would serve the claim's rows while the
                // generations behind it stayed live in memory, and a reader
                // pinning both authorities would see every row twice. The
                // fenced full-set transaction is replay-exact on the identical
                // rows, so running it once more settles the fact rather than
                // guessing it. The caller still learns the publication was
                // uncertain; only the pod's own state stops being uncertain.
                match self.reconciler.publish(&rows, usage).await {
                    ScribePublicationOutcome::Committed(outcome) => {
                        (outcome, Some(error.to_string()))
                    }
                    // The retry is replay-exact, so its refusal settles
                    // nothing about the first attempt: the mark stays.
                    ScribePublicationOutcome::UnknownCommitOutcome(_)
                    | ScribePublicationOutcome::KnownNotCommitted(_) => {
                        return Err(ClaimPublishError::other(error));
                    }
                }
            }
        };
        let object_identities: Vec<String> = rows.iter().map(|row| row.file_path.clone()).collect();
        self.advance_published(&request, &object_identities, outcome.publication_revision)?;
        let pending_usage = self
            .retire_members(&request, &outcome.commit_key, &object_identities)
            .await?;
        self.mover.cleanup_published(request.object_base).await?;
        Ok(PublishedClaim {
            commit_key: outcome.commit_key,
            object_identities,
            released_bytes: request.claim.encoded_bytes(),
            unacknowledged: ambiguity,
            pending_usage,
        })
    }

    /// Records the commit in the claim record, then deletes the members' runs.
    ///
    /// The claim record names the committed objects before any local file is
    /// deleted, so a crash leaves a committed claim whose survivors recovery
    /// retires, rather than runs with no claim that would publish again. After
    /// every member's readers drain, the members are removed with one sync of
    /// their key directory, the record is removed, and their authority is
    /// released. A direct claim's generation keeps its `Published` authority:
    /// its Arrow copy is still in the memtable, which releases the authority
    /// when it retires that copy, so no reader sees the rows from both.
    ///
    /// For a direct claim whose usage emission cannot complete immediately, the
    /// claim record is persisted with `usage_pending = true` (after folding the
    /// WAL floor) and returned as `Some(PendingDirectUsage)` so the caller can
    /// release immutable memtable memory immediately and retry emission through
    /// the background lifecycle without violating the memtable ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the commit cannot be recorded, a
    /// member's readers cannot be drained, its directory cannot be removed, or
    /// its authority cannot be released.
    async fn retire_members(
        &self,
        request: &PublishClaimRequest<'_>,
        commit_key: &FileListCommitKey,
        object_identities: &[String],
    ) -> Result<Option<PendingDirectUsage>, ClaimPublishError> {
        let key = request.claim.key();
        let claim = request.claim.id();
        if let Some(combined) = request.usage.filter(|summary| !summary.is_empty())
            && let Err(error) = self
                .emit_usage(
                    key,
                    commit_key.wal_lsn_min,
                    commit_key.wal_lsn_max,
                    claim,
                    combined,
                )
                .await
        {
            if let Some(direct) = request.direct {
                tracing::warn!(
                    %claim,
                    %error,
                    "deferring direct-claim usage emission to durable pending custody"
                );
                self.stage
                    .mark_direct_usage_pending(key, claim, direct)
                    .await
                    .map_err(|stage_err| {
                        ClaimPublishError::other(ScribeError::Internal {
                            detail: format!(
                                "persist pending usage for direct claim {claim}: {stage_err}"
                            ),
                        })
                    })?;
                return Ok(Some(PendingDirectUsage {
                    key: key.clone(),
                    claim,
                    direct: direct.clone(),
                    usage: combined.clone(),
                }));
            }
            return Err(ClaimPublishError::post_commit_usage(error));
        }
        let members: Vec<_> = request
            .claim
            .members()
            .iter()
            .map(|member| member.id())
            .collect();
        self.stage
            .commit_claim(
                key,
                claim,
                &members,
                request.direct,
                ClaimCommit {
                    file_list_commit_key: format!(
                        "{}:{}:{}",
                        commit_key.node_id, commit_key.wal_lsn_min, commit_key.wal_lsn_max
                    ),
                    published_object_identities: object_identities.to_vec(),
                },
            )
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("record the commit of claim {claim}: {error}"),
            })?;
        #[cfg(any(test, feature = "test-support"))]
        if self.reconciler.fail_claim_retirement(&key.table().name) {
            return Err(ClaimPublishError::other(ScribeError::Internal {
                detail: format!(
                    "test failure retiring claim {claim} after its record named the commit"
                ),
            }));
        }
        for member in &members {
            self.await_lease_drain(key, *member).await?;
        }
        self.stage
            .retire_claim(key, claim, &members, request.direct)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("retire the published staged members of claim {claim}: {error}"),
            })?;
        if request.direct.is_some() {
            return Ok(None);
        }
        for member in members {
            self.release_authority(key, member)?;
        }
        Ok(None)
    }

    /// Finishes one outstanding claim whose fenced commit already landed.
    ///
    /// A publication that fails after its claim record named the commit — a
    /// lease drain, a removal, an authority release — leaves an outstanding
    /// claim with nothing left to publish. Publishing it again would re-run a
    /// merge over members whose runs may already be gone, so the driver of a
    /// retried claim calls this first and publishes only when it returns
    /// `false`.
    ///
    /// The claim record decides. A record naming the commit, or no record
    /// with every member already removed (retirement removes the record
    /// last), proves the claim committed; its survivors are then drained,
    /// removed, and released. A record without a commit, or no record with
    /// members still staged, changes nothing and the claim publishes again
    /// under its own identity, which a replay-exact fenced transaction
    /// recognises if the rows landed anyway.
    ///
    /// The claim's staged candidates and publication manifest are not removed
    /// here; startup publication recovery replays and removes them, as it does
    /// after a crash between the commit and that cleanup.
    ///
    /// The caller must hold the claim's exclusive drive.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the record cannot be read, or for
    /// the first lease-drain, removal, or registry refusal. The claim stays
    /// outstanding and the next attempt resumes from whatever the refusal left
    /// durable.
    pub(crate) async fn finish_committed(&self, claim: &StagingClaim) -> Result<bool, ScribeError> {
        let key = claim.key();
        let members: Vec<_> = claim.members().iter().map(|member| member.id()).collect();
        let read_failure = |error: HotStageError| ScribeError::Internal {
            detail: format!("read claim {} before resuming it: {error}", claim.id()),
        };
        let committed = match self
            .stage
            .claim_record(key, claim.id())
            .await
            .map_err(read_failure)?
        {
            Some(record) => record.commit().is_some(),
            None => !self
                .stage
                .any_member_present(key, &members)
                .await
                .map_err(read_failure)?,
        };
        if !committed {
            return Ok(false);
        }
        if self.missed_published_advance(claim)? {
            self.restore_publication_revisions().await?;
        }
        for member in &members {
            self.await_lease_drain(key, *member).await?;
        }
        self.stage
            .retire_claim(key, claim.id(), &members, None)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!(
                    "retire the members of committed claim {}: {error}",
                    claim.id()
                ),
            })?;
        for member in members {
            self.release_retired_authority(key, member)?;
        }
        Ok(true)
    }

    /// Releases the authority of a member retirement already removed.
    ///
    /// The failed attempt removes members before it releases them, so the
    /// authority may or may not still be registered; an unregistered one was
    /// released by that attempt and is not a refusal.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses the release
    /// for any other reason, which means nothing durable holds the rows.
    fn release_retired_authority(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
    ) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        match hot_sources.release(
            &key.seal_key(),
            crate::scribe::hot_source::GenerationOrdinal::new(member.shard(), member.generation()),
        ) {
            Ok(_) | Err(crate::scribe::hot_source::HotSourceError::Unregistered { .. }) => Ok(()),
            Err(error) => Err(ScribeError::Internal {
                detail: format!(
                    "release the authority of retired staged member {}-{}: {error}",
                    member.shard(),
                    member.generation()
                ),
            }),
        }
    }
}

impl std::fmt::Debug for ClaimPublisher {
    /// Names the publisher without exposing its pooled or object-store owners.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClaimPublisher")
            .field("stage", &self.stage.root())
            .finish_non_exhaustive()
    }
}

/// Checks every publication row's promotion evidence against the live object.
///
/// The verifying upload re-stats and re-digests each object after writing it,
/// so this compares the record Scribe is about to make durable with what a
/// reader would actually find. Refusing here — before the local publication
/// manifest and the fenced transaction — leaves the members staged and the WAL
/// authoritative, which is the same position a failed upload leaves them in.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the counts differ, a row has no
/// verified object, or a record contradicts its object's key, size, or digest.
fn validate_promotion_records(
    rows: &[file_list_writer::FileListArtifactInsert],
    verified: &[VerifiedParquetObject],
) -> Result<(), ScribeError> {
    if rows.len() != verified.len() {
        return Err(ScribeError::Internal {
            detail: "publication rows and verified objects disagree in count".to_owned(),
        });
    }
    for row in rows {
        let object = verified
            .iter()
            .find(|object| object.identity.as_str() == row.file_path)
            .ok_or_else(|| ScribeError::Internal {
                detail: format!("publication row {} has no verified object", row.file_path),
            })?;
        row.promotion_record
            .validate_object(&crate::vortex::promotion::ObservedHotObject {
                object_key: object.identity.as_str(),
                file_size: object.length,
                file_checksum: &hex::encode(object.sha256),
            })?;
    }
    Ok(())
}
