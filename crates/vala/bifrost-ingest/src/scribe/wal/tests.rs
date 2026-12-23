//! Unit tests for Scribe WAL framing, rollover, group sync, retention, and recovery.

use super::format::*;
use super::reader::*;
use super::segment::*;
use super::writer::*;
use super::*;

use std::fs::OpenOptions;
use std::io::{IoSlice, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use tempfile::TempDir;
use uuid::Uuid;
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::ids::TableVersion;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::scribe::seal_key::SealKey;

/// The shard that appends every batch of `key`, as the test append
/// helpers route it; WAL-tier tests retire as that shard.
///
/// # Panics
///
/// Panics when the routed shard does not fit the record's shard byte.
fn appender(key: &SealKey) -> u8 {
    u8::try_from(crate::scribe::routing::shard_for(
        key.tenant,
        &key.table,
        crate::scribe::routing::TEST_SHARD_COUNT,
    ))
    .expect("test shard count fits a byte")
}

/// A writer that accepts at most `limit` bytes per call and first plays
/// back `script`, recording what it received and how many calls it took.
struct ScriptedWriter {
    limit: usize,
    script: Vec<io::Result<()>>,
    written: Vec<u8>,
    calls: usize,
}

impl ScriptedWriter {
    fn new(limit: usize, script: Vec<io::Result<()>>) -> Self {
        Self {
            limit,
            script,
            written: Vec::new(),
            calls: 0,
        }
    }
}

impl Write for ScriptedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(buf)])
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.calls += 1;
        if !self.script.is_empty() {
            self.script.remove(0)?;
            return Ok(0);
        }
        let mut taken = 0;
        for buf in bufs {
            let take = buf.len().min(self.limit - taken);
            self.written.extend_from_slice(&buf[..take]);
            taken += take;
            if taken == self.limit {
                break;
            }
        }
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pieces() -> [&'static [u8]; 4] {
    [b"head", b"", b"payload", b"crc!"]
}

/// A released segment still on disk counts toward the cap but names no
/// key to flush: flushing the next segment's keys would free nothing, so
/// the cap waits for the deletion.
///
/// # Panics
///
/// Panics if the retained bytes omit the undeleted segment or if a later
/// segment is offered while the oldest awaits deletion.
#[test]
fn a_released_segment_awaiting_deletion_names_no_segment_to_flush() {
    let (old, recent) = (Path::new("1/00/0.wal"), Path::new("1/00/1.wal"));
    let mut owners = SegmentOwners::default();
    owners.appended(old, 0, 10, WalLsn::new(0));
    owners.appended(recent, 1, 5, WalLsn::new(1));
    owners.retired(old, 0, WalLsn::END);

    assert_eq!(
        owners.retained(),
        RetainedWal {
            bytes: 15,
            oldest_owned: None,
        }
    );
    owners.deleted(old);
    assert_eq!(
        owners.retained(),
        RetainedWal {
            bytes: 5,
            oldest_owned: Some(recent.to_path_buf()),
        }
    );
}

/// A retirement planned before a shard's later append to the same
/// segment leaves that append's claim: the segment stays owned until a
/// retirement covers the newer LSN.
///
/// # Panics
///
/// Panics if the stale retirement releases the newer append, or the
/// covering one does not.
#[test]
fn a_stale_retirement_keeps_a_newer_appends_claim() {
    let segment = Path::new("1/00/0.wal");
    let mut owners = SegmentOwners::default();
    owners.appended(segment, 0, 10, WalLsn::new(3));
    owners.appended(segment, 0, 10, WalLsn::new(7));

    owners.retired(segment, 0, WalLsn::new(5));
    assert!(owners.owned(segment), "LSN 7 is not retired below 5");

    owners.retired(segment, 0, WalLsn::new(8));
    assert!(!owners.owned(segment), "a retirement below 8 covers LSN 7");
}

/// A writer that takes everything receives the whole record in one call,
/// in order.
#[test]
fn a_record_is_one_vectored_write() {
    let mut writer = ScriptedWriter::new(usize::MAX, Vec::new());
    let mut slices = pieces().map(IoSlice::new);
    write_all_vectored(&mut writer, &mut slices).expect("write");
    assert_eq!(writer.written, b"headpayloadcrc!");
    assert_eq!(writer.calls, 1);
}

/// Short writes that end inside and between pieces still produce the
/// exact record bytes.
#[test]
fn short_writes_resume_exactly_where_they_stopped() {
    for limit in [1, 3, 4, 6, 11] {
        let mut writer = ScriptedWriter::new(limit, Vec::new());
        let mut slices = pieces().map(IoSlice::new);
        write_all_vectored(&mut writer, &mut slices).expect("write");
        assert_eq!(writer.written, b"headpayloadcrc!", "limit {limit}");
    }
}

/// Only empty pieces never reach the writer.
#[test]
fn empty_pieces_write_nothing() {
    let mut writer = ScriptedWriter::new(usize::MAX, Vec::new());
    let mut slices = [IoSlice::new(&[]), IoSlice::new(&[])];
    write_all_vectored(&mut writer, &mut slices).expect("write");
    assert_eq!(writer.calls, 0);
}

/// An interrupted write is retried and completes the record.
#[test]
fn an_interrupted_write_is_retried() {
    let mut writer = ScriptedWriter::new(usize::MAX, vec![Err(io::ErrorKind::Interrupted.into())]);
    let mut slices = pieces().map(IoSlice::new);
    write_all_vectored(&mut writer, &mut slices).expect("write");
    assert_eq!(writer.written, b"headpayloadcrc!");
    assert_eq!(writer.calls, 2);
}

/// A writer that accepts nothing while bytes remain is `WriteZero`,
/// never a silent success.
#[test]
fn zero_progress_is_write_zero() {
    let mut writer = ScriptedWriter::new(usize::MAX, vec![Ok(())]);
    let mut slices = pieces().map(IoSlice::new);
    let error = write_all_vectored(&mut writer, &mut slices).expect_err("zero progress");
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
}

/// Any other error is returned at once, without a retry.
#[test]
fn a_write_error_is_returned_unchanged() {
    let mut writer =
        ScriptedWriter::new(usize::MAX, vec![Err(io::Error::other("disk gone")), Ok(())]);
    let mut slices = pieces().map(IoSlice::new);
    let error = write_all_vectored(&mut writer, &mut slices).expect_err("failure");
    assert_eq!(error.to_string(), "disk gone");
    assert_eq!(writer.calls, 1);
}

/// A CRC-valid slice whose payload was substituted fails its COMMIT binding.
///
/// The slice frame is rewritten with different bytes of the same length
/// and a recomputed CRC32C, so only the COMMIT's XXH3-128 payload binding
/// can tell it from the slice the commit closed.
///
/// # Panics
///
/// Panics when the fixture cannot be written or replay accepts the slice.
#[test]
fn a_crc_valid_substituted_slice_fails_its_commit_binding() {
    let temp_dir = TempDir::new().expect("temp dir");
    let wal = WalWriter::new(temp_dir.path(), [7; 16], 1, WalConfig::default()).expect("writer");
    let seal_key = test_seal_key(DataTenantId::new_v7());
    wal.append_and_commit_for_replay_test(&seal_key, [42; 16], b"original")
        .expect("append");
    wal.sync_data_for_test(&seal_key).expect("sync");
    drop(wal);

    let mut segments = Vec::new();
    collect_segment_paths(temp_dir.path(), &mut segments).expect("segments");
    let [segment] = segments.as_slice() else {
        panic!("one segment, found {segments:?}");
    };
    let mut bytes = std::fs::read(segment).expect("segment bytes");
    let header = 64;
    let payload_len = usize::try_from(u32::from_le_bytes(
        bytes[header + 64..header + 68]
            .try_into()
            .expect("length field"),
    ))
    .expect("length");
    let payload = header + 72..header + 72 + payload_len;
    let original_end = payload.end - b"original".len();
    bytes[original_end..payload.end].copy_from_slice(b"replaced");
    let crc = crc32c::crc32c_append(
        crc32c::crc32c(&bytes[header..header + 72]),
        &bytes[payload.clone()],
    );
    bytes[payload.end..payload.end + 4].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(segment, bytes).expect("rewrite segment");

    let error = crate::scribe::replay::replay_wal_directory(temp_dir.path())
        .expect_err("substituted slice");
    assert!(
        error
            .to_string()
            .contains("COMMIT digest does not match its slice set"),
        "{error}"
    );
}

fn test_seal_key(tenant: DataTenantId) -> SealKey {
    SealKey::new(
        tenant,
        TableRef::new(crate::namespaces::BifrostNamespace::Bifrost, "wal-test"),
        crate::test_support::day_partition(2026, 1, 1),
    )
}

/// Accounted replay transfers payload ownership through every callback exit.
///
/// # Panics
///
/// Panics if a successful, failed, or cancellation-shaped callback lacks
/// its payload lease or leaves charged root memory after returning.
#[test]
fn accounted_replay_handoff_owns_payload_on_success_error_and_cancellation() {
    let directory = TempDir::new().expect("temporary WAL directory");
    let writer =
        WalWriter::new(directory.path(), [9; 16], 1, WalConfig::default()).expect("writer");
    writer
        .append_and_commit_for_replay_test(
            &test_seal_key(crate::test_support::tenant()),
            [7; 16],
            b"payload",
        )
        .expect("complete replay batch");
    let resources =
        crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
    let baseline = resources.snapshot().expect("baseline snapshot");
    let reader = WalReader::open_directory_unfiltered(directory.path()).expect("reader");

    reader
        .for_each_stream_record_accounted(Some(&resources), None, None, |_, _, accounted| {
            let (_, _, payload) = accounted.into_parts();
            assert!(payload.is_some());
            Ok(false)
        })
        .expect("successful accounted handoff");
    assert_eq!(
        resources
            .snapshot()
            .expect("success snapshot")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes
    );

    let error = reader
        .for_each_stream_record_accounted(Some(&resources), None, None, |_, _, accounted| {
            let (_, _, payload) = accounted.into_parts();
            assert!(payload.is_some());
            Err(ScribeError::Internal {
                detail: "injected replay callback failure".to_owned(),
            })
        })
        .expect_err("callback failure");
    assert!(
        error
            .to_string()
            .contains("injected replay callback failure")
    );
    assert_eq!(
        resources
            .snapshot()
            .expect("failure snapshot")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes
    );

    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let _ = reader
        .for_each_stream_record_accounted(Some(&resources), None, None, |_, _, accounted| {
            let (_, _, payload) = accounted.into_parts();
            assert!(payload.is_some());
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err(ScribeError::Internal {
                    detail: "WAL replay cancelled".to_owned(),
                });
            }
            Ok(false)
        })
        .expect_err("cancellation-shaped callback failure");
    assert_eq!(
        resources
            .snapshot()
            .expect("cancel snapshot")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes
    );
}

#[test]
fn wal_lsn_ordering() {
    assert!(WalLsn::new(1) > WalLsn::ZERO);
    assert!(WalLsn::new(100) > WalLsn::new(99));
}

/// Proves directory replay merges shard segments by the pod-global LSN.
#[test]
fn wal_reader_orders_records_by_stream_wide_lsn_across_shards() {
    let directory = TempDir::new().expect("temporary WAL directory");
    let writer =
        WalWriter::new(directory.path(), [31_u8; 16], 1, WalConfig::default()).expect("WAL writer");
    let tenant = crate::test_support::tenant();
    let seal_key = test_seal_key(tenant);
    let shard_zero = writer.handle_for_shard(0).expect("shard zero");
    let shard_five = writer.handle_for_shard(5).expect("shard five");

    for (handle, batch, data) in [
        (&shard_zero, [1_u8; 16], b"zero".as_slice()),
        (&shard_five, [2_u8; 16], b"one".as_slice()),
        (&shard_zero, [3_u8; 16], b"two".as_slice()),
    ] {
        let append = PreparedWalAppend::new(WalLsn::ZERO, batch, Bytes::copy_from_slice(data))
            .for_slice(seal_key.clone(), [7_u8; 32]);
        let result = handle.append_prepared(append).expect("append shard record");
        handle
            .sync_segments(&result.touched_segments)
            .expect("sync shard record");
    }

    let reader = WalReader::open_directory_unfiltered(directory.path()).expect("WAL reader");
    let lsns = reader
        .read_all_records()
        .expect("stream-wide ordered records")
        .into_iter()
        .map(|record| record.lsn.as_u64())
        .collect::<Vec<_>>();
    assert_eq!(lsns, vec![0, 1, 2]);
}

/// Proves duplicate LSNs in different shard segments fail the stream.
#[test]
fn wal_reader_rejects_duplicate_stream_wide_lsn_across_shards() {
    let directory = TempDir::new().expect("temporary WAL directory");
    for shard_id in [0_u8, 1] {
        let shard_dir = directory.path().join(format!("shard-{shard_id:02}"));
        std::fs::create_dir_all(&shard_dir).expect("shard directory");
        let segment = WalSegment::create(
            shard_dir.join("0.wal"),
            SegmentHeader::new([32_u8; 16], 1, 0, shard_id),
        )
        .expect("WAL segment");
        segment
            .append_and_fsync(&WalRecord::new(
                WalLsn::new(7),
                0,
                [shard_id; 16],
                vec![shard_id],
            ))
            .expect("duplicate-LSN fixture");
    }

    let reader = WalReader::open_directory_unfiltered(directory.path()).expect("WAL reader");
    let error = reader
        .read_all_records()
        .expect_err("duplicate stream-wide LSN must fail closed");
    assert!(matches!(
        error,
        ScribeError::Internal { detail }
            if detail == "WAL v8 contains non-monotonic stream-wide committed LSNs"
    ));
}

/// Proves a torn record before a later shard segment fails without repair.
#[test]
fn wal_reader_rejects_torn_nonfinal_segment_without_truncation() {
    let directory = TempDir::new().expect("temporary WAL directory");
    let shard_dir = directory.path().join("shard-00");
    std::fs::create_dir_all(&shard_dir).expect("shard directory");
    let first_path = shard_dir.join("0.wal");
    let first = WalSegment::create(&first_path, SegmentHeader::new([33_u8; 16], 1, 0, 0))
        .expect("first WAL segment");
    first
        .append_and_fsync(&WalRecord::new(WalLsn::new(0), 0, [1_u8; 16], vec![1_u8]))
        .expect("first durable record");
    drop(first);
    OpenOptions::new()
        .append(true)
        .open(&first_path)
        .expect("open first segment tail")
        .write_all(b"torn")
        .expect("append torn record header");
    let torn_len = std::fs::metadata(&first_path)
        .expect("first segment metadata")
        .len();

    let second = WalSegment::create(
        shard_dir.join("1.wal"),
        SegmentHeader::new([33_u8; 16], 1, 1, 0),
    )
    .expect("second WAL segment");
    second
        .append_and_fsync(&WalRecord::new(WalLsn::new(1), 0, [2_u8; 16], vec![2_u8]))
        .expect("later durable record");

    let reader = WalReader::open_directory_unfiltered(directory.path()).expect("WAL reader");
    let error = reader
        .read_all_records()
        .expect_err("torn non-final record must fail closed");
    assert!(matches!(
        error,
        ScribeError::Internal { detail }
            if detail == "WAL v8 contains a torn record before a later shard segment"
    ));
    assert_eq!(
        std::fs::metadata(first_path)
            .expect("first segment metadata after rejection")
            .len(),
        torn_len,
        "fail-stop must not truncate a non-final segment"
    );
}

/// The system owner decodes like any v8 tenant; nil and non-v8 ids fail.
#[test]
fn slice_tenant_decoder_admits_system_owner_and_rejects_non_v7() {
    assert!(matches!(
        decode_slice_tenant(DataTenantId::SYSTEM_OWNER.as_uuid().as_bytes()),
        Ok(tenant) if tenant == DataTenantId::SYSTEM_OWNER
    ));
    assert!(decode_slice_tenant(&[0; 16]).is_err());
    assert!(decode_slice_tenant(Uuid::new_v4().as_bytes()).is_err());
}

#[test]
fn slice_tenant_decoder_round_trips_v7() {
    let tenant = DataTenantId::new_v7();
    let encoded = uuid::Uuid::from(tenant).into_bytes();
    assert!(matches!(decode_slice_tenant(&encoded), Ok(decoded) if decoded == tenant));
}

#[test]
fn segment_header_roundtrip() {
    let node_id = [1u8; 16];
    let header = SegmentHeader::new(node_id, 42, 7, 3);

    let mut encoded = header.encode();
    encoded[60..64].copy_from_slice(&header.crc32c.to_le_bytes());

    let decoded = SegmentHeader::decode(&encoded).expect("decode header");
    assert_eq!(decoded.node_id, node_id);
    assert_eq!(decoded.writer_epoch, 42);
    assert_eq!(decoded.seg_seq, 7);
    assert_eq!(decoded.shard_id, 3);
}

/// Proves both reserved byte ranges in the v8 segment prologue fail closed.
#[test]
fn segment_header_rejects_nonzero_reserved_byte_ranges() {
    for reserved_index in [33_usize, 39, 48, 59] {
        let header = SegmentHeader::new([1_u8; 16], 42, 7, 3);
        let mut encoded = header.encode();
        encoded[reserved_index] = 1;
        let crc = crc32c_hash(&encoded[..60]);
        encoded[60..64].copy_from_slice(&crc.to_le_bytes());

        let error = SegmentHeader::decode(&encoded)
            .expect_err("non-zero reserved segment byte must fail closed");
        assert!(matches!(
            error,
            ScribeError::Internal { detail }
                if detail == "segment header reserved bytes non-zero"
        ));
    }
}

#[test]
fn wal_v2_header_is_rejected_with_typed_error() {
    let mut header = SegmentHeader::new([1_u8; 16], 42, 7, 3);
    header.version = 2;
    let mut encoded = header.encode();
    let crc = crc32c_hash(&encoded[..60]);
    encoded[60..64].copy_from_slice(&crc.to_le_bytes());

    let error = SegmentHeader::decode(&encoded).expect_err("v2 header must fail closed");
    assert!(matches!(
        error,
        ScribeError::UnsupportedWalVersion { version: 2 }
    ));
}

/// Proves the v8 record header carries the required slice identity.
#[test]
fn wal_record_roundtrip() {
    let batch_id = [42u8; 16];
    let record = WalRecord::new(WalLsn::new(5), 2, batch_id, b"test data".to_vec());
    let encoded = record.encode(0);

    let mut cursor = std::io::Cursor::new(encoded);
    let decoded = WalRecord::decode_from(&mut cursor, 0)
        .expect("decode record")
        .expect("non-empty");

    assert_eq!(decoded.lsn, WalLsn::new(5));
    assert!(decoded.is_slice());
    assert_eq!(decoded.batch_id, batch_id);
    assert_eq!(decoded.payload, b"test data");
}

/// Proves a v8 commit has the exact fixed header fields and identity payload.
///
/// The terminal record is the only durable carrier of the batch's logical
/// row identity, so this pins both digests surviving a round trip rather
/// than only the frame fields.
#[test]
fn wal_commit_record_uses_the_terminal_slice_identity() {
    let identity = WalCommitIdentity {
        wal_digest: [9; 16],
        logical_digest: [11; 16],
        request_id: [13; 16],
    };
    let record = WalRecord::commit(WalLsn::new(9), [7; 16], [8; 16], 3, identity);
    let encoded = record.encode(0);

    assert_eq!(&encoded[..8], b"WYRDWAL8");
    assert_eq!(encoded.len(), RECORD_HEADER_SIZE + COMMIT_PAYLOAD_BYTES + 4);
    let decoded = WalRecord::decode_from(&mut std::io::Cursor::new(encoded), 0)
        .expect("decode terminal record")
        .expect("terminal record exists");
    assert!(decoded.is_commit());
    assert_eq!(decoded.slice_index, 3);
    assert_eq!(decoded.slice_count, 3);
    assert_eq!(
        decoded
            .commit_identity()
            .expect("terminal identity decodes"),
        identity
    );
}

/// Proves a COMMIT payload of any other shape is refused, not interpreted.
///
/// The v8 identity is fixed-width and total. A record written under a
/// different layout must fail closed rather than be read as a truncated or
/// extended identity, which is what makes the version bump load-bearing.
#[test]
fn wal_commit_identity_rejects_a_foreign_payload() {
    let identity = WalCommitIdentity {
        wal_digest: [1; 16],
        logical_digest: [2; 16],
        request_id: [3; 16],
    };
    let encoded = identity.encode();

    assert!(WalCommitIdentity::decode(&encoded[..COMMIT_PAYLOAD_BYTES - 1]).is_err());
    let mut extended = encoded.to_vec();
    extended.push(0);
    assert!(WalCommitIdentity::decode(&extended).is_err());
    let mut wrong_magic = encoded;
    wrong_magic[0] = b'X';
    assert!(WalCommitIdentity::decode(&wrong_magic).is_err());
    assert!(WalCommitIdentity::decode(&[0_u8; 32]).is_err());
}

#[test]
fn slice_payload_decoder_rejects_trailing_bytes() {
    let seal_key = test_seal_key(crate::test_support::tenant());
    let mut payload =
        encode_slice_payload(&seal_key, [7_u8; 32], b"data").expect("encode slice payload");
    payload.push(0xff);

    let error = decode_slice_payload(&payload).expect_err("trailing bytes must fail closed");
    assert!(error.to_string().contains("trailing bytes"));
}

/// A slice carries its table version through the codec exactly, beyond
/// 2^53, and a version outside `1..=i64::MAX` is refused.
///
/// # Panics
///
/// Panics when the version does not round-trip or an invalid version
/// decodes.
#[test]
fn slice_payload_round_trips_its_table_version() {
    let version = TableVersion::new((1_i64 << 53) + 1).expect("valid version");
    let seal_key = test_seal_key(crate::test_support::tenant()).with_table_version(version);
    let payload =
        encode_slice_payload(&seal_key, [7_u8; 32], b"data").expect("encode slice payload");
    let decoded = decode_slice_payload(&payload).expect("slice decodes");
    assert_eq!(decoded.seal_key, seal_key);
    assert_eq!(decoded.seal_key.table_version, version);

    let offset = payload.len() - (TABLE_VERSION_BYTES + 32 + 4 + 4);
    for invalid in [0_i64, -1] {
        let mut payload = payload.clone();
        payload[offset..offset + TABLE_VERSION_BYTES].copy_from_slice(&invalid.to_be_bytes());
        let error = decode_slice_payload(&payload).expect_err("invalid version fails closed");
        assert!(error.to_string().contains("table version is invalid"));
    }
}

/// Recovery refuses a WAL slice whose table FQN is unsafe or whose magic is
/// corrupted, so a malformed identity never replays into a table.
///
/// # Panics
///
/// Panics when the fixture fails to encode, or either malformed payload decodes
/// or fails with another refusal than the invalid-FQN or magic-mismatch error.
#[test]
fn slice_payload_decoder_rejects_invalid_table_identity() {
    let tenant = crate::test_support::tenant();
    let mut payload = encode_slice_payload_parts(
        tenant.as_uuid().as_bytes(),
        "bifrost.bifrost.invalid/table",
        &crate::catalog::PhysicalPartition::from(crate::test_support::day_partition(2026, 1, 1)),
        TableVersion::INITIAL,
        &[0_u8; 32],
        b"data",
    )
    .expect("encode malformed identity fixture");

    let error = decode_slice_payload(&payload).expect_err("invalid table must fail closed");
    assert!(error.to_string().contains("WAL table FQN is invalid"));
    payload[0] = b'X';
    let error = decode_slice_payload(&payload).expect_err("magic must fail closed");
    assert!(error.to_string().contains("magic mismatch"));
}

/// Recovery reads system-owner audit-log slices but refuses the sentinel elsewhere.
///
/// # Panics
///
/// Panics when a fixture fails to encode or a decode outcome differs.
#[test]
fn slice_payload_decoder_limits_system_owner_to_the_audit_log() {
    let system = DataTenantId::SYSTEM_OWNER.as_uuid();
    let audit_log = TableRef::new(BifrostNamespace::Audit, "audit_log").fqn();
    let payload = encode_slice_payload_parts(
        system.as_bytes(),
        &audit_log,
        &crate::catalog::PhysicalPartition::from(crate::test_support::day_partition(2026, 1, 1)),
        TableVersion::INITIAL,
        &[0_u8; 32],
        b"data",
    )
    .expect("encode system audit slice");
    let decoded = decode_slice_payload(&payload).expect("system audit slice decodes");
    assert_eq!(decoded.seal_key.tenant, DataTenantId::SYSTEM_OWNER);

    let payload = encode_slice_payload_parts(
        system.as_bytes(),
        "bifrost.bifrost.events",
        &crate::catalog::PhysicalPartition::from(crate::test_support::day_partition(2026, 1, 1)),
        TableVersion::INITIAL,
        &[0_u8; 32],
        b"data",
    )
    .expect("encode system non-audit slice");
    let error = decode_slice_payload(&payload).expect_err("non-audit system slice fails");
    assert!(error.to_string().contains("system owner cannot write"));
}

#[test]
fn wal_writer_append_and_read() {
    let temp_dir = TempDir::new().expect("temp dir");
    let node_id = [3u8; 16];
    let tenant_id = crate::test_support::tenant();

    let writer = WalWriter::new(temp_dir.path(), node_id, 1, WalConfig::default()).expect("writer");

    let batch_id = [1u8; 16];
    let lsn = writer
        .append_and_fsync_for_test(&test_seal_key(tenant_id), batch_id, b"data")
        .expect("append");

    assert_eq!(lsn, WalLsn::new(0));

    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    let records = reader.read_all_records().expect("read records");

    assert_eq!(records.len(), 1);
    assert!(records[0].is_slice());
    let decoded = decode_slice_payload(&records[0].payload).expect("slice");
    assert_eq!(decoded.data, b"data");
}

/// A durable append owns one successful append and fsync observation.
#[test]
fn wal_append_and_fsync_emit_truthful_owner_metrics() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let directory = TempDir::new().expect("temporary WAL directory");
        let writer = WalWriter::new(
            directory.path(),
            [7; 16],
            1,
            WalConfig::new(1024 * 1024).expect("valid WAL config"),
        )
        .expect("WAL writer");
        writer
            .append_and_fsync_for_test(
                &test_seal_key(crate::test_support::tenant()),
                [3; 16],
                b"data",
            )
            .expect("durable append");
    });
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_wal_append_total{outcome=\"success\"}"),
        Some(&1)
    );
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_wal_fsync_total{outcome=\"success\"}"),
        Some(&1)
    );
    assert!(
        snapshot
            .counters
            .get("bifrost_scribe_wal_append_bytes_total")
            .is_some_and(|bytes| *bytes > 0)
    );
}

/// Appends proceed while a sync holds the sync lock, and a sync covers
/// only appends finished before it, so a covered sync skips its fsync.
#[test]
fn appends_proceed_during_sync_and_syncs_coalesce() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let directory = TempDir::new().expect("temporary WAL directory");
        let segment = WalSegment::create(
            directory.path().join("0.wal"),
            SegmentHeader::new([34_u8; 16], 1, 0, 0),
        )
        .expect("WAL segment");
        let record = |lsn| WalRecord::new(WalLsn::new(lsn), 0, [3_u8; 16], vec![3_u8]);
        let in_flight_sync = segment.synced.lock().expect("sync lock");
        segment
            .append(&record(0))
            .expect("append while a sync is in flight");
        drop(in_flight_sync);
        segment.sync_data().expect("first sync");
        segment.sync_data().expect("covered sync");
        segment.append(&record(1)).expect("later append");
        segment.sync_data().expect("later sync");
    });
    assert_eq!(
        recorder
            .snapshot()
            .counters
            .get("bifrost_scribe_wal_fsync_total{outcome=\"success\"}"),
        Some(&2)
    );
}

/// A sync that waited on a failed one cannot report its appends durable.
#[test]
fn a_sync_after_a_failed_sync_of_the_segment_fails() {
    let directory = TempDir::new().expect("temporary WAL directory");
    let segment = WalSegment::create(
        directory.path().join("0.wal"),
        SegmentHeader::new([35_u8; 16], 1, 0, 0),
    )
    .expect("WAL segment");
    let record = WalRecord::new(WalLsn::new(0), 0, [3_u8; 16], vec![3_u8]);
    segment.append(&record).expect("append");
    *segment.synced.lock().expect("sync lock") = None;

    let refused = segment.sync_data().expect_err("the earlier sync failed");

    assert!(matches!(refused, ScribeError::IngressClosed), "{refused:?}");
}

#[test]
fn wal_handles_share_stream_lsn_allocation() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer =
        WalWriter::new(temp_dir.path(), [8u8; 16], 1, WalConfig::default()).expect("writer");
    let table =
        crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Bifrost, "events");
    let first = SealKey::new(
        crate::test_support::tenant(),
        table.clone(),
        crate::test_support::day_partition(2026, 1, 1),
    );
    let second = SealKey::new(
        crate::test_support::tenant(),
        table,
        crate::test_support::day_partition(2026, 1, 2),
    );
    let frame = encode_append_frame([1u8; 16], b"data").expect("frame");

    let first_lsn = writer
        .append_frame_for_test(&frame, &first)
        .expect("first append");
    let second_lsn = writer
        .append_frame_for_test(&frame, &second)
        .expect("second append");

    assert_eq!(first_lsn, WalLsn::new(0));
    assert_eq!(second_lsn, WalLsn::new(1));
}

#[test]
fn wal_segment_rolls_on_size() {
    let temp_dir = TempDir::new().expect("temp dir");
    let node_id = [4u8; 16];
    let tenant_id = crate::test_support::tenant();

    // Create writer with 500-byte max segment size
    let writer = WalWriter::new(
        temp_dir.path(),
        node_id,
        1,
        WalConfig { segment_bytes: 500 },
    )
    .expect("writer");

    // Write appends totaling >500 bytes (each record has overhead).
    // All appends use the same batch_id so they route to the same shard and
    // the per-shard seg_seq counter increments monotonically.  (The WAL does
    // not deduplicate; only replay does.)
    let batch_id = [1u8; 16];
    for i in 0u8..10 {
        let payload = format!("data-{i:03}").repeat(20); // ~100 bytes per payload
        writer
            .append_and_fsync_for_test(&test_seal_key(tenant_id), batch_id, payload.as_bytes())
            .expect("append");
    }

    // Verify multiple segments were created
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    assert!(
        reader.segments.len() > 1,
        "expected multiple segments, got {}",
        reader.segments.len()
    );

    // Verify all records are readable across segments
    let records = reader.read_all_records().expect("read records");
    assert_eq!(records.len(), 10);

    // Verify seg_seq increments
    let seg0_header = &reader.segments[0].header;
    let seg1_header = &reader.segments[1].header;
    assert_eq!(seg1_header.seg_seq, seg0_header.seg_seq + 1);
}

#[test]
fn reopening_a_stream_advances_segment_and_lsn_counters() {
    let temp_dir = TempDir::new().expect("temp dir");
    let node_id = [5_u8; 16];
    let tenant_id = crate::test_support::tenant();
    let config = WalConfig { segment_bytes: 500 };
    let key = test_seal_key(tenant_id);
    let data = vec![b'd'; 600];
    let first_lsn = {
        let writer = WalWriter::new(temp_dir.path(), node_id, 1, config).expect("writer");
        writer
            .append_and_fsync_for_test(&key, [1_u8; 16], &data)
            .expect("first append")
    };

    let writer = WalWriter::new(temp_dir.path(), node_id, 1, config).expect("reopened writer");
    // Use the same batch_id as the first append so both writes route to the
    // same shard and the per-shard seg_seq counter advances to 1 after the
    // first segment fills.  The WAL itself does not deduplicate; only replay
    // does.
    let second_lsn = writer
        .append_and_fsync_for_test(&key, [1_u8; 16], &data)
        .expect("second append");

    assert_eq!(first_lsn, WalLsn::new(0));
    assert_eq!(second_lsn, WalLsn::new(1));
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    assert_eq!(reader.read_all_records().expect("records").len(), 2);
    assert!(
        reader
            .segments
            .iter()
            .any(|segment| segment.header.seg_seq == 1)
    );
}

/// A v9 record carries the shard that wrote it; a v8 segment, written
/// before records named their shard, still replays, its records taking
/// the segment header's shard.
///
/// # Panics
///
/// Panics if either fixture cannot be written or decoded, or a record
/// reports a shard other than the one that wrote it.
#[test]
fn records_carry_their_shard_and_v8_segments_replay_under_their_header() {
    let mut v9 = WalRecord::slice(WalLsn::new(0), [1; 16], [2; 16], 0, 1, b"v9".to_vec());
    v9.shard_id = Some(5);
    let decoded = WalRecord::decode_from(&mut io::Cursor::new(v9.encode(7)), 7)
        .expect("v9 record decodes")
        .expect("one record");
    assert_eq!(decoded.shard_id, Some(5));
    assert!(decoded.is_slice());

    let temp_dir = TempDir::new().expect("temp dir");
    let directory = temp_dir.path().join("node").join("1").join("shard-03");
    std::fs::create_dir_all(&directory).expect("v8 shard directory");
    let mut header = SegmentHeader::new([7; 16], 1, 0, 3);
    header.version = WAL_VERSION_V8;
    header.crc32c = header.compute_crc();
    let path = directory.join("0.wal");
    let tag = WalSegment::create(&path, header)
        .expect("v8 segment")
        .header()
        .record_tag();
    let mut bytes =
        WalRecord::slice(WalLsn::new(0), [1; 16], [2; 16], 0, 1, b"v8".to_vec()).encode(tag);
    bytes[8..10].copy_from_slice(&WAL_VERSION_V8.to_le_bytes());
    let crc_at = bytes.len() - 4;
    let crc = crc32c_hash(&bytes[..crc_at]);
    bytes[crc_at..].copy_from_slice(&crc.to_le_bytes());
    OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(&bytes))
        .expect("v8 record");

    let mut seen = Vec::new();
    WalReader::open_directory_unfiltered(temp_dir.path())
        .expect("reader")
        .for_each_stream_record(|_, lane, _, record| {
            seen.push((lane, record.shard_id));
            Ok(())
        })
        .expect("v8 replay");
    assert_eq!(
        seen,
        vec![(3, None)],
        "a v8 record takes its header's shard"
    );
}

/// A segment several shards appended to stays on disk until every one of
/// them has retired it, whatever references the others released.
///
/// # Panics
///
/// Panics if an append or retirement fails, or the shared segment is
/// deleted while one appending shard has not retired it.
#[test]
fn a_shared_segment_waits_for_every_appending_shard() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer = WalWriter::new(
        temp_dir.path(),
        [12_u8; 16],
        1,
        WalConfig {
            segment_bytes: 1200,
        },
    )
    .expect("writer");
    let a = test_seal_key(crate::test_support::tenant());
    let b = (0..u8::MAX)
        .map(|table| {
            SealKey::new(
                a.tenant,
                TableRef::new(BifrostNamespace::Bifrost, format!("wal-test-{table}")),
                a.partition.clone(),
            )
        })
        .find(|key| appender(key) != appender(&a))
        .expect("a table on another shard");
    // Two records fill a segment, so A and B share segment 0, then 1.
    for fill in 0..2 {
        for (batch, key) in [&a, &b].into_iter().enumerate() {
            writer
                .append_and_fsync_for_test(
                    key,
                    [u8::try_from(batch).expect("two keys"); 16],
                    &[fill; 300],
                )
                .expect("append");
        }
    }
    let first = WalReader::open_directory_unfiltered(temp_dir.path())
        .expect("reader")
        .segments[0]
        .reference();
    writer
        .retain_segments(appender(&a), std::slice::from_ref(&first))
        .expect("A's generation retains the segment");

    writer
        .retire_segments(appender(&a), std::slice::from_ref(&first))
        .expect("A retires");
    writer
        .retire_segments(appender(&a), std::slice::from_ref(&first))
        .expect("an unmatched release from A");
    assert!(
        first.path.exists(),
        "B's unretained records keep the shared segment"
    );

    writer
        .retire_segments(appender(&b), std::slice::from_ref(&first))
        .expect("B retires");
    assert!(
        !first.path.exists(),
        "the last appending shard's retirement releases the segment"
    );
}

#[test]
fn retirement_deletes_only_closed_segments() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer = WalWriter::new(
        temp_dir.path(),
        [9u8; 16],
        1,
        WalConfig { segment_bytes: 500 },
    )
    .expect("writer");
    // Use a fixed batch_id so all appends route to the same shard and the
    // per-shard segment sequence advances predictably across the 500-byte limit.
    let batch_id = [1u8; 16];
    for index in 0u8..10 {
        writer
            .append_and_fsync_for_test(
                &test_seal_key(crate::test_support::tenant()),
                batch_id,
                &[index; 120],
            )
            .expect("append");
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    assert!(reader.segments.len() > 1);
    let first = reader.segments[0].reference();
    let current = reader.segments.last().expect("current segment").reference();
    writer
        .retire_segments(
            appender(&test_seal_key(crate::test_support::tenant())),
            &[first.clone(), current.clone()],
        )
        .expect("retire closed segment");
    assert!(!first.path.exists());
    assert!(current.path.exists());
}

/// A released segment becomes deletable only once every earlier segment of
/// its shard is released too, and the shard manifest records that prefix
/// before any file in it goes.
///
/// # Panics
///
/// Panics if the writer cannot append, a segment is deleted ahead of the
/// persisted prefix, or the manifest frontier diverges from the released
/// contiguous prefix.
#[test]
fn released_segments_advance_a_persisted_contiguous_frontier() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer = WalWriter::new(
        temp_dir.path(),
        [11_u8; 16],
        1,
        WalConfig {
            segment_bytes: 1200,
        },
    )
    .expect("writer");
    let key = test_seal_key(crate::test_support::tenant());
    // Two records fill a segment, so eight records close segments 0, 1, 2.
    for fill in 0..8 {
        writer
            .append_and_fsync_for_test(&key, [1_u8; 16], &[fill; 300])
            .expect("append");
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    let [zero, one, two] = [0, 1, 2].map(|index| reader.segments[index].reference());
    writer
        .retain_segments(appender(&key), &[zero.clone(), one.clone(), two.clone()])
        .expect("retain");
    let manifest = zero.path.with_file_name("manifest");
    let frontier = || {
        crate::scribe::manifest::read_manifest(&manifest)
            .expect("read manifest")
            .and_then(|manifest| manifest.safe_segment)
    };

    writer
        .retire_segments(appender(&key), std::slice::from_ref(&one))
        .expect("release 1");
    assert!(one.path.exists(), "segment 1 waits for segment 0");
    assert_eq!(frontier(), None);

    writer
        .retire_segments(appender(&key), std::slice::from_ref(&zero))
        .expect("release 0");
    assert_eq!(frontier(), Some(1));
    assert!(!zero.path.exists() && !one.path.exists());
    assert!(two.path.exists());

    writer
        .retire_segments(appender(&key), std::slice::from_ref(&two))
        .expect("release 2");
    assert_eq!(frontier(), Some(2));
    assert!(!two.path.exists());
}

/// A frontier that cannot be persisted keeps every segment it would cover.
///
/// # Panics
///
/// Panics if the writer cannot append, the release succeeds, or the
/// segment is deleted without a persisted frontier.
#[test]
fn an_unpersisted_frontier_keeps_its_segments() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer = WalWriter::new(
        temp_dir.path(),
        [12_u8; 16],
        1,
        WalConfig {
            segment_bytes: 1200,
        },
    )
    .expect("writer");
    let key = test_seal_key(crate::test_support::tenant());
    for fill in 0..4 {
        writer
            .append_and_fsync_for_test(&key, [1_u8; 16], &[fill; 300])
            .expect("append");
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    let zero = reader.segments[0].reference();
    // A directory where the manifest's temporary file goes fails the write.
    std::fs::create_dir(zero.path.with_file_name("manifest.tmp")).expect("block manifest");

    assert!(
        writer
            .retire_segments(appender(&key), std::slice::from_ref(&zero))
            .is_err()
    );
    assert!(zero.path.exists(), "no persisted frontier, no deletion");
}

/// A retired segment is recycled into the next one; its stale records end
/// replay only when no acknowledged batch lies beyond them, and rolling
/// out of the recycled segment trims them away.
#[test]
fn retired_segment_is_recycled_and_its_stale_tail_ends_replay() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer = WalWriter::new(
        temp_dir.path(),
        [10_u8; 16],
        1,
        WalConfig {
            segment_bytes: 1200,
        },
    )
    .expect("writer");
    let key = test_seal_key(crate::test_support::tenant());
    let append = |fill: u8| {
        writer
            .append_and_fsync_for_test(&key, [1_u8; 16], &[fill; 300])
            .expect("append")
    };
    // Two equal records fill a segment, so segments 0 and 1 hold A B and C D.
    for fill in 0..4 {
        append(fill);
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    let first = reader.segments[0].reference();
    let free = first.path.with_extension("free");
    writer
        .retire_segments(appender(&key), &[first])
        .expect("retire");
    assert!(free.exists(), "the retired segment waits for reuse");

    // E rolls into segment 2, recycled from segment 0: E overwrites A and
    // B remains whole after it, CRC intact but tagged for segment 0.
    append(4);
    assert!(!free.exists(), "the next segment reused the retired file");
    let stream_lsns = |fences: Option<FenceLookup<'_>>| {
        let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
        let mut lsns = Vec::new();
        reader
            .for_each_stream_record_accounted(None, None, fences, |_, _, accounted| {
                lsns.push(accounted.into_parts().1.lsn.as_u64());
                Ok(false)
            })
            .map(|()| lsns)
    };
    stream_lsns(None).expect_err("without fences a stale record fails closed");
    let acknowledged_beyond = |_: StreamIdentity, _: u8| {
        Ok(Some(NewestFence {
            segment_sequence: 2,
            lsn: WalLsn::new(9),
        }))
    };
    stream_lsns(Some(&acknowledged_beyond))
        .expect_err("an acknowledged batch past the stale record fails closed");
    let unacknowledged = |_: StreamIdentity, _: u8| Ok(None);
    assert_eq!(
        stream_lsns(Some(&unacknowledged)).expect("the stale tail ends the chain"),
        vec![2, 3, 4]
    );

    // F lands after E and G rolls into a fresh segment 3, trimming
    // segment 2 so no stale record precedes a later segment.
    writer
        .append_and_fsync_for_test(&key, [1_u8; 16], &[5; 10])
        .expect("append");
    append(6);
    assert_eq!(
        stream_lsns(None).expect("no stale bytes remain"),
        vec![2, 3, 4, 5, 6]
    );
}

#[test]
fn segment_retirement_waits_for_every_generation_reference() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer = WalWriter::new(
        temp_dir.path(),
        [11u8; 16],
        1,
        WalConfig { segment_bytes: 500 },
    )
    .expect("writer");
    // Use a fixed batch_id so all appends route to the same shard and
    // produce a contiguous sequence of segments on that shard's directory.
    let batch_id = [1u8; 16];
    let shard = appender(&test_seal_key(crate::test_support::tenant()));
    for index in 0u8..10 {
        writer
            .append_and_fsync_for_test(
                &test_seal_key(crate::test_support::tenant()),
                batch_id,
                &[index; 120],
            )
            .expect("append");
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    let first = reader.segments[0].reference();
    writer
        .retain_segments(shard, std::slice::from_ref(&first))
        .expect("retain first generation");
    writer
        .retain_segments(shard, std::slice::from_ref(&first))
        .expect("retain second generation");

    writer
        .retire_segments(shard, std::slice::from_ref(&first))
        .expect("first generation retires");
    assert!(first.path.exists());
    writer
        .retire_segments(shard, std::slice::from_ref(&first))
        .expect("second generation retires");
    assert!(!first.path.exists());
}

/// A cancelled replay keeps a shared segment until a restart publishes its final group.
#[test]
fn replay_segment_pin_preserves_unread_group_across_restart() {
    let temp_dir = TempDir::new().expect("WAL root");
    let node = crate::stream_identity::NodeId::generate();
    let seal_key = test_seal_key(crate::test_support::tenant());
    let writer = WalWriter::new(
        temp_dir.path(),
        *node.as_bytes(),
        1,
        WalConfig::new(16 * 1024 * 1024).expect("single-segment config"),
    )
    .expect("first writer");
    let (first_batch, second_batch, shard) = ([1; 16], [2; 16], appender(&seal_key));
    for batch_id in [first_batch, second_batch] {
        writer
            .append_and_commit_for_replay_test(&seal_key, batch_id, b"payload")
            .expect("append replay group");
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    assert_eq!(reader.segments.len(), 1, "both groups share one segment");
    let segment = reader.segments[0].reference();
    writer
        .retain_segments(shard, &[segment.clone(), segment.clone()])
        .expect("retain both generation references");
    let writer = Arc::new(writer);
    let mut commits = 0_usize;
    let cancelled = reader
        .for_each_stream_record_accounted(None, Some(writer.as_ref()), None, |_, _, accounted| {
            let (_, record, memory) = accounted.into_parts();
            drop(memory);
            if record.is_commit() {
                commits = commits.saturating_add(1);
                writer.retire_segments(shard, std::slice::from_ref(&segment))?;
                return Err(ScribeError::Internal {
                    detail: "injected replay cancellation".to_owned(),
                });
            }
            Ok(false)
        })
        .expect_err("first group cancellation");
    assert!(cancelled.to_string().contains("cancellation"));
    assert_eq!(commits, 1);
    assert!(segment.path.exists(), "unread group remains durable");

    drop(reader);
    drop(writer);
    let restarted = Arc::new(
        WalWriter::new(
            temp_dir.path(),
            *node.as_bytes(),
            2,
            WalConfig::new(16 * 1024 * 1024).expect("restart config"),
        )
        .expect("restart writer"),
    );
    let current = crate::stream_identity::StreamIdentity::new(
        node,
        crate::stream_identity::WriterEpoch::new(2),
    );
    let replay =
        WalReader::open_directory_for_recovery(temp_dir.path(), current).expect("restart reader");
    let mut restart_commits = 0_usize;
    replay
        .for_each_stream_record_accounted(
            None,
            Some(restarted.as_ref()),
            None,
            |_, _, accounted| {
                let (_, record, memory) = accounted.into_parts();
                drop(memory);
                if record.is_commit() {
                    restart_commits = restart_commits.saturating_add(1);
                    if restart_commits == 2 {
                        let wal = restarted.handle_for_shard(usize::from(shard))?;
                        wal.retain_segments(std::slice::from_ref(&segment))?;
                        wal.retire_segments(std::slice::from_ref(&segment))?;
                        assert!(segment.path.exists(), "reader pin precedes final unlink");
                    }
                }
                Ok(restart_commits == 2)
            },
        )
        .expect("restart replay");
    assert_eq!(restart_commits, 2, "restart recovers the unread group");
    assert!(!segment.path.exists(), "final EOF releases the segment pin");
    restarted
        .handle_for_shard(usize::from(shard))
        .expect("retry handle")
        .retire_segments(std::slice::from_ref(&segment))
        .expect("retirement retry is idempotent");
}

/// Fresh replay removes a closed segment whose groups are already watermarked.
#[test]
fn replay_segment_pin_retires_fully_watermarked_segment() {
    let temp_dir = TempDir::new().expect("WAL root");
    let node = crate::stream_identity::NodeId::generate();
    let seal_key = test_seal_key(crate::test_support::tenant());
    let writer = WalWriter::new(
        temp_dir.path(),
        *node.as_bytes(),
        1,
        WalConfig::new(16 * 1024 * 1024).expect("single-segment config"),
    )
    .expect("first writer");
    let (first_batch, second_batch, shard) = ([3; 16], [4; 16], appender(&seal_key));
    for batch_id in [first_batch, second_batch] {
        writer
            .append_and_commit_for_replay_test(&seal_key, batch_id, b"payload")
            .expect("append replay group");
    }
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    assert_eq!(reader.segments.len(), 1, "both groups share one segment");
    let segment = reader.segments[0].reference();
    let records = reader.read_all_records().expect("read records");
    for record in records.iter().filter(|record| record.is_slice()) {
        assert_eq!(
            decode_slice_payload(&record.payload)
                .expect("slice payload")
                .seal_key,
            seal_key
        );
    }
    let sealed_lsn = records
        .into_iter()
        .map(|record| record.lsn)
        .max()
        .expect("terminal commit LSN");
    let stream = crate::stream_identity::StreamIdentity::new(
        node,
        crate::stream_identity::WriterEpoch::new(1),
    );
    let mut manifest = crate::scribe::manifest::Manifest::new(stream);
    manifest.update_sealed_lsn(&seal_key, sealed_lsn);
    let manifest_path = crate::scribe::replay::shard_manifest_path(temp_dir.path(), stream, shard);
    std::fs::create_dir_all(manifest_path.parent().expect("shard directory"))
        .expect("shard manifest directory");
    crate::scribe::manifest::write_atomic(&manifest_path, &manifest).expect("sealed manifest");
    assert_eq!(
        crate::scribe::manifest::read_manifest(&manifest_path)
            .expect("manifest read")
            .expect("manifest exists")
            .get_sealed_lsn(&seal_key),
        Some(sealed_lsn)
    );
    assert!(
        segment.path.exists(),
        "crash leaves the sealed segment behind"
    );
    drop(reader);
    drop(writer);

    let restarted = WalWriter::new(
        temp_dir.path(),
        *node.as_bytes(),
        2,
        WalConfig::new(16 * 1024 * 1024).expect("restart config"),
    )
    .expect("restart writer");
    let current = crate::stream_identity::StreamIdentity::new(
        node,
        crate::stream_identity::WriterEpoch::new(2),
    );
    crate::scribe::replay::replay_wal_directory_stream_accounted(
        temp_dir.path(),
        Some(current),
        None,
        Some(&restarted),
        None,
        None,
        |_| panic!("fully watermarked groups must not be republished"),
    )
    .expect("sealed replay cleanup");
    assert!(
        !segment.path.exists(),
        "safe EOF removes the fully watermarked closed segment"
    );
}

/// A filesystem retirement failure preserves the source path for a later retry.
#[test]
fn segment_retirement_failure_preserves_retryable_source() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writer =
        WalWriter::new(temp_dir.path(), [13_u8; 16], 1, WalConfig::default()).expect("writer");
    let blocked_path = temp_dir.path().join("closed-segment-directory");
    std::fs::create_dir(&blocked_path).expect("blocked retirement path");
    let segment = WalSegmentRef {
        path: blocked_path.clone(),
    };

    let error = writer
        .retire_segments(VOLUME_LANE, &[segment])
        .expect_err("directory cannot be retired as a WAL file");
    assert!(error.to_string().contains("retirement failed"));
    assert!(
        blocked_path.is_dir(),
        "failed retirement must remain retryable"
    );
}

#[test]
fn wal_segment_roll_is_atomic_across_crash() {
    let temp_dir = TempDir::new().expect("temp dir");
    let node_id = [5u8; 16];
    let tenant_id = crate::test_support::tenant();

    let writer = WalWriter::new(temp_dir.path(), node_id, 1, WalConfig::default()).expect("writer");

    // Write 2 appends to segment 0.  Use the same batch_id so both writes
    // route to the same shard and land in a single segment.  The WAL does
    // not deduplicate; both records are stored.
    let batch_id = [1u8; 16];
    writer
        .append_and_fsync_for_test(&test_seal_key(tenant_id), batch_id, b"data1")
        .expect("append 1");
    writer
        .append_and_fsync_for_test(&test_seal_key(tenant_id), batch_id, b"data2")
        .expect("append 2");

    // Manually create a .tmp file to simulate crash during segment creation
    let tmp_path = temp_dir.path().join("seg-1.arrow.tmp");
    std::fs::write(&tmp_path, b"incomplete segment data").expect("write tmp file");

    // Reopen directory — should ignore .tmp files
    let reader = WalReader::open_directory_unfiltered(temp_dir.path()).expect("reader");
    assert_eq!(
        reader.segments.len(),
        1,
        "only complete segment should load"
    );

    // Verify segment 0 reads cleanly
    let records = reader.read_all_records().expect("read records");
    assert_eq!(records.len(), 2);

    // Verify seg-1.arrow does not exist
    let seg1_path = temp_dir.path().join("seg-1.arrow");
    assert!(!seg1_path.exists(), "seg-1.arrow should not exist");
}

#[test]
fn wal_reader_filters_segments_by_stream_identity() {
    let temp_dir = TempDir::new().expect("temp dir");
    let expected_node = [6u8; 16];
    let foreign_node = [7u8; 16];
    let expected_stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::from_bytes(expected_node)),
        crate::stream_identity::WriterEpoch::new(3),
    );

    let expected_writer = WalWriter::new(temp_dir.path(), expected_node, 3, WalConfig::default())
        .expect("expected writer");
    expected_writer
        .append_and_fsync_for_test(
            &test_seal_key(crate::test_support::tenant()),
            [1u8; 16],
            b"data",
        )
        .expect("expected append");

    let foreign_segment_path = temp_dir.path().join("foreign.wal");
    let foreign_segment = WalSegment::create(
        &foreign_segment_path,
        SegmentHeader::new(foreign_node, 9, 0, 0),
    )
    .expect("foreign segment");
    foreign_segment
        .append_and_fsync(&WalRecord::new(
            WalLsn::new(0),
            2,
            [2u8; 16],
            b"foreign".to_vec(),
        ))
        .expect("foreign append");

    let reader =
        WalReader::open_directory(temp_dir.path(), expected_stream).expect("filtered reader");
    assert_eq!(
        reader.read_all_records().expect("filtered records").len(),
        1,
        "the expected stream's data records remain readable"
    );

    let unfiltered =
        WalReader::open_directory_unfiltered(temp_dir.path()).expect("unfiltered reader");
    assert_eq!(
        unfiltered
            .read_all_records()
            .expect("unfiltered records")
            .len(),
        2,
        "the test fixture contains both expected and foreign segments"
    );
}

#[test]
fn wal_io_maps_storage_full_to_507_error() {
    let error = wal_io_error(
        "test WAL write",
        &io::Error::new(io::ErrorKind::StorageFull, "injected full disk"),
    );
    assert!(matches!(error, ScribeError::WalDiskFull));

    let error = wal_io_error("test WAL write", &io::Error::from_raw_os_error(28));
    assert!(matches!(error, ScribeError::WalDiskFull));
}

#[test]
fn prepared_encoded_len_matches_actual_for_payload_boundaries() {
    let key = test_seal_key(crate::test_support::tenant());
    for size in [0, 1, 255, 256, 4096] {
        let prepared = PreparedWalAppend::new(WalLsn::ZERO, [7; 16], Bytes::from(vec![2; size]))
            .for_slice(key.clone(), [3; 32]);
        let actual = prepared.record().expect("record").encode(0).len();
        assert_eq!(prepared.encoded_len().expect("encoded len"), actual);
    }
}

/// A released segment survives a failed deletion and is removed by the
/// next retirement pass.
///
/// The segment is the idle volume's current one, so its release detaches
/// it for deletion.
///
/// # Panics
///
/// Panics if the release from a read-only directory succeeds or loses the
/// file, or if a later empty pass leaves it on disk.
#[test]
fn released_segment_deletion_retries_until_it_succeeds() {
    use std::os::unix::fs::PermissionsExt;
    let temp_dir = TempDir::new().expect("temp dir");
    let key = test_seal_key(crate::test_support::tenant());
    let writer =
        WalWriter::new(temp_dir.path(), [23; 16], 1, WalConfig::default()).expect("writer");
    writer
        .append_and_fsync_for_test(&key, [3; 16], b"data")
        .expect("append");
    let segment = WalReader::open_directory_unfiltered(temp_dir.path())
        .expect("reader")
        .segments
        .first()
        .expect("segment")
        .reference();
    let shard_dir = segment.path.parent().expect("shard directory");
    std::fs::set_permissions(shard_dir, std::fs::Permissions::from_mode(0o500))
        .expect("read-only shard directory");
    let refused = writer.retire_segments(appender(&key), std::slice::from_ref(&segment));
    std::fs::set_permissions(shard_dir, std::fs::Permissions::from_mode(0o700))
        .expect("writable shard directory");
    refused.expect_err("removal from a read-only directory fails");
    assert!(segment.path.exists());
    writer
        .retire_segments(VOLUME_LANE, &[])
        .expect("retry pass");
    assert!(!segment.path.exists(), "the deferred deletion was retried");
}

/// Proves production append streams borrowed payloads without frame copies.
#[test]
fn append_streams_without_frame_encoding() {
    let _guard = WAL_FAULT_LOCK.lock().expect("test hook lock");
    let temp_dir = TempDir::new().expect("temp dir");
    let writer =
        WalWriter::new(temp_dir.path(), [22; 16], 1, WalConfig::default()).expect("writer");
    let key = test_seal_key(crate::test_support::tenant());
    WAL_ENCODE_COUNT.with(|count| count.set(0));
    WAL_COUNT_ACTIVE.store(true, Ordering::Relaxed);
    writer
        .append_and_fsync_for_test(&key, [2; 16], b"data")
        .expect("append");
    assert_eq!(WAL_ENCODE_COUNT.with(std::cell::Cell::get), 0);
    WAL_COUNT_ACTIVE.store(false, Ordering::Relaxed);
}

#[test]
fn partial_write_rolls_back_and_allows_later_append() {
    let _guard = WAL_FAULT_LOCK.lock().expect("test hook lock");
    WAL_PARTIAL_WRITE.with(|flag| flag.set(false));
    let temp_dir = TempDir::new().expect("temp dir");
    let writer =
        WalWriter::new(temp_dir.path(), [25; 16], 1, WalConfig::default()).expect("writer");
    let key = test_seal_key(crate::test_support::tenant());
    WAL_PARTIAL_WRITE.with(|flag| flag.set(true));
    let error = writer
        .append_and_fsync_for_test(&key, [6; 16], b"data")
        .expect_err("partial write must fail");
    assert!(matches!(error, ScribeError::Internal { .. }));
    writer
        .append_and_fsync_for_test(&key, [7; 16], b"data")
        .expect("state lock and later append remain usable");
}

/// Physical append and fsync failures retain errors and exact failed evidence.
#[test]
fn wal_injected_failures_emit_exact_failed_attempts_without_fabricated_bytes() {
    let _guard = WAL_FAULT_LOCK.lock().expect("test hook lock");
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let directory = TempDir::new().expect("temporary WAL directory");
        let writer =
            WalWriter::new(directory.path(), [26; 16], 1, WalConfig::default()).expect("writer");
        let key = test_seal_key(crate::test_support::tenant());
        WAL_PARTIAL_WRITE.with(|flag| flag.set(true));
        let append_error = writer
            .append_and_fsync_for_test(&key, [1; 16], b"data")
            .expect_err("injected append failure");
        assert!(matches!(append_error, ScribeError::Internal { .. }));
        let after_append_failure = recorder.snapshot();
        assert_eq!(
            after_append_failure
                .counters
                .get("bifrost_scribe_wal_append_bytes_total"),
            None
        );
        writer.trip_sync_failure_for_test();
        let sync_error = writer
            .append_and_fsync_for_test(&key, [2; 16], b"data")
            .expect_err("injected sync failure");
        assert!(matches!(sync_error, ScribeError::Internal { .. }));
    });
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_wal_append_total{outcome=\"failed\"}"),
        Some(&1)
    );
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_wal_fsync_total{outcome=\"failed\"}"),
        Some(&1)
    );
}

/// A failed sync after the record is written faults only this WAL.
///
/// Later appends are refused before mutation, the signal the owning role
/// watches fires, and retirement keeps every file for restart replay.
///
/// # Panics
///
/// Panics when the WAL is not faulted, a later append is admitted, or a
/// retired segment file is deleted while faulted.
#[test]
fn sync_fault_is_sticky_and_keeps_files() {
    let directory = TempDir::new().expect("temporary WAL directory");
    let writer =
        WalWriter::new(directory.path(), [31; 16], 1, WalConfig::default()).expect("WAL writer");
    let key = test_seal_key(crate::test_support::tenant());
    let signal = writer.fault_signal();
    writer.trip_sync_failure_for_test();
    writer
        .append_and_fsync_for_test(&key, [1; 16], b"data")
        .expect_err("injected sync failure");
    assert!(writer.is_faulted() && signal.is_cancelled());
    let written = wal_file_bytes_for_test(directory.path());
    assert!(written > 0, "the ambiguous record stays on disk");

    let refused = writer
        .append_and_fsync_for_test(&key, [2; 16], b"data")
        .expect_err("faulted WAL refuses appends");
    assert!(matches!(refused, ScribeError::IngressClosed), "{refused:?}");
    let segments: Vec<PathBuf> = std::fs::read_dir(directory.path())
        .expect("WAL directory")
        .map(|entry| entry.expect("WAL entry").path())
        .collect();
    writer
        .delete_closed_segments(&segments)
        .expect("faulted retirement defers");
    assert_eq!(wal_file_bytes_for_test(directory.path()), written);
}

/// A full device refuses the next append before WAL mutation, and appends
/// resume as soon as the device has space again.
///
/// There is no WAL-only latch or capacity ledger: the append's own
/// filesystem outcome is the only decision.
///
/// # Panics
///
/// Panics when the refused append is not `WalDiskFull`, leaves WAL bytes
/// behind, or the append after space returns is still refused.
#[test]
fn wal_capacity_refusal_is_not_sticky() {
    let directory = TempDir::new().expect("temporary WAL directory");
    let writer =
        WalWriter::new(directory.path(), [30; 16], 1, WalConfig::default()).expect("WAL writer");
    let key = test_seal_key(crate::test_support::tenant());
    writer
        .append_and_fsync_for_test(&key, [1; 16], b"data")
        .expect("durable append");
    let before = wal_file_bytes_for_test(directory.path());

    writer.set_device_full_for_test(true);
    let refusal = writer
        .append_and_fsync_for_test(&key, [2; 16], b"data")
        .expect_err("a full device refuses the append");
    assert!(matches!(refusal, ScribeError::WalDiskFull), "{refusal:?}");
    assert_eq!(
        wal_file_bytes_for_test(directory.path()),
        before,
        "the refused append wrote nothing"
    );

    writer.set_device_full_for_test(false);
    writer
        .append_and_fsync_for_test(&key, [2; 16], b"data")
        .expect("appends resume once space returns");
}

/// Torn-tail recovery emits one successful fsync for its one physical repair sync.
#[test]
fn recovery_tail_repair_reconciles_physical_and_telemetry_fsync_delta() {
    WAL_RECOVERY_SYNC_COUNT.with(|count| count.set(0));
    let directory = TempDir::new().expect("temporary WAL directory");
    let writer =
        WalWriter::new(directory.path(), [27; 16], 1, WalConfig::default()).expect("writer");
    writer
        .append_and_fsync_for_test(
            &test_seal_key(crate::test_support::tenant()),
            [1; 16],
            b"data",
        )
        .expect("durable fixture");
    let reader = WalReader::open_directory_unfiltered(directory.path()).expect("reader");
    let path = reader.segments[0].reference().path;
    drop(reader);
    OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open WAL tail")
        .write_all(b"torn")
        .expect("append torn tail");

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let repaired =
            WalReader::open_directory_unfiltered(directory.path()).expect("repair reader");
        repaired.read_all_records().expect("repair torn tail");
    });
    let physical = WAL_RECOVERY_SYNC_COUNT.with(std::cell::Cell::get);
    assert_eq!(physical, 1);
    assert_eq!(
        recorder
            .snapshot()
            .counters
            .get("bifrost_scribe_wal_fsync_total{outcome=\"success\"}"),
        Some(&physical)
    );
}
