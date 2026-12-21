//! Write-Ahead Log (WAL) for Scribe — crash-consistent framed records.
//!
//! Every prepared partition slice emits one self-describing v8 `SLICE` record.
//! After
//! all ordered slices are durable, one `COMMIT` record authenticates their
//! complete digest before replay may restore any of them.
//!
//! Segment format per `scribe/00-architecture.md §Crash-consistent WAL format`:
//! - Fixed 64-byte header with magic, version, `node_id`, `writer_epoch`, CRC
//! - Fixed 72-byte framed-record headers plus payload and CRC32C trailers
//! - `SLICE` records carrying tenant/batch/ordinal identity and payload
//! - `COMMIT` records carrying the closed slice-set digest
//! - Atomic segment rollover: write-fsync-rename-fsync-parent; a retired
//!   segment is recycled into the next one, overwritten in place
//! - Every record header names its segment, so a recycled file's stale
//!   records end the chain like any other bad record
//! - Torn-tail truncation only for incomplete final writes; CRC, structure, and
//!   monotonicity failures in a committed prefix fail closed
//!
//! Version 8 is the only accepted format. Earlier segment versions are rejected
//! before replay.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use uuid::Uuid;
use wyrd_spec::ids::DataTenantId;

use crate::catalog::PhysicalPartition;
use crate::catalog::TableRef;
use crate::contracts::ScribeError;
use crate::resources::{ScribeMemoryLease, ScribeResources};
use crate::scribe::seal_key::SealKey;
use crate::stream_identity::StreamIdentity;
use crate::tables::identity::{ContentDigest, ContentHasher, DIGEST_BYTES};
use wyrd_spec::vala::ids::TableVersion;

/// Record one physical WAL append attempt while preserving its original result.
fn record_wal_append(result: &Result<(), ScribeError>, bytes: usize, started: Instant) {
    let outcome = if result.is_ok() { "success" } else { "failed" };
    metrics::counter!("bifrost_scribe_wal_append_total", "outcome" => outcome).increment(1);
    metrics::histogram!("bifrost_scribe_wal_append_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
    if result.is_ok() {
        metrics::counter!("bifrost_scribe_wal_append_bytes_total").increment(bytes as u64);
    }
}

/// Record one physical WAL fsync attempt while preserving its original result.
fn record_wal_fsync(result: &Result<(), ScribeError>, started: Instant) {
    let outcome = if result.is_ok() { "success" } else { "failed" };
    metrics::counter!("bifrost_scribe_wal_fsync_total", "outcome" => outcome).increment(1);
    metrics::histogram!("bifrost_scribe_wal_fsync_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
}

#[cfg(test)]
static WAL_COUNT_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
thread_local! {
    /// Replay payload allocations observed on this thread.
    ///
    /// Thread-local rather than a process-wide static so a test that asserts an
    /// exact count is not perturbed by replays other tests drive concurrently.
    /// Replay decode is synchronous, so the allocation is always counted on the
    /// thread that requested it.
    static WAL_REPLAY_PAYLOAD_ALLOCATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static WAL_ENCODE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static WAL_PARTIAL_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WAL_RECOVERY_SYNC_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// One-shot injection that forces the next `retain_segments` call on this
    /// thread to fail before it mutates any retention refcount. Self-consuming
    /// (`replace(false)`), mirroring `WAL_PARTIAL_WRITE`, so a retried retain
    /// after the forced failure succeeds. Lets a seal-path test drive the
    /// state-A retention-failure branch without a poisoned mutex.
    static WAL_FAIL_RETAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
static WAL_FAULT_LOCK: Mutex<()> = Mutex::new(());

/// Arm a one-shot forced failure of the next `retain_segments` call on the
/// calling thread.
///
/// Consumed on the next `retain_segments`, which then fails before mutating any
/// retention refcount; subsequent calls (a retry) succeed. Seal-path tests in
/// sibling modules use this to drive the retention-failure branch that
/// otherwise fires only on a poisoned `retirement_refs` mutex. The flag is
/// thread-local, so arm it on the same thread that invokes the retention.
#[cfg(test)]
pub(crate) fn arm_retain_failure_for_test() {
    WAL_FAIL_RETAIN.with(|flag| flag.set(true));
}

/// WAL log sequence number — monotonic per `(node_id, writer_epoch)` stream.
///
/// LSNs are never comparable across different pods or different epochs of the
/// same pod. Each epoch starts a fresh LSN sequence at 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WalLsn(u64);

impl WalLsn {
    /// A bound above every LSN an epoch assigns: retiring below it releases
    /// every append a shard made.
    pub(crate) const END: Self = Self(u64::MAX);

    /// Construct a WAL LSN from a raw u64.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the raw u64 value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The zero LSN — the first LSN in a new epoch stream.
    pub const ZERO: Self = Self(0);
}

impl std::fmt::Display for WalLsn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// WAL segment header (fixed 64 bytes).
///
/// Written once at segment creation; immutable for the segment's lifetime.
#[derive(Debug, Clone)]
pub struct SegmentHeader {
    /// Magic bytes: 0x57415257 ("WRAW" — Wyrd Redux Arrow Wal).
    pub magic: u32,
    /// Format version: 9 for segments this writer creates, 8 for older
    /// per-shard segments that replay still reads.
    pub version: u16,
    /// Reserved field (must be zero).
    pub reserved: u16,
    /// Stable pod identifier (uuid).
    pub node_id: [u8; 16],
    /// Writer epoch from `vala.cluster_nodes.fencing_token`.
    pub writer_epoch: i64,
    /// Monotonic segment sequence number per stream.
    pub seg_seq: u64,
    /// WAL lane that owns this segment: the recorded shard of every record in
    /// a v8 segment, and the volume's one lane (0) for v9 segments, whose
    /// records each carry their own shard.
    pub shard_id: u8,
    /// CRC32C over the preceding 60 bytes.
    pub crc32c: u32,
}

const WAL_MAGIC: u32 = 0x5741_5257; // "WRAW"
/// The WAL version this Scribe writes: records carry their recorded shard.
const WAL_VERSION: u16 = 9;
/// The older per-shard WAL version replay still reads; its records take
/// their shard from the segment header.
const WAL_VERSION_V8: u16 = 8;
/// The one lane every shard of a volume appends to.
///
/// All shards share one segment chain so one sync covers every shard's
/// waiting group; fences, the retirement frontier and free segments stay
/// keyed by this lane, while each record names the shard that wrote it.
const VOLUME_LANE: u8 = 0;
/// Bit offset of the recorded shard inside a v9 record's flags word.
const RECORD_SHARD_SHIFT: u32 = 16;
/// The flag bits naming a v9 record's kind.
const RECORD_KIND_MASK: u32 = 0xFFFF;
const SEGMENT_HEADER_SIZE: usize = 64;
#[cfg(test)]
const APPEND_FRAME_MAGIC_V3: [u8; 4] = *b"SWF3";
/// Fixed byte length of every v8 record header before its payload and CRC.
const RECORD_HEADER_SIZE: usize = 72;
/// `u16` wire encoding of the immutable v8 record-header length.
const RECORD_HEADER_SIZE_U16: u16 = 72;
/// Exact v8 record magic.
const RECORD_MAGIC: [u8; 8] = *b"WYRDWAL8";

/// Exact magic prefixing every v8 COMMIT payload.
const COMMIT_PAYLOAD_MAGIC: [u8; 4] = *b"S7CM";
/// Exact encoded width of a v8 COMMIT payload.
///
/// The layout is fixed and total: magic, WAL digest, logical digest, request
/// identity. A COMMIT record whose declared payload is any other length is
/// refused rather than interpreted, so a record written by a different format
/// can never be read as a truncated or extended identity.
const COMMIT_PAYLOAD_BYTES: usize = COMMIT_PAYLOAD_MAGIC.len() + 2 * DIGEST_BYTES + 16;

/// Complete batch identity carried by one terminal v8 COMMIT record.
///
/// A batch has two distinct identities and the terminal record persists both,
/// because each answers a question the other cannot.
///
/// `wal_digest` binds the exact ordered WAL slice frames this attempt wrote. It
/// is what proves a replayed slice set is the one the commit closed, and it is
/// framing-specific: it covers this attempt's exact slice boundaries and
/// managed correlation columns.
///
/// `logical_digest` identifies the rows independently of that framing. It is
/// the value the durable SQL fence stores, so replay must present it verbatim
/// rather than derive something else. Persisting it here is what removes the
/// need for recovery to decode Arrow payloads purely to reconstruct a
/// deduplication key: the live path computes it once, during preprocessing, and
/// replay reads the same durable field.
///
/// `request_id` is the lineage correlation the durable Scribe batch fence
/// stores. It is carried here because replay must reproduce the fence row
/// verbatim without consulting any other durable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCommitIdentity {
    /// XXH3-128 over this attempt's ordered slice frames.
    pub wal_digest: ContentDigest,
    /// XXH3-128 over the batch's attempt-independent logical row identity.
    pub logical_digest: ContentDigest,
    /// Request correlation recorded by the durable batch-commit fence.
    pub request_id: [u8; 16],
}

impl WalCommitIdentity {
    /// Encodes the fixed-width COMMIT payload.
    #[must_use]
    pub fn encode(&self) -> [u8; COMMIT_PAYLOAD_BYTES] {
        let mut encoded = [0_u8; COMMIT_PAYLOAD_BYTES];
        encoded[0..4].copy_from_slice(&COMMIT_PAYLOAD_MAGIC);
        let logical = 4 + DIGEST_BYTES;
        let request = logical + DIGEST_BYTES;
        encoded[4..logical].copy_from_slice(&self.wal_digest);
        encoded[logical..request].copy_from_slice(&self.logical_digest);
        encoded[request..].copy_from_slice(&self.request_id);
        encoded
    }

    /// Decodes one terminal COMMIT payload.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the payload is not exactly
    /// [`COMMIT_PAYLOAD_BYTES`] long or does not carry the v8 COMMIT magic.
    pub fn decode(payload: &[u8]) -> Result<Self, ScribeError> {
        if payload.len() != COMMIT_PAYLOAD_BYTES {
            return Err(ScribeError::Internal {
                detail: format!(
                    "WAL v8 COMMIT payload is {} bytes, expected {COMMIT_PAYLOAD_BYTES}",
                    payload.len()
                ),
            });
        }
        if payload[0..4] != COMMIT_PAYLOAD_MAGIC {
            return Err(ScribeError::Internal {
                detail: "WAL v8 COMMIT payload magic mismatch".to_owned(),
            });
        }
        let logical = 4 + DIGEST_BYTES;
        let request = logical + DIGEST_BYTES;
        let mut wal_digest = [0_u8; DIGEST_BYTES];
        wal_digest.copy_from_slice(&payload[4..logical]);
        let mut logical_digest = [0_u8; DIGEST_BYTES];
        logical_digest.copy_from_slice(&payload[logical..request]);
        let mut request_id = [0_u8; 16];
        request_id.copy_from_slice(&payload[request..]);
        Ok(Self {
            wal_digest,
            logical_digest,
            request_id,
        })
    }
}

/// A record carrying one ordered batch slice.
const RECORD_FLAG_SLICE: u32 = 1;
/// A record carrying the digest that closes one ordered slice set.
const RECORD_FLAG_COMMIT: u32 = 2;
/// Maximum number of eligible WAL files considered during one V1 recovery.
const WAL_RECOVERY_FILE_LIMIT: usize = 4_096;
/// Retired segment files one shard keeps to recycle into its next segments.
///
/// ponytail: fixed at two, the most a shard's alternating rollover and
/// retirement consume; each costs up to one segment of disk.
const FREE_SEGMENTS_PER_SHARD: usize = 2;

/// Maximum UTF-8 path length accepted for one eligible recovery file.
const WAL_RECOVERY_PATH_LIMIT: usize = 4_096;

impl SegmentHeader {
    /// The low 32 bits of `seg_seq`, written into every record of this segment.
    ///
    /// A recycled file still holds an older segment's records past the new
    /// tail; their tag differs, so replay reads them as bad records.
    #[must_use]
    pub fn record_tag(&self) -> u32 {
        let bytes = self.seg_seq.to_le_bytes();
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    /// Construct a new segment header.
    #[must_use]
    pub fn new(node_id: [u8; 16], writer_epoch: i64, seg_seq: u64, shard_id: u8) -> Self {
        let mut header = Self {
            magic: WAL_MAGIC,
            version: WAL_VERSION,
            reserved: 0,
            node_id,
            writer_epoch,
            seg_seq,
            shard_id,
            crc32c: 0,
        };
        header.crc32c = header.compute_crc();
        header
    }

    /// Encode the header to bytes (64 bytes).
    #[must_use]
    pub fn encode(&self) -> [u8; SEGMENT_HEADER_SIZE] {
        let mut buf = [0u8; SEGMENT_HEADER_SIZE];
        buf[0..4].copy_from_slice(&self.magic.to_le_bytes());
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.reserved.to_le_bytes());
        buf[8..24].copy_from_slice(&self.node_id);
        buf[24..32].copy_from_slice(&self.writer_epoch.to_le_bytes());
        buf[32] = self.shard_id;
        buf[40..48].copy_from_slice(&self.seg_seq.to_le_bytes());
        // crc32c is stored at [60..64] when we finalize, but not yet
        buf
    }

    /// Decode a segment header from bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the magic, version, reserved
    /// fields, or header checksum violates WAL v8 framing.
    pub fn decode(buf: &[u8; SEGMENT_HEADER_SIZE]) -> Result<Self, ScribeError> {
        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if magic != WAL_MAGIC {
            return Err(ScribeError::Internal {
                detail: format!("invalid WAL magic: {magic:#x}"),
            });
        }

        let version = u16::from_le_bytes([buf[4], buf[5]]);
        let reserved = u16::from_le_bytes([buf[6], buf[7]]);
        let mut node_id = [0u8; 16];
        node_id.copy_from_slice(&buf[8..24]);
        let writer_epoch = i64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        let shard_id = buf[32];
        if buf[33..40].iter().any(|byte| *byte != 0) || buf[48..60].iter().any(|byte| *byte != 0) {
            return Err(ScribeError::Internal {
                detail: "segment header reserved bytes non-zero".to_owned(),
            });
        }
        let seg_seq = u64::from_le_bytes([
            buf[40], buf[41], buf[42], buf[43], buf[44], buf[45], buf[46], buf[47],
        ]);

        let crc32c = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]);

        let header = Self {
            magic,
            version,
            reserved,
            node_id,
            writer_epoch,
            seg_seq,
            shard_id,
            crc32c,
        };

        // Verify CRC
        if header.compute_crc() != crc32c {
            return Err(ScribeError::Internal {
                detail: "segment header CRC mismatch".to_string(),
            });
        }

        if !matches!(version, WAL_VERSION | WAL_VERSION_V8) {
            return Err(ScribeError::UnsupportedWalVersion { version });
        }

        if reserved != 0 {
            return Err(ScribeError::Internal {
                detail: "segment header reserved bits non-zero".to_string(),
            });
        }

        Ok(header)
    }

    fn compute_crc(&self) -> u32 {
        // CRC is computed over the first 60 bytes (everything except the CRC itself at [60..64])
        let encoded = self.encode();
        crc32c_hash(&encoded[0..60])
    }

    /// Write the complete header including CRC to the given writer.
    pub fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let mut buf = self.encode();
        // Overwrite the last 4 bytes with the CRC
        buf[60..64].copy_from_slice(&self.crc32c.to_le_bytes());
        writer.write_all(&buf)
    }
}

/// WAL record — a v8 slice or commit framed entry.
///
/// Its fixed 72-byte little-endian header is followed by its declared payload
/// and a CRC32C trailer over both. A record never carries a mixed flag set.
///
#[derive(Debug, Clone)]
pub struct WalRecord {
    /// LSN for this record (monotonic per stream).
    pub lsn: WalLsn,
    /// Exactly one of `RECORD_FLAG_SLICE` or `RECORD_FLAG_COMMIT`.
    pub flags: u32,
    /// Authenticated tenant owning the record.
    pub tenant_id: [u8; 16],
    /// Batch ID for deduplication of the complete slice-set record.
    pub batch_id: [u8; 16],
    /// Zero-based slice ordinal, or the closing slice count for a commit.
    pub slice_index: u32,
    /// Total slices in the batch's ordered slice set.
    pub slice_count: u32,
    /// Shard that wrote a v9 record; `None` for a v8 record, whose shard is
    /// its segment header's.
    pub shard_id: Option<u8>,
    /// Self-describing slice payload.
    pub payload: Vec<u8>,
}

/// Validated fixed v8 record header retained while replay selects the next LSN.
///
/// The header contains no scalable payload allocation. Replay can therefore
/// peek across the fixed shard set, choose the stream-wide next record, and
/// allocate only that record's declared payload.
#[derive(Debug)]
struct DecodedWalRecordHeader {
    /// Exact header bytes included in the frame CRC.
    encoded: [u8; RECORD_HEADER_SIZE],
    /// Stream-wide log sequence number.
    lsn: WalLsn,
    /// Validated SLICE or COMMIT flag.
    flags: u32,
    /// Authenticated tenant identity.
    tenant_id: [u8; 16],
    /// Stable logical batch identity.
    batch_id: [u8; 16],
    /// Slice ordinal or terminal slice count.
    slice_index: u32,
    /// Closed slice-set cardinality.
    slice_count: u32,
    /// Recorded shard of a v9 record, `None` for v8.
    shard_id: Option<u8>,
    /// Checked payload length declared by the frame.
    payload_len: u32,
}

impl DecodedWalRecordHeader {
    /// Returns the exact payload bytes that replay must admit before allocation.
    #[must_use]
    fn payload_bytes(&self) -> usize {
        usize::try_from(self.payload_len).expect("u32 fits usize on supported targets")
    }
}

/// Explicit WAL sizing used by every Scribe writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalConfig {
    /// Maximum segment bytes before a non-empty segment rolls.
    pub segment_bytes: u64,
}

impl WalConfig {
    /// Construct a validated WAL configuration.
    pub fn new(segment_bytes: u64) -> Result<Self, ScribeError> {
        if segment_bytes == 0 {
            return Err(ScribeError::Internal {
                detail: "WAL segment_bytes must be greater than zero".to_owned(),
            });
        }
        Ok(Self { segment_bytes })
    }
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            segment_bytes: 512 * 1024 * 1024,
        }
    }
}

/// A day slice prepared without allocating the final WAL frame.
#[derive(Debug)]
pub(crate) struct PreparedWalAppend {
    pub(crate) lsn: WalLsn,
    pub(crate) batch_id: [u8; 16],
    pub(crate) data: Bytes,
    pub(crate) seal_key: Option<SealKey>,
    pub(crate) schema_fingerprint: [u8; 32],
    /// Stable logical Arrow digest excluding volatile managed correlation columns.
    pub(crate) logical_data_digest: ContentDigest,
    /// Stable logical Arrow buffer length covered by `logical_data_digest`.
    pub(crate) logical_data_len: u32,
    pub(crate) shard_id: Option<u8>,
    /// Ordered ordinal assigned by the preprocessor before WAL allocation.
    pub(crate) slice_index: u32,
    /// Total slices in this batch's closed set.
    pub(crate) slice_count: u32,
    /// Terminal identity when this prepared record closes a batch slice set.
    pub(crate) commit_identity: Option<WalCommitIdentity>,
    /// Authenticated tenant encoded by a terminal commit record.
    pub(crate) commit_tenant: Option<[u8; 16]>,
}

/// Result of one append, including every segment whose bytes were touched.
#[derive(Debug)]
pub(crate) struct WalAppendResult {
    pub(crate) lsn: WalLsn,
    #[cfg(feature = "bench-support")]
    pub(crate) encoded_bytes: u64,
    pub(crate) touched_segments: Vec<Arc<WalSegment>>,
    /// Digest of the exact payload protected by this record's CRC.
    pub(crate) payload_digest: ContentDigest,
    /// Exact payload length represented by the digest.
    pub(crate) payload_len: u32,
}

impl PreparedWalAppend {
    /// Prepares one slice record whose payload is `data`, one contiguous
    /// Arrow IPC stream the WAL writes in a single vectored write.
    pub(crate) fn new(lsn: WalLsn, batch_id: [u8; 16], data: Bytes) -> Self {
        Self {
            lsn,
            batch_id,
            data,
            seal_key: None,
            schema_fingerprint: [0; 32],
            logical_data_digest: [0; DIGEST_BYTES],
            logical_data_len: 0,
            shard_id: None,
            slice_index: 0,
            slice_count: 1,
            commit_identity: None,
            commit_tenant: None,
        }
    }

    /// Builds a terminal v8 commit record carrying the batch's complete identity.
    ///
    /// `identity` is computed once on the live path and is the only place the
    /// batch's logical row identity becomes durable in the WAL. Replay reads it
    /// back verbatim rather than reconstructing it from Arrow payloads.
    pub(crate) fn commit(
        batch_id: [u8; 16],
        tenant_id: [u8; 16],
        slice_count: u32,
        identity: WalCommitIdentity,
    ) -> Self {
        Self {
            lsn: WalLsn::ZERO,
            batch_id,
            data: Bytes::new(),
            seal_key: None,
            schema_fingerprint: [0; 32],
            logical_data_digest: [0; DIGEST_BYTES],
            logical_data_len: 0,
            shard_id: None,
            slice_index: slice_count,
            slice_count,
            commit_identity: Some(identity),
            commit_tenant: Some(tenant_id),
        }
    }

    pub(crate) fn for_slice(mut self, seal_key: SealKey, schema_fingerprint: [u8; 32]) -> Self {
        self.seal_key = Some(seal_key);
        self.schema_fingerprint = schema_fingerprint;
        self
    }

    /// Attaches the stable logical Arrow identity computed before WAL append.
    pub(crate) fn with_logical_data_identity(mut self, digest: ContentDigest, len: u32) -> Self {
        self.logical_data_digest = digest;
        self.logical_data_len = len;
        self
    }

    /// Updates the ordinal after batch splitting fixes the complete slice count.
    pub(crate) fn assign_slice_ordinal(&mut self, slice_index: u32, slice_count: u32) {
        self.slice_index = slice_index;
        self.slice_count = slice_count;
    }

    /// Computes the exact retained retry identity without allocating a WAL payload.
    ///
    /// # Errors
    ///
    /// Returns an internal invariant error when the prepared slice lacks its
    /// self-describing key or a fixed-width WAL-v8 field cannot represent it.
    pub(crate) fn payload_identity(&self) -> Result<ScribeAppendPayloadIdentity, ScribeError> {
        if self.commit_identity.is_some() {
            return Err(ScribeError::Internal {
                detail: "terminal WAL COMMIT has no retained slice identity".to_owned(),
            });
        }
        let _seal_key = self
            .seal_key
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared WAL append is missing its self-describing seal key".to_owned(),
            })?;
        Ok(ScribeAppendPayloadIdentity {
            batch_id: self.batch_id,
            schema_fingerprint: self.schema_fingerprint,
            data_digest: self.logical_data_digest,
            data_len: self.logical_data_len,
            slice_index: self.slice_index,
            slice_count: self.slice_count,
        })
    }

    fn assign_lsn(&mut self, lsn: WalLsn) {
        self.lsn = lsn;
    }

    #[cfg(test)]
    /// Materializes the prepared record for bounded replay and framing tests.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when required tenant/seal identity is
    /// absent or self-describing payload encoding fails.
    fn record(&self) -> Result<WalRecord, ScribeError> {
        #[cfg(test)]
        if WAL_COUNT_ACTIVE.load(Ordering::Relaxed) {
            WAL_ENCODE_COUNT.with(|count| count.set(count.get() + 1));
        }
        if let Some(identity) = self.commit_identity {
            let tenant_id = self.commit_tenant.ok_or_else(|| ScribeError::Internal {
                detail: "WAL v8 commit is missing its authenticated tenant".to_owned(),
            })?;
            return Ok(WalRecord::commit(
                self.lsn,
                tenant_id,
                self.batch_id,
                self.slice_count,
                identity,
            ));
        }
        let seal_key = self
            .seal_key
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared WAL append is missing its self-describing seal key".to_owned(),
            })?;
        let payload = encode_slice_payload(seal_key, self.schema_fingerprint, &self.data)?;
        Ok(WalRecord::slice(
            self.lsn,
            *seal_key.tenant.as_uuid().as_bytes(),
            self.batch_id,
            self.slice_index,
            self.slice_count,
            payload,
        ))
    }

    /// Returns the exact framed WAL record length without materializing it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when payload sizing fails or framed
    /// length arithmetic overflows.
    pub(crate) fn encoded_len(&self) -> Result<usize, ScribeError> {
        self.payload_len()?
            .checked_add(RECORD_HEADER_SIZE + 4)
            .ok_or_else(|| ScribeError::Internal {
                detail: "encoded WAL record length overflow".to_owned(),
            })
    }

    /// Returns the exact payload length without materializing the payload.
    ///
    /// # Errors
    ///
    /// Returns an internal invariant error when a self-describing field exceeds
    /// its fixed WAL width or checked length arithmetic overflows.
    fn payload_len(&self) -> Result<usize, ScribeError> {
        if self.commit_identity.is_some() {
            return Ok(COMMIT_PAYLOAD_BYTES);
        }
        let seal_key = self
            .seal_key
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared WAL append is missing its self-describing seal key".to_owned(),
            })?;
        let table_len =
            u16::try_from(seal_key.table.namespace.as_str().len() + 1 + seal_key.table.name.len())
                .map_err(|_| ScribeError::Internal {
                    detail: "WAL table FQN exceeds v8 payload limits".to_owned(),
                })?;
        let data_len = u32::try_from(self.data.len()).map_err(|_| ScribeError::Internal {
            detail: "WAL Arrow payload exceeds v8 payload limits".to_owned(),
        })?;
        let payload_len = 58usize
            .saturating_add(usize::from(table_len))
            .saturating_add(2)
            .saturating_add(seal_key.partition.to_bytes().len())
            .saturating_add(TABLE_VERSION_BYTES)
            .saturating_add(usize::try_from(data_len).expect("invariant: u32 fits usize"));
        Ok(payload_len)
    }
}

/// Most pieces one WAL record writes: its header, at most 12 SLICE payload
/// parts, and its CRC.
const MAX_RECORD_PIECES: usize = 14;

/// Writes every byte of `slices` to `writer` in as few vectored writes as it
/// accepts, so one WAL record normally costs one write call.
///
/// Empty slices are skipped, `Interrupted` is retried, and each call's
/// progress advances exactly the bytes it reports, including a write that
/// ends inside a slice.
///
/// # Errors
///
/// Returns `WriteZero` when the writer accepts nothing while bytes remain,
/// and any other write error unchanged; bytes already written stay written,
/// so the caller owns rollback.
fn write_all_vectored(writer: &mut impl Write, mut slices: &mut [IoSlice<'_>]) -> io::Result<()> {
    IoSlice::advance_slices(&mut slices, 0);
    while !slices.is_empty() {
        match writer.write_vectored(slices) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => IoSlice::advance_slices(&mut slices, written),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Streams one prepared record from borrowed payload owners into its segment.
///
/// # Errors
///
/// Returns an invariant error for invalid fixed-width metadata or an IO error
/// from the segment. No request-sized WAL payload or frame allocation occurs.
fn append_prepared_borrowed(
    segment: &WalSegment,
    prepared: &PreparedWalAppend,
    encoded_len: usize,
    offset: u64,
) -> Result<(ContentDigest, u32), ScribeError> {
    let payload_len =
        u32::try_from(prepared.payload_len()?).map_err(|_| ScribeError::Internal {
            detail: "WAL v8 payload exceeds its u32 record bound".to_owned(),
        })?;
    let (flags, tenant_id) = if prepared.commit_identity.is_some() {
        (
            RECORD_FLAG_COMMIT,
            prepared
                .commit_tenant
                .ok_or_else(|| ScribeError::Internal {
                    detail: "WAL v8 commit is missing its authenticated tenant".to_owned(),
                })?,
        )
    } else {
        let seal_key = prepared
            .seal_key
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared WAL append is missing its self-describing seal key".to_owned(),
            })?;
        (RECORD_FLAG_SLICE, *seal_key.tenant.as_uuid().as_bytes())
    };
    let mut header = encode_record_header(
        prepared.lsn,
        flags | (u32::from(prepared.shard_id.unwrap_or(VOLUME_LANE)) << RECORD_SHARD_SHIFT),
        tenant_id,
        prepared.batch_id,
        prepared.slice_index,
        prepared.slice_count,
        payload_len,
    );
    header[68..72].copy_from_slice(&segment.header.record_tag().to_le_bytes());
    let write_parts = |parts: &[&[u8]]| -> Result<ContentDigest, ScribeError> {
        let mut digest = ContentHasher::new();
        let mut crc = crc32c::crc32c(&header);
        for part in parts {
            digest.update(part);
            crc = crc32c::crc32c_append(crc, part);
        }
        segment.append_borrowed(&header, parts, crc.to_le_bytes(), encoded_len, offset)?;
        Ok(digest.finish())
    };
    let payload_digest = if let Some(identity) = prepared.commit_identity.as_ref() {
        write_parts(&[identity.encode().as_slice()])?
    } else {
        let seal_key = prepared
            .seal_key
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared WAL append is missing its self-describing seal key".to_owned(),
            })?;
        let namespace = seal_key.table.namespace.as_str().as_bytes();
        let name = seal_key.table.name.as_bytes();
        let tenant_id = *seal_key.tenant.as_uuid().as_bytes();
        let table_len = u16::try_from(namespace.len() + 1 + name.len())
            .map_err(|_| ScribeError::Internal {
                detail: "WAL table FQN exceeds v8 payload limits".to_owned(),
            })?
            .to_le_bytes();
        let partition = seal_key.partition.to_bytes();
        let partition_len = u16::try_from(partition.len())
            .map_err(|_| ScribeError::Internal {
                detail: "WAL partition identity exceeds v8 payload limits".to_owned(),
            })?
            .to_le_bytes();
        let data_len = u32::try_from(prepared.data.len())
            .map_err(|_| ScribeError::Internal {
                detail: "WAL Arrow payload exceeds v8 payload limits".to_owned(),
            })?
            .to_le_bytes();
        let table_version = seal_key.table_version.get().to_be_bytes();
        let parts: [&[u8]; 12] = [
            &SLICE_PAYLOAD_MAGIC,
            &tenant_id,
            &table_len,
            namespace,
            b".",
            name,
            &partition_len,
            &partition,
            &table_version,
            &prepared.schema_fingerprint,
            &data_len,
            &prepared.data,
        ];
        write_parts(&parts)?
    };
    Ok((payload_digest, payload_len))
}

const SLICE_PAYLOAD_MAGIC: [u8; 4] = *b"S9SL";

/// Encoded width of a slice's [`TableVersion`]: one big-endian `i64`.
const TABLE_VERSION_BYTES: usize = 8;

/// Encodes one slice payload for `seal_key`, the test entry to the v8 codec.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when a field exceeds v8 payload limits.
#[cfg(test)]
fn encode_slice_payload(
    seal_key: &SealKey,
    schema_fingerprint: [u8; 32],
    data: &[u8],
) -> Result<Vec<u8>, ScribeError> {
    encode_slice_payload_parts(
        seal_key.tenant.as_uuid().as_bytes(),
        &seal_key.table.fqn(),
        &seal_key.partition,
        seal_key.table_version,
        &schema_fingerprint,
        data,
    )
}

/// Encodes one slice payload from raw parts, so tests can write identities
/// a [`SealKey`] would refuse.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the table FQN, partition or Arrow
/// payload exceeds v8 payload limits.
#[cfg(test)]
fn encode_slice_payload_parts(
    tenant: &[u8; 16],
    table_fqn: &str,
    partition: &PhysicalPartition,
    table_version: TableVersion,
    schema_fingerprint: &[u8; 32],
    data: &[u8],
) -> Result<Vec<u8>, ScribeError> {
    let table_len = u16::try_from(table_fqn.len()).map_err(|_| ScribeError::Internal {
        detail: "WAL table FQN exceeds v8 payload limits".to_owned(),
    })?;
    let data_len = u32::try_from(data.len()).map_err(|_| ScribeError::Internal {
        detail: "WAL Arrow payload exceeds v8 payload limits".to_owned(),
    })?;
    let partition = partition.to_bytes();
    let partition_len = u16::try_from(partition.len()).map_err(|_| ScribeError::Internal {
        detail: "WAL partition identity exceeds v8 payload limits".to_owned(),
    })?;
    let capacity = 4usize
        .saturating_add(16)
        .saturating_add(2)
        .saturating_add(table_fqn.len())
        .saturating_add(2)
        .saturating_add(partition.len())
        .saturating_add(TABLE_VERSION_BYTES)
        .saturating_add(32)
        .saturating_add(4)
        .saturating_add(data.len());
    let mut payload = Vec::with_capacity(capacity);
    payload.extend_from_slice(&SLICE_PAYLOAD_MAGIC);
    payload.extend_from_slice(tenant);
    payload.extend_from_slice(&table_len.to_le_bytes());
    payload.extend_from_slice(table_fqn.as_bytes());
    payload.extend_from_slice(&partition_len.to_le_bytes());
    payload.extend_from_slice(&partition);
    payload.extend_from_slice(&table_version.get().to_be_bytes());
    payload.extend_from_slice(schema_fingerprint);
    payload.extend_from_slice(&data_len.to_le_bytes());
    payload.extend_from_slice(data);
    Ok(payload)
}

/// Decoded metadata and payloads from one v3 WAL slice.
#[derive(Debug, Clone)]
pub(crate) struct DecodedSlicePayload {
    pub(crate) seal_key: SealKey,
    pub(crate) schema_fingerprint: [u8; 32],
    pub(crate) data: Vec<u8>,
}

/// Cursor for the length-delimited fields in one v3 slice payload.
///
/// The cursor centralizes bounds checking so field decoders can describe the
/// payload schema without repeating offset arithmetic. It never advances past
/// the supplied payload, and it rejects arithmetic overflow as corruption.
struct SlicePayloadReader<'a> {
    payload: &'a [u8],
    offset: usize,
}

impl<'a> SlicePayloadReader<'a> {
    /// Create a reader positioned at the first payload byte.
    fn new(payload: &'a [u8]) -> Self {
        Self { payload, offset: 0 }
    }

    /// Take exactly `length` bytes or report a truncated/corrupt payload.
    fn take(&mut self, length: usize) -> Result<&'a [u8], ScribeError> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| ScribeError::Internal {
                detail: "WAL slice payload offset overflow".to_owned(),
            })?;
        let value = self
            .payload
            .get(self.offset..end)
            .ok_or_else(|| ScribeError::Internal {
                detail: "WAL slice payload is truncated".to_owned(),
            })?;
        self.offset = end;
        Ok(value)
    }

    /// Read a little-endian `u16` length field.
    fn read_u16(&mut self, detail: &'static str) -> Result<usize, ScribeError> {
        let bytes = self.take(2)?;
        let bytes: [u8; 2] = bytes.try_into().map_err(|_| ScribeError::Internal {
            detail: detail.to_owned(),
        })?;
        Ok(usize::from(u16::from_le_bytes(bytes)))
    }

    /// Read a little-endian `u32` length field.
    fn read_u32(&mut self, detail: &'static str) -> Result<usize, ScribeError> {
        let bytes = self.take(4)?;
        let bytes: [u8; 4] = bytes.try_into().map_err(|_| ScribeError::Internal {
            detail: detail.to_owned(),
        })?;
        usize::try_from(u32::from_le_bytes(bytes)).map_err(|_| ScribeError::Internal {
            detail: detail.to_owned(),
        })
    }

    /// Read a UTF-8 field and preserve the field-specific corruption detail.
    fn read_utf8(&mut self, length: usize, field: &str) -> Result<String, ScribeError> {
        let bytes = self.take(length)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|error| ScribeError::Internal {
                detail: format!("WAL {field} is not UTF-8: {error}"),
            })
    }

    /// Read a length-prefixed owned byte field.
    fn read_bytes_u32(&mut self, detail: &'static str) -> Result<Vec<u8>, ScribeError> {
        let length = self.read_u32(detail)?;
        Ok(self.take(length)?.to_vec())
    }

    /// Verify that the payload has no unparsed trailing bytes.
    fn finish(self) -> Result<(), ScribeError> {
        if self.offset != self.payload.len() {
            return Err(ScribeError::Internal {
                detail: "WAL v3 slice payload has trailing bytes".to_owned(),
            });
        }
        Ok(())
    }
}

/// Decode the tenant identity encoded in a v3 slice payload.
///
/// `decode_slice_metadata` limits [`DataTenantId::SYSTEM_OWNER`] to the audit log.
///
/// # Errors
/// Returns [`ScribeError::Internal`] when the field is not 16 bytes or names an
/// identity that is not a `UUIDv7`.
fn decode_slice_tenant(bytes: &[u8]) -> Result<DataTenantId, ScribeError> {
    let tenant_bytes: [u8; 16] = bytes.try_into().map_err(|_| ScribeError::Internal {
        detail: "WAL tenant id decode failed".to_owned(),
    })?;
    DataTenantId::try_from(uuid::Uuid::from_bytes(tenant_bytes)).map_err(|error| {
        ScribeError::Internal {
            detail: format!("WAL v3 tenant id is invalid: {error}"),
        }
    })
}

/// Decode and validate the canonical logical table reference.
fn decode_slice_table(table_fqn: &str) -> Result<TableRef, ScribeError> {
    TableRef::parse_fqn(table_fqn).ok_or_else(|| ScribeError::Internal {
        detail: format!("WAL table FQN is invalid: {table_fqn}"),
    })
}

/// Decode and validate the complete partition identity a slice carries.
///
/// A slice whose identity does not decode exactly — an unknown tag, a
/// noncanonical time start, a malformed value — is unrestorable: replay
/// refuses it rather than re-partitioning rows into a partition the writer
/// never chose.
///
/// # Errors
/// Returns [`ScribeError::Internal`] when the identity is malformed.
fn decode_slice_partition(encoded: &[u8]) -> Result<PhysicalPartition, ScribeError> {
    PhysicalPartition::decode(encoded).map_err(|error| ScribeError::Internal {
        detail: format!("WAL v8 slice partition is invalid: {error}"),
    })
}

/// Metadata decoded before the variable-size Arrow field.
struct DecodedSliceMetadata {
    seal_key: SealKey,
    schema_fingerprint: [u8; 32],
}

/// Validate the v8 marker and decode the tenant/table/partition/schema identity.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the magic differs, a field is
/// truncated or malformed, or the system owner names a table it cannot write.
fn decode_slice_metadata(
    reader: &mut SlicePayloadReader<'_>,
) -> Result<DecodedSliceMetadata, ScribeError> {
    if reader.take(SLICE_PAYLOAD_MAGIC.len())? != SLICE_PAYLOAD_MAGIC {
        return Err(ScribeError::Internal {
            detail: "WAL v8 slice magic mismatch".to_owned(),
        });
    }
    let tenant = decode_slice_tenant(reader.take(16)?)?;
    let table_len = reader.read_u16("WAL table length decode failed")?;
    let table_fqn = reader.read_utf8(table_len, "table FQN")?;
    let table = decode_slice_table(&table_fqn)?;
    if tenant == DataTenantId::SYSTEM_OWNER && !table.system_owned() {
        return Err(ScribeError::Internal {
            detail: format!("WAL system owner cannot write `{table_fqn}`"),
        });
    }
    let partition_len = reader.read_u16("WAL partition length decode failed")?;
    let partition = decode_slice_partition(reader.take(partition_len)?)?;
    let table_version = i64::from_be_bytes(
        reader
            .take(TABLE_VERSION_BYTES)?
            .try_into()
            .expect("invariant: 8-byte table version"),
    );
    let table_version =
        TableVersion::new(table_version).map_err(|error| ScribeError::Internal {
            detail: format!("WAL slice table version is invalid: {error}"),
        })?;
    let mut schema_fingerprint = [0_u8; 32];
    schema_fingerprint.copy_from_slice(reader.take(32)?);
    Ok(DecodedSliceMetadata {
        seal_key: SealKey::new(tenant, table, partition).with_table_version(table_version),
        schema_fingerprint,
    })
}

/// Decode the Arrow IPC byte field after metadata.
fn decode_slice_bodies(reader: &mut SlicePayloadReader<'_>) -> Result<Vec<u8>, ScribeError> {
    reader.read_bytes_u32("WAL Arrow length decode failed")
}

/// Decode one self-describing v3 WAL slice payload.
///
/// The payload contains the authenticated tenant, canonical table FQN,
/// partition day, schema fingerprint, and Arrow IPC bytes. Structural decoding
/// is kept separate from replay's deduplication and Arrow reconstruction so
/// this function only validates and returns the one-record representation.
///
/// # Errors
///
/// Returns [`ScribeError::InvalidFrame`] when the payload magic, version,
/// metadata, lengths, or trailing-byte boundary is malformed.
pub(crate) fn decode_slice_payload(payload: &[u8]) -> Result<DecodedSlicePayload, ScribeError> {
    let mut reader = SlicePayloadReader::new(payload);
    let metadata = decode_slice_metadata(&mut reader)?;
    let data = decode_slice_bodies(&mut reader)?;
    reader.finish()?;
    Ok(DecodedSlicePayload {
        seal_key: metadata.seal_key,
        schema_fingerprint: metadata.schema_fingerprint,
        data,
    })
}

impl WalRecord {
    /// Construct a one-slice v8 record for a test or low-level caller.
    ///
    /// Production writers use [`Self::slice`] with the authenticated tenant.
    #[must_use]
    pub fn new(lsn: WalLsn, _record_kind: u8, batch_id: [u8; 16], payload: Vec<u8>) -> Self {
        Self::slice(lsn, [0; 16], batch_id, 0, 1, payload)
    }

    /// Construct one ordered slice record.
    #[must_use]
    pub fn slice(
        lsn: WalLsn,
        tenant_id: [u8; 16],
        batch_id: [u8; 16],
        slice_index: u32,
        slice_count: u32,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            lsn,
            flags: RECORD_FLAG_SLICE,
            tenant_id,
            batch_id,
            slice_index,
            slice_count,
            shard_id: None,
            payload,
        }
    }

    /// Construct the terminal commit record for one complete ordered slice set.
    #[must_use]
    pub fn commit(
        lsn: WalLsn,
        tenant_id: [u8; 16],
        batch_id: [u8; 16],
        slice_count: u32,
        identity: WalCommitIdentity,
    ) -> Self {
        Self {
            lsn,
            flags: RECORD_FLAG_COMMIT,
            tenant_id,
            batch_id,
            slice_index: slice_count,
            slice_count,
            shard_id: None,
            payload: identity.encode().to_vec(),
        }
    }

    /// Decodes the complete batch identity carried by a terminal record.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when this record is not a COMMIT or
    /// its payload is not a well-formed [`WalCommitIdentity`].
    pub fn commit_identity(&self) -> Result<WalCommitIdentity, ScribeError> {
        if !self.is_commit() {
            return Err(ScribeError::Internal {
                detail: "WAL record is not a terminal COMMIT".to_owned(),
            });
        }
        WalCommitIdentity::decode(&self.payload)
    }

    /// Returns whether this record is one payload-bearing slice.
    #[must_use]
    pub const fn is_slice(&self) -> bool {
        self.flags == RECORD_FLAG_SLICE
    }

    /// Returns whether this record is a terminal slice-set commit.
    #[must_use]
    pub const fn is_commit(&self) -> bool {
        self.flags == RECORD_FLAG_COMMIT
    }

    /// Encode the record to bytes (including frame header and CRC).
    ///
    /// # Panics
    ///
    /// Panics only if an internal caller violates the configured `u32` WAL
    /// payload bound before this record is encoded.
    #[must_use]
    pub fn encode(&self, segment_tag: u32) -> Vec<u8> {
        let payload_len = u32::try_from(self.payload.len())
            .expect("invariant: WAL payload is bounded by the configured Scribe request ceiling");
        let mut buf = Vec::with_capacity(RECORD_HEADER_SIZE + self.payload.len() + 4);
        buf.extend_from_slice(&RECORD_MAGIC);
        buf.extend_from_slice(&WAL_VERSION.to_le_bytes());
        buf.extend_from_slice(&RECORD_HEADER_SIZE_U16.to_le_bytes());
        let flags =
            self.flags | (u32::from(self.shard_id.unwrap_or(VOLUME_LANE)) << RECORD_SHARD_SHIFT);
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(&self.lsn.as_u64().to_le_bytes());
        buf.extend_from_slice(&self.tenant_id);
        buf.extend_from_slice(&self.batch_id);
        buf.extend_from_slice(&self.slice_index.to_le_bytes());
        buf.extend_from_slice(&self.slice_count.to_le_bytes());
        buf.extend_from_slice(&payload_len.to_le_bytes());
        buf.extend_from_slice(&segment_tag.to_le_bytes());
        buf.extend_from_slice(&self.payload);

        // Compute CRC over the complete v8 header followed by payload.
        let crc = crc32c_hash(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        buf
    }

    /// Decode a record from the given reader.
    ///
    /// Returns `None` at clean EOF (no bytes available).
    /// Returns `Err` on short read, CRC mismatch, or invalid record.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for a torn final write, a CRC mismatch, an
    /// unsupported version, or any invalid v8 header or payload bound.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed-size local header slicing invariant is broken.
    pub fn decode_from<R: Read>(
        reader: &mut R,
        segment_tag: u32,
    ) -> Result<Option<Self>, ScribeError> {
        let Some(header) = Self::decode_header_from(reader, segment_tag)? else {
            return Ok(None);
        };
        Self::decode_payload_from(reader, &header).map(Some)
    }

    /// Reads and validates one fixed record header without allocating payload memory.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for a torn header, unsupported version, invalid
    /// flags, a segment tag other than `segment_tag`, or inconsistent slice
    /// bounds.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed-size local header slicing invariant is broken.
    fn decode_header_from<R: Read>(
        reader: &mut R,
        segment_tag: u32,
    ) -> Result<Option<DecodedWalRecordHeader>, ScribeError> {
        let mut header = [0_u8; RECORD_HEADER_SIZE];
        match reader.read(&mut header[..1]) {
            Ok(0) => return Ok(None),
            Ok(1) => {
                reader
                    .read_exact(&mut header[1..])
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("WAL torn v8 record header: {error}"),
                    })?;
            }
            Ok(_) => {
                return Err(ScribeError::Internal {
                    detail: "WAL one-byte header probe exceeded its buffer".to_owned(),
                });
            }
            Err(error) => {
                return Err(ScribeError::Internal {
                    detail: format!("WAL record header read error: {error}"),
                });
            }
        }
        if header[..8] != RECORD_MAGIC {
            return Err(ScribeError::Internal {
                detail: "invalid WAL v8 record magic".to_owned(),
            });
        }
        let version = u16::from_le_bytes([header[8], header[9]]);
        if !matches!(version, WAL_VERSION | WAL_VERSION_V8) {
            return Err(ScribeError::UnsupportedWalVersion { version });
        }
        let header_len = u16::from_le_bytes([header[10], header[11]]);
        if usize::from(header_len) != RECORD_HEADER_SIZE {
            return Err(ScribeError::Internal {
                detail: "invalid WAL v8 record header length".to_owned(),
            });
        }
        let mut flags = u32::from_le_bytes(header[12..16].try_into().expect("fixed record header"));
        let mut shard_id = None;
        if version == WAL_VERSION {
            // A v9 record names its shard in bits 16..24; bits 24..32 stay zero.
            let shard = flags >> RECORD_SHARD_SHIFT;
            shard_id = u8::try_from(shard).ok();
            if shard_id.is_none() {
                return Err(ScribeError::Internal {
                    detail: "invalid WAL v9 record shard".to_owned(),
                });
            }
            flags &= RECORD_KIND_MASK;
        }
        if !matches!(flags, RECORD_FLAG_SLICE | RECORD_FLAG_COMMIT) {
            return Err(ScribeError::Internal {
                detail: "invalid WAL v8 record flags".to_owned(),
            });
        }
        let lsn = WalLsn::new(u64::from_le_bytes(
            header[16..24].try_into().expect("fixed record header"),
        ));
        let mut tenant_id = [0_u8; 16];
        tenant_id.copy_from_slice(&header[24..40]);
        let mut batch_id = [0u8; 16];
        batch_id.copy_from_slice(&header[40..56]);
        let slice_index =
            u32::from_le_bytes(header[56..60].try_into().expect("fixed record header"));
        let slice_count =
            u32::from_le_bytes(header[60..64].try_into().expect("fixed record header"));
        let payload_len =
            u32::from_le_bytes(header[64..68].try_into().expect("fixed record header"));
        let tag = u32::from_le_bytes(header[68..72].try_into().expect("fixed record header"));
        if tag != segment_tag {
            return Err(ScribeError::Internal {
                detail: "invalid WAL v8 record segment tag".to_owned(),
            });
        }
        if slice_count == 0
            || slice_index > slice_count
            || (flags == RECORD_FLAG_SLICE && slice_index >= slice_count)
            || (flags == RECORD_FLAG_COMMIT
                && (slice_index != slice_count
                    || usize::try_from(payload_len).ok() != Some(COMMIT_PAYLOAD_BYTES)))
        {
            return Err(ScribeError::Internal {
                detail: "invalid WAL v8 record bounds".to_owned(),
            });
        }
        Ok(Some(DecodedWalRecordHeader {
            encoded: header,
            lsn,
            flags,
            tenant_id,
            batch_id,
            slice_index,
            slice_count,
            shard_id,
            payload_len,
        }))
    }

    /// Reads and authenticates the payload declared by a validated header.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the payload or CRC is torn, or when the
    /// complete frame CRC does not match.
    ///
    /// # Panics
    ///
    /// Panics only if the public `u32` payload bound does not fit `usize` on a
    /// supported target.
    fn decode_payload_from<R: Read>(
        reader: &mut R,
        header: &DecodedWalRecordHeader,
    ) -> Result<Self, ScribeError> {
        let payload_len =
            usize::try_from(header.payload_len).expect("u32 fits usize on supported targets");
        #[cfg(test)]
        WAL_REPLAY_PAYLOAD_ALLOCATIONS.with(|count| count.set(count.get() + 1));
        let mut payload = vec![0u8; payload_len];
        reader
            .read_exact(&mut payload)
            .map_err(|e| ScribeError::Internal {
                detail: format!("WAL torn v8 record payload: {e}"),
            })?;

        // Read CRC
        let mut crc_buf = [0u8; 4];
        reader
            .read_exact(&mut crc_buf)
            .map_err(|e| ScribeError::Internal {
                detail: format!("WAL torn v8 record CRC: {e}"),
            })?;
        let expected_crc = u32::from_le_bytes(crc_buf);

        let computed_crc = crc32c::crc32c_append(crc32c_hash(&header.encoded), &payload);
        if computed_crc != expected_crc {
            return Err(ScribeError::Internal {
                detail: format!(
                    "WAL record CRC mismatch: expected {expected_crc:#x}, got {computed_crc:#x}"
                ),
            });
        }

        Ok(Self {
            lsn: header.lsn,
            flags: header.flags,
            tenant_id: header.tenant_id,
            batch_id: header.batch_id,
            slice_index: header.slice_index,
            slice_count: header.slice_count,
            shard_id: header.shard_id,
            payload,
        })
    }
}

/// Encodes the fixed WAL record header into caller-owned stack storage; the
/// appending segment writes its record tag into bytes 68..72.
fn encode_record_header(
    lsn: WalLsn,
    flags: u32,
    tenant_id: [u8; 16],
    batch_id: [u8; 16],
    slice_index: u32,
    slice_count: u32,
    payload_len: u32,
) -> [u8; RECORD_HEADER_SIZE] {
    let mut header = [0_u8; RECORD_HEADER_SIZE];
    header[0..8].copy_from_slice(&RECORD_MAGIC);
    header[8..10].copy_from_slice(&WAL_VERSION.to_le_bytes());
    header[10..12].copy_from_slice(&RECORD_HEADER_SIZE_U16.to_le_bytes());
    header[12..16].copy_from_slice(&flags.to_le_bytes());
    header[16..24].copy_from_slice(&lsn.as_u64().to_le_bytes());
    header[24..40].copy_from_slice(&tenant_id);
    header[40..56].copy_from_slice(&batch_id);
    header[56..60].copy_from_slice(&slice_index.to_le_bytes());
    header[60..64].copy_from_slice(&slice_count.to_le_bytes());
    header[64..68].copy_from_slice(&payload_len.to_le_bytes());
    header
}

/// Encode a compact test fixture that is decoded into a normal v3 slice append.
#[cfg(test)]
pub(crate) fn encode_append_frame(batch_id: [u8; 16], data: &[u8]) -> Result<Bytes, ScribeError> {
    let data_len = u32::try_from(data.len()).map_err(|_| ScribeError::Internal {
        detail: "Arrow payload exceeds WAL frame length".to_string(),
    })?;
    let mut frame = Vec::with_capacity(24 + data.len());
    frame.extend_from_slice(&APPEND_FRAME_MAGIC_V3);
    frame.extend_from_slice(&batch_id);
    frame.extend_from_slice(&data_len.to_le_bytes());
    frame.extend_from_slice(data);
    Ok(Bytes::from(frame))
}

#[cfg(test)]
struct DecodedAppendFrame<'a> {
    batch_id: [u8; 16],
    data: &'a [u8],
}

#[cfg(test)]
fn decode_append_frame(frame: &[u8]) -> Result<DecodedAppendFrame<'_>, ScribeError> {
    if frame.len() < 24 || frame[0..4] != APPEND_FRAME_MAGIC_V3 {
        return Err(ScribeError::Internal {
            detail: "invalid Scribe WAL append frame".to_string(),
        });
    }
    let mut batch_id = [0_u8; 16];
    batch_id.copy_from_slice(&frame[4..20]);
    let lengths_start = 20;
    let data_len = u32::from_le_bytes([
        frame[lengths_start],
        frame[lengths_start + 1],
        frame[lengths_start + 2],
        frame[lengths_start + 3],
    ]) as usize;
    let payload_start = lengths_start + 4;
    let end = payload_start
        .checked_add(data_len)
        .ok_or_else(|| ScribeError::Internal {
            detail: "Scribe WAL append frame offset overflow".to_string(),
        })?;
    if end != frame.len() {
        return Err(ScribeError::Internal {
            detail: "Scribe WAL append frame length mismatch".to_string(),
        });
    }
    Ok(DecodedAppendFrame {
        batch_id,
        data: &frame[payload_start..end],
    })
}

/// WAL segment — one file in a fixed pod-local shard stream.
#[derive(Debug)]
pub struct WalSegment {
    path: PathBuf,
    file: Mutex<File>,
    header: SegmentHeader,
    /// Whether this file was recycled from a retired segment, so bytes past
    /// the logical end are an older segment's records until [`Self::trim`].
    recycled: bool,
    /// Second descriptor for the same open file, so `fdatasync` runs without
    /// holding `file` and appends continue while a sync is in flight.
    sync_file: File,
    /// Count of appends whose bytes are fully written, bumped under `file`
    /// after the write returns.
    appended: AtomicU64,
    /// Highest `appended` count a successful `fdatasync` covered, or `None`
    /// once an `fdatasync` failed. Holding this lock serializes syncs, not
    /// appends: a sync that finds its own append already covered by a
    /// finished sync skips its `fdatasync`. This is the WAL's group commit.
    /// After a failure no later sync of the segment can prove an append
    /// durable, because a retried `fdatasync` can report success for pages
    /// the failed one dropped; a sync waiting on the failing one sees this
    /// under the same lock, before the writer is faulted.
    synced: Mutex<Option<u64>>,
}

/// Stable filesystem identity for one closed WAL segment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WalSegmentRef {
    /// Segment path retained until manifest publication and grace expiry.
    pub path: PathBuf,
}

/// Test-only WAL sync fault injections shared by every handle of one writer.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
struct WalFaults {
    /// Fails the next group sync before the durable acknowledgment boundary.
    sync_failure: std::sync::atomic::AtomicBool,
    /// Fails the next step after sync and before memtable insertion.
    post_sync_failure: std::sync::atomic::AtomicBool,
    /// The slices of the last group that fault left retained after its
    /// completed sync, unanswered; empty until one is.
    post_sync_held: tokio::sync::watch::Sender<Vec<crate::scribe::preprocess::AppendSliceId>>,
    /// Refuses every append as a full device until cleared.
    storage_full: std::sync::atomic::AtomicBool,
}

fn wal_io_error(context: &str, error: &io::Error) -> ScribeError {
    if error.kind() == io::ErrorKind::StorageFull || error.raw_os_error() == Some(28) {
        ScribeError::WalDiskFull
    } else {
        ScribeError::Internal {
            detail: format!("{context}: {error}"),
        }
    }
}

impl WalSegment {
    /// Create a new WAL segment file at the given path.
    pub fn create(path: impl AsRef<Path>, header: SegmentHeader) -> Result<Self, ScribeError> {
        let path = path.as_ref();
        let tmp_path = path.with_extension("tmp");

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|error| wal_io_error("failed to create WAL segment temp file", &error))?;

        header
            .write_to(&mut file)
            .map_err(|error| wal_io_error("failed to write WAL segment header", &error))?;

        file.sync_all()
            .map_err(|error| wal_io_error("failed to fsync WAL segment temp file", &error))?;

        drop(file);

        std::fs::rename(&tmp_path, path)
            .map_err(|error| wal_io_error("failed to rename WAL segment", &error))?;

        if let Some(parent) = path.parent() {
            let parent_file = File::open(parent)
                .map_err(|error| wal_io_error("failed to open WAL segment parent dir", &error))?;
            parent_file
                .sync_all()
                .map_err(|error| wal_io_error("failed to fsync WAL segment parent dir", &error))?;
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| wal_io_error("failed to open WAL segment for append", &error))?;
        file.seek(SeekFrom::End(0))
            .map_err(|error| wal_io_error("failed to position WAL segment for append", &error))?;

        Self::from_file(path, file, header, false)
    }

    /// Turns a retired segment file at `free` into the new segment `path`.
    ///
    /// Appends then overwrite blocks the filesystem already allocated, so a
    /// group's `fdatasync` writes data without the inode size or allocation
    /// change that otherwise commits a filesystem journal transaction. The
    /// new header is durable before the rename names the file; until a later
    /// append overwrites them, the old records past the logical end carry
    /// another segment tag and read as bad records.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::WalDiskFull`] or [`ScribeError::Internal`] when
    /// the header write, its sync, the rename, or the directory sync fails.
    pub fn recycle(
        free: impl AsRef<Path>,
        path: impl AsRef<Path>,
        header: SegmentHeader,
    ) -> Result<Self, ScribeError> {
        let path = path.as_ref();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(free.as_ref())
            .map_err(|error| wal_io_error("failed to open recycled WAL segment", &error))?;
        header
            .write_to(&mut file)
            .map_err(|error| wal_io_error("failed to write recycled WAL segment header", &error))?;
        file.sync_data()
            .map_err(|error| wal_io_error("failed to fsync recycled WAL segment header", &error))?;
        std::fs::rename(free.as_ref(), path)
            .map_err(|error| wal_io_error("failed to rename recycled WAL segment", &error))?;
        if let Some(parent) = path.parent() {
            File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| wal_io_error("failed to fsync WAL segment parent dir", &error))?;
        }
        Self::from_file(path, file, header, true)
    }

    /// Cuts a recycled segment's stale bytes off at `logical_len` and syncs it.
    ///
    /// Called before the segment stops being the stream's current one, so
    /// only the chain's last segment can ever end in stale records, where
    /// replay's fence check decides them. A segment created fresh has no
    /// stale bytes and this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the lock is poisoned or the
    /// truncation or its sync fails.
    fn trim(&self, logical_len: u64) -> Result<(), ScribeError> {
        if !self.recycled {
            return Ok(());
        }
        let file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (trim)".to_owned(),
        })?;
        file.set_len(logical_len)
            .map_err(|error| wal_io_error("failed to trim recycled WAL segment", &error))?;
        file.sync_all()
            .map_err(|error| wal_io_error("failed to sync trimmed WAL segment", &error))
    }

    /// Wraps an open segment file with the second descriptor its syncs use.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the descriptor cannot be cloned.
    fn from_file(
        path: &Path,
        file: File,
        header: SegmentHeader,
        recycled: bool,
    ) -> Result<Self, ScribeError> {
        let sync_file = file
            .try_clone()
            .map_err(|error| wal_io_error("failed to clone WAL segment descriptor", &error))?;
        Ok(Self {
            path: path.to_path_buf(),
            file: Mutex::new(file),
            header,
            recycled,
            sync_file,
            appended: AtomicU64::new(0),
            synced: Mutex::new(Some(0)),
        })
    }

    /// Open an existing WAL segment for reading.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ScribeError> {
        let path = path.as_ref();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| ScribeError::Internal {
                detail: format!("failed to open WAL segment: {e}"),
            })?;

        let mut header_buf = [0u8; SEGMENT_HEADER_SIZE];
        file.read_exact(&mut header_buf)
            .map_err(|e| ScribeError::Internal {
                detail: format!("failed to read WAL segment header: {e}"),
            })?;

        let header = SegmentHeader::decode(&header_buf)?;

        Self::from_file(path, file, header, false)
    }

    /// Append a record to the segment without forcing it to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::WalDiskFull`] when the filesystem refuses the
    /// write for capacity, or [`ScribeError::Internal`] when the segment lock
    /// is poisoned or another write failure occurs.
    pub fn append(&self, record: &WalRecord) -> Result<(), ScribeError> {
        let span =
            tracing::debug_span!("bifrost.scribe.wal.append", outcome = tracing::field::Empty);
        let _entered = span.enter();
        let encoded = record.encode(self.header.record_tag());
        let mut file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (append)".to_string(),
        })?;

        let started = Instant::now();
        let result = file.write_all(&encoded).map_err(|e| {
            if e.kind() == io::ErrorKind::StorageFull || e.raw_os_error() == Some(28) {
                ScribeError::WalDiskFull
            } else {
                ScribeError::Internal {
                    detail: format!("WAL record write failed: {e}"),
                }
            }
        });
        self.appended.fetch_add(1, Ordering::Release);
        record_wal_append(&result, encoded.len(), started);
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        result
    }

    /// Streams one fixed header and borrowed payload parts at `offset`, the
    /// segment's logical end, without a frame copy.
    ///
    /// # Errors
    ///
    /// Returns a WAL IO error when any part cannot be written. The caller owns
    /// rollback to the measured pre-append file length.
    fn append_borrowed(
        &self,
        header: &[u8; RECORD_HEADER_SIZE],
        payload_parts: &[&[u8]],
        crc: [u8; 4],
        encoded_len: usize,
        offset: u64,
    ) -> Result<(), ScribeError> {
        let span =
            tracing::debug_span!("bifrost.scribe.wal.append", outcome = tracing::field::Empty);
        let _entered = span.enter();
        let mut file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (borrowed append)".to_owned(),
        })?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| wal_io_error("WAL record seek failed", &error))?;
        #[cfg(test)]
        if WAL_PARTIAL_WRITE.with(|flag| flag.replace(false)) {
            let started = Instant::now();
            let prefix = header.len().max(1) / 2;
            let result = file
                .write_all(&header[..prefix])
                .map_err(|error| wal_io_error("WAL partial record write failed", &error))
                .and_then(|()| {
                    Err(ScribeError::Internal {
                        detail: "injected partial WAL write".to_owned(),
                    })
                });
            record_wal_append(&result, encoded_len, started);
            span.record("outcome", "failed");
            return result;
        }
        let started = Instant::now();
        let result = (|| -> Result<(), ScribeError> {
            let pieces = payload_parts.len() + 2;
            if pieces > MAX_RECORD_PIECES {
                return Err(ScribeError::Internal {
                    detail: "WAL record has more payload parts than one vectored write holds"
                        .to_owned(),
                });
            }
            let mut slices = [IoSlice::new(&[]); MAX_RECORD_PIECES];
            slices[0] = IoSlice::new(header);
            for (slot, part) in slices[1..].iter_mut().zip(payload_parts) {
                *slot = IoSlice::new(part);
            }
            slices[pieces - 1] = IoSlice::new(&crc);
            write_all_vectored(&mut *file, &mut slices[..pieces])
                .map_err(|error| wal_io_error("WAL record write failed", &error))
        })();
        self.appended.fetch_add(1, Ordering::Release);
        record_wal_append(&result, encoded_len, started);
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        result
    }

    /// Restores the exact pre-append file length after a failed record write.
    ///
    /// # Errors
    ///
    /// Returns an internal WAL error when truncation or the repair fsync fails.
    fn rollback_failed_append(&self, prior_len: u64) -> Result<(), ScribeError> {
        let file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned during append rollback".to_owned(),
        })?;
        file.set_len(prior_len)
            .map_err(|error| wal_io_error("failed to truncate rejected WAL append", &error))?;
        file.sync_data()
            .map_err(|error| wal_io_error("failed to fsync rejected WAL rollback", &error))
    }

    /// Force all appended data for this segment to stable storage.
    ///
    /// The sync covers every append whose write finished before it started;
    /// appends that land during the `fdatasync` wait for the next sync. A
    /// sync that finds its caller's appends already covered by a finished
    /// sync returns without an `fdatasync`. Once a sync of this segment has
    /// failed, every later sync fails too.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::WalDiskFull`] or [`ScribeError::Internal`] when
    /// the data sync fails or the sync lock is poisoned, and
    /// [`ScribeError::IngressClosed`] after an earlier sync of this segment
    /// failed.
    pub fn sync_data(&self) -> Result<(), ScribeError> {
        let span =
            tracing::debug_span!("bifrost.scribe.wal.fsync", outcome = tracing::field::Empty);
        let _entered = span.enter();
        let target = self.appended.load(Ordering::Acquire);
        let mut synced = self.synced.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment sync lock poisoned (sync_data)".to_string(),
        })?;
        let Some(covered_count) = *synced else {
            span.record("outcome", "failed");
            return Err(ScribeError::IngressClosed);
        };
        if covered_count >= target {
            span.record("outcome", "covered");
            return Ok(());
        }
        let covered = self.appended.load(Ordering::Acquire);
        let started = Instant::now();
        let result = self.sync_file.sync_data().map_err(|e| {
            if e.kind() == io::ErrorKind::StorageFull || e.raw_os_error() == Some(28) {
                ScribeError::WalDiskFull
            } else {
                ScribeError::Internal {
                    detail: format!("WAL data sync failed: {e}"),
                }
            }
        });
        record_wal_fsync(&result, started);
        *synced = result.is_ok().then_some(covered);
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        result
    }

    /// Append a record and force it to stable storage.
    pub fn append_and_fsync(&self, record: &WalRecord) -> Result<(), ScribeError> {
        self.append(record)?;
        self.sync_data()?;
        Ok(())
    }

    /// Read all records from the segment.
    ///
    /// # Errors
    ///
    /// Returns the framing, checksum, ordering, lock, seek, read, or torn-tail
    /// repair error reported while visiting the segment.
    pub fn read_records(&self) -> Result<Vec<WalRecord>, ScribeError> {
        let mut records: Vec<WalRecord> = Vec::new();
        self.for_each_record(|record| {
            records.push(record);
            Ok(())
        })?;
        Ok(records)
    }

    /// Visit complete records incrementally, truncating a torn tail before
    /// returning. Replay uses this to avoid constructing a directory-wide
    /// `Vec<(segment, record)>` before grouping state. Structural, CRC, and
    /// non-monotonic committed-prefix failures are returned without mutation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the segment cannot be read or synced, the
    /// visitor fails, or a committed prefix violates the v8 frame or LSN
    /// invariants. A short final record is the sole truncation case.
    pub(crate) fn for_each_record<F>(&self, mut visit: F) -> Result<(), ScribeError>
    where
        F: FnMut(WalRecord) -> Result<(), ScribeError>,
    {
        let mut file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (read_records)".to_string(),
        })?;
        file.seek(SeekFrom::Start(SEGMENT_HEADER_SIZE as u64))
            .map_err(|e| ScribeError::Internal {
                detail: format!("WAL segment seek failed: {e}"),
            })?;

        let mut previous_lsn = None;
        loop {
            let record_offset = file
                .stream_position()
                .map_err(|error| ScribeError::Internal {
                    detail: format!("WAL record position failed: {error}"),
                })?;
            match WalRecord::decode_from(&mut *file, self.header.record_tag()) {
                Ok(Some(record)) => {
                    if previous_lsn.is_some_and(|previous| record.lsn <= previous) {
                        return Err(ScribeError::Internal {
                            detail: "WAL v8 contains non-monotonic committed LSNs".to_owned(),
                        });
                    }
                    previous_lsn = Some(record.lsn);
                    visit(record)?;
                }
                Ok(None) => break,
                Err(error) if is_torn_tail_error(&error) => {
                    file.set_len(record_offset)
                        .map_err(|error| ScribeError::Internal {
                            detail: format!("WAL torn-tail truncation failed: {error}"),
                        })?;
                    let started = Instant::now();
                    #[cfg(test)]
                    WAL_RECOVERY_SYNC_COUNT.with(|count| count.set(count.get() + 1));
                    let sync_result = file.sync_data().map_err(|error| ScribeError::Internal {
                        detail: format!("WAL torn-tail sync failed: {error}"),
                    });
                    record_wal_fsync(&sync_result, started);
                    sync_result?;
                    break;
                }
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    /// Get the segment header.
    #[must_use]
    pub fn header(&self) -> &SegmentHeader {
        &self.header
    }

    /// Get the segment path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the immutable identity used by persistence and retirement.
    #[must_use]
    pub fn reference(&self) -> WalSegmentRef {
        WalSegmentRef {
            path: self.path.clone(),
        }
    }
}

/// Identifies the only decode failures eligible for tail truncation.
///
/// The newest acknowledgement fence of one WAL shard stream: the segment
/// and COMMIT LSN of the last batch whose ACK may have been sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NewestFence {
    /// Sequence of the segment holding the fenced COMMIT.
    pub(crate) segment_sequence: u64,
    /// The fenced COMMIT's LSN.
    pub(crate) lsn: WalLsn,
}

/// Recovery's view of the acknowledgement fences: the newest fence of one
/// `(stream, shard)`, or `None` when that stream acknowledged nothing.
///
/// Replay consults it only when a shard chain ends in a bad record, to prove
/// no acknowledged batch lies in the region it discards.
pub(crate) type FenceLookup<'a> =
    &'a dyn Fn(StreamIdentity, u8) -> Result<Option<NewestFence>, ScribeError>;

/// Whether `error` is a complete but invalid record: a bad header or a CRC
/// mismatch. Such a record ends a shard chain when it lies in the
/// unacknowledged tail one group fsync left incomplete; anywhere else it is
/// corruption.
fn is_bad_record_error(error: &ScribeError) -> bool {
    matches!(error, ScribeError::Internal { detail }
        if detail.starts_with("invalid WAL v8 record") || detail.starts_with("WAL record CRC mismatch"))
}

/// A partially written final header, payload, or CRC is a recoverable torn
/// tail. Structural violations and CRC mismatches in a complete frame are
/// durable corruption and must fail-stop rather than silently discard data.
fn is_torn_tail_error(error: &ScribeError) -> bool {
    matches!(error, ScribeError::Internal { detail } if detail.starts_with("WAL torn v8"))
}

mod reader;
mod writer;
pub(crate) use reader::ScribeAppendPayloadIdentity;
pub use reader::{ScribeAppendMeta, WalReader};
use reader::{collect_segment_paths, crc32c_hash, remove_free_segments};
#[cfg(test)]
pub(crate) use reader::{
    replay_payload_allocations_for_test, reset_replay_payload_allocations_for_test,
    wal_file_bytes_for_test,
};
#[cfg(test)]
use writer::{RetainedWal, SegmentOwners};
pub use writer::{WalHandle, WalWriter};
#[cfg(test)]
mod tests;
