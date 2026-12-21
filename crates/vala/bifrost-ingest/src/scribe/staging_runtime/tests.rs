use std::path::Path;

use super::*;
use arrow::array::{RecordBatch, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::scribe::assembly::StagedMemberId;
use crate::scribe::hot_stage::StagedLsnRange;
use crate::scribe::member_stager::StagedMemberOrigin;
use crate::scribe::memtable::FrozenMemtable;
use crate::scribe::persistence::{
    PersistenceFaults, ScribePublicationReconciler, ScribeStageMover,
};
use crate::scribe::seal_key::SealKey;
use crate::stream_identity::{NodeId, WriterEpoch};

/// Physical schema the fixture member is staged and merged under.
pub(super) fn runtime_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        ),
        crate::tables::fields::ts_us_utc(wyrd_spec::vala::WYRD_INGESTED_AT, false),
    ]))
}

/// Freezes one bucket of `rows` rows for the fixture tenant and shard.
///
/// # Panics
///
/// Panics when the fixture timestamps cannot form a batch under the runtime
/// schema.
pub(super) fn frozen_member(tenant: DataTenantId, rows: i64, shard: u8) -> FrozenMemtable {
    let schema = runtime_schema();
    let times: arrow::array::ArrayRef = Arc::new(
        TimestampMicrosecondArray::from_iter_values(
            (0..rows).map(|row| row * 2 + i64::from(shard)),
        )
        .with_timezone("+00:00"),
    );
    let record = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(&times), times])
        .expect("fixture member batch");
    let arrow_bytes = crate::scribe::memory::retained_arrow_bytes(&record);
    FrozenMemtable {
        seal_id: u64::from(shard),
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "staged_runtime"),
            crate::test_support::day_partition(2026, 7, 14),
        ),
        shard_id: usize::from(shard),
        schema,
        batches: vec![record].into(),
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

/// Builds the publisher the runtime owns, over lazy and in-memory owners.
///
/// The fixture never reaches the fenced transaction, so the pool is opened
/// lazily and never connected: what the test exercises is the lifecycle up
/// to assembly, which is exactly the part that owns no durable catalog.
pub(super) fn publisher(
    stage: Arc<ScribeHotStage>,
    wal_root: &Path,
    node: NodeId,
) -> ClaimPublisher {
    let operator = std::sync::Arc::new(object_store::memory::InMemory::new());
    ClaimPublisher::new(
        stage,
        ScribeStageMover::new(wal_root, operator),
        ScribePublicationReconciler::new(
            sqlx::PgPool::connect_lazy("postgres://unused/unused")
                .expect("lazy pool")
                .into(),
            StreamIdentity::new(node, WriterEpoch::new(1)),
            PersistenceFaults::default(),
        ),
    )
}

/// A frozen bucket becomes a durable member, that member becomes a claim
/// this runtime can merge under the context it was staged with, and taking
/// the claim removes the member from the ready index so no second claim can
/// publish the same rows.
#[tokio::test]
async fn a_staged_member_becomes_a_claim_the_runtime_assembles() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    let scratch = root.path().join("objects");
    for path in [&stage_root, &wal_root, &scratch] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xc1a1));
    let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls"),
    );

    let tenant = DataTenantId::new_v7();
    let schema = runtime_schema();
    let layout = crate::tables::hourly_test_layout(schema.as_ref());
    let frozen = frozen_member(tenant, 1_024, 1);
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    let staged = runtime
        .encode_member(
            StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &layout,
                origin: StagedMemberOrigin {
                    node_id,
                    writer_epoch: WriterEpoch::new(1),
                    shard: 1,
                    generation: 7,
                    wal: StagedLsnRange { min: 10, max: 19 },
                },
                memory: crate::resources::ScribeResources::for_test(),
                ready_at: chrono::Utc::now(),
            },
            ClaimContext {
                schema: Arc::clone(&schema),
                layout: layout.clone(),
                sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                binding: binding.clone(),
            },
        )
        .expect("member stages");
    assert_eq!(staged.member(), StagedMemberId::new(1, 7));
    let key = staged.key().clone();
    runtime
        .register_member(staged)
        .await
        .expect("member becomes durable and ready");

    let claim = runtime
        .take_residue(&key, ClaimCause::PartitionClosed)
        .expect("residue claim")
        .expect("the ready member is claimable");
    assert_eq!(claim.rows(), 1_024);
    assert!(
        runtime
            .take_residue(&key, ClaimCause::PartitionClosed)
            .expect("second residue claim")
            .is_none(),
        "a claimed member must not be claimable a second time"
    );

    let runs = runtime.gather(&claim).await.expect("claim runs");
    let assembled = runtime
        .assemble(
            &claim,
            AssembleRequest {
                runs: &runs,
                destination: crate::scribe::parquet_writer::ArtifactDestination::Local(&scratch),
                memory: crate::resources::ScribeResources::for_test(),
            },
        )
        .expect("claim assembles under its staged context");
    assert_eq!(assembled.rows, 1_024);
    assert_eq!(
        assembled.artifacts.iter().count(),
        1,
        "a claim under the target closes as one object"
    );
    assert!(
        claim_object_base(
            &claim,
            runs.wal(),
            &runtime.context_for(&key).expect("context")
        )
        .expect("claim object base")
        .contains(&claim.id().to_string()),
        "objects are named after the claim that produced them"
    );
}

/// What restart restores is exactly what the volume proves: a durable
/// member reappears as ready, its runs still carry the physical schema its
/// key fingerprints, and a fresh runtime over the same namespace can
/// therefore rebuild the encoding context without trusting memory that did
/// not survive.
#[tokio::test]
async fn a_staged_member_survives_as_the_facts_restore_rebuilds_from() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xe3a3));
    let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls"),
    );

    let tenant = DataTenantId::new_v7();
    let schema = runtime_schema();
    let layout = crate::tables::hourly_test_layout(schema.as_ref());
    let frozen = frozen_member(tenant, 512, 3);
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    let staged = runtime
        .encode_member(
            StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &layout,
                origin: StagedMemberOrigin {
                    node_id,
                    writer_epoch: WriterEpoch::new(1),
                    shard: 3,
                    generation: 11,
                    wal: StagedLsnRange { min: 30, max: 39 },
                },
                memory: crate::resources::ScribeResources::for_test(),
                ready_at: chrono::Utc::now(),
            },
            ClaimContext {
                schema: Arc::clone(&schema),
                layout: layout.clone(),
                sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                binding: binding.clone(),
            },
        )
        .expect("member stages");
    let key = staged.key().clone();
    runtime
        .register_member(staged)
        .await
        .expect("member becomes durable and ready");
    drop(runtime);

    let recovered = ScribeHotStage::new(stage_root)
        .recover(&HashSet::new())
        .await
        .expect("the staged namespace validates");
    let members = &recovered.get(&key).expect("the durable key survived").ready;
    assert_eq!(
        members.len(),
        1,
        "one unclaimed member was staged under the key"
    );
    let member = &members[0];
    assert_eq!(member.member(), StagedMemberId::new(3, 11));
    let run = member.run_paths().first().expect("the member names a run");
    let on_disk = crate::scribe::member_stager::preflight_run(run, key.tenant())
        .expect("the run carries its schema");
    assert_eq!(
        crate::parquet::footer::schema_fingerprint(on_disk.schema.as_ref()),
        key.schema_fingerprint(),
        "the schema restore reads back is the schema the key names"
    );
}

/// Members that reach neither target nor dwell are invisible to
/// [`ScribeStagingRuntime::take_claim`] but are exactly what an explicit
/// flush must settle, so every ready key is reachable as residue and each key stops
/// being ready once its residue is claimed.
#[tokio::test]
async fn drain_reaches_every_ready_key_target_and_dwell_would_hold() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xd2a2));
    let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls"),
    );

    let schema = runtime_schema();
    let layout = crate::tables::hourly_test_layout(schema.as_ref());
    let staged_at = chrono::Utc::now();
    let mut keys = Vec::new();
    for (shard, generation) in [(1_u8, 7_u64), (2, 8)] {
        let tenant = DataTenantId::new_v7();
        let frozen = frozen_member(tenant, 256, shard);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let staged = runtime
            .encode_member(
                StageMemberRequest {
                    frozen: &frozen,
                    binding: &binding,
                    layout: &layout,
                    origin: StagedMemberOrigin {
                        node_id,
                        writer_epoch: WriterEpoch::new(1),
                        shard: shard.into(),
                        generation,
                        wal: StagedLsnRange {
                            min: u64::from(shard) * 10,
                            max: u64::from(shard) * 10 + 9,
                        },
                    },
                    memory: crate::resources::ScribeResources::for_test(),
                    ready_at: staged_at,
                },
                ClaimContext {
                    schema: Arc::clone(&schema),
                    layout: layout.clone(),
                    sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                    binding: binding.clone(),
                },
            )
            .expect("member stages");
        keys.push(staged.key().clone());
        runtime
            .register_member(staged)
            .await
            .expect("member becomes durable and ready");
    }

    assert!(
        runtime
            .take_claim(staged_at)
            .expect("due claim query")
            .is_none(),
        "neither key reached its target or its dwell"
    );
    let ready = runtime.ready_keys().expect("ready keys");
    assert_eq!(ready.len(), 2, "both durable members are still unpublished");
    for key in &keys {
        assert!(ready.contains(key), "every ready key is reachable by drain");
    }

    let mut claimed_rows = 0;
    for key in &ready {
        let claim = runtime
            .take_residue(key, ClaimCause::Drain)
            .expect("residue claim")
            .expect("a ready key yields its residue");
        claimed_rows += claim.rows();
    }
    assert_eq!(claimed_rows, 512, "drain claims every staged row");
    assert!(
        runtime.ready_keys().expect("ready keys").is_empty(),
        "a swept key is no longer ready"
    );
}

/// The staged backlog counts ready and claimed members from real ownership.
///
/// A durable member is live once registered; taking a claim moves it into
/// the claim without shrinking the backlog, and only opens one outstanding
/// claim. Each value is read from the assembler that owns the members.
///
/// # Panics
///
/// Panics when staging fails or the backlog disagrees with the members and
/// claims the runtime actually holds.
#[tokio::test(flavor = "current_thread")]
async fn staged_backlog_counts_ready_and_claimed_members() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xd2a3));
    let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
    let hot_sources = Arc::new(ScribeHotSourceRegistry::new());
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls"),
    )
    .with_hot_sources(Arc::clone(&hot_sources));

    let schema = runtime_schema();
    let layout = crate::tables::hourly_test_layout(schema.as_ref());
    let tenant = DataTenantId::new_v7();
    let frozen = frozen_member(tenant, 256, 1);
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    hot_sources
        .register_memtable(
            &frozen.seal_key,
            crate::scribe::hot_source::GenerationOrdinal::new(1, 7),
        )
        .expect("the generation registers as memtable-authoritative");
    let staged = runtime
        .encode_member(
            StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &layout,
                origin: StagedMemberOrigin {
                    node_id,
                    writer_epoch: WriterEpoch::new(1),
                    shard: 1,
                    generation: 7,
                    wal: StagedLsnRange { min: 10, max: 19 },
                },
                memory: crate::resources::ScribeResources::for_test(),
                ready_at: chrono::Utc::now(),
            },
            ClaimContext {
                schema: Arc::clone(&schema),
                layout: layout.clone(),
                sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                binding: binding.clone(),
            },
        )
        .expect("member stages");
    let key = staged.key().clone();
    runtime
        .register_member(staged)
        .await
        .expect("member becomes durable and ready");

    let staged_backlog = runtime.backlog(None).expect("staged backlog");
    assert_eq!(
        staged_backlog.live_members, 1,
        "one durable member is staged and none has been published"
    );
    assert!(staged_backlog.live_bytes > 0);
    assert_eq!(staged_backlog.outstanding_claims, 0);

    let claim = runtime
        .take_residue(&key, ClaimCause::Drain)
        .expect("the ready key releases a residue claim")
        .expect("a residue claim is due");
    let claimed = runtime.backlog(None).expect("claimed backlog");
    assert_eq!(
        claimed.live_members, 1,
        "taking a claim does not publish its member"
    );
    assert_eq!(claimed.live_bytes, staged_backlog.live_bytes);
    assert_eq!(
        claimed.outstanding_claims, 1,
        "the claim is outstanding until it settles"
    );
    assert_eq!(claim.members().len(), 1);
}

/// A claim is retryable only while no publisher drives it.
///
/// A take hands its claim out already driven, so a concurrent retry sweep
/// never sees a claim still in flight. Once that drive ends without
/// settling, waiters for a claim slot are woken and the identical claim is
/// offered for retry to exactly one sweep. A full budget meanwhile is
/// typed backpressure, not an internal failure.
///
/// # Panics
///
/// Panics when staging fails, a driven claim is offered for retry, the
/// released claim is not offered exactly once, or budget exhaustion is not
/// reported as [`ClaimTakeError::BudgetExhausted`].
#[tokio::test]
async fn a_claim_is_retryable_only_while_no_publisher_drives_it() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xd21e));
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 1)
            .expect("assembler controls"),
    );
    let now = chrono::Utc::now();
    let (first, _) =
        stage_durable_members(&runtime, DataTenantId::new_v7(), node_id, 1..=1, now).await;
    let (second, _) =
        stage_durable_members(&runtime, DataTenantId::new_v7(), node_id, 1..=1, now).await;

    let claim = runtime
        .take_residue(&first, ClaimCause::Drain)
        .expect("the ready key releases a residue claim")
        .expect("a residue claim is due");
    assert!(
        runtime.retryable_claims().expect("retry sweep").is_empty(),
        "a claim still in flight is never offered for retry"
    );
    assert!(
        matches!(
            runtime.take_residue(&second, ClaimCause::Drain),
            Err(ClaimTakeError::BudgetExhausted { budget: 1 })
        ),
        "a full claim budget is typed backpressure"
    );

    let id = claim.id();
    let released = runtime.claim_released();
    assert!(!runtime.drives_no_claims());
    drop(claim);
    released.await;
    assert!(runtime.drives_no_claims());
    let retried = runtime.retryable_claims().expect("retry sweep");
    assert_eq!(
        retried.iter().map(|claim| claim.id()).collect::<Vec<_>>(),
        vec![id],
        "the unsettled claim is retried under its original identity"
    );
    assert!(
        runtime
            .retryable_claims()
            .expect("second retry sweep")
            .is_empty(),
        "a retried claim is driven by its one retrier"
    );
}

/// Concurrent registration, claim, and settlement leave the published
/// staged gauges equal to the assembler's final ownership.
///
/// Persistence workers share one runtime, so registrations, claim takes,
/// and settlements race. Four workers each stage members under fresh
/// tenants and take and settle whatever claim is due, all reporting into
/// one recorder. Once every member has been claimed and settled, the four
/// scraped gauges must equal `backlog()` — zero members, bytes, oldest
/// time, and claims — rather than whichever detached snapshot published
/// last.
///
/// # Panics
///
/// Panics when staging, claiming, or settlement fails, or when the gauges
/// disagree with the runtime's final backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_transitions_publish_the_final_backlog() {
    const WORKERS: usize = 4;
    const ROUNDS: usize = 8;
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xc0c0));
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(
            512 * 1024 * 1024,
            std::time::Duration::from_mins(5),
            WORKERS,
        )
        .expect("assembler controls"),
    );
    let ready_at = chrono::Utc::now() - chrono::Duration::minutes(10);
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let handle = tokio::runtime::Handle::current();
    let settle_due = |runtime: &ScribeStagingRuntime| -> usize {
        let mut settled = 0;
        while let Some(claim) = runtime
            .take_claim(chrono::Utc::now())
            .expect("a due claim is taken")
        {
            settled += claim.members().len();
            runtime.settle(claim.id()).expect("the claim settles");
        }
        settled
    };

    let settled = std::thread::scope(|scope| {
        let workers = (0..WORKERS)
            .map(|_| {
                scope.spawn(|| {
                    let _metrics = metrics::set_default_local_recorder(&recorder);
                    let mut settled = 0;
                    for _ in 0..ROUNDS {
                        handle.block_on(stage_durable_members(
                            &runtime,
                            DataTenantId::new_v7(),
                            node_id,
                            1..=1,
                            ready_at,
                        ));
                        settled += settle_due(&runtime);
                    }
                    settled
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("worker completes"))
            .sum::<usize>()
    });
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let settled = settled + settle_due(&runtime);
    assert_eq!(settled, WORKERS * ROUNDS, "every staged member settled");

    let backlog = runtime.backlog(None).expect("final backlog");
    assert_eq!(backlog, StagingBacklog::default());
    let gauges = recorder.snapshot().gauges;
    for family in [
        "bifrost_scribe_staging_live_members",
        "bifrost_scribe_staging_live_bytes",
        "bifrost_scribe_staging_oldest_member_timestamp_seconds",
        "bifrost_scribe_staging_outstanding_claims",
    ] {
        assert_eq!(
            gauges.get(family).copied(),
            Some(0.0),
            "{family} ends at the runtime's final backlog"
        );
    }
}

/// Stages one member per shard of one partition through `runtime` and
/// drives each to durable, ready state at `ready_at`, returning the shared
/// assembly key and the staged member ids in shard order.
///
/// Recovery owners need a claim whose members can be moved into different
/// terminal states independently, so the fixture stages real members rather
/// than synthesising stage entries.
///
/// # Panics
///
/// Panics when a member fails to resolve its binding, encode, or register,
/// or when the members do not share one assembly key.
pub(super) async fn stage_durable_members(
    runtime: &ScribeStagingRuntime,
    tenant: DataTenantId,
    node_id: NodeId,
    shards: std::ops::RangeInclusive<u8>,
    ready_at: DateTime<Utc>,
) -> (ScribeAssemblyKey, Vec<StagedMemberId>) {
    let schema = &runtime_schema();
    let layout = &crate::tables::hourly_test_layout(schema.as_ref());
    let mut key = None;
    let mut member_ids = Vec::new();
    for shard in shards {
        let frozen = frozen_member(tenant, 64, shard);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let staged = runtime
            .encode_member(
                StageMemberRequest {
                    frozen: &frozen,
                    binding: &binding,
                    layout,
                    origin: StagedMemberOrigin {
                        node_id,
                        writer_epoch: WriterEpoch::new(1),
                        shard: u16::from(shard),
                        generation: u64::from(shard),
                        wal: StagedLsnRange {
                            min: u64::from(shard) * 10,
                            max: u64::from(shard) * 10 + 9,
                        },
                    },
                    memory: crate::resources::ScribeResources::for_test(),
                    ready_at,
                },
                ClaimContext {
                    schema: Arc::clone(schema),
                    layout: layout.clone(),
                    sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                    binding: binding.clone(),
                },
            )
            .expect("member stages");
        key.get_or_insert_with(|| staged.key().clone());
        member_ids.push(staged.member());
        runtime
            .register_member(staged)
            .await
            .expect("member becomes durable and ready");
    }
    (key.expect("one assembly key"), member_ids)
}

/// Asserts recovery left no hot-source authority behind for any member of
/// the restored claim.
///
/// A surviving authority would let a reader serve rows from a member the
/// claim already retired, so every generation ordinal must resolve to
/// `None` once restore completes.
///
/// # Panics
///
/// Panics when an authority lookup fails or still names a live authority.
fn assert_no_restored_authority_survives(
    hot_sources: &ScribeHotSourceRegistry,
    key: &ScribeAssemblyKey,
    member_ids: &[StagedMemberId],
) {
    let seal_key = key.seal_key();
    for member in member_ids {
        assert_eq!(
            hot_sources
                .authority(
                    &seal_key,
                    crate::scribe::hot_source::GenerationOrdinal::new(
                        member.shard(),
                        member.generation(),
                    ),
                )
                .expect("authority lookup"),
            None
        );
    }
}

/// Records `member_ids` as one committed claim, the durable state a crash
/// after the fenced commit and before any removal leaves.
///
/// # Panics
///
/// Panics when the stage refuses the formation or the commit.
pub(super) async fn commit_claim(
    stage: &ScribeHotStage,
    key: &ScribeAssemblyKey,
    claim: StagingClaimId,
    member_ids: &[StagedMemberId],
) {
    stage
        .form_claim(key, claim, member_ids, None)
        .await
        .expect("the claim forms");
    stage
        .commit_claim(
            key,
            claim,
            member_ids,
            None,
            crate::scribe::hot_stage::ClaimCommit {
                file_list_commit_key: "node:10:49".to_owned(),
                published_object_identities: vec![format!("objects/{claim}/hot-0.parquet")],
            },
        )
        .await
        .expect("the commit records");
}

/// Crashes a committed four-member claim inside its removal, then proves
/// restart retires it.
///
/// The claim record names the commit, and the first `retired` members are
/// already removed. With `half_removed`, the next two survivors are left
/// the way a crash inside one member's removal leaves it: one has lost a
/// run, the other every run. Restart must retire every survivor without
/// republishing, and leave no claim to resume, no member directory, no
/// claim record, and no authority.
///
/// # Panics
///
/// Panics when the fixture cannot stage or drive the claim, or when
/// recovery republishes, leaves a resumable claim, leaves a member
/// directory or claim record, or leaves a restored authority alive.
async fn recovers_claim_interrupted_inside_its_removal(retired: usize, half_removed: bool) {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xba7));
    let stage = Arc::new(ScribeHotStage::new(stage_root.clone()));
    let config = || {
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls")
    };
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        config(),
    );
    let tenant = DataTenantId::new_v7();
    let (key, member_ids) =
        stage_durable_members(&runtime, tenant, node_id, 1..=4, chrono::Utc::now()).await;
    let claim = runtime
        .take_residue(&key, ClaimCause::Drain)
        .expect("residue claim")
        .expect("four members form one claim");
    commit_claim(&stage, &key, claim.id(), &member_ids).await;
    for member in &member_ids[..retired] {
        std::fs::remove_dir_all(stage.member_directory(&key, *member))
            .expect("members removed before the crash");
    }
    if half_removed {
        half_remove(&stage.member_directory(&key, member_ids[retired]), false);
        half_remove(&stage.member_directory(&key, member_ids[retired + 1]), true);
    }
    let claim_id = claim.id();
    drop(claim);
    drop(runtime);

    let hot_sources = Arc::new(ScribeHotSourceRegistry::new());
    let recovered = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        config(),
    )
    .with_hot_sources(Arc::clone(&hot_sources));
    let pool: OperatorPool = sqlx::PgPool::connect_lazy("postgres://unused/unused")
        .expect("lazy pool")
        .into();
    assert_eq!(
        recovered
            .restore(&pool, &HashSet::new())
            .await
            .expect("claim recovers"),
        0,
        "a committed claim is retired, never republished"
    );
    assert!(
        recovered
            .resumable_claims()
            .expect("claim index")
            .is_empty()
    );
    assert!(
        stage
            .claim_record(&key, claim_id)
            .await
            .expect("the claim record reads")
            .is_none(),
        "the retired claim's record is removed"
    );
    assert_claim_fully_retired(&stage, &hot_sources, &key, &member_ids).await;
}

/// Asserts a restarted stage kept nothing of a retired claim: no staged
/// member, no member directory, and no hot-source authority.
///
/// # Panics
///
/// Panics when the stage cannot be rescanned, a member survives the
/// rescan or left its directory behind, or an authority is still live.
async fn assert_claim_fully_retired(
    stage: &ScribeHotStage,
    hot_sources: &ScribeHotSourceRegistry,
    key: &ScribeAssemblyKey,
    member_ids: &[StagedMemberId],
) {
    assert!(
        stage
            .recover(&HashSet::new())
            .await
            .expect("stage rescans")
            .is_empty()
    );
    for member in member_ids {
        assert!(
            !stage.member_directory(key, *member).exists(),
            "member {member:?} left its directory behind"
        );
    }
    assert_no_restored_authority_survives(hot_sources, key, member_ids);
}

/// Removes runs from one member directory the way a crash inside its
/// removal can leave it: every run when `all`, otherwise only the first.
///
/// # Panics
///
/// Panics when the directory cannot be listed or a run cannot be removed.
fn half_remove(directory: &Path, all: bool) {
    let mut runs: Vec<_> = std::fs::read_dir(directory)
        .expect("member directory lists")
        .map(|entry| entry.expect("member directory entry").path())
        .collect();
    runs.sort();
    let removed = if all { runs.len() } else { 1 };
    for run in &runs[..removed] {
        std::fs::remove_file(run).expect("crash removes the run");
    }
}

/// A claim that crashed after recording its commit, before any member was
/// removed, retires on restart.
///
/// # Panics
///
/// Panics when recovery leaves the claim, its bytes, or its authority.
#[tokio::test]
async fn a_claim_crashed_after_its_cleanup_step_retires_on_restart() {
    recovers_claim_interrupted_inside_its_removal(0, false).await;
}

/// A claim that crashed partway through its batched removal retires its
/// surviving members on restart.
///
/// # Panics
///
/// Panics when recovery leaves the claim, its bytes, or its authority.
#[tokio::test]
async fn a_claim_crashed_inside_its_batched_removal_retires_on_restart() {
    recovers_claim_interrupted_inside_its_removal(2, false).await;
}

/// A claim that crashed inside one member's removal — a member left with
/// some of its runs, another with none — retires every survivor on restart
/// instead of refusing to start.
///
/// # Panics
///
/// Panics when recovery refuses a half-removed member or leaves the
/// claim, its bytes, a member directory, or its authority.
#[tokio::test]
async fn a_claim_crashed_inside_one_member_removal_retires_on_restart() {
    recovers_claim_interrupted_inside_its_removal(1, true).await;
}

/// A live claim refused inside its removal is finished by its next driver,
/// without a restart and without republishing.
///
/// Four members are staged under a pod authority registry. Retried with no
/// claim record, and again with a record that names no commit, the claim
/// is not finished: nothing proves a commit, so it must publish again. The
/// record then names the commit with every authority on the published
/// object, and the removal is interrupted the way a refused attempt leaves
/// it: one member removed and released, one with no runs left but still
/// registered, one missing a run, one left whole. The retried claim must finish —
/// every survivor retired, every authority released, its slot back in the
/// budget — through the lazy, never-connected pool, which proves nothing
/// was committed again.
///
/// # Panics
///
/// Panics when the fixture cannot stage or drive the claim, when the
/// pre-commit claim is finished, or when the committed claim is not
/// finished, keeps its slot, or leaves a member, directory, or authority.
#[tokio::test]
async fn a_live_claim_refused_inside_its_removal_finishes_without_republication() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xf1e));
    let tenant = DataTenantId::new_v7();
    let seal_key = frozen_member(tenant, 1, 1).seal_key;
    let hot_sources = Arc::new(ScribeHotSourceRegistry::new());
    for shard in 1..=4_u8 {
        hot_sources
            .register_memtable(
                &seal_key,
                crate::scribe::hot_source::GenerationOrdinal::new(
                    u16::from(shard),
                    u64::from(shard),
                ),
            )
            .expect("memtable generation registers");
    }
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(Arc::clone(&stage), &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 1)
            .expect("assembler controls"),
    )
    .with_hot_sources(Arc::clone(&hot_sources));
    let (key, member_ids) =
        stage_durable_members(&runtime, tenant, node_id, 1..=4, chrono::Utc::now()).await;
    drop(
        runtime
            .take_residue(&key, ClaimCause::Drain)
            .expect("residue claim")
            .expect("four members form one claim"),
    );
    let mut retried = runtime.retryable_claims().expect("retry sweep");
    let claim = retried.pop().expect("the refused claim is retried");
    assert!(
        !runtime
            .finish_committed(&claim)
            .await
            .expect("pre-commit claim reads"),
        "a claim with no record publishes again"
    );
    stage
        .form_claim(&key, claim.id(), &member_ids, None)
        .await
        .expect("the claim forms");
    assert!(
        !runtime
            .finish_committed(&claim)
            .await
            .expect("formed claim reads"),
        "a claim whose record names no commit publishes again"
    );

    interrupt_committed_removal(&stage, &hot_sources, &key, &member_ids, &claim.id()).await;
    assert!(
        runtime
            .finish_committed(&claim)
            .await
            .expect("the committed claim finishes"),
        "a claim whose record names the commit is finished, not republished"
    );
    drop(claim);
    assert!(runtime.resumable_claims().expect("claim index").is_empty());
    assert_eq!(
        runtime.backlog(None).expect("backlog").outstanding_claims,
        0,
        "the finished claim returns its slot to the budget"
    );
    assert_claim_fully_retired(&stage, &hot_sources, &key, &member_ids).await;
}

/// Leaves a claim the way a publication refused inside its removal does.
///
/// The claim record names the commit and every member's authority is on
/// the committed object, exactly as publication orders it. Then only part
/// of the removal happens: the first member is removed and released, the
/// second loses every run but keeps its authority, the third loses one
/// run, and the fourth is untouched.
///
/// # Panics
///
/// Panics when the stage refuses the commit or removal, or the registry
/// refuses an advance or release.
async fn interrupt_committed_removal(
    stage: &ScribeHotStage,
    hot_sources: &ScribeHotSourceRegistry,
    key: &ScribeAssemblyKey,
    member_ids: &[StagedMemberId],
    claim: &StagingClaimId,
) {
    let seal_key = key.seal_key();
    let ordinal = |member: &StagedMemberId| {
        crate::scribe::hot_source::GenerationOrdinal::new(member.shard(), member.generation())
    };
    stage
        .commit_claim(
            key,
            *claim,
            member_ids,
            None,
            crate::scribe::hot_stage::ClaimCommit {
                file_list_commit_key: "node:10:49".to_owned(),
                published_object_identities: vec![format!("objects/{claim}/hot-0.parquet")],
            },
        )
        .await
        .expect("the commit records");
    for member in member_ids {
        hot_sources
            .advance(
                &seal_key,
                ordinal(member),
                crate::scribe::hot_source::HotAuthority::Published {
                    object_keys: vec![format!("objects/{claim}/hot-0.parquet")],
                },
            )
            .expect("authority moves to the committed object");
    }
    std::fs::remove_dir_all(stage.member_directory(key, member_ids[0]))
        .expect("the refused attempt removed one member");
    hot_sources
        .release(&seal_key, ordinal(&member_ids[0]))
        .expect("and released its authority");
    half_remove(&stage.member_directory(key, member_ids[1]), true);
    half_remove(&stage.member_directory(key, member_ids[2]), false);
}

/// Freezes one generation of `batches` for `tenant` under their shared schema.
fn frozen_generation(tenant: DataTenantId, batches: Vec<RecordBatch>) -> FrozenMemtable {
    let schema = batches[0].schema();
    let arrow_bytes = batches
        .iter()
        .map(crate::scribe::memory::retained_arrow_bytes)
        .sum();
    FrozenMemtable {
        seal_id: 1,
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "staged_runtime"),
            crate::test_support::day_partition(2026, 7, 14),
        ),
        shard_id: 1,
        schema,
        batches: batches.into(),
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

/// Encodes `frozen` as a direct claim with the target set to its raw size.
///
/// Returns the scratch the sealed objects live in and the objects.
fn encode_direct_at_raw_size(
    frozen: &FrozenMemtable,
    memory: &crate::resources::ScribeResources,
    variant_layouts: &Arc<crate::scribe::layout_cache::VariantLayoutCache>,
) -> (tempfile::TempDir, BoundedParquetArtifactSet) {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    let scratch = root.path().join("objects");
    for path in [&stage_root, &wal_root, &scratch] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0xd1ec));
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let target = u64::try_from(frozen.arrow_bytes).expect("raw size fits u64");
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(target, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls"),
    )
    .with_variant_layouts(Arc::clone(variant_layouts));
    {
        let _held = runtime.hold_staging();
        assert!(
            !runtime.publishes_directly(frozen, false),
            "a staging hold stages every frozen generation, whatever its size"
        );
    }
    assert!(
        !runtime.publishes_directly(frozen, true),
        "memtable pressure routes frozen generations through staging to release immutable bytes first"
    );
    assert!(runtime.publishes_directly(frozen, false));
    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    let binding =
        TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
    let direct = runtime
        .direct_claim(
            &StageMemberRequest {
                frozen,
                binding: &binding,
                layout: &layout,
                origin: StagedMemberOrigin {
                    node_id,
                    writer_epoch: WriterEpoch::new(1),
                    shard: 1,
                    generation: 7,
                    wal: StagedLsnRange { min: 10, max: 19 },
                },
                memory: memory.clone(),
                ready_at: chrono::Utc::now(),
            },
            ClaimContext {
                schema: Arc::clone(&frozen.schema),
                layout: layout.clone(),
                sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
                binding: binding.clone(),
            },
        )
        .expect("direct claim");
    let artifacts = runtime
        .encode_direct(
            &direct,
            frozen,
            crate::scribe::parquet_writer::ArtifactDestination::Local(&scratch),
            memory.clone(),
        )
        .expect("direct claim encodes");
    (root, artifacts)
}

/// Reads every row of one sealed object in file order.
fn read_object(path: &Path) -> RecordBatch {
    let batches = crate::vortex::SealedRun::open_recovered(path)
        .expect("sealed object")
        .into_batches(None, 8192)
        .expect("object reader")
        .collect::<Result<Vec<_>, _>>()
        .expect("object rows");
    arrow::compute::concat_batches(&batches[0].schema(), &batches).expect("object batch")
}

/// A target-size key whose rows span two candidates publishes one object in sort order.
///
/// The two stored batches hold 65,536 even and 65,536 odd event times, so
/// the key's sort order interleaves them and neither batch is a sorted
/// slice of the object.
#[tokio::test]
async fn a_direct_claim_publishes_one_globally_sorted_object() {
    let schema = runtime_schema();
    let batch = |parity: i64| {
        let times: arrow::array::ArrayRef = Arc::new(
            TimestampMicrosecondArray::from_iter_values(
                (0..65_536_i64).map(|row| row * 2 + parity),
            )
            .with_timezone("+00:00"),
        );
        RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(&times), times])
            .expect("fixture batch")
    };
    let frozen = frozen_generation(DataTenantId::new_v7(), vec![batch(1), batch(0)]);

    let (_root, artifacts) = encode_direct_at_raw_size(
        &frozen,
        &crate::resources::ScribeResources::for_test(),
        &Arc::default(),
    );

    assert_eq!(
        artifacts.len(),
        1,
        "a direct claim publishes exactly one object"
    );
    let object = read_object(artifacts[0].local_file().expect("local artifact"));
    let times = object
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .expect("event times");
    assert_eq!(
        times.values().to_vec(),
        (0..131_072_i64).collect::<Vec<_>>(),
        "the object holds every row in physical sort order"
    );
}

/// A cold target-size key with a consistent Variant shape publishes a shredded object.
///
/// No layout is cached for the table, so the generation is canonical; the
/// object's layout comes from the claim's own sample, and the process
/// learns it for later generations.
#[tokio::test]
async fn a_direct_claim_shreds_its_object_with_a_sampled_layout() {
    let json: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from_iter_values(
        (0..2_000).map(|row| format!(r#"{{"status":{row},"route":"api"}}"#)),
    ));
    let variant: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("valid JSON")
        .into();
    let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the stored shape");
    let times: arrow::array::ArrayRef =
        Arc::new(TimestampMicrosecondArray::from_iter_values(0..2_000).with_timezone("+00:00"));
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            crate::tables::fields::ts_us_utc(wyrd_spec::vala::WYRD_INGESTED_AT, false),
            wyrd_types::variant::variant_field("v", true),
        ])),
        vec![Arc::clone(&times), times, variant],
    )
    .expect("variant batch");
    let tenant = DataTenantId::new_v7();
    let frozen = frozen_generation(tenant, vec![batch]);
    let memory = crate::resources::ScribeResources::for_test();

    let variant_layouts = Arc::default();
    let (_root, artifacts) = encode_direct_at_raw_size(&frozen, &memory, &variant_layouts);

    assert_eq!(artifacts.len(), 1);
    let object = crate::vortex::SealedRun::open_recovered(
        artifacts[0].local_file().expect("local artifact"),
    )
    .expect("sealed object");
    let shredded = object
        .footer()
        .compressed_field_sizes()
        .expect("the footer attributes field sizes")
        .iter()
        .any(|(path, _)| {
            matches!(
                crate::vortex::evidence::field_names(path).as_slice(),
                ["v", _, "typed_value"]
            )
        });
    assert!(
        shredded,
        "the final object is shredded with the claim's sampled layout"
    );
    assert!(
        variant_layouts
            .physical_for_test(tenant, &frozen.seal_key.table)
            .is_some(),
        "the learned layout is installed for later generations"
    );
}

/// UTC day/month counter observer matching `IngressBudgetTracker`'s unsigned
/// saturating counter adjustment semantics.
#[derive(Default)]
struct UtcCounterObserver {
    day_bytes: std::sync::Mutex<HashMap<(DataTenantId, i64), u64>>,
    month_bytes: std::sync::Mutex<HashMap<(DataTenantId, i32, u32), u64>>,
    reconcile_calls: std::sync::atomic::AtomicUsize,
}

impl UtcCounterObserver {
    fn adjust(counter: &mut u64, delta: i64) {
        if delta >= 0 {
            *counter = counter.saturating_add(delta.unsigned_abs());
        } else {
            *counter = counter.saturating_sub(delta.unsigned_abs());
        }
    }

    fn day_key(receipt_micros: i64) -> i64 {
        receipt_micros.div_euclid(86_400_000_000)
    }

    fn month_key(tenant: DataTenantId, receipt_micros: i64) -> (DataTenantId, i32, u32) {
        use chrono::Datelike as _;
        let dt = DateTime::from_timestamp_micros(receipt_micros).expect("valid utc timestamp");
        (tenant, dt.year(), dt.month())
    }

    fn assert_counters_eq(
        &self,
        tenant: DataTenantId,
        receipt_micros: i64,
        expected: u64,
        label: &str,
    ) {
        assert_eq!(
            self.day_bytes
                .lock()
                .expect("day lock")
                .get(&(tenant, Self::day_key(receipt_micros)))
                .copied(),
            Some(expected),
            "daily UTC counter must equal exact canonical bytes after {label}"
        );
        assert_eq!(
            self.month_bytes
                .lock()
                .expect("month lock")
                .get(&Self::month_key(tenant, receipt_micros))
                .copied(),
            Some(expected),
            "monthly UTC counter must equal exact canonical bytes after {label}"
        );
    }
}

impl crate::usage::IngressBudgetObserver for UtcCounterObserver {
    fn record(&self, tenant: DataTenantId, receipt_micros: i64, bytes: u64) {
        *self
            .day_bytes
            .lock()
            .expect("day lock")
            .entry((tenant, Self::day_key(receipt_micros)))
            .or_insert(0) += bytes;
        *self
            .month_bytes
            .lock()
            .expect("month lock")
            .entry(Self::month_key(tenant, receipt_micros))
            .or_insert(0) += bytes;
    }

    fn reconcile(&self, tenant: DataTenantId, receipt_micros: i64, delta: i64) {
        if delta == 0 {
            return;
        }
        self.reconcile_calls.fetch_add(1, Ordering::AcqRel);
        let mut days = self.day_bytes.lock().expect("day lock");
        Self::adjust(
            days.entry((tenant, Self::day_key(receipt_micros)))
                .or_insert(0),
            delta,
        );
        let mut months = self.month_bytes.lock().expect("month lock");
        Self::adjust(
            months
                .entry(Self::month_key(tenant, receipt_micros))
                .or_insert(0),
            delta,
        );
    }
}

/// Builds a Variant-bearing frozen generation whose O(columns) append estimate
/// strictly differs from canonical [`crate::usage::meter_rows`].
fn variant_frozen_generation(tenant: DataTenantId, receipt_micros: i64) -> FrozenMemtable {
    let json: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from_iter_values(
        (0..64).map(|row| format!(r#"{{"status":{row},"route":"api/v1/verify"}}"#)),
    ));
    let variant: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("valid JSON")
        .into();
    let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the stored shape");
    let times: arrow::array::ArrayRef = Arc::new(
        TimestampMicrosecondArray::from_iter_values((0..64).map(|row| receipt_micros + row))
            .with_timezone("+00:00"),
    );
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            crate::tables::fields::ts_us_utc(wyrd_spec::vala::WYRD_INGESTED_AT, false),
            wyrd_types::variant::variant_field("v", true),
        ])),
        vec![Arc::clone(&times), times, variant],
    )
    .expect("variant batch");
    frozen_generation(tenant, vec![batch])
}

/// Runs two persistence attempts (initial attempt + retry) over the same
/// Variant `FrozenMemtable` and verifies exact canonical UTC day/month bytes.
fn assert_retry_reconciles_once(
    runtime: &ScribeStagingRuntime,
    observer: &UtcCounterObserver,
    node_id: NodeId,
    receipt_micros: i64,
    direct: bool,
) {
    use crate::usage::IngressBudgetObserver as _;

    let tenant = DataTenantId::new_v7();
    let frozen = variant_frozen_generation(tenant, receipt_micros);
    let est = crate::usage::estimate_ingress_bytes(tenant, &frozen.seal_key.table, &frozen.batches);
    let canonical: u64 = crate::usage::meter_rows(tenant, &frozen.seal_key.table, &frozen.batches)
        .expect("canonical meter")
        .expect("metered summary")
        .entries
        .iter()
        .map(|e| e.bytes)
        .sum();
    assert_ne!(est, canonical, "Variant fixture must have nonzero delta");
    observer.record(tenant, receipt_micros, est);

    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    let binding =
        TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).expect("binding");
    let origin = StagedMemberOrigin {
        node_id,
        writer_epoch: WriterEpoch::new(1),
        shard: 1,
        generation: if direct { 2 } else { 1 },
        wal: StagedLsnRange { min: 1, max: 5 },
    };
    let before_calls = observer.reconcile_calls.load(Ordering::Acquire);
    for attempt in 0..2 {
        let req = StageMemberRequest {
            frozen: &frozen,
            binding: &binding,
            layout: &layout,
            origin,
            memory: crate::resources::ScribeResources::for_test(),
            ready_at: chrono::Utc::now(),
        };
        let ctx = ClaimContext {
            schema: Arc::clone(&frozen.schema),
            layout: layout.clone(),
            sort_order_id: crate::catalog::layout::BIFROST_SORT_ORDER_ID,
            binding: binding.clone(),
        };
        if direct {
            let _ = runtime
                .direct_claim(&req, ctx)
                .unwrap_or_else(|e| panic!("direct attempt {attempt} failed: {e}"));
        } else {
            let _ = runtime
                .encode_member(req, ctx)
                .unwrap_or_else(|e| panic!("staged attempt {attempt} failed: {e}"));
        }
    }
    assert_eq!(
        observer.reconcile_calls.load(Ordering::Acquire),
        before_calls + 1
    );
    let label = if direct {
        "direct retry"
    } else {
        "staged retry"
    };
    observer.assert_counters_eq(tenant, receipt_micros, canonical, label);
}

/// Retrying staged encoding or direct-claim preparation for the same frozen
/// generation after a failed persistence attempt must apply the signed
/// `(canonical - estimated)` reconciliation delta exactly once to both UTC day
/// and UTC month counters, never `E + 2(C - E)`.
///
/// # Panics
///
/// Panics when the Variant fixture has zero estimate delta, staging or direct
/// preparation fails, or either UTC counter deviates from the canonical byte
/// total after retry.
#[tokio::test]
async fn reconcile_live_ingress_is_idempotent_across_persistence_retries() {
    let root = tempfile::tempdir().expect("runtime root");
    let stage_root = root.path().join("stage");
    let wal_root = root.path().join("member-wal");
    for path in [&stage_root, &wal_root] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let node_id = NodeId::new(uuid::Uuid::from_u128(0x1de1));
    let actor = StreamIdentity::new(node_id, WriterEpoch::new(1));
    let observer = Arc::new(UtcCounterObserver::default());
    let slot = Arc::new(std::sync::OnceLock::new());
    let _ = slot.set(Arc::clone(&observer) as Arc<dyn crate::usage::IngressBudgetObserver>);
    let stage = Arc::new(ScribeHotStage::new(stage_root));
    let runtime = ScribeStagingRuntime::new(
        Arc::clone(&stage),
        publisher(stage, &wal_root, node_id),
        StagingAssemblerConfig::new(512 * 1024 * 1024, std::time::Duration::from_mins(5), 4)
            .expect("assembler controls"),
    )
    .with_ingress_observer(actor, slot);

    let receipt_micros = DateTime::from_timestamp(1_784_000_000, 0)
        .expect("timestamp")
        .timestamp_micros();
    assert_retry_reconciles_once(&runtime, &observer, node_id, receipt_micros, false);
    assert_retry_reconciles_once(&runtime, &observer, node_id, receipt_micros, true);
}
