//! Concrete WAL/manifest crash-seam coverage for Scribe persistence.

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::scribe::manifest::{Manifest, read_manifest, write_atomic};
use crate::scribe::replay::{replay_wal_directory, replay_wal_directory_stream};
use crate::scribe::seal_key::SealKey;
use crate::scribe::stream_identity::{NodeId, StreamIdentity, WriterEpoch};
use crate::scribe::wal::{WalConfig, WalLsn, WalRecord, WalWriter};
use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::writer::StreamWriter;
use arrow::record_batch::RecordBatch;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use tempfile::TempDir;
use uuid::Uuid;
use wyrd_spec::ids::DataTenantId;

/// Encode one deterministic WAL replay batch.
///
/// # Panics
/// Panics when the static Arrow fixture cannot be encoded.
fn data_bytes(value: i64) -> Vec<u8> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(Int64Array::from(vec![value]))],
    )
    .expect("test batch");
    let mut bytes = Vec::new();
    let mut writer = StreamWriter::try_new(&mut bytes, &schema).expect("IPC writer");
    writer.write(&batch).expect("IPC batch");
    writer.finish().expect("IPC finish");
    bytes
}

/// Build the stable seal scope shared by crash-recovery cases.
fn key() -> SealKey {
    SealKey::new(
        DataTenantId::new_v7(),
        TableRef::new(BifrostNamespace::Bifrost, "scribe_crash"),
        crate::test_support::day_partition(2026, 7, 24),
    )
}

#[test]
/// A torn suffix is truncated while every acknowledged prefix record replays.
fn torn_wal_tail_is_truncated_and_prior_records_replay() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let node = NodeId::new(Uuid::now_v7());
    let writer = WalWriter::new(temp_dir.path(), *node.as_bytes(), 1, WalConfig::default())
        .expect("WAL writer");
    let key = key();
    writer
        .append_and_commit_for_replay_test(&key, [1_u8; 16], &data_bytes(1))
        .expect("append");
    // Every shard appends to the volume's one lane, `shard-00`.
    let path = temp_dir
        .path()
        .join(node.as_uuid().simple().to_string())
        .join("1")
        .join("shard-00")
        .join("0.wal");
    let valid_len = std::fs::metadata(&path).expect("WAL metadata").len();
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open WAL tail");
    file.write_all(&[0xff; 13]).expect("torn bytes");
    file.sync_all().expect("sync torn bytes");

    let replayed = replay_wal_directory(temp_dir.path()).expect("replay torn tail");
    assert_eq!(replayed.len(), 1);
    assert_eq!(
        std::fs::metadata(path).expect("WAL metadata").len(),
        valid_len
    );
}

#[test]
/// A partial frame never becomes an acknowledged replay record.
fn partial_frame_leaves_only_the_prior_acknowledged_prefix() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let node = NodeId::new(Uuid::now_v7());
    let writer = WalWriter::new(temp_dir.path(), *node.as_bytes(), 1, WalConfig::default())
        .expect("WAL writer");
    let key = key();
    writer
        .append_and_commit_for_replay_test(&key, [1_u8; 16], &data_bytes(1))
        .expect("acknowledged prefix append");
    // Every shard appends to the volume's one lane, `shard-00`.
    let path = temp_dir
        .path()
        .join(node.as_uuid().simple().to_string())
        .join("1")
        .join("shard-00")
        .join("0.wal");
    let valid_len = std::fs::metadata(&path).expect("WAL metadata").len();
    let partial = WalRecord::new(WalLsn::new(2), 2, [2_u8; 16], vec![1, 2, 3]).encode(0);
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open WAL tail");
    file.write_all(&partial[..partial.len() / 2])
        .expect("partial WAL frame");
    file.sync_all().expect("sync partial WAL frame");

    let replayed = replay_wal_directory(temp_dir.path()).expect("replay partial frame");
    assert_eq!(replayed[&key.canonical_key()].data_records.len(), 1);
    assert_eq!(
        std::fs::metadata(path).expect("WAL metadata").len(),
        valid_len,
        "unacknowledged partial frame must be truncated"
    );
}

#[test]
/// Segment rotation preserves every complete acknowledged record.
fn segment_roll_keeps_all_complete_records_replayable() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let node = NodeId::new(Uuid::now_v7());
    let writer = WalWriter::new(
        temp_dir.path(),
        *node.as_bytes(),
        1,
        WalConfig::new(256).expect("small segment config"),
    )
    .expect("WAL writer");
    let key = key();
    for value in 0_u8..4 {
        writer
            .append_and_commit_for_replay_test(&key, [value; 16], &data_bytes(i64::from(value)))
            .expect("append");
    }
    let replayed = replay_wal_directory(temp_dir.path()).expect("replay rolled segments");
    assert_eq!(replayed[&key.canonical_key()].data_records.len(), 4);
}

#[test]
/// A crashed temporary manifest replacement cannot supersede the atomic owner.
fn atomic_manifest_ignores_a_crashed_temporary_replacement() {
    let temp_dir = TempDir::new().expect("manifest directory");
    let identity = StreamIdentity::new(NodeId::new(Uuid::now_v7()), WriterEpoch::new(1));
    let path = temp_dir.path().join("manifest");
    write_atomic(&path, &Manifest::new(identity)).expect("manifest write");
    std::fs::write(path.with_extension("tmp"), b"partial manifest").expect("partial temp");
    let restored = read_manifest(&path)
        .expect("manifest read")
        .expect("manifest");
    assert_eq!(restored.stream_identity.writer_epoch, 1);
}

#[test]
/// One seal key's batches recorded on several shard lanes each replay back to
/// their recorded lane.
///
/// A key's batches all route to one lane, but after a shard-count change its
/// earlier batches sit on the lanes the old count routed them to. After a
/// crash the WAL records carry the original shard lane (`shard_id` field).
/// Replay must dispatch each replayed state by its recorded `shard_id`, not by
/// a freshly computed route, so that per-shard `synced_not_inserted` and
/// pending-FIFO dedup state rebuilds where the original writes lived.
///
/// This test proves that invariant at the WAL layer: one seal key written
/// under sixteen recorded lanes produces [`ReplayedSealKey`] entries that
/// carry those `shard_id`s and contain no duplicate rows.
fn replay_restores_multi_shard_seal_key_to_recorded_lanes() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let node = NodeId::new(Uuid::now_v7());
    let writer = WalWriter::new(temp_dir.path(), *node.as_bytes(), 1, WalConfig::default())
        .expect("WAL writer");
    let key = key();

    let written_shards: std::collections::HashSet<u8> = (0_u8..=15_u8).collect();
    for &shard in &written_shards {
        writer
            .append_and_commit_on_shard_for_replay_test(
                &key,
                shard,
                [shard; 16],
                &data_bytes(i64::from(shard)),
            )
            .expect("append");
    }

    // Replay using the streaming API so each shard's accumulator is visible
    // before merging.  Each emitted ReplayChunk covers one bounded batch of
    // states; states within a chunk are keyed by seal-key path and carry the
    // shard_id from their WAL segment header.
    let mut all_states: Vec<crate::scribe::replay::ReplayedSealKey> = Vec::new();
    replay_wal_directory_stream(temp_dir.path(), |chunk| {
        for state in chunk.states.into_values() {
            all_states.push(state);
        }
        Ok(())
    })
    .expect("replay");

    // Every emitted state must carry a shard_id that belongs to the set of
    // shards actually used during the write phase.  This is the guarantee
    // execution_lanes.rs relies on: `shard_senders[state.shard_id]` always
    // resolves to the lane that holds the per-shard dedup index.
    assert!(
        !all_states.is_empty(),
        "replay must produce at least one state"
    );
    let replayed_shards: std::collections::HashSet<u8> =
        all_states.iter().map(|s| s.shard_id).collect();
    assert_eq!(
        replayed_shards, written_shards,
        "every replayed state keeps the lane it was recorded on"
    );

    // The total row count across all replayed states must equal the 16 appended
    // rows — no double-insert and no lane collapse.
    let total_records: usize = all_states.iter().map(|s| s.data_records.len()).sum();
    assert_eq!(
        total_records, 16,
        "replay must recover exactly 16 data records (one per appended batch), \
         got {total_records}"
    );
}

/// Writes one acknowledged batch, then `tail` as the bytes a crashed group
/// fsync left behind it.
///
/// Returns the segment path, its length before the tail, and the batch's
/// COMMIT LSN, the newest fence the batch's acknowledgement committed.
///
/// # Panics
///
/// Panics when the WAL fixture cannot be written or read back.
fn acknowledged_prefix_then(
    temp_dir: &TempDir,
    key: &SealKey,
    tail: &[u8],
) -> (std::path::PathBuf, u64, WalLsn) {
    let node = NodeId::new(Uuid::now_v7());
    let writer = WalWriter::new(temp_dir.path(), *node.as_bytes(), 1, WalConfig::default())
        .expect("WAL writer");
    writer
        .append_and_commit_for_replay_test(key, [1_u8; 16], &data_bytes(1))
        .expect("acknowledged append");
    let reader = crate::scribe::wal::WalReader::open_directory_unfiltered(temp_dir.path())
        .expect("WAL reader");
    let commit = reader
        .read_all_records()
        .expect("acknowledged records")
        .last()
        .expect("the batch's COMMIT")
        .lsn;
    let path = temp_dir
        .path()
        .join(node.as_uuid().simple().to_string())
        .join("1")
        .join("shard-00")
        .join("0.wal");
    let valid_len = std::fs::metadata(&path).expect("WAL metadata").len();
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open WAL tail");
    file.write_all(tail).expect("crashed group bytes");
    file.sync_all().expect("sync crashed group bytes");
    (path, valid_len, commit)
}

/// Replays `temp_dir` with `fences` as the acknowledgement authority and
/// returns the reconstructed seal-key states.
///
/// # Errors
///
/// Returns the replay's refusal.
fn replay_with_fences(
    temp_dir: &TempDir,
    fences: Option<crate::scribe::wal::FenceLookup<'_>>,
) -> Result<usize, crate::contracts::ScribeError> {
    let mut states = 0;
    crate::scribe::replay::replay_wal_directory_stream_accounted(
        temp_dir.path(),
        None,
        None,
        None,
        None,
        fences,
        |chunk| {
            states += chunk.states.len();
            Ok(crate::scribe::replay::ReplayChunkSettlement {
                identity_memory: None,
            })
        },
    )?;
    Ok(states)
}

/// The newest fence of every stream: the acknowledged COMMIT at `lsn` in
/// segment zero.
const fn fence_at(lsn: WalLsn) -> crate::scribe::wal::NewestFence {
    crate::scribe::wal::NewestFence {
        segment_sequence: 0,
        lsn,
    }
}

#[test]
/// Unwritten blocks of a crashed group read as zeros; the chain ends at
/// them because the newest fence precedes them, and the acknowledged batch
/// replays.
fn zeroed_block_after_the_newest_fence_ends_the_chain() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let key = key();
    let (path, valid_len, commit) = acknowledged_prefix_then(&temp_dir, &key, &[0_u8; 512]);

    let fences = |_: StreamIdentity, _: u8| Ok(Some(fence_at(commit)));
    let replayed = replay_with_fences(&temp_dir, Some(&fences)).expect("replay ends at the tail");

    assert_eq!(replayed, 1, "the acknowledged batch replays");
    assert_eq!(
        std::fs::metadata(path).expect("WAL metadata").len(),
        valid_len,
        "the unacknowledged tail is truncated"
    );
}

#[test]
/// A complete record whose CRC fails ends the chain when its stream
/// acknowledged nothing beyond it.
fn corrupt_record_in_an_unacknowledged_stream_ends_the_chain() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let key = key();
    let mut corrupt = WalRecord::new(WalLsn::new(9), 2, [2_u8; 16], vec![1, 2, 3]).encode(0);
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    let (path, valid_len, _) = acknowledged_prefix_then(&temp_dir, &key, &corrupt);

    let fences = |_: StreamIdentity, _: u8| Ok(None);
    let replayed = replay_with_fences(&temp_dir, Some(&fences)).expect("replay ends at the tail");

    assert_eq!(replayed, 1);
    assert_eq!(
        std::fs::metadata(path).expect("WAL metadata").len(),
        valid_len
    );
}

#[test]
/// A bad record before an acknowledged COMMIT is corruption of acknowledged
/// data: replay refuses and leaves the segment untouched.
fn bad_record_before_an_acknowledged_commit_fails_closed() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let key = key();
    let (path, valid_len, commit) = acknowledged_prefix_then(&temp_dir, &key, &[0_u8; 512]);

    let fences = |_: StreamIdentity, _: u8| Ok(Some(fence_at(WalLsn::new(commit.as_u64() + 1))));
    let error = replay_with_fences(&temp_dir, Some(&fences)).expect_err("acknowledged data lost");

    assert!(error.to_string().contains("acknowledged COMMIT"), "{error}");
    assert_eq!(
        std::fs::metadata(path).expect("WAL metadata").len(),
        valid_len + 512,
        "a refused replay mutates nothing"
    );
}

#[test]
/// Without a fence authority no bad record can be proven unacknowledged, so
/// replay refuses it.
fn bad_record_without_a_fence_authority_fails_closed() {
    let temp_dir = TempDir::new().expect("WAL directory");
    let key = key();
    let (path, valid_len, _) = acknowledged_prefix_then(&temp_dir, &key, &[0_u8; 512]);

    replay_with_fences(&temp_dir, None).expect_err("an unproven tail fails closed");

    assert_eq!(
        std::fs::metadata(path).expect("WAL metadata").len(),
        valid_len + 512
    );
}
