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
    /// [`ScribePublishedHotFileV1`](crate::scribe::promotion::ScribePublishedHotFileV1)
    /// by adding the facts only the fenced transaction knows. Deriving it here,
    /// from the footer the writer just closed and re-read, is what makes the
    /// persisted record the writer's own evidence rather than a later
    /// reconstruction.
    pub data_file_metrics: crate::scribe::promotion::ScribeDataFileV1,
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

/// Streams one final object into a multipart upload as the encoder writes it.
///
/// Bytes are hashed as they arrive and cut into [`REMOTE_PART_BYTES`] parts;
/// at most [`REMOTE_PARTS_IN_FLIGHT`] upload while the next fills, and the
/// encoder waits, off its CPU lane, only when the store falls behind. The
/// part buffers are charged to Scribe persistence memory for the sink's life.
/// A sink dropped before [`Self::complete`] aborts its upload, so a failed or
/// cancelled encode leaves no object; the key is unpublished until the
/// fenced commit, so a retry simply writes it again.
struct RemoteObjectSink {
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
    /// Persistence charge for the filling part and the parts in flight.
    _buffers: crate::resources::ScribeMemoryLease,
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
            crate::scribe::memory::MemoryCategory::Persistence,
            REMOTE_PART_BYTES.saturating_mul(REMOTE_PARTS_IN_FLIGHT + 1),
        )?;
        let location = object_store::path::Path::from(object_identity);
        let upload = wyrd_runtime::resources::CpuLanes::off_lane(|| {
            remote
                .runtime
                .block_on(remote.objects.put_multipart(&location))
        })
        .map_err(|error| ScribeError::Internal {
            detail: format!("start the upload of Scribe object {object_identity}: {error}"),
        })?;
        Ok(Self {
            upload: Some(upload),
            objects: Arc::clone(&remote.objects),
            location,
            runtime: remote.runtime.clone(),
            part: Vec::with_capacity(REMOTE_PART_BYTES),
            in_flight: std::collections::VecDeque::new(),
            hasher: Sha256::new(),
            length: 0,
            _buffers: buffers,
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
    fn complete(&mut self) -> Result<(String, u64), ScribeError> {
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
                drop(self.runtime.spawn(async move { upload.abort().await }));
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
        for part in self.in_flight.drain(..) {
            part.abort();
        }
        if let Some(mut upload) = self.upload.take() {
            drop(self.runtime.spawn(async move { upload.abort().await }));
        }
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
    /// When the table layout declares no sort keys, stored batches stream
    /// directly into the rolling writer without allocating sort indices or
    /// interleaving columns.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] for an invalid binding, Arrow
    /// materialization failure, or an invalid encoded artifact.
    fn encode(self) -> Result<ParquetEncoded, ScribeError> {
        self.validate_binding()?;
        let keys = sort_keys(&self.frozen.schema, self.plan.layout)?;
        let mut roller = RollingArtifactWriter::new(
            self.plan,
            VariantPlan::Staged {
                logical: Arc::clone(&self.frozen.schema),
            },
            &self.memory,
        );
        for candidate in file_candidates(&self.frozen.batches) {
            let sources = &self.frozen.batches[candidate.start..candidate.end];
            match classify_batch_order(sources, &keys) {
                BatchSortOrder::Forward => {
                    for batch in sources {
                        if batch.num_rows() > 0 {
                            roller.append_charged_batch(&self.memory, batch)?;
                        }
                    }
                }
                BatchSortOrder::ReverseBatches => {
                    for batch in sources.iter().rev() {
                        if batch.num_rows() > 0 {
                            roller.append_charged_batch(&self.memory, batch)?;
                        }
                    }
                }
                BatchSortOrder::RequiresSort => {
                    let sorted_batch = self.prepare_sorted_candidate(candidate)?;
                    roller.append_charged_batch(&self.memory, &sorted_batch)?;
                }
            }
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
    /// When the table layout declares no sort keys or the generation's batches
    /// are already in exact sort order (such as monotonic `wyrd_ingested_at`),
    /// stored batches stream directly into the rolling writer without running
    /// `lexsort_to_indices` or `interleave_record_batch`.
    ///
    /// # Errors
    ///
    /// Returns any [`Self::validate_binding`], [`Self::sort_order`],
    /// [`Self::gather`], Variant conversion, or writer error.
    fn encode_single_object(
        self,
        variant_layout: VariantLayout,
    ) -> Result<(BoundedParquetArtifactSet, Vec<RowGroupStats>), ScribeError> {
        self.validate_binding()?;
        let keys = sort_keys(&self.frozen.schema, self.plan.layout)?;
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
        match classify_batch_order(&self.frozen.batches, &keys) {
            BatchSortOrder::Forward => {
                for batch in self.frozen.batches.iter() {
                    if batch.num_rows() == 0 {
                        continue;
                    }
                    if converts {
                        let converted =
                            crate::schema::logical_batch(batch, &logical).map_err(|detail| {
                                ScribeError::Internal {
                                    detail: format!(
                                        "reconstruct a shredded frozen generation: {detail}"
                                    ),
                                }
                            })?;
                        roller.append_charged_batch(&self.memory, &converted)?;
                    } else {
                        roller.append_charged_batch(&self.memory, batch)?;
                    }
                }
            }
            BatchSortOrder::ReverseBatches => {
                for batch in self.frozen.batches.iter().rev() {
                    if batch.num_rows() == 0 {
                        continue;
                    }
                    if converts {
                        let converted =
                            crate::schema::logical_batch(batch, &logical).map_err(|detail| {
                                ScribeError::Internal {
                                    detail: format!(
                                        "reconstruct a shredded frozen generation: {detail}"
                                    ),
                                }
                            })?;
                        roller.append_charged_batch(&self.memory, &converted)?;
                    } else {
                        roller.append_charged_batch(&self.memory, batch)?;
                    }
                }
            }
            BatchSortOrder::RequiresSort => {
                let rows = self.frozen.batches.iter().map(RecordBatch::num_rows).sum();
                let whole = FileCandidate {
                    start: 0,
                    end: self.frozen.batches.len(),
                    rows,
                };
                let chunk_rows = FILE_CANDIDATE_TARGET_ROWS.min(rows.max(1));
                let chunk_bytes = self.output_bytes(whole).saturating_mul(chunk_rows) / rows.max(1);
                let (_working, positions) = self.sort_order(whole, chunk_bytes)?;
                for chunk in positions.chunks(chunk_rows) {
                    let mut sorted = self.gather(whole, chunk)?;
                    if converts {
                        sorted =
                            crate::schema::logical_batch(&sorted, &logical).map_err(|detail| {
                                ScribeError::Internal {
                                    detail: format!(
                                        "reconstruct a shredded frozen generation: {detail}"
                                    ),
                                }
                            })?;
                    }
                    roller.append_charged_batch(&self.memory, &sorted)?;
                }
            }
        }
        let (artifacts, row_group_stats) = roller.finish()?;
        Ok((
            BoundedParquetArtifactSet::encoded(artifacts)?,
            row_group_stats,
        ))
    }

    /// Validates that the physical binding, seal plan, and frozen generation
    /// agree on tenant and logical table identity.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the tenant or table identity
    /// disagrees across the binding, plan, or frozen generation.
    fn validate_binding(&self) -> Result<(), ScribeError> {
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
        Ok(())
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
        self.validate_binding()?;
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
            crate::scribe::memory::MemoryCategory::Persistence,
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

/// Streaming order for a generation's batches relative to the table's sort key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchSortOrder {
    /// Stored batches are already in exact sort order.
    Forward,
    /// Iterating the stored batches in reverse yields exact sort order
    /// (the common case when each batch carries a constant, monotonically
    /// increasing `wyrd_ingested_at` timestamp under the default `DESC` layout).
    ReverseBatches,
    /// Rows require `lexsort_to_indices` and `interleave_record_batch`.
    RequiresSort,
}

/// Classifies whether `batches` can stream directly in forward or reversed
/// batch order without running `lexsort_to_indices` or
/// `interleave_record_batch`.
fn classify_batch_order(batches: &[RecordBatch], keys: &[(usize, SortOptions)]) -> BatchSortOrder {
    if keys.is_empty() || batches_sorted_in_order(batches.iter(), keys) {
        return BatchSortOrder::Forward;
    }
    if batches_sorted_in_order(batches.iter().rev(), keys) {
        return BatchSortOrder::ReverseBatches;
    }
    BatchSortOrder::RequiresSort
}

/// Reports whether `batches` yielded in iterator order are already in exact
/// `keys` sort order.
///
/// For a single non-null primitive integer or timestamp sort key (the default
/// `wyrd_ingested_at DESC` layout), this scans only that column's native slice
/// with zero allocations. Multi-key or non-primitive layouts return `false` so
/// the full sort path handles them.
fn batches_sorted_in_order<'a>(
    batches: impl Iterator<Item = &'a RecordBatch>,
    keys: &[(usize, SortOptions)],
) -> bool {
    if keys.is_empty() {
        return true;
    }
    let [(col_idx, options)] = keys else {
        return false;
    };
    let mut prev: Option<i128> = None;
    for batch in batches {
        if batch.num_rows() == 0 {
            continue;
        }
        let col = batch.column(*col_idx);
        if col.null_count() > 0 {
            return false;
        }
        let sorted = match col.data_type() {
            arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Second, _) => {
                check_primitive_sorted::<arrow::datatypes::TimestampSecondType>(
                    col.as_ref(),
                    options.descending,
                    &mut prev,
                )
            }
            arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, _) => {
                check_primitive_sorted::<arrow::datatypes::TimestampMillisecondType>(
                    col.as_ref(),
                    options.descending,
                    &mut prev,
                )
            }
            arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
                check_primitive_sorted::<arrow::datatypes::TimestampMicrosecondType>(
                    col.as_ref(),
                    options.descending,
                    &mut prev,
                )
            }
            arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, _) => {
                check_primitive_sorted::<arrow::datatypes::TimestampNanosecondType>(
                    col.as_ref(),
                    options.descending,
                    &mut prev,
                )
            }
            arrow::datatypes::DataType::Int64 => check_primitive_sorted::<
                arrow::datatypes::Int64Type,
            >(
                col.as_ref(), options.descending, &mut prev
            ),
            arrow::datatypes::DataType::UInt64 => check_primitive_sorted::<
                arrow::datatypes::UInt64Type,
            >(
                col.as_ref(), options.descending, &mut prev
            ),
            arrow::datatypes::DataType::Int32 => check_primitive_sorted::<
                arrow::datatypes::Int32Type,
            >(
                col.as_ref(), options.descending, &mut prev
            ),
            arrow::datatypes::DataType::UInt32 => check_primitive_sorted::<
                arrow::datatypes::UInt32Type,
            >(
                col.as_ref(), options.descending, &mut prev
            ),
            _ => false,
        };
        if !sorted {
            return false;
        }
    }
    true
}

/// Checks whether a non-null primitive array is monotonic with respect to
/// `prev` and updates `prev` to the array's last element.
fn check_primitive_sorted<T>(array: &dyn Array, descending: bool, prev: &mut Option<i128>) -> bool
where
    T: arrow::datatypes::ArrowPrimitiveType,
    T::Native: Into<i128>,
{
    let Some(typed) = array
        .as_any()
        .downcast_ref::<arrow::array::PrimitiveArray<T>>()
    else {
        return false;
    };
    let mut last = *prev;
    for &value in typed.values() {
        let current: i128 = value.into();
        if let Some(previous) = last {
            if descending {
                if current > previous {
                    return false;
                }
            } else if current < previous {
                return false;
            }
        }
        last = Some(current);
    }
    *prev = last;
    true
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
        let _held = memory
            .try_reserve_maintenance(crate::scribe::memory::MemoryCategory::Persistence, bytes)?;
        let buffered = self.buffered_bytes();
        let lease =
            match self.buffered.as_mut() {
                Some(lease) => lease,
                None => self.buffered.insert(memory.try_reserve_maintenance(
                    crate::scribe::memory::MemoryCategory::Persistence,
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
                row_block_size: None,
                compression_preset: None,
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
    data_file_metrics: crate::scribe::promotion::ScribeDataFileV1,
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
        data_file_metrics: crate::scribe::promotion::ScribeDataFileV1::from_data_file(&data_file)?,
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
mod tests {
    use super::*;
    use crate::scribe::geometry::DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES;

    /// Plans a frozen-generation encode at the default staging target with no
    /// member facts, the shape every encoder test writes under.
    fn staged_plan<'a>(
        tenant: DataTenantId,
        scratch_dir: &'a Path,
        object_base: &'a str,
        layout: &'a PhysicalLayout,
    ) -> ArtifactPlan<'a> {
        ArtifactPlan {
            destination: ArtifactDestination::Local(scratch_dir),
            object_base,
            layout,
            first_ordinal: 0,
            target_object_bytes: DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
            tenant,
            table_version: TableVersion::INITIAL,
            partition: &STAGED_PARTITION,
            member_facts: None,
        }
    }

    /// The physical partition every encoder test plans under.
    static STAGED_PARTITION: std::sync::LazyLock<crate::catalog::PhysicalPartition> =
        std::sync::LazyLock::new(|| {
            crate::catalog::PhysicalPartition::time_only(crate::test_support::day_partition(
                2026, 7, 14,
            ))
        });

    /// Opens a sealed local artifact as the tenant its own seal names.
    ///
    /// # Panics
    /// Panics when the artifact cannot be opened or its seal is invalid.
    fn sealed(path: &Path) -> crate::vortex::SealedRun {
        crate::vortex::SealedRun::open_recovered(path).expect("sealed artifact")
    }

    /// Decodes every row of a sealed local artifact in its logical schema.
    ///
    /// # Panics
    /// Panics when the artifact cannot be opened or decoded.
    fn read_sealed(path: &Path) -> Vec<RecordBatch> {
        sealed(path)
            .into_batches(None, 8192)
            .expect("sealed scan")
            .collect::<Result<_, _>>()
            .expect("sealed batches")
    }

    use arrow::array::AsArray;
    use arrow::array::{NullArray, RecordBatch, StringArray, TimestampMicrosecondArray};
    use arrow::compute::concat_batches;
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

    use std::sync::Arc;
    use wyrd_spec::ids::DataTenantId;

    use crate::catalog::TableRef;
    use crate::namespaces::BifrostNamespace;
    use crate::scribe::seal_key::{SealKey, TimePartition};

    /// A scratch artifact syncs and resets its backlog once it crosses the
    /// sync interval, and keeps counting below it. Inside laned work, writes
    /// below the interval keep the encoder's CPU lane and the sync returns
    /// it to other work.
    ///
    /// # Panics
    /// Panics when the scratch file cannot be written, the backlog is not
    /// reset at the interval, or the lane is held across the sync.
    #[test]
    fn syncing_file_resets_backlog_at_interval() {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        use wyrd_runtime::resources::{ProcessResources, Workload};

        let scratch = tempfile::tempdir().expect("syncing scratch");
        let file = std::fs::File::create(scratch.path().join("artifact.parquet"))
            .expect("scratch artifact");
        let mut syncing = SyncingFile::new(file);
        let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let lanes = workloads.lanes();
        let mut poll = pin!(lanes.laned(operation.context(), async {
            let chunk = vec![0_u8; 1024 * 1024];
            for _ in 0..7 {
                syncing.write_all(&chunk).expect("write below interval");
            }
            assert_eq!(syncing.unsynced, 7 * 1024 * 1024);
            let encoding = lanes.free();
            syncing.write_all(&chunk).expect("write to interval");
            assert_eq!(syncing.unsynced, 0);
            let synced = lanes.free();
            syncing.write_all(&[1]).expect("write past interval");
            assert_eq!(syncing.unsynced, 1);
            (encoding, synced)
        }));
        let Poll::Ready((encoding, synced)) =
            poll.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("the poll completes");
        };
        assert_eq!(encoding, 0, "unsynced writes keep the only lane");
        assert_eq!(synced, 1, "the sync returned the lane");
        assert_eq!(lanes.free(), 1, "the lane is returned exactly once");
    }

    /// Builds one metadata-light stored batch with the requested row count.
    fn candidate_batch(rows: usize) -> RecordBatch {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("value", DataType::Null, true)])),
            vec![Arc::new(NullArray::new(rows))],
        )
        .expect("candidate fixture")
    }

    /// Asserts one candidate list exactly partitions its batches within bounds.
    ///
    /// Each candidate must be non-empty, its row count must equal the sum of the
    /// batches it spans — so grouping can neither lose nor double-count rows —
    /// and it must stay under the target row ceiling unless it is a single
    /// oversized batch, which has no smaller legal grouping.
    ///
    /// # Panics
    ///
    /// Panics if any candidate is empty, miscounts its rows, or exceeds the
    /// target without being a lone oversized batch.
    fn assert_candidates_cover_batches_within_bounds(
        batches: &[RecordBatch],
        candidates: &[FileCandidate],
    ) {
        for candidate in candidates {
            assert!(candidate.start < candidate.end);
            assert_eq!(
                candidate.rows,
                batches[candidate.start..candidate.end]
                    .iter()
                    .map(RecordBatch::num_rows)
                    .sum::<usize>()
            );
            assert!(
                candidate.rows <= FILE_CANDIDATE_TARGET_ROWS
                    || candidate.end - candidate.start == 1
            );
        }
    }

    /// Whole stored batches close before exceeding the row target independently
    /// for each seal key, while an oversized first batch remains whole.
    #[test]
    fn whole_batch_file_candidates_preserve_writer_bounds() {
        let first = (
            SealKey::new(
                DataTenantId::new_v7(),
                TableRef::new(BifrostNamespace::Bifrost, "candidate-first"),
                crate::test_support::day_partition(2026, 7, 14),
            ),
            vec![
                candidate_batch(60 * 1024),
                candidate_batch(40 * 1024),
                candidate_batch(1),
                candidate_batch(120 * 1024),
                candidate_batch(2),
            ],
        );
        let second = (
            SealKey::new(
                DataTenantId::new_v7(),
                TableRef::new(BifrostNamespace::Bifrost, "candidate-second"),
                crate::test_support::day_partition(2026, 7, 15),
            ),
            vec![
                candidate_batch(100 * 1024 - 1),
                candidate_batch(1),
                candidate_batch(120 * 1024),
            ],
        );
        assert_ne!(first.0, second.0);

        let first_candidates = file_candidates(&first.1);
        assert_eq!(
            first_candidates,
            vec![
                FileCandidate {
                    start: 0,
                    end: 2,
                    rows: 100 * 1024,
                },
                FileCandidate {
                    start: 2,
                    end: 3,
                    rows: 1,
                },
                FileCandidate {
                    start: 3,
                    end: 4,
                    rows: 120 * 1024,
                },
                FileCandidate {
                    start: 4,
                    end: 5,
                    rows: 2,
                },
            ]
        );
        let second_candidates = file_candidates(&second.1);
        assert_eq!(
            second_candidates,
            vec![
                FileCandidate {
                    start: 0,
                    end: 2,
                    rows: 100 * 1024,
                },
                FileCandidate {
                    start: 2,
                    end: 3,
                    rows: 120 * 1024,
                },
            ]
        );
        assert_eq!(first_candidates[0].start, 0);
        assert_eq!(second_candidates[0].start, 0);
        assert_eq!(first_candidates[2].rows, 120 * 1024);
        assert_eq!(second_candidates[1].rows, 120 * 1024);
        assert_candidates_cover_batches_within_bounds(&first.1, &first_candidates);
        assert_candidates_cover_batches_within_bounds(&second.1, &second_candidates);
    }

    fn build_test_frozen(
        seal_partition: TimePartition,
        seal_tenant: DataTenantId,
        services: Vec<&str>,
        timestamps: Vec<i64>,
    ) -> FrozenMemtable {
        let schema = Arc::new(Schema::new(vec![
            with_field_id(Field::new("service", DataType::Utf8, false), 1),
            with_field_id(
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                    false,
                ),
                2,
            ),
        ]));

        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(services)),
                Arc::new(TimestampMicrosecondArray::from(timestamps).with_timezone("+00:00")),
            ],
        )
        .unwrap();
        frozen_from_batch(seal_partition, seal_tenant, batch)
    }

    /// `field` carrying Iceberg field ID `id`, as every registered table's
    /// physical schema does.
    fn with_field_id(field: Field, id: i32) -> Field {
        field.with_metadata(std::collections::HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    }

    /// Freezes one batch of the `bifrost.events` fixture table.
    fn frozen_from_batch(
        seal_partition: TimePartition,
        seal_tenant: DataTenantId,
        batch: RecordBatch,
    ) -> FrozenMemtable {
        let seal_key = SealKey::new(
            seal_tenant,
            TableRef::new(BifrostNamespace::Bifrost, "events"),
            seal_partition,
        );

        FrozenMemtable {
            seal_id: 0,
            seal_key,
            shard_id: 0,
            schema: batch.schema(),
            batches: vec![batch].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        }
    }

    /// Encodes through a real scratch directory and retains it for assertions.
    fn encode_for_test(
        frozen: &FrozenMemtable,
        binding: &TenantTableBinding,
        tenant: DataTenantId,
    ) -> (tempfile::TempDir, ParquetEncoded) {
        let scratch = tempfile::tempdir().expect("test scratch");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let encoded = encode_batch(
            frozen,
            binding,
            staged_plan(
                tenant,
                scratch.path(),
                "s3://bucket/table/day=2026-07-14/scribe-test-0",
                &layout,
            ),
            crate::resources::ScribeResources::for_test(),
        )
        .expect("Scribe Parquet encode");
        (scratch, encoded)
    }

    /// Builds one whole stored batch retained as one candidate input boundary.
    fn whole_member_batch(first_timestamp: i64, rows: usize) -> RecordBatch {
        let row_count = i64::try_from(rows).expect("test row count fits i64");
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            )])),
            vec![Arc::new(
                TimestampMicrosecondArray::from_iter_values(
                    first_timestamp..first_timestamp + row_count,
                )
                .with_timezone("+00:00"),
            )],
        )
        .expect("whole member batch")
    }

    /// Proves forced selective seal publishes multiple candidates as one
    /// contiguous deterministic artifact set.
    #[test]
    fn forced_seal_multi_candidate_member_has_one_deterministic_artifact_set() {
        let tenant = DataTenantId::new_v7();
        let day = crate::test_support::day_partition(2026, 7, 14);
        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        )]));
        let frozen = FrozenMemtable {
            seal_id: 41,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "forced_member"),
                day,
            ),
            shard_id: 3,
            schema,
            batches: vec![
                whole_member_batch(0, 60 * 1024),
                whole_member_batch(60 * 1024, 50 * 1024),
            ]
            .into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        };
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
        let facts = encoded
            .artifacts
            .iter()
            .map(|artifact| (artifact.ordinal, artifact.row_count))
            .collect::<Vec<_>>();
        assert_eq!(facts, vec![(0, 60 * 1024), (1, 50 * 1024)]);
    }

    /// Number of high-cardinality payload columns in the low-compressibility
    /// fixture, chosen so one batch encodes to many MiB.
    const INCOMPRESSIBLE_PAYLOAD_COLUMNS: usize = 48;

    /// Builds one deterministic low-compressibility frozen member.
    ///
    /// Every payload column holds distinct pseudo-random 32-bit values, so the
    /// dictionary the writer recipe enables never collapses: the encoder writes
    /// both a dictionary page and its index stream, and ZSTD cannot recover
    /// either, so the encoded size tracks the row count.
    fn incompressible_frozen(tenant: DataTenantId, rows: usize) -> FrozenMemtable {
        let mut fields = vec![Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        )];
        let row_count = i64::try_from(rows).expect("test row count fits i64");
        let mut columns: Vec<arrow::array::ArrayRef> = vec![Arc::new(
            TimestampMicrosecondArray::from_iter_values(0..row_count).with_timezone("+00:00"),
        )];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for column in 0..INCOMPRESSIBLE_PAYLOAD_COLUMNS {
            fields.push(Field::new(
                format!("payload_{column:02}"),
                DataType::Int32,
                false,
            ));
            let values = (0..rows)
                .map(|_| {
                    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    let mut mixed = state;
                    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    let bytes = (mixed ^ (mixed >> 31)).to_le_bytes();
                    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                })
                .collect::<Vec<_>>();
            columns.push(Arc::new(arrow::array::Int32Array::from(values)));
        }
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(Arc::clone(&schema), columns)
            .expect("low-compressibility fixture batch");
        FrozenMemtable {
            seal_id: 7,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "incompressible"),
                crate::test_support::day_partition(2026, 7, 14),
            ),
            shard_id: 1,
            schema,
            batches: vec![batch].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        }
    }

    /// Encodes one frozen member through the rolling writer at an exact target.
    fn encode_with_target(
        frozen: &FrozenMemtable,
        binding: &TenantTableBinding,
        tenant: DataTenantId,
        scratch_dir: &Path,
        target_object_bytes: u64,
    ) -> Result<ParquetEncoded, ScribeError> {
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        encode_batch(
            frozen,
            binding,
            ArtifactPlan {
                target_object_bytes,
                ..staged_plan(tenant, scratch_dir, "tenant/table/incompressible", &layout)
            },
            crate::resources::ScribeResources::for_test(),
        )
    }

    /// A batch whose encoding passes the object target is written whole into
    /// one artifact, never refused, split, or re-encoded, and a retry
    /// reproduces it byte for byte.
    ///
    /// Rolling is decided only after a batch is written, so a target far below
    /// one batch's encoded size is a soft overshoot, not a failure.
    ///
    /// # Panics
    ///
    /// Panics when the batch is refused, split across artifacts, fails to
    /// overshoot the target, loses statistics, or encodes differently on retry.
    #[test]
    fn a_batch_encoding_past_the_object_target_is_one_deterministic_artifact() {
        let tenant = DataTenantId::new_v7();
        let rows = 150_000;
        let target = 1024 * 1024;
        let frozen = incompressible_frozen(tenant, rows);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let scratch = tempfile::tempdir().expect("rolling scratch");
        let encoded = encode_with_target(&frozen, &binding, tenant, scratch.path(), target)
            .expect("an encoding past the target is accepted");

        let facts = encoded
            .artifacts
            .iter()
            .map(|artifact| (artifact.ordinal, artifact.row_count))
            .collect::<Vec<_>>();
        assert_eq!(facts, vec![(0, rows)], "one batch is one artifact");
        let artifact = &encoded.artifacts[0];
        assert!(
            artifact.file_size > target,
            "the fixture must overshoot the target, observed {} bytes",
            artifact.file_size
        );
        assert_eq!(
            artifact.row_group_stats.len(),
            1,
            "a Vortex object reports one statistic for the whole object"
        );
        assert!(
            artifact
                .row_group_stats
                .iter()
                .all(|stats| stats.min_event_time.is_some() && stats.max_event_time.is_some()),
            "statistics must survive every group"
        );

        let mut sealed = std::fs::read_dir(scratch.path())
            .expect("scratch listing")
            .map(|entry| entry.expect("scratch entry").file_name())
            .collect::<Vec<_>>();
        sealed.sort_unstable();
        assert_eq!(
            sealed.len(),
            1,
            "no artifact may be deleted or re-encoded: {sealed:?}"
        );

        let retry_scratch = tempfile::tempdir().expect("retry scratch");
        let retried = encode_with_target(&frozen, &binding, tenant, retry_scratch.path(), target)
            .expect("deterministic retry is accepted");
        let identity = |encoded: &ParquetEncoded| {
            encoded
                .artifacts
                .iter()
                .map(|artifact| {
                    (
                        artifact.object_identity.clone(),
                        artifact.file_size,
                        artifact.checksum.clone(),
                        artifact.row_count,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            identity(&retried),
            identity(&encoded),
            "retry must reproduce identical artifacts byte for byte"
        );
    }

    /// Asserts the statistic the writer reported is the footer's own: one for
    /// the whole object, with event-time bounds preserved and ordered.
    ///
    /// A claim prunes on these bounds without reopening the data pages, so a
    /// reported statistic that does not correspond to a flushed row group, or
    /// that lost its event-time bounds, would silently break pruning.
    ///
    /// # Panics
    ///
    /// Panics when the counts disagree, a group's row count differs from the
    /// reported one, or an event-time bound is absent or misordered.
    fn assert_row_group_stats_match_footer(
        footer: &vortex::file::Footer,
        artifact: &BoundedParquetArtifact,
    ) {
        assert_eq!(
            artifact.row_group_stats.len(),
            1,
            "one reported statistic per sealed object"
        );
        for stats in &artifact.row_group_stats {
            assert_eq!(
                footer.row_count(),
                u64::try_from(stats.row_count).expect("row count fits u64")
            );
            assert!(
                stats.min_event_time.is_some() && stats.max_event_time.is_some(),
                "event-time bounds must survive into the claim's evidence"
            );
            assert!(
                stats.min_event_time <= stats.max_event_time,
                "event-time bounds must be ordered"
            );
        }
    }

    /// Asserts one sealed artifact's seal describes the artifact that carries
    /// it: its own object identity, the authenticated tenant, and the exact
    /// fingerprint of the schema it was sealed with.
    ///
    /// A claim reads seals of files it did not write, so the fingerprint and
    /// object identity must be the artifact's own rather than a sibling's.
    ///
    /// # Panics
    ///
    /// Panics when the seal names another artifact, tenant or schema.
    fn assert_footer_identity_names_this_artifact(
        seal: &crate::vortex::VortexSeal,
        artifact: &BoundedParquetArtifact,
        sealed_fingerprint: &str,
        tenant: DataTenantId,
    ) {
        let identity = seal.identity();
        assert_eq!(
            identity.schema_fingerprint, sealed_fingerprint,
            "the seal fingerprint is the exact layout the writer sealed"
        );
        assert_eq!(
            identity.object_identity, artifact.object_identity,
            "each artifact names itself, never its sibling"
        );
        assert_eq!(
            identity.tenant,
            tenant.to_string(),
            "the seal records the authenticated seal tenant"
        );
    }

    /// AC22/AC3 unit owner: every sealed artifact's footer carries the complete
    /// evidence a later claim needs, per artifact, across a rolled object.
    ///
    /// A claim reads objects it did not write. Everything it must decide —
    /// which schema it holds, which committed object it is, and where its row
    /// groups and their event-time bounds are — has to be readable from that
    /// file's own footer. This owner encodes a member that rolls into two
    /// artifacts and proves each footer stands alone: identities are per
    /// artifact and never shared, the identity fields are exact, the returned
    /// row-group statistics
    /// are the footer's own, and the physical size, checksum and row count
    /// agree with the bytes on disk.
    ///
    /// # Panics
    ///
    /// Panics when an artifact's footer is missing a field, carries another
    /// artifact's identity, disagrees with the writer's reported statistics or
    /// fingerprint, or does not decode to the rows the artifact claims.
    #[test]
    fn sealed_artifacts_preserve_complete_claim_evidence() {
        let tenant = DataTenantId::new_v7();
        let mut frozen = incompressible_frozen(tenant, FILE_CANDIDATE_TARGET_ROWS + 16);
        let whole = frozen.batches[0].clone();
        frozen.batches = vec![
            whole.slice(0, FILE_CANDIDATE_TARGET_ROWS),
            whole.slice(FILE_CANDIDATE_TARGET_ROWS, 16),
        ]
        .into();
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let scratch = tempfile::tempdir().expect("rolling scratch");
        let encoded = encode_with_target(
            &frozen,
            &binding,
            tenant,
            scratch.path(),
            DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
        )
        .expect("the rolling writer seals the member");
        assert_eq!(
            encoded.artifacts.len(),
            2,
            "the fixture must roll so per-artifact footer evidence is proven, not shared"
        );

        let mut identities = Vec::new();
        for (offset, artifact) in encoded.artifacts.iter().enumerate() {
            assert_eq!(
                usize::from(artifact.ordinal),
                offset,
                "artifact ordinals are contiguous from zero"
            );
            identities.push(artifact.object_identity.clone());

            let run = sealed(artifact.local_file().expect("local artifact"));

            assert_footer_identity_names_this_artifact(
                run.seal(),
                artifact,
                &hex::encode(crate::parquet::footer::schema_fingerprint(frozen.schema.as_ref()).0),
                tenant,
            );

            assert_row_group_stats_match_footer(run.footer(), artifact);

            // The physical facts agree with the bytes on disk.
            let on_disk = std::fs::metadata(artifact.local_file().expect("local artifact"))
                .expect("sealed artifact stat");
            assert_eq!(artifact.file_size, on_disk.len());
            assert_eq!(
                artifact.checksum,
                checksum_file(artifact.local_file().expect("local artifact")).expect("checksum")
            );
            let decoded: usize = read_sealed(artifact.local_file().expect("local artifact"))
                .iter()
                .map(RecordBatch::num_rows)
                .sum();
            assert_eq!(
                decoded, artifact.row_count,
                "the artifact decodes to exactly the rows it claims"
            );

            assert_promotion_record_describes_this_artifact(artifact, on_disk.len());
        }

        identities.sort_unstable();
        identities.dedup();
        assert_eq!(
            identities.len(),
            encoded.artifacts.len(),
            "object identities are unique across the rolled claim"
        );
    }

    /// Asserts one artifact's promotion record describes that artifact's bytes.
    ///
    /// The promotion record is the evidence a later claim and the catalog
    /// promoter actually consume, so it is part of the footer contract rather
    /// than a by-product: it must describe *this* artifact's own bytes, carry
    /// no split offsets (a Vortex object has no row groups), and hold bounds
    /// that rebuild losslessly. A record derived from a sibling's size or a
    /// stale row count would promote an object the table cannot read.
    ///
    /// # Panics
    ///
    /// Panics when the record contradicts the artifact's row count or on-disk
    /// size, carries split offsets, has empty or disagreeing statistics, or
    /// its wire form is not byte-stable across a round trip.
    fn assert_promotion_record_describes_this_artifact(
        artifact: &BoundedParquetArtifact,
        on_disk_len: u64,
    ) {
        let metrics = &artifact.data_file_metrics;
        assert_eq!(
            metrics.record_count,
            u64::try_from(artifact.row_count).expect("row count fits u64"),
            "the promotion record counts this artifact's own rows"
        );
        assert_eq!(
            metrics.file_size_in_bytes, on_disk_len,
            "the promotion record states the bytes actually on disk"
        );
        assert_eq!(
            metrics.split_offsets, None,
            "a Vortex object has no row groups to offset"
        );
        assert!(
            !metrics.column_sizes.is_empty() && !metrics.value_counts.is_empty(),
            "per-column footer statistics must survive into the record"
        );
        for (field, count) in &metrics.value_counts {
            assert_eq!(
                *count, metrics.record_count,
                "field {field} must count every row of the artifact"
            );
        }
        assert_eq!(
            metrics.lower_bounds.keys().collect::<Vec<_>>(),
            metrics.upper_bounds.keys().collect::<Vec<_>>(),
            "a bounded column carries both of its bounds"
        );
        assert!(
            !metrics.lower_bounds.is_empty(),
            "an artifact with rows has at least one bounded column"
        );
        // The record travels to publication, S6 and Forge as bytes, so a
        // projection that only holds together in this process proves
        // nothing. Round-tripping it here is the writer's half of that
        // handoff: the wire form must be lossless and, because every map is
        // ordered, byte-identical for the same footer on every replay.
        let wire = serde_json::to_vec(metrics).expect("the promotion record serializes");
        let returned: crate::scribe::promotion::ScribeDataFileV1 =
            serde_json::from_slice(&wire).expect("the promotion record deserializes");
        assert_eq!(
            &returned, metrics,
            "the promotion record's wire form must be lossless"
        );
        assert_eq!(
            serde_json::to_vec(&returned).expect("the returned record serializes"),
            wire,
            "the same footer must encode to the same bytes on every replay"
        );
    }

    /// Reads one encoded artifact and proves its seal tenant and timestamp
    /// order.
    ///
    /// # Panics
    ///
    /// Panics when the artifact cannot be decoded, its footer does not record
    /// `tenant`, or its event times differ from `expected_times`.
    fn assert_encoded_rows(encoded: &ParquetEncoded, tenant: DataTenantId, expected_times: &[i64]) {
        let batch = crate::vortex::SealedRun::open(
            encoded.artifacts[0].local_file().expect("local artifact"),
            tenant,
        )
        .expect("the seal records the seal tenant")
        .into_batches(None, 8192)
        .expect("encoded scan")
        .next()
        .expect("encoded batch")
        .expect("decoded batch");
        let times = batch
            .column_by_name("event_time")
            .expect("event time")
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("timestamp column")
            .values();
        assert_eq!(times, expected_times);
        assert!(
            batch.schema().index_of("data_tenant_id").is_err(),
            "no per-row tenant column is written"
        );
    }

    /// Every sealed artifact carries Iceberg metrics that agree with the exact
    /// footer it closed, plus the fingerprint of the schema it was sealed with.
    ///
    /// The metrics exist so a promoter never has to reopen the object. That is
    /// only safe if they are the footer's own numbers, so this compares each
    /// projected value against the footer read back from the file rather than
    /// against the values the encoder was handed.
    ///
    /// # Panics
    ///
    /// Panics when a projected metric contradicts the footer, when the split
    /// offsets do not name the artifact's row groups, or when the recorded
    /// fingerprint is not the sealed schema's.
    #[test]
    fn sealed_artifacts_carry_footer_agreeing_iceberg_metrics() {
        let tenant = DataTenantId::new_v7();
        let day = crate::test_support::day_partition(2026, 7, 14);
        let schema = Arc::new(Schema::new(vec![
            Field::new("service", DataType::Utf8, false),
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["api"; 4])),
                Arc::new(
                    TimestampMicrosecondArray::from(vec![10, 20, 30, 40]).with_timezone("+00:00"),
                ),
            ],
        )
        .expect("stored batch");
        let frozen = FrozenMemtable {
            seal_id: 7,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "promotion_metrics"),
                day,
            ),
            shard_id: 0,
            schema: Arc::clone(&schema),
            batches: vec![batch].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        };
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
        let artifact = &encoded.artifacts[0];

        let run = sealed(artifact.local_file().expect("local artifact"));
        let footer = run.footer();
        let footer_rows = footer.row_count();

        let metrics = &artifact.data_file_metrics;
        assert_eq!(metrics.record_count, footer_rows);
        assert_eq!(metrics.file_size_in_bytes, artifact.file_size);
        assert_eq!(
            metrics.split_offsets, None,
            "a Vortex object has no row groups to offset"
        );
        let sizes = footer
            .compressed_field_sizes()
            .expect("the footer attributes field sizes");
        for (field_id, size) in &metrics.column_sizes {
            let name = schema
                .field(usize::try_from(*field_id - 1).expect("field id is positive"))
                .name();
            assert_eq!(
                Some(*size),
                sizes.get(&vortex::dtype::FieldPath::from_name(name.as_str()))
            );
        }
        assert_eq!(metrics.value_counts.len(), schema.fields().len());
        assert!(
            metrics
                .value_counts
                .values()
                .all(|count| *count == footer_rows)
        );
        assert_eq!(metrics.lower_bounds.len(), schema.fields().len());
        assert_eq!(metrics.upper_bounds.len(), schema.fields().len());
        assert_eq!(
            artifact.schema_fingerprint,
            hex::encode(
                crate::schema::SchemaFingerprint::from_arrow_schema_exact(schema.as_ref()).0
            )
        );
    }

    /// Generation encoding sorts every stored batch together, records the
    /// authenticated tenant in the footer, numbers artifacts from zero, and refuses a
    /// mismatched tenant before materialization.
    ///
    /// The generation is the encoding unit: its stored batches are one sorted
    /// output, not one artifact per batch. Sorting across the whole generation
    /// is what a claim's merge later relies on, so proving the interleaved
    /// timestamps come back globally ordered is proving that contract, not
    /// merely that one batch sorted.
    ///
    /// # Panics
    ///
    /// Panics when the rows are not globally ordered, when an artifact is not
    /// numbered from zero, or when a tenant that does not match the binding is
    /// allowed to materialize rows.
    #[test]
    fn generation_encoding_preserves_sort_tenant_and_artifact_identity() {
        let tenant = DataTenantId::new_v7();
        let day = crate::test_support::day_partition(2026, 7, 14);
        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        )]));
        let stored_batch = |timestamps: Vec<i64>| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(
                    TimestampMicrosecondArray::from(timestamps).with_timezone("+00:00"),
                )],
            )
            .expect("stored batch")
        };
        let frozen = FrozenMemtable {
            seal_id: 42,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "sorted_generations"),
                day,
            ),
            shard_id: 4,
            schema: Arc::clone(&schema),
            batches: vec![stored_batch(vec![40, 10]), stored_batch(vec![30, 20])].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        };
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");

        let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
        assert_eq!(encoded.artifacts.len(), 1);
        assert_eq!(encoded.artifacts[0].ordinal, 0);
        assert!(
            encoded.artifacts[0]
                .object_identity
                .ends_with("-00000.vortex")
        );
        assert_encoded_rows(&encoded, tenant, &[10, 20, 30, 40]);

        let mismatch_scratch = tempfile::tempdir().expect("mismatch scratch");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let error = encode_batch(
            &frozen,
            &binding,
            staged_plan(
                DataTenantId::new_v7(),
                mismatch_scratch.path(),
                "tenant/table/member",
                &layout,
            ),
            crate::resources::ScribeResources::for_test(),
        )
        .expect_err("mismatched tenant must fail closed");
        assert!(
            matches!(error, ScribeError::Internal { detail } if detail.contains("tenant-table binding mismatch"))
        );
    }

    #[test]
    fn parquet_writer_partition_matches_seal_key() {
        // Regression test for C2: partition = seal_key.partition, not row min/max
        let seal_partition = crate::test_support::day_partition(2026, 7, 14);
        let tenant = DataTenantId::new_v7();
        let frozen = build_test_frozen(
            seal_partition,
            tenant,
            vec!["api", "api"],
            vec![1_000_000, 2_000_000], // timestamps don't matter for the partition
        );

        let binding =
            TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
                .unwrap();
        let (_scratch, encoded) = encode_for_test(&frozen, &binding, frozen.seal_key.tenant);
        assert_eq!(encoded.partition, seal_partition.into());
    }

    #[test]
    fn parquet_writer_honors_sort_order() {
        // Round-trip: write shuffled input, verify sort order in column stats
        let tenant = DataTenantId::new_v7();

        let frozen = build_test_frozen(
            crate::test_support::day_partition(2026, 7, 14),
            tenant,
            vec!["a", "b", "c", "d"],
            vec![400, 100, 300, 200], // Shuffled timestamps
        );

        let binding =
            TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
                .unwrap();
        let (_scratch, encoded) = encode_for_test(&frozen, &binding, frozen.seal_key.tenant);

        // Re-read and verify sorted order
        let batches = read_sealed(encoded.artifacts[0].local_file().expect("local artifact"));
        let batch = concat_batches(&batches[0].schema(), &batches).unwrap();

        let service_col = batch
            .column_by_name("service")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();

        let time_col = batch
            .column_by_name("event_time")
            .unwrap()
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();

        // Rows travel with their event time, the declared sort key.
        assert_eq!((service_col.value(0), time_col.value(0)), ("b", 100));
        assert_eq!((service_col.value(1), time_col.value(1)), ("d", 200));
        assert_eq!((service_col.value(2), time_col.value(2)), ("c", 300));
        assert_eq!((service_col.value(3), time_col.value(3)), ("a", 400));
    }

    /// A sealed Scribe file Blooms exactly the layout's declared `service`
    /// column, so readers can prune by Bloom.
    ///
    /// # Panics
    ///
    /// Panics when binding, layout resolution, encoding, or reading the file back
    /// fails, or the sealed Bloom set is not exactly `service`.
    #[test]
    fn scribe_writer_writes_declared_blooms_only() {
        let tenant = DataTenantId::new_v7();
        let frozen = build_test_frozen(
            crate::test_support::day_partition(2026, 7, 14),
            tenant,
            vec!["api", "api"],
            vec![1_000_000, 2_000_000],
        );

        let binding =
            TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
                .unwrap();
        let scratch = tempfile::tempdir().expect("test scratch");
        let layout = PhysicalLayout::resolve(
            "bifrost.bifrost.test",
            frozen.schema.as_ref(),
            Some(&crate::tables::hourly_layout(
                "event_time",
                vec![crate::tables::sort_asc("event_time")],
                &["service"],
            )),
        )
        .expect("service is a Bloom-eligible column");
        let encoded = encode_batch(
            &frozen,
            &binding,
            staged_plan(
                frozen.seal_key.tenant,
                scratch.path(),
                "s3://bucket/table/day=2026-07-14/scribe-test-0",
                &layout,
            ),
            crate::resources::ScribeResources::for_test(),
        )
        .expect("Scribe Parquet encode");

        let path = encoded.artifacts[0].local_file().expect("local artifact");
        assert_eq!(
            bloomed_columns(path),
            vec!["service".to_owned()],
            "exactly the declared column carries a Bloom"
        );
        let run = sealed(path);
        assert!(
            run.column_units("service").expect("service").bloom,
            "a declared Bloom column must have a bloom filter"
        );
        let event_time = run.column_units("event_time").expect("event_time");
        assert!(
            !event_time.bloom,
            "an undeclared column must not be Bloomed"
        );
        assert!(event_time.zones > 0, "page index metadata not found");
    }

    /// The columns a sealed artifact's footer carries Bloom layouts for, in
    /// name order.
    ///
    /// # Panics
    /// Panics when the artifact cannot be opened or its seal is invalid.
    fn bloomed_columns(path: &Path) -> Vec<String> {
        crate::vortex::evidence::bloom_columns(sealed(path).footer())
            .into_iter()
            .collect()
    }

    /// Every resolved Bloom set — empty, partial, complete, and reordered —
    /// encodes the same rows in the resolved scalar sort, Blooms exactly the
    /// declared columns, in the table's canonical Bloom order.
    ///
    /// # Panics
    ///
    /// Panics when a layout does not resolve, encoding fails, the file's
    /// order differs from the declared keys, or its Bloom set differs from the
    /// declared one.
    #[test]
    fn resolved_sort_and_blooms_preserve_exact_reads() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            with_field_id(Field::new("service", DataType::Utf8, false), 1),
            with_field_id(Field::new("environment", DataType::Utf8, true), 2),
            with_field_id(
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                    false,
                ),
                3,
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![
                    "api", "web", "api", "db", "web", "api",
                ])),
                Arc::new(StringArray::from(vec![
                    Some("prod"),
                    None,
                    Some("dev"),
                    Some("prod"),
                    Some("dev"),
                    None,
                ])),
                Arc::new(
                    TimestampMicrosecondArray::from(vec![600, 500, 400, 300, 200, 100])
                        .with_timezone("+00:00"),
                ),
            ],
        )
        .unwrap();
        let frozen = frozen_from_batch(
            crate::test_support::day_partition(2026, 7, 14),
            tenant,
            batch,
        );
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).unwrap();
        // Service descending, environment ascending with nulls first, then time.
        let expected = [
            ("web", None, 500),
            ("web", Some("dev"), 200),
            ("db", Some("prod"), 300),
            ("api", None, 100),
            ("api", Some("dev"), 400),
            ("api", Some("prod"), 600),
        ];

        for blooms in [
            &[][..],
            &["service"][..],
            &["service", "environment"][..],
            &["environment", "service"][..],
        ] {
            let layout = PhysicalLayout::resolve(
                "bifrost.bifrost.test",
                schema.as_ref(),
                Some(&crate::tables::hourly_layout(
                    "event_time",
                    vec![
                        crate::tables::sort_desc("service"),
                        crate::tables::sort_asc_nulls_first("environment"),
                        crate::tables::sort_asc("event_time"),
                    ],
                    blooms,
                )),
            )
            .expect("the layout resolves");
            let scratch = tempfile::tempdir().expect("test scratch");
            let encoded = encode_batch(
                &frozen,
                &binding,
                staged_plan(
                    tenant,
                    scratch.path(),
                    "s3://bucket/table/day=2026-07-14/scribe-test-0",
                    &layout,
                ),
                crate::resources::ScribeResources::for_test(),
            )
            .expect("Scribe Parquet encode");
            let path = encoded.artifacts[0].local_file().expect("local artifact");

            let rows = read_sealed(path)
                .into_iter()
                .flat_map(|batch| {
                    let column = |name| {
                        batch
                            .column_by_name(name)
                            .unwrap()
                            .as_any()
                            .downcast_ref::<StringArray>()
                            .unwrap()
                            .clone()
                    };
                    let (service, environment) = (column("service"), column("environment"));
                    let time = batch
                        .column_by_name("event_time")
                        .unwrap()
                        .as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                        .unwrap()
                        .clone();
                    (0..batch.num_rows())
                        .map(|row| {
                            (
                                service.value(row).to_owned(),
                                arrow::array::Array::is_valid(&environment, row)
                                    .then(|| environment.value(row).to_owned()),
                                time.value(row),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                rows,
                expected
                    .iter()
                    .map(|(service, environment, time)| (
                        (*service).to_owned(),
                        environment.map(str::to_owned),
                        *time
                    ))
                    .collect::<Vec<_>>(),
                "blooms {blooms:?}: rows follow the resolved sort"
            );

            let mut bloomed = bloomed_columns(path);
            bloomed.sort_unstable();
            let mut declared = blooms
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>();
            declared.sort_unstable();
            assert_eq!(
                bloomed, declared,
                "blooms {blooms:?}: exactly the declared columns carry Blooms"
            );

            let run = sealed(path);
            let mut physical = Vec::new();
            for name in ["service", "environment"] {
                if !run.column_units(name).expect("column").bloom {
                    continue;
                }
                for (service, environment, _) in &rows {
                    let held = if name == "service" {
                        Some(service)
                    } else {
                        environment.as_ref()
                    };
                    if let Some(value) = held {
                        assert!(
                            run.bloom_may_contain(name, value.as_bytes())
                                .expect("bloom probe"),
                            "blooms {blooms:?}: {name} never rules out held value {value}"
                        );
                    }
                }
                physical.push(name.to_owned());
            }
            physical.sort_unstable();
            assert_eq!(
                physical, declared,
                "blooms {blooms:?}: exactly the declared columns carry Blooms"
            );
        }
    }

    #[test]
    fn parquet_writer_returns_envelopes_unmodified() {
        // Encoding does not touch the `ScribeAppendMeta` list
        let tenant = DataTenantId::new_v7();
        let frozen = build_test_frozen(
            crate::test_support::day_partition(2026, 7, 14),
            tenant,
            vec!["api"],
            vec![1_000_000],
        );

        let meta = crate::scribe::wal::ScribeAppendMeta {
            batch_id: [0u8; 16],
            schema_fingerprint: [0; 32],
            data_digest: [0; 16],
            data_len: 0,
            payload_digest: [0; 16],
            payload_len: 0,
            slice_index: 0,
            slice_count: 1,
            rows_accepted: 1,
            wal_lsn_min: crate::scribe::wal::WalLsn::new(0),
            wal_lsn_max: crate::scribe::wal::WalLsn::new(0),
            seal_key: "test".to_string(),
        };

        let mut frozen_with_envelopes = frozen;
        frozen_with_envelopes.metas = vec![meta.clone()];

        let binding = TenantTableBinding::resolve((
            frozen_with_envelopes.seal_key.tenant,
            frozen_with_envelopes.seal_key.table.clone(),
        ))
        .unwrap();
        let (_scratch, encoded) = encode_for_test(
            &frozen_with_envelopes,
            &binding,
            frozen_with_envelopes.seal_key.tenant,
        );

        assert_eq!(encoded.append_metas.len(), 1);
        assert_eq!(encoded.append_metas[0].batch_id, meta.batch_id);
    }

    /// Gathers stored batches `range` of `frozen` as one sorted candidate.
    ///
    /// # Errors
    ///
    /// Returns whatever [`ParquetBatchEncoder::prepare_sorted_candidate`]
    /// refuses.
    ///
    /// # Panics
    ///
    /// Panics when the frozen tenant has no table binding.
    fn gather(
        frozen: &FrozenMemtable,
        layout: &PhysicalLayout,
        memory: &crate::resources::ScribeResources,
        range: std::ops::Range<usize>,
    ) -> Result<RecordBatch, ScribeError> {
        let tenant = frozen.seal_key.tenant;
        let binding =
            TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).expect("binding");
        let rows = frozen.batches[range.clone()]
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        let candidate = FileCandidate {
            start: range.start,
            end: range.end,
            rows,
        };
        ParquetBatchEncoder {
            frozen,
            binding: &binding,
            plan: staged_plan(tenant, Path::new("unused"), "unused", layout),
            memory: memory.clone(),
        }
        .prepare_sorted_candidate(candidate)
    }

    /// The former whole-payload path, kept only as the equivalence reference:
    /// concatenate every column of `batches`, then reorder each by the
    /// layout's sort.
    ///
    /// # Panics
    ///
    /// Panics when the batches do not concatenate or a sort key is absent.
    fn concatenated_reference(batches: &[RecordBatch], layout: &PhysicalLayout) -> RecordBatch {
        let batch = concat_batches(batches[0].schema_ref(), batches).expect("reference concat");
        let columns = sort_keys(batch.schema_ref(), layout)
            .expect("reference keys")
            .into_iter()
            .map(|(index, options)| SortColumn {
                values: Arc::clone(batch.column(index)),
                options: Some(options),
            })
            .collect::<Vec<_>>();
        let order = lexsort_to_indices(&columns, None).expect("reference order");
        RecordBatch::try_new(
            batch.schema(),
            batch
                .columns()
                .iter()
                .map(|column| arrow::compute::take(column, &order, None).expect("reference take"))
                .collect(),
        )
        .expect("reference batch")
    }

    /// A frozen member of four stored batches for the gathered-sort tests.
    ///
    /// The layout sorts `service` descending, `tag` ascending with nulls first,
    /// then `event_time`. Keys repeat within and across batches, both key
    /// columns hold nulls, event times straddle an hour boundary, and each row
    /// carries a distinct Variant object and integer list, so any tie broken
    /// differently or row taken from the wrong batch shows in the payload.
    ///
    /// # Panics
    ///
    /// Panics when the fixture does not assemble.
    fn gather_fixture() -> (FrozenMemtable, PhysicalLayout) {
        /// One fixture row's `service`, `tag`, and `event_time` keys.
        type FixtureKeys = (Option<&'static str>, Option<&'static str>, i64);

        let hour = 3_600_000_000_i64;
        let rows: [&[FixtureKeys]; 4] = [
            &[
                (Some("b"), None, hour),
                (None, Some("x"), 1),
                (Some("a"), Some("y"), hour - 1),
            ],
            &[(Some("b"), None, hour), (Some("b"), Some("x"), 1)],
            &[
                (None, None, 2),
                (Some("a"), Some("y"), hour - 1),
                (Some("c"), Some("x"), hour + 5),
            ],
            &[(Some("b"), Some("x"), 1)],
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new("service", DataType::Utf8, true),
            Field::new("tag", DataType::Utf8, true),
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            wyrd_types::variant::variant_field("v", true),
            Field::new(
                "items",
                DataType::List(Arc::new(Field::new_list_field(DataType::Int32, true))),
                true,
            ),
        ]));
        let mut ordinal = 0_i32;
        let batches = rows
            .iter()
            .map(|rows| {
                let json = rows
                    .iter()
                    .map(|_| {
                        ordinal += 1;
                        (ordinal % 3 != 0)
                            .then(|| format!(r#"{{"row":{ordinal},"n":{{"k":[{ordinal}]}}}}"#))
                    })
                    .collect::<Vec<_>>();
                let items = json
                    .iter()
                    .enumerate()
                    .map(|(at, value)| {
                        value.as_ref().map(|_| {
                            vec![Some(ordinal), None, Some(i32::try_from(at).expect("small"))]
                        })
                    })
                    .collect::<Vec<_>>();
                let json: arrow::array::ArrayRef = Arc::new(StringArray::from(json));
                let variant: arrow::array::ArrayRef =
                    parquet_variant_compute::json_to_variant(&json)
                        .expect("valid JSON")
                        .into();
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(StringArray::from(
                            rows.iter().map(|row| row.0).collect::<Vec<_>>(),
                        )),
                        Arc::new(StringArray::from(
                            rows.iter().map(|row| row.1).collect::<Vec<_>>(),
                        )),
                        Arc::new(
                            TimestampMicrosecondArray::from(
                                rows.iter().map(|row| row.2).collect::<Vec<_>>(),
                            )
                            .with_timezone("+00:00"),
                        ),
                        arrow::compute::cast(
                            &variant,
                            &wyrd_types::variant::variant_storage_type(),
                        )
                        .expect("Variant storage casts to the stored shape"),
                        Arc::new(arrow::array::ListArray::from_iter_primitive::<
                            arrow::datatypes::Int32Type,
                            _,
                            _,
                        >(items)),
                    ],
                )
                .expect("fixture batch")
            })
            .collect::<Vec<_>>();
        let layout = PhysicalLayout::resolve(
            "bifrost.bifrost.test",
            &schema,
            Some(&crate::tables::hourly_layout(
                "event_time",
                vec![
                    crate::tables::sort_desc("service"),
                    crate::tables::sort_asc_nulls_first("tag"),
                    crate::tables::sort_asc("event_time"),
                ],
                &[],
            )),
        )
        .expect("fixture layout");
        let mut frozen = frozen_from_batch(
            crate::test_support::day_partition(2026, 7, 14),
            DataTenantId::new_v7(),
            batches[0].clone(),
        );
        frozen.batches = batches.into();
        (frozen, layout)
    }

    /// Proves gathering payloads from the candidate's own stored batches emits
    /// exactly the rows, order, ties, nulls, and nested Variant and list
    /// values of the former concatenate-then-sort path, for a whole member
    /// and for candidates bounded on either side of a stored-batch boundary,
    /// and that the key order is the declared one.
    ///
    /// # Panics
    ///
    /// Panics when a gathered candidate differs from the reference or the key
    /// order is not the declared one.
    #[test]
    fn gathered_sort_matches_concatenated_reference() {
        let (frozen, layout) = gather_fixture();
        let memory = crate::resources::ScribeResources::for_test();
        for range in [0..4, 0..2, 1..3, 2..4, 3..4] {
            let gathered = gather(&frozen, &layout, &memory, range.clone()).expect("gathers");
            assert_eq!(
                gathered,
                concatenated_reference(&frozen.batches[range.clone()], &layout),
                "{range:?}"
            );
        }

        let whole = gather(&frozen, &layout, &memory, 0..4).expect("gathers");
        let text = |name: &str| {
            whole
                .column_by_name(name)
                .expect("key column")
                .as_string::<i32>()
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let times = whole
            .column_by_name("event_time")
            .expect("time column")
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("timestamps")
            .values()
            .to_vec();
        let hour = 3_600_000_000_i64;
        let keys = text("service")
            .into_iter()
            .zip(text("tag"))
            .zip(times)
            .map(|((service, tag), time)| (service, tag, time))
            .collect::<Vec<_>>();
        let some = |value: &str| Some(value.to_owned());
        assert_eq!(
            keys,
            [
                (some("c"), some("x"), hour + 5),
                (some("b"), None, hour),
                (some("b"), None, hour),
                (some("b"), some("x"), 1),
                (some("b"), some("x"), 1),
                (some("a"), some("y"), hour - 1),
                (some("a"), some("y"), hour - 1),
                (None, None, 2),
                (None, some("x"), 1),
            ]
        );
    }

    /// Proves a candidate's sort keys, positions, and gathered output are
    /// admitted against the shared root before anything is built: a root
    /// that can hold the output alone, sized from the column bytes the
    /// memtable recorded on append, refuses the candidate as retryable
    /// pressure, the same candidate gathers once the pressure clears, and
    /// gathering returns every working byte it held.
    ///
    /// # Panics
    ///
    /// Panics when the constrained candidate is admitted, the refusal is not
    /// `IngestBusy`, the relieved candidate fails, or working bytes leak.
    #[test]
    fn gathered_sort_respects_persistence_admission() {
        let (mut frozen, layout) = gather_fixture();
        frozen.statistics = frozen
            .batches
            .iter()
            .map(crate::scribe::memtable::batch_statistics)
            .collect();
        let memory = crate::resources::ScribeResources::for_test();
        let used = || {
            memory
                .snapshot()
                .expect("snapshot")
                .governed_memory_used_bytes
        };
        let baseline = used();
        let output = frozen
            .statistics
            .iter()
            .flat_map(|batch| &batch.column_statistics)
            .map(|column| *column.byte_size.get_value().expect("recorded size"))
            .sum::<usize>();
        let pressure = memory
            .try_reserve_maintenance(
                crate::scribe::memory::MemoryCategory::Persistence,
                memory.limit_bytes() - baseline - output,
            )
            .expect("the pressure fits the root");

        let refused = gather(&frozen, &layout, &memory, 0..4).expect_err("no room for the keys");
        assert!(
            matches!(refused, ScribeError::IngestBusy { .. }),
            "{refused:?}"
        );

        drop(pressure);
        assert_eq!(used(), baseline);
        let gathered = gather(&frozen, &layout, &memory, 0..4).expect("relieved");
        assert_eq!(gathered.num_rows(), 9);
        assert_eq!(used(), baseline, "gathering returns its working bytes");
    }

    #[test]
    fn sort_batch_uses_one_key_for_every_table() {
        let schema = Arc::new(Schema::new(vec![
            arrow::datatypes::Field::new("service", DataType::Utf8, false),
            arrow::datatypes::Field::new(
                "event_time",
                DataType::Timestamp(
                    arrow::datatypes::TimeUnit::Microsecond,
                    Some("+00:00".into()),
                ),
                false,
            ),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec!["c", "b", "a"])),
                Arc::new(TimestampMicrosecondArray::from(vec![3, 2, 1]).with_timezone("+00:00")),
            ],
        )
        .unwrap();

        let layout = crate::tables::hourly_test_layout(batch.schema().as_ref());
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_from_batch(
            crate::test_support::day_partition(2026, 7, 14),
            tenant,
            batch,
        );
        let sorted = gather(
            &frozen,
            &layout,
            &crate::resources::ScribeResources::for_test(),
            0..1,
        )
        .unwrap();
        let services = sorted
            .column_by_name("service")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let times = sorted
            .column_by_name("event_time")
            .unwrap()
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        assert_eq!((services.value(0), times.value(0)), ("a", 1));
        assert_eq!((services.value(1), times.value(1)), ("b", 2));
        assert_eq!((services.value(2), times.value(2)), ("c", 3));
    }

    /// A real sealed file decodes every row back exactly as written, in
    /// order, from the bytes on disk rather than the builder that produced it.
    #[test]
    fn sealed_file_decodes_every_row_as_written() {
        let tenant = DataTenantId::new_v7();
        let rows = 4_096;
        let timestamps: Vec<i64> = (0..rows).map(|row| 1_767_312_000_000_000 + row).collect();
        let frozen = build_test_frozen(
            crate::test_support::day_partition(2026, 7, 14),
            tenant,
            vec!["api"; usize::try_from(rows).expect("row count fits usize")],
            timestamps.clone(),
        );
        let binding =
            TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).expect("binding");
        let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);

        let artifact = encoded
            .artifacts
            .as_slice()
            .first()
            .expect("seal produced one artifact");
        let batches = read_sealed(artifact.local_file().expect("local artifact"));
        let decoded_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(
            decoded_rows,
            usize::try_from(rows).expect("row count fits usize")
        );
        let mut decoded_times = Vec::with_capacity(decoded_rows);
        for batch in &batches {
            let column = batch
                .column_by_name("event_time")
                .expect("decoded event-time column")
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .expect("decoded event-time is microsecond timestamps");
            decoded_times.extend(column.values().iter().copied());
        }
        assert_eq!(decoded_times, timestamps);
    }

    #[test]
    fn tenant_binding_mismatch_fails_before_encoding() {
        let seal_tenant = DataTenantId::new_v7();
        let binding_tenant = DataTenantId::new_v7();
        let frozen = build_test_frozen(
            crate::test_support::day_partition(2026, 7, 14),
            seal_tenant,
            vec!["api"],
            vec![1],
        );
        let binding =
            TenantTableBinding::resolve((binding_tenant, frozen.seal_key.table.clone())).unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let error = encode_batch(
            &frozen,
            &binding,
            staged_plan(seal_tenant, scratch.path(), "object", &layout),
            crate::resources::ScribeResources::for_test(),
        )
        .unwrap_err();
        assert!(
            matches!(error, ScribeError::Internal { detail } if detail.contains("binding mismatch"))
        );
    }

    /// One staged run of `rows` Variant values parsed from `json`, one per row.
    ///
    /// Event times start at `first_timestamp`, so runs merge in order.
    fn variant_run(first_timestamp: i64, json: &[&str]) -> RecordBatch {
        let json: arrow::array::ArrayRef = Arc::new(StringArray::from(json.to_vec()));
        let variant: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&json)
            .expect("valid JSON")
            .into();
        let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage casts to the stored shape");
        let rows = i64::try_from(json.len()).expect("test row count fits i64");
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                    false,
                ),
                wyrd_types::variant::variant_field("v", true),
            ])),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values(
                        first_timestamp..first_timestamp + rows,
                    )
                    .with_timezone("+00:00"),
                ),
                variant,
            ],
        )
        .expect("variant run")
    }

    /// The shredded `typed_value` field names of column `v` in one sealed
    /// artifact's physical layout, sorted, and its JSON values.
    fn read_variant_artifact(path: &Path) -> (Vec<String>, Vec<String>) {
        let mut shredded = Vec::<String>::new();
        for (field, _) in sealed(path)
            .footer()
            .compressed_field_sizes()
            .expect("the footer attributes field sizes")
            .iter()
        {
            if let ["v", name, "typed_value"] =
                crate::vortex::evidence::field_names(field).as_slice()
                && !shredded.iter().any(|known| known == name)
            {
                shredded.push((*name).to_owned());
            }
        }
        shredded.sort_unstable();
        let batches = read_sealed(path);
        let batch = concat_batches(&batches[0].schema(), &batches).expect("artifact batch");
        let column = batch.column_by_name("v").expect("variant column");
        let variant = parquet_variant_compute::VariantArray::try_new(column.as_ref())
            .expect("variant storage");
        let logical: arrow::array::ArrayRef = parquet_variant_compute::unshred_variant(&variant)
            .expect("unshred")
            .into();
        let json = parquet_variant_compute::variant_to_json(&logical).expect("variant JSON");
        (
            shredded,
            json.iter()
                .map(|value| value.expect("non-null").to_owned())
                .collect(),
        )
    }

    /// The claim plan these tests seal under for `tenant`, with a target no test reaches.
    fn claim_plan<'a>(
        scratch: &'a Path,
        layout: &'a PhysicalLayout,
        tenant: DataTenantId,
    ) -> ArtifactPlan<'a> {
        ArtifactPlan {
            destination: ArtifactDestination::Local(scratch),
            object_base: "s3://bucket/table/day=2026-07-14/scribe-claim-0",
            layout,
            first_ordinal: 0,
            target_object_bytes: u64::MAX,
            tenant,
            table_version: TableVersion::INITIAL,
            partition: &STAGED_PARTITION,
            member_facts: None,
        }
    }

    /// Encodes `batch` as one recovery-stage run and returns its scratch and artifact paths.
    fn recovery_run(
        batch: &RecordBatch,
        tenant: DataTenantId,
    ) -> (tempfile::TempDir, Vec<PathBuf>) {
        let binding = TenantTableBinding::resolve((
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "events"),
        ))
        .expect("tenant binding");
        let frozen = FrozenMemtable {
            seal_id: 0,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "events"),
                crate::test_support::day_partition(2026, 7, 14),
            ),
            shard_id: 0,
            schema: batch.schema(),
            batches: vec![batch.clone()].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        };
        let (scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
        let paths = encoded
            .artifacts
            .iter()
            .map(|artifact| artifact.local_path.clone().expect("local artifact"))
            .collect();
        (scratch, paths)
    }

    /// Samples the claim over `runs` and encodes their rows into final objects.
    fn encode_sampled_claim(
        runs: &[PathBuf],
        batches: &[RecordBatch],
        scratch: &Path,
        tenant: DataTenantId,
    ) -> BoundedParquetArtifactSet {
        let schema = batches[0].schema();
        let claim =
            crate::scribe::assembly::StagingClaimId::from_hex(&"07".repeat(32)).expect("claim id");
        let variant_layout =
            crate::scribe::claim_sample::ClaimVariantSample::new(claim, runs, tenant, &schema)
                .layout(&crate::resources::ScribeResources::for_test())
                .expect("claim sample");
        let layout = crate::tables::hourly_test_layout(schema.as_ref());
        encode_ordered_claim(
            claim_plan(scratch, &layout, tenant),
            &crate::resources::ScribeResources::for_test(),
            variant_layout,
            schema,
            batches.iter().cloned().map(Ok),
        )
        .expect("claim encodes")
        .0
    }

    /// Recovery-stage runs stay unshredded; the final object takes the claim's sampled layout.
    ///
    /// The two runs hold values that alone would shred different fields (`a`
    /// only, `b` only). Each run's `encode_batch` artifact has no
    /// `typed_value`, so the runs merge under one exact schema; the claim
    /// sample over both runs shreds `a` and `b`, and the final object reads
    /// back every value unchanged.
    #[test]
    fn recovery_runs_are_unshredded_and_the_claim_sample_shreds() {
        let tenant = DataTenantId::new_v7();
        let first = variant_run(1, &[r#"{"a":1}"#, r#"{"a":2}"#]);
        let second = variant_run(3, &[r#"{"b":"x"}"#, r#"{"b":"y"}"#]);
        let (_first_scratch, mut runs) = recovery_run(&first, tenant);
        let (_second_scratch, second_runs) = recovery_run(&second, tenant);
        runs.extend(second_runs);
        for run in &runs {
            let (shredded, _) = read_variant_artifact(run);
            assert!(shredded.is_empty(), "a recovery run is never shredded");
        }

        let scratch = tempfile::tempdir().expect("claim scratch");
        let artifacts = encode_sampled_claim(&runs, &[first, second], scratch.path(), tenant);
        assert_eq!(artifacts.len(), 1, "one final hot object");
        let (shredded, values) =
            read_variant_artifact(artifacts[0].local_file().expect("local artifact"));
        assert_eq!(shredded, ["a", "b"]);
        assert_eq!(
            values,
            [r#"{"a":1}"#, r#"{"a":2}"#, r#"{"b":"x"}"#, r#"{"b":"y"}"#]
        );
    }

    /// Re-running the same claim picks the same sample and writes byte-identical objects.
    #[test]
    fn rerun_claim_writes_byte_identical_objects() {
        let tenant = DataTenantId::new_v7();
        let json: Vec<String> = (0..5_000)
            .map(|row| match row % 3 {
                0 => format!(r#"{{"a":{row}}}"#),
                1 => format!(r#"{{"b":"{row}","c":{row}}}"#),
                _ => format!(r#"{{"a":"{row}"}}"#),
            })
            .collect();
        let json: Vec<&str> = json.iter().map(String::as_str).collect();
        let batch = variant_run(1, &json);
        let (_run_scratch, runs) = recovery_run(&batch, tenant);

        let checksums = || {
            let scratch = tempfile::tempdir().expect("claim scratch");
            encode_sampled_claim(&runs, std::slice::from_ref(&batch), scratch.path(), tenant)
                .iter()
                .map(|artifact| artifact.checksum.clone())
                .collect::<Vec<_>>()
        };
        let first = checksums();
        assert!(!first.is_empty());
        assert_eq!(first, checksums(), "a re-run claim writes the same bytes");
    }

    /// Final objects record the residual-share metric; recovery runs do not.
    #[test]
    fn final_objects_record_residual_share_and_recovery_runs_do_not() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        let tenant = DataTenantId::new_v7();
        let batch = variant_run(1, &[r#"{"a":1}"#, r#"{"a":2}"#]);
        metrics::with_local_recorder(&recorder, || {
            let (_run_scratch, runs) = recovery_run(&batch, tenant);
            assert!(
                !recorder
                    .snapshot()
                    .contains_family("bifrost_variant_residual_share"),
                "a recovery run is not measured"
            );
            let scratch = tempfile::tempdir().expect("claim scratch");
            encode_sampled_claim(&runs, std::slice::from_ref(&batch), scratch.path(), tenant);
        });
        let snapshot = recorder.snapshot();
        let samples: Vec<_> = snapshot
            .histograms
            .iter()
            .filter(|(series, _)| series.contains("bifrost_variant_residual_share"))
            .collect();
        assert_eq!(samples.len(), 1, "one writer series: {samples:?}");
        assert!(samples[0].0.contains("scribe"), "{samples:?}");
        assert_eq!(samples[0].1.count, 1, "one final object");
    }

    /// Writes `batch` as one staged run in `layout` and returns the run's path.
    fn staged_run(
        batch: &RecordBatch,
        layout: VariantLayout,
        scratch: &Path,
        tenant: DataTenantId,
    ) -> PathBuf {
        let logical = batch.schema();
        let physical_layout = crate::tables::hourly_test_layout(logical.as_ref());
        let native = layout
            .shred(batch)
            .expect("native input in the run's layout");
        let mut writer = RollingArtifactWriter::new(
            claim_plan(scratch, &physical_layout, tenant),
            VariantPlan::Staged { logical },
            &crate::resources::ScribeResources::for_test(),
        );
        writer
            .append_ordered_batch(&native)
            .expect("native input writes as is");
        let (artifacts, _) = writer.finish().expect("staged run seals");
        artifacts[0].local_path.clone().expect("local artifact")
    }

    /// Runs staged in different Variant layouts merge into one claim whose
    /// fresh sample still finds a key one run kept only in its residual.
    ///
    /// The first run is unshredded. The second is staged in a layout that
    /// shreds only `a`, so its `b` values live in the residual `value`. The
    /// claim merge accepts the layout difference after its footer names the
    /// claim's logical schema and tenant, reconstructs complete values, and the
    /// claim sample shreds both `a` and `b`; every value round-trips. A run
    /// whose footer names another tenant is refused before any row is merged.
    #[test]
    fn mixed_staged_layouts_preserve_values_and_fresh_discovery() {
        let tenant = DataTenantId::new_v7();
        let scratch = tempfile::tempdir().expect("run scratch");
        let first = variant_run(1, &[r#"{"a":1}"#, r#"{"a":2}"#]);
        let second = variant_run(3, &[r#"{"a":3,"b":"x"}"#, r#"{"b":"y"}"#]);
        let schema = first.schema();
        let claim =
            crate::scribe::assembly::StagingClaimId::from_hex(&"07".repeat(32)).expect("claim id");
        let a_only_dir = scratch.path().join("a-only");
        std::fs::create_dir_all(&a_only_dir).expect("layout scratch");
        let a_only_run = staged_run(&first, VariantLayout::default(), &a_only_dir, tenant);
        let a_only = crate::scribe::claim_sample::ClaimVariantSample::new(
            claim,
            std::slice::from_ref(&a_only_run),
            tenant,
            &schema,
        )
        .layout(&crate::resources::ScribeResources::for_test())
        .expect("a-only layout");
        assert!(!a_only.is_unshredded(), "the a-only sample shreds `a`");

        let runs_dir = scratch.path().join("runs");
        std::fs::create_dir_all(&runs_dir).expect("run scratch");
        let first_dir = runs_dir.join("first");
        let second_dir = runs_dir.join("second");
        std::fs::create_dir_all(&first_dir).expect("first scratch");
        std::fs::create_dir_all(&second_dir).expect("second scratch");
        let runs = vec![
            staged_run(&first, VariantLayout::default(), &first_dir, tenant),
            staged_run(&second, a_only.clone(), &second_dir, tenant),
        ];
        let (shredded, values) = read_variant_artifact(&runs[1]);
        assert_eq!(
            shredded,
            ["a"],
            "the staged run keeps its generation's layout"
        );
        assert_eq!(values, [r#"{"a":3,"b":"x"}"#, r#"{"b":"y"}"#]);

        let fresh =
            crate::scribe::claim_sample::ClaimVariantSample::new(claim, &runs, tenant, &schema)
                .layout(&crate::resources::ScribeResources::for_test())
                .expect("claim sample over mixed layouts");
        let layout = crate::tables::hourly_test_layout(schema.as_ref());
        let merge = crate::scribe::claim_merge::StagedRunMerge::open(
            &runs,
            Arc::clone(&schema),
            fresh.clone(),
            tenant,
            &layout,
            1,
            &crate::resources::ScribeResources::for_test(),
        )
        .expect("a layout difference merges after logical and tenant checks");
        let claim_scratch = tempfile::tempdir().expect("claim scratch");
        let (artifacts, _) = encode_ordered_claim(
            claim_plan(claim_scratch.path(), &layout, tenant),
            &crate::resources::ScribeResources::for_test(),
            fresh,
            Arc::clone(&schema),
            merge,
        )
        .expect("claim encodes");
        let (shredded, values) =
            read_variant_artifact(artifacts[0].local_file().expect("local artifact"));
        assert_eq!(
            shredded,
            ["a", "b"],
            "a key found only in a residual is discoverable"
        );
        assert_eq!(
            values,
            [
                r#"{"a":1}"#,
                r#"{"a":2}"#,
                r#"{"a":3,"b":"x"}"#,
                r#"{"b":"y"}"#
            ]
        );

        let refusal = crate::scribe::claim_merge::StagedRunMerge::open(
            &runs,
            schema,
            VariantLayout::default(),
            DataTenantId::new_v7(),
            &layout,
            1,
            &crate::resources::ScribeResources::for_test(),
        )
        .expect_err("another tenant's shredded run is refused");
        assert!(
            refusal.to_string().contains("tenant"),
            "the refusal names the tenant: {refusal}"
        );
    }

    /// Identity of the claim the layout-reuse tests sample and assemble.
    fn reuse_claim() -> crate::scribe::assembly::StagingClaimId {
        crate::scribe::assembly::StagingClaimId::from_hex(&"07".repeat(32)).expect("claim id")
    }

    /// Variant documents whose `a` is mostly typed, and whose residual holds
    /// `b`, a nested list, a mixed-type `a`, JSON nulls and arrays.
    fn reuse_documents(rows: usize, offset: usize) -> Vec<String> {
        (offset..offset + rows)
            .map(|row| match row % 5 {
                0 => format!(r#"{{"a":{row},"b":"x{row}"}}"#),
                1 => format!(r#"{{"a":{row},"c":{{"d":[1,{row}]}},"b":"y"}}"#),
                2 => r#"{"a":"text","b":null}"#.to_owned(),
                3 => "null".to_owned(),
                _ => format!(r#"[{row},{{"b":1}}]"#),
            })
            .collect()
    }

    /// A run of `documents` whose event times start at `first_timestamp`.
    fn reuse_run(first_timestamp: i64, documents: &[String]) -> RecordBatch {
        let json: Vec<&str> = documents.iter().map(String::as_str).collect();
        variant_run(first_timestamp, &json)
    }

    /// Which rows of a one-run, one-stratum claim over `logical` the claim sample keeps.
    fn kept_rows(logical: &RecordBatch) -> Vec<bool> {
        use iceberg::writer::file_writer::variant_shredding::VariantSampler;

        let mut seed = [0_u8; 8];
        seed.copy_from_slice(&reuse_claim().as_bytes()[..8]);
        let mut probe = VariantSampler::new(
            &logical.schema(),
            crate::parquet::BIFROST_VARIANT_SHREDDING,
            u64::from_le_bytes(seed),
            &[logical.num_rows()],
        );
        (0..logical.num_rows())
            .map(|row| {
                let before = probe.sampled_rows();
                probe
                    .offer(&logical.slice(row, 1), &[0], row as u64)
                    .expect("probe offer");
                probe.sampled_rows() > before
            })
            .collect()
    }

    /// `physical` with the residual bytes of every row not `kept` replaced by an invalid Variant.
    ///
    /// Reconstructing any such row fails, so a step that succeeds on the
    /// result never reconstructed a row outside `kept`.
    fn poison_unkept(physical: &RecordBatch, kept: &[bool]) -> RecordBatch {
        const INVALID_VARIANT: &[u8] = &[0xFF];
        let index = physical.schema().index_of("v").expect("variant column");
        let storage = physical.column(index).as_struct();
        let residual = storage.column_by_name("value").expect("residual value");
        let residual_type = residual.data_type().clone();
        let residual = arrow::compute::cast(residual, &DataType::Binary).expect("residual bytes");
        let residual = residual.as_binary::<i32>();
        let poisoned: arrow::array::BinaryArray = (0..physical.num_rows())
            .map(|row| {
                residual.is_valid(row).then(|| {
                    if kept[row] {
                        residual.value(row)
                    } else {
                        INVALID_VARIANT
                    }
                })
            })
            .collect();
        let children = storage
            .fields()
            .iter()
            .zip(storage.columns())
            .map(|(field, child)| {
                if field.name() == "value" {
                    arrow::compute::cast(&poisoned, &residual_type).expect("residual type")
                } else {
                    Arc::clone(child)
                }
            })
            .collect();
        let storage = arrow::array::StructArray::new(
            storage.fields().clone(),
            children,
            storage.nulls().cloned(),
        );
        let mut columns = physical.columns().to_vec();
        columns[index] = Arc::new(storage);
        RecordBatch::try_new(physical.schema(), columns).expect("poisoned run")
    }

    /// Writes an already physical `batch` of `logical` as one staged run under `dir`.
    fn physical_run(
        batch: &RecordBatch,
        logical: &Arc<Schema>,
        dir: &Path,
        tenant: DataTenantId,
    ) -> PathBuf {
        std::fs::create_dir_all(dir).expect("run scratch");
        let sort_layout = crate::tables::hourly_test_layout(logical.as_ref());
        let mut writer = RollingArtifactWriter::new(
            claim_plan(dir, &sort_layout, tenant),
            VariantPlan::Staged {
                logical: Arc::clone(logical),
            },
            &crate::resources::ScribeResources::for_test(),
        );
        writer.append_ordered_batch(batch).expect("physical run");
        let (artifacts, _) = writer.finish().expect("physical run seals");
        artifacts[0].local_path.clone().expect("local artifact")
    }

    /// The layout the reuse claim's sample selects over `runs`.
    fn sampled_layout(
        tenant: DataTenantId,
        runs: &[PathBuf],
        logical: &Arc<Schema>,
    ) -> VariantLayout {
        crate::scribe::claim_sample::ClaimVariantSample::new(reuse_claim(), runs, tenant, logical)
            .layout(&crate::resources::ScribeResources::for_test())
            .expect("claim sample")
    }

    /// Samples, merges and encodes `runs` as the reuse claim, returning the
    /// objects, the selected layout and the rows the merge converted.
    fn assemble_reuse_claim(
        runs: &[PathBuf],
        logical: &Arc<Schema>,
        scratch: &Path,
        tenant: DataTenantId,
    ) -> (BoundedParquetArtifactSet, VariantLayout, usize) {
        try_assemble_reuse_claim(
            runs,
            logical,
            scratch,
            tenant,
            &crate::resources::ScribeResources::for_test(),
        )
        .expect("claim assembles")
    }

    /// [`assemble_reuse_claim`] charging the sample, merge and writer to `memory`.
    fn try_assemble_reuse_claim(
        runs: &[PathBuf],
        logical: &Arc<Schema>,
        scratch: &Path,
        tenant: DataTenantId,
        memory: &crate::resources::ScribeResources,
    ) -> Result<(BoundedParquetArtifactSet, VariantLayout, usize), ScribeError> {
        std::fs::create_dir_all(scratch).expect("claim scratch");
        let variant_layout = crate::scribe::claim_sample::ClaimVariantSample::new(
            reuse_claim(),
            runs,
            tenant,
            logical,
        )
        .layout(memory)?;
        let sort_layout = crate::tables::hourly_test_layout(logical.as_ref());
        let mut merge = crate::scribe::claim_merge::StagedRunMerge::open(
            runs,
            Arc::clone(logical),
            variant_layout.clone(),
            tenant,
            &sort_layout,
            crate::scribe::claim_assembly::MERGE_BATCH_ROWS,
            memory,
        )?;
        let (artifacts, _) = encode_ordered_claim(
            claim_plan(scratch, &sort_layout, tenant),
            memory,
            variant_layout.clone(),
            Arc::clone(logical),
            &mut merge,
        )?;
        Ok((artifacts, variant_layout, merge.converted_rows()))
    }

    /// The field names `layout` shreds in column `v` of `logical`, sorted.
    fn shredded_names(layout: &VariantLayout, logical: &Arc<Schema>) -> Vec<String> {
        let physical = layout.physical_schema(logical).expect("physical schema");
        let DataType::Struct(storage) = physical.field_with_name("v").expect("v").data_type()
        else {
            return Vec::new();
        };
        match storage
            .find("typed_value")
            .map(|(_, field)| field.data_type())
        {
            Some(DataType::Struct(fields)) => {
                let mut names = fields.iter().map(|f| f.name().clone()).collect::<Vec<_>>();
                names.sort_unstable();
                names
            }
            _ => Vec::new(),
        }
    }

    /// A claim of wide rows converting one run holds only what it reserves.
    ///
    /// Two runs of 64 KiB payload rows, one staged in the claim's layout and
    /// one in another, are sampled, merged and encoded under a 40 MiB root.
    /// Every decoded, converted and buffered batch is byte-shaped and
    /// reserved before it is built, so the claim fits; 4 MiB of headroom
    /// refuses it as busy without leaking a reservation, and two claims run
    /// concurrently under one root both finish and release everything.
    #[test]
    fn claim_conversion_overlap_stays_within_reserved_bytes() {
        let tenant = DataTenantId::new_v7();
        let scratch = tempfile::tempdir().expect("claim scratch");
        let root = scratch.path();
        let payload = "x".repeat(64 * 1024);
        let wide = |offset: usize| {
            (offset..offset + 320)
                .map(|row| format!(r#"{{"a":{row},"p":"{payload}"}}"#))
                .collect::<Vec<_>>()
        };
        let first = reuse_run(0, &wide(0));
        let second = reuse_run(160, &wide(320));
        let schema = first.schema();
        let selected = sampled_layout(
            tenant,
            &[
                physical_run(&first, &schema, &root.join("cold-0"), tenant),
                physical_run(&second, &schema, &root.join("cold-1"), tenant),
            ],
            &schema,
        );
        let other = sampled_layout(
            tenant,
            &[physical_run(
                &variant_run(1, &[r#"{"a":1}"#; 64]),
                &schema,
                &root.join("a-only"),
                tenant,
            )],
            &schema,
        );
        assert_ne!(selected, other);
        let runs = vec![
            physical_run(
                &selected.shred(&first).expect("selected layout"),
                &schema,
                &root.join("matching"),
                tenant,
            ),
            physical_run(
                &other.shred(&second).expect("other layout"),
                &schema,
                &root.join("converting"),
                tenant,
            ),
        ];
        let resources = |limit: usize| {
            crate::resources::BifrostRuntimeResources::composed_for_test(
                limit,
                512 * 1024 * 1024,
                [crate::resources::BifrostRole::Scribe],
            )
            .scribe()
            .expect("Scribe capability")
        };
        let used = |memory: &crate::resources::ScribeResources| {
            memory.memory_snapshot().scribe_total_bytes
        };

        let memory = resources(40 * 1024 * 1024);
        let baseline = used(&memory);
        let (artifacts, layout, converted) =
            try_assemble_reuse_claim(&runs, &schema, &root.join("fits"), tenant, &memory)
                .expect("a byte-shaped claim fits its reservation");
        assert_eq!(layout, selected);
        assert_eq!(converted, 320, "only the converting run is converted");
        assert_eq!(
            artifacts
                .iter()
                .map(|artifact| artifact.row_count)
                .sum::<usize>(),
            640
        );
        assert_eq!(used(&memory), baseline, "a finished claim holds nothing");

        let occupied = memory
            .try_reserve_maintenance(
                crate::scribe::memory::MemoryCategory::Persistence,
                36 * 1024 * 1024,
            )
            .expect("another owner occupies the root");
        let refusal =
            try_assemble_reuse_claim(&runs, &schema, &root.join("tight"), tenant, &memory)
                .expect_err("headroom smaller than one batch refuses the claim");
        assert!(
            matches!(refusal, ScribeError::IngestBusy { .. }),
            "the refusal is retryable: {refusal}"
        );
        drop(occupied);
        assert_eq!(used(&memory), baseline, "a refused claim holds nothing");

        let shared = resources(80 * 1024 * 1024);
        let baseline = used(&shared);
        std::thread::scope(|scope| {
            let claims: Vec<_> = ["concurrent-0", "concurrent-1"]
                .into_iter()
                .map(|name| {
                    let (runs, schema, shared) = (&runs, &schema, &shared);
                    scope.spawn(move || {
                        try_assemble_reuse_claim(runs, schema, &root.join(name), tenant, shared)
                    })
                })
                .collect();
            for claim in claims {
                claim
                    .join()
                    .expect("claim thread")
                    .expect("concurrent claims fit one root");
            }
        });
        assert_eq!(
            used(&shared),
            baseline,
            "concurrent claims release everything"
        );
    }

    /// The claim sample reconstructs only the observations it keeps.
    ///
    /// A learned run shreds `a`, so `b`, a nested list, mixed `a` types, null
    /// Variants and JSON nulls live in its residual. Every row the claim's
    /// seeded sample does not keep has its residual bytes replaced with an
    /// invalid Variant, so reconstructing any unsampled row fails. The learned
    /// run must still sample to exactly the layout the same rows sample to
    /// cold, which includes the residual-only `b`.
    #[test]
    fn claim_sampling_reconstructs_only_selected_observations() {
        let tenant = DataTenantId::new_v7();
        let logical = reuse_run(1, &reuse_documents(20_000, 0));
        let schema = logical.schema();
        let kept = kept_rows(&logical);
        let sampled = kept.iter().filter(|kept| **kept).count();
        assert!(
            sampled > 0 && sampled < logical.num_rows() / 2,
            "the sample keeps {sampled} of {} rows",
            logical.num_rows()
        );

        let scratch = tempfile::tempdir().expect("run scratch");
        let cold_run = physical_run(&logical, &schema, &scratch.path().join("cold"), tenant);
        let cold = sampled_layout(tenant, std::slice::from_ref(&cold_run), &schema);
        assert!(
            shredded_names(&cold, &schema).contains(&"b".to_owned()),
            "the cold sample shreds `b`"
        );

        let a_only_run = physical_run(
            &variant_run(1, &[r#"{"a":1}"#; 64]),
            &schema,
            &scratch.path().join("a-only"),
            tenant,
        );
        let learned = sampled_layout(tenant, std::slice::from_ref(&a_only_run), &schema);
        assert_eq!(shredded_names(&learned, &schema), ["a"]);
        let poisoned = poison_unkept(&learned.shred(&logical).expect("learned layout"), &kept);
        assert!(
            crate::schema::logical_batch(&poisoned, &schema).is_err(),
            "reconstructing an unsampled row fails"
        );
        let warm_run = physical_run(&poisoned, &schema, &scratch.path().join("learned"), tenant);
        assert_eq!(
            sampled_layout(tenant, std::slice::from_ref(&warm_run), &schema),
            cold,
            "a learned run samples the same rows and layout as a cold one, reconstructing only those rows"
        );
    }

    /// Runs staged in the claim's selected layout reach its objects as stored.
    ///
    /// Cold runs choose the claim's layout. The same rows staged in that
    /// layout select it again, convert no row, and publish objects
    /// byte-identical to the cold claim's, with the same footer identity,
    /// values and order; a retry writes the same bytes. A claim mixing a
    /// matching run with one staged in another layout converts only the
    /// mismatched run's rows and still publishes the same bytes. A matching run
    /// whose unsampled residuals are invalid Variants still publishes, so
    /// neither the merge nor the writer reconstructs or reshreds its rows.
    #[test]
    fn matching_layouts_publish_without_variant_roundtrip() {
        let tenant = DataTenantId::new_v7();
        let scratch = tempfile::tempdir().expect("claim scratch");
        let root = scratch.path();
        let first = reuse_run(0, &reuse_documents(3_000, 0));
        let second = reuse_run(1_500, &reuse_documents(3_000, 3_000));
        let schema = first.schema();
        let cold_runs = vec![
            physical_run(&first, &schema, &root.join("cold-0"), tenant),
            physical_run(&second, &schema, &root.join("cold-1"), tenant),
        ];
        let (cold, selected, converted) =
            assemble_reuse_claim(&cold_runs, &schema, &root.join("cold"), tenant);
        assert!(!selected.is_unshredded(), "the claim shreds `v`");
        assert_eq!(
            converted, 6_000,
            "cold runs are converted to the selected layout"
        );
        let checksums = |artifacts: &BoundedParquetArtifactSet| {
            artifacts
                .iter()
                .map(|artifact| artifact.checksum.clone())
                .collect::<Vec<_>>()
        };
        let (shredded, values) =
            read_variant_artifact(cold[0].local_file().expect("local artifact"));
        assert_eq!(shredded, shredded_names(&selected, &schema));
        assert_eq!(values.len(), 6_000);
        assert_eq!(
            cold[0].schema_fingerprint,
            hex::encode(crate::schema::SchemaFingerprint::from_arrow_schema_exact(&schema).0),
            "the footer names the logical schema"
        );

        let shred = |batch: &RecordBatch, layout: &VariantLayout| {
            layout.shred(batch).expect("staged layout")
        };
        let learned_runs = vec![
            physical_run(
                &shred(&first, &selected),
                &schema,
                &root.join("learned-0"),
                tenant,
            ),
            physical_run(
                &shred(&second, &selected),
                &schema,
                &root.join("learned-1"),
                tenant,
            ),
        ];
        let (learned, layout, converted) =
            assemble_reuse_claim(&learned_runs, &schema, &root.join("learned"), tenant);
        assert_eq!(
            layout, selected,
            "the fresh sample selects the staged layout"
        );
        assert_eq!(converted, 0, "matching runs are not converted");
        assert_eq!(
            checksums(&learned),
            checksums(&cold),
            "matching runs publish the same bytes"
        );
        let (retry, _, _) =
            assemble_reuse_claim(&learned_runs, &schema, &root.join("retry"), tenant);
        assert_eq!(
            checksums(&retry),
            checksums(&learned),
            "a retry writes the same bytes"
        );

        let a_only = sampled_layout(
            tenant,
            &[physical_run(
                &variant_run(1, &[r#"{"a":1}"#; 64]),
                &schema,
                &root.join("a-only"),
                tenant,
            )],
            &schema,
        );
        assert_ne!(a_only, selected);
        let mixed_runs = vec![
            learned_runs[0].clone(),
            physical_run(
                &shred(&second, &a_only),
                &schema,
                &root.join("mixed-1"),
                tenant,
            ),
        ];
        let (mixed, layout, converted) =
            assemble_reuse_claim(&mixed_runs, &schema, &root.join("mixed"), tenant);
        assert_eq!(layout, selected);
        assert_eq!(converted, 3_000, "only the mismatched run is converted");
        assert_eq!(
            checksums(&mixed),
            checksums(&cold),
            "a mixed claim publishes the same bytes"
        );

        let alone = sampled_layout(tenant, &cold_runs[..1], &schema);
        let poisoned = poison_unkept(&shred(&first, &alone), &kept_rows(&first));
        let poisoned_run = physical_run(&poisoned, &schema, &root.join("poisoned"), tenant);
        let (published, layout, converted) = assemble_reuse_claim(
            std::slice::from_ref(&poisoned_run),
            &schema,
            &root.join("poisoned-claim"),
            tenant,
        );
        assert_eq!(layout, alone, "the run's own layout is selected again");
        assert_eq!(
            converted, 0,
            "a matching run is published without reconstruction"
        );
        assert_eq!(published[0].row_count, 3_000);
    }

    /// A sealed object's bounds are read from the table's own time column, and
    /// a nanosecond column narrows to the microsecond interval containing it.
    ///
    /// The fixture also carries an unrelated earlier timestamp, so a reader
    /// keyed on any other column would report the wrong interval.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot be encoded or the bounds are not the
    /// floored minimum and ceiled maximum of `start_time_unix_nano`.
    #[test]
    fn sealed_bounds_read_the_time_column() {
        let time_column = "start_time_unix_nano";
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                time_column,
                DataType::Timestamp(TimeUnit::Nanosecond, Some("+00:00".into())),
                false,
            ),
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    arrow::array::TimestampNanosecondArray::from(vec![1_500_i64, 7_001])
                        .with_timezone("+00:00"),
                ),
                Arc::new(TimestampMicrosecondArray::from(vec![0_i64, 0]).with_timezone("+00:00")),
            ],
        )
        .expect("time-column fixture");
        let tenant = DataTenantId::new_v7();
        let scratch = tempfile::tempdir().expect("bounds scratch");
        let path = scratch.path().join("t.vortex");
        std::fs::write(
            &path,
            crate::vortex::tests::write_sealed(&batch, &[], tenant),
        )
        .expect("sealed fixture");
        let file_size = std::fs::metadata(&path).expect("fixture size").len();
        let evidence = inspect_sealed_artifact(
            sealed(&path).footer(),
            schema.as_ref(),
            "t.vortex",
            time_column,
            2,
            file_size,
        )
        .expect("the time column carries exact bounds");
        let [stats] = evidence.row_group_stats.as_slice() else {
            panic!("one statistic per sealed object");
        };
        assert_eq!(stats.row_count, 2);
        assert_eq!(stats.min_event_time, Some(1));
        assert_eq!(stats.max_event_time, Some(8));
    }

    /// Already-ordered single-object flushes stream batches directly without
    /// running `lexsort_to_indices` or `interleave_record_batch`, preserving
    /// exact row count and values, while out-of-order batches still sort and
    /// mismatched tenant bindings are refused.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup, encoding, decoding, order classification, or
    /// tenant mismatch assertions fail.
    #[test]
    fn unsorted_single_object_flush_preserves_order_and_values() {
        let tenant = DataTenantId::new_v7();
        let day = crate::test_support::day_partition(2026, 7, 14);
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            Field::new("label", DataType::Utf8, false),
        ]));
        let first = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(vec![100_i64, 100]).with_timezone("+00:00"),
                ),
                Arc::new(StringArray::from(vec!["first-a", "first-b"])),
            ],
        )
        .expect("first batch");
        let second = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(vec![200_i64, 200]).with_timezone("+00:00"),
                ),
                Arc::new(StringArray::from(vec!["second-a", "second-b"])),
            ],
        )
        .expect("second batch");
        let frozen = FrozenMemtable {
            seal_id: 7,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "unsorted_hits"),
                day,
            ),
            shard_id: 0,
            schema: Arc::clone(&schema),
            batches: vec![first, second].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes: 0,
            charge: Arc::default(),
        };
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let layout = PhysicalLayout::resolve("unsorted_hits", schema.as_ref(), None)
            .expect("default layout");
        let keys = sort_keys(schema.as_ref(), &layout).expect("sort keys");
        assert_eq!(
            classify_batch_order(&frozen.batches, &keys),
            BatchSortOrder::ReverseBatches,
            "monotonic ingested_at batches stream in reverse without lexsort"
        );
        let scratch = tempfile::tempdir().expect("unsorted scratch");
        let (artifacts, stats) = encode_single_object(
            &frozen,
            &binding,
            staged_plan(
                tenant,
                scratch.path(),
                "s3://bucket/table/day=2026-07-14/unsorted-0",
                &layout,
            ),
            crate::resources::ScribeResources::for_test(),
            VariantLayout::default(),
        )
        .expect("already-sorted single object encodes");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(stats.iter().map(|s| s.row_count).sum::<usize>(), 4);
        let path = artifacts[0]
            .local_path
            .as_deref()
            .expect("local artifact path");
        let batches = read_sealed(path);
        let combined = concat_batches(&schema, &batches).expect("concat decoded");
        assert_eq!(combined.num_rows(), 4);
        let times = combined
            .column(0)
            .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
            .values();
        assert_eq!(times.as_ref(), &[200, 200, 100, 100]);
        let labels: Vec<&str> = combined
            .column(1)
            .as_string::<i32>()
            .iter()
            .flatten()
            .collect();
        assert_eq!(labels, vec!["second-a", "second-b", "first-a", "first-b"]);

        let forward_desc = vec![frozen.batches[1].clone(), frozen.batches[0].clone()];
        assert_eq!(
            classify_batch_order(&forward_desc, &keys),
            BatchSortOrder::Forward
        );
        let mixed = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(vec![100_i64, 300, 200])
                        .with_timezone("+00:00"),
                ),
                Arc::new(StringArray::from(vec!["a", "b", "c"])),
            ],
        )
        .expect("mixed batch");
        assert_eq!(
            classify_batch_order(&[mixed], &keys),
            BatchSortOrder::RequiresSort
        );

        let wrong_tenant = DataTenantId::new_v7();
        let error = encode_single_object(
            &frozen,
            &binding,
            staged_plan(
                wrong_tenant,
                scratch.path(),
                "s3://bucket/table/day=2026-07-14/unsorted-wrong",
                &layout,
            ),
            crate::resources::ScribeResources::for_test(),
            VariantLayout::default(),
        )
        .expect_err("tenant mismatch must still be refused on fast path");
        assert!(error.to_string().contains("tenant-table binding mismatch"));
    }
}
