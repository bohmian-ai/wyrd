//! Postgres-backed recovery proofs for the staged backlog gauges.

use std::path::Path;

use num_traits::ToPrimitive as _;

use super::tests::{commit_claim, publisher, runtime_schema, stage_durable_members};
use super::*;
use crate::stream_identity::NodeId;

/// Registers the control row recovery re-resolves the fixture recipe from.
///
/// # Panics
///
/// Panics when the fixture tenant connection or catalog registration fails.
async fn register_control_row(database: &wyrd_dev_fixtures::pg::PgFixture) {
    let table = crate::catalog::TableRef::new(
        crate::namespaces::BifrostNamespace::Bifrost,
        "staged_runtime",
    );
    let fqn = table.fqn();
    let schema = runtime_schema();
    let mut conn = database
        .vala_postgres()
        .tenant_conn(database.data_tenant_id())
        .await
        .expect("fixture tenant connection");
    vala_sql::queries::olap_catalog::upsert_table(
        &mut conn,
        uuid::Uuid::now_v7().as_bytes(),
        &fqn,
        &[0_u8; 32],
        &serde_json::to_value(crate::tables::hourly_test_layout(schema.as_ref()).to_wire())
            .expect("fixture layout encodes"),
        wyrd_spec::auth::Attribution::unresolved(),
    )
    .await
    .expect("register the fixture control row");
    conn.commit().await.expect("commit the fixture control row");
}

/// Recovers `stage` and returns its durable members' count and encoded
/// bytes, ready and claimed alike.
///
/// # Panics
///
/// Panics when the stage does not recover.
async fn durable_member_totals(stage: &ScribeHotStage) -> (usize, u64) {
    let durable = stage
        .recover(&HashSet::new())
        .await
        .expect("durable members");
    let durable = durable
        .values()
        .flat_map(|recovered| {
            recovered
                .ready
                .iter()
                .chain(recovered.claims.iter().flat_map(|claim| &claim.members))
        })
        .collect::<Vec<_>>();
    let bytes = durable
        .iter()
        .map(|member| member.encoded_bytes())
        .sum::<u64>();
    (durable.len(), bytes)
}

/// Restoration publishes the recovered staged backlog before Scribe serves.
///
/// Two members are claimed durably and two more stay ready. A replacement
/// runtime over the retained namespace restores them under a fresh,
/// isolated recorder: the staged gauges are absent before the actual
/// asynchronous restore and afterwards equal the durable members' count,
/// encoded bytes, oldest persisted ready time, and outstanding claim.
///
/// # Panics
///
/// Panics when the fixture cannot stage, claim, or restore, or when the
/// published gauges disagree with the durable members.
#[tokio::test(flavor = "current_thread")]
async fn restored_stage_republishes_backlog() {
    let database = wyrd_dev_fixtures::pg::PgFixture::start()
        .await
        .expect("Postgres fixture");
    register_control_row(&database).await;
    let tenant = database.data_tenant_id();
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xb4c7));
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let config =
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls");
    let oldest = DateTime::from_timestamp(1_780_000_000, 0).expect("fixture ready time");
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        config,
    );
    let (key, _) = stage_durable_members(&runtime, tenant, node_id, 1..=2, oldest).await;
    let claim = runtime
        .take_residue(&key, ClaimCause::Drain)
        .expect("residue claim")
        .expect("two ready members form one claim");
    runtime
        .gather(&claim)
        .await
        .expect("the claim's membership becomes durable");
    stage_durable_members(
        &runtime,
        tenant,
        node_id,
        3..=4,
        oldest + chrono::Duration::seconds(60),
    )
    .await;
    drop(runtime);

    let (durable_members, durable_bytes) = durable_member_totals(&stage).await;
    assert_eq!(durable_members, 4);

    let replacement = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        config,
    );
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let staged_families = [
        "bifrost_scribe_staging_live_members",
        "bifrost_scribe_staging_live_bytes",
        "bifrost_scribe_staging_oldest_member_timestamp_seconds",
        "bifrost_scribe_staging_outstanding_claims",
    ];
    let before = recorder.snapshot();
    assert!(
        staged_families
            .iter()
            .all(|family| !before.gauges.contains_key(*family)),
        "no staged gauge exists before restoration"
    );

    let restored = replacement
        .restore(database.operator_pool(), &HashSet::new())
        .await
        .expect("staged namespace restores");
    assert_eq!(restored, durable_members);

    let after = recorder.snapshot();
    let gauge = |family: &str| after.gauges.get(family).copied();
    assert_eq!(
        gauge("bifrost_scribe_staging_live_members"),
        durable_members.to_f64()
    );
    assert_eq!(
        gauge("bifrost_scribe_staging_live_bytes"),
        durable_bytes.to_f64()
    );
    assert_eq!(
        gauge("bifrost_scribe_staging_oldest_member_timestamp_seconds"),
        oldest.timestamp().to_f64()
    );
    assert_eq!(
        gauge("bifrost_scribe_staging_outstanding_claims"),
        Some(1.0)
    );
}

/// Builds a publisher whose fenced transaction runs against `pool`.
///
/// # Panics
///
/// Panics when the in-memory object-store operator cannot be built.
fn fenced_publisher(
    stage: Arc<ScribeHotStage>,
    wal_root: &Path,
    node: NodeId,
    pool: OperatorPool,
) -> ClaimPublisher {
    let operator = std::sync::Arc::new(object_store::memory::InMemory::new());
    ClaimPublisher::new(
        stage,
        crate::scribe::persistence::ScribeStageMover::new(wal_root, operator),
        crate::scribe::persistence::ScribePublicationReconciler::new(
            pool,
            StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1)),
            crate::scribe::persistence::PersistenceFaults::default(),
        ),
    )
}

/// Gathers, merges, and publishes one claim the way persistence does.
///
/// # Errors
///
/// Returns the first gather, merge, or publication refusal.
///
/// # Panics
///
/// Panics outside a multi-threaded Tokio runtime: the merge streams its
/// objects from a blocking section, as the persistence lane does.
async fn publish_claim_once(
    runtime: &ScribeStagingRuntime,
    claim: &StagingClaim,
    node: NodeId,
) -> Result<PublishedClaim, ScribeError> {
    let runs = runtime.gather(claim).await?;
    let remote = runtime.remote_objects();
    let assembled = tokio::task::block_in_place(|| {
        runtime.assemble(
            claim,
            AssembleRequest {
                runs: &runs,
                destination: crate::scribe::parquet_writer::ArtifactDestination::Remote(&remote),
                memory: crate::resources::ScribeResources::for_test(),
            },
        )
    })?;
    runtime
        .publish(
            claim,
            &runs,
            &assembled,
            StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1)),
        )
        .await
}

/// A claim whose record was formed and whose commit never landed
/// publishes once a restarted runtime resumes it.
///
/// The first runtime's node holds no publication fence, so its fenced
/// transaction is refused after the claim record was formed — the state a
/// crash between formation and the commit leaves. A restarted runtime
/// over the same namespace, now fenced, restores the claim under its
/// original identity and must carry it through the commit.
///
/// # Panics
///
/// Panics when the fixture cannot stage or claim, when the unfenced attempt
/// commits, or when the resumed claim does not publish and retire.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_stranded_in_publishing_publishes_after_restart() {
    let database = wyrd_dev_fixtures::pg::PgFixture::start()
        .await
        .expect("Postgres fixture");
    register_control_row(&database).await;
    let tenant = database.data_tenant_id();
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::generate();
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let config =
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls");
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        fenced_publisher(
            Arc::clone(&stage),
            &wal_root,
            node_id,
            database.operator_pool().clone(),
        ),
        config,
    );
    let (key, member_ids) =
        stage_durable_members(&runtime, tenant, node_id, 1..=2, chrono::Utc::now()).await;
    let claim = runtime
        .take_residue(&key, ClaimCause::Drain)
        .expect("residue claim")
        .expect("two ready members form one claim");
    publish_claim_once(&runtime, &claim, node_id)
        .await
        .expect_err("an unfenced node cannot commit the claim");
    assert!(
        stage
            .claim_record(&key, claim.id())
            .await
            .expect("the claim record reads")
            .is_some_and(|record| record.commit().is_none()),
        "the refused claim stays formed without a commit"
    );
    assert_eq!(member_ids.len(), 2);
    drop(runtime);

    let superuser = database.superuser_pool().expect("superuser pool");
    sqlx::query(
        "INSERT INTO vala.cluster_nodes (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at) VALUES ($1,$2,'scribe','127.0.0.1:1',$3,now(),now())",
    )
    .bind(wyrd_spec::DataTenantId::SYSTEM_OWNER.as_uuid())
    .bind(node_id.as_uuid())
    .bind(1_i64)
    .execute(&superuser)
    .await
    .expect("register the restarted node's publication fence");
    let restarted = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        fenced_publisher(
            Arc::clone(&stage),
            &wal_root,
            node_id,
            database.operator_pool().clone(),
        ),
        config,
    );
    restarted
        .restore(database.operator_pool(), &HashSet::new())
        .await
        .expect("the stranded claim restores");
    let resumed = restarted
        .resumable_claims()
        .expect("claim index")
        .pop()
        .expect("the stranded claim is outstanding");
    assert_eq!(resumed.id(), claim.id(), "the claim resumes as itself");
    publish_claim_once(&restarted, &resumed, node_id)
        .await
        .expect("the resumed claim publishes");
    assert!(
        stage
            .recover(&HashSet::new())
            .await
            .expect("stage rescans")
            .is_empty()
    );
    assert!(
        restarted
            .resumable_claims()
            .expect("claim index")
            .is_empty()
    );
}

/// A key that holds a finished claim's leftovers beside a live member
/// restores, and only the live member comes back.
///
/// The finished claim crashed after its record named the commit, so
/// restore retires those members before it rebuilds the key. A live member
/// staged afterwards under the same key must still restore: its encoding
/// context has to come from runs restore keeps, never from runs it has
/// just removed. The leftovers outnumber the live member four to one, so
/// the namespace scan usually lists a retired member first.
///
/// # Panics
///
/// Panics when the fixture cannot stage or drive the claim, when restore
/// refuses the key, or when anything but the live member survives it.
#[tokio::test(flavor = "current_thread")]
async fn a_key_with_finished_claim_leftovers_and_a_live_member_restores() {
    let database = wyrd_dev_fixtures::pg::PgFixture::start()
        .await
        .expect("Postgres fixture");
    register_control_row(&database).await;
    let tenant = database.data_tenant_id();
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0x1ef7));
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let config =
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls");
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        config,
    );
    let (key, finished) =
        stage_durable_members(&runtime, tenant, node_id, 1..=4, chrono::Utc::now()).await;
    let claim = runtime
        .take_residue(&key, ClaimCause::Drain)
        .expect("residue claim")
        .expect("four members form one claim");
    commit_claim(&stage, &key, claim.id(), &finished).await;
    let (live_key, live) =
        stage_durable_members(&runtime, tenant, node_id, 5..=5, chrono::Utc::now()).await;
    assert_eq!(
        live_key, key,
        "the live member shares the finished claim's key"
    );
    drop(claim);
    drop(runtime);

    let restarted = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        config,
    );
    let restored = restarted
        .restore(database.operator_pool(), &HashSet::new())
        .await
        .expect("a key with finished-claim leftovers beside a live member restores");
    assert_eq!(restored, 1, "only the live member is restored");
    let survivors = stage.recover(&HashSet::new()).await.expect("stage rescans");
    let kept: Vec<_> = survivors
        .get(&key)
        .expect("the live member's key survives")
        .ready
        .iter()
        .map(StagedMember::member)
        .collect();
    assert_eq!(kept, live, "the finished claim's members are retired");
    assert_eq!(restarted.ready_keys().expect("ready index"), vec![key]);
}

/// Controlled usage emitter backed by the real PostgreSQL `vala.scribe_batch_commits`
/// idempotency fence for `bifrost.system.usage_hourly`.
///
/// Every emission attempt attempts to fence `delivery_id` in PostgreSQL; only a
/// fresh [`vala_sql::queries::scribe_batch_commits::ScribeBatchCommitResolution::Committed`]
/// outcome contributes rows and bytes to the durable accounting totals, while
/// `AlreadyCommitted` retries acknowledge idempotently without double-counting.
struct ControlledUsageEmitter {
    fail_next: std::sync::atomic::AtomicBool,
    vala_postgres: vala_sql::ValaPostgres,
    node_id: NodeId,
    durable_rows: std::sync::atomic::AtomicU64,
    durable_bytes: std::sync::atomic::AtomicU64,
    attempts: std::sync::Mutex<Vec<uuid::Uuid>>,
}

#[async_trait::async_trait]
impl crate::usage::UsageEmitter for ControlledUsageEmitter {
    async fn emit(
        &self,
        tenant: wyrd_spec::ids::DataTenantId,
        delivery_id: uuid::Uuid,
        summary: &crate::usage::UsageSummary,
    ) -> Result<(), String> {
        self.attempts
            .lock()
            .expect("attempts lock")
            .push(delivery_id);
        if self.fail_next.load(Ordering::Acquire) {
            return Err("simulated usage emitter outage after file_list commit".to_owned());
        }
        let rows: u64 = summary.entries.iter().map(|e| e.rows).sum();
        let bytes: u64 = summary.entries.iter().map(|e| e.bytes).sum();
        let mut digest = [0_u8; 16];
        digest[..8].copy_from_slice(&rows.to_le_bytes());
        digest[8..].copy_from_slice(&bytes.to_le_bytes());
        let commit = vala_sql::queries::scribe_batch_commits::ScribeBatchCommit {
            tenant,
            logical_table_fqn: "bifrost.system.usage_hourly".to_owned(),
            batch_id: delivery_id,
            table_version: wyrd_spec::vala::ids::TableVersion::INITIAL,
            slice_set_digest: digest,
            slice_count: 1,
            wal_node_id: self.node_id.as_uuid(),
            wal_writer_epoch: 1,
            wal_shard_id: 1,
            wal_segment_sequence: 1,
            wal_lsn_min: 10,
            wal_lsn_max: 19,
            request_id: uuid::Uuid::now_v7(),
        };
        let mut conn = self
            .vala_postgres
            .tenant_conn(tenant)
            .await
            .map_err(|error| format!("tenant conn: {error}"))?;
        let outcomes = vala_sql::queries::scribe_batch_commits::record(
            &mut conn,
            &[(commit, chrono::Utc::now())],
        )
        .await
        .map_err(|error| format!("fence usage delivery: {error}"))?;
        conn.commit()
            .await
            .map_err(|error| format!("commit usage fence: {error}"))?;
        if matches!(
            outcomes.first(),
            Some(vala_sql::queries::scribe_batch_commits::ScribeBatchCommitResolution::Committed)
        ) {
            self.durable_rows.fetch_add(rows, Ordering::AcqRel);
            self.durable_bytes.fetch_add(bytes, Ordering::AcqRel);
        }
        Ok(())
    }
}

/// Builds a fenced runtime attached to `slot` over shared object storage `operator`.
///
/// # Panics
///
/// Panics when the assembler controls cannot be constructed.
fn fenced_runtime_with_emitter(
    stage: &Arc<ScribeHotStage>,
    wal_root: &Path,
    operator: Arc<object_store::memory::InMemory>,
    node_id: NodeId,
    pool: &OperatorPool,
    slot: Arc<std::sync::RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>>,
    target: u64,
) -> ScribeStagingRuntime {
    let mut pub_owner = ClaimPublisher::new(
        Arc::clone(stage),
        crate::scribe::persistence::ScribeStageMover::new(wal_root, operator),
        crate::scribe::persistence::ScribePublicationReconciler::new(
            pool.clone(),
            StreamIdentity::new(node_id, crate::stream_identity::WriterEpoch::new(1)),
            crate::scribe::persistence::PersistenceFaults::default(),
        ),
    );
    pub_owner.set_usage_emitter_slot(slot, true);
    let config = StagingAssemblerConfig::new(target, std::time::Duration::from_mins(5), 4)
        .expect("assembler controls");
    ScribeStagingRuntime::new(Arc::clone(stage), pub_owner, config)
}

/// Counts committed `vala.file_list` rows for `tenant` and `table_name`.
///
/// # Panics
///
/// Panics when the `vala.file_list` count query fails.
async fn count_file_list(
    pool: &OperatorPool,
    tenant: wyrd_spec::ids::DataTenantId,
    table_name: &str,
) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM vala.file_list WHERE data_tenant_id = $1 AND table_name = $2",
    )
    .bind(tenant.as_uuid())
    .bind(table_name)
    .fetch_one(pool.pool())
    .await
    .expect("count vala.file_list rows")
}

/// Counts fenced `bifrost.system.usage_hourly` delivery rows for `tenant`.
///
/// # Panics
///
/// Panics when the `vala.scribe_batch_commits` count query fails.
async fn count_usage_fences(pool: &OperatorPool, tenant: wyrd_spec::ids::DataTenantId) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM vala.scribe_batch_commits \
         WHERE data_tenant_id = $1 AND logical_table_fqn = 'bifrost.system.usage_hourly'",
    )
    .bind(tenant.as_uuid())
    .fetch_one(pool.pool())
    .await
    .expect("count usage delivery fences")
}

/// Builds, forms, encodes, and commits one direct claim to `vala.file_list`
/// leaving its publication manifest on disk and stopping before usage emission
/// or `usage_pending` marking — reproducing an immediate post-commit crash.
///
/// # Panics
///
/// Panics when direct-claim setup, encoding, manifest persistence, or fenced
/// publication fails.
async fn crash_direct_immediately_after_file_list_commit(
    env: &DirectTestEnv,
    runtime: &ScribeStagingRuntime,
    tenant: wyrd_spec::ids::DataTenantId,
) -> (DirectClaim, TenantTableBinding, u64, u64) {
    let frozen = super::tests::frozen_member(tenant, 64, 1);
    assert!(
        runtime.publishes_directly(&frozen, false),
        "generation must exceed direct-claim threshold"
    );
    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    let binding =
        TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
    let direct = runtime
        .direct_claim(
            &StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &layout,
                origin: crate::scribe::member_stager::StagedMemberOrigin {
                    node_id: env.node_id,
                    writer_epoch: crate::stream_identity::WriterEpoch::new(1),
                    shard: 1,
                    generation: 1,
                    wal: StagedLsnRange { min: 10, max: 19 },
                },
                memory: crate::resources::ScribeResources::for_test(),
                ready_at: chrono::Utc::now(),
            },
            ClaimContext {
                schema: Arc::clone(&frozen.schema),
                layout: layout.clone(),
                sort_order_id: 1,
                binding: binding.clone(),
            },
        )
        .expect("direct claim builds with metered usage");
    let usage = direct
        .member
        .facts
        .usage()
        .expect("direct claim carries metered usage");
    let expected_rows: u64 = usage.entries.iter().map(|e| e.rows).sum();
    let expected_bytes: u64 = usage.entries.iter().map(|e| e.bytes).sum();
    assert!(expected_rows == 64 && expected_bytes > 0);
    assert!(
        !runtime.form_direct(&direct).await.expect("form direct"),
        "fresh direct claim has no prior commit"
    );
    let remote = runtime.remote_objects();
    let artifacts = tokio::task::block_in_place(|| {
        runtime.encode_direct(
            &direct,
            &frozen,
            crate::scribe::parquet_writer::ArtifactDestination::Remote(&remote),
            crate::resources::ScribeResources::for_test(),
        )
    })
    .expect("direct claim encodes");
    let rows = crate::scribe::file_list_writer::build_claim_inserts(
        direct.claim().key(),
        &artifacts,
        &binding,
        1,
        direct.member.facts.wal_range(),
    )
    .expect("claim inserts");
    let stream = StreamIdentity::new(env.node_id, crate::stream_identity::WriterEpoch::new(1));
    let mover = env.mover();
    mover
        .persist_publication(&direct.member.object_base, stream, &rows, Some(usage))
        .await
        .expect("persist durable publication manifest");
    let outcome = env.reconciler().publish(&rows, Some(usage)).await;
    assert!(
        matches!(
            outcome,
            crate::scribe::persistence::ScribePublicationOutcome::Committed(_)
        ),
        "fenced file_list publication commits"
    );
    (direct, binding, expected_rows, expected_bytes)
}

/// Reusable direct-claim test harness holding durable paths, object storage,
/// and Postgres pool.
struct DirectTestEnv {
    _root: tempfile::TempDir,
    stage: Arc<ScribeHotStage>,
    wal_root: std::path::PathBuf,
    operator: Arc<object_store::memory::InMemory>,
    node_id: NodeId,
    pool: OperatorPool,
    target: u64,
}

impl DirectTestEnv {
    /// Registers a fenced Scribe node and initializes stage/WAL directories.
    ///
    /// # Panics
    ///
    /// Panics when temporary directories or cluster-node registration fail.
    async fn start(database: &wyrd_dev_fixtures::pg::PgFixture, target: u64) -> Self {
        register_control_row(database).await;
        let root = tempfile::tempdir().expect("runtime root");
        let stage_root = root.path().join("stage");
        let wal_root = root.path().join("member-wal");
        for path in [&stage_root, &wal_root] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        let node_id = NodeId::generate();
        let superuser = database.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO vala.cluster_nodes (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at) VALUES ($1,$2,'scribe','127.0.0.1:1',$3,now(),now())",
        )
        .bind(wyrd_spec::DataTenantId::SYSTEM_OWNER.as_uuid())
        .bind(node_id.as_uuid())
        .bind(1_i64)
        .execute(&superuser)
        .await
        .expect("register node fence");
        Self {
            _root: root,
            stage: Arc::new(ScribeHotStage::new(stage_root)),
            wal_root,
            operator: Arc::new(object_store::memory::InMemory::new()),
            node_id,
            pool: database.operator_pool().clone(),
            target,
        }
    }

    /// Builds a mover bound to this harness's WAL root and shared object store.
    fn mover(&self) -> crate::scribe::persistence::ScribeStageMover {
        crate::scribe::persistence::ScribeStageMover::new(
            &self.wal_root,
            Arc::clone(&self.operator) as Arc<dyn object_store::ObjectStore>,
        )
    }

    /// Builds a fenced publication reconciler for this harness's node.
    fn reconciler(&self) -> crate::scribe::persistence::ScribePublicationReconciler {
        crate::scribe::persistence::ScribePublicationReconciler::new(
            self.pool.clone(),
            StreamIdentity::new(self.node_id, crate::stream_identity::WriterEpoch::new(1)),
            crate::scribe::persistence::PersistenceFaults::default(),
        )
    }

    /// Builds a fresh fenced runtime attached to `slot`.
    ///
    /// # Panics
    ///
    /// Panics when the assembler controls cannot be constructed.
    fn runtime(
        &self,
        slot: Arc<std::sync::RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>>,
    ) -> ScribeStagingRuntime {
        fenced_runtime_with_emitter(
            &self.stage,
            &self.wal_root,
            Arc::clone(&self.operator),
            self.node_id,
            &self.pool,
            slot,
            self.target,
        )
    }

    /// Restarts a runtime, restores pending direct usage, and asserts flushed count.
    ///
    /// # Panics
    ///
    /// Panics when restoration or pending-usage flushing fails or mismatches `expected`.
    async fn restore_and_flush(
        &self,
        slot: Arc<std::sync::RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>>,
        expected: usize,
    ) {
        let rt = self.runtime(slot);
        rt.restore(&self.pool, &HashSet::new())
            .await
            .expect("restore");
        assert_eq!(
            rt.flush_pending_direct_usage().await.expect("flush"),
            expected
        );
    }
}

/// Drives two startup attempts across an interrupted recovery before `restore`
/// runs, proving the committed publication manifest stays durable on disk until
/// `restore` persists `usage_pending` and `cleanup_reconciled_publications`
/// removes it.
///
/// # Panics
///
/// Panics if either startup fails to reconcile `pub_id` or cleanup fails.
async fn recover_across_interrupted_startup(
    env: &DirectTestEnv,
    pub_id: &str,
    slot: Arc<std::sync::RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>>,
) -> ScribeStagingRuntime {
    let memory = crate::resources::ScribeResources::for_test();
    let reconciled_1 = env
        .mover()
        .recover_publications_retaining_committed(&env.reconciler(), &memory)
        .await
        .expect("startup #1 reconciles committed publication");
    assert!(
        reconciled_1.contains(pub_id),
        "startup #1 must reconcile the committed publication"
    );
    // Simulate crash #2 BEFORE `restore` persists `usage_pending`: startup #2
    // must still see the retained manifest on disk.
    let reconciled_2 = env
        .mover()
        .recover_publications_retaining_committed(&env.reconciler(), &memory)
        .await
        .expect("startup #2 still observes retained committed manifest after crash");
    assert!(
        reconciled_2.contains(pub_id),
        "interrupted recovery must retain publication manifest until restore persists usage_pending"
    );
    let r1 = env.runtime(slot);
    r1.restore(&env.pool, &reconciled_2)
        .await
        .expect("restore persists usage_pending from reconciled publication");
    env.mover()
        .cleanup_reconciled_publications(&reconciled_2)
        .await
        .expect("cleanup deletes manifest only after restore persists usage_pending");
    assert!(
        env.mover()
            .recover_publications_retaining_committed(&env.reconciler(), &memory)
            .await
            .expect("no manifests remain after cleanup")
            .is_empty()
    );
    r1
}

/// A direct generation above the direct threshold preserves its usage
/// obligation across:
/// 1. an immediate crash after `vala.file_list` commits and before
///    `usage_pending` or manifest cleanup;
/// 2. a second crash during startup *after* publication reconciliation and
///    *before* staging restoration persists `usage_pending`;
/// 3. a startup before the usage emitter attaches;
/// 4. a subsequent clean restart; and
/// 5. a crash after accounting acknowledgement and before claim retirement,
///
/// producing exactly one committed `vala.file_list` row and exactly one
/// fenced durable accounting contribution under the deterministic delivery id.
///
/// # Panics
///
/// Panics when the fixture cannot publish, interrupt, recover, or verify
/// exact once-only data and usage delivery invariants.
#[tokio::test(flavor = "multi_thread")]
async fn direct_claim_recovers_pending_usage_once_across_restarts_and_deduplicates_pre_retirement_crash()
 {
    let database = wyrd_dev_fixtures::pg::PgFixture::start()
        .await
        .expect("Postgres fixture");
    let tenant = database.data_tenant_id();
    let target = (super::tests::frozen_member(tenant, 64, 1).arrow_bytes as u64).max(4);
    let env = DirectTestEnv::start(&database, target).await;
    let emitter = Arc::new(ControlledUsageEmitter {
        fail_next: std::sync::atomic::AtomicBool::new(true),
        vala_postgres: database.vala_postgres().clone(),
        node_id: env.node_id,
        durable_rows: std::sync::atomic::AtomicU64::new(0),
        durable_bytes: std::sync::atomic::AtomicU64::new(0),
        attempts: std::sync::Mutex::new(Vec::new()),
    });
    let slot: Arc<std::sync::RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>> =
        Arc::new(std::sync::RwLock::new(Some(Arc::clone(&emitter) as _)));

    // Crash #1: immediate stop after fenced file_list commit.
    let runtime = env.runtime(Arc::clone(&slot));
    let (direct, binding, expected_rows, expected_bytes) =
        crash_direct_immediately_after_file_list_commit(&env, &runtime, tenant).await;
    let fqn = binding.table_name.clone();
    let pub_id = crate::scribe::persistence::ScribeStageMover::publication_identity(
        &direct.member.object_base,
    );
    assert_eq!(count_file_list(&env.pool, tenant, &fqn).await, 1);
    assert_eq!(count_usage_fences(&env.pool, tenant).await, 0);
    drop(runtime);

    // Crash #2 during startup before restore, then startup #3 unbound emitter.
    let unbound: Arc<std::sync::RwLock<Option<Arc<dyn crate::usage::UsageEmitter>>>> =
        Arc::new(std::sync::RwLock::new(None));
    let r1 = recover_across_interrupted_startup(&env, &pub_id, Arc::clone(&unbound)).await;
    assert!(
        r1.backlog(None)
            .expect("backlog")
            .oldest_unemitted_usage_at
            .is_some()
    );
    assert!(r1.flush_pending_direct_usage().await.is_err());

    // Bind emitter and flush: one fenced durable accounting contribution lands.
    emitter.fail_next.store(false, Ordering::Release);
    *unbound.write().expect("slot") = Some(Arc::clone(&emitter) as _);
    assert_eq!(
        r1.flush_pending_direct_usage().await.expect("flushes once"),
        1
    );
    assert_eq!(
        r1.backlog(None).expect("backlog").oldest_unemitted_usage_at,
        None
    );
    drop(r1);

    // Clean restart: zero pending usage, zero duplicate deliveries.
    env.restore_and_flush(Arc::clone(&slot), 0).await;

    // Pre-retirement crash: claim still carries usage_pending after ACK.
    // Restart replays under identical delivery_id; PostgreSQL batch fence
    // suppresses duplicate accounting so durable rows/bytes stay exact once.
    env.stage
        .mark_direct_usage_pending(direct.claim().key(), direct.claim().id(), &direct.member)
        .await
        .expect("re-stage unretired usage_pending claim record");
    env.restore_and_flush(Arc::clone(&slot), 1).await;
    assert!(
        env.stage
            .recover(&HashSet::new())
            .await
            .expect("rescan")
            .is_empty()
    );
    let delivery_id = crate::usage::usage_delivery_id(tenant, env.node_id.as_uuid(), 1, 10, 19);
    {
        let attempts = emitter.attempts.lock().expect("attempts");
        assert_eq!(attempts.len(), 2);
        assert!(attempts.iter().all(|id| *id == delivery_id));
    }
    assert_eq!(emitter.durable_rows.load(Ordering::Acquire), expected_rows);
    assert_eq!(
        emitter.durable_bytes.load(Ordering::Acquire),
        expected_bytes
    );
    assert_eq!(count_usage_fences(&env.pool, tenant).await, 1);
    assert_eq!(count_file_list(&env.pool, tenant, &fqn).await, 1);
}
