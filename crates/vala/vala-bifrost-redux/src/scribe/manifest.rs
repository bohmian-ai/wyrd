//! WAL manifest — atomic per-seal-key `sealed_lsn` tracking for one shard lane.
//!
//! Each shard lane's WAL directory holds its own manifest recording, per
//! seal-key, an LSN at or below which every record that lane wrote is durable
//! elsewhere (`sealed_lsn`). Staging does not write it: a staged member's own
//! record carries its WAL range, and that range is folded in only when the
//! record is about to be removed and once at startup, before replay reads the
//! manifest. Replay retirements fold theirs in before their segments retire.
//! Replay skips that lane's WAL records at or below this watermark.
//! Written atomically via write-fsync-rename-fsync-parent.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::contracts::ScribeError;
use crate::scribe::seal_key::SealKey;
use crate::scribe::stream_identity::StreamIdentity;
use crate::scribe::wal::WalLsn;

/// WAL manifest — per-seal-key sealed watermark and stream identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Stream identity for this WAL lifetime.
    pub stream_identity: ManifestStreamIdentity,
    /// Per-seal-key sealed LSN watermark.
    ///
    /// Key is the seal-key path component string; value is the highest LSN
    /// fully committed to `file_list` for that key.
    pub sealed_lsn: HashMap<String, u64>,
    /// Highest segment sequence of a contiguous closed-segment prefix whose
    /// every record is staged or published, or `None` before the first.
    ///
    /// Only the WAL writer raises it, after the last owner of each segment in
    /// the prefix released it and before any of those files is deleted, so a
    /// batch receipt whose COMMIT segment is at or below it no longer guards
    /// WAL-dependent data.
    #[serde(default)]
    pub safe_segment: Option<u64>,
}

/// Serializable stream identity (manifest carries `node_id` as hex UUID string).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestStreamIdentity {
    /// Node ID as hex UUID string.
    pub node_id: String,
    /// Writer epoch from `vala.cluster_nodes.fencing_token`.
    pub writer_epoch: i64,
}

impl From<StreamIdentity> for ManifestStreamIdentity {
    fn from(identity: StreamIdentity) -> Self {
        Self {
            node_id: identity.node_id.to_string(),
            writer_epoch: identity.writer_epoch.as_i64(),
        }
    }
}

impl Manifest {
    /// Create a new manifest with the given stream identity.
    #[must_use]
    pub fn new(stream_identity: StreamIdentity) -> Self {
        Self {
            stream_identity: stream_identity.into(),
            sealed_lsn: HashMap::new(),
            safe_segment: None,
        }
    }

    /// Update the sealed LSN for the given seal-key.
    pub fn update_sealed_lsn(&mut self, seal_key: &SealKey, lsn: WalLsn) {
        self.sealed_lsn
            .entry(seal_key.to_string())
            .and_modify(|current| *current = (*current).max(lsn.as_u64()))
            .or_insert(lsn.as_u64());
    }

    /// Get the sealed LSN for the given seal-key, or `None` if not present.
    #[must_use]
    pub fn get_sealed_lsn(&self, seal_key: &SealKey) -> Option<WalLsn> {
        self.sealed_lsn
            .get(&seal_key.to_string())
            .map(|&lsn| WalLsn::new(lsn))
    }

    /// Serialize the manifest to JSON bytes.
    pub fn serialize(&self) -> Result<Vec<u8>, ScribeError> {
        serde_json::to_vec_pretty(self).map_err(|e| ScribeError::Internal {
            detail: format!("failed to serialize manifest: {e}"),
        })
    }

    /// Deserialize a manifest from JSON bytes.
    pub fn deserialize(bytes: &[u8]) -> Result<Self, ScribeError> {
        serde_json::from_slice(bytes).map_err(|e| ScribeError::Internal {
            detail: format!("failed to deserialize manifest: {e}"),
        })
    }
}

/// Write the manifest atomically to the given path.
///
/// Implements the write-fsync-rename-fsync-parent pattern:
/// 1. Write to `manifest.tmp`
/// 2. fsync `manifest.tmp`
/// 3. Rename `manifest.tmp` → `manifest`
/// 4. fsync parent directory
///
/// # Errors
/// Returns [`ScribeError::Internal`] if any filesystem operation fails.
pub fn write_atomic(path: impl AsRef<Path>, manifest: &Manifest) -> Result<(), ScribeError> {
    let path = path.as_ref();
    let tmp_path = path.with_file_name("manifest.tmp");

    let bytes = manifest.serialize()?;

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)
        .map_err(|e| ScribeError::Internal {
            detail: format!("failed to create manifest temp file: {e}"),
        })?;

    file.write_all(&bytes).map_err(|e| ScribeError::Internal {
        detail: format!("failed to write manifest temp file: {e}"),
    })?;

    file.sync_all().map_err(|e| ScribeError::Internal {
        detail: format!("failed to fsync manifest temp file: {e}"),
    })?;

    drop(file);

    std::fs::rename(&tmp_path, path).map_err(|e| ScribeError::Internal {
        detail: format!("failed to rename manifest temp file: {e}"),
    })?;

    if let Some(parent) = path.parent() {
        let parent_file = File::open(parent).map_err(|e| ScribeError::Internal {
            detail: format!("failed to open manifest parent dir: {e}"),
        })?;
        parent_file.sync_all().map_err(|e| ScribeError::Internal {
            detail: format!("failed to fsync manifest parent dir: {e}"),
        })?;
    }

    Ok(())
}

/// One lock per manifest path, so two advances of one shard manifest never
/// lose each other's watermark while different shards' manifests advance in
/// parallel.
///
/// Staging and the WAL frontier both derive a shard's manifest path from the
/// same WAL root, so they key the same entry. Entries are never removed: a
/// process writes one manifest per shard of each stream it replays or owns.
static ADVANCE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// Returns the read-modify-write lock for one manifest path.
///
/// The map lock is held only to find or insert the entry, never across IO.
fn advance_lock(path: &Path) -> Arc<Mutex<()>> {
    // Both locks guard no data a panic can leave half-updated, so a poisoned
    // lock is still usable.
    let mut locks = ADVANCE_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(locks.entry(path.to_path_buf()).or_default())
}

/// Raises one shard manifest's watermarks, never lowering any, and writes it
/// atomically.
///
/// Callers fold a durable fact (a staged record, a replay retirement) into
/// the manifest before they remove the evidence that implied it. A manifest
/// whose stream directory is absent has no WAL left to suppress, so nothing
/// is written. The shard directory is created when missing: every shard's
/// records share one WAL lane, so a shard's manifest can be the only file in
/// its directory.
///
/// # Errors
/// Returns [`ScribeError::Internal`] when the shard directory cannot be
/// created, or the manifest cannot be read, parsed, or atomically replaced.
pub fn advance(
    path: &Path,
    stream: StreamIdentity,
    watermarks: impl IntoIterator<Item = (SealKey, WalLsn)>,
) -> Result<(), ScribeError> {
    let Some(shard_dir) = path.parent() else {
        return Ok(());
    };
    if shard_dir
        .parent()
        .is_some_and(|stream_dir| !stream_dir.exists())
    {
        return Ok(());
    }
    if !shard_dir.exists() {
        std::fs::create_dir_all(shard_dir)
            .and_then(|()| match shard_dir.parent() {
                Some(stream_dir) => File::open(stream_dir)?.sync_all(),
                None => Ok(()),
            })
            .map_err(|error| ScribeError::Internal {
                detail: format!("failed to create shard manifest directory: {error}"),
            })?;
    }
    let lock = advance_lock(path);
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let mut manifest = read_manifest(path)?.unwrap_or_else(|| Manifest::new(stream));
    for (seal_key, lsn) in watermarks {
        manifest.update_sealed_lsn(&seal_key, lsn);
    }
    write_atomic(path, &manifest)
}

/// Raises one shard manifest's safe segment frontier, never lowering it, and
/// writes it atomically.
///
/// The WAL writer calls this before deleting any segment the new frontier
/// covers, so a missing segment at or below it is never an unexplained gap.
///
/// # Errors
/// Returns [`ScribeError::Internal`] when the manifest cannot be read, parsed,
/// or atomically replaced.
pub fn advance_safe_segment(
    path: &Path,
    stream: StreamIdentity,
    segment: u64,
) -> Result<(), ScribeError> {
    let lock = advance_lock(path);
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let mut manifest = read_manifest(path)?.unwrap_or_else(|| Manifest::new(stream));
    manifest.safe_segment = Some(
        manifest
            .safe_segment
            .map_or(segment, |safe| safe.max(segment)),
    );
    write_atomic(path, &manifest)
}

/// Read the manifest from the given path.
///
/// Returns `None` if the file does not exist.
///
/// # Errors
/// Returns [`ScribeError::Internal`] if the file exists but cannot be read or parsed.
pub fn read_manifest(path: impl AsRef<Path>) -> Result<Option<Manifest>, ScribeError> {
    let path = path.as_ref();

    if !path.exists() {
        return Ok(None);
    }

    let mut file = File::open(path).map_err(|e| ScribeError::Internal {
        detail: format!("failed to open manifest file: {e}"),
    })?;

    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| ScribeError::Internal {
            detail: format!("failed to read manifest file: {e}"),
        })?;

    let manifest = Manifest::deserialize(&bytes)?;

    Ok(Some(manifest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::TableRef;

    use crate::namespaces::BifrostNamespace;
    use crate::scribe::stream_identity::{NodeId, WriterEpoch};

    use tempfile::TempDir;

    /// A manifest advance holds only its own path's lock: while one shard's
    /// manifest is mid-write another shard's advances, and a second advance
    /// of the held manifest waits until the first finishes.
    ///
    /// # Panics
    ///
    /// Panics if the other shard's advance waits on the held manifest, or
    /// the same-path advance finishes while the first still holds it.
    #[test]
    fn manifest_advances_exclude_only_their_own_path() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        let root = TempDir::new().expect("WAL root");
        let manifest = |shard: &str| {
            let directory = root.path().join(shard);
            std::fs::create_dir_all(&directory).expect("shard directory");
            directory.join("manifest")
        };
        let (held, other) = (manifest("shard-00"), manifest("shard-01"));
        let stream = StreamIdentity::new(NodeId::generate(), WriterEpoch::new(1));
        let advance_in_thread = |path: PathBuf, segment| {
            let (done, finished) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                done.send(advance_safe_segment(&path, stream, segment))
                    .expect("test waits for the advance");
            });
            finished
        };

        let lock = advance_lock(&held);
        let guard = lock.lock().expect("manifest lock");
        advance_in_thread(other.clone(), 4)
            .recv_timeout(BOUND)
            .expect("another shard's manifest advances while one is held")
            .expect("the advance writes");
        let same_path = advance_in_thread(held.clone(), 7);
        assert!(
            same_path
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "a second advance of the held manifest waits for the first"
        );

        drop(guard);
        same_path
            .recv_timeout(BOUND)
            .expect("the same-path advance finishes once released")
            .expect("the advance writes");
        let safe = |path: &Path| {
            read_manifest(path)
                .expect("manifest")
                .expect("written")
                .safe_segment
        };
        assert_eq!(safe(&other), Some(4));
        assert_eq!(safe(&held), Some(7));
    }

    #[test]
    fn manifest_roundtrip() {
        let node_id = NodeId::generate();
        let writer_epoch = WriterEpoch::new(42);
        let identity = StreamIdentity::new(node_id, writer_epoch);

        let mut manifest = Manifest::new(identity);

        let tenant = crate::test_support::tenant();
        let table = TableRef::new(BifrostNamespace::Bifrost, "events");
        let day = crate::test_support::day_partition(2026, 7, 14);
        let seal_key = SealKey::new(tenant, table, day);

        manifest.update_sealed_lsn(&seal_key, WalLsn::new(100));

        let bytes = manifest.serialize().expect("serialize");
        let decoded = Manifest::deserialize(&bytes).expect("deserialize");

        assert_eq!(
            decoded.stream_identity.writer_epoch,
            manifest.stream_identity.writer_epoch
        );
        assert_eq!(decoded.get_sealed_lsn(&seal_key), Some(WalLsn::new(100)));
    }

    #[test]
    fn manifest_watermark_never_regresses() {
        let identity = StreamIdentity::new(NodeId::generate(), WriterEpoch::new(42));
        let mut manifest = Manifest::new(identity);
        let seal_key = SealKey::new(
            crate::test_support::tenant(),
            TableRef::new(BifrostNamespace::Bifrost, "events"),
            crate::test_support::day_partition(2026, 7, 14),
        );

        manifest.update_sealed_lsn(&seal_key, WalLsn::new(100));
        manifest.update_sealed_lsn(&seal_key, WalLsn::new(50));

        assert_eq!(manifest.get_sealed_lsn(&seal_key), Some(WalLsn::new(100)));
    }

    #[test]
    fn wal_manifest_replace_is_atomic_across_crash() {
        let temp_dir = TempDir::new().expect("temp dir");
        let manifest_path = temp_dir.path().join("manifest");

        let node_id = NodeId::generate();
        let identity = StreamIdentity::new(node_id, WriterEpoch::new(1));

        let mut manifest1 = Manifest::new(identity);
        let tenant = crate::test_support::tenant();
        let table = TableRef::new(BifrostNamespace::Bifrost, "events");
        let day = crate::test_support::day_partition(2026, 7, 14);
        let seal_key = SealKey::new(tenant, table, day);

        manifest1.update_sealed_lsn(&seal_key, WalLsn::new(50));

        write_atomic(&manifest_path, &manifest1).expect("write first");

        let mut manifest2 = Manifest::new(identity);
        manifest2.update_sealed_lsn(&seal_key, WalLsn::new(100));

        write_atomic(&manifest_path, &manifest2).expect("write second");

        let loaded = read_manifest(&manifest_path)
            .expect("read")
            .expect("exists");
        assert_eq!(loaded.get_sealed_lsn(&seal_key), Some(WalLsn::new(100)));
    }
}
