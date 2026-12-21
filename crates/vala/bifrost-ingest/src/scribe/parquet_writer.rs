//! Parquet writer for frozen memtable snapshots.
//!
//! `encode_batch` encodes a `FrozenMemtable` snapshot to Parquet. Every file
//! is sorted by the table's registered physical layout, records the
//! authenticated tenant in its footer rather than in any column, and takes its
//! partition day from the seal-key (never from row min/max).

use object_store::ObjectStoreExt as _;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::Array;
use arrow::compute::SortColumn;
use arrow::compute::SortOptions;
use arrow::compute::concat;
use arrow::compute::interleave_record_batch;
use arrow::compute::lexsort_to_indices;
use arrow::datatypes::Schema;
use arrow::record_batch::RecordBatch;
use iceberg::writer::file_writer::variant_shredding::VariantLayout;
use sha2::{Digest, Sha256};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::ids::TableVersion;

use crate::catalog::TenantTableBinding;
use crate::catalog::layout::PhysicalLayout;
use crate::catalog::layout::TimePrecision;
use crate::catalog::physical_partition::PhysicalPartition;
use crate::contracts::ScribeError;
use crate::parquet::variant_residual::VariantWriter;
use crate::scribe::hot_stage::StagedMemberFacts;
use crate::scribe::memtable::FrozenMemtable;
use crate::scribe::wal::ScribeAppendMeta;
use crate::vortex::{BifrostVortexWriter, VORTEX_EXTENSION, VortexWriterOptions};

/// Target rows for one whole-batch file candidate.
const FILE_CANDIDATE_TARGET_ROWS: usize = 100 * 1024;

/// One serial, seal-key-local candidate expressed as a stored-batch range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileCandidate {
    /// First stored batch included in the candidate.
    start: usize,
    /// Exclusive stored-batch end.
    end: usize,
    /// Exact rows in the complete stored batches.
    rows: usize,
}

/// Closes candidates before an exceeding whole batch without splitting it.
pub(crate) fn file_candidates(batches: &[RecordBatch]) -> Vec<FileCandidate> {
    let mut candidates = Vec::new();
    let mut start = 0;
    let mut rows = 0_usize;
    for (index, batch) in batches.iter().enumerate() {
        if rows != 0 && rows.saturating_add(batch.num_rows()) > FILE_CANDIDATE_TARGET_ROWS {
            candidates.push(FileCandidate {
                start,
                end: index,
                rows,
            });
            start = index;
            rows = 0;
        }
        rows = rows.saturating_add(batch.num_rows());
    }
    if start < batches.len() {
        candidates.push(FileCandidate {
            start,
            end: batches.len(),
            rows,
        });
    }
    candidates
}

/// Result of encoding a frozen memtable to Parquet.
#[derive(Debug)]
pub struct ParquetEncoded {
    /// Nonempty ordered scratch-backed artifacts ready for chunked upload.
    pub artifacts: BoundedParquetArtifactSet,
    /// Row group statistics.
    pub row_group_stats: Vec<RowGroupStats>,
    /// Partition day (from seal-key, not row min/max).
    pub partition: crate::catalog::PhysicalPartition,
    /// `ScribeAppendMeta` list threaded forward for 's `file_list` INSERT.
    pub append_metas: Vec<ScribeAppendMeta>,
}

/// Move-owned nonempty, contiguous artifact set.
#[derive(Debug)]
pub struct BoundedParquetArtifactSet {
    /// Contiguous Scribe Parquet artifacts in publication order.
    artifacts: Vec<BoundedParquetArtifact>,
}

impl BoundedParquetArtifactSet {
    /// Creates an encoded set from the artifacts one writer sealed.
    ///
    /// # Errors
    /// Returns an internal error when the encoder produced no artifacts or
    /// noncontiguous ordinals.
    pub(crate) fn encoded(artifacts: Vec<BoundedParquetArtifact>) -> Result<Self, ScribeError> {
        let first_ordinal = artifacts.first().map_or(0, |artifact| artifact.ordinal);
        if artifacts.is_empty()
            || artifacts.iter().enumerate().any(|(offset, artifact)| {
                usize::from(artifact.ordinal) != usize::from(first_ordinal) + offset
            })
        {
            return Err(ScribeError::Internal {
                detail: "Scribe Parquet artifact set must be nonempty and contiguous".to_owned(),
            });
        }
        Ok(Self { artifacts })
    }

    /// Returns the ordered sealed artifacts.
    #[must_use]
    pub fn as_slice(&self) -> &[BoundedParquetArtifact] {
        &self.artifacts
    }
}

impl std::ops::Deref for BoundedParquetArtifactSet {
    type Target = [BoundedParquetArtifact];

    /// Exposes ordered read-only artifact facts to upload and publication code.
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<'a> IntoIterator for &'a BoundedParquetArtifactSet {
    type Item = &'a BoundedParquetArtifact;
    type IntoIter = std::slice::Iter<'a, BoundedParquetArtifact>;

    /// Iterates sealed artifacts in their durable ordinal order.
    fn into_iter(self) -> Self::IntoIter {
        self.artifacts.iter()
    }
}

/// One sealed Scribe Parquet object: a local staged run, or a final hot
/// object already streamed to object storage.
#[derive(Debug, Clone)]
pub struct BoundedParquetArtifact {
    /// Contiguous zero-based position within the generation.
    pub ordinal: u16,
    /// Local file holding a staged run; `None` for a streamed final object,
    /// whose only copy is the remote one at `object_identity`.
    pub local_path: Option<PathBuf>,
    /// Deterministic committed object identity stamped into the footer.
    pub object_identity: String,
    /// Exact sealed file size.
    pub file_size: u64,
    /// Lowercase SHA-256 checksum over the sealed bytes.
    pub checksum: String,
    /// Rows represented by this physical artifact.
    pub row_count: usize,
    /// Footer-derived row-group statistics.
    pub row_group_stats: Vec<RowGroupStats>,
    /// Iceberg-ready metrics derived once from this artifact's closed footer.
    ///
    /// Publication turns this into the object's
    /// [`ScribePublishedHotFileV1`](crate::vortex::promotion::ScribePublishedHotFileV1)
    /// by adding the facts only the fenced transaction knows. Deriving it here,
    /// from the footer the writer just closed and re-read, is what makes the
    /// persisted record the writer's own evidence rather than a later
    /// reconstruction.
    pub data_file_metrics: crate::vortex::promotion::ScribeDataFileV1,
    /// Lowercase hex Wyrd schema fingerprint the footer was sealed with.
    pub schema_fingerprint: String,
}

/// Statistics for a single row group.
#[derive(Debug, Clone)]
pub struct RowGroupStats {
    /// Number of rows in this row group.
    pub row_count: usize,
    /// Time-column minimum, floored to epoch microseconds.
    pub min_event_time: Option<i64>,
    /// Time-column maximum, ceiled to epoch microseconds.
    pub max_event_time: Option<i64>,
}

/// Encode a frozen memtable snapshot to ordered scratch-backed Parquet artifacts.
///
/// Returns encoded bytes, row-group stats, `partition` (from seal-key), and the paired
/// `ScribeAppendMeta` list unmodified (threaded forward for 's seal
/// transaction).
///
/// `plan` names the artifacts' directory, identity, recipe, seal tenant, and
/// footer facts; its tenant must match both the binding and the frozen seal
/// key.
///
/// # Errors
/// Returns [`ScribeError::Internal`] when the binding, sort keys, or Parquet
/// encoding is invalid.
pub(crate) fn encode_batch(
    frozen: &FrozenMemtable,
    binding: &TenantTableBinding,
    plan: ArtifactPlan<'_>,
    memory: crate::resources::ScribeResources,
) -> Result<ParquetEncoded, ScribeError> {
    ParquetBatchEncoder {
        frozen,
        binding,
        plan,
        memory,
    }
    .encode()
}

/// Encodes a direct claim's frozen generation as one globally sorted final object.
///
/// The generation is ordered once over all of its rows, reading only the
/// sort-key columns, and its payload is gathered in that order in bounded
/// chunks of one encoder candidate's rows, each written into the same final
/// object in `variant_layout`, the claim's sampled layout. `plan` must name
/// [`ArtifactPlan::SINGLE_OBJECT`]: a freeze overshoots its target by at most
/// one request, so the object stays near the target, and there is no local
/// run or merge.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the binding, sort keys, gather,
/// Variant conversion, or Parquet encoding is invalid, and
/// [`ScribeError::IngestBusy`] when the shared root cannot hold the order and
/// one chunk.
pub(crate) fn encode_single_object(
    frozen: &FrozenMemtable,
    binding: &TenantTableBinding,
    plan: ArtifactPlan<'_>,
    memory: crate::resources::ScribeResources,
    variant_layout: VariantLayout,
) -> Result<(BoundedParquetArtifactSet, Vec<RowGroupStats>), ScribeError> {
    ParquetBatchEncoder {
        frozen,
        binding,
        plan,
        memory,
    }
    .encode_single_object(variant_layout)
}

/// Everything a rolling artifact writer needs that is not the rows themselves.
///
/// The plan exists so one writer serves both producers of ordered rows: the
/// frozen-generation encoder, whose rows come from Arrow, and claim assembly,
/// whose rows come from a bounded merge over staged runs. Neither owns the
/// rolling rules, so neither can drift from them.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactPlan<'a> {
    /// Where the sealed artifacts are written.
    pub destination: ArtifactDestination<'a>,
    /// Deterministic object identity prefix for artifact ordinals.
    pub object_base: &'a str,
    /// Registered physical write recipe governing Bloom columns.
    pub layout: &'a PhysicalLayout,
    /// First artifact ordinal this operation may assign.
    pub first_ordinal: usize,
    /// Approximate encoded size at which one artifact closes and the next opens.
    pub target_object_bytes: u64,
    /// Authenticated tenant recorded in every sealed artifact's seal.
    pub tenant: DataTenantId,
    /// Table version whose definition accepted the rows, bound in every seal.
    pub table_version: TableVersion,
    /// Exact physical partition of every row, bound in every seal.
    pub partition: &'a PhysicalPartition,
    /// Staged-member facts stamped into every artifact's seal; only a
    /// member's local runs carry them.
    pub member_facts: Option<&'a StagedMemberFacts>,
}

impl ArtifactPlan<'_> {
    /// Object target that never rolls: a direct claim publishes exactly one object.
    pub const SINGLE_OBJECT: u64 = u64::MAX;
}

impl BoundedParquetArtifact {
    /// Returns the local staged-run file.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] for a streamed final object, which
    /// has no local file.
    pub fn local_file(&self) -> Result<&Path, ScribeError> {
        self.local_path
            .as_deref()
            .ok_or_else(|| ScribeError::Internal {
                detail: format!(
                    "Scribe artifact {} was streamed and has no local file",
                    self.object_identity
                ),
            })
    }
}

/// Where a rolling writer seals its artifacts.
#[derive(Debug, Clone, Copy)]
pub enum ArtifactDestination<'a> {
    /// Local files in this directory: a member's staged runs.
    Local(&'a Path),
    /// Final hot objects streamed straight into object storage.
    Remote(&'a RemoteObjects),
}

/// Object storage a final hot object streams into.
///
/// Encoding runs on a persistence CPU lane outside the async runtime, so the
/// sink drives its part uploads on `runtime` and waits for them off the lane.
#[derive(Debug, Clone)]
pub struct RemoteObjects {
    /// Durable store receiving the final objects.
    pub objects: Arc<dyn object_store::ObjectStore>,
    /// Runtime the multipart part uploads run on.
    pub runtime: tokio::runtime::Handle,
}

/// Bytes in one multipart part a streamed final object uploads.
const REMOTE_PART_BYTES: usize = crate::scribe::memory::PARQUET_TRANSFER_BUFFER_BYTES;

/// Parts of one streamed object that may upload while the next one fills.
const REMOTE_PARTS_IN_FLIGHT: usize = 2;

/// Memory charge keeping one [`RemoteObjectSink`]'s part buffers governed.
enum RemoteSinkLease {
    /// Scribe persistence memory lease.
    Scribe {
        /// Held Scribe persistence lease dropped with the sink.
        _lease: crate::resources::ScribeMemoryLease,
    },
    /// Shared `DataFusion` memory-pool reservation (used by bulk ingest).
    Pool {
        /// Held pool reservation dropped with the sink.
        _reservation: datafusion::execution::memory_pool::MemoryReservation,
    },
}

/// Streams one final object into a multipart upload as the encoder writes it.
///
/// Bytes are hashed as they arrive and cut into [`REMOTE_PART_BYTES`] parts;
/// at most [`REMOTE_PARTS_IN_FLIGHT`] upload while the next fills, and the
/// encoder waits, off its CPU lane, only when the store falls behind. The
/// part buffers are charged to governed memory for the sink's life.
/// A sink dropped before [`Self::complete`] aborts its upload, so a failed or
/// cancelled encode leaves no object; the key is unpublished until the
/// fenced commit, so a retry simply writes it again.
pub struct RemoteObjectSink {
    /// The open upload; taken by completion or abort.
    upload: Option<Box<dyn object_store::MultipartUpload>>,
    /// Store the completed object is confirmed against.
    objects: Arc<dyn object_store::ObjectStore>,
    /// Deterministic object key.
    location: object_store::path::Path,
    /// Runtime the part uploads run on.
    runtime: tokio::runtime::Handle,
    /// Part being filled.
    part: Vec<u8>,
    /// Uploading parts, oldest first.
    in_flight: std::collections::VecDeque<tokio::task::JoinHandle<object_store::Result<()>>>,
    /// SHA-256 over every byte written.
    hasher: Sha256,
    /// Bytes written.
    length: u64,
    /// Governed memory charge for the filling part and the parts in flight.
    _buffers: RemoteSinkLease,
}

impl RemoteObjectSink {
    /// Opens a multipart upload for `object_identity`.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the part buffers cannot be
    /// charged and [`ScribeError::Internal`] when the upload cannot start.
    fn open(
        remote: &RemoteObjects,
        object_identity: &str,
        memory: &crate::resources::ScribeResources,
    ) -> Result<Self, ScribeError> {
        let buffers = memory.try_reserve_maintenance(
            crate::resources::scribe_memory::MemoryCategory::Persistence,
            REMOTE_PART_BYTES.saturating_mul(REMOTE_PARTS_IN_FLIGHT + 1),
        )?;
        Self::open_with_lease(
            Arc::clone(&remote.objects),
            remote.runtime.clone(),
            object_identity,
            RemoteSinkLease::Scribe { _lease: buffers },
        )
    }

    /// Opens a multipart upload for `object_identity` charging part buffers to
    /// a shared `DataFusion` [`datafusion::execution::memory_pool::MemoryPool`].
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when `pool` cannot reserve the part
    /// buffers and [`ScribeError::Internal`] when the upload cannot start.
    pub fn open_with_pool(
        objects: Arc<dyn object_store::ObjectStore>,
        runtime: tokio::runtime::Handle,
        object_identity: &str,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Result<Self, ScribeError> {
        let reservation =
            datafusion::execution::memory_pool::MemoryConsumer::new("bifrost-bulk-remote-sink")
                .register(pool);
        let charge = REMOTE_PART_BYTES.saturating_mul(REMOTE_PARTS_IN_FLIGHT + 1);
        reservation
            .try_grow(charge)
            .map_err(|_| ScribeError::IngestBusy {
                table: object_identity.to_owned(),
            })?;
        Self::open_with_lease(
            objects,
            runtime,
            object_identity,
            RemoteSinkLease::Pool {
                _reservation: reservation,
            },
        )
    }

    /// Starts the multipart upload with an already-acquired memory lease.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the upload cannot start.
    fn open_with_lease(
        objects: Arc<dyn object_store::ObjectStore>,
        runtime: tokio::runtime::Handle,
        object_identity: &str,
        lease: RemoteSinkLease,
    ) -> Result<Self, ScribeError> {
        let location = object_store::path::Path::from(object_identity);
        let upload = wyrd_runtime::resources::CpuLanes::off_lane(|| {
            runtime.block_on(objects.put_multipart(&location))
        })
        .map_err(|error| ScribeError::Internal {
            detail: format!("start the upload of Bifrost object {object_identity}: {error}"),
        })?;
        Ok(Self {
            upload: Some(upload),
            objects,
            location,
            runtime,
            part: Vec::with_capacity(REMOTE_PART_BYTES),
            in_flight: std::collections::VecDeque::new(),
            hasher: Sha256::new(),
            length: 0,
            _buffers: lease,
        })
    }

    /// Hands the filled part to the upload, waiting when too many are in flight.
    ///
    /// # Errors
    ///
    /// Returns the first failed part upload.
    fn send_part(&mut self) -> std::io::Result<()> {
        let upload = self
            .upload
            .as_mut()
            .ok_or_else(|| std::io::Error::other("the Scribe object upload already ended"))?;
        let sent = upload.put_part(object_store::PutPayload::from(std::mem::take(
            &mut self.part,
        )));
        self.in_flight.push_back(self.runtime.spawn(sent));
        // The replacement buffer is allocated only once a slot frees, so at
        // most the charged in-flight parts plus one filling part exist.
        while self.in_flight.len() > REMOTE_PARTS_IN_FLIGHT {
            self.wait_oldest()?;
        }
        self.part = Vec::with_capacity(REMOTE_PART_BYTES);
        Ok(())
    }

    /// Waits, off the CPU lane, for the oldest part in flight.
    ///
    /// # Errors
    ///
    /// Returns the part's upload error or its task's join error.
    fn wait_oldest(&mut self) -> std::io::Result<()> {
        let Some(part) = self.in_flight.pop_front() else {
            return Ok(());
        };
        wyrd_runtime::resources::CpuLanes::off_lane(|| self.runtime.block_on(part))
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)
    }

    /// Uploads the last part, completes the object, and confirms its length.
    ///
    /// Returns the lowercase hex SHA-256 and the length of the bytes written.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a part, the completion, or the
    /// length check fails. A failed completion is not retried here: the
    /// claim's attempt fails and its retry writes the unpublished key again.
    pub fn complete(&mut self) -> Result<(String, u64), ScribeError> {
        let location = self.location.to_string();
        let failed = |error: &dyn std::fmt::Display| ScribeError::Internal {
            detail: format!("complete the upload of Scribe object {location}: {error}"),
        };
        if !self.part.is_empty() {
            self.send_part().map_err(|error| failed(&error))?;
        }
        while !self.in_flight.is_empty() {
            self.wait_oldest().map_err(|error| failed(&error))?;
        }
        let mut upload = self
            .upload
            .take()
            .ok_or_else(|| failed(&"the upload already ended"))?;
        let completed = wyrd_runtime::resources::CpuLanes::off_lane(|| {
            self.runtime.block_on(async {
                upload.complete().await?;
                self.objects.head(&self.location).await
            })
        });
        let stored = match completed {
            Ok(stored) => stored,
            Err(error) => {
                // The completion may or may not have landed; either way the
                // key is unpublished and the claim's retry rewrites it.
                self.abort_pending(Some(upload));
                return Err(failed(&error));
            }
        };
        if stored.size != self.length {
            return Err(failed(&format!(
                "stored {} bytes but wrote {}",
                stored.size, self.length
            )));
        }
        Ok((hex::encode(self.hasher.clone().finalize()), self.length))
    }

    /// Aborts any remaining in-flight part tasks and `upload` off the CPU lane,
    /// waiting until they settle so no live upload outlives the sink.
    fn abort_pending(&mut self, upload: Option<Box<dyn object_store::MultipartUpload>>) {
        let in_flight: Vec<_> = self.in_flight.drain(..).collect();
        for part in &in_flight {
            part.abort();
        }
        if in_flight.is_empty() && upload.is_none() {
            return;
        }
        wyrd_runtime::resources::CpuLanes::off_lane(|| {
            self.runtime.block_on(async move {
                for part in in_flight {
                    let _ = part.await;
                }
                if let Some(mut upload) = upload {
                    let _ = upload.abort().await;
                }
            });
        });
    }
}

impl Write for RemoteObjectSink {
    /// Hashes `buf` and appends it to the current part, sending each full one.
    ///
    /// # Errors
    ///
    /// Returns the first failed part upload.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        self.length = self
            .length
            .saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        let mut rest = buf;
        while !rest.is_empty() {
            let take = (REMOTE_PART_BYTES - self.part.len()).min(rest.len());
            self.part.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.part.len() == REMOTE_PART_BYTES {
                self.send_part()?;
            }
        }
        Ok(buf.len())
    }

    /// Parts are sent as they fill; completion sends the last one.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for RemoteObjectSink {
    /// Aborts an upload that never completed, so no partial object remains.
    fn drop(&mut self) {
        let upload = self.upload.take();
        self.abort_pending(upload);
    }
}

/// The byte sink one open artifact's encoder writes into.
enum ArtifactSink {
    /// A local staged run, synced in bounded steps, and its path.
    Local(BufWriter<SyncingFile>, PathBuf),
    /// A final object streamed into object storage.
    Remote(Box<RemoteObjectSink>),
}

impl Write for ArtifactSink {
    /// Writes to the local file or the remote part.
    ///
    /// # Errors
    ///
    /// Returns the underlying write error.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Local(file, _) => file.write(buf),
            Self::Remote(sink) => sink.write(buf),
        }
    }

    /// Flushes the local file's buffer; a remote sink sends parts as they fill.
    ///
    /// # Errors
    ///
    /// Returns the underlying flush error.
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Local(file, _) => file.flush(),
            Self::Remote(sink) => sink.flush(),
        }
    }
}

/// Encodes one claim's already ordered rows into rolling hot objects.
///
/// This is the assembly half of the writer: the rows arrive globally ordered
/// from the claim's bounded merge, so there is nothing to sort and nothing to
/// concatenate. Artifacts roll strictly between completed row groups once the
/// running encoded size reaches the plan's target, and the claim's remainder is
/// a valid smaller final object rather than a defect.
///
/// Unlike a frozen generation, a claim has no candidate boundaries: sealing
/// happens only at the target and at the end, which is what lets several
/// members share one object. Every object stores `variant_layout`, the
/// claim's sampled layout, and is sealed under `logical`, the claim's logical
/// schema: a batch already in the layout's physical schema is written as is,
/// and any other batch is shredded with the layout.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the merge fails, a batch is empty, an
/// artifact cannot be opened, written, sealed, inspected, or checksummed, or
/// the claim produced no rows at all.
pub fn encode_ordered_claim(
    plan: ArtifactPlan<'_>,
    memory: &crate::resources::ScribeResources,
    variant_layout: VariantLayout,
    logical: Arc<Schema>,
    ordered: impl Iterator<Item = Result<RecordBatch, ScribeError>>,
) -> Result<(BoundedParquetArtifactSet, Vec<RowGroupStats>), ScribeError> {
    let mut roller = RollingArtifactWriter::new(
        plan,
        VariantPlan::Final {
            layout: variant_layout,
            logical,
        },
        memory,
    );
    for batch in ordered {
        roller.append_charged_batch(memory, &batch?)?;
    }
    let (artifacts, row_group_stats) = roller.finish()?;
    Ok((
        BoundedParquetArtifactSet::encoded(artifacts)?,
        row_group_stats,
    ))
}

/// Owns one bounded Parquet encoding workflow and the capability it charges.
struct ParquetBatchEncoder<'a> {
    /// Immutable generation being encoded.
    frozen: &'a FrozenMemtable,
    /// Tenant-qualified physical binding validated before materialization.
    binding: &'a TenantTableBinding,
    /// Rolling rules, identity, seal tenant, and footer facts the artifacts
    /// are written under.
    plan: ArtifactPlan<'a>,
    /// Scribe capability charged for each sorted candidate while it is held.
    memory: crate::resources::ScribeResources,
}

impl ParquetBatchEncoder<'_> {
    /// Executes validation, bounded materialization, and exact artifact encoding.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] for an invalid binding, Arrow
    /// materialization failure, or an invalid encoded artifact.
    fn encode(self) -> Result<ParquetEncoded, ScribeError> {
        let mut roller = RollingArtifactWriter::new(
            self.plan,
            VariantPlan::Staged {
                logical: Arc::clone(&self.frozen.schema),
            },
            &self.memory,
        );
        for candidate in file_candidates(&self.frozen.batches) {
            let sorted_batch = self.prepare_sorted_candidate(candidate)?;
            roller.append_charged_batch(&self.memory, &sorted_batch)?;
            roller.seal_open_artifact()?;
        }
        let (artifacts, row_group_stats) = roller.finish()?;
        Ok(ParquetEncoded {
            artifacts: BoundedParquetArtifactSet::encoded(artifacts)?,
            row_group_stats,
            partition: self.frozen.seal_key.partition.clone(),
            append_metas: self.frozen.metas.clone(),
        })
    }

    /// Returns the decoded bytes `candidate`'s gathered output holds.
    ///
    /// The gather writes every column densely, so its size is each stored
    /// column's slice size, which the memtable recorded per batch on append.
    /// Summing those numbers avoids walking every small stored batch's Arrow
    /// buffers on the persistence lane. A batch without a recorded size, as
    /// in a hand-built test generation, falls back to measuring the
    /// allocations the candidate's batches retain.
    fn output_bytes(&self, candidate: FileCandidate) -> usize {
        self.frozen
            .statistics
            .get(candidate.start..candidate.end)
            .and_then(|statistics| {
                statistics
                    .iter()
                    .flat_map(|batch| &batch.column_statistics)
                    .map(|column| column.byte_size.get_value().copied())
                    .try_fold(0_usize, |total, bytes| Some(total.saturating_add(bytes?)))
            })
            .unwrap_or_else(|| {
                crate::scribe::memory::unshared_arrow_bytes(
                    &self.frozen.batches[candidate.start..candidate.end],
                    &[],
                )
            })
    }

    /// Encodes the whole generation as one final object; see [`encode_single_object`].
    ///
    /// # Errors
    ///
    /// Returns any [`Self::sort_order`], [`Self::gather`], Variant
    /// conversion, or writer error.
    fn encode_single_object(
        self,
        variant_layout: VariantLayout,
    ) -> Result<(BoundedParquetArtifactSet, Vec<RowGroupStats>), ScribeError> {
        let rows = self.frozen.batches.iter().map(RecordBatch::num_rows).sum();
        let whole = FileCandidate {
            start: 0,
            end: self.frozen.batches.len(),
            rows,
        };
        let chunk_rows = FILE_CANDIDATE_TARGET_ROWS.min(rows.max(1));
        let chunk_bytes = self.output_bytes(whole).saturating_mul(chunk_rows) / rows.max(1);
        let (_working, positions) = self.sort_order(whole, chunk_bytes)?;
        let logical = Arc::clone(&self.frozen.schema);
        let physical = variant_layout
            .physical_schema(&logical)
            .map_err(|error| variant_error(&error))?;
        let converts = self.frozen.batches.first().is_some_and(|batch| {
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(batch.schema_ref())
                != crate::schema::SchemaFingerprint::from_arrow_schema_exact(&physical)
        });
        let mut roller = RollingArtifactWriter::new(
            self.plan,
            VariantPlan::Final {
                layout: variant_layout,
                logical: Arc::clone(&logical),
            },
            &self.memory,
        );
        for chunk in positions.chunks(chunk_rows) {
            let mut sorted = self.gather(whole, chunk)?;
            if converts {
                sorted = crate::schema::logical_batch(&sorted, &logical).map_err(|detail| {
                    ScribeError::Internal {
                        detail: format!("reconstruct a shredded frozen generation: {detail}"),
                    }
                })?;
            }
            roller.append_charged_batch(&self.memory, &sorted)?;
        }
        let (artifacts, row_group_stats) = roller.finish()?;
        Ok((
            BoundedParquetArtifactSet::encoded(artifacts)?,
            row_group_stats,
        ))
    }

    /// Validates physical identity and gathers the candidate's rows in sort order.
    ///
    /// # Errors
    ///
    /// Returns any [`Self::sort_order`] or [`Self::gather`] error.
    fn prepare_sorted_candidate(
        &self,
        candidate: FileCandidate,
    ) -> Result<RecordBatch, ScribeError> {
        let (_working, positions) = self.sort_order(candidate, self.output_bytes(candidate))?;
        self.gather(candidate, &positions)
    }

    /// Validates physical identity and orders the candidate's rows by the layout's sort keys.
    ///
    /// Only the sort-key columns are concatenated across the candidate's
    /// stored batches; their order maps back to each row's source batch and
    /// position. While the keys, positions, and `output_bytes` of gathered
    /// output are built they hold one persistence lease sized to all three,
    /// returned with the positions, so a candidate that cannot fit is refused
    /// before anything is allocated. Gathered output is charged again,
    /// exactly, while it is written.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when identity, sort-key resolution,
    /// key materialization, or sorting fails, and [`ScribeError::IngestBusy`]
    /// when the shared root cannot hold the working memory.
    fn sort_order(
        &self,
        candidate: FileCandidate,
        output_bytes: usize,
    ) -> Result<(crate::resources::ScribeMemoryLease, Vec<(usize, usize)>), ScribeError> {
        if self.binding.tenant != self.plan.tenant
            || self.binding.tenant != self.frozen.seal_key.tenant
        {
            return Err(ScribeError::Internal {
                detail: format!(
                    "tenant-table binding mismatch before encoding: binding tenant `{}`; seal tenant `{}`; frozen tenant `{}`",
                    self.binding.tenant, self.plan.tenant, self.frozen.seal_key.tenant
                ),
            });
        }
        if self.binding.table_ref != self.frozen.seal_key.table {
            return Err(ScribeError::Internal {
                detail: format!(
                    "tenant-table binding table mismatch before encoding: binding `{}`; seal table `{}`",
                    self.binding.table_ref, self.frozen.seal_key.table
                ),
            });
        }
        let sources = &self.frozen.batches[candidate.start..candidate.end];
        let keys = sort_keys(&self.frozen.schema, self.plan.layout)?;
        let key_bytes = sources
            .iter()
            .flat_map(|batch| {
                keys.iter()
                    .map(|(index, _)| batch.column(*index).get_array_memory_size())
            })
            .sum::<usize>();
        let position_bytes =
            candidate.rows * (std::mem::size_of::<u32>() + std::mem::size_of::<(usize, usize)>());
        let working = self.memory.try_reserve_maintenance(
            crate::resources::scribe_memory::MemoryCategory::Persistence,
            key_bytes
                .saturating_add(position_bytes)
                .saturating_add(output_bytes),
        )?;
        let columns = keys
            .iter()
            .map(|&(index, options)| {
                let parts = sources
                    .iter()
                    .map(|batch| batch.column(index).as_ref())
                    .collect::<Vec<&dyn Array>>();
                Ok(SortColumn {
                    values: concat(&parts)?,
                    options: Some(options),
                })
            })
            .collect::<Result<Vec<_>, arrow::error::ArrowError>>()
            .map_err(gather_error)?;
        let order = lexsort_to_indices(&columns, None).map_err(gather_error)?;
        drop(columns);
        let starts = sources
            .iter()
            .scan(0_usize, |next, batch| {
                let start = *next;
                *next += batch.num_rows();
                Some(start)
            })
            .collect::<Vec<_>>();
        let positions = order
            .values()
            .iter()
            .map(|&row| {
                let row = row as usize;
                let batch = starts.partition_point(|&start| start <= row) - 1;
                (batch, row - starts[batch])
            })
            .collect::<Vec<_>>();
        debug_assert_eq!(positions.len(), candidate.rows);
        Ok((working, positions))
    }

    /// Gathers one slice of a candidate's sort order into a dense batch.
    ///
    /// `positions` index the candidate's stored batches, as
    /// [`Self::sort_order`] returned them.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the gather fails.
    fn gather(
        &self,
        candidate: FileCandidate,
        positions: &[(usize, usize)],
    ) -> Result<RecordBatch, ScribeError> {
        let sources = &self.frozen.batches[candidate.start..candidate.end];
        interleave_record_batch(&sources.iter().collect::<Vec<_>>(), positions)
            .map_err(gather_error)
    }
}

/// Describes an Arrow failure while ordering or gathering a frozen generation.
fn gather_error(error: arrow::error::ArrowError) -> ScribeError {
    ScribeError::Internal {
        detail: format!("failed to gather frozen memtable in sort order: {error}"),
    }
}

/// Bytes a scratch artifact may accumulate unsynced before [`SyncingFile`]
/// forces them to disk.
const ARTIFACT_SYNC_INTERVAL_BYTES: u64 = 8 * 1024 * 1024;

/// A scratch artifact file that syncs its data every
/// [`ARTIFACT_SYNC_INTERVAL_BYTES`] as it is written.
///
/// A generation can stage a ~100 MB artifact. Left to the page cache, that
/// whole file is dirty when the stager's final fsync runs, and the WAL's
/// group-commit `fdatasync` on the same filesystem queues behind the
/// writeback, stalling every write on the shard for hundreds of
/// milliseconds. Syncing in bounded steps keeps the dirty backlog small, so
/// a WAL sync waits behind at most one interval. Encoding runs on the
/// staging rayon pool, so these blocking syncs never hold an async worker,
/// and each sync runs off the shared CPU lane the encoder holds.
struct SyncingFile {
    /// The scratch artifact being written.
    file: std::fs::File,
    /// Bytes written since the last data sync.
    unsynced: u64,
}

impl SyncingFile {
    /// Wraps a freshly created scratch artifact with nothing unsynced.
    const fn new(file: std::fs::File) -> Self {
        Self { file, unsynced: 0 }
    }
}

impl Write for SyncingFile {
    /// Writes to the file and syncs its data once the unsynced backlog
    /// reaches [`ARTIFACT_SYNC_INTERVAL_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns the file's write error, or its `fdatasync` error when the
    /// backlog sync fails; the written bytes then stay counted as unsynced.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(buf)?;
        self.unsynced = self
            .unsynced
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        if self.unsynced >= ARTIFACT_SYNC_INTERVAL_BYTES {
            // The sync waits on the disk, so the encoder's CPU lane is
            // returned for it.
            wyrd_runtime::resources::CpuLanes::off_lane(|| self.file.sync_data())?;
            self.unsynced = 0;
        }
        Ok(written)
    }

    /// Flushes the file; durability stays with the stager's final fsync.
    ///
    /// # Errors
    ///
    /// Returns the file's flush error.
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// One artifact that is open for appended ordered batches.
struct OpenArtifact {
    /// Contiguous generation-global ordinal already assigned to this artifact.
    ordinal: u16,
    /// Deterministic committed object identity stamped into the footer.
    object_identity: String,
    /// Logical Arrow schema every appended row group must carry.
    ///
    /// The footer identity and fingerprint are taken from this schema, so a
    /// shredded object keeps the identity of its logical table schema.
    schema: Arc<Schema>,
    /// Exact fingerprint of the physical schema the encoder was opened on.
    ///
    /// A batch already in this schema is written as is, never shredded again.
    physical: crate::schema::SchemaFingerprint,
    /// Open Vortex encoder owning the local or remote sink.
    writer: BifrostVortexWriter<ArtifactSink>,
    /// Rows appended so far across every batch.
    rows: usize,
}

/// Appends ordered batches to one artifact and rolls at the object target.
///
/// Row groups are shaped by parquet-rs under the shared writer recipe's soft
/// encoded row-group target, so any accepted batch is writable: a row larger
/// than the target lands in a group of its own. Rolling is the only size
/// decision this writer makes, from flushed encoded bytes; it is taken only
/// after a batch has been handed to the encoder, it is approximate, and it
/// never deletes, retries, or refuses rows that were already written.
struct RollingArtifactWriter<'a> {
    /// Scratch, identity, layout, and the object target this writer obeys.
    plan: ArtifactPlan<'a>,
    /// Next generation-global ordinal to assign.
    next_ordinal: usize,
    /// Artifact currently accepting batches, if one is open.
    open: Option<OpenArtifact>,
    /// Sealed artifacts in contiguous publication order.
    artifacts: Vec<BoundedParquetArtifact>,
    /// Footer-derived statistics for every sealed row group in write order.
    row_group_stats: Vec<RowGroupStats>,
    /// Variant layout every artifact is opened with, chosen before the writer opens.
    variants: VariantPlan,
    /// Persistence reservation for the open artifact's buffered chunks.
    buffered: Option<crate::resources::ScribeMemoryLease>,
    /// Capability charged for a streamed object's part buffers.
    memory: crate::resources::ScribeResources,
}

/// The Variant layout a rolling writer opens every artifact with.
///
/// Both kinds preserve native input: a batch that already carries the
/// artifact's physical schema is written as is and is never shredded again.
enum VariantPlan {
    /// A staged run in its frozen generation's own layout.
    ///
    /// Every batch of a generation already carries the one physical schema
    /// the generation pinned when it opened — canonical, or shredded — so the
    /// artifact opens on the first batch's schema and writes each batch
    /// natively. `logical`, the generation's logical schema, names the footer
    /// identity. Staged runs are not measured by the residual-share metric.
    Staged {
        /// Logical schema of the generation being staged.
        logical: Arc<Schema>,
    },
    /// A final object in the claim's freshly sampled layout.
    ///
    /// The claim merge emits batches already in the layout's physical schema,
    /// which are written as is; a logical batch is shredded. `logical` names
    /// the footer identity whatever schema a batch arrives in. Final objects
    /// are measured by the residual-share metric.
    Final {
        /// Variant layout every final object stores.
        layout: VariantLayout,
        /// Logical schema of the claim being assembled.
        logical: Arc<Schema>,
    },
}

impl<'a> RollingArtifactWriter<'a> {
    /// Starts a rolling writer at the plan's first generation-global ordinal.
    ///
    /// Every artifact opens with `variants` as soon as its first batch
    /// arrives; no rows are retained to choose it.
    fn new(
        plan: ArtifactPlan<'a>,
        variants: VariantPlan,
        memory: &crate::resources::ScribeResources,
    ) -> Self {
        Self {
            plan,
            next_ordinal: plan.first_ordinal,
            open: None,
            artifacts: Vec::new(),
            row_group_stats: Vec::new(),
            variants,
            buffered: None,
            memory: memory.clone(),
        }
    }

    /// Charges one materialized batch's retained bytes while it is held.
    ///
    /// The batch is a Wyrd-owned copy (sorted candidate or merge output), so it
    /// holds a Scribe lease for exactly its distinct allocations while the
    /// encoder writes it. The open artifact's buffered chunks are charged
    /// too: before the write its reservation grows by the batch's bytes —
    /// the encoder's copy, or the shredded copy it encodes — and afterwards it
    /// settles to the encoder's reported buffer, reaching zero once the
    /// artifact seals.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the shared root cannot hold the
    /// batch, which fails this stage attempt for retry, or any
    /// [`Self::append_ordered_batch`] error.
    fn append_charged_batch(
        &mut self,
        memory: &crate::resources::ScribeResources,
        batch: &RecordBatch,
    ) -> Result<(), ScribeError> {
        let bytes = crate::scribe::memory::retained_arrow_bytes(batch);
        let _held = memory.try_reserve_maintenance(
            crate::resources::scribe_memory::MemoryCategory::Persistence,
            bytes,
        )?;
        let buffered = self.buffered_bytes();
        let lease = match self.buffered.as_mut() {
            Some(lease) => lease,
            None => self.buffered.insert(memory.try_reserve_maintenance(
                crate::resources::scribe_memory::MemoryCategory::Persistence,
                0,
            )?),
        };
        lease.resize_maintenance(buffered.saturating_add(bytes))?;
        self.append_ordered_batch(batch)?;
        let buffered = self.buffered_bytes();
        if let Some(lease) = self.buffered.as_mut() {
            lease.resize_maintenance(buffered)?;
        }
        Ok(())
    }

    /// Bytes the open artifact's encoder holds; zero when none is open.
    fn buffered_bytes(&self) -> usize {
        self.open.as_ref().map_or(0, |open| {
            usize::try_from(open.writer.memory_size()).unwrap_or(usize::MAX)
        })
    }

    /// Writes one already ordered batch and rolls if the object target is met.
    ///
    /// The encoder buffers rows toward its row-group target and flushes
    /// completed groups itself, so small inputs from many staged runs share
    /// groups rather than each becoming one. Once the artifact's flushed bytes
    /// plus the encoder's estimate for its buffered group reach the plan's
    /// soft object target it is sealed; the next batch opens another. The
    /// estimate is a pure function of the rows written, so a retry of the same
    /// input rolls at the same batches.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the batch is empty, the artifact
    /// cannot be opened, the batch cannot be written, or sealing a due
    /// artifact fails.
    fn append_ordered_batch(&mut self, ordered_batch: &RecordBatch) -> Result<(), ScribeError> {
        if self.open.is_none() {
            self.open = Some(self.open_artifact(ordered_batch)?);
        }
        self.write_open(ordered_batch)?;
        self.roll_if_due()
    }

    /// Hands one batch to the encoder in the open artifact's physical schema.
    ///
    /// A batch already in that schema — native input from a shredded
    /// generation — is written as is; any other batch of a final object is
    /// shredded with the claim's layout, and any other staged batch is refused.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the batch is empty, no artifact is
    /// open, or the batch cannot be shredded or written.
    fn write_open(&mut self, ordered_batch: &RecordBatch) -> Result<(), ScribeError> {
        if ordered_batch.num_rows() == 0 {
            return Err(ScribeError::Internal {
                detail: "Scribe Parquet writer cannot publish an empty batch".to_owned(),
            });
        }
        let Some(open) = self.open.as_mut() else {
            return Err(ScribeError::Internal {
                detail: "Scribe Parquet rolling writer lost its open artifact".to_owned(),
            });
        };
        let shredded;
        let batch = if crate::schema::SchemaFingerprint::from_arrow_schema_exact(
            ordered_batch.schema_ref(),
        ) == open.physical
        {
            ordered_batch
        } else {
            let VariantPlan::Final { layout, .. } = &self.variants else {
                return Err(ScribeError::Internal {
                    detail: "a staged generation's batches changed physical layout".to_owned(),
                });
            };
            shredded = layout
                .shred(ordered_batch)
                .map_err(|error| variant_error(&error))?;
            &shredded
        };
        open.writer.write(batch).map_err(vortex_error)?;
        open.rows = open.rows.saturating_add(ordered_batch.num_rows());
        Ok(())
    }

    /// Seals the open artifact once its estimated size reaches the target.
    ///
    /// # Errors
    ///
    /// Returns any [`Self::seal_open_artifact`] error.
    fn roll_if_due(&mut self) -> Result<(), ScribeError> {
        let Some(open) = self.open.as_ref() else {
            return Ok(());
        };
        if open.writer.estimated_size() >= self.plan.target_object_bytes {
            self.seal_open_artifact()?;
        }
        Ok(())
    }

    /// Opens the next artifact for the batch that is about to be written.
    ///
    /// The artifact keeps the logical schema its plan names, never the
    /// batch's. A staged run's encoder opens on the batch's own physical
    /// schema; a final object's on its layout's physical schema.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the ordinal exceeds `u16`, the
    /// scratch file cannot be created, the layout cannot shred the schema, or
    /// the Parquet encoder cannot be built.
    fn open_artifact(&mut self, group: &RecordBatch) -> Result<OpenArtifact, ScribeError> {
        let ordinal = u16::try_from(self.next_ordinal).map_err(|_| ScribeError::Internal {
            detail: "Scribe Parquet artifact ordinal exceeds u16".to_owned(),
        })?;
        self.next_ordinal = self.next_ordinal.saturating_add(1);
        let object_identity = format!("{}-{ordinal:05}.{VORTEX_EXTENSION}", self.plan.object_base);
        let sink = match self.plan.destination {
            ArtifactDestination::Local(directory) => {
                let path = directory.join(format!("artifact-{ordinal:05}.{VORTEX_EXTENSION}"));
                let file = std::fs::File::create(&path).map_err(|error| ScribeError::Internal {
                    detail: format!("create Scribe Parquet scratch artifact: {error}"),
                })?;
                ArtifactSink::Local(BufWriter::new(SyncingFile::new(file)), path)
            }
            ArtifactDestination::Remote(remote) => ArtifactSink::Remote(Box::new(
                RemoteObjectSink::open(remote, &object_identity, &self.memory)?,
            )),
        };
        let (schema, physical) = match &self.variants {
            VariantPlan::Staged { logical } => (Arc::clone(logical), group.schema()),
            VariantPlan::Final { layout, logical } => {
                let physical = layout
                    .physical_schema(logical)
                    .map_err(|error| variant_error(&error))?;
                (Arc::clone(logical), physical)
            }
        };
        let physical_fingerprint =
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(&physical);
        let sort_keys: Vec<String> = self
            .plan
            .layout
            .sort_keys()
            .iter()
            .map(|key| key.column.clone())
            .collect();
        let writer = BifrostVortexWriter::try_new_with_options(
            sink,
            &physical,
            &object_identity,
            VortexWriterOptions {
                time_column: Some(self.plan.layout.time_column()),
                sort_keys: &sort_keys,
                bloom_columns: self.plan.layout.bloom_columns(),
                ..Default::default()
            },
        )
        .map_err(vortex_error)?;
        Ok(OpenArtifact {
            ordinal,
            object_identity,
            schema,
            physical: physical_fingerprint,
            writer,
            rows: 0,
        })
    }

    /// Seals the open artifact, binding its seal to the tenant, the object
    /// identity and schema and, for a staged run, its member facts.
    ///
    /// A local run is re-opened and its seal read back; a streamed object's
    /// seal and footer are the ones the encoder wrote. Either seal must bind
    /// the object identity and schema the artifact was opened for.
    ///
    /// Sealing with nothing open is the ordinary boundary case — a candidate
    /// whose last batch already reached the target — and is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the artifact cannot be sealed or
    /// measured, the sealed file is empty, its seal does not verify, or its
    /// footer has no Iceberg projection.
    fn seal_open_artifact(&mut self) -> Result<(), ScribeError> {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        let OpenArtifact {
            ordinal,
            object_identity,
            schema,
            writer,
            rows,
            ..
        } = open;
        let staged_member = self
            .plan
            .member_facts
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| ScribeError::Internal {
                detail: format!("encode the staged member facts: {error}"),
            })?;
        let (summary, written, sink) = writer
            .finish(self.plan.tenant, staged_member)
            .map_err(vortex_error)?;
        let (local_path, footer, seal, checksum, file_size) = match sink {
            ArtifactSink::Local(mut file, path) => {
                file.flush().map_err(|error| ScribeError::Internal {
                    detail: format!("flush Scribe Vortex scratch artifact: {error}"),
                })?;
                drop(file);
                let file_size = std::fs::metadata(&path)
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("stat Scribe Vortex scratch artifact: {error}"),
                    })?
                    .len();
                let sealed = crate::vortex::SealedRun::open(&path, self.plan.tenant)
                    .map_err(vortex_error)?;
                let checksum = checksum_file(&path)?;
                (
                    Some(path),
                    sealed.footer().clone(),
                    sealed.seal().clone(),
                    checksum,
                    file_size,
                )
            }
            ArtifactSink::Remote(mut sink) => {
                let (checksum, file_size) = sink.complete()?;
                (None, summary.footer().clone(), written, checksum, file_size)
            }
        };
        if file_size == 0 {
            return Err(ScribeError::Internal {
                detail: "Scribe Vortex sealed artifact is empty".to_owned(),
            });
        }
        seal.verify(&object_identity, schema.as_ref())
            .map_err(seal_refusal)?;
        let evidence = inspect_sealed_artifact(
            &footer,
            schema.as_ref(),
            &object_identity,
            self.plan.layout.time_column(),
            rows,
            file_size,
        )?;
        let SealedArtifactEvidence {
            row_group_stats,
            data_file_metrics,
            schema_fingerprint,
            variant_residual_share,
        } = evidence;
        if matches!(self.variants, VariantPlan::Final { .. }) {
            VariantWriter::Scribe.record(variant_residual_share);
        }
        self.row_group_stats.extend(row_group_stats.iter().cloned());
        self.artifacts.push(BoundedParquetArtifact {
            ordinal,
            local_path,
            object_identity,
            file_size,
            checksum,
            row_count: rows,
            row_group_stats,
            data_file_metrics,
            schema_fingerprint,
        });
        Ok(())
    }

    /// Seals any residue and returns the ordered artifacts.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the residual artifact cannot be
    /// sealed or validated.
    fn finish(mut self) -> Result<(Vec<BoundedParquetArtifact>, Vec<RowGroupStats>), ScribeError> {
        self.seal_open_artifact()?;
        Ok((self.artifacts, self.row_group_stats))
    }
}

/// Maps an Iceberg Variant shredding failure to a Scribe internal error.
fn variant_error(error: &iceberg::Error) -> ScribeError {
    ScribeError::Internal {
        detail: format!("Scribe Variant shredding: {error}"),
    }
}

/// Resolves the table's registered physical sort order against `schema`.
///
/// The canonical order is the table's declared keys in declaration order, each
/// with its declared direction and null placement, so the rows Scribe writes
/// match the sort order stamped on the destination Iceberg table. Each key is
/// returned as its column index and Arrow sort options.
///
/// # Errors
/// Returns [`ScribeError::Internal`] when a sort column named by the resolved
/// layout is absent from `schema`.
fn sort_keys(
    schema: &Schema,
    layout: &PhysicalLayout,
) -> Result<Vec<(usize, SortOptions)>, ScribeError> {
    layout
        .sort_keys()
        .iter()
        .map(|key| {
            let index = schema
                .index_of(key.column())
                .map_err(|_| ScribeError::Internal {
                    detail: format!("sort column {} not found in sealed schema", key.column()),
                })?;
            Ok((
                index,
                SortOptions {
                    descending: key.is_descending(),
                    nulls_first: key.nulls_first(),
                },
            ))
        })
        .collect()
}

/// What one sealed artifact's footer proved about it.
///
/// The live-tail statistics and the promotion metrics are taken from the one
/// footer rather than from two passes that could disagree.
struct SealedArtifactEvidence {
    /// The object's time-column statistics; a Vortex object is one group.
    row_group_stats: Vec<RowGroupStats>,
    /// Iceberg-ready metrics for the whole object.
    data_file_metrics: crate::vortex::promotion::ScribeDataFileV1,
    /// Lowercase hex Wyrd schema fingerprint the seal carries.
    schema_fingerprint: String,
    /// Share of the object's Variant bytes left in residual `value` leaves.
    variant_residual_share: Option<f64>,
}

/// Returns everything one sealed artifact's footer proves.
///
/// The footer must record the time column's exact interval unless every
/// time value is null; the interval is widened to epoch microseconds through
/// the column's precision, so a nanosecond column yields the same
/// conservative interval every other reader derives.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the schema has no time column or
/// the footer has no Iceberg projection.
fn inspect_sealed_artifact(
    footer: &vortex::file::Footer,
    expected_schema: &Schema,
    expected_object_identity: &str,
    time_column: &str,
    row_count: usize,
    file_size: u64,
) -> Result<SealedArtifactEvidence, ScribeError> {
    let precision = expected_schema
        .field_with_name(time_column)
        .ok()
        .and_then(|field| TimePrecision::of(field.data_type()))
        .ok_or_else(|| ScribeError::Internal {
            detail: format!("artifact schema has no time column {time_column}"),
        })?;
    let interval = crate::vortex::evidence::time_interval(footer, time_column);
    let data_file = crate::vortex::evidence::iceberg_data_file(
        expected_schema,
        footer,
        expected_object_identity,
        file_size,
    )
    .map_err(vortex_error)?;
    Ok(SealedArtifactEvidence {
        row_group_stats: vec![RowGroupStats {
            row_count,
            min_event_time: interval.map(|(min, _)| precision.floor_micros(min)),
            max_event_time: interval.map(|(_, max)| precision.ceil_micros(max)),
        }],
        data_file_metrics: crate::vortex::promotion::ScribeDataFileV1::from_data_file(&data_file)?,
        schema_fingerprint: hex::encode(
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(expected_schema).0,
        ),
        variant_residual_share: crate::vortex::evidence::variant_residual_share(footer),
    })
}

/// Maps a refused Bifrost Vortex seal to a Scribe internal error.
fn seal_refusal(refusal: crate::vortex::SealRefusal) -> ScribeError {
    ScribeError::Internal {
        detail: format!("sealed Scribe Vortex artifact: {refusal}"),
    }
}

/// Maps a Bifrost Vortex format failure to a Scribe internal error.
fn vortex_error(error: crate::vortex::VortexFormatError) -> ScribeError {
    ScribeError::Internal {
        detail: format!("Scribe Vortex artifact: {error}"),
    }
}

/// Computes the required object checksum without retaining the file in memory.
///
/// # Errors
/// Returns an internal persistence error when the sealed artifact cannot be read.
fn checksum_file(path: &Path) -> Result<String, ScribeError> {
    let file = std::fs::File::open(path).map_err(|error| ScribeError::Internal {
        detail: format!("open Scribe Parquet artifact for checksum: {error}"),
    })?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut BufReader::new(file), &mut hasher).map_err(|error| {
        ScribeError::Internal {
            detail: format!("read Scribe Parquet artifact for checksum: {error}"),
        }
    })?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests;
