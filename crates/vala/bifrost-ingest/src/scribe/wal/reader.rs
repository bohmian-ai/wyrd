use super::{
    Arc, BTreeMap, ContentDigest, DecodedWalRecordHeader, FenceLookup, File, HashMap, Instant,
    OpenOptions, Path, PathBuf, SEGMENT_HEADER_SIZE, ScribeError, ScribeMemoryLease,
    ScribeResources, Seek, SeekFrom, StreamIdentity, Uuid, WAL_RECOVERY_FILE_LIMIT,
    WAL_RECOVERY_PATH_LIMIT, WalHandle, WalLsn, WalRecord, WalSegment, WalSegmentRef, WalWriter,
    io, is_bad_record_error, is_torn_tail_error, record_wal_fsync, wal_io_error,
};
#[cfg(test)]
use super::{WAL_RECOVERY_SYNC_COUNT, WAL_REPLAY_PAYLOAD_ALLOCATIONS};

/// WAL reader — reads segments and returns records.
#[derive(Debug)]
pub struct WalReader {
    pub(super) segments: Vec<Arc<WalSegment>>,
}

/// Stream identity and shard grouping used to merge WAL segments by LSN.
pub(super) type WalStreams = BTreeMap<([u8; 16], i64), BTreeMap<u8, Vec<Arc<WalSegment>>>>;

/// Lazy record cursor over one shard's ordered segment chain.
///
/// The cursor retains only a fixed record header while participating in the
/// stream-wide LSN merge. It allocates a payload only after that record is
/// selected as the next record in the stream.
#[derive(Debug)]
struct ShardRecordCursor {
    /// Segments for one `(node, epoch, shard)` ordered by segment sequence.
    pub(super) segments: Vec<Arc<WalSegment>>,
    /// Index of the next segment that has not yet been opened.
    pub(super) next_segment: usize,
    /// Independently opened current segment used for replay and tail repair.
    pub(super) file: Option<File>,
    /// Current segment path returned with the selected record.
    pub(super) path: Option<PathBuf>,
    /// Byte offset at which the peeked record begins.
    pub(super) record_offset: u64,
    /// Record tag of the current segment; a record carrying another is stale.
    pub(super) segment_tag: u32,
    /// Validated header waiting for stream-wide LSN selection.
    pub(super) header: Option<DecodedWalRecordHeader>,
    /// Last consumed LSN, spanning every ordered segment in this shard chain.
    pub(super) previous_lsn: Option<WalLsn>,
    /// Existing WAL handle used to pin each segment while it is being read.
    pub(super) pin_wal: Option<WalHandle>,
    /// Current segment pin retained until the reader proves the file complete.
    pub(super) segment_pin: Option<ReplaySegmentPin>,
    /// Whether the final visited record left no unpublished group in this segment.
    pub(super) segment_retirement_safe: bool,
}

/// Pins one replay segment in the existing WAL retirement reference owner.
///
/// A failed or cancelled scan deliberately drops this object without releasing
/// its reference, preserving unread WAL until process restart. Successful EOF
/// consumes the pin through [`Self::release`].
#[derive(Debug)]
struct ReplaySegmentPin {
    /// Existing shard WAL handle that owns the retirement reference map.
    pub(super) wal: WalHandle,
    /// Exact segment protected while its reader may still consume records.
    pub(super) segment: WalSegmentRef,
}

impl ReplaySegmentPin {
    /// Acquires one reader-owned reference before a segment file is opened.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the existing WAL reference owner cannot
    /// retain the segment.
    pub(super) fn acquire(wal: WalHandle, segment: WalSegmentRef) -> Result<Self, ScribeError> {
        wal.retain_segments(std::slice::from_ref(&segment))?;
        Ok(Self { wal, segment })
    }

    /// Releases the reader reference after the segment reaches a safe EOF.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retirement reference settlement or durable
    /// closed-file deletion fails.
    pub(super) fn release(self, delete_if_unreferenced: bool) -> Result<(), ScribeError> {
        self.wal
            .release_replay_pin(&self.segment, delete_if_unreferenced)
    }
}

impl ShardRecordCursor {
    /// Creates a lazy cursor for one ordered shard segment chain.
    #[must_use]
    pub(super) fn new(mut segments: Vec<Arc<WalSegment>>, wal: Option<WalHandle>) -> Self {
        segments.sort_by(|left, right| {
            left.header()
                .seg_seq
                .cmp(&right.header().seg_seq)
                .then_with(|| left.path().cmp(right.path()))
        });
        Self {
            segments,
            next_segment: 0,
            file: None,
            path: None,
            record_offset: SEGMENT_HEADER_SIZE as u64,
            segment_tag: 0,
            header: None,
            previous_lsn: None,
            pin_wal: wal,
            segment_pin: None,
            segment_retirement_safe: false,
        }
    }

    /// Returns the next validated LSN without allocating its payload.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a segment cannot be opened or positioned,
    /// a complete header is invalid, or torn-tail repair cannot be persisted.
    pub(super) fn peek_lsn(
        &mut self,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<Option<WalLsn>, ScribeError> {
        self.ensure_header(fences)?;
        Ok(self.header.as_ref().map(|header| header.lsn))
    }

    /// Consumes the selected record and authenticates its payload and CRC.
    ///
    /// A torn final payload or CRC is truncated and returns `None`; the caller
    /// can continue with the next segment. Complete corruption fails closed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for payload corruption, non-monotonic shard LSN,
    /// filesystem errors, or a failed durable torn-tail repair.
    pub(super) fn take_record(
        &mut self,
        governor: Option<&ScribeResources>,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<Option<(PathBuf, WalRecord, Option<ScribeMemoryLease>)>, ScribeError> {
        self.ensure_header(fences)?;
        let Some(header) = self.header.take() else {
            return Ok(None);
        };
        if governor.is_some_and(|governor| {
            header.payload_bytes() > governor.maximum_ingress_envelope_bytes()
        }) {
            return Err(ScribeError::IngestBusy {
                table: "WAL recovery segment".to_owned(),
            });
        }
        // The fixed header is validated before this reservation. Holding the
        // lease across decode and the visitor prevents the payload allocation
        // from ever becoming unaccounted recovery memory.
        let payload_memory = governor
            .map(|governor| {
                governor.try_reserve_maintenance(
                    crate::resources::scribe_memory::MemoryCategory::Decode,
                    header.payload_bytes(),
                )
            })
            .transpose()?;
        let file = self.file.as_mut().ok_or_else(|| ScribeError::Internal {
            detail: "WAL replay cursor lost its current segment".to_owned(),
        })?;
        let record = match WalRecord::decode_payload_from(file, &header) {
            Ok(record) => record,
            Err(error) if is_torn_tail_error(&error) => {
                self.repair_torn_tail()?;
                return Ok(None);
            }
            Err(error) if is_bad_record_error(&error) => {
                self.end_at_bad_record(error, fences)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if self
            .previous_lsn
            .is_some_and(|previous| record.lsn <= previous)
        {
            return Err(ScribeError::Internal {
                detail: "WAL v8 contains non-monotonic committed LSNs across ordered segments"
                    .to_owned(),
            });
        }
        self.previous_lsn = Some(record.lsn);
        let path = self.path.clone().ok_or_else(|| ScribeError::Internal {
            detail: "WAL replay cursor lost its segment path".to_owned(),
        })?;
        Ok(Some((path, record, payload_memory)))
    }

    /// Advances through clean segment ends until one header or stream EOF exists.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for open, seek, header validation, or torn-tail
    /// repair failures.
    pub(super) fn ensure_header(
        &mut self,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<(), ScribeError> {
        while self.header.is_none() {
            if self.file.is_none() && !self.open_next_segment()? {
                return Ok(());
            }
            let file = self.file.as_mut().ok_or_else(|| ScribeError::Internal {
                detail: "WAL replay cursor failed to retain an opened segment".to_owned(),
            })?;
            self.record_offset = file
                .stream_position()
                .map_err(|error| ScribeError::Internal {
                    detail: format!("WAL record position failed: {error}"),
                })?;
            match WalRecord::decode_header_from(file, self.segment_tag) {
                Ok(Some(header)) => self.header = Some(header),
                Ok(None) => {
                    self.file = None;
                    self.path = None;
                    if let Some(pin) = self.segment_pin.take() {
                        pin.release(self.segment_retirement_safe)?;
                    }
                    self.segment_retirement_safe = false;
                }
                Err(error) if is_torn_tail_error(&error) => self.repair_torn_tail()?,
                Err(error) if is_bad_record_error(&error) => {
                    self.end_at_bad_record(error, fences)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Ends this shard chain at the complete but invalid record at
    /// `record_offset` when it lies in the unacknowledged tail.
    ///
    /// One fsync makes a group's SLICE and COMMIT records durable together,
    /// so a crash during it can leave any of the group's blocks unwritten. No
    /// batch of that group was acknowledged: its fence commits only after the
    /// fsync. The record is in that tail when it is in the chain's last
    /// segment and the stream's newest fence lies before it; the chain is then
    /// truncated there exactly like a torn tail.
    ///
    /// # Errors
    ///
    /// Returns `error` when no fence authority is supplied or a later segment
    /// follows, an error naming the fence when an acknowledged COMMIT lies at
    /// or beyond the record, or the fence lookup or truncation failure.
    pub(super) fn end_at_bad_record(
        &mut self,
        error: ScribeError,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<(), ScribeError> {
        let Some(fences) = fences else {
            return Err(error);
        };
        let Some(segment) = self
            .segments
            .last()
            .filter(|_| self.next_segment == self.segments.len())
        else {
            return Err(error);
        };
        let header = segment.header();
        let (seg_seq, shard_id) = (header.seg_seq, header.shard_id);
        let stream = StreamIdentity::new(
            crate::stream_identity::NodeId::new(Uuid::from_bytes(header.node_id)),
            crate::stream_identity::WriterEpoch::new(header.writer_epoch),
        );
        let acknowledged = fences(stream, shard_id)?.filter(|fence| {
            fence.segment_sequence >= seg_seq
                && self.previous_lsn.is_none_or(|last| fence.lsn > last)
        });
        if let Some(fence) = acknowledged {
            return Err(ScribeError::Internal {
                detail: format!(
                    "WAL v8 bad record precedes acknowledged COMMIT LSN {} in segment {}: {error}",
                    fence.lsn, fence.segment_sequence
                ),
            });
        }
        tracing::warn!(
            segment = ?self.path,
            offset = self.record_offset,
            last_lsn = ?self.previous_lsn,
            %error,
            "WAL recovery ended a shard chain at its first bad record, in the unacknowledged tail"
        );
        self.repair_torn_tail()
    }

    /// Opens and positions the next segment in this shard chain.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the segment cannot be opened or positioned
    /// immediately after its already-validated prologue.
    pub(super) fn open_next_segment(&mut self) -> Result<bool, ScribeError> {
        let Some(segment) = self.segments.get(self.next_segment) else {
            return Ok(false);
        };
        self.next_segment = self.next_segment.saturating_add(1);
        self.segment_retirement_safe = false;
        self.segment_tag = segment.header().record_tag();
        if let Some(wal) = self.pin_wal.as_ref() {
            self.segment_pin = Some(ReplaySegmentPin::acquire(wal.clone(), segment.reference())?);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(segment.path())
            .map_err(|error| wal_io_error("failed to open WAL segment for replay", &error))?;
        file.seek(SeekFrom::Start(SEGMENT_HEADER_SIZE as u64))
            .map_err(|error| wal_io_error("failed to seek WAL segment for replay", &error))?;
        self.path = Some(segment.path().to_path_buf());
        self.file = Some(file);
        Ok(true)
    }

    /// Truncates and fsyncs the current incomplete final record.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a later segment proves the torn record is
    /// not the stream tail, or when truncation or the repair fsync fails.
    pub(super) fn repair_torn_tail(&mut self) -> Result<(), ScribeError> {
        if self.next_segment < self.segments.len() {
            return Err(ScribeError::Internal {
                detail: "WAL v8 contains a torn record before a later shard segment".to_owned(),
            });
        }
        let file = self.file.as_mut().ok_or_else(|| ScribeError::Internal {
            detail: "WAL torn-tail repair lost its current segment".to_owned(),
        })?;
        file.set_len(self.record_offset)
            .map_err(|error| wal_io_error("WAL torn-tail truncation failed", &error))?;
        let started = Instant::now();
        #[cfg(test)]
        WAL_RECOVERY_SYNC_COUNT.with(|count| count.set(count.get() + 1));
        let result = file
            .sync_data()
            .map_err(|error| wal_io_error("WAL torn-tail sync failed", &error));
        record_wal_fsync(&result, started);
        result?;
        self.file = None;
        self.path = None;
        self.header = None;
        if let Some(pin) = self.segment_pin.take() {
            pin.release(self.segment_retirement_safe)?;
        }
        self.segment_retirement_safe = false;
        Ok(())
    }
}

/// One validated WAL record paired with its already-charged payload owner.
///
/// Field order keeps the record alive until the payload lease is released on
/// every callback exit. Replay consumes the value to merge that lease into its
/// Decode owner without a release-and-reacquire window.
pub(crate) struct AccountedWalRecord {
    /// Durable segment path contributing the record.
    pub(super) path: PathBuf,
    /// Validated decoded WAL record.
    pub(super) record: WalRecord,
    /// Root-backed payload lease present for governed replay.
    pub(super) payload_memory: Option<ScribeMemoryLease>,
}

impl AccountedWalRecord {
    /// Separates the owned record handoff for replay assembly.
    pub(crate) fn into_parts(self) -> (PathBuf, WalRecord, Option<ScribeMemoryLease>) {
        (self.path, self.record, self.payload_memory)
    }
}

impl WalReader {
    /// Open only segments belonging to `stream`.
    ///
    /// A Scribe WAL directory may retain segments from another writer epoch
    /// after a restart. The live-tail path is stream-scoped, so it must reject
    /// those segments at the read boundary. Tenant IDs are intentionally not a
    /// filter here: one pod stream can contain multiple tenants, while the
    /// tail response is scoped by the stream identity.
    pub fn open_directory(
        dir: impl AsRef<Path>,
        stream: StreamIdentity,
    ) -> Result<Self, ScribeError> {
        Self::open_directory_filtered(dir, Some(stream))
    }

    /// Open all segments in the given directory for replay.
    ///
    /// Replay intentionally reconstructs state across writer epochs. Callers
    /// serving a live stream must use [`Self::open_directory`] so stale or
    /// foreign stream segments are excluded at the read boundary.
    pub fn open_directory_unfiltered(dir: impl AsRef<Path>) -> Result<Self, ScribeError> {
        Self::open_directory_filtered(dir, None)
    }

    /// Opens bounded same-node segments from epochs older than the live writer.
    ///
    /// Recovery begins at the current node directory, so foreign or malformed
    /// WAL trees are never opened or charged as replay work. Eligible files are
    /// bounded by count, path length, individual size, and aggregate bytes
    /// before any record payload is inspected.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when eligible discovery exceeds a V1 bound, an
    /// eligible directory or file cannot be inspected, or segment identities
    /// are invalid, duplicated, or out of order.
    pub fn open_directory_for_recovery(
        dir: impl AsRef<Path>,
        current: StreamIdentity,
    ) -> Result<Self, ScribeError> {
        let node_dir = dir
            .as_ref()
            .join(current.node_id.as_uuid().simple().to_string());
        if !node_dir.exists() {
            return Ok(Self {
                segments: Vec::new(),
            });
        }
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&node_dir).map_err(|error| ScribeError::Internal {
            detail: format!("failed to read WAL node directory: {error}"),
        })? {
            let entry = entry.map_err(|error| ScribeError::Internal {
                detail: format!("failed to read WAL epoch directory entry: {error}"),
            })?;
            if !entry.path().is_dir() {
                continue;
            }
            let Some(epoch) = entry
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<i64>().ok())
            else {
                continue;
            };
            if epoch >= current.writer_epoch.as_i64() {
                continue;
            }
            collect_bounded_segment_paths(&entry.path(), &mut paths)?;
        }
        Self::open_paths(paths, Some(*current.node_id.as_uuid().as_bytes()))
    }

    /// Opens and orders every segment admitted by the optional stream filter.
    ///
    /// # Errors
    ///
    /// Returns the directory traversal, segment open/header validation,
    /// duplicate-sequence, or stream-ordering error encountered while building
    /// the reader.
    pub(super) fn open_directory_filtered(
        dir: impl AsRef<Path>,
        stream: Option<StreamIdentity>,
    ) -> Result<Self, ScribeError> {
        let dir = dir.as_ref();
        if !dir.exists() {
            return Ok(Self {
                segments: Vec::new(),
            });
        }

        let mut paths = Vec::new();
        collect_segment_paths(dir, &mut paths)?;
        let mut reader = Self::open_paths(
            paths,
            stream.map(|stream| *stream.node_id.as_uuid().as_bytes()),
        )?;
        if let Some(stream) = stream {
            reader
                .segments
                .retain(|segment| segment.header().writer_epoch == stream.writer_epoch.as_i64());
        }
        Ok(reader)
    }

    /// Opens, sorts, and validates already-discovered WAL paths.
    ///
    /// A segment at or below its shard manifest's safe frontier holds nothing
    /// replay may restore, and a crash can leave it behind with an earlier
    /// part of one of its batches already deleted, so it is removed instead of
    /// read.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a segment cannot be opened, belongs to a
    /// different node, or duplicates an existing stream/shard/sequence key, a
    /// shard manifest cannot be read, or a covered segment cannot be removed.
    pub(super) fn open_paths(
        paths: Vec<PathBuf>,
        node_filter: Option<[u8; 16]>,
    ) -> Result<Self, ScribeError> {
        let mut segments = Vec::new();
        for path in paths {
            if path.extension().and_then(|s| s.to_str()) == Some("wal") {
                let segment = WalSegment::open(&path)?;
                if node_filter.is_some_and(|node_id| segment.header().node_id != node_id) {
                    continue;
                }
                segments.push(Arc::new(segment));
            }
        }

        // Segment filenames are decimal sequence numbers, so lexicographic
        // path ordering would place `10.wal` before `2.wal`. Replay and live
        // tail both depend on physical stream order for LSN monotonicity;
        // sort by the self-describing header fields and use the path only as
        // a deterministic tie breaker for duplicate paths.
        segments.sort_by(|left, right| {
            let left_header = left.header();
            let right_header = right.header();
            left_header
                .node_id
                .cmp(&right_header.node_id)
                .then_with(|| left_header.writer_epoch.cmp(&right_header.writer_epoch))
                .then_with(|| left_header.shard_id.cmp(&right_header.shard_id))
                .then_with(|| left_header.seg_seq.cmp(&right_header.seg_seq))
                .then_with(|| left.path().cmp(right.path()))
        });

        for pair in segments.windows(2) {
            let left = pair[0].header();
            let right = pair[1].header();
            if left.node_id == right.node_id
                && left.writer_epoch == right.writer_epoch
                && left.shard_id == right.shard_id
                && left.seg_seq == right.seg_seq
            {
                return Err(ScribeError::Internal {
                    detail: "duplicate WAL stream/shard/segment identity".to_owned(),
                });
            }
        }

        let mut frontiers = HashMap::<PathBuf, Option<u64>>::new();
        let mut uncovered = Vec::with_capacity(segments.len());
        for segment in segments {
            let directory = segment.path().parent().map(Path::to_path_buf);
            let safe = match directory {
                None => None,
                Some(directory) => match frontiers.entry(directory) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let safe =
                            crate::scribe::manifest::read_manifest(entry.key().join("manifest"))?
                                .and_then(|manifest| manifest.safe_segment);
                        *entry.insert(safe)
                    }
                },
            };
            if safe.is_some_and(|safe| segment.header().seg_seq <= safe) {
                let path = segment.path().to_path_buf();
                drop(segment);
                WalWriter::delete_segment_file(&path)?;
            } else {
                uncovered.push(segment);
            }
        }

        Ok(Self {
            segments: uncovered,
        })
    }

    /// Read all records from all segments.
    ///
    /// Every caller lives in this module's own test suite: production recovery
    /// reads through the accounted replay visitor, which never materializes a
    /// whole WAL. The `cfg(test)` gate keeps the unbounded collector out of any
    /// build a server or SDK can link.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when segment framing, CRC, ordering, identity,
    /// payload decoding, or torn-tail recovery validation fails.
    #[cfg(test)]
    pub fn read_all_records(&self) -> Result<Vec<WalRecord>, ScribeError> {
        let mut all_records = Vec::new();
        self.for_each_stream_record(|_stream, _shard_id, _path, record| {
            all_records.push(record);
            Ok(())
        })?;
        Ok(all_records)
    }

    /// Visit records together with the self-described stream and shard that
    /// owns them.
    ///
    /// Recovery uses this form so records from an earlier writer epoch retain
    /// their original publication and manifest identity, and the exact
    /// `shard_id` from the segment header is threaded through to the visitor
    /// so that replayed appends can be dispatched back to their recorded lane
    /// without recomputing the routing key.
    ///
    /// # Errors
    /// Returns [`ScribeError`] when a segment cannot be read or its records
    /// fail WAL validation.
    #[cfg(test)]
    pub(crate) fn for_each_stream_record<F>(&self, visit: F) -> Result<(), ScribeError>
    where
        F: FnMut(StreamIdentity, u8, PathBuf, WalRecord) -> Result<(), ScribeError>,
    {
        let mut visit = visit;
        self.for_each_stream_record_accounted(None, None, None, |stream, shard, accounted| {
            let (path, record, memory) = accounted.into_parts();
            drop(memory);
            visit(stream, shard, path, record).map(|()| false)
        })
    }

    /// Visits records while reserving each declared payload before allocation.
    ///
    /// The reservation is derived only from a validated fixed header and stays
    /// live until the visitor returns. Replay therefore holds at most one
    /// separately accounted encoded record while it constructs the current
    /// decoded batch. When `pin_writer` is present, the visitor returns `true`
    /// only after the current record's complete group is durably settled; EOF
    /// may unlink the pinned segment only when its final callback returned true.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for admission refusal, invalid WAL framing,
    /// filesystem failures, non-monotonic ordering, or visitor failure.
    pub(crate) fn for_each_stream_record_accounted<F>(
        &self,
        governor: Option<&ScribeResources>,
        pin_writer: Option<&WalWriter>,
        fences: Option<FenceLookup<'_>>,
        mut visit: F,
    ) -> Result<(), ScribeError>
    where
        F: FnMut(StreamIdentity, u8, AccountedWalRecord) -> Result<bool, ScribeError>,
    {
        let mut streams: WalStreams = BTreeMap::new();
        for segment in &self.segments {
            let header = segment.header();
            streams
                .entry((header.node_id, header.writer_epoch))
                .or_default()
                .entry(header.shard_id)
                .or_default()
                .push(Arc::clone(segment));
        }
        for ((node_id, writer_epoch), shards) in streams {
            let stream = StreamIdentity::new(
                crate::stream_identity::NodeId::new(uuid::Uuid::from_bytes(node_id)),
                crate::stream_identity::WriterEpoch::new(writer_epoch),
            );
            let mut cursors = shards
                .into_iter()
                .map(|(shard_id, segments)| {
                    let pin_wal = pin_writer
                        .as_ref()
                        .map(|writer| writer.handle_for_shard(usize::from(shard_id)))
                        .transpose()?;
                    Ok((shard_id, ShardRecordCursor::new(segments, pin_wal)))
                })
                .collect::<Result<Vec<_>, ScribeError>>()?;
            let mut previous_lsn = None;
            loop {
                let mut selected: Option<(usize, WalLsn)> = None;
                for (index, (_shard_id, cursor)) in cursors.iter_mut().enumerate() {
                    let Some(lsn) = cursor.peek_lsn(fences)? else {
                        continue;
                    };
                    if selected.is_none_or(|(_, selected_lsn)| lsn < selected_lsn) {
                        selected = Some((index, lsn));
                    }
                }
                let Some((index, _)) = selected else {
                    break;
                };
                let (shard_id, cursor) = &mut cursors[index];
                let Some((path, record, payload_memory)) = cursor.take_record(governor, fences)?
                else {
                    continue;
                };
                if previous_lsn.is_some_and(|previous| record.lsn <= previous) {
                    return Err(ScribeError::Internal {
                        detail: "WAL v8 contains non-monotonic stream-wide committed LSNs"
                            .to_owned(),
                    });
                }
                previous_lsn = Some(record.lsn);
                cursor.segment_retirement_safe = visit(
                    stream,
                    *shard_id,
                    AccountedWalRecord {
                        path,
                        record,
                        payload_memory,
                    },
                )?;
            }
        }
        Ok(())
    }
}

pub(super) fn collect_segment_paths(
    dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), ScribeError> {
    for entry in std::fs::read_dir(dir).map_err(|error| ScribeError::Internal {
        detail: format!("failed to read WAL directory: {error}"),
    })? {
        let entry = entry.map_err(|error| ScribeError::Internal {
            detail: format!("failed to read WAL directory entry: {error}"),
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_segment_paths(&path, paths)?;
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("wal") {
            paths.push(path);
        }
    }
    Ok(())
}

/// Deletes every retired segment file kept for reuse under `dir`.
///
/// A `.free` file is never replayed, so a writer that did not create it
/// removes it rather than reuse a file it cannot account for.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when a directory cannot be read or a
/// file cannot be removed.
pub(super) fn remove_free_segments(dir: &Path) -> Result<(), ScribeError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ScribeError::Internal {
                detail: format!("failed to read WAL directory: {error}"),
            });
        }
    };
    for entry in entries {
        let path = entry
            .map_err(|error| ScribeError::Internal {
                detail: format!("failed to read WAL directory entry: {error}"),
            })?
            .path();
        if path.is_dir() {
            remove_free_segments(&path)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "free")
        {
            std::fs::remove_file(&path).map_err(|error| ScribeError::Internal {
                detail: format!("failed to remove free WAL segment: {error}"),
            })?;
        }
    }
    Ok(())
}

/// Collects eligible WAL paths within structural V1 recovery limits.
///
/// # Errors
///
/// Returns [`ScribeError`] for filesystem failures or when file count, path,
/// or path bounds are exceeded.
pub(super) fn collect_bounded_segment_paths(
    dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), ScribeError> {
    for entry in std::fs::read_dir(dir).map_err(|error| ScribeError::Internal {
        detail: format!("failed to read eligible WAL directory: {error}"),
    })? {
        let entry = entry.map_err(|error| ScribeError::Internal {
            detail: format!("failed to read eligible WAL directory entry: {error}"),
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_bounded_segment_paths(&path, paths)?;
            continue;
        }
        if path.extension().and_then(|extension| extension.to_str()) != Some("wal") {
            continue;
        }
        if path.as_os_str().as_encoded_bytes().len() > WAL_RECOVERY_PATH_LIMIT {
            return Err(ScribeError::Internal {
                detail: "eligible WAL path exceeds recovery limit".to_owned(),
            });
        }
        if paths.len() == WAL_RECOVERY_FILE_LIMIT {
            return Err(ScribeError::IngestBusy {
                table: "WAL recovery file inventory".to_owned(),
            });
        }
        paths.push(path);
    }
    Ok(())
}

/// Scribe-local metadata derived from one WAL slice record and its Arrow data.
///
/// This struct carries seal-key context and LSN range; it does NOT live inside
/// the `AuditEvent` (which is the canonical CONTRACTS §11 shape).
#[derive(Debug, Clone)]
pub struct ScribeAppendMeta {
    /// Opaque batch ID for dedup.
    pub batch_id: [u8; 16],
    /// Stable Arrow schema identity for logical retry comparison.
    pub schema_fingerprint: [u8; 32],
    /// XXH3-128 digest of canonical Arrow data, excluding managed correlation columns.
    pub data_digest: ContentDigest,
    /// Canonical Arrow data length, excluding managed correlation columns.
    pub data_len: u32,
    /// XXH3-128 digest of the exact WAL-v8 slice payload.
    pub payload_digest: ContentDigest,
    /// Exact WAL-v8 slice payload length.
    pub payload_len: u32,
    /// Zero-based ordinal in the committed batch slice set.
    pub slice_index: u32,
    /// Complete committed batch slice count.
    pub slice_count: u32,
    /// Number of rows accepted in this append.
    pub rows_accepted: usize,
    /// Minimum LSN for this append's WAL records.
    pub wal_lsn_min: WalLsn,
    /// Maximum LSN for this append's WAL records.
    pub wal_lsn_max: WalLsn,
    /// Canonical seal-key path components for this append.
    pub seal_key: String,
}

/// Exact retry identity retained with one active or immutable append slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScribeAppendPayloadIdentity {
    /// Stable caller batch identity.
    pub(crate) batch_id: [u8; 16],
    /// Stable Arrow schema identity.
    pub(crate) schema_fingerprint: [u8; 32],
    /// XXH3-128 digest of canonical Arrow data.
    pub(crate) data_digest: ContentDigest,
    /// Canonical Arrow data length.
    pub(crate) data_len: u32,
    /// Zero-based ordinal in the committed batch slice set.
    pub(crate) slice_index: u32,
    /// Complete committed batch slice count.
    pub(crate) slice_count: u32,
}

/// Compute CRC32C hash of the given bytes.
pub(super) fn crc32c_hash(data: &[u8]) -> u32 {
    crc32c::crc32c(data)
}

/// Resets this thread's test-only count of replay payload allocations.
#[cfg(test)]
pub(crate) fn reset_replay_payload_allocations_for_test() {
    WAL_REPLAY_PAYLOAD_ALLOCATIONS.with(|count| count.set(0));
}

/// Returns this thread's test-only count of replay payload allocations.
#[cfg(test)]
pub(crate) fn replay_payload_allocations_for_test() -> u64 {
    WAL_REPLAY_PAYLOAD_ALLOCATIONS.with(std::cell::Cell::get)
}

/// Sums the `.wal` segment bytes under `root`, recursing into shard directories.
///
/// Tests compare this physical measurement before and after a refused or
/// rolled-back append to prove it left no bytes.
#[cfg(test)]
pub(crate) fn wal_file_bytes_for_test(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            match entry.metadata() {
                Ok(metadata) if metadata.is_dir() => wal_file_bytes_for_test(&path),
                Ok(metadata) if path.extension().is_some_and(|extension| extension == "wal") => {
                    metadata.len()
                }
                _ => 0,
            }
        })
        .sum()
}
