//! Durable Scribe object streaming, publication reconciliation, and visibility guards.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use object_store::ObjectStore;
use sha2::{Digest, Sha256};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tracing::Span;
use vala_sql::OperatorPool;

use crate::contracts::ScribeError;
use crate::parquet::published_object::{
    ParquetObjectIdentity, VerifiedParquetObject, verify_published,
};
use crate::resources::ScribeResources;
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::file_list_writer;
use crate::scribe::memory::PARQUET_TRANSFER_BUFFER_BYTES;
use crate::scribe::parquet_writer::BoundedParquetArtifactSet;
use crate::scribe::staging::{RecoveredPublication, ScribeStaging};
use crate::stream_identity::StreamIdentity;

use super::ImmutableGeneration;
#[cfg(any(test, feature = "test-support"))]
use super::PersistenceFaults;

/// Scribe publication owner for streamed objects, their manifests, and restart recovery.
///
/// It owns no catalog decision: the fenced reconciler commits, and this owner
/// only records what an attempt uploaded and settles it at restart.
pub struct ScribeStageMover {
    /// Durable local namespace holding publication manifests.
    staging: ScribeStaging,
    /// Store final objects stream into and recovery reads back from.
    objects: Arc<dyn ObjectStore>,
}

impl ScribeStageMover {
    /// Builds the mover over the WAL-root stage namespace and durable object store.
    #[must_use]
    pub fn new(wal_root: &Path, operator: Arc<dyn ObjectStore>) -> Self {
        Self {
            staging: ScribeStaging::new(wal_root),
            objects: operator,
        }
    }

    /// Returns the object storage final objects stream into, driven on the
    /// current runtime.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub(crate) fn remote_objects(&self) -> crate::scribe::parquet_writer::RemoteObjects {
        crate::scribe::parquet_writer::RemoteObjects {
            objects: Arc::clone(&self.objects),
            runtime: Handle::current(),
        }
    }

    /// Describes each streamed artifact as the object its upload confirmed.
    ///
    /// Streaming already completed every upload and checked its stored
    /// length, so this reads nothing remote.
    ///
    /// # Errors
    ///
    /// Returns an internal error when an artifact was written locally rather
    /// than streamed, or its identity or checksum is malformed.
    pub(crate) fn streamed_objects(
        artifacts: &BoundedParquetArtifactSet,
    ) -> Result<Vec<VerifiedParquetObject>, ScribeError> {
        artifacts
            .iter()
            .map(|artifact| {
                if artifact.local_path.is_some() {
                    return Err(ScribeError::Internal {
                        detail: format!(
                            "Scribe object {} was written locally, not streamed",
                            artifact.object_identity
                        ),
                    });
                }
                let identity = ParquetObjectIdentity::new(artifact.object_identity.clone())
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("invalid deterministic Scribe object identity: {error}"),
                    })?;
                let mut sha256 = [0_u8; 32];
                hex::decode_to_slice(&artifact.checksum, &mut sha256).map_err(|error| {
                    ScribeError::Internal {
                        detail: format!("invalid streamed Parquet SHA-256: {error}"),
                    }
                })?;
                Ok(VerifiedParquetObject {
                    identity,
                    sha256,
                    length: artifact.file_size,
                })
            })
            .collect()
    }

    /// Persists one complete publication manifest after every object uploaded.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the rows contradict their identity or
    /// the manifest cannot be made durable.
    pub(crate) async fn persist_publication(
        &self,
        object_base: &str,
        actor_stream: StreamIdentity,
        rows: &[file_list_writer::FileListArtifactInsert],
    ) -> Result<(), ScribeError> {
        self.staging
            .persist_publication(&Self::publication_identity(object_base), actor_stream, rows)
            .await
    }

    /// Derives the stable local publication-manifest identity for one member.
    pub(crate) fn publication_identity(object_base: &str) -> String {
        format!(
            "publication-{}",
            hex::encode(Sha256::digest(object_base.as_bytes()))
        )
    }

    /// Removes the publication manifest once its rows are committed.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the removal cannot be fsynced.
    pub(crate) async fn cleanup_published(&self, object_base: &str) -> Result<(), ScribeError> {
        self.staging
            .cleanup_publication(&Self::publication_identity(object_base))
            .await
    }

    /// Settles every durable publication manifest before WAL replay/readiness
    /// and returns the identity of every publication it committed.
    ///
    /// # Errors
    ///
    /// Returns an internal error when manifest validation, remote verification,
    /// fenced SQL convergence, or manifest cleanup fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops at the current publication. Already settled
    /// publications remain valid and the rest are retried on startup.
    pub(super) async fn recover_publications(
        &self,
        reconciler: &ScribePublicationReconciler,
        memory: &ScribeResources,
    ) -> Result<HashSet<String>, ScribeError> {
        let _transfer_owner = memory
            .try_reserve_maintenance(MemoryCategory::Persistence, PARQUET_TRANSFER_BUFFER_BYTES)?;
        let mut recovered = HashSet::new();
        let mut chunk = vec![0_u8; PARQUET_TRANSFER_BUFFER_BYTES];
        let publications = self.staging.recover_publications().await?;
        for publication in publications {
            let identity = publication.logical_identity.clone();
            if self
                .recover_publication(reconciler, publication, &mut chunk)
                .await?
            {
                recovered.insert(identity);
            }
        }
        Ok(recovered)
    }

    /// Settles one validated durable publication; returns whether it committed.
    ///
    /// `vala.file_list` is read first:
    ///
    /// - a committed set has its objects read back, then the identical
    ///   publication replays and its manifest is removed;
    /// - an absent set is discarded: its objects are unpublished, and the
    ///   claim resumes from its staged runs or retained WAL, which stayed
    ///   authoritative, and writes them again;
    /// - a partial or contradicting set fails closed, leaving the manifest
    ///   for an operator.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the publication state cannot be read or
    /// conflicts, a committed object fails verification, the replay is not
    /// known committed, or the manifest cannot be removed.
    ///
    /// # Cancellation
    ///
    /// Cancellation leaves the manifest for the next startup attempt.
    async fn recover_publication(
        &self,
        reconciler: &ScribePublicationReconciler,
        publication: RecoveredPublication,
        chunk: &mut [u8],
    ) -> Result<bool, ScribeError> {
        tracing::debug!(
            source_stream = %publication.actor_stream,
            recovery_actor = %reconciler.actor_stream,
            publication = %publication.logical_identity,
            "settling a durable Scribe publication under the active replacement fence"
        );
        match reconciler.publication_state(&publication.rows).await? {
            file_list_writer::ArtifactSetPublication::Conflict => Err(ScribeError::Internal {
                detail: "recovered Scribe publication contradicts the file list".to_owned(),
            }),
            file_list_writer::ArtifactSetPublication::Absent => {
                self.staging
                    .cleanup_publication(&publication.logical_identity)
                    .await?;
                Ok(false)
            }
            file_list_writer::ArtifactSetPublication::Committed => {
                for row in &publication.rows {
                    let identity =
                        ParquetObjectIdentity::new(row.file_path.clone()).map_err(|error| {
                            ScribeError::Internal {
                                detail: format!(
                                    "invalid recovered Scribe object identity: {error}"
                                ),
                            }
                        })?;
                    let mut sha256 = [0_u8; 32];
                    hex::decode_to_slice(&row.file_checksum, &mut sha256).map_err(|error| {
                        ScribeError::Internal {
                            detail: format!("invalid recovered Scribe checksum: {error}"),
                        }
                    })?;
                    let length =
                        u64::try_from(row.file_size).map_err(|_| ScribeError::Internal {
                            detail: "recovered Scribe object size is negative".to_owned(),
                        })?;
                    verify_published(self.objects.as_ref(), &identity, sha256, length, chunk)
                        .await
                        .map_err(|error| ScribeError::Internal {
                            detail: format!("recovered Scribe object failed verification: {error}"),
                        })?;
                }
                match reconciler.publish(&publication.rows).await {
                    ScribePublicationOutcome::Committed(_) => {
                        self.staging
                            .cleanup_publication(&publication.logical_identity)
                            .await?;
                        Ok(true)
                    }
                    ScribePublicationOutcome::KnownNotCommitted(error)
                    | ScribePublicationOutcome::UnknownCommitOutcome(error) => Err(error),
                }
            }
        }
    }
}

/// Move-owned terminal guard for one durable Scribe visibility publication.
#[derive(Debug)]
pub(crate) struct VisibilityPublishGuard {
    /// Production span retained until the durable lifecycle reaches one terminal.
    span: tracing::Span,
    /// Fallback terminal recorded when the owner is dropped before explicit completion.
    drop_outcome: &'static str,
    /// Whether an explicit terminal has already been recorded.
    terminal: bool,
}

impl VisibilityPublishGuard {
    /// Starts one production visibility publication with failure as the pre-commit fallback.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            span: tracing::info_span!(
                "bifrost.scribe.visibility.publish",
                tenant = tracing::field::Empty,
                table = tracing::field::Empty,
                shard_id = tracing::field::Empty,
                generation = tracing::field::Empty,
                outcome = tracing::field::Empty
            ),
            drop_outcome: "failed",
            terminal: false,
        }
    }

    /// Records the generation this publication persists on its span.
    ///
    /// The scrubbed tenant/table pair, shard, and member generation correlate
    /// the publication with the write trace and the durable staged member.
    pub(super) fn correlate(&self, generation: &ImmutableGeneration) {
        self.span
            .record("tenant", tracing::field::display(&generation.table_key.0));
        self.span
            .record("table", tracing::field::display(&generation.table_key.1));
        self.span.record("shard_id", generation.shard_id);
        self.span.record("generation", generation.generation_id.0);
    }

    /// Returns the publication span so persistence work runs inside it.
    pub(super) fn span(&self) -> &Span {
        &self.span
    }

    /// Changes abandonment after successful pre-commit into cancellation.
    pub(crate) fn arm_cancellation(&mut self) {
        self.drop_outcome = "cancelled";
    }

    /// Records the exact successful lifecycle terminal once.
    pub(crate) fn succeed(&mut self) {
        self.finish("success");
    }

    /// Records the exact failed lifecycle terminal once.
    pub(crate) fn fail(&mut self) {
        self.finish("failed");
    }

    /// Records the exact cancelled lifecycle terminal once.
    pub(crate) fn cancel(&mut self) {
        self.finish("cancelled");
    }

    /// Records one terminal outcome while preventing double terminalization.
    fn finish(&mut self, outcome: &'static str) {
        if !self.terminal {
            self.span.record("outcome", outcome);
            self.terminal = true;
        }
    }
}

impl Drop for VisibilityPublishGuard {
    /// Records abandonment or task cancellation before closing the production span.
    fn drop(&mut self) {
        if !self.terminal {
            self.span.record("outcome", self.drop_outcome);
            self.terminal = true;
        }
    }
}

/// Closed publication classification controlling cleanup and WAL authority.
#[derive(Debug)]
pub enum ScribePublicationOutcome {
    /// The complete artifact set committed or replayed exactly.
    Committed(file_list_writer::FileListArtifactSetOutcome),
    /// Failure occurred before the first COMMIT attempt and exact uploads may be removed.
    KnownNotCommitted(ScribeError),
    /// A COMMIT-capable transaction returned an error and all authority must be retained.
    UnknownCommitOutcome(ScribeError),
}

/// Concrete owner that retries the identical fenced full-set transaction.
#[derive(Clone)]
pub struct ScribePublicationReconciler {
    /// Existing audited operator capability used for every retry.
    operator_pool: OperatorPool,
    /// Replacement actor whose membership fence authorizes publication.
    actor_stream: StreamIdentity,
    /// Deterministic post-COMMIT response fault used by integration proofs.
    #[cfg(any(test, feature = "test-support"))]
    faults: PersistenceFaults,
}

impl ScribePublicationReconciler {
    /// Constructs the sole publication reconciler for one persistence worker.
    #[must_use]
    pub(crate) fn new(
        operator_pool: OperatorPool,
        actor_stream: StreamIdentity,
        #[cfg(any(test, feature = "test-support"))] faults: PersistenceFaults,
    ) -> Self {
        Self {
            operator_pool,
            actor_stream,
            #[cfg(any(test, feature = "test-support"))]
            faults,
        }
    }

    /// Reads every table publication revision this node has committed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the read fails.
    pub(crate) async fn node_publication_revisions(
        &self,
    ) -> Result<Vec<((wyrd_spec::DataTenantId, crate::catalog::TableRef), i64)>, ScribeError> {
        file_list_writer::node_publication_revisions(
            &self.operator_pool,
            self.actor_stream.node_id.as_uuid(),
        )
        .await
        .map_err(ScribeError::from)
    }

    /// Reports whether the test fault injector refuses the next claim
    /// retirement after its commit landed.
    ///
    /// Compiled only for tests and `test-support`; production has no injector.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fail_claim_retirement(&self, table_name: &str) -> bool {
        self.faults.take_claim_retirement(table_name)
    }

    /// Reads what `vala.file_list` already records for one full set,
    /// without writing or fencing.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the set is malformed or the read fails.
    pub(crate) async fn publication_state(
        &self,
        rows: &[file_list_writer::FileListArtifactInsert],
    ) -> Result<file_list_writer::ArtifactSetPublication, ScribeError> {
        file_list_writer::artifact_set_publication(&self.operator_pool, rows)
            .await
            .map_err(ScribeError::from)
    }

    /// Attempts or reconciles one exact full-set publication.
    ///
    /// Any error is conservatively unknown because the SQL owner crosses the
    /// COMMIT boundary internally; callers retain objects and WAL authority.
    pub(crate) async fn publish(
        &self,
        rows: &[file_list_writer::FileListArtifactInsert],
    ) -> ScribePublicationOutcome {
        #[cfg(any(test, feature = "test-support"))]
        let publication_barrier = self.faults.take_publication_barrier(rows);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(barrier) = &publication_barrier {
            barrier.pause_before_publication().await;
        }
        match file_list_writer::insert_artifact_set_fenced(
            &self.operator_pool,
            self.actor_stream,
            rows,
        )
        .await
        {
            Ok(outcome) => {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(barrier) = &publication_barrier {
                    barrier.pause_after_publication().await;
                }
                #[cfg(any(test, feature = "test-support"))]
                if self
                    .faults
                    .take_post_commit_client_error(rows.first().map_or("", |row| &row.table_name))
                {
                    return ScribePublicationOutcome::UnknownCommitOutcome(ScribeError::Internal {
                        detail: "test client lost the committed publication response".to_owned(),
                    });
                }
                ScribePublicationOutcome::Committed(outcome)
            }
            Err(error) => ScribePublicationOutcome::UnknownCommitOutcome(ScribeError::from(error)),
        }
    }
}

/// Terminalizes one automatic visibility span from persistence and shard outcomes.
///
/// This narrow deterministic join keeps the production worker's outcome mapping
/// directly testable without reproducing persistence or shard state machines.
/// Success requires both durable persistence, mailbox delivery, and a successful
/// shard acknowledgment. A dropped acknowledgment is cancellation because the
/// shard outcome is unknown.
pub(super) async fn finish_visibility_publication(
    mut visibility: VisibilityPublishGuard,
    publication_succeeded: bool,
    completion_delivered: bool,
    visibility_result: oneshot::Receiver<Result<(), String>>,
) {
    if !publication_succeeded || !completion_delivered {
        visibility.fail();
        return;
    }
    match visibility_result.await {
        Ok(Ok(())) => visibility.succeed(),
        Ok(Err(_)) => visibility.fail(),
        Err(_) => visibility.cancel(),
    }
}
