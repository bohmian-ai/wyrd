//! Freeze-to-staged ownership — turning one frozen bucket into a staged member.
//!
//! A frozen `SealKey` bucket holds the only copy of its rows outside the WAL.
//! [`ScribeMemberStager`] is the owner that ends that condition: it sorts and
//! encodes the bucket into local Parquet runs whose footers carry the member's
//! [`StagedMemberFacts`], proves they decode, and then names the member and
//! makes its runs and directory entries durable in one batch of fsyncs. Only
//! after that may the frozen Arrow be released and the member's WAL be
//! considered for cohort retirement.
//!
//! The work splits in two because the runtime does: encoding is CPU-bound
//! blocking work that belongs on the persistence CPU lane, while naming and
//! syncing the member is durable async IO owned by [`ScribeHotStage`].
//! [`StagedRuns`] is the handoff between them, and it is deliberately inert:
//! holding it proves nothing about recoverability until
//! [`ScribeMemberStager::publish_ready`] returns.
//!
//! Nothing here decides *when* a member is claimed or published. That is the
//! assembler's decision, taken over the ready index this owner feeds.

use std::path::Path;
use std::sync::Arc;

use wyrd_runtime::resources::CpuLanes;
use wyrd_spec::DataTenantId;

use chrono::{DateTime, Utc};

use crate::catalog::TenantTableBinding;
use crate::catalog::layout::PhysicalLayout;
use crate::contracts::ScribeError;
use crate::scribe::assembly::{ReadyMember, ScribeAssemblyKey, StagedMemberId};
use crate::scribe::geometry::DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES;
use crate::scribe::hot_source::{RunFooter, RunFooters};
use crate::scribe::hot_stage::{ScribeHotStage, StagedLsnRange, StagedMemberFacts};
use crate::scribe::memtable::FrozenMemtable;
use crate::stream_identity::{NodeId, StreamIdentity, WriterEpoch};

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
    /// Instant the member counts as ready from, stamped into its footer facts
    /// so a restored member keeps the age its live registration had.
    pub ready_at: DateTime<Utc>,
}

impl StageMemberRequest<'_> {
    /// Returns the compatibility scope the frozen bucket's rows belong to.
    #[must_use]
    pub fn assembly_key(&self) -> ScribeAssemblyKey {
        ScribeAssemblyKey::new(
            self.frozen.seal_key.tenant,
            self.frozen.seal_key.table.clone(),
            crate::parquet::footer::schema_fingerprint(self.frozen.schema.as_ref()),
            self.frozen.seal_key.table_version,
            self.frozen.seal_key.partition.clone(),
            StreamIdentity::new(self.origin.node_id, self.origin.writer_epoch),
        )
    }

    /// Returns the member identity the origin names.
    #[must_use]
    pub const fn member(&self) -> StagedMemberId {
        StagedMemberId::new(self.origin.shard, self.origin.generation)
    }

    /// Returns the frozen bucket's uncompressed Arrow bytes and rows.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when either count exceeds `u64`.
    pub fn raw_bytes_and_rows(&self) -> Result<(u64, u64), ScribeError> {
        let internal = |detail: &str| ScribeError::Internal {
            detail: detail.to_owned(),
        };
        let raw_bytes = u64::try_from(self.frozen.arrow_bytes)
            .map_err(|_| internal("staged member raw size exceeds u64"))?;
        let rows = self
            .frozen
            .batches
            .iter()
            .try_fold(0_u64, |total, batch| {
                total.checked_add(u64::try_from(batch.num_rows()).ok()?)
            })
            .ok_or_else(|| internal("staged member row count exceeds u64"))?;
        Ok((raw_bytes, rows))
    }
}

/// Preflighted runs in their pending directory, waiting to be named and synced.
///
/// Dropping a value of this type strands complete runs that recovery would
/// restore as Ready; the WAL still covers them, and recovery folds their range
/// so replay does not restore the rows twice.
#[derive(Debug, Clone)]
pub struct StagedRuns {
    /// Compatibility scope the member may later be claimed under.
    key: ScribeAssemblyKey,
    /// Immutable member identity within that scope.
    member: StagedMemberId,
    /// Inclusive WAL range the runs cover.
    wal: StagedLsnRange,
    /// Absolute paths the sorted runs take once the member registers, in sort
    /// order; until then they sit in its pending directory.
    runs: Vec<std::path::PathBuf>,
    /// The runs' footers in run order, read by their preflight.
    footers: RunFooters,
    /// Durable staged bytes committed to the staging volume for these runs.
    staged_bytes: u64,
    /// Uncompressed Arrow bytes the frozen bucket held, recorded so the
    /// assembler's size target counts raw data rather than encoded bytes.
    raw_bytes: u64,
    /// Accepted ingress of the bucket's rows; `None` for an unmetered table.
    usage: Option<crate::usage::UsageSummary>,
    /// Rows across every run, which the footers' facts also carry.
    rows: u64,
    /// Ready instant the footers' facts carry.
    ready_at: DateTime<Utc>,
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

    /// Returns the absolute paths the runs take once the member is named, in
    /// sort order.
    pub fn runs(&self) -> &[std::path::PathBuf] {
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

    /// Returns the canonical metered usage summary computed for these runs,
    /// or `None` when the table is excluded from ingress metering.
    #[must_use]
    pub const fn usage(&self) -> Option<&crate::usage::UsageSummary> {
        self.usage.as_ref()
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
    /// back from the footers.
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

    /// Sorts, encodes, and preflights one frozen bucket's runs.
    ///
    /// This is the blocking half and belongs on the persistence CPU lane. It
    /// writes into the member's pending directory rather than ephemeral
    /// scratch, so the bytes that were validated are the bytes recovery reads;
    /// every run's footer carries the member's [`StagedMemberFacts`], which is
    /// all recovery needs. The directory takes the member's name only when
    /// [`Self::publish_ready`] registers it. A failed or crashed attempt leaves
    /// a pending directory, which recovery deletes and the next attempt for
    /// the same member removes before encoding. Nothing is fsynced here: the
    /// WAL still owns the rows, and [`Self::publish_ready`] issues the member's
    /// one batch of fsyncs.
    ///
    /// Re-encoding a member whose runs are complete is refused rather than
    /// silently overwriting them: they are the authority a WAL segment may
    /// already have been retired against. The shard submits one encode per
    /// member at a time, so reclaiming residue never races a live attempt.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the member directory cannot be
    /// created or its residue removed, a member is already staged, encoding or
    /// its footer inspection fails, or a run cannot be decoded.
    pub fn encode_runs(&self, request: StageMemberRequest<'_>) -> Result<StagedRuns, ScribeError> {
        let key = request.assembly_key();
        let member = request.member();
        let directory = self.stage.pending_member_directory(&key, member);
        let named = self.stage.member_directory(&key, member);
        let internal = |detail: String| ScribeError::Internal { detail };
        let (raw_bytes, rows) = request.raw_bytes_and_rows()?;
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
        let facts = StagedMemberFacts::new(
            &key,
            member,
            request.origin.wal,
            rows,
            raw_bytes,
            request.ready_at,
        )
        .with_usage(usage.clone());
        // Directory preparation and the preflight wait on the disk, so they
        // run off the CPU lane the persistence job holds; only encoding
        // keeps it.
        CpuLanes::off_lane(|| -> Result<(), ScribeError> {
            if self
                .stage
                .holds_member(&key, member)
                .map_err(|error| internal(format!("inspect the staged member: {error}")))?
            {
                return Err(internal(format!(
                    "staged member {}-{} already occupies its durable directory",
                    member.shard(),
                    member.generation()
                )));
            }
            for residue in [&named, &directory] {
                match std::fs::remove_dir_all(residue) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(internal(format!(
                            "remove the incomplete staged member residue: {error}"
                        )));
                    }
                }
            }
            std::fs::create_dir_all(&directory)
                .map_err(|error| internal(format!("create the staged member directory: {error}")))
        })?;
        let encode_started = std::time::Instant::now();
        let object_base = run_object_base(&key, member);
        let encoded = crate::scribe::parquet_writer::encode_batch(
            request.frozen,
            request.binding,
            crate::scribe::parquet_writer::ArtifactPlan {
                destination: crate::scribe::parquet_writer::ArtifactDestination::Local(&directory),
                object_base: &object_base,
                layout: request.layout,
                first_ordinal: 0,
                target_object_bytes: DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
                tenant: request.frozen.seal_key.tenant,
                table_version: key.table_version(),
                partition: key.partition(),
                member_facts: Some(&facts),
            },
            request.memory.clone(),
        )?;
        crate::scribe::persistence::record_persist_stage("encode", encode_started);
        let (runs, footers, staged_bytes) = CpuLanes::off_lane(|| -> Result<_, ScribeError> {
            let mut runs = Vec::with_capacity(encoded.artifacts.len());
            let mut footers = Vec::with_capacity(encoded.artifacts.len());
            let mut staged_bytes = 0_u64;
            for artifact in &encoded.artifacts {
                staged_bytes = staged_bytes
                    .checked_add(artifact.file_size)
                    .ok_or_else(|| internal("staged member size exceeds u64".to_owned()))?;
                let path = artifact.local_file()?;
                footers.push(preflight_run(path, key.tenant())?);
                let file = path
                    .file_name()
                    .ok_or_else(|| internal("a staged run has no file name".to_owned()))?;
                runs.push(named.join(file));
            }
            Ok((runs, footers, staged_bytes))
        })?;
        Ok(StagedRuns {
            key,
            member,
            wal: request.origin.wal,
            runs,
            footers: RunFooters::new(footers),
            staged_bytes,
            raw_bytes,
            usage,
            rows,
            ready_at: request.ready_at,
        })
    }

    /// Makes the staged member durable and returns it as a claimable member.
    ///
    /// This is the durable boundary the WAL retires against: when it returns,
    /// the member's rows survive and are servable without the WAL behind them.
    /// [`ScribeHotStage::publish_member`] names the member and issues its run
    /// and directory fsyncs together, once.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the member cannot be named or
    /// synced, or carries no bytes or rows.
    pub async fn publish_ready(&self, staged: StagedRuns) -> Result<ReadyMember, ScribeError> {
        let sync_started = std::time::Instant::now();
        self.stage
            .publish_member(&staged.key, staged.member, &staged.runs)
            .await
            .map_err(|error| ScribeError::Internal {
                detail: format!("make the staged member durable: {error}"),
            })?;
        crate::scribe::persistence::record_persist_stage("sync_runs", sync_started);
        let oldest_usage_at = staged.usage.as_ref().and_then(|summary| {
            summary
                .entries
                .iter()
                .map(|entry| entry.accepted_at_micros)
                .min()
                .and_then(DateTime::from_timestamp_micros)
        });
        ReadyMember::new(
            staged.member,
            staged.raw_bytes,
            staged.staged_bytes,
            staged.rows,
            staged.ready_at,
        )
        .map(|member| member.with_oldest_usage_at(oldest_usage_at))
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

/// Proves one encoded run decodes before it is offered as a query source,
/// and returns the footer the proof read.
///
/// The run is opened through its seal for `tenant`. The preflight is bounded
/// to one small batch: it exists to catch a run that is structurally sealed
/// but undecodable, not to re-read the member. The footer, with the sealed
/// schema, is kept in [`RunFooters`] so the Scribe listing sizes the run's
/// scans without reading it again. Staging runs it on every new run, so every
/// staged run is offered with its footer.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the run cannot be opened, its seal
/// refuses `tenant`, decoding fails, or it yields no rows.
pub(crate) fn preflight_run(path: &Path, tenant: DataTenantId) -> Result<RunFooter, ScribeError> {
    let refuse = |error: crate::vortex::VortexFormatError| ScribeError::Internal {
        detail: format!("preflight the staged run: {error}"),
    };
    let sealed = crate::vortex::SealedRun::open(path, tenant).map_err(refuse)?;
    let footer = RunFooter {
        footer: sealed.footer().clone(),
        schema: Arc::clone(sealed.seal().schema()),
    };
    let batch = sealed
        .into_batches(None, PREFLIGHT_BATCH_ROWS)
        .map_err(refuse)?
        .next()
        .transpose()
        .map_err(refuse)?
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use arrow::array::{RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use wyrd_spec::ids::DataTenantId;

    use crate::catalog::TableRef;
    use crate::namespaces::BifrostNamespace;
    use crate::scribe::seal_key::SealKey;

    /// Builds one frozen bucket with the managed columns the encoder requires.
    pub(crate) fn frozen_member(tenant: DataTenantId, rows: usize) -> FrozenMemtable {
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
    /// when the recovered member is not the single ready member whose rows,
    /// raw and encoded bytes, and WAL range match what was written.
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
                ready_at: chrono::DateTime::from_timestamp(1_800_000_000, 0)
                    .expect("fixture instant"),
            })
            .expect("frozen member encodes into local runs");
        assert_eq!(member.member(), StagedMemberId::new(5, 9));
        assert_eq!(member.runs().len(), 1);

        let ready = stager
            .publish_ready(member.clone())
            .await
            .expect("staged member publishes ready");
        assert_eq!(ready.id(), StagedMemberId::new(5, 9));
        assert_eq!(ready.rows(), 512);
        assert_eq!(
            ready.raw_bytes(),
            u64::try_from(frozen.arrow_bytes).expect("fixture size fits u64"),
            "the size target counts the frozen bucket's raw Arrow bytes"
        );

        let recovered = stage
            .recover(&std::collections::HashSet::new())
            .await
            .expect("scan after publication");
        let members = &recovered
            .get(member.key())
            .expect("the member recovers under its own assembly key")
            .ready;
        assert_eq!(members.len(), 1, "an unclaimed member recovers ready");
        let recovered = members[0].ready_member().expect("the member projects");
        assert_eq!(recovered.rows(), 512);
        assert_eq!(recovered.raw_bytes(), ready.raw_bytes());
        assert_eq!(recovered.encoded_bytes(), ready.encoded_bytes());
        assert_eq!(members[0].wal_range(), StagedLsnRange { min: 40, max: 96 });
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
                    ready_at: Utc::now(),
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

    /// Re-encoding a member whose runs are complete is refused: they may
    /// already have authorized retiring the WAL behind them, so overwriting
    /// them would remove the only copy of those rows.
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
            ready_at: chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture instant"),
        };
        let first = stager
            .encode_runs(request())
            .expect("first staging encodes");
        stager
            .publish_ready(first)
            .await
            .expect("first staging becomes durable");
        let refusal = stager
            .encode_runs(request())
            .expect_err("second staging is refused");
        assert!(
            refusal.to_string().contains("already occupies"),
            "refusal names the durable collision: {refusal}"
        );
    }

    /// Holds every staged fsync until `expected` of them have started, so
    /// syncs issued one after another never all start and the first fails.
    fn rendezvous(expected: usize) -> crate::scribe::hot_stage::SyncProbe {
        let started = Arc::new((std::sync::Mutex::new(0_usize), std::sync::Condvar::new()));
        crate::scribe::hot_stage::SyncProbe(Arc::new(move |_: &Path| {
            let (count, all_started) = &*started;
            let mut count = count.lock().expect("sync probe count");
            *count += 1;
            all_started.notify_all();
            let (count, timeout) = all_started
                .wait_timeout_while(count, std::time::Duration::from_secs(5), |count| {
                    *count < expected
                })
                .expect("sync probe wait");
            if timeout.timed_out() {
                return Err(std::io::Error::other(format!(
                    "only {count} of {expected} staged syncs started together"
                )));
            }
            Ok(())
        }))
    }

    /// A member's run, member-directory, key-directory and first root fsyncs
    /// are issued together, once, when it registers. A failed sync leaves
    /// nothing under the member's name, so no staged evidence exists to
    /// retire the WAL against and the retry encodes the member again.
    ///
    /// # Panics
    ///
    /// Panics when the syncs do not start together, a failed sync leaves the
    /// member named, or the retried member does not publish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_members_syncs_are_issued_together_and_gate_its_name() {
        let root = tempfile::tempdir().expect("staged root");
        let stage_root = root.path().join("stage");
        std::fs::create_dir_all(&stage_root).expect("staged namespace");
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
            ready_at: chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture instant"),
        };

        let failing = Arc::new(ScribeHotStage::new(stage_root.clone()).with_sync_probe(
            crate::scribe::hot_stage::SyncProbe(Arc::new(|path: &Path| {
                if path.is_dir() {
                    Err(std::io::Error::other("injected directory sync failure"))
                } else {
                    Ok(())
                }
            })),
        ));
        let staged = ScribeMemberStager::new(Arc::clone(&failing))
            .encode_runs(request())
            .expect("encoding issues no sync");
        let (key, member) = (staged.key().clone(), staged.member());
        assert!(
            !failing.member_directory(&key, member).exists(),
            "a member is not under its name before it registers"
        );
        let refusal = ScribeMemberStager::new(Arc::clone(&failing))
            .publish_ready(staged)
            .await
            .expect_err("a failed sync fails registration");
        assert!(refusal.to_string().contains("injected"), "{refusal}");
        assert!(
            !failing.member_directory(&key, member).exists(),
            "a failed sync leaves nothing under the member's name"
        );

        // One small member writes one run: its sync, its directory's, its
        // key directory's, and the root's for the key's first member.
        let stage = Arc::new(ScribeHotStage::new(stage_root).with_sync_probe(rendezvous(4)));
        let stager = ScribeMemberStager::new(Arc::clone(&stage));
        let staged = stager
            .encode_runs(request())
            .expect("the retry encodes the member again");
        stager
            .publish_ready(staged)
            .await
            .expect("the run and directory syncs start together");
        assert!(stage.holds_member(&key, member).expect("member scan"));
    }

    /// An attempt that left an incomplete member leaves only residue: the WAL
    /// still owns those rows, so the retry reclaims the directory and encodes
    /// the member again instead of wedging the generation.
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
            ready_at: chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture instant"),
        };
        let abandoned = stager
            .encode_runs(request())
            .expect("the abandoned attempt encodes");
        let stray = stage
            .pending_member_directory(abandoned.key(), abandoned.member())
            .join("stray.partial");
        std::fs::write(&stray, b"partial").expect("residue from a failed attempt");

        let retried = stager
            .encode_runs(request())
            .expect("the retry reclaims the incomplete residue");
        assert!(!stray.exists(), "the retry starts from an empty directory");
        let ready = stager
            .publish_ready(retried)
            .await
            .expect("the retried member publishes");
        assert_eq!(ready.rows(), 64);
    }
}
