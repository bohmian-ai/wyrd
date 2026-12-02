//! Freeze-to-staged ownership — turning one frozen bucket into a staged member.
//!
//! A frozen `SealKey` bucket holds the only copy of its rows outside the WAL.
//! [`ScribeMemberStager`] is the owner that ends that condition: it sorts and
//! encodes the bucket into local Parquet runs, fsyncs them, proves they decode,
//! and publishes the [`StagedHotSourceRecordV1`] that makes the member a query
//! source. Only after that record lands may the frozen Arrow be released and
//! the member's WAL be considered for cohort retirement.
//!
//! The work splits in two because the runtime does: encoding is CPU-bound
//! blocking work that belongs on the persistence CPU lane, while publishing the
//! record is durable async IO owned by [`ScribeHotStage`]. [`StagedRuns`] is
//! the handoff between them, and it is deliberately inert — holding it proves
//! nothing about visibility, because a member becomes visible only when its
//! record is renamed into place.
//!
//! Nothing here decides *when* a member is claimed or published. That is the
//! assembler's decision, taken over the ready index this owner feeds.

use std::path::Path;
use std::sync::Arc;
use wyrd_runtime::resources::CpuLanes;

use chrono::{DateTime, Utc};
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};

use crate::catalog::TenantTableBinding;
use crate::catalog::layout::PhysicalLayout;
use crate::contracts::ScribeError;
use crate::scribe::assembly::{ReadyMember, ScribeAssemblyKey, StagedMemberId};
use crate::scribe::hot_source::RunFooters;
use crate::scribe::hot_stage::{
    RECORD_FILE_NAME, ScribeHotStage, StagedHotSourceRecordV1, StagedLsnRange, StagedRunFile,
};
use crate::scribe::memtable::FrozenMemtable;
use crate::scribe::stream_identity::{NodeId, StreamIdentity, WriterEpoch};

/// Rows decoded by the bounded preflight that proves a run is readable.
const PREFLIGHT_BATCH_ROWS: usize = 1_024;

/// Immutable origin facts one freeze contributes to its staged member.
///
/// These come from the rotating shard, not from the frozen bucket, because the
/// bucket alone cannot say which shard generation or WAL range produced it.
#[derive(Debug, Clone, Copy)]
pub struct StagedMemberOrigin {
    /// Node whose staging volume will hold the runs.
    pub node_id: NodeId,
    /// Fenced writer epoch whose LSN stream produced the rows.
    pub writer_epoch: WriterEpoch,
    /// Shard that froze the member.
    pub shard: u16,
    /// Generation ordinal of that shard.
    pub generation: u64,
    /// Inclusive WAL range the member covers.
    pub wal: StagedLsnRange,
}

/// Borrowed inputs for encoding one frozen bucket into local runs.
pub struct StageMemberRequest<'a> {
    /// Frozen bucket whose rows become the member.
    pub frozen: &'a FrozenMemtable,
    /// Tenant-qualified physical binding revalidated by the encoder.
    pub binding: &'a TenantTableBinding,
    /// Registered physical write recipe the runs are sorted and encoded under.
    pub layout: &'a PhysicalLayout,
    /// Shard, epoch, node, and WAL facts describing where the rows came from.
    pub origin: StagedMemberOrigin,
    /// Scribe capability charged for the batches the writer materializes.
    pub memory: crate::resources::ScribeResources,
}

/// Fsynced, preflighted runs waiting only for their record to be published.
///
/// A value of this type is durable but invisible: recovery ignores a member
/// directory that holds no record, so dropping it strands files that the next
/// encode of the same member reclaims rather than exposing a partial member.
#[derive(Debug, Clone)]
pub struct StagedRuns {
    /// Compatibility scope the member may later be claimed under.
    key: ScribeAssemblyKey,
    /// Immutable member identity within that scope.
    member: StagedMemberId,
    /// Inclusive WAL range the runs cover.
    wal: StagedLsnRange,
    /// Sorted runs in sort order, named relative to the member directory.
    runs: Vec<StagedRunFile>,
    /// The runs' footers in run order, read by their preflight.
    footers: RunFooters,
    /// Durable staged bytes committed to the staging volume for these runs.
    staged_bytes: u64,
    /// Uncompressed Arrow bytes the frozen bucket held, recorded so the
    /// assembler's size target counts raw data rather than encoded bytes.
    raw_bytes: u64,
    /// Accepted ingress of the bucket's rows; `None` for an unmetered table.
    usage: Option<crate::usage::UsageSummary>,
}

impl StagedRuns {
    /// Returns the compatibility scope the runs were encoded under.
    pub const fn key(&self) -> &ScribeAssemblyKey {
        &self.key
    }

    /// Returns the immutable member identity of these runs.
    pub const fn member(&self) -> StagedMemberId {
        self.member
    }

    /// Returns the fsynced runs in sort order.
    pub fn runs(&self) -> &[StagedRunFile] {
        &self.runs
    }

    /// Returns the staged bytes charged against the durable staging volume.
    ///
    /// Retiring the member must release exactly this many bytes, so the value
    /// travels with the runs rather than being re-measured from a directory
    /// that may already be partially removed.
    pub const fn staged_bytes(&self) -> u64 {
        self.staged_bytes
    }

    /// Returns the uncompressed Arrow bytes the frozen bucket held.
    ///
    /// This is the size the assembler's target counts and the numerator of
    /// the staging compression ratio.
    pub const fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

    /// Returns the runs' footers, which size a scan of the runs once they are
    /// a query source.
    pub fn footers(&self) -> &RunFooters {
        &self.footers
    }

    /// Returns the inclusive WAL bounds the member's rows cover.
    ///
    /// A live-tail reader needs these to decide whether a pinned cut already
    /// owns the member, so they travel with the runs rather than being read
    /// back from the record the caller has not published yet.
    pub const fn wal(&self) -> crate::scribe::hot_stage::StagedLsnRange {
        self.wal
    }
}

/// Encodes frozen buckets into durable local runs and stages them ready.
#[derive(Debug)]
pub struct ScribeMemberStager {
    /// Durable staged namespace owning member directories and records.
    stage: Arc<ScribeHotStage>,
}

impl ScribeMemberStager {
    /// Binds the stager to the pod's durable staged namespace.
    pub const fn new(stage: Arc<ScribeHotStage>) -> Self {
        Self { stage }
    }

    /// Sorts, encodes, fsyncs, and preflights one frozen bucket's runs.
    ///
    /// This is the blocking half and belongs on the persistence CPU lane. It
    /// writes into the member directory rather than ephemeral scratch, so the
    /// bytes that were validated are the bytes the record will name; a scratch
    /// copy afterwards would revalidate a different file. The directory stays
    /// invisible to recovery until [`Self::publish_ready`] renames the record
    /// in, so a failed or crashed attempt leaves only residue, which the next
    /// attempt for the same member removes before encoding.
    ///
    /// Re-encoding a member whose record is published is refused rather than
    /// silently overwriting its runs: the record that names them is the
    /// authority a WAL segment may already have been retired against. The
    /// shard submits one encode per member at a time, so reclaiming residue
    /// never races a live attempt.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the member directory cannot be
    /// created or its residue removed, a member is already staged, encoding or
    /// its footer inspection
    /// fails, a run cannot be fsynced or decoded, or a sealed checksum is not
    /// the exact digest the record must carry.
    pub fn encode_runs(&self, request: StageMemberRequest<'_>) -> Result<StagedRuns, ScribeError> {
        let key = ScribeAssemblyKey::new(
            request.frozen.seal_key.tenant,
            request.frozen.seal_key.table.clone(),
            crate::parquet::footer::schema_fingerprint(request.frozen.schema.as_ref()),
            request.frozen.seal_key.table_version,
            request.frozen.seal_key.partition.clone(),
            StreamIdentity::new(request.origin.node_id, request.origin.writer_epoch),
        );
        let member = StagedMemberId::new(request.origin.shard, request.origin.generation);
        // Reuse the canonical usage already computed on the preparation CPU
        // lane when every batch in this generation was metered there; fall
        // back to metering on this persistence CPU lane for WAL-recovered or
        // directly constructed generations.
        let usage = match &request.frozen.usage {
            Some(usage) => Some(usage.clone()),
            None => crate::usage::meter_rows(
                request.frozen.seal_key.tenant,
                &request.frozen.seal_key.table,
                &request.frozen.batches,
            )
            .map_err(|error| ScribeError::Internal {
                detail: format!("meter the staged member's accepted rows: {error}"),
            })?,
        };
        let directory = self.stage.member_directory(&key, member);
        // Directory preparation and the final syncs wait on the disk, so they
        // run off the CPU lane the persistence job holds; only encoding
        // keeps it.
        CpuLanes::off_lane(|| -> Result<(), ScribeError> {
            let staged = directory
                .join(RECORD_FILE_NAME)
                .try_exists()
                .map_err(|error| ScribeError::Internal {
                    detail: format!("inspect the staged member record: {error}"),
                })?;
            if staged {
                return Err(ScribeError::Internal {
                    detail: format!(
                        "staged member {}-{} already occupies its durable directory",
                        member.shard(),
                        member.generation()
                    ),
                });
            }
            match std::fs::remove_dir_all(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ScribeError::Internal {
                        detail: format!("remove the unrecorded staged member residue: {error}"),
                    });
                }
            }
            std::fs::create_dir_all(&directory).map_err(|error| ScribeError::Internal {
                detail: format!("create the staged member directory: {error}"),
            })?;
            Ok(())
        })?;
        let encode_started = std::time::Instant::now();
        let encoded = crate::scribe::parquet_writer::encode_batch(
            request.frozen,
            request.binding,
            request.frozen.seal_key.tenant,
            &directory,
            &run_object_base(&key, member),
            request.layout,
            request.memory,
        )?;
        crate::scribe::persistence::record_persist_stage("encode", encode_started);
        let sync_started = std::time::Instant::now();
        let (runs, footers, staged_bytes) = CpuLanes::off_lane(|| -> Result<_, ScribeError> {
            let mut runs = Vec::with_capacity(encoded.artifacts.len());
            let mut footers = Vec::with_capacity(encoded.artifacts.len());
            let mut staged_bytes = 0_u64;
            for artifact in &encoded.artifacts {
                let file_name = file_name_of(&artifact.scratch_path)?;
                staged_bytes = staged_bytes
                    .checked_add(artifact.file_size)
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "staged member size exceeds u64".to_owned(),
                    })?;
                fsync_file(&artifact.scratch_path)?;
                footers.push(preflight_run(&artifact.scratch_path)?);
                runs.push(StagedRunFile::new(
                    file_name,
                    artifact.file_size,
                    u64::try_from(artifact.row_count).map_err(|_| ScribeError::Internal {
                        detail: "staged run row count exceeds u64".to_owned(),
                    })?,
                    run_digest(&artifact.checksum)?,
                ));
            }
            encoded.artifacts.retain_for_reconciliation();
            fsync_directory(&directory)?;
            Ok((runs, footers, staged_bytes))
        })?;
        crate::scribe::persistence::record_persist_stage("sync_runs", sync_started);
        Ok(StagedRuns {
            key,
            member,
            wal: request.origin.wal,
            runs,
            footers: RunFooters::new(footers),
            staged_bytes,
            raw_bytes: u64::try_from(request.frozen.arrow_bytes).map_err(|_| {
                ScribeError::Internal {
                    detail: "staged member raw size exceeds u64".to_owned(),
                }
            })?,
            usage,
        })
    }

    /// Publishes the record that makes the staged member a query source.
    ///
    /// This is the durable boundary the WAL retires against: when it returns,
    /// the member's rows survive and are servable without the WAL behind them.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the record cannot be published
    /// durably or the published member carries no bytes or rows.
    pub async fn publish_ready(
        &self,
        staged: StagedRuns,
        ready_at: DateTime<Utc>,
    ) -> Result<ReadyMember, ScribeError> {
        let record = StagedHotSourceRecordV1::ready(
            &staged.key,
            staged.member,
            staged.wal,
            staged.runs,
            staged.raw_bytes,
            ready_at,
        )
        .with_usage(staged.usage);
        self.stage
            .publish_record(&staged.key, &record)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("publish the staged member record: {error}"),
            })?;
        record
            .ready_member(crate::scribe::hot_stage::RECORD_FILE_NAME)
            .map_err(|error| ScribeError::Internal {
                detail: format!("staged member is not a claimable ready member: {error}"),
            })
    }
}

/// Builds the deterministic local object base stamped into a member's runs.
///
/// Local runs are never uploaded, so their identity only has to be stable
/// across a retry of the same member; deriving it from the assembly key and the
/// member makes a re-encode reproduce the same footer identity.
fn run_object_base(key: &ScribeAssemblyKey, member: StagedMemberId) -> String {
    let digest = key.digest();
    let mut identity = String::with_capacity(2 * digest.len() + 24);
    identity.push_str("staged/");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(identity, "{byte:02x}");
    }
    let _ = {
        use std::fmt::Write as _;
        write!(identity, "/{}-{}", member.shard(), member.generation())
    };
    identity
}

/// Returns one sealed run's file name relative to its member directory.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the path has no final component or
/// that component is not valid UTF-8, neither of which the encoder produces.
fn file_name_of(path: &Path) -> Result<String, ScribeError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| ScribeError::Internal {
            detail: format!(
                "sealed run path `{}` has no usable file name",
                path.display()
            ),
        })
}

/// Decodes one sealed artifact's lowercase hex checksum into record form.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the checksum is not exactly 32 hex
/// bytes, which would let a record describe a digest it cannot verify.
fn run_digest(checksum: &str) -> Result<[u8; 32], ScribeError> {
    let bytes = hex::decode(checksum).map_err(|error| ScribeError::Internal {
        detail: format!("sealed run checksum is not hex: {error}"),
    })?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| ScribeError::Internal {
        detail: "sealed run checksum is not a 32-byte digest".to_owned(),
    })
}

/// Proves one fsynced run decodes before it is offered as a query source,
/// and returns the footer the proof read.
///
/// The preflight is bounded to one small batch: it exists to catch a run that
/// is structurally sealed but undecodable, not to re-read the member. The
/// footer, with its Arrow schema, is kept in [`RunFooters`] so the Scribe
/// listing sizes the run's scans without reading it again. Staging runs it on
/// every new run and boot recovery on every recovered one, so every staged
/// run is offered with its footer.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the run cannot be opened, its footer
/// cannot be read, decoding fails, or it yields no rows.
pub(crate) fn preflight_run(path: &Path) -> Result<ArrowReaderMetadata, ScribeError> {
    let file = std::fs::File::open(path).map_err(|error| ScribeError::Internal {
        detail: format!("open the staged run for preflight: {error}"),
    })?;
    let footer = ArrowReaderMetadata::load(&file, ArrowReaderOptions::new()).map_err(|error| {
        ScribeError::Internal {
            detail: format!("read the staged run footer: {error}"),
        }
    })?;
    let mut reader =
        parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::new_with_metadata(
            file,
            footer.clone(),
        )
        .with_batch_size(PREFLIGHT_BATCH_ROWS)
        .build()
        .map_err(|error| ScribeError::Internal {
            detail: format!("start the staged run preflight read: {error}"),
        })?;
    let batch = reader
        .next()
        .transpose()
        .map_err(|error| ScribeError::Internal {
            detail: format!("decode the staged run preflight batch: {error}"),
        })?
        .ok_or_else(|| ScribeError::Internal {
            detail: "staged run decoded no rows".to_owned(),
        })?;
    if batch.num_rows() == 0 {
        return Err(ScribeError::Internal {
            detail: "staged run decoded an empty batch".to_owned(),
        });
    }
    Ok(footer)
}

/// Flushes one sealed run to stable storage.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the file cannot be opened or synced.
fn fsync_file(path: &Path) -> Result<(), ScribeError> {
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| ScribeError::Internal {
            detail: format!("fsync the staged run: {error}"),
        })
}

/// Flushes one member directory's entries to stable storage.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the directory cannot be opened or
/// synced.
fn fsync_directory(path: &Path) -> Result<(), ScribeError> {
    std::fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| ScribeError::Internal {
            detail: format!("fsync the staged member directory: {error}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use wyrd_spec::ids::DataTenantId;

    use crate::catalog::TableRef;
    use crate::namespaces::BifrostNamespace;
    use crate::scribe::seal_key::SealKey;

    /// Builds one frozen bucket with the managed columns the encoder requires.
    fn frozen_member(tenant: DataTenantId, rows: usize) -> FrozenMemtable {
        let row_count = i64::try_from(rows).expect("test row count fits i64");
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            crate::tables::fields::ts_us_utc(wyrd_spec::vala::WYRD_INGESTED_AT, false),
        ]));
        let times: arrow::array::ArrayRef = Arc::new(
            TimestampMicrosecondArray::from_iter_values(0..row_count).with_timezone("+00:00"),
        );
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(&times), times])
            .expect("frozen member fixture");
        let arrow_bytes = crate::scribe::memory::retained_arrow_bytes(&batch);
        FrozenMemtable {
            seal_id: 11,
            seal_key: SealKey::new(
                tenant,
                TableRef::new(BifrostNamespace::Bifrost, "staged_member"),
                crate::test_support::day_partition(2026, 7, 14),
            ),
            shard_id: 5,
            schema,
            batches: vec![batch].into(),
            statistics: Arc::default(),
            metas: vec![],
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            arrow_bytes,
            charge: Arc::default(),
            usage: None,
            oldest_usage_at_micros: None,
        }
    }

    /// Builds the origin facts a rotating shard contributes to one member.
    fn origin() -> StagedMemberOrigin {
        StagedMemberOrigin {
            node_id: NodeId::new(uuid::Uuid::from_u128(0x5eed)),
            writer_epoch: WriterEpoch::new(3),
            shard: 5,
            generation: 9,
            wal: StagedLsnRange { min: 40, max: 96 },
        }
    }

    /// A staged member survives without its WAL: the runs it names are fsynced
    /// in the member directory, decode, and recover as a claimable ready member
    /// whose bytes and rows equal what was actually written.
    ///
    /// # Panics
    ///
    /// Panics when a fixture directory, binding, encode, publication, or recovery
    /// step fails, when the encoded member does not name its one fsynced run, or
    /// when the recovered member is not the single ready record whose identity,
    /// rows, encoded bytes, WAL range, and run paths match what was written.
    #[tokio::test]
    async fn staged_member_recovers_ready_with_the_runs_it_named() {
        let root = tempfile::tempdir().expect("staged root");
        let stage_root = root.path().join("stage");
        std::fs::create_dir_all(&stage_root).expect("staged namespace");
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let stager = ScribeMemberStager::new(Arc::clone(&stage));
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_member(tenant, 512);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let member = stager
            .encode_runs(StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &layout,
                origin: origin(),
                memory: crate::resources::ScribeResources::for_test(),
            })
            .expect("frozen member encodes into local runs");
        assert_eq!(member.member(), StagedMemberId::new(5, 9));
        assert_eq!(member.runs().len(), 1);

        assert!(
            stage.member(member.key(), member.member()).await.is_err(),
            "runs without a record are never a query authority"
        );

        let ready_at = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture instant");
        let ready = stager
            .publish_ready(member.clone(), ready_at)
            .await
            .expect("staged member publishes ready");
        assert_eq!(ready.id(), StagedMemberId::new(5, 9));
        assert_eq!(ready.rows(), 512);
        assert_eq!(
            ready.raw_bytes(),
            u64::try_from(frozen.arrow_bytes).expect("fixture size fits u64"),
            "the size target counts the frozen bucket's raw Arrow bytes"
        );

        let recovered = stage.recover().await.expect("scan after publication");
        let members = recovered
            .get(member.key())
            .expect("the member recovers under its own assembly key");
        assert_eq!(members.len(), 1);
        let record = members[0].record();
        assert!(record.state().is_ready());
        assert_eq!(record.rows(), 512);
        assert_eq!(record.encoded_bytes(), ready.encoded_bytes());
        assert_eq!(record.wal_range().min, 40);
        assert_eq!(record.wal_range().max, 96);
        for path in members[0].run_paths() {
            assert!(path.exists(), "recovery names a run that exists: {path:?}");
        }
    }

    /// Encoding a member inside laned persistence work returns the CPU lane
    /// for the stager's directory and fsync IO instead of holding it across
    /// the disk waits.
    ///
    /// # Panics
    /// Panics when the member does not encode or the lane is still held
    /// after the stager's disk IO.
    #[test]
    fn staging_disk_io_returns_the_cpu_lane() {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        use wyrd_runtime::resources::{ProcessResources, Workload};

        let root = tempfile::tempdir().expect("staged root");
        let stage = Arc::new(ScribeHotStage::new(root.path().join("stage")));
        let stager = ScribeMemberStager::new(stage);
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_member(tenant, 64);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let lanes = workloads.lanes();
        let mut poll = pin!(lanes.laned(operation.context(), async {
            let before = lanes.free();
            stager
                .encode_runs(StageMemberRequest {
                    frozen: &frozen,
                    binding: &binding,
                    layout: &layout,
                    origin: origin(),
                    memory: crate::resources::ScribeResources::for_test(),
                })
                .expect("frozen member encodes into local runs");
            (before, lanes.free())
        }));
        let Poll::Ready((before, after)) =
            poll.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("the poll completes");
        };
        assert_eq!(before, 0, "the poll runs on the only lane");
        assert_eq!(after, 1, "the stager's disk IO returned the lane");
        assert_eq!(lanes.free(), 1, "the lane is returned exactly once");
    }

    /// Re-encoding a member whose record is published is refused: the record
    /// may already have authorized retiring the WAL behind it, so overwriting
    /// the runs it names would remove the only copy of those rows.
    #[tokio::test]
    async fn restaging_an_existing_member_is_refused() {
        let root = tempfile::tempdir().expect("staged root");
        let stage_root = root.path().join("stage");
        std::fs::create_dir_all(&stage_root).expect("staged namespace");
        let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
        let stager = ScribeMemberStager::new(Arc::clone(&stage));
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_member(tenant, 64);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let request = || StageMemberRequest {
            frozen: &frozen,
            binding: &binding,
            layout: &layout,
            origin: origin(),
            memory: crate::resources::ScribeResources::for_test(),
        };
        let first = stager
            .encode_runs(request())
            .expect("first staging encodes");
        let ready_at = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture instant");
        stager
            .publish_ready(first, ready_at)
            .await
            .expect("first staging publishes its record");
        let refusal = stager
            .encode_runs(request())
            .expect_err("second staging is refused");
        assert!(
            refusal.to_string().contains("already occupies"),
            "refusal names the durable collision: {refusal}"
        );
    }

    /// An attempt that never published its record leaves only residue: the
    /// WAL still owns those rows, so the retry reclaims the directory and
    /// encodes the member again instead of wedging the generation.
    #[tokio::test]
    async fn unrecorded_member_residue_is_reclaimed_by_the_retry() {
        let root = tempfile::tempdir().expect("staged root");
        let stage_root = root.path().join("stage");
        std::fs::create_dir_all(&stage_root).expect("staged namespace");
        let stage = Arc::new(ScribeHotStage::new(stage_root));
        let stager = ScribeMemberStager::new(Arc::clone(&stage));
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_member(tenant, 64);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let request = || StageMemberRequest {
            frozen: &frozen,
            binding: &binding,
            layout: &layout,
            origin: origin(),
            memory: crate::resources::ScribeResources::for_test(),
        };
        let abandoned = stager
            .encode_runs(request())
            .expect("the abandoned attempt encodes");
        let stray = stage
            .member_directory(abandoned.key(), abandoned.member())
            .join("stray.partial");
        std::fs::write(&stray, b"partial").expect("residue from a failed attempt");

        let retried = stager
            .encode_runs(request())
            .expect("the retry reclaims the unrecorded residue");
        assert!(!stray.exists(), "the retry starts from an empty directory");
        let ready_at = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture instant");
        let ready = stager
            .publish_ready(retried, ready_at)
            .await
            .expect("the retried member publishes");
        assert_eq!(ready.rows(), 64);
    }
}
