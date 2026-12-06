//! Crash-recoverable publication manifests for Scribe catalog convergence.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use uuid::Uuid;

use crate::contracts::ScribeError;
use crate::scribe::file_list_writer::FileListArtifactInsert;
use crate::scribe::promotion::ScribePublishedHotFileV1;
use crate::scribe::stream_identity::StreamIdentity;
use wyrd_spec::DataTenantId;

/// Version of the durable Scribe publication-manifest contract.
const PUBLICATION_MANIFEST_VERSION: u8 = 3;
/// Maximum durable metadata accepted during fail-closed startup recovery.
const MAX_PUBLICATION_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Durable generation/member transaction facts required for catalog reconciliation.
///
/// Rows carry each streamed object's key, length and SHA-256, so recovery
/// needs no local copy of the object.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PublicationManifest {
    /// Closed manifest format version validated before any external side effect.
    version: u8,
    /// Stable generation/member identity shared by every published object.
    logical_identity: String,
    /// Fenced actor node authorized to publish the rows.
    actor_node_id: Uuid,
    /// Fenced actor epoch authorized to publish the rows.
    actor_writer_epoch: i64,
    /// Deterministically ordered file-list rows published as one transaction.
    rows: Vec<DurableFileListRow>,
    /// The claim's metered ingress, which the publication transaction
    /// records; absent for unmetered tables and pre-metering manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<crate::usage::UsageSummary>,
}

/// Versioned staging projection of one canonical typed file-list insert.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DurableFileListRow {
    /// Durable row identity.
    id: Uuid,
    /// Tenant owning the artifact.
    data_tenant_id: DataTenantId,
    /// Logical namespace.
    namespace: String,
    /// Logical table name.
    table_name: String,
    /// Deterministic remote object key.
    file_path: String,
    /// Exact artifact bytes.
    file_size: i64,
    /// Exact represented rows.
    row_count: i64,
    /// Minimum event time.
    min_event_time: chrono::DateTime<chrono::Utc>,
    /// Maximum event time.
    max_event_time: chrono::DateTime<chrono::Utc>,
    /// Exact physical partition of the staged artifact.
    ///
    /// Stored as the wire value so the manifest carries the same identity the
    /// WAL and file-list row carry, and so recovery re-validates it.
    partition: wyrd_spec::vala::api::PhysicalPartitionWire,
    /// Producing node.
    node_id: Uuid,
    /// Producing fenced epoch.
    writer_epoch: i64,
    /// Inclusive first WAL position.
    wal_lsn_min: i64,
    /// Inclusive final WAL position.
    wal_lsn_max: i64,
    /// Contiguous artifact ordinal.
    file_ordinal: i16,
    /// Lowercase SHA-256 artifact digest.
    file_checksum: String,
    /// Iceberg-ready promotion evidence published with the row.
    ///
    /// The manifest carries it so a recovered publication commits the exact
    /// record the sealing writer derived, rather than one re-derived from an
    /// object the recovering process would have to re-read.
    promotion_record: ScribePublishedHotFileV1,
}

impl From<&FileListArtifactInsert> for DurableFileListRow {
    /// Copies one typed file-list insert into its versioned staging representation.
    ///
    /// The conversion preserves every persisted identity, fence, WAL range, and
    /// artifact checksum so recovery can reconstruct the exact SQL transaction.
    fn from(row: &FileListArtifactInsert) -> Self {
        Self {
            id: row.id,
            data_tenant_id: row.data_tenant_id,
            namespace: row.namespace.clone(),
            table_name: row.table_name.clone(),
            file_path: row.file_path.clone(),
            file_size: row.file_size,
            row_count: row.row_count,
            min_event_time: row.min_event_time,
            max_event_time: row.max_event_time,
            partition: row.partition.to_wire(),
            node_id: row.node_id,
            writer_epoch: row.writer_epoch,
            wal_lsn_min: row.wal_lsn_min,
            wal_lsn_max: row.wal_lsn_max,
            file_ordinal: row.file_ordinal,
            file_checksum: row.file_checksum.clone(),
            promotion_record: row.promotion_record.clone(),
        }
    }
}

impl TryFrom<DurableFileListRow> for FileListArtifactInsert {
    type Error = ScribeError;

    /// Restores one typed file-list insert from a validated staging row.
    ///
    /// The conversion is field-for-field and performs no normalization, leaving
    /// publication validation responsible for rejecting contradictory manifests.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the recorded partition is invalid.
    fn try_from(row: DurableFileListRow) -> Result<Self, ScribeError> {
        Ok(Self {
            id: row.id,
            data_tenant_id: row.data_tenant_id,
            namespace: row.namespace,
            table_name: row.table_name,
            file_path: row.file_path,
            file_size: row.file_size,
            row_count: row.row_count,
            min_event_time: row.min_event_time,
            max_event_time: row.max_event_time,
            partition: crate::catalog::PhysicalPartition::from_wire(&row.partition).map_err(
                |error| ScribeError::Internal {
                    detail: format!("publication manifest partition is invalid: {error}"),
                },
            )?,
            node_id: row.node_id,
            writer_epoch: row.writer_epoch,
            wal_lsn_min: row.wal_lsn_min,
            wal_lsn_max: row.wal_lsn_max,
            file_ordinal: row.file_ordinal,
            file_checksum: row.file_checksum,
            promotion_record: row.promotion_record,
        })
    }
}

/// Validated startup publication that can reconcile without replaying Arrow.
#[derive(Clone, Debug)]
pub(crate) struct RecoveredPublication {
    /// Stable generation/member identity.
    pub(crate) logical_identity: String,
    /// Fenced actor whose live membership authorizes publication.
    pub(crate) actor_stream: StreamIdentity,
    /// Exact deterministic file-list rows.
    pub(crate) rows: Vec<FileListArtifactInsert>,
    /// The claim's metered ingress, restored so recovery records it once.
    pub(crate) usage: Option<crate::usage::UsageSummary>,
}

/// Owner of Scribe's durable local publication-manifest namespace.
#[derive(Clone, Debug)]
pub(crate) struct ScribeStaging {
    /// WAL-root-relative namespace containing publication manifests.
    root: PathBuf,
}

impl ScribeStaging {
    /// Creates the manifest owner under the WAL recovery root.
    ///
    /// The namespace is not capacity-governed: a full device surfaces as the
    /// failing file operation's own IO error.
    pub(crate) fn new(wal_root: &Path) -> Self {
        Self {
            root: wal_root.join("staged"),
        }
    }

    /// Removes one exact namespace path and fsyncs the namespace.
    ///
    /// # Errors
    ///
    /// Returns an internal error for unsafe paths or a removal/fsync failure.
    async fn remove_recovered_bytes(&self, path: &Path) -> Result<(), ScribeError> {
        if path.parent() != Some(self.root.as_path()) {
            return Err(ScribeError::Internal {
                detail: "recovered stage cleanup escaped its namespace".to_owned(),
            });
        }
        remove_if_present(path).await?;
        sync_directory(&self.root).await
    }

    /// Atomically persists the complete generation/member publication transaction.
    ///
    /// The manifest is written after every object of the claim has been
    /// streamed and its remote length confirmed, and before the fenced catalog
    /// commit, so a process loss between the two reconciles without
    /// reconstructing Arrow state.
    ///
    /// # Errors
    ///
    /// Returns an internal error when publication facts contradict the
    /// generation identity or the durable atomic write/fsync sequence fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation before the final rename leaves no visible publication;
    /// cancellation after it leaves a complete manifest for startup recovery.
    pub(crate) async fn persist_publication(
        &self,
        logical_identity: &str,
        actor_stream: StreamIdentity,
        rows: &[FileListArtifactInsert],
        usage: Option<&crate::usage::UsageSummary>,
    ) -> Result<(), ScribeError> {
        validate_publication(logical_identity, actor_stream, rows)?;
        let manifest = PublicationManifest {
            version: PUBLICATION_MANIFEST_VERSION,
            logical_identity: logical_identity.to_owned(),
            actor_node_id: actor_stream.node_id.as_uuid(),
            actor_writer_epoch: actor_stream.writer_epoch.as_i64(),
            rows: rows.iter().map(DurableFileListRow::from).collect(),
            usage: usage.cloned(),
        };
        let final_path = self
            .root
            .join(format!("{logical_identity}.publication.json"));
        let temporary_path = self
            .root
            .join(format!("{logical_identity}.publication.tmp"));
        let manifest_bytes =
            serde_json::to_vec(&manifest).map_err(|error| ScribeError::Internal {
                detail: format!("encode Scribe publication manifest: {error}"),
            })?;
        let manifest_len =
            u64::try_from(manifest_bytes.len()).map_err(|_| ScribeError::Internal {
                detail: "Scribe publication manifest length overflow".to_owned(),
            })?;
        if manifest_len > MAX_PUBLICATION_MANIFEST_BYTES {
            return Err(ScribeError::Internal {
                detail: "Scribe publication manifest exceeds recovery bound".to_owned(),
            });
        }
        match tokio::fs::metadata(&final_path).await {
            Ok(_) => {
                let retained = read_bounded_publication_manifest(&final_path).await?;
                if retained == manifest_bytes {
                    return Ok(());
                }
                return Err(ScribeError::Internal {
                    detail: format!(
                        "Scribe publication manifest identity contradiction for {logical_identity} (retained {} bytes, produced {} bytes)",
                        retained.len(),
                        manifest_bytes.len()
                    ),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(stage_io("stat Scribe publication manifest")(error)),
        }
        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(stage_io("create Scribe publication namespace"))?;
        write_bytes_fsynced(&temporary_path, &manifest_bytes).await?;
        sync_directory(&self.root).await?;
        tokio::fs::rename(&temporary_path, &final_path)
            .await
            .map_err(stage_io("publish Scribe generation manifest"))?;
        sync_directory(&self.root).await
    }

    /// Loads and validates every durable publication before startup readiness.
    ///
    /// Any other file in the namespace (an interrupted manifest write, or a
    /// local object copy, attempt manifest or winner marker left by an older
    /// release) is unreferenced and removed.
    ///
    /// # Errors
    ///
    /// Returns an internal error for an unknown version, malformed JSON,
    /// unsafe identity, or contradictory row, ordinal or actor-fence facts.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops the scan; every removal is idempotent and the full
    /// validation pass is safe to retry.
    pub(crate) async fn recover_publications(
        &self,
    ) -> Result<Vec<RecoveredPublication>, ScribeError> {
        let mut recovered = Vec::new();
        let mut entries = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(recovered),
            Err(error) => return Err(stage_io("scan publication manifests")(error)),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(stage_io("scan publication manifest entry"))?
        {
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".publication.json"))
            {
                self.remove_recovered_bytes(&path).await?;
                continue;
            }
            let bytes = read_bounded_publication_manifest(&path).await?;
            let manifest: PublicationManifest =
                serde_json::from_slice(&bytes).map_err(|error| ScribeError::Internal {
                    detail: format!("decode Scribe publication manifest: {error}"),
                })?;
            if manifest.version != PUBLICATION_MANIFEST_VERSION {
                return Err(ScribeError::Internal {
                    detail: "unsupported Scribe publication manifest version".to_owned(),
                });
            }
            let actor_stream = StreamIdentity::new(
                crate::scribe::stream_identity::NodeId::new(manifest.actor_node_id),
                crate::scribe::stream_identity::WriterEpoch::new(manifest.actor_writer_epoch),
            );
            let rows = manifest
                .rows
                .into_iter()
                .map(FileListArtifactInsert::try_from)
                .collect::<Result<Vec<_>, _>>()?;
            validate_publication(&manifest.logical_identity, actor_stream, &rows)?;
            recovered.push(RecoveredPublication {
                logical_identity: manifest.logical_identity,
                actor_stream,
                rows,
                usage: manifest.usage,
            });
        }
        recovered.sort_by(|left, right| left.logical_identity.cmp(&right.logical_identity));
        Ok(recovered)
    }

    /// Removes a converged generation/member publication manifest.
    ///
    /// # Errors
    ///
    /// Returns an internal error when exact removal or parent fsync fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation may occur after removal but before the directory fsync. A
    /// retry is idempotent and re-establishes the durable namespace boundary.
    pub(crate) async fn cleanup_publication(
        &self,
        logical_identity: &str,
    ) -> Result<(), ScribeError> {
        if !safe_component(logical_identity) {
            return Err(ScribeError::Internal {
                detail: "unsafe Scribe publication cleanup identity".to_owned(),
            });
        }
        self.remove_recovered_bytes(
            &self
                .root
                .join(format!("{logical_identity}.publication.json")),
        )
        .await
    }
}

/// Reads one publication manifest without permitting unbounded startup allocation.
///
/// # Errors
///
/// Returns an internal error when the file cannot be opened or read, or when
/// its bytes exceed [`MAX_PUBLICATION_MANIFEST_BYTES`].
///
/// # Cancellation
///
/// Cancellation abandons only the in-memory read buffer and leaves the durable
/// manifest unchanged for a later recovery attempt.
async fn read_bounded_publication_manifest(path: &Path) -> Result<Vec<u8>, ScribeError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(stage_io("open publication manifest"))?;
    let mut bytes = Vec::new();
    file.take(MAX_PUBLICATION_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(stage_io("read publication manifest"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_PUBLICATION_MANIFEST_BYTES {
        return Err(ScribeError::Internal {
            detail: "Scribe publication manifest exceeds recovery bound".to_owned(),
        });
    }
    Ok(bytes)
}

/// Validates one generation/member transaction without performing IO.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the publication is empty, uses an
/// unsafe identity, exceeds the durable ordinal range, or crosses generation,
/// member, or actor-fence identity.
fn validate_publication(
    logical_identity: &str,
    actor_stream: StreamIdentity,
    rows: &[FileListArtifactInsert],
) -> Result<(), ScribeError> {
    if !safe_component(logical_identity) || rows.is_empty() {
        return Err(ScribeError::Internal {
            detail: "incomplete Scribe generation publication manifest".to_owned(),
        });
    }
    for (ordinal, row) in rows.iter().enumerate() {
        let expected_ordinal = i16::try_from(ordinal).map_err(|_| ScribeError::Internal {
            detail: "Scribe publication ordinal exceeds durable range".to_owned(),
        })?;
        let contradiction = if row.file_ordinal != expected_ordinal {
            Some("file ordinal")
        } else if row.node_id != actor_stream.node_id.as_uuid() {
            Some("node identity")
        } else if row.writer_epoch != actor_stream.writer_epoch.as_i64() {
            Some("writer epoch")
        } else {
            None
        };
        if let Some(field) = contradiction {
            return Err(ScribeError::Internal {
                detail: format!(
                    "Scribe publication manifest identity contradiction: {field} for {logical_identity}"
                ),
            });
        }
    }
    let first = &rows[0];
    if rows.iter().any(|row| {
        row.data_tenant_id != first.data_tenant_id
            || row.namespace != first.namespace
            || row.table_name != first.table_name
            || row.node_id != first.node_id
            || row.writer_epoch != first.writer_epoch
            || row.wal_lsn_min != first.wal_lsn_min
            || row.wal_lsn_max != first.wal_lsn_max
    }) {
        return Err(ScribeError::Internal {
            detail: "Scribe publication manifest crosses generation/member identity".to_owned(),
        });
    }
    Ok(())
}

/// Writes and fsyncs one already bounded manifest representation.
///
/// # Errors
///
/// Returns an internal error when creation, writing, or fsync fails.
///
/// # Cancellation
///
/// Cancellation may leave a partial file; startup classification reconciles
/// the exact path.
async fn write_bytes_fsynced(path: &Path, bytes: &[u8]) -> Result<(), ScribeError> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(stage_io("create publication manifest"))?;
    file.write_all(bytes)
        .await
        .map_err(stage_io("write publication manifest"))?;
    file.sync_all()
        .await
        .map_err(stage_io("fsync publication manifest"))
}

/// Fsyncs the staging directory after a namespace mutation.
///
/// # Errors
///
/// Returns an internal error when the directory cannot be opened or fsynced.
///
/// # Cancellation
///
/// Cancellation leaves the preceding namespace mutation potentially
/// non-durable; callers must retry before advancing the workflow boundary.
async fn sync_directory(path: &Path) -> Result<(), ScribeError> {
    tokio::fs::File::open(path)
        .await
        .map_err(stage_io("open stage directory"))?
        .sync_all()
        .await
        .map_err(stage_io("fsync stage directory"))
}

/// Removes one exact local attempt path while accepting restart-idempotent absence.
///
/// # Errors
///
/// Returns an internal error for removal failures other than an absent path.
///
/// # Cancellation
///
/// Cancellation leaves the path either present or absent; repeating the exact
/// removal is safe in both states.
async fn remove_if_present(path: &Path) -> Result<(), ScribeError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(stage_io("remove exact local stage")(error)),
    }
}

/// Rejects path separators and normalization components in local stage identity.
fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains(['/', '\\'])
        && !value.chars().any(char::is_control)
}

/// Converts one local staging IO failure into the crate error boundary.
fn stage_io(operation: &'static str) -> impl FnOnce(std::io::Error) -> ScribeError {
    move |error| ScribeError::Internal {
        detail: format!("{operation}: {error}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {

    /// Builds one publication record standing for a fixture object.
    ///
    /// The manifest round-trip only needs a record that encodes and compares
    /// exactly, so the metrics are the empty projection of a one-row object
    /// rather than a footer-derived one.
    pub(crate) fn fixture_promotion_record(
        tenant: DataTenantId,
        object_key: &str,
        checksum: &str,
        file_size: u64,
        partition: crate::catalog::layout::TimePartition,
        file_list_id: Uuid,
    ) -> ScribePublishedHotFileV1 {
        ScribePublishedHotFileV1::from_metrics(
            &crate::scribe::promotion::PublishedHotFileIdentity {
                data_tenant_id: tenant.as_uuid(),
                namespace: "bifrost.traces",
                table_name: "spans",
                file_list_id,
                object_key,
                file_checksum: checksum,
                partition: &crate::catalog::PhysicalPartition::from(partition),
                schema_fingerprint: "00".repeat(32),
                sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                table_version: wyrd_spec::vala::ids::TableVersion::INITIAL,
            },
            crate::scribe::promotion::ScribeDataFileV1 {
                record_count: 1,
                file_size_in_bytes: file_size,
                column_sizes: std::collections::BTreeMap::new(),
                value_counts: std::collections::BTreeMap::new(),
                null_value_counts: std::collections::BTreeMap::new(),
                nan_value_counts: std::collections::BTreeMap::new(),
                lower_bounds: std::collections::BTreeMap::new(),
                upper_bounds: std::collections::BTreeMap::new(),
                split_offsets: Some(vec![4]),
            },
        )
    }
    use sha2::{Digest as _, Sha256};

    use super::*;

    /// Proves restart loads a typed publication transaction without Arrow replay.
    ///
    /// # Panics
    ///
    /// Panics when persisting or recovering the manifest fails, recovery does
    /// not return exactly the one publication with its writer stream and object
    /// key, or an unreferenced namespace file survives recovery.
    #[tokio::test]
    async fn publication_manifest_recovers_rows_and_source_fence_fail_closed() {
        let directory = tempfile::tempdir().expect("stage root");
        let content = b"durable publication candidate";
        let staging = ScribeStaging::new(directory.path());
        let object_key = "tenant/table/generation.parquet";
        let digest: [u8; 32] = Sha256::digest(content).into();
        let node_id = Uuid::now_v7();
        let actor = StreamIdentity::new(
            crate::scribe::stream_identity::NodeId::new(node_id),
            crate::scribe::stream_identity::WriterEpoch::new(11),
        );
        let tenant = DataTenantId::new_v7();
        let now = chrono::Utc::now();
        let row_id = Uuid::now_v7();
        let rows = vec![FileListArtifactInsert {
            id: row_id,
            data_tenant_id: tenant,
            namespace: "bifrost.traces".to_owned(),
            table_name: "spans".to_owned(),
            file_path: object_key.to_owned(),
            file_size: i64::try_from(content.len()).expect("fixture length"),
            row_count: 1,
            min_event_time: now,
            max_event_time: now,
            partition: crate::catalog::TimeGranularity::Hour
                .bucket(now)
                .expect("fixture instant buckets")
                .into(),
            node_id,
            writer_epoch: 11,
            wal_lsn_min: 1,
            wal_lsn_max: 2,
            file_ordinal: 0,
            file_checksum: hex::encode(digest),
            promotion_record: fixture_promotion_record(
                tenant,
                object_key,
                &hex::encode(digest),
                content.len() as u64,
                crate::catalog::TimeGranularity::Hour
                    .bucket(now)
                    .expect("fixture instant buckets"),
                row_id,
            ),
        }];
        staging
            .persist_publication("generation-7", actor, &rows, None)
            .await
            .expect("publication manifest");
        let legacy_copy = staging.root.join("generation-7-artifact-0.winner");
        tokio::fs::write(&legacy_copy, b"older release")
            .await
            .expect("legacy namespace file");

        let recovered = staging
            .recover_publications()
            .await
            .expect("publication recovery");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].actor_stream, actor);
        assert_eq!(recovered[0].rows[0].file_path, object_key);
        assert!(!legacy_copy.exists(), "unreferenced namespace file removed");
    }
}
