/// The claim-merge lane takes the CPUs the persistence lane leaves free.
///
/// # Panics
///
/// Panics when the merge lane oversubscribes the pod, drops below one
/// thread, or exceeds the claim budget.
#[test]
fn merge_lane_threads_leave_the_persistence_lane_its_cpus() {
    assert_eq!(
        super::merge_lane_threads(8, 2, 4),
        4,
        "capped by the budget"
    );
    assert_eq!(super::merge_lane_threads(8, 6, 4), 2, "only the free CPUs");
    assert_eq!(
        super::merge_lane_threads(2, 2, 4),
        1,
        "never below one thread"
    );
    assert_eq!(
        super::merge_lane_threads(4, 0, 0),
        1,
        "an empty budget still merges"
    );
}

use super::*;
use std::future::Future;
use std::panic::AssertUnwindSafe;
#[cfg(feature = "test-support")]
use std::path::PathBuf;
use std::task::{Context, Poll};

#[cfg(feature = "test-support")]
use crate::resources::BifrostRuntimeResources;
use crate::test_support::{SpanCaptureSubscriber, has_span_outcome};

/// Builds a persistence owner with empty queues for finalizer-only tests.
fn test_runtime() -> PersistenceRuntime {
    let (sender, _receiver) = mpsc::channel(1);
    PersistenceRuntime {
        sender: Arc::new(Mutex::new(Some(sender))),
        queued: Arc::new(AtomicUsize::new(0)),
        queued_bytes: Arc::new(AtomicUsize::new(0)),
        drained: Arc::new(Notify::new()),
        tasks: Arc::new(Mutex::new(Vec::new())),
        abort_handles: Arc::new(Mutex::new(Vec::new())),
        reconciler: None,
        recovery_wal: None,
        recovery_operator: None,
        recovery_memory: None,
        worker: None,
        require_usage_emitter: false,
    }
}

/// Polls one visibility join without timing or runtime scheduling.
fn poll_visibility(future: std::pin::Pin<&mut impl Future<Output = ()>>) -> Poll<()> {
    let waker = futures_util::task::noop_waker();
    future.poll(&mut Context::from_waker(&waker))
}

/// Automatic visibility remains open until the shard acknowledgment succeeds.
#[test]
fn automatic_visibility_waits_for_successful_shard_acknowledgment() {
    let subscriber = SpanCaptureSubscriber::default();
    let records = Arc::clone(&subscriber.records);
    let closed = Arc::clone(&subscriber.closed);
    tracing::subscriber::with_default(subscriber, || {
        let (sender, receiver) = oneshot::channel();
        let mut future = Box::pin(finish_visibility_publication(
            super::VisibilityPublishGuard::new(),
            true,
            true,
            receiver,
        ));
        assert!(poll_visibility(future.as_mut()).is_pending());
        assert!(closed.lock().expect("closed spans").is_empty());
        sender.send(Ok(())).expect("shard success");
        assert!(poll_visibility(future.as_mut()).is_ready());
        drop(future);
    });
    assert!(has_span_outcome(
        &records,
        "bifrost.scribe.visibility.publish",
        "success"
    ));
}

/// Shard failure closes automatic visibility as failed.
#[test]
fn automatic_visibility_maps_shard_failure_to_failed() {
    let subscriber = SpanCaptureSubscriber::default();
    let records = Arc::clone(&subscriber.records);
    tracing::subscriber::with_default(subscriber, || {
        let (sender, receiver) = oneshot::channel();
        sender
            .send(Err("publication failed".to_owned()))
            .expect("shard failure");
        let mut future = Box::pin(finish_visibility_publication(
            super::VisibilityPublishGuard::new(),
            true,
            true,
            receiver,
        ));
        assert!(poll_visibility(future.as_mut()).is_ready());
    });
    assert!(has_span_outcome(
        &records,
        "bifrost.scribe.visibility.publish",
        "failed"
    ));
}

/// Mailbox delivery failure closes automatic visibility as failed.
#[test]
fn automatic_visibility_maps_mailbox_failure_to_failed() {
    let subscriber = SpanCaptureSubscriber::default();
    let records = Arc::clone(&subscriber.records);
    tracing::subscriber::with_default(subscriber, || {
        let (_sender, receiver) = oneshot::channel();
        let mut future = Box::pin(finish_visibility_publication(
            super::VisibilityPublishGuard::new(),
            true,
            false,
            receiver,
        ));
        assert!(poll_visibility(future.as_mut()).is_ready());
    });
    assert!(has_span_outcome(
        &records,
        "bifrost.scribe.visibility.publish",
        "failed"
    ));
}

/// A dropped shard acknowledgment closes automatic visibility as cancelled.
#[test]
fn automatic_visibility_maps_dropped_acknowledgment_to_cancelled() {
    let subscriber = SpanCaptureSubscriber::default();
    let records = Arc::clone(&subscriber.records);
    tracing::subscriber::with_default(subscriber, || {
        let (sender, receiver) = oneshot::channel::<Result<(), String>>();
        drop(sender);
        let mut future = Box::pin(finish_visibility_publication(
            super::VisibilityPublishGuard::new(),
            true,
            true,
            receiver,
        ));
        assert!(poll_visibility(future.as_mut()).is_ready());
    });
    assert!(has_span_outcome(
        &records,
        "bifrost.scribe.visibility.publish",
        "cancelled"
    ));
}

/// Cancelling the pending join drops its armed guard as cancelled.
#[test]
fn automatic_visibility_maps_task_cancellation_to_cancelled() {
    let subscriber = SpanCaptureSubscriber::default();
    let records = Arc::clone(&subscriber.records);
    tracing::subscriber::with_default(subscriber, || {
        let (_sender, receiver) = oneshot::channel::<Result<(), String>>();
        let mut visibility = super::VisibilityPublishGuard::new();
        visibility.arm_cancellation();
        let mut future = Box::pin(finish_visibility_publication(
            visibility, true, true, receiver,
        ));
        assert!(poll_visibility(future.as_mut()).is_pending());
        drop(future);
    });
    assert!(has_span_outcome(
        &records,
        "bifrost.scribe.visibility.publish",
        "cancelled"
    ));
}

/// Real minimal persistence owner and dependencies retained for one queue transition.
#[cfg(feature = "test-support")]
struct IdlePersistenceFixture {
    /// Runtime under causal telemetry test.
    runtime: Arc<PersistenceRuntime>,
    /// WAL handle used by the representative generation.
    wal: Arc<WalWriter>,
    /// Stream identity shared by runtime and generation.
    stream: StreamIdentity,
    /// Tenant that owns the representative generation.
    tenant: wyrd_spec::DataTenantId,
    /// Database retained until worker shutdown completes, and the source of
    /// the tenant connection the fixture registers its control row through.
    database: wyrd_dev_fixtures::pg::PgFixture,
    /// Authority registry the fixture registers its generation in.
    ///
    /// Production registers at memtable freeze; this fixture has no
    /// memtable, so it performs the same registration itself rather than
    /// letting staging advance an authority nothing ever held.
    hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
    /// WAL directory retained until worker shutdown completes.
    _wal_root: tempfile::TempDir,
    /// Scratch namespace roots retained until worker shutdown completes.
    _scratch_root: tempfile::TempDir,
}

#[cfg(feature = "test-support")]
impl IdlePersistenceFixture {
    /// Builds Scribe-only runtime resources over the fixture's real volume roots.
    ///
    /// The snapshot is injected rather than probed so the fixture's capacity
    /// is deterministic across machines, and only the Scribe role is
    /// composed so the test exercises a single role's floor. The volume
    /// roots are the fixture's real directories, so the WAL, output, and
    /// scratch accounting under test is measured against actual files.
    ///
    /// # Panics
    ///
    /// Panics if the injected snapshot and policy cannot produce valid
    /// Bifrost runtime resources.
    fn scribe_only_runtime_resources(
        scratch_root: &Path,
        wal_root: &Path,
        scribe_stage: PathBuf,
        scribe_output: PathBuf,
    ) -> BifrostRuntimeResources {
        BifrostRuntimeResources::from_snapshot(
            crate::resources::SystemResourceSnapshot {
                memory_limit_bytes: 2 * 1024 * 1024 * 1024,
                effective_cpu: 2,
                scratch_capacity_bytes: 2 * 1024 * 1024 * 1024,
                scratch_available_bytes: 2 * 1024 * 1024 * 1024,
                memory_source: crate::resources::ResourceSource::Injected,
                cpu_source: crate::resources::ResourceSource::Injected,
            },
            crate::resources::BifrostResourcePolicy {
                roles: std::collections::BTreeSet::from([crate::resources::BifrostRole::Scribe]),
                process_memory_limit_bytes: None,
                server_memory_min_bytes: None,
                bifrost_memory_limit_bytes: None,
                scratch_limit_bytes: None,
                effective_cpu: None,
                scribe_workers: crate::resources::ScribeWorkerOverrides::default(),
                oracle_query_slot_limit: None,
                oracle_partition_scan_bytes: None,
                scratch_root: Some(scratch_root.to_owned()),
                volume_roots: Some(crate::resources::BifrostVolumeRoots {
                    wal: wal_root.to_owned(),
                    scribe_stage,
                    scribe_output_scratch: scribe_output,
                }),
            },
        )
        .expect("test Bifrost resources")
    }

    /// Starts one real persistence runtime before it accepts work.
    ///
    /// # Panics
    ///
    /// Panics when the Postgres fixture, its superuser pool, the temporary
    /// WAL or scratch roots, the cluster-node seed row, or the persistence
    /// runtime itself cannot be set up.
    async fn start() -> Self {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let tenant = database.data_tenant_id();
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let scratch_root = tempfile::tempdir().expect("scratch directory");
        let scribe_stage = wal_root.path().join("scribe-stage");
        let scribe_output = scratch_root.path().join("scribe-output");
        for root in [&scribe_stage, &scribe_output] {
            std::fs::create_dir(root).expect("test volume root");
        }
        let node_id = crate::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node_id, crate::stream_identity::WriterEpoch::new(1));
        let superuser = database.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO vala.cluster_nodes (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at) VALUES ($1,$2,'scribe','127.0.0.1:1',$3,now(),now()) ON CONFLICT (data_tenant_id,node_id,role) DO UPDATE SET fencing_token=EXCLUDED.fencing_token,heartbeat_at=now()",
        )
        .bind(wyrd_spec::DataTenantId::SYSTEM_OWNER.as_uuid())
        .bind(node_id.as_uuid())
        .bind(1_i64)
        .execute(&superuser)
        .await
        .expect("register Scribe publication fence");
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node_id.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        std::fs::create_dir_all(
            crate::scribe::replay::shard_manifest_path(wal_root.path(), stream, 0)
                .parent()
                .expect("shard directory"),
        )
        .expect("WAL shard directory");
        let runtime_resources = Self::scribe_only_runtime_resources(
            scratch_root.path(),
            wal_root.path(),
            scribe_stage,
            scribe_output,
        );
        let roles = runtime_resources
            .compose_roles()
            .expect("test role resources");
        let memory = roles.scribe().expect("test Scribe resources");
        let hot_sources = Arc::new(crate::scribe::hot_source::ScribeHotSourceRegistry::new());
        let runtime = PersistenceRuntime::start(
            ScribePersistenceConfig::new(Arc::new(database.vala_postgres().clone()), 1, 1)
                .with_operator_pool(database.operator_pool().clone()),
            PersistenceRuntimeContext {
                operator: Arc::new(object_store::memory::InMemory::new()),
                wal: Arc::clone(&wal),
                persistence_cpu: ScribePersistenceCpuPool::new(1),
                actor_stream: stream,
                memory,
                staging_file_publisher: None,
                geometry: crate::scribe::geometry::ScribeGeometry::default(),
                hot_sources: Arc::clone(&hot_sources),
                catalog: None,
                usage_emitter: Arc::new(std::sync::RwLock::new(None)),
                ingress_observer: Arc::new(std::sync::OnceLock::new()),
                variant_layouts: Arc::default(),
                faults: PersistenceFaults::default(),
            },
            &Handle::current(),
        );
        Self {
            runtime,
            wal,
            stream,
            tenant,
            database,
            hot_sources,
            _wal_root: wal_root,
            _scratch_root: scratch_root,
        }
    }

    /// Builds the one bounded generation this fixture submits.
    ///
    /// Every field is fixed — one row, one audit event, one append meta,
    /// LSN 1, shard 0 — so the queue gauges the caller asserts on move by a
    /// known amount rather than by whatever a randomized fixture produced.
    /// The WAL handle is taken from the fixture's real writer so the
    /// persistence worker exercises a genuine durable path.
    ///
    /// # Panics
    ///
    /// Panics if the fixture's WAL writer has no shard-0 handle.
    fn fixture_generation(
        &self,
        table: crate::catalog::TableRef,
        seal_key: &SealKey,
        rows: Vec<arrow::record_batch::RecordBatch>,
        schema: Arc<arrow::datatypes::Schema>,
        batch_id: uuid::Uuid,
    ) -> Arc<ImmutableGeneration> {
        Arc::new(ImmutableGeneration {
            table_key: (self.tenant, table),
            seal_key: seal_key.clone(),
            generation_id: GenerationId(1),
            stream: self.stream,
            wal_lsn_min: WalLsn::new(1),
            wal_lsn_max: WalLsn::new(1),
            wal_segments: Vec::new(),
            wal: self.wal.handle_for_shard(0).expect("WAL handle"),
            rows: rows.into(),
            schema,
            append_metas: vec![crate::scribe::wal::ScribeAppendMeta {
                batch_id: *batch_id.as_bytes(),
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
                seal_key: seal_key.to_string(),
            }],
            row_count: 1,
            arrow_bytes: 1,
            charge: Arc::default(),
            replay_identity: Mutex::new(None),
            opened_at: std::time::Instant::now(),
            closed_at: std::time::Instant::now(),
            shard_id: 0,
            usage: None,
            oldest_usage_at_micros: None,
        })
    }

    /// Returns the physical Arrow schema every fixture generation writes.
    ///
    /// Registration and submission must agree exactly: the write recipe is
    /// re-canonicalized against the sealed schema, so a column present in
    /// one and absent from the other fails the seal closed.
    fn fixture_schema() -> Arc<arrow::datatypes::Schema> {
        Arc::new(arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new(
                "event_time",
                arrow::datatypes::DataType::Timestamp(
                    arrow::datatypes::TimeUnit::Microsecond,
                    Some("+00:00".into()),
                ),
                false,
            ),
            arrow::datatypes::Field::new("value", arrow::datatypes::DataType::Int64, false),
            crate::tables::fields::ts_us_utc(wyrd_spec::vala::WYRD_INGESTED_AT, false),
        ]))
    }

    /// Registers the control row the seal path resolves its write recipe from.
    ///
    /// The fixture drives the persistence worker directly rather than through
    /// the catalog, so it owns the one registration the worker requires. The
    /// layout partitions daily on the fixture's `event_time`, matching the
    /// day partition the generation seals into.
    async fn register_control_row(&self, table: &crate::catalog::TableRef) {
        let fqn = table.fqn();
        let layout = crate::catalog::layout::PhysicalLayout::resolve(
            &fqn,
            &Self::fixture_schema(),
            Some(&crate::tables::daily_layout("event_time", Vec::new(), &[])),
        )
        .expect("the fixture schema resolves");
        let mut conn = self
            .database
            .vala_postgres()
            .tenant_conn(self.tenant)
            .await
            .expect("fixture tenant connection");
        vala_sql::queries::olap_catalog::upsert_table(
            &mut conn,
            uuid::Uuid::now_v7().as_bytes(),
            &fqn,
            &[0_u8; 32],
            &serde_json::to_value(layout.to_wire()).expect("canonical layout encodes"),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("register the fixture control row");
        conn.commit().await.expect("commit the fixture control row");
    }

    /// Submits one bounded generation and waits for its real worker completion.
    async fn submit_and_drain(&self) {
        let table = crate::catalog::TableRef::new(
            crate::namespaces::BifrostNamespace::Bifrost,
            "idle_queue",
        );
        let seal_key = SealKey::new(
            self.tenant,
            table.clone(),
            crate::test_support::day_partition(2026, 1, 1),
        );
        let binding = TenantTableBinding::resolve((self.tenant, table.clone())).expect("binding");
        self.hot_sources
            .register_memtable(
                &seal_key,
                crate::scribe::hot_source::GenerationOrdinal::new(0, 1),
            )
            .expect("the fixture generation registers once");
        let batch_id = uuid::Uuid::now_v7();
        self.register_control_row(&table).await;
        let schema = Self::fixture_schema();
        let rows = vec![
            arrow::record_batch::RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(
                        arrow::array::TimestampMicrosecondArray::from(vec![
                            1_767_225_600_000_000_i64,
                        ])
                        .with_timezone("+00:00"),
                    ),
                    Arc::new(arrow::array::Int64Array::from(vec![1_i64])),
                    Arc::new(
                        arrow::array::TimestampMicrosecondArray::from(vec![
                            1_767_225_600_000_000_i64,
                        ])
                        .with_timezone("+00:00"),
                    ),
                ],
            )
            .expect("valid persistence fixture batch"),
        ];
        let (completion_tx, mut completion_rx) = mpsc::channel(1);
        self.runtime
            .try_submit(PersistenceJob {
                generation: self.fixture_generation(table, &seal_key, rows, schema, batch_id),
                binding,
                completion_tx,
                completion_waiter: None,
                order: crate::scribe::persistence::StagingOrder::default(),
            })
            .expect("bounded persistence submission");
        let completion = completion_rx.recv().await.expect("persistence completion");
        let crate::scribe::shards::ShardCommand::PersistenceComplete {
            completion,
            visibility_result,
            ..
        } = completion
        else {
            panic!("worker must return one persistence completion");
        };
        assert!(
            completion.error.is_none(),
            "persistence completion failed before visibility acknowledgment: {:?}",
            completion.error
        );
        visibility_result
            .send(Ok(()))
            .expect("visibility acknowledgment");
        self.runtime.close();
        self.runtime.drain().await;
        self.runtime.abort_retained();
        self.runtime.clear_retained_join_handles();
    }
}

/// Persistence queue state is observable as zero before the runtime accepts work.
#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "test-support")]
async fn persistence_runtime_registers_idle_queue_gauges() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let fixture = IdlePersistenceFixture::start().await;

    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .gauges
            .keys()
            .filter(|series| series.starts_with("bifrost_scribe_persistence_queue_"))
            .count(),
        1
    );
    assert_eq!(
        snapshot
            .gauges
            .get("bifrost_scribe_persistence_queue_depth"),
        Some(&0.0)
    );

    fixture.submit_and_drain().await;

    let drained = recorder.snapshot();
    assert_eq!(
        drained.gauges.get("bifrost_scribe_persistence_queue_depth"),
        Some(&0.0)
    );
}

/// Per-member raw and encoded bytes are counted after a durable persist.
///
/// Drives one complete `persist_once` through the real persistence runtime
/// using the [`IdlePersistenceFixture`] and asserts that
/// `bifrost_scribe_persistence_raw_bytes_total` and
/// `bifrost_scribe_persistence_encoded_bytes_total` are each incremented by
/// a positive amount (the Arrow and Parquet-encoded sizes).
#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "test-support")]
async fn persist_once_counts_encoded_bytes() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let fixture = IdlePersistenceFixture::start().await;
    fixture.submit_and_drain().await;

    let encoded_bytes = recorder
        .snapshot()
        .counters
        .get("bifrost_scribe_persistence_encoded_bytes_total")
        .copied();
    assert!(
        encoded_bytes.is_some_and(|bytes| bytes > 0),
        "encoded bytes must be counted after persist_once"
    );
    let raw_bytes = recorder
        .snapshot()
        .counters
        .get("bifrost_scribe_persistence_raw_bytes_total")
        .copied();
    assert!(
        raw_bytes.is_some_and(|bytes| bytes > 0),
        "raw bytes must be counted after persist_once"
    );
}

/// Poisons a registry to prove shutdown recovers its retained state.
fn poison_registry<T>(registry: &Mutex<T>) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _guard = registry
            .lock()
            .expect("registry is healthy before poisoning");
        panic!("intentional registry poison");
    }));
}

/// Proves persistence cancellation works while the join registry is held.
#[tokio::test]
async fn abort_retained_cancels_worker_when_join_registry_is_contended() {
    let runtime = test_runtime();
    let task = tokio::spawn(std::future::pending::<()>());
    let abort = task.abort_handle();
    runtime.abort_handles.lock().unwrap().push(abort.clone());
    runtime.tasks.lock().unwrap().push(task);
    let tasks_guard = runtime.tasks.lock().unwrap();

    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let aborted = metrics::with_local_recorder(&recorder, || runtime.abort_retained());
    assert_eq!(aborted, 1);
    assert_eq!(runtime.abort_retained(), 0);
    assert!(runtime.abort_handles.lock().unwrap().is_empty());
    drop(tasks_guard);
    tokio::task::yield_now().await;
    assert!(abort.is_finished());
    assert_eq!(
        recorder
            .snapshot()
            .counters
            .get("bifrost_scribe_persistence_worker_abort_total"),
        Some(&1)
    );
    runtime.clear_retained_join_handles();
    assert!(runtime.tasks.lock().unwrap().is_empty());
}

/// Proves poisoned persistence registries still cancel and clean owners.
#[tokio::test]
async fn abort_retained_recovers_poisoned_registries() {
    let runtime = test_runtime();
    let task = tokio::spawn(std::future::pending::<()>());
    let abort = task.abort_handle();
    runtime.abort_handles.lock().unwrap().push(abort.clone());
    runtime.tasks.lock().unwrap().push(task);
    poison_registry(&runtime.tasks);
    poison_registry(&runtime.abort_handles);

    assert_eq!(runtime.abort_retained(), 1);
    tokio::task::yield_now().await;
    assert!(abort.is_finished());
    let handles = match runtime.abort_handles.lock() {
        Ok(handles) => handles,
        Err(poisoned) => poisoned.into_inner(),
    };
    assert!(handles.is_empty());
    runtime.clear_retained_join_handles();
    let tasks = match runtime.tasks.lock() {
        Ok(tasks) => tasks,
        Err(poisoned) => poisoned.into_inner(),
    };
    assert!(tasks.is_empty());
}

/// The persistence stage split emits one histogram per closed stage label.
///
/// Proves [`record_persist_stage`] records into
/// `bifrost_scribe_persist_stage_seconds{stage}` under the closed
/// [`super::PERSIST_STAGES`] set and carries no identity labels, so the
/// split extends the end-to-end publication histogram without leaking tenant
/// or table dimensions.
#[test]
fn persist_stage_histograms_split_by_stage() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        for stage in super::PERSIST_STAGES {
            record_persist_stage(stage, std::time::Instant::now());
        }
    });
    let snapshot = recorder.snapshot();
    for stage in super::PERSIST_STAGES {
        let key = format!("bifrost_scribe_persist_stage_seconds{{stage=\"{stage}\"}}");
        assert!(
            snapshot.histograms.contains_key(&key),
            "missing stage histogram {key}"
        );
    }
    // Match forbidden label *keys* (`name="`), not value substrings.
    assert!(!snapshot.histograms.keys().any(|key| {
        ["tenant", "table", "path", "request", "node", "error", "sql"]
            .iter()
            .any(|forbidden| key.contains(&format!("{forbidden}=\"")))
    }));
}

/// Real-SQL recovery state for one Scribe node's staged publications.
///
/// Holds the Postgres fixture, the WAL root whose `staged` namespace keeps
/// publication manifests, and the same mover, fenced reconciler, and memory
/// owner [`PersistenceRuntime::recover_staged_publications`] runs startup
/// recovery with.
struct PublicationRecoveryFixture {
    /// Database retained for the test, holding the node's fence row.
    database: wyrd_dev_fixtures::pg::PgFixture,
    /// WAL root whose staged namespace holds the publication manifests.
    wal_root: tempfile::TempDir,
    /// Store the published objects live in.
    objects: Arc<object_store::memory::InMemory>,
    /// Startup-recovery mover over the WAL root and `objects`.
    mover: ScribeStageMover,
    /// Fenced reconciler publishing as `actor`.
    reconciler: ScribePublicationReconciler,
    /// Root memory owner charging recovery's transfer buffer.
    memory: ScribeResources,
    /// Live publication actor whose fence row is registered.
    actor: StreamIdentity,
}

impl PublicationRecoveryFixture {
    /// Starts Postgres and registers `actor`'s live publication fence.
    ///
    /// # Panics
    ///
    /// Panics when the fixture database, its superuser pool, the fence
    /// row, or the temporary WAL root cannot be set up.
    async fn start() -> Self {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let node_id = crate::stream_identity::NodeId::generate();
        let actor = StreamIdentity::new(node_id, crate::stream_identity::WriterEpoch::new(1));
        sqlx::query(
            "INSERT INTO vala.cluster_nodes (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at) VALUES ($1,$2,'scribe','127.0.0.1:1',$3,now(),now())",
        )
        .bind(wyrd_spec::DataTenantId::SYSTEM_OWNER.as_uuid())
        .bind(node_id.as_uuid())
        .bind(1_i64)
        .execute(&database.superuser_pool().expect("superuser pool"))
        .await
        .expect("register Scribe publication fence");
        let wal_root = tempfile::tempdir().expect("WAL root");
        let objects = Arc::new(object_store::memory::InMemory::new());
        let mover = ScribeStageMover::new(wal_root.path(), objects.clone());
        let reconciler = ScribePublicationReconciler::new(
            database.operator_pool().clone(),
            actor,
            PersistenceFaults::default(),
        );
        Self {
            database,
            wal_root,
            objects,
            mover,
            reconciler,
            memory: ScribeResources::for_test(),
            actor,
        }
    }

    /// Uploads one object holding `content` and durably records the
    /// one-row publication covering WAL LSNs `lsn`, as a process that
    /// crashed after streaming and before post-commit cleanup leaves it.
    /// Returns the publication's rows.
    ///
    /// # Panics
    ///
    /// Panics when the object or manifest cannot be written.
    async fn persist(
        &self,
        generation: &str,
        content: &[u8],
        lsn: (i64, i64),
    ) -> Vec<file_list_writer::FileListArtifactInsert> {
        let object_key = format!("tenant/table/{generation}.parquet");
        object_store::ObjectStoreExt::put(
            self.objects.as_ref(),
            &object_store::path::Path::from(object_key.as_str()),
            content.to_vec().into(),
        )
        .await
        .expect("object upload");
        let digest: [u8; 32] = Sha256::digest(content).into();
        let length = u64::try_from(content.len()).expect("fixture length");
        let staging = crate::scribe::staging::ScribeStaging::new(self.wal_root.path());
        let tenant = self.database.data_tenant_id();
        // Whole seconds survive the Postgres round trip exactly, so the
        // committed row reads back identical to the replayed one.
        let now = chrono::DateTime::from_timestamp(1_767_225_600, 0).expect("fixture instant");
        let partition = crate::catalog::TimeGranularity::Hour
            .bucket(now)
            .expect("fixture instant buckets");
        // Re-staging the same generation rebuilds the identical row.
        let row_id = uuid::Uuid::from_u128(u128::from(lsn.0.unsigned_abs()));
        let rows = vec![file_list_writer::FileListArtifactInsert {
            id: row_id,
            data_tenant_id: tenant,
            namespace: "bifrost.traces".to_owned(),
            table_name: "spans".to_owned(),
            file_path: object_key.clone(),
            file_size: i64::try_from(length).expect("fixture length"),
            row_count: 1,
            min_event_time: now,
            max_event_time: now,
            partition: partition.into(),
            node_id: self.actor.node_id.as_uuid(),
            writer_epoch: self.actor.writer_epoch.as_i64(),
            wal_lsn_min: lsn.0,
            wal_lsn_max: lsn.1,
            file_ordinal: 0,
            file_checksum: hex::encode(digest),
            promotion_record: crate::scribe::staging::tests::fixture_promotion_record(
                tenant,
                &object_key,
                &hex::encode(digest),
                length,
                partition,
                row_id,
            ),
        }];
        staging
            .persist_publication(generation, self.actor, &rows, None)
            .await
            .expect("publication manifest");
        rows
    }

    /// Commits `rows` through the fenced reconciler, as the live path does.
    ///
    /// # Panics
    ///
    /// Panics when the publication does not commit.
    async fn commit(&self, rows: &[file_list_writer::FileListArtifactInsert]) {
        assert!(matches!(
            self.reconciler.publish(rows, None).await,
            ScribePublicationOutcome::Committed(_)
        ));
    }

    /// Runs startup publication recovery exactly as the runtime does.
    ///
    /// # Errors
    ///
    /// Returns the recovery refusal unchanged.
    async fn recover(&self) -> Result<usize, ScribeError> {
        self.mover
            .recover_publications(&self.reconciler, &self.memory)
            .await
            .map(|recovered| recovered.len())
    }

    /// Reads the actor node's `bifrost.traces.spans` revision row, if any.
    ///
    /// # Panics
    ///
    /// Panics when the superuser read fails.
    async fn revision(&self) -> Option<i64> {
        sqlx::query_scalar(
            "SELECT publication_revision FROM vala.bifrost_table_publication_revisions WHERE node_id=$1",
        )
        .bind(self.actor.node_id.as_uuid())
        .fetch_optional(&self.database.superuser_pool().expect("superuser pool"))
        .await
        .expect("revision read")
    }

    /// Counts the actor node's committed `vala.file_list` rows.
    ///
    /// # Panics
    ///
    /// Panics when the superuser read fails.
    async fn file_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM vala.file_list WHERE node_id=$1")
            .bind(self.actor.node_id.as_uuid())
            .fetch_one(&self.database.superuser_pool().expect("superuser pool"))
            .await
            .expect("file-list count")
    }
}

/// Startup recovery discards an uncommitted publication and replays a
/// committed one, including one committed before revision tracking.
///
/// An uncommitted manifest is discarded without touching the file list:
/// its claim's staged runs or WAL stay authoritative and publish again.
/// A committed set whose revision row is then deleted is exactly what the
/// revision migration leaves for an earlier commit: its replay settles and
/// cleans up without inventing a revision; the next fresh publication takes
/// revision 1, and replaying that one keeps 1.
///
/// # Panics
///
/// Panics if an uncommitted manifest publishes or survives, the
/// pre-revision replay keeps recovery failing, any replay duplicates rows
/// or invents a revision, cleanup leaves a manifest, or a fresh
/// publication does not advance the revision.
#[tokio::test(flavor = "current_thread")]
async fn a_publication_committed_before_revision_tracking_recovers_at_revision_zero() {
    let fixture = PublicationRecoveryFixture::start().await;
    fixture
        .persist("generation-0", b"uncommitted set", (1, 2))
        .await;
    assert_eq!(fixture.recover().await.expect("discard recovery"), 0);
    assert_eq!(
        fixture.file_rows().await,
        0,
        "a discarded set publishes nothing"
    );
    assert_eq!(fixture.recover().await.expect("discarded manifest"), 0);

    let rows = fixture
        .persist("generation-1", b"pre-revision set", (1, 2))
        .await;
    fixture.commit(&rows).await;
    assert_eq!(fixture.revision().await, Some(1));
    sqlx::query("DELETE FROM vala.bifrost_table_publication_revisions WHERE node_id=$1")
        .bind(fixture.actor.node_id.as_uuid())
        .execute(&fixture.database.superuser_pool().expect("superuser pool"))
        .await
        .expect("model the pre-revision committed state");

    assert_eq!(
        fixture
            .recover()
            .await
            .expect("pre-revision replay recovers"),
        1
    );
    assert_eq!(fixture.file_rows().await, 1, "the replay inserts nothing");
    assert_eq!(
        fixture.revision().await,
        None,
        "the replay invents no revision"
    );
    assert_eq!(fixture.recover().await.expect("cleaned recovery"), 0);

    let rows = fixture
        .persist("generation-2", b"post-revision set", (3, 4))
        .await;
    fixture.commit(&rows).await;
    assert_eq!(fixture.revision().await, Some(1));
    assert_eq!(fixture.recover().await.expect("exact replay"), 1);
    assert_eq!(fixture.file_rows().await, 2);
    assert_eq!(
        fixture.revision().await,
        Some(1),
        "a replay keeps its revision"
    );
}
