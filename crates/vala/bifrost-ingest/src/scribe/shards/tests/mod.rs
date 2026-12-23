//! Unit tests and shared fixtures for Scribe shard owners, replay, sealing, and group pipelines.

mod conversion_and_commit;
mod pg_tests;
mod replay;
mod scheduler;
mod sealing_and_retirement;

use super::*;
use crate::namespaces::BifrostNamespace;
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::execution_lanes::{ScribeWalIoOp, ScribeWalIoResult};
use crate::scribe::persistence::{ImmutableGeneration, PersistenceJob};
use crate::scribe::preprocess::PreparedSliceSet;
use crate::scribe::seal_key::SealKey;
use crate::scribe::wal::{ScribeAppendMeta, WalLsn};
use arrow::array::{Int64Array, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use chrono::NaiveDate;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::conversion::*;
use super::group_pipeline::*;
use super::replay::*;
use super::sealing::*;
use super::volume::*;

#[derive(Debug)]
struct Item {
    tenant: DataTenantId,
    table: TableRef,
    bytes: usize,
    sequence: usize,
}

impl ShardItem for Item {
    fn tenant(&self) -> DataTenantId {
        self.tenant
    }

    fn table(&self) -> &TableRef {
        &self.table
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    /// Derives the batch identity from the arrival sequence, so items that
    /// share a sequence model one batch and its resent copy.
    fn batch_id(&self) -> [u8; 16] {
        let mut id = [0; 16];
        id[..size_of::<usize>()].copy_from_slice(&self.sequence.to_le_bytes());
        id
    }
}

fn owner_key() -> SealKey {
    SealKey::new(
        DataTenantId::new_v7(),
        TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
        crate::test_support::day_partition(2026, 7, 24),
    )
}

/// Queues `generation` unsubmitted under `binding`, owned by replay when
/// `replay_owned`.
fn queued_generation(
    generation: &Arc<ImmutableGeneration>,
    binding: crate::catalog::TenantTableBinding,
    replay_owned: bool,
) -> PendingGeneration {
    PendingGeneration {
        generation: Arc::clone(generation),
        binding,
        submitted: false,
        retry_scheduled: false,
        replay_response: None,
        replay_owned,
        successor: None,
    }
}

fn owner_batch() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )])),
        vec![Arc::new(Int64Array::from(vec![1_i64]))],
    )
    .expect("owner batch")
}

/// Builds the same owner row with the managed event-time and row-ordinal
/// columns a stamped production batch carries into preprocessing and replay.
fn owner_prepared_batch() -> RecordBatch {
    let event_micros = NaiveDate::from_ymd_opt(2026, 7, 24)
        .and_then(|date| date.and_hms_opt(12, 0, 0))
        .expect("valid event timestamp")
        .and_utc()
        .timestamp_micros();
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
        ])),
        vec![
            Arc::new(Int64Array::from(vec![1_i64])),
            Arc::new(TimestampMicrosecondArray::from(vec![event_micros]).with_timezone("UTC")),
        ],
    )
    .expect("owner prepared batch")
}

fn owner_meta(key: &SealKey) -> ScribeAppendMeta {
    ScribeAppendMeta {
        batch_id: *uuid::Uuid::now_v7().as_bytes(),
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 1,
        wal_lsn_min: WalLsn::new(1),
        wal_lsn_max: WalLsn::new(1),
        seal_key: key.canonical_key(),
    }
}

/// Builds the staged member identity one completion fixture reports.
///
/// Completions carry staged evidence rather than a file-list key: what a
/// shard reconciles is the member its generation became durable as.
fn owner_staged_member(generation: u64) -> crate::scribe::assembly::StagedMemberId {
    crate::scribe::assembly::StagedMemberId::new(0, generation)
}

/// Builds one isolated owner whose mailbox handler can be exercised directly.
fn owner_for_completion_test(
    memtable: Memtable,
    wal: &Arc<WalWriter>,
    wal_handle: WalHandle,
    stream: StreamIdentity,
) -> ShardOwner {
    owner_for_completion_test_with_budget(memtable, wal, wal_handle, stream).0
}

/// Builds an isolated owner and returns its exact shared Scribe budget for fault setup.
fn owner_for_completion_test_with_budget(
    memtable: Memtable,
    wal: &Arc<WalWriter>,
    wal_handle: WalHandle,
    stream: StreamIdentity,
) -> (ShardOwner, crate::resources::ScribeResources) {
    let (owner, budget, _command_tx, _completion_tx, _pressure_tx) =
        owner_for_completion_test_with_channels(memtable, wal, wal_handle, stream);
    (owner, budget)
}

/// Starts a volume writer for one isolated test owner on the current
/// runtime; outside a runtime the writer is dropped, so a group submitted
/// to it is refused as closed.
fn test_volume() -> (VolumeSender, Option<tokio::task::JoinHandle<()>>) {
    let (volume, writer) = VolumeWriter::new();
    let task = Handle::try_current()
        .ok()
        .map(|runtime| runtime.spawn(writer.run()));
    (volume, task)
}

/// Builds an isolated owner and returns its command/completion mailbox sender.
fn owner_for_completion_test_with_channels(
    memtable: Memtable,
    wal: &Arc<WalWriter>,
    wal_handle: WalHandle,
    stream: StreamIdentity,
) -> (
    ShardOwner,
    crate::resources::ScribeResources,
    mpsc::Sender<ShardCommand>,
    mpsc::Sender<ShardCommand>,
    watch::Sender<Option<PressureSignal>>,
) {
    let (command_tx, receiver) = mpsc::channel(1);
    let completion_tx = command_tx.clone();
    let (pressure_tx, pressure_receiver) = watch::channel(None);
    let budget =
        crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
    let _ = wal;
    let wal_io = ScribeWalIoPool::new(1);
    let (volume, volume_task) = test_volume();
    let owner = ShardOwner {
        id: 0,
        receiver,
        pressure_receiver,
        scheduler: TenantTableRoundRobin::default(),
        shutting_down: false,
        wal_segments: WalSegmentsByKey::new(),
        synced_not_inserted: HashMap::new(),
        pending_generations: PendingGenerationsByKey::new(),
        rotation_cohorts: VecDeque::new(),
        wal_retained_bytes: crate::scribe::geometry::ScribeGeometry::default().wal_retained_bytes(),
        freeze_limit_bytes: crate::scribe::admission::AdmissionConfig::default()
            .immutable_limit_bytes,
        replay_chunk: None,
        seal_retry: HashSet::new(),
        retained_generations: HashMap::new(),
        retained_commit_ambiguity: None,
        pipeline: GroupPipeline::default(),
        volume,
        memtable: Arc::new(memtable),
        persistence_cpu: ScribePersistenceCpuPool::new(1),
        ingress_cpu: ScribeIngressCpuPool::new(1),
        variant_layouts: Arc::default(),
        wal_io: wal_io.clone(),
        persistence: None,
        control_postgres: None,
        fence_operator: None,
        completion_tx: completion_tx.clone(),
        stream,
        cleanup: ScribeWalCleanup::new(wal_io.clone(), wal_handle.clone()),
        wal_handle,
        memory_ownership: ScribeOwnership::new(&budget).expect("memory ownership"),
        snapshot: Arc::new(Mutex::new(ShardMemtableSnapshot::default())),
        pending: Arc::new(AtomicUsize::new(0)),
        drained: Arc::new(Notify::new()),
        committed: Arc::default(),
        fail_next_retirement_release: false,
        volume_task,
        preparation_hold: None,
    };
    (owner, budget, command_tx, completion_tx, pressure_tx)
}

/// A seal key whose table name is unsafe, so `TenantTableBinding::resolve`
/// fails deterministically — the forced binding-failure fixture.
fn owner_bad_binding_key() -> SealKey {
    SealKey::new(
        DataTenantId::new_v7(),
        TableRef::new(BifrostNamespace::Bifrost, "bad/name"),
        crate::test_support::day_partition(2026, 7, 24),
    )
}

/// Builds a `persistence: Some` owner seeded for seal-path atomicity tests.
///
/// The memtable holds one writable bucket for `key`; the ledger and
/// admission are pre-charged with `active_seed` Active bytes so the
/// accounting move is observable via [`ScribeOwnership::active_bytes`] /
/// [`ScribeOwnership::immutable_bytes`] and the admission snapshot; and
/// `wal_segments` holds an entry for `key` so the segment-map lifecycle
/// (removed only after retention success) is assertable. Returns the WAL
/// writer and temp directory so the caller keeps them alive.
fn owner_for_seal_atomicity_test(
    key: &SealKey,
    active_seed: usize,
) -> (ShardOwner, Arc<WalWriter>, tempfile::TempDir) {
    let memtable = Memtable::new();
    memtable
        .insert(key, owner_meta(key), owner_batch())
        .expect("seed writable bucket");
    let wal_root = tempfile::tempdir().expect("WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
    let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
    owner.persistence = Some(Arc::new(
        crate::scribe::persistence::PersistenceRuntime::empty_for_test(),
    ));
    owner.wal_segments.insert(key.clone(), HashMap::new());
    owner
        .memory_ownership
        .reserve_active(active_seed)
        .expect("seed active ledger");
    (owner, wal, wal_root)
}

/// Builds one owner with a committed retained generation and matching immutable ownership.
///
/// The fixture seeds admission and ledger ownership from the same Scribe
/// budget so retirement preflight succeeds before a post-preflight fault is
/// armed. Returning the budget lets callers snapshot every governor counter.
fn committed_retirement_owner_for_test() -> (
    ShardOwner,
    u64,
    Arc<WalWriter>,
    tempfile::TempDir,
    crate::resources::ScribeResources,
) {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = memtable.freeze(&key).expect("owner freeze");
    memtable
        .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
        .expect("owner completion");
    let wal_root = tempfile::tempdir().expect("WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
    owner
        .memory_ownership
        .reserve_immutable(frozen.arrow_bytes)
        .expect("immutable ledger ownership");
    owner
        .memory_ownership
        .preflight_release_immutable(frozen.arrow_bytes)
        .expect("immutable ledger preflight");
    owner.retained_generations.insert(
        frozen.seal_id,
        RetainedGeneration {
            arrow_bytes: frozen.arrow_bytes,
            memory_released: false,
            wal_segments: Vec::new(),
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    (owner, frozen.seal_id, wal, wal_root, budget)
}

/// Builds one real prepared append with reservations owned by `budget`.
///
/// The lease is resized to the exact prepared bytes after preprocessing,
/// matching the ingress charge made before `process_group` owns the append.
fn prepared_append_for_group_test(budget: &crate::resources::ScribeResources) -> PreparedAppend {
    prepared_append_for_key(budget, owner_key(), uuid::Uuid::now_v7())
}

/// Builds one real prepared append for an exact key and batch identity.
///
/// Crash/retry tests need the same tenant, table, and batch ID across two
/// owner lifetimes; every other field matches
/// [`prepared_append_for_group_test`].
///
/// # Panics
///
/// Panics if `budget` cannot reserve the item or the prepared bytes, or
/// preprocessing rejects the fixed owner batch.
fn prepared_append_for_key(
    budget: &crate::resources::ScribeResources,
    key: SealKey,
    batch_id: uuid::Uuid,
) -> PreparedAppend {
    prepared_append_with_rows(budget, key, batch_id, owner_prepared_batch())
}

/// Builds one real prepared append of `rows` for an exact key and batch identity.
///
/// # Panics
///
/// Panics if `budget` cannot reserve the item or the prepared bytes, or
/// preprocessing rejects `rows`.
fn prepared_append_with_rows(
    budget: &crate::resources::ScribeResources,
    key: SealKey,
    batch_id: uuid::Uuid,
    rows: RecordBatch,
) -> PreparedAppend {
    let initial_bytes = 1024 * 1024;
    let reservation = crate::scribe::admission::AdmissionController::with_config_and_memory(
        crate::scribe::admission::AdmissionConfig::default(),
        budget.clone(),
    )
    .try_reserve("owner-test")
    .expect("in-flight admission");
    let memory = budget
        .try_reserve_ingress(MemoryCategory::Raw, initial_bytes)
        .expect("ingress memory");
    let mut prepared = crate::scribe::preprocess::prepare_append(
        crate::scribe::preprocess::AdmittedAppend {
            batch_id,
            request_id: uuid::Uuid::now_v7(),
            ingested_at_micros: 0,
            rows: crate::scribe::preprocess::AdmittedRows::Projected(rows),
            measured_wire_bytes: initial_bytes,
            reservation,
            memory,
            tenant: key.tenant,
            table: key.table,
            partition_scheme: crate::catalog::PartitionScheme::time_only(
                crate::catalog::TimeAxis::new("event_time", key.partition.time().granularity()),
            ),
            queued_at: std::time::Instant::now(),
            durable_ack: None,
            profile: Arc::default(),
        },
        &crate::scribe::preprocess::EncoderContexts::default(),
    )
    .expect("prepared append");
    let prepared_bytes = prepared.prepared_bytes;
    prepared
        .memory
        .as_mut()
        .expect("prepared lease")
        .resize_ingress(prepared_bytes)
        .expect("prepared bytes fit the test budget");
    prepared
}

/// Builds one ACK-observed group for exact batch identities under `key`.
///
/// Returns the appends and, in the same order, the receivers their durable
/// ACKs are delivered on, so a crash/retry test can prove which batches
/// acknowledged.
///
/// # Panics
///
/// Panics under the same conditions as [`prepared_append_for_key`].
fn acked_group_for_key(
    budget: &crate::resources::ScribeResources,
    key: &SealKey,
    batch_ids: &[uuid::Uuid],
) -> (
    Vec<PreparedAppend>,
    Vec<
        tokio::sync::oneshot::Receiver<
            Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
        >,
    >,
) {
    batch_ids
        .iter()
        .map(|batch_id| {
            let mut append = prepared_append_for_key(budget, key.clone(), *batch_id);
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            append.durable_ack = Some(ack_tx);
            (append, ack_rx)
        })
        .unzip()
}

/// Replays `wal`'s directory into `owner` exactly as startup recovery does.
///
/// The production replay lane streams every recorded lane to the one sender
/// while this test drives the owner's own command loop, so replayed
/// generations pass through the real fence and memtable path.
///
/// # Panics
///
/// Panics if replay fails or finishes without a completed stream.
async fn replay_into_owner(
    owner: &mut ShardOwner,
    wal: &Arc<WalWriter>,
    stream: StreamIdentity,
    command_tx: mpsc::Sender<ShardCommand>,
    budget: &crate::resources::ScribeResources,
) {
    let shard_senders = vec![command_tx];
    let replay_lane = ScribeWalIoPool::new(1);
    let replay = replay_lane.submit(ScribeWalIoOp::ReplayDirectoryStream {
        path: wal.base_dir().to_path_buf(),
        wal: Arc::clone(wal),
        recovery_stream: stream,
        shard_senders,
        memory: budget.clone(),
        cancelled: Arc::new(AtomicBool::new(false)),
        fences: None,
    });
    tokio::pin!(replay);
    let replayed = loop {
        tokio::select! {
            result = &mut replay => break result,
            Some(command) = owner.receiver.recv() => {
                owner.handle_command(command).await;
            }
        }
    };
    assert!(matches!(
        replayed.expect("replay"),
        ScribeWalIoResult::ReplayStreamCompleted { .. }
    ));
}

/// Lists deterministic relative WAL file paths and lengths beneath one test root.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when a WAL test directory cannot be
/// enumerated or one file's metadata cannot be read.
fn wal_file_snapshot(
    root: &std::path::Path,
) -> Result<Vec<(std::path::PathBuf, u64)>, ScribeError> {
    /// Recursively appends file-relative entries for one WAL snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a directory, entry, metadata,
    /// or relative path cannot be read while walking the test WAL root.
    fn visit(
        root: &std::path::Path,
        directory: &std::path::Path,
        files: &mut Vec<(std::path::PathBuf, u64)>,
    ) -> Result<(), ScribeError> {
        for entry in std::fs::read_dir(directory).map_err(|error| ScribeError::Internal {
            detail: format!("WAL snapshot directory read failed: {error}"),
        })? {
            let entry = entry.map_err(|error| ScribeError::Internal {
                detail: format!("WAL snapshot directory entry failed: {error}"),
            })?;
            let path = entry.path();
            let metadata = entry.metadata().map_err(|error| ScribeError::Internal {
                detail: format!("WAL snapshot metadata read failed: {error}"),
            })?;
            if metadata.is_dir() {
                visit(root, &path, files)?;
            } else if metadata.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("WAL snapshot relative path failed: {error}"),
                    })?;
                files.push((relative.to_path_buf(), metadata.len()));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(root, root, &mut files)?;
    files.sort_unstable();
    Ok(files)
}

/// Builds the immutable generation paired with one frozen owner bucket.
fn owner_generation(
    key: &SealKey,
    frozen: &crate::scribe::memtable::FrozenMemtable,
    stream: StreamIdentity,
    wal: WalHandle,
) -> Arc<ImmutableGeneration> {
    Arc::new(ImmutableGeneration {
        table_key: (key.tenant, key.table.clone()),
        seal_key: key.clone(),
        generation_id: crate::scribe::persistence::GenerationId(frozen.seal_id),
        stream,
        wal_lsn_min: WalLsn::new(1),
        wal_lsn_max: WalLsn::new(1),
        wal_segments: Vec::new(),
        wal,
        rows: frozen.batches.clone(),
        schema: Arc::clone(&frozen.schema),
        append_metas: frozen.metas.clone(),
        row_count: frozen.row_count(),
        arrow_bytes: frozen.arrow_bytes,
        charge: Arc::clone(&frozen.charge),
        replay_identity: std::sync::Mutex::new(None),
        opened_at: frozen.opened_at,
        closed_at: frozen.closed_at,
        shard_id: frozen.shard_id,
    })
}

/// Owner rows on July `day`, 2026, with one Variant column `attrs` parsed from `json`.
fn owner_variant_batch(day: u32, json: &[&str]) -> RecordBatch {
    let event_micros = NaiveDate::from_ymd_opt(2026, 7, day)
        .and_then(|date| date.and_hms_opt(12, 0, 0))
        .expect("valid event timestamp")
        .and_utc()
        .timestamp_micros();
    let text: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from(json.to_vec()));
    let attrs: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&text)
        .expect("valid JSON")
        .into();
    let attrs = arrow::compute::cast(&attrs, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the stored shape");
    let rows = i64::try_from(json.len()).expect("test row count fits i64");
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            wyrd_types::variant::variant_field("attrs", true),
        ])),
        vec![
            Arc::new(Int64Array::from_iter_values(0..rows)),
            Arc::new(
                TimestampMicrosecondArray::from(vec![event_micros; json.len()])
                    .with_timezone("UTC"),
            ),
            attrs,
        ],
    )
    .expect("owner Variant batch")
}

/// The `attrs` values of every readable row of `key`'s table, as JSON, and whether any
/// retained batch of the table holds `attrs` shredded.
fn readable_attrs(memtable: &Memtable, key: &SealKey) -> Vec<String> {
    let mut values = Vec::new();
    for readable in memtable
        .readable_batches(key.tenant, &key.table)
        .expect("readable rows")
    {
        if readable.partition_day != key.partition.time() {
            continue;
        }
        let attrs = readable.batch.column_by_name("attrs").expect("attrs");
        assert_eq!(
            attrs.data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "capture reads the logical Variant storage"
        );
        let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
        values.extend(json.iter().map(|value| value.expect("non-null").to_owned()));
    }
    values
}

/// The `attrs` values, as JSON, of the rows a capture of `key`'s partition
/// returns under the SQL `filter`, planned over `logical`; each batch must
/// come back in the logical Variant storage.
fn filtered_attrs(
    memtable: &Memtable,
    key: &SealKey,
    logical: &arrow::datatypes::SchemaRef,
    filter: &str,
) -> Vec<String> {
    let context = datafusion::prelude::SessionContext::new();
    let df_schema =
        datafusion::common::DFSchema::try_from(Arc::clone(logical)).expect("logical schema");
    let predicate = context
        .create_physical_expr(
            context
                .parse_sql_expr(filter, &df_schema)
                .expect("filter parses"),
            &df_schema,
        )
        .expect("filter plans");
    let pruning =
        crate::scan_sizing::BatchPruning::try_new(logical, predicate).expect("pruning plans");
    let capture =
        crate::scribe::memtable::LiveCapture::take([memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
    let day = key.partition.time();
    let read = capture
        .read(
            &(day..=day),
            logical.fields(),
            Some(&pruning),
            None,
            &crate::scribe::memtable::tests::unbounded_pool(),
        )
        .expect("capture reads");
    let mut values = Vec::new();
    for readable in read.evaluated().expect("batches evaluate") {
        let attrs = readable.batch.column_by_name("attrs").expect("attrs");
        assert_eq!(
            attrs.data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "a filtered capture reads the logical Variant storage"
        );
        let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
        values.extend(json.iter().map(|value| value.expect("non-null").to_owned()));
    }
    values
}

/// Each WAL slice's logical schema fingerprint and data digest, in order.
fn wal_identity(
    append: &PreparedAppend,
) -> Vec<([u8; 32], crate::tables::identity::ContentDigest)> {
    let PreparedSliceSet::Materialized(slices) = &append.slices;
    slices
        .iter()
        .map(|slice| {
            (
                slice.wal_append.schema_fingerprint,
                slice.wal_append.logical_data_digest,
            )
        })
        .collect()
}

/// Asserts a processed group left no prepared or raw bytes and that the
/// owner's active ledger matches the root's active category.
///
/// # Panics
///
/// Panics when any of those charges diverge.
fn assert_group_memory_settled(owner: &ShardOwner, budget: &crate::resources::ScribeResources) {
    assert_eq!(budget.category_bytes(MemoryCategory::Prepared), 0);
    assert_eq!(budget.category_bytes(MemoryCategory::Raw), 0);
    assert_eq!(
        owner.memory_ownership.active_bytes(),
        budget.category_bytes(MemoryCategory::Active),
    );
}

/// Learns a shredding layout from `rows` and installs it for `key`'s
/// table definition.
///
/// # Panics
///
/// Panics when the sample cannot be offered or does not shred `attrs`.
fn install_learned_layout(
    owner: &ShardOwner,
    budget: &crate::resources::ScribeResources,
    key: &SealKey,
    rows: &RecordBatch,
) {
    let logical = rows.schema();
    let mut sampler = iceberg::writer::file_writer::variant_shredding::VariantSampler::new(
        &logical,
        crate::parquet::writer_properties::BIFROST_VARIANT_SHREDDING,
        0,
        &[rows.num_rows()],
    );
    sampler.offer(rows, &[0, 0], 0).expect("sample offer");
    let learned = sampler.layout();
    assert!(!learned.is_unshredded(), "the sample shreds `attrs`");
    owner.variant_layouts.install(
        budget,
        (key.tenant, key.table.clone(), key.table_version),
        Arc::clone(&logical),
        learned,
    );
}

/// Asserts the `fresh` generation retains shredded rows under its
/// canonical WAL identity and the `cold` generation stays canonical.
///
/// # Panics
///
/// Panics when either generation cannot freeze or retains another layout
/// or WAL identity.
fn assert_generation_layouts(
    memtable: &Memtable,
    fresh: &SealKey,
    cold: &SealKey,
    logical: &arrow::datatypes::SchemaRef,
    next_wal: &[([u8; 32], crate::tables::identity::ContentDigest)],
) {
    let retained = memtable.freeze(fresh).expect("freeze fresh");
    assert_eq!(
        retained.schema, *logical,
        "the generation's schema is logical"
    );
    for batch in retained.batches.iter() {
        assert_ne!(
            batch
                .schema()
                .field_with_name("attrs")
                .expect("attrs")
                .data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "the new generation retains shredded rows"
        );
    }
    for meta in &retained.metas {
        assert!(
            next_wal.iter().any(|(schema, digest)| {
                *schema == meta.schema_fingerprint && *digest == meta.data_digest
            }),
            "the retained slice keeps its canonical WAL identity"
        );
    }
    let canonical = memtable.freeze(cold).expect("freeze cold");
    for batch in canonical.batches.iter() {
        assert_eq!(
            batch.schema(),
            *logical,
            "the cold generation stays canonical"
        );
    }
}

/// Fences `spent` for `key` under `version` with a slice-set digest no
/// retry in the test matches.
///
/// # Panics
///
/// Panics when the fence row cannot be inserted.
async fn fence_spent_batch(
    superuser: &sqlx::PgPool,
    key: &SealKey,
    spent: uuid::Uuid,
    version: wyrd_spec::vala::ids::TableVersion,
) {
    sqlx::query(
        "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, \
         batch_id, table_version, slice_set_digest, slice_count, wal_node_id, \
         wal_writer_epoch, wal_shard_id, wal_segment_sequence, wal_lsn_min, \
         wal_lsn_max, request_id, ingested_at) \
         VALUES ($1, $2, $3, $4, $5, 1, $6, 1, 0, 0, 0, 0, $7, statement_timestamp())",
    )
    .bind(key.tenant.as_uuid())
    .bind(key.table.fqn())
    .bind(spent)
    .bind(version.get())
    .bind([0xEE_u8; 16].as_slice())
    .bind(uuid::Uuid::now_v7())
    .bind(uuid::Uuid::now_v7())
    .execute(superuser)
    .await
    .expect("fence the spent batch under version 2");
}

/// Builds a default-config WAL writer and shard-0 handle for one owner test.
///
/// The returned temporary directory must be held by the caller: dropping it
/// removes the WAL root out from under the writer. Shard 0 is used because
/// these tests drive a single owner and never exercise routing.
///
/// # Panics
///
/// Panics if the temporary directory, WAL writer, or shard handle cannot be
/// created.
fn retirement_wal_fixture() -> (tempfile::TempDir, StreamIdentity, Arc<WalWriter>, WalHandle) {
    let wal_root = tempfile::tempdir().expect("retirement WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("retirement WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("retirement WAL handle");
    (wal_root, stream, wal, wal_handle)
}
