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

use uuid::Uuid;

use crate::catalog::TenantTableBinding;
use crate::contracts::ScribeError;
use crate::parquet::object_uploader::VerifiedParquetObject;
use crate::scribe::assembly::{ScribeAssemblyKey, StagedMemberId, StagingClaim};
use crate::scribe::claim_assembly::{AssembledClaim, ClaimRuns};
use crate::scribe::file_list_writer::{self, FileListCommitKey};
use crate::scribe::hot_stage::{ScribeHotStage, StagedHotSourceRecordV1, StagedMemberState};
use crate::scribe::memory::PARQUET_TRANSFER_BUFFER_BYTES;
use crate::scribe::persistence::{
    ScribePublicationOutcome, ScribePublicationReconciler, ScribeStageMover,
};
use crate::scribe::stream_identity::StreamIdentity;

/// Borrowed inputs for publishing one assembled claim.
pub struct PublishClaimRequest<'a> {
    /// The claim whose members produced the objects.
    pub claim: &'a StagingClaim,
    /// Runs gathered for the claim, carrying its WAL span.
    pub runs: &'a ClaimRuns,
    /// Sealed objects the claim produced, in publication order.
    pub assembled: &'a AssembledClaim,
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
}

/// Publishes assembled claims and retires the members they replace.
pub struct ClaimPublisher {
    /// Durable staged namespace holding the members being replaced.
    stage: Arc<ScribeHotStage>,
    /// Local election, publication manifest, and verified upload owner.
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

    /// Publishes one assembled claim and retires its contributing members.
    ///
    /// Every step before the fenced commit is repeatable: staging elects the
    /// same local winner, upload converges the same verified object, and the
    /// publication manifest names the same rows. An uncertain commit therefore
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
    /// Cancellation before the commit leaves elected stages, uploaded objects,
    /// and a publication manifest as deterministic recovery evidence.
    /// Cancellation after it leaves members published and their local files
    /// present; retirement is idempotent and resumes.
    pub async fn publish(
        &self,
        request: PublishClaimRequest<'_>,
    ) -> Result<PublishedClaim, ScribeError> {
        let rows = file_list_writer::build_claim_inserts(
            request.claim.key(),
            &request.assembled.artifacts,
            request.binding,
            request.sort_order_id,
            request.runs.wal(),
        )?;
        let operation_id = publication_operation_id(request.claim);
        let records = self
            .move_members(
                request.claim,
                StagedMemberState::Publishing {
                    claim_id: request.claim.id().to_string(),
                    operation_id,
                },
            )
            .await?;
        let mut chunk = vec![0_u8; PARQUET_TRANSFER_BUFFER_BYTES];
        let (claims, verified) = self
            .mover
            .stage_and_upload_candidate(
                request.object_base,
                &request.assembled.artifacts,
                &mut chunk,
            )
            .await?;
        validate_promotion_records(&rows, &verified)?;
        // Each member's summary is combined exactly once, from the records
        // this claim just moved; recovery reads the same total back from the
        // manifest rather than recombining.
        let usage = combined_usage(&records)?;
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
                &claims,
                usage.as_ref(),
            )
            .await?;
        self.mark_publication(&request, true)?;
        let (outcome, ambiguity) = match self.reconciler.publish(&rows, usage.as_ref()).await {
            ScribePublicationOutcome::Committed(outcome) => (outcome, None),
            ScribePublicationOutcome::KnownNotCommitted(error) => {
                self.mark_publication(&request, false)?;
                return Err(error);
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
                match self.reconciler.publish(&rows, usage.as_ref()).await {
                    ScribePublicationOutcome::Committed(outcome) => {
                        (outcome, Some(error.to_string()))
                    }
                    // The retry is replay-exact, so its refusal settles
                    // nothing about the first attempt: the mark stays.
                    ScribePublicationOutcome::UnknownCommitOutcome(_)
                    | ScribePublicationOutcome::KnownNotCommitted(_) => return Err(error),
                }
            }
        };
        let object_identities: Vec<String> = rows.iter().map(|row| row.file_path.clone()).collect();
        self.advance_published(&request, &object_identities, outcome.publication_revision)?;
        self.retire_members(&request, &outcome.commit_key, &object_identities, &records)
            .await?;
        self.mover.cleanup_published(&claims).await?;
        Ok(PublishedClaim {
            commit_key: outcome.commit_key,
            object_identities,
            released_bytes: request.claim.encoded_bytes(),
            unacknowledged: ambiguity,
        })
    }

    /// Moves every member of one claim to the same next durable state.
    ///
    /// Returns the members' new records in claim order; publication reads
    /// each member's WAL range from them rather than reloading the member.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a member's record cannot be moved
    /// forward, which leaves the claim resumable rather than half published.
    async fn move_members(
        &self,
        claim: &StagingClaim,
        next: StagedMemberState,
    ) -> Result<Vec<StagedHotSourceRecordV1>, ScribeError> {
        self.move_each(
            claim.key(),
            claim
                .members()
                .iter()
                .map(|member| (member.id(), next.clone())),
        )
        .await
    }

    /// Moves several members of one key to their next durable states together.
    ///
    /// A claim moves through each lifecycle state as one step: every member's
    /// record is written and synced concurrently, and the step returns only
    /// once all of them are durable, so the next step never starts while a
    /// member still lags behind it. Records are returned in input order.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] for the first member whose record
    /// cannot be moved forward.
    ///
    /// # Cancellation
    ///
    /// A failure or cancellation drops the other members' moves; each member is
    /// left in its previous state or the new one, which is the mixed-state
    /// shape recovery resumes per member.
    async fn move_each(
        &self,
        key: &ScribeAssemblyKey,
        moves: impl IntoIterator<Item = (StagedMemberId, StagedMemberState)>,
    ) -> Result<Vec<StagedHotSourceRecordV1>, ScribeError> {
        futures_util::future::try_join_all(moves.into_iter().map(|(member, next)| async move {
            let label = next.label();
            self.stage
                .transition(key, member, next)
                .await
                .map_err(|error| ScribeError::Internal {
                    detail: format!(
                        "move staged member {}-{} to {label}: {error}",
                        member.shard(),
                        member.generation(),
                    ),
                })
        }))
        .await
    }

    /// Records the commit on every member, then deletes their local files.
    ///
    /// `records` are the members' `Publishing` records, which carry each
    /// member's WAL range. The claim moves to `CleanupPending` as one step (see
    /// [`Self::move_each`]): every member durably names the committed object
    /// before any local file is deleted, so a crash leaves members that name
    /// the object serving their rows, rather than rows with no authority at
    /// all. After every member's readers drain, the members are removed
    /// together with one sync of their key directory and their authority is
    /// released.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a member cannot record the commit,
    /// its readers cannot be drained, its directory cannot be removed, or its
    /// authority cannot be released.
    async fn retire_members(
        &self,
        request: &PublishClaimRequest<'_>,
        commit_key: &FileListCommitKey,
        object_identities: &[String],
        records: &[StagedHotSourceRecordV1],
    ) -> Result<(), ScribeError> {
        let key = request.claim.key();
        let claim_id = request.claim.id().to_string();
        let emitter = self
            .usage_emitter
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let combined = crate::usage::UsageSummary::combine(
            records.iter().filter_map(StagedHotSourceRecordV1::usage),
        )
        .map_err(|error| ScribeError::Internal {
            detail: format!("combine claim {claim_id} usage summaries: {error}"),
        })?;
        if !combined.is_empty() {
            let Some(emitter) = emitter else {
                if self.require_usage_emitter {
                    return Err(ScribeError::Internal {
                        detail: format!(
                            "usage emitter is not bound yet; deferring retirement of claim {claim_id}"
                        ),
                    });
                }
                // Standalone unit tests without an outbox emitter retire without emitting.
                return self
                    .finish_retire_members(request, commit_key, object_identities, records)
                    .await;
            };
            let delivery_id = crate::usage::usage_delivery_id(
                key.tenant(),
                commit_key.node_id,
                commit_key.writer_epoch,
                commit_key.wal_lsn_min,
                commit_key.wal_lsn_max,
            );
            emitter
                .emit(key.tenant(), delivery_id, &combined)
                .await
                .map_err(|error| ScribeError::Internal {
                    detail: format!(
                        "emit usage delivery {delivery_id} for claim {claim_id}: {error}"
                    ),
                })?;
        }
        self.finish_retire_members(request, commit_key, object_identities, records)
            .await
    }

    /// Transitions `records` to `CleanupPending`, drains readers, removes
    /// staged directories, and releases authority.
    async fn finish_retire_members(
        &self,
        request: &PublishClaimRequest<'_>,
        commit_key: &FileListCommitKey,
        object_identities: &[String],
        records: &[StagedHotSourceRecordV1],
    ) -> Result<(), ScribeError> {
        let key = request.claim.key();
        let claim_id = request.claim.id().to_string();
        let file_list_commit_key = format!(
            "{}:{}:{}",
            commit_key.node_id, commit_key.wal_lsn_min, commit_key.wal_lsn_max
        );
        self.move_each(
            key,
            records.iter().map(|record| {
                (
                    record.member(),
                    StagedMemberState::CleanupPending {
                        claim_id: claim_id.clone(),
                        file_list_commit_key: file_list_commit_key.clone(),
                        published_object_identities: object_identities.to_vec(),
                        persisted_lsn_ranges: vec![record.wal_range()],
                    },
                )
            }),
        )
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        if self.reconciler.fail_claim_retirement(&key.table().name) {
            return Err(ScribeError::Internal {
                detail: format!(
                    "test failure retiring claim {claim_id} after its members recorded the commit"
                ),
            });
        }
        let members: Vec<_> = records
            .iter()
            .map(StagedHotSourceRecordV1::member)
            .collect();
        for member in &members {
            self.await_lease_drain(key, *member).await?;
        }
        self.stage
            .retire_all(key, &members)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("retire the published staged members of claim {claim_id}: {error}"),
            })?;
        for member in members {
            self.release_authority(key, member)?;
        }
        Ok(())
    }

    /// Finishes one outstanding claim whose fenced commit already landed.
    ///
    /// A publication that fails after its members recorded the commit — a
    /// refused `CleanupPending` move, a lease drain, a removal, an authority
    /// release — leaves an outstanding claim with nothing left to publish.
    /// Publishing it again would re-run a merge over members whose runs may
    /// already be gone, so the driver of a retried claim calls this first and
    /// publishes only when it returns `false`.
    ///
    /// The members' durable records decide. A member whose record is gone was
    /// removed by retirement, which starts only once every member is
    /// `CleanupPending`; a `CleanupPending` member names the commit itself.
    /// Either proves the claim committed, and the survivors are
    /// then driven through the same terminal cleanup startup uses, in the
    /// same order: `CleanupPending`, lease drain, removal, authority release.
    /// Directories a removal left without their record are deleted, and their
    /// authorities released if the failed attempt had not yet done so. When
    /// every member is still before its commit, nothing is changed and the
    /// claim publishes again under its own identity, which a replay-exact
    /// fenced transaction recognises if the rows landed anyway.
    ///
    /// The claim's staged candidates and publication manifest are not removed
    /// here: they are named by the claim's WAL union, which retired members no
    /// longer carry. Startup publication recovery replays and removes them, as
    /// it does after a crash between the commit and that cleanup.
    ///
    /// The caller must hold the claim's exclusive drive.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a record cannot be read, when the
    /// survivors contradict a committed claim (a member before its commit with
    /// no committed sibling to take facts from, or a member of another claim),
    /// or for the first transition, lease-drain, removal, or registry refusal.
    /// The claim stays outstanding and the next attempt resumes from whatever
    /// the refusal left durable.
    pub(crate) async fn finish_committed(&self, claim: &StagingClaim) -> Result<bool, ScribeError> {
        let key = claim.key();
        let mut surviving = Vec::with_capacity(claim.members().len());
        let mut retired = Vec::new();
        for member in claim.members() {
            let record = self
                .stage
                .surviving_record(key, member.id())
                .await
                .map_err(|error| ScribeError::Internal {
                    detail: format!(
                        "read staged member {}-{} before resuming its claim: {error}",
                        member.id().shard(),
                        member.id().generation()
                    ),
                })?;
            match record {
                Some(record) => surviving.push(record),
                None => retired.push(member.id()),
            }
        }
        let recorded_commit = surviving
            .iter()
            .any(|record| matches!(record.state(), StagedMemberState::CleanupPending { .. }));
        if retired.is_empty() && !recorded_commit {
            return Ok(false);
        }
        let claim_id = claim.id().to_string();
        if let Some(stranded) = surviving.iter().find(|record| {
            record.state().claim_id() != Some(claim_id.as_str())
                || match record.state() {
                    StagedMemberState::Ready | StagedMemberState::Claimed { .. } => true,
                    StagedMemberState::Publishing { .. } => !recorded_commit,
                    StagedMemberState::CleanupPending { .. } => false,
                }
        }) {
            return Err(ScribeError::Internal {
                detail: format!(
                    "staged member {}-{} is {} after claim {claim_id} committed",
                    stranded.member().shard(),
                    stranded.member().generation(),
                    stranded.state().label()
                ),
            });
        }
        if self.missed_published_advance(claim)? {
            self.restore_publication_revisions().await?;
        }
        let surviving = surviving.iter().collect::<Vec<_>>();
        self.recover_terminal_members(key, &surviving).await?;
        self.stage
            .retire_all(key, &retired)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("retire the removed members of claim {claim_id}: {error}"),
            })?;
        for member in retired {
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

    /// Drives recovered published members through terminal cleanup.
    ///
    /// `Publishing` records with a committed sibling first persist the
    /// complete `CleanupPending` facts; already-pending records continue
    /// idempotently. In both cases the owner
    /// prevents new leases through the restored published authority, drains
    /// existing leases, removes member storage, and releases registry authority.
    ///
    /// `records` are the durable records of one key's surviving members:
    /// every member startup recovered, or the survivors of one claim whose
    /// retirement failed after its commit (see [`Self::finish_committed`]).
    ///
    /// # Errors
    ///
    /// Returns the first durable transition, lease, filesystem, or registry
    /// refusal. Unprocessed records remain intact for the next attempt.
    pub(crate) async fn recover_terminal_members(
        &self,
        key: &ScribeAssemblyKey,
        records: &[&StagedHotSourceRecordV1],
    ) -> Result<RecoveredTerminalCleanup, ScribeError> {
        let terminal_facts = TerminalPublicationFacts::collect(records);
        for record in records {
            let Some(plan) = terminal_facts.plan_for(record) else {
                continue;
            };
            self.retire_terminal_member(key, record.member(), plan)
                .await?;
        }
        Ok(RecoveredTerminalCleanup {
            terminal_claims: terminal_facts.claim_ids(),
        })
    }

    /// Drives one recovered member to the end of its terminal cleanup.
    ///
    /// A member whose durable record does not yet name the committed
    /// publication is first advanced to `CleanupPending` so the facts survive a
    /// crash inside this sweep; a member already in `CleanupPending` skips
    /// straight to draining, deletion, and authority release.
    ///
    /// # Errors
    ///
    /// Returns the first durable transition, lease-drain, filesystem, or
    /// registry refusal. The member's record is left wherever that refusal
    /// found it, which the next startup re-reads.
    async fn retire_terminal_member(
        &self,
        key: &ScribeAssemblyKey,
        id: StagedMemberId,
        plan: TerminalMemberPlan,
    ) -> Result<(), ScribeError> {
        if plan.needs_cleanup_transition {
            self.stage
                .transition(
                    key,
                    id,
                    StagedMemberState::CleanupPending {
                        claim_id: plan.facts.claim_id,
                        file_list_commit_key: plan.facts.file_list_commit_key,
                        published_object_identities: plan.facts.published_object_identities,
                        persisted_lsn_ranges: plan.persisted_lsn_ranges,
                    },
                )
                .await
                .map_err(transition_failure(id))?;
        }
        self.await_lease_drain(key, id).await?;
        self.stage
            .retire(key, id)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!(
                    "retire recovered published staged member {}-{}: {error}",
                    id.shard(),
                    id.generation(),
                ),
            })?;
        self.release_authority(key, id)
    }
}

/// Publication facts recovered from the members whose claims already committed.
///
/// A claim commits for all of its members at once, so a member left in
/// `Publishing` by a crash is terminal exactly when one of its siblings carries
/// the committed facts. Collecting those facts once is what lets the sweep
/// decide each member's disposition without re-scanning the cohort.
struct TerminalPublicationFacts {
    /// Committed facts, keyed in arrival order by their owning claim.
    facts: Vec<PublishedFacts>,
}

/// The committed publication facts one terminal claim carries.
#[derive(Clone)]
struct PublishedFacts {
    /// Deterministic identity of the claim that committed the rows.
    claim_id: String,
    /// Commit key of the fenced `file_list` transaction.
    file_list_commit_key: String,
    /// Object identities the claim published, in artifact-ordinal order.
    published_object_identities: Vec<String>,
    /// WAL ranges the publishing member itself recorded, when it had them.
    persisted_lsn_ranges: Vec<crate::scribe::hot_stage::StagedLsnRange>,
}

/// One member's disposition inside a terminal-cleanup sweep.
struct TerminalMemberPlan {
    /// Committed facts the member's record must end up carrying.
    facts: PublishedFacts,
    /// WAL ranges to record, which for a resumed member are its own.
    persisted_lsn_ranges: Vec<crate::scribe::hot_stage::StagedLsnRange>,
    /// Whether the record still has to be advanced to `CleanupPending`.
    needs_cleanup_transition: bool,
}

impl TerminalPublicationFacts {
    /// Collects the committed facts every terminal claim in the cohort carries.
    fn collect(records: &[&StagedHotSourceRecordV1]) -> Self {
        let facts = records
            .iter()
            .filter_map(|record| match record.state() {
                StagedMemberState::CleanupPending {
                    claim_id,
                    file_list_commit_key,
                    published_object_identities,
                    persisted_lsn_ranges,
                } => Some(PublishedFacts {
                    claim_id: claim_id.clone(),
                    file_list_commit_key: file_list_commit_key.clone(),
                    published_object_identities: published_object_identities.clone(),
                    persisted_lsn_ranges: persisted_lsn_ranges.clone(),
                }),
                StagedMemberState::Ready
                | StagedMemberState::Claimed { .. }
                | StagedMemberState::Publishing { .. } => None,
            })
            .collect();
        Self { facts }
    }

    /// Returns the claim identities proven terminal by durable member state.
    fn claim_ids(&self) -> std::collections::HashSet<String> {
        self.facts
            .iter()
            .map(|facts| facts.claim_id.clone())
            .collect()
    }

    /// Decides what one member of the cohort still owes terminal cleanup.
    ///
    /// A `CleanupPending` member owes only the drain and deletion, and a
    /// `Publishing` member owes the full sequence under its sibling's committed
    /// facts — but only when such a sibling exists, because nothing else proves
    /// its claim committed. A member is never transitioned onto the state it is
    /// already in; the stage refuses that as a lifecycle contradiction.
    fn plan_for(&self, record: &StagedHotSourceRecordV1) -> Option<TerminalMemberPlan> {
        match record.state() {
            StagedMemberState::CleanupPending { claim_id, .. } => {
                let facts = self.facts_for(claim_id)?;
                Some(TerminalMemberPlan {
                    persisted_lsn_ranges: facts.persisted_lsn_ranges.clone(),
                    facts,
                    needs_cleanup_transition: false,
                })
            }
            StagedMemberState::Publishing { claim_id, .. } => Some(TerminalMemberPlan {
                facts: self.facts_for(claim_id)?,
                persisted_lsn_ranges: vec![record.wal_range()],
                needs_cleanup_transition: true,
            }),
            StagedMemberState::Ready | StagedMemberState::Claimed { .. } => None,
        }
    }

    /// Returns the committed facts recorded for one claim identity.
    fn facts_for(&self, claim_id: &str) -> Option<PublishedFacts> {
        self.facts
            .iter()
            .find(|facts| facts.claim_id == claim_id)
            .cloned()
    }
}

/// Result of driving all surviving members of terminal claims to retirement.
pub(crate) struct RecoveredTerminalCleanup {
    /// Scribe claim identities proven terminal by their durable member state.
    pub(crate) terminal_claims: std::collections::HashSet<String>,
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

/// The claim's metered ingress: its members' summaries combined once, or
/// `None` when no member was metered.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when members were metered under
/// different meter versions, which one contribution never mixes.
fn combined_usage(
    records: &[StagedHotSourceRecordV1],
) -> Result<Option<crate::usage::UsageSummary>, ScribeError> {
    let mut metered = records
        .iter()
        .filter_map(StagedHotSourceRecordV1::usage)
        .peekable();
    if metered.peek().is_none() {
        return Ok(None);
    }
    crate::usage::UsageSummary::combine(metered)
        .map(Some)
        .map_err(|error| ScribeError::Internal {
            detail: format!("combine the claim's usage summaries: {error}"),
        })
}

/// Derives the publication operation identity a claim's members record when
/// they enter `Publishing`.
///
/// It is a function of the claim identity alone, so every attempt at one
/// claim — a retry in this process or a resume after a restart — writes the
/// identical `Publishing` state, which the stage accepts as an idempotent
/// replay instead of refusing it as a backwards move. Nothing else reads the
/// value; Forge derives its own promotion operation identities from its
/// tasks.
fn publication_operation_id(claim: &StagingClaim) -> Uuid {
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&claim.id().as_bytes()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// Builds the failure describing one member's refused durable transition.
fn transition_failure(member: StagedMemberId) -> impl Fn(HotStageError) -> ScribeError {
    move |error| ScribeError::Internal {
        detail: format!(
            "record the publication of staged member {}-{}: {error}",
            member.shard(),
            member.generation()
        ),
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
            .validate_object(&crate::scribe::promotion::ObservedHotObject {
                object_key: object.identity.as_str(),
                file_size: object.length,
                file_checksum: &hex::encode(object.sha256),
            })?;
    }
    Ok(())
}
