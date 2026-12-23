//! WAL replay — boot-time reconstruction of memtable state.
//!
//! On Scribe restart, replay scans the WAL directory past `manifest.sealed_lsn[K]`
//! for each seal-key K, validates CRC/length/monotonicity, truncates torn tails,
//! dedupes by `AppendSliceId`, and reconstructs both the memtable state and the
//! per-key append metadata.

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::tables::identity::ContentHasher;
#[cfg(test)]
use bytes::Bytes;

use crate::contracts::ScribeError;
use crate::resources::scribe_memory::MemoryCategory;
use crate::resources::{ScribeMemoryLease, ScribeResources};
use crate::scribe::manifest::read_manifest;
use crate::scribe::preprocess::AppendSliceId;
use crate::scribe::seal_key::SealKey;
#[cfg(test)]
use crate::scribe::wal::WalConfig;
use crate::scribe::wal::{
    DecodedSlicePayload, WalCommitIdentity, WalLsn, WalReader, WalRecord, WalSegmentRef,
    decode_slice_payload,
};
use crate::stream_identity::StreamIdentity;

const REPLAY_RECORD_OVERHEAD_BYTES: usize = 1024;
/// Replayed state for one seal-key.
///
/// The `shard_id` field carries the shard recorded with the WAL records: the
/// record's own shard in a v9 segment, the segment header's in a v8 one.
/// Replay dispatch MUST use this value rather than recomputing a shard via
/// `shard_for`, because the routing key includes the client `batch_id` and a
/// re-derived key would produce the wrong shard. `wal_lane` is the segment
/// chain the records were read from, which keys their acknowledgement fences.
#[derive(Debug, Clone)]
pub struct ReplayedSealKey {
    /// Original WAL stream that owns the recovered records.
    pub stream: StreamIdentity,
    /// The seal-key this state belongs to.
    pub seal_key: SealKey,
    /// Shard that wrote the records.
    ///
    /// Dispatch MUST use this field for replay routing so that per-shard
    /// `synced_not_inserted` and pending-FIFO dedup state rebuild exactly
    /// where the original writes lived.
    pub shard_id: u8,
    /// WAL lane holding the records; their batch fences carry this lane.
    pub wal_lane: u8,
    /// Ordered list of data record payloads (Arrow IPC bytes).
    pub data_records: Vec<Vec<u8>>,
    /// Per-append metadata derived from WAL record headers.
    pub append_metas: Vec<ReplayedAppendMeta>,
    /// WAL segments that contain the reconstructed records. These references
    /// remain pinned until the replayed generation is published and its grace
    /// period expires.
    pub wal_segments: Vec<WalSegmentRef>,
    /// Durable terminal identities for every batch represented by this seal.
    pub commits: Vec<ReplayedCommitIdentity>,
}

/// SQL-fence identity reconstructed from one terminal WAL commit.
#[derive(Debug, Clone)]
pub struct ReplayedCommitIdentity {
    /// Stable client batch identity.
    pub batch_id: [u8; 16],
    /// Digest authenticating the ordered slice set.
    pub slice_set_digest: crate::tables::identity::ContentDigest,
    /// Number of slices authenticated by the commit.
    pub slice_count: u32,
    /// Segment sequence containing the terminal commit.
    pub segment_sequence: u64,
    /// First slice LSN in the batch.
    pub wal_lsn_min: WalLsn,
    /// Terminal commit LSN.
    pub wal_lsn_max: WalLsn,
    /// Request correlation persisted with the fence.
    pub request_id: uuid::Uuid,
    /// Whether an earlier complete COMMIT in this stream closed different
    /// rows under the same batch id. Only the durable fence decides which
    /// attempt owns the id, so a contested attempt with no fence fails closed.
    pub contested: bool,
}

impl ReplayedCommitIdentity {
    /// Whether `other` is this same complete WAL attempt: one batch id closed
    /// over one slice-to-COMMIT range. Distinct attempts at one id stay
    /// distinct so the durable fence can judge each.
    fn same_attempt(&self, other: &Self) -> bool {
        self.batch_id == other.batch_id
            && self.wal_lsn_min == other.wal_lsn_min
            && self.wal_lsn_max == other.wal_lsn_max
    }
}

/// A bounded group of replayed WAL state sent from the WAL lane to recovery.
#[derive(Debug)]
pub struct ReplayChunk {
    /// Reconstructed state grouped by exact seal key.
    pub states: HashMap<String, ReplayedSealKey>,
    /// Decode memory retained by this handoff, when running on the production
    /// WAL lane. Dropping the chunk releases the reservation after recovery has
    /// transferred its Arrow ownership or publication has completed.
    pub(crate) memory: Option<ScribeMemoryLease>,
    /// Committed-identity memory loaned until synchronous shard settlement.
    pub(crate) identity_memory: Option<ScribeMemoryLease>,
}

/// Synchronous settlement returned before the replay scanner advances.
#[derive(Debug)]
pub(crate) struct ReplayChunkSettlement {
    /// The same committed-identity lease restored to Decode ownership.
    pub(crate) identity_memory: Option<ScribeMemoryLease>,
}

/// Shard response for one whole replay chunk.
#[derive(Debug)]
pub(crate) struct ReplayChunkResponse {
    /// Durable retirements produced by the chunk's reconstructed states.
    pub(crate) retirements: Vec<crate::scribe::shards::ReplayRetirement>,
    /// The committed-identity lease returned to Decode ownership.
    pub(crate) identity_memory: Option<ScribeMemoryLease>,
}

/// Per-append metadata derived during replay.
#[derive(Debug, Clone)]
pub struct ReplayedAppendMeta {
    /// Batch ID for dedup.
    pub batch_id: [u8; 16],
    /// XXH3-128 digest of the exact WAL-v8 slice payload.
    pub payload_digest: crate::tables::identity::ContentDigest,
    /// Exact WAL-v8 slice payload length.
    pub payload_len: u32,
    /// Complete committed batch slice count.
    pub slice_count: u32,
    /// LSN for this append.
    pub wal_lsn: WalLsn,
    /// Number of rows in this append, when the Arrow IPC payload decoded.
    pub rows_accepted: usize,
    /// Composite idempotency identity for this batch routed to this seal-key.
    pub append_slice_id: AppendSliceId,
    /// Approved Arrow schema fingerprint stored in the WAL record.
    pub schema_fingerprint: [u8; 32],
}

/// Replay the WAL directory and reconstruct per-seal-key state from complete
/// self-describing v8 slice sets.
///
/// Reads the manifest (if present), scans all segments, skips sealed LSNs,
/// truncates torn tails, dedupes by `AppendSliceId`, and groups records by
/// `SealKey`.
///
/// # Errors
/// Returns [`ScribeError::Internal`] if:
/// - WAL segments cannot be read
/// - Record CRC validation fails (after truncating the torn tail)
///
/// Gated to `cfg(test)` and the `test-support` feature: it collects an entire
/// WAL without the governor, stream filter, WAL pinning, or cancellation that
/// production recovery holds, so it must not exist in a default build.
///
/// # Panics
/// May panic if internal invariants are violated (e.g., `HashMap` consistency).
#[cfg(any(test, feature = "test-support"))]
pub fn replay_wal_directory(
    wal_dir: impl AsRef<Path>,
) -> Result<HashMap<String, ReplayedSealKey>, ScribeError> {
    let mut replayed = HashMap::new();
    replay_wal_directory_stream(wal_dir, |chunk| {
        for state in chunk.states.into_values() {
            merge_replayed_state(&mut replayed, state);
        }
        Ok(())
    })?;
    Ok(replayed)
}

/// Replay the WAL directory incrementally and emit bounded state chunks.
///
/// The callback runs on the WAL I/O lane. It must apply backpressure rather
/// than retain chunks: the production caller sends through a bounded channel
/// and publishes each chunk before the reader advances. The deduplication set
/// remains live for the scan so a retry split across chunks is still emitted
/// exactly once.
///
/// # Errors
///
/// Returns [`ScribeError`] when WAL discovery, validation, decoding, replay
/// assembly, or the synchronous settlement callback fails.
///
/// Gated with [`replay_wal_directory`] for the same reason: it omits the
/// governor, stream filter, and cancellation that the production replay lane
/// supplies through `replay_wal_directory_stream_accounted`.
#[cfg(any(test, feature = "test-support"))]
pub fn replay_wal_directory_stream(
    wal_dir: impl AsRef<Path>,
    emit: impl FnMut(ReplayChunk) -> Result<(), ScribeError>,
) -> Result<(), ScribeError> {
    let mut emit = emit;
    replay_wal_directory_stream_accounted(wal_dir, None, None, None, None, None, |chunk| {
        emit(chunk).map(|()| ReplayChunkSettlement {
            identity_memory: None,
        })
    })
}

/// The acknowledgement fences WAL recovery consults before it ends a shard
/// chain at a bad record.
///
/// Recovery runs on the WAL IO lane, a blocking thread outside the async
/// runtime, so the lookup blocks on the control-plane runtime for its one
/// read. It runs only when a chain ends in a bad record.
#[derive(Clone)]
pub(crate) struct ReplayFences {
    /// Operator session reading the batch fences, which span tenants.
    operator: vala_sql::OperatorPool,
    /// Runtime the blocking lane drives the read on.
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for ReplayFences {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReplayFences")
            .finish_non_exhaustive()
    }
}

impl ReplayFences {
    /// Creates the lookup over the operator session and its runtime.
    #[must_use]
    pub(crate) const fn new(
        operator: vala_sql::OperatorPool,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self { operator, runtime }
    }

    /// The newest acknowledgement fence of one WAL shard stream, or `None`
    /// when that stream acknowledged nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when `PostgreSQL` cannot answer, or a stored
    /// segment sequence or LSN is negative.
    ///
    /// # Panics
    ///
    /// Panics when called from inside the async runtime, which
    /// [`tokio::runtime::Handle::block_on`] forbids; the WAL IO lane is not.
    pub(crate) fn newest(
        &self,
        stream: StreamIdentity,
        shard: u8,
    ) -> Result<Option<crate::scribe::wal::NewestFence>, ScribeError> {
        let fence = self.runtime.block_on(async {
            vala_sql::queries::scribe_batch_commits::newest_wal_fence(
                &self.operator,
                stream.node_id.as_uuid(),
                stream.writer_epoch.as_i64(),
                i16::from(shard),
            )
            .await
        })?;
        fence
            .map(|(segment_sequence, lsn)| {
                let invalid = |_| ScribeError::Internal {
                    detail: "Scribe batch fence holds a negative WAL position".to_owned(),
                };
                Ok(crate::scribe::wal::NewestFence {
                    segment_sequence: u64::try_from(segment_sequence).map_err(invalid)?,
                    lsn: WalLsn::new(u64::try_from(lsn).map_err(invalid)?),
                })
            })
            .transpose()
    }
}

/// Replay the WAL directory with a bounded decode reservation on each emitted
/// batch. The production WAL lane supplies the governor and a shutdown flag;
/// unit tests may omit them for isolated parsing or deduplication. `fences`
/// lets a shard chain end at a bad record in its unacknowledged tail; without
/// it every bad record fails closed. The callback
/// returns whether its chunk reached durable retirement settlement, which lets
/// the reader release a completed segment pin without exposing later records.
/// Cancellation is observed between records and only after a started callback
/// has settled.
///
/// # Errors
///
/// Returns [`ScribeError`] for bounded discovery or admission refusal, WAL
/// corruption, replay identity conflicts, callback failure, or cancellation.
pub(crate) fn replay_wal_directory_stream_accounted(
    wal_dir: impl AsRef<Path>,
    recovery_stream: Option<StreamIdentity>,
    governor: Option<&ScribeResources>,
    wal: Option<&crate::scribe::wal::WalWriter>,
    cancelled: Option<&AtomicBool>,
    fences: Option<crate::scribe::wal::FenceLookup<'_>>,
    mut emit: impl FnMut(ReplayChunk) -> Result<ReplayChunkSettlement, ScribeError>,
) -> Result<(), ScribeError> {
    let wal_dir = wal_dir.as_ref();
    let reader = if let Some(current) = recovery_stream {
        WalReader::open_directory_for_recovery(wal_dir, current)?
    } else {
        WalReader::open_directory_unfiltered(wal_dir)?
    };
    // Key is (stream, recorded shard) so that each shard's records accumulate
    // independently, even where several shards share one WAL lane.
    let mut accumulators: HashMap<(StreamIdentity, u8), ReplayAccumulator<'_>> = HashMap::new();

    reader.for_each_stream_record_accounted(
        governor,
        wal,
        fences,
        |stream, wal_lane, accounted| {
            let (segment_path, record, payload_memory) = accounted.into_parts();
            let shard_id = record.shard_id.unwrap_or(wal_lane);
            if cancelled.is_some_and(|cancelled| cancelled.load(Ordering::Acquire)) {
                return Err(ScribeError::Internal {
                    detail: "WAL replay cancelled".to_owned(),
                });
            }
            if recovery_stream.is_some_and(|current| {
                stream.node_id != current.node_id || stream.writer_epoch >= current.writer_epoch
            }) {
                return Ok(false);
            }
            let key = (stream, shard_id);
            if let std::collections::hash_map::Entry::Vacant(entry) = accumulators.entry(key) {
                entry.insert(ReplayAccumulator::new(
                    stream,
                    shard_id,
                    wal_lane,
                    sealed_lsn_map(&shard_manifest_path(wal_dir, stream, shard_id))?,
                    governor,
                )?);
            }
            let segment_changed = accumulators
                .get(&key)
                .and_then(|accumulator| accumulator.current_segment_path.as_ref())
                .is_some_and(|current| current != &segment_path);
            if segment_changed {
                let accumulator =
                    accumulators
                        .get_mut(&key)
                        .ok_or_else(|| ScribeError::Internal {
                            detail: "replay accumulator disappeared at segment boundary".to_owned(),
                        })?;
                // WAL v8 may roll between a SLICE and its terminal COMMIT. Keep
                // that incomplete batch and its segment refs together, then emit
                // at the first later boundary where no batch crosses the cut.
                if accumulator.pending_batches.is_empty()
                    && let Some(chunk) = accumulator.take_chunk()?
                {
                    let settlement = emit(chunk)?;
                    accumulator.identity_memory = settlement.identity_memory;
                }
            }
            let completed_unit = accumulators
                .get_mut(&key)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay accumulator disappeared before append".to_owned(),
                })?
                .append(segment_path, &record, payload_memory)?;
            if completed_unit {
                let accumulator =
                    accumulators
                        .get_mut(&key)
                        .ok_or_else(|| ScribeError::Internal {
                            detail: "replay accumulator disappeared before unit handoff".to_owned(),
                        })?;
                if let Some(chunk) = accumulator.take_chunk()? {
                    let settlement = emit(chunk)?;
                    accumulator.identity_memory = settlement.identity_memory;
                }
            }
            // A completely cursor-suppressed segment has no cohort member and can
            // retire at EOF. Any pending/visible state remains pinned for handoff,
            // whichever of the lane's shards holds it.
            Ok(accumulators
                .iter()
                .filter(|((accumulated, _), accumulator)| {
                    *accumulated == stream && accumulator.wal_lane == wal_lane
                })
                .all(|(_, accumulator)| accumulator.segment_retirement_safe()))
        },
    )?;

    let accumulator_keys = accumulators.keys().copied().collect::<Vec<_>>();
    for key in accumulator_keys {
        if cancelled.is_some_and(|cancelled| cancelled.load(Ordering::Acquire)) {
            return Err(ScribeError::Internal {
                detail: "WAL replay cancelled".to_owned(),
            });
        }
        let accumulator = accumulators
            .get_mut(&key)
            .ok_or_else(|| ScribeError::Internal {
                detail: "replay accumulator disappeared during final handoff".to_owned(),
            })?;
        if let Some(chunk) = accumulator.take_chunk()? {
            let settlement = emit(chunk)?;
            accumulator.identity_memory = settlement.identity_memory;
        }
    }

    Ok(())
}

/// Return the epoch-local directory containing one stream's manifest.
#[must_use]
pub(crate) fn stream_directory(wal_dir: &Path, stream: StreamIdentity) -> std::path::PathBuf {
    wal_dir
        .join(stream.node_id.as_uuid().simple().to_string())
        .join(stream.writer_epoch.as_i64().to_string())
}

/// Returns the manifest holding one recorded shard lane's replay watermarks.
///
/// Every shard draws LSNs from the stream's one shared counter but stages its
/// own generations, so a seal key's watermark is only meaningful for the shard
/// that staged it: one watermark per stream would let a shard that staged a
/// later generation hide another shard's unstaged, acknowledged records from
/// replay. The manifest therefore lives beside that shard's WAL segments.
#[must_use]
pub(crate) fn shard_manifest_path(
    wal_dir: &Path,
    stream: StreamIdentity,
    shard: u8,
) -> std::path::PathBuf {
    stream_directory(wal_dir, stream)
        .join(format!("shard-{shard:02}"))
        .join("manifest")
}

/// Reads one shard manifest's per-seal-key watermarks, empty when absent.
///
/// # Errors
///
/// Returns [`ScribeError`] when an existing manifest cannot be read or parsed.
fn sealed_lsn_map(manifest_path: &Path) -> Result<HashMap<String, WalLsn>, ScribeError> {
    let manifest = read_manifest(manifest_path)?;
    Ok(manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .sealed_lsn
                .iter()
                .map(|(key, &lsn)| (key.clone(), WalLsn::new(lsn)))
                .collect()
        })
        .unwrap_or_default())
}

/// Owns the dedupe index and one bounded replay batch while the WAL reader
/// advances. The index survives batch boundaries; decoded state does not.
///
/// The `shard_id` field is the recorded shard of this accumulator's records.
/// It is threaded into every [`ReplayedSealKey`] so that replay dispatch can
/// route back to the exact original shard without recomputing the routing
/// key.
struct ReplayAccumulator<'a> {
    /// WAL stream identity for the records in this accumulator.
    stream: StreamIdentity,
    /// Shard that wrote this accumulator's records.
    shard_id: u8,
    /// WAL lane the records are read from.
    wal_lane: u8,
    /// Per-seal-key manifest watermarks below which records are skipped.
    sealed_lsn_map: HashMap<String, WalLsn>,
    /// Incomplete v8 batches retained until their terminal COMMIT is read.
    pending_batches: HashMap<[u8; 16], PendingBatch>,
    /// Decode ownership retained exclusively by incomplete slice sets.
    pending_memory: Option<ScribeMemoryLease>,
    /// Accounted canonical identities of completed slice sets already emitted.
    committed_batches: Vec<CommittedBatchEntry>,
    /// In-flight replay state keyed by seal-key path.
    states: HashMap<String, ReplayedSealKey>,
    /// Optional memory governor supplied by the production WAL lane.
    governor: Option<&'a ScribeResources>,
    /// Decode ownership for commit-authorized state awaiting handoff.
    memory: Option<ScribeMemoryLease>,
    /// Fixed replay-history reservation retained until this stream scan ends.
    identity_memory: Option<ScribeMemoryLease>,
    /// Accounted bytes for commit-authorized state awaiting handoff.
    memory_bytes: usize,
    /// Accounted bytes retained by incomplete slice sets.
    pending_memory_bytes: usize,
    /// Segment currently contributing records to this shard accumulator.
    current_segment_path: Option<std::path::PathBuf>,
}

impl<'a> ReplayAccumulator<'a> {
    /// Create an empty bounded replay batch with a zero-sized reservation.
    ///
    /// The recorded `shard_id` and the `wal_lane` it was read from are
    /// threaded into every [`ReplayedSealKey`] so that the caller can dispatch
    /// each replayed append back to its recorded shard and fence it on its
    /// lane.
    ///
    /// # Errors
    /// Returns [`ScribeError`] when the initial memory reservation fails.
    fn new(
        stream: StreamIdentity,
        shard_id: u8,
        wal_lane: u8,
        sealed_lsn_map: HashMap<String, WalLsn>,
        governor: Option<&'a ScribeResources>,
    ) -> Result<Self, ScribeError> {
        let memory = governor
            .map(|governor| governor.try_reserve_maintenance(MemoryCategory::Decode, 0))
            .transpose()?;
        let identity_memory = governor
            .map(|governor| governor.try_reserve_maintenance(MemoryCategory::Decode, 0))
            .transpose()?;
        let pending_memory = governor
            .map(|governor| governor.try_reserve_maintenance(MemoryCategory::Decode, 0))
            .transpose()?;
        Ok(Self {
            stream,
            shard_id,
            wal_lane,
            sealed_lsn_map,
            pending_batches: HashMap::new(),
            pending_memory,
            committed_batches: Vec::new(),
            states: HashMap::new(),
            governor,
            memory,
            identity_memory,
            memory_bytes: 0,
            pending_memory_bytes: 0,
            current_segment_path: None,
        })
    }

    /// Decodes one WAL record and releases slices only after their COMMIT.
    ///
    /// Returns `true` when this record completed a validated unit that can move
    /// immediately into the governed immutable owner. Incomplete slice sets
    /// retain distinct decode ownership, so writer-ordered slice groups cannot
    /// retain completed groups before their later sibling COMMITs arrive.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when decode accounting, the WAL record shape,
    /// or Arrow row inspection fails.
    fn append(
        &mut self,
        segment_path: std::path::PathBuf,
        record: &crate::scribe::wal::WalRecord,
        payload_memory: Option<ScribeMemoryLease>,
    ) -> Result<bool, ScribeError> {
        if self.current_segment_path.as_ref() != Some(&segment_path) {
            self.current_segment_path = Some(segment_path.clone());
        }
        if record.is_commit() {
            self.commit(&segment_path, record)?;
            return Ok(!self.states.is_empty());
        }
        if !record.is_slice() {
            return Err(ScribeError::Internal {
                detail: "WAL v8 contains an unknown record flag".to_owned(),
            });
        }
        if self.validate_pending_slice_header(record)? {
            return Ok(false);
        }
        // The WAL reader retains one validated payload while replay owns one
        // exact slice clone plus decoded fields. Pending slices retain that
        // ownership independently from commit-authorized handoff state.
        let record_memory_bytes = replay_record_memory_bytes(record)?;
        let batch_memory_bytes = self
            .pending_batches
            .get(&record.batch_id)
            .map(PendingBatch::memory_bytes)
            .transpose()?
            .unwrap_or_default()
            .checked_add(record_memory_bytes)
            .ok_or_else(|| ScribeError::Internal {
                detail: "replay pending-batch ownership plan overflow".to_owned(),
            })?;
        if self
            .governor
            .is_some_and(|governor| batch_memory_bytes > governor.maximum_ingress_envelope_bytes())
        {
            return Err(ScribeError::IngestBusy {
                table: "WAL replay batch".to_owned(),
            });
        }
        let previous_memory = self.pending_memory_bytes;
        let next_memory = previous_memory
            .checked_add(record_memory_bytes)
            .ok_or_else(|| ScribeError::Internal {
                detail: "replay pending ownership plan overflow".to_owned(),
            })?;
        if let Some(payload_memory) = payload_memory {
            let memory = self
                .pending_memory
                .as_mut()
                .ok_or_else(|| ScribeError::Internal {
                    detail: "accounted WAL payload lacks a pending replay decode owner".to_owned(),
                })?;
            memory
                .merge(payload_memory)
                .map_err(|error| ScribeError::Internal {
                    detail: error.to_string(),
                })?;
        }
        self.resize_pending_memory(next_memory)?;
        let decoded = decode_slice_payload(&record.payload)?;
        let seal_key = decoded.seal_key.clone();
        let append_slice_id = AppendSliceId {
            batch_id: uuid::Uuid::from_bytes(record.batch_id),
            seal_key: seal_key.clone(),
            slice_index: record.slice_index,
        };
        let seal_key_path = seal_key.canonical_key();
        if record.tenant_id != *seal_key.tenant.as_uuid().as_bytes() {
            return Err(ScribeError::Internal {
                detail: "WAL v8 slice tenant does not match its self-describing seal key"
                    .to_owned(),
            });
        }
        let pending = self
            .pending_batches
            .entry(record.batch_id)
            .or_insert_with(|| PendingBatch::new(record.tenant_id, record.slice_count));
        if pending.tenant_id != record.tenant_id || pending.slice_count != record.slice_count {
            return Err(ScribeError::Internal {
                detail: "WAL v8 batch has contradictory slice-set identity".to_owned(),
            });
        }
        pending.slices.insert(
            record.slice_index,
            PendingSlice {
                segment_path,
                record: record.clone(),
                decoded,
                append_slice_id,
                seal_key_path,
            },
        );
        self.pending_memory_bytes = next_memory;
        Ok(false)
    }

    /// Validates slice-set headers before any additional replay ownership is charged.
    ///
    /// Returns `true` for an exact duplicate slice that requires no decode or
    /// allocation and `false` for a new ordinal.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] for contradictory batch or duplicate identity.
    fn validate_pending_slice_header(&self, record: &WalRecord) -> Result<bool, ScribeError> {
        let Some(pending) = self.pending_batches.get(&record.batch_id) else {
            return Ok(false);
        };
        if pending.tenant_id != record.tenant_id || pending.slice_count != record.slice_count {
            return Err(ScribeError::Internal {
                detail: "WAL v8 batch has contradictory slice-set identity".to_owned(),
            });
        }
        let Some(existing) = pending.slices.get(&record.slice_index) else {
            return Ok(false);
        };
        if !same_slice_retry_facts(&existing.record, record) {
            return Err(ScribeError::Internal {
                detail: "WAL v8 batch has a contradictory duplicate slice".to_owned(),
            });
        }
        Ok(true)
    }

    /// Validates one terminal COMMIT and moves its complete slice set into replay state.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the commit has no complete matching slice
    /// set, its tenant or digest disagrees with the set, or a slice payload
    /// cannot be decoded into replay state.
    fn commit(&mut self, segment_path: &Path, record: &WalRecord) -> Result<(), ScribeError> {
        let identity = record.commit_identity()?;
        let earlier = self
            .committed_batches
            .iter()
            .find(|committed| committed.batch_id == record.batch_id)
            .map(|committed| committed.identity.clone());
        let contested = earlier.as_ref().is_some_and(|retained| {
            !retained.matches_frame(record) || !retained.matches_rows(&identity.logical_digest)
        });
        if earlier.is_some() && !contested {
            if let Some(pending) = self.pending_batches.remove(&record.batch_id) {
                validate_pending_batch(&pending, record, &identity)?;
                let bytes = pending.memory_bytes()?;
                self.pending_memory_bytes = self
                    .pending_memory_bytes
                    .checked_sub(bytes)
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "replay duplicate settlement underflow".to_owned(),
                    })?;
                self.resize_pending_memory(self.pending_memory_bytes)?;
            }
            return Ok(());
        }
        let Some(pending) = self.pending_batches.remove(&record.batch_id) else {
            // A batch whose SLICE records lived in an older WAL segment that was
            // retired after sealing can leave its terminal COMMIT in the next
            // surviving segment. When the shard's manifest watermark already
            // covers `record.lsn`, every slice of that batch is durably sealed
            // and the orphan COMMIT is safe to skip.
            if self
                .sealed_lsn_map
                .values()
                .any(|sealed| record.lsn <= *sealed)
            {
                return Ok(());
            }
            return Err(ScribeError::Internal {
                detail: "WAL v8 COMMIT has no preceding complete slice set".to_owned(),
            });
        };
        validate_pending_batch(&pending, record, &identity)?;
        let pending_bytes = pending.memory_bytes()?;
        self.transfer_pending_to_completed(pending_bytes)?;
        let mut commit =
            replayed_commit_identity(segment_path, &pending, identity.logical_digest, record)?;
        // A differing complete attempt is released for the durable fence to
        // judge rather than refused here: a provisional attempt the fence
        // never accepted must not block recovery of the one it did.
        commit.contested = contested;
        for slice in pending.slices.into_values() {
            if self
                .sealed_lsn_map
                .get(&slice.seal_key_path)
                .is_none_or(|sealed_lsn| slice.record.lsn > *sealed_lsn)
            {
                self.release_slice(slice, commit.clone(), segment_path)?;
            }
        }
        self.reserve_committed_identity()?;
        self.committed_batches.push(CommittedBatchEntry {
            batch_id: record.batch_id,
            identity: CommittedBatchIdentity::from_commit(record, identity.logical_digest),
        });
        Ok(())
    }

    /// Moves one validated slice set from pending decode ownership to the
    /// commit-authorized handoff owner without reacquiring root capacity.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] if the paired replay owners cannot
    /// reconcile the exact validated slice-set bytes.
    fn transfer_pending_to_completed(&mut self, bytes: usize) -> Result<(), ScribeError> {
        match (self.pending_memory.as_mut(), self.memory.as_mut()) {
            (Some(pending), Some(completed)) => pending.transfer_bytes_to(completed, bytes)?,
            (None, None) => {}
            _ => {
                return Err(ScribeError::Internal {
                    detail: "replay decode ownership is only partially initialized".to_owned(),
                });
            }
        }
        self.pending_memory_bytes =
            self.pending_memory_bytes
                .checked_sub(bytes)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay pending settlement underflow".to_owned(),
                })?;
        self.memory_bytes =
            self.memory_bytes
                .checked_add(bytes)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay completed ownership overflow".to_owned(),
                })?;
        Ok(())
    }

    /// Admits one additional compact replay identity before growing its vector.
    ///
    /// Eligible WAL bytes are bounded during discovery, while this reservation
    /// charges the actual identity count. This removes the unrelated 4,096
    /// commit ceiling without introducing an external recovery index.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the byte calculation overflows or the
    /// existing Scribe maintenance envelope cannot admit another identity.
    fn reserve_committed_identity(&mut self) -> Result<(), ScribeError> {
        let entries =
            self.committed_batches
                .len()
                .checked_add(1)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay committed-identity count overflow".to_owned(),
                })?;
        let bytes = entries
            .checked_mul(std::mem::size_of::<CommittedBatchEntry>())
            .ok_or_else(|| ScribeError::Internal {
                detail: "replay committed-identity bytes overflow".to_owned(),
            })?;
        if let Some(memory) = self.identity_memory.as_mut() {
            memory.resize_ingress(bytes)?;
        }
        self.committed_batches.reserve_exact(1);
        Ok(())
    }

    /// Adds one commit-authorized slice to the per-seal-key replay handoff.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the replayed Arrow payload cannot be read.
    fn release_slice(
        &mut self,
        slice: PendingSlice,
        commit: ReplayedCommitIdentity,
        commit_segment_path: &Path,
    ) -> Result<(), ScribeError> {
        let seal_key = slice.decoded.seal_key;
        let state = self
            .states
            .entry(slice.seal_key_path)
            .or_insert_with(|| ReplayedSealKey {
                stream: self.stream,
                seal_key: seal_key.clone(),
                shard_id: self.shard_id,
                wal_lane: self.wal_lane,
                data_records: Vec::new(),
                append_metas: Vec::new(),
                wal_segments: Vec::new(),
                commits: Vec::new(),
            });
        let segment = WalSegmentRef {
            path: slice.segment_path,
        };
        if !state.wal_segments.contains(&segment) {
            state.wal_segments.push(segment);
        }
        let commit_segment = WalSegmentRef {
            path: commit_segment_path.to_path_buf(),
        };
        if !state.wal_segments.contains(&commit_segment) {
            state.wal_segments.push(commit_segment);
        }
        if !state
            .commits
            .iter()
            .any(|existing| existing.same_attempt(&commit))
        {
            state.commits.push(commit);
        }
        let rows_accepted = count_rows(&slice.decoded.data);
        state.data_records.push(slice.decoded.data);
        state.append_metas.push(ReplayedAppendMeta {
            batch_id: slice.record.batch_id,
            payload_digest: ContentHasher::digest(&slice.record.payload),
            payload_len: u32::try_from(slice.record.payload.len()).map_err(|_| {
                ScribeError::Internal {
                    detail: "replayed WAL payload exceeds its u32 record bound".to_owned(),
                }
            })?,
            slice_count: slice.record.slice_count,
            wal_lsn: slice.record.lsn,
            rows_accepted,
            append_slice_id: slice.append_slice_id,
            schema_fingerprint: slice.decoded.schema_fingerprint,
        });
        Ok(())
    }

    /// Move commit-authorized state into a handoff and retain pending slices.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the maintenance envelope is
    /// occupied, or [`ScribeError::Internal`] for accounting, poison, or other
    /// resource-owner failures.
    fn take_chunk(&mut self) -> Result<Option<ReplayChunk>, ScribeError> {
        if self.states.is_empty() {
            return Ok(None);
        }
        let next_memory = self
            .governor
            .map(|governor| governor.try_reserve_maintenance(MemoryCategory::Decode, 0))
            .transpose()?;
        let chunk = ReplayChunk {
            states: std::mem::take(&mut self.states),
            memory: self.memory.take(),
            identity_memory: self.identity_memory.take(),
        };
        self.memory = next_memory;
        self.memory_bytes = 0;
        Ok(Some(chunk))
    }

    /// Resize ownership for incomplete slice sets after replay validation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when pending state has no decode
    /// owner, or propagates the root-governed resize refusal.
    fn resize_pending_memory(&mut self, bytes: usize) -> Result<(), ScribeError> {
        if let Some(memory) = self.pending_memory.as_mut() {
            memory.resize_ingress(bytes)?;
        }
        Ok(())
    }

    /// Returns whether the current segment produced no unpublished state.
    #[must_use]
    fn segment_retirement_safe(&self) -> bool {
        self.pending_batches.is_empty() && self.states.is_empty()
    }
}

/// Returns the exact decode reservation retained for one pending WAL slice.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the fixed replay ownership plan
/// overflows `usize`.
fn replay_record_memory_bytes(record: &WalRecord) -> Result<usize, ScribeError> {
    record
        .payload
        .len()
        .checked_add(record.payload.len())
        .and_then(|bytes| bytes.checked_add(REPLAY_RECORD_OVERHEAD_BYTES))
        .ok_or_else(|| ScribeError::Internal {
            detail: "replay record ownership plan overflow".to_owned(),
        })
}

/// A v8 slice set held until its terminal WAL COMMIT proves it complete.
#[derive(Debug)]
struct PendingBatch {
    /// Tenant copied from every slice and checked against the COMMIT header.
    tenant_id: [u8; 16],
    /// Required number of contiguous slice ordinals.
    slice_count: u32,
    /// Decoded slices keyed by their stable ordinal.
    slices: BTreeMap<u32, PendingSlice>,
}

/// Minimal canonical identity retained after one batch has replayed.
///
/// Replay retains this identity instead of every slice payload. A later
/// duplicate COMMIT is accepted only when its frame agrees and the slice set it
/// closes reproduces the same logical rows, so a batch identity reused for
/// different rows is still refused while an honest retry of the same rows is
/// recognized as the batch that already committed.
#[derive(Clone, Debug)]
struct CommittedBatchIdentity {
    /// Tenant authenticated by both the slice set and its terminal record.
    tenant_id: [u8; 16],
    /// Number of ordered slices authenticated by the terminal record.
    slice_count: u32,
    /// Logical row identity of the batch this terminal record closed.
    ///
    /// This is the digest the durable SQL fence stores. It is carried by the
    /// terminal record itself alongside the WAL digest: the WAL digest binds
    /// exact frame bytes, and every slice payload embeds its own attempt's
    /// managed correlation columns, so a second honest attempt at the same
    /// batch legitimately carries a different WAL digest. Only the logical
    /// identity can answer whether two terminal records closed the same rows.
    logical_digest: crate::tables::identity::ContentDigest,
}

/// Fixed-layout lookup entry retained for exact retry validation during replay.
#[derive(Debug)]
struct CommittedBatchEntry {
    /// Stable logical batch key within this WAL stream and shard.
    batch_id: [u8; 16],
    /// Canonical terminal identity authenticated by WAL v8.
    identity: CommittedBatchIdentity,
}

impl CommittedBatchIdentity {
    /// Retains the bounded identity needed to validate a later duplicate COMMIT.
    ///
    /// # Panics
    ///
    /// Never panics; `logical_digest` is supplied by the caller after decoding
    /// the terminal record's [`WalCommitIdentity`].
    #[must_use]
    fn from_commit(
        record: &WalRecord,
        logical_digest: crate::tables::identity::ContentDigest,
    ) -> Self {
        Self {
            tenant_id: record.tenant_id,
            slice_count: record.slice_count,
            logical_digest,
        }
    }

    /// Returns whether `record` is a terminal record framed for this batch.
    ///
    /// This checks only what the COMMIT record itself can authenticate: that it
    /// is a terminal record for the same tenant closing the same cardinality.
    /// Whether it closed the same rows is [`Self::matches_rows`], because that
    /// question needs the duplicate's slice set and not just its frame.
    #[must_use]
    fn matches_frame(&self, record: &WalRecord) -> bool {
        record.is_commit()
            && self.tenant_id == record.tenant_id
            && self.slice_count == record.slice_count
    }

    /// Returns whether a duplicate COMMIT closed this batch's same logical rows.
    #[must_use]
    fn matches_rows(&self, logical_digest: &crate::tables::identity::ContentDigest) -> bool {
        self.logical_digest == *logical_digest
    }
}

impl PendingBatch {
    /// Starts a pending slice set using the first validated slice header.
    #[must_use]
    const fn new(tenant_id: [u8; 16], slice_count: u32) -> Self {
        Self {
            tenant_id,
            slice_count,
            slices: BTreeMap::new(),
        }
    }

    /// Returns the replay decode reservation owned by this pending slice set.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when checked payload or aggregate
    /// ownership arithmetic overflows.
    fn memory_bytes(&self) -> Result<usize, ScribeError> {
        self.slices.values().try_fold(0_usize, |bytes, slice| {
            let slice_bytes = slice
                .record
                .payload
                .len()
                .checked_add(slice.record.payload.len())
                .and_then(|bytes| bytes.checked_add(REPLAY_RECORD_OVERHEAD_BYTES))
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay pending-slice ownership plan overflow".to_owned(),
                })?;
            bytes
                .checked_add(slice_bytes)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay pending-batch ownership plan overflow".to_owned(),
                })
        })
    }
}

/// One decoded but not yet commit-authorized replay slice.
#[derive(Debug)]
struct PendingSlice {
    /// WAL segment that must remain pinned while this slice is replayed.
    segment_path: std::path::PathBuf,
    /// Original validated WAL header and CRC-protected payload identity.
    record: WalRecord,
    /// Self-describing payload decoded before it is admitted to replay state.
    decoded: DecodedSlicePayload,
    /// Exact retry identity for duplicate suppression after COMMIT.
    append_slice_id: AppendSliceId,
    /// Seal-key path used for manifest watermarks.
    seal_key_path: String,
}

/// Computes the v8 COMMIT `wal_digest` over one ordered slice set.
///
/// The write path and replay both bind the ordinal, exact payload length, and
/// XXH3-128 payload digest, so a reordered or substituted slice cannot be
/// authorized by a valid terminal record.
#[must_use]
fn slice_set_digest<'a>(
    slices: impl Iterator<Item = &'a PendingSlice>,
) -> crate::tables::identity::ContentDigest {
    let mut digest = ContentHasher::new();
    for slice in slices {
        digest.update(slice.record.slice_index.to_le_bytes());
        digest.update(
            u32::try_from(slice.record.payload.len())
                .expect("invariant: decoded WAL payload length is bounded by its u32 header")
                .to_le_bytes(),
        );
        digest.update(ContentHasher::digest(&slice.record.payload));
    }
    digest.finish()
}

/// Reconstructs the durable SQL-fence identity from a validated pending batch.
///
/// # Errors
///
/// Returns [`ScribeError`] when the segment sequence or first LSN cannot be
/// reconstructed from validated WAL state.
fn replayed_commit_identity(
    segment_path: &Path,
    pending: &PendingBatch,
    slice_set_digest: crate::tables::identity::ContentDigest,
    commit: &WalRecord,
) -> Result<ReplayedCommitIdentity, ScribeError> {
    let first = pending
        .slices
        .values()
        .next()
        .ok_or_else(|| ScribeError::Internal {
            detail: "WAL v8 COMMIT has no first slice identity".to_owned(),
        })?;
    let request_id = uuid::Uuid::from_bytes(commit.commit_identity()?.request_id);
    let segment_sequence = segment_path
        .file_stem()
        .and_then(|value| value.to_str())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| ScribeError::Internal {
            detail: "WAL replay commit segment sequence is invalid".to_owned(),
        })?;
    Ok(ReplayedCommitIdentity {
        batch_id: commit.batch_id,
        slice_set_digest,
        slice_count: commit.slice_count,
        segment_sequence,
        wal_lsn_min: first.record.lsn,
        wal_lsn_max: commit.lsn,
        request_id,
        contested: false,
    })
}

/// Validates that one pending slice set is exactly closed by `commit`.
///
/// # Errors
///
/// Returns [`ScribeError`] when tenant or cardinality identity disagrees, the
/// slice ordinals are incomplete, or the replayed slice frames do not reproduce
/// the terminal record's `wal_digest`.
fn validate_pending_batch(
    pending: &PendingBatch,
    commit: &WalRecord,
    identity: &WalCommitIdentity,
) -> Result<(), ScribeError> {
    if pending.tenant_id != commit.tenant_id || pending.slice_count != commit.slice_count {
        return Err(ScribeError::Internal {
            detail: "WAL v8 COMMIT identity does not match its slice set".to_owned(),
        });
    }
    if usize::try_from(pending.slice_count).ok() != Some(pending.slices.len())
        || pending
            .slices
            .keys()
            .enumerate()
            .any(|(index, slice_index)| usize::try_from(*slice_index).ok() != Some(index))
    {
        return Err(ScribeError::Internal {
            detail: "WAL v8 COMMIT closes an incomplete or unordered slice set".to_owned(),
        });
    }
    if slice_set_digest(pending.slices.values()) != identity.wal_digest {
        return Err(ScribeError::Internal {
            detail: "WAL v8 COMMIT digest does not match its slice set".to_owned(),
        });
    }
    Ok(())
}

/// Returns whether two same-ordinal SLICE records carry identical retry facts.
///
/// LSN and segment location deliberately do not participate: an idempotent
/// retry receives a fresh physical WAL position. Every logical identity and
/// payload byte must otherwise match exactly.
#[must_use]
fn same_slice_retry_facts(existing: &WalRecord, duplicate: &WalRecord) -> bool {
    existing.is_slice()
        && duplicate.is_slice()
        && existing.tenant_id == duplicate.tenant_id
        && existing.batch_id == duplicate.batch_id
        && existing.slice_index == duplicate.slice_index
        && existing.slice_count == duplicate.slice_count
        && existing.payload == duplicate.payload
}

fn count_rows(data: &[u8]) -> usize {
    arrow::ipc::reader::StreamReader::try_new(Cursor::new(data), None)
        .ok()
        .map_or(0, |reader| {
            reader
                .filter_map(Result::ok)
                .map(|batch| batch.num_rows())
                .sum()
        })
}

#[cfg(any(test, feature = "test-support"))]
/// Merge an incoming per-shard replay state for the same seal key into the
/// accumulated result map.
///
/// When the same seal key was written across multiple shards (as after a
/// shard-count change), this function is called once per contributing
/// shard. After merging, the two parallel append vectors (`data_records`,
/// `append_metas`) are sorted by [`WalLsn`] so that the caller always
/// observes appends in their original temporal order. Pod-global
/// LSNs are monotonic across shards, so this sort is always correct.
///
/// Records from a different stream identity are stored under a compound key
/// rather than merged, preserving the per-stream dedup invariant.
fn merge_replayed_state(
    replayed: &mut HashMap<String, ReplayedSealKey>,
    incoming: ReplayedSealKey,
) {
    let key = incoming.seal_key.canonical_key();
    let Some(existing) = replayed.get_mut(&key) else {
        replayed.insert(key, incoming);
        return;
    };
    if existing.stream != incoming.stream {
        replayed.insert(format!("{key}/stream={}", incoming.stream), incoming);
        return;
    }
    existing.data_records.extend(incoming.data_records);
    existing.append_metas.extend(incoming.append_metas);
    for segment in incoming.wal_segments {
        if !existing.wal_segments.contains(&segment) {
            existing.wal_segments.push(segment);
        }
    }
    for commit in incoming.commits {
        if !existing
            .commits
            .iter()
            .any(|candidate| candidate.same_attempt(&commit))
        {
            existing.commits.push(commit);
        }
    }
    // Re-sort the parallel append vectors by LSN so cross-shard merges produce
    // a temporally ordered result. Build a sort key over append_metas indices,
    // then permute both parallel vectors together.
    let n = existing.append_metas.len();
    let mut indices: Vec<usize> = (0..n).collect();
    indices.sort_by_key(|&i| existing.append_metas[i].wal_lsn);
    let mut sorted_metas = Vec::with_capacity(n);
    let mut sorted_data = Vec::with_capacity(n);
    for i in &indices {
        sorted_metas.push(existing.append_metas[*i].clone());
        sorted_data.push(existing.data_records[*i].clone());
    }
    existing.append_metas = sorted_metas;
    existing.data_records = sorted_data;
}

#[cfg(test)]
mod tests;
