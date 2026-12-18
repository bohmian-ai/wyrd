use super::*;
use crate::scan_sizing::oracle_target_partitions;
use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::MemoryConsumer;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::prelude::{SessionConfig, SessionContext};

/// Every Oracle session owner must set all four Parquet reader pushdown
/// and indexing options to exactly `true`; a closed leaf predicate only
/// prunes files, row groups, and pages when the reader is configured to
/// use it. It must also let the planner trust the scans' inexact row
/// counts, or every small scan is split across all partitions.
#[test]
fn oracle_reader_session_options_contract() {
    let config =
        OracleSessionShape::new(4).apply(datafusion::execution::context::SessionConfig::new());
    let parquet_options = &config.options().execution.parquet;
    assert!(parquet_options.pushdown_filters);
    assert!(parquet_options.reorder_filters);
    assert!(parquet_options.bloom_filter_on_read);
    assert!(parquet_options.enable_page_index);
    assert!(
        config
            .options()
            .execution
            .use_row_number_estimates_to_optimize_partitioning
    );
}

fn policy(roles: &[BifrostRole]) -> BifrostResourcePolicy {
    let roles: BTreeSet<BifrostRole> = roles.iter().copied().collect();
    BifrostResourcePolicy {
        roles,
        process_memory_limit_bytes: None,
        server_memory_min_bytes: None,
        bifrost_memory_limit_bytes: None,
        scratch_limit_bytes: None,
        effective_cpu: None,
        scribe_workers: ScribeWorkerOverrides::default(),
        oracle_query_slot_limit: None,
        oracle_partition_scan_bytes: None,
        scratch_root: None,
        volume_roots: None,
    }
}

/// Builds an injected observation whose default plan has a `cap`-byte
/// shared Bifrost cap above the default server minimum.
fn snapshot(cap: usize) -> SystemResourceSnapshot {
    SystemResourceSnapshot {
        memory_limit_bytes: cap + DEFAULT_SERVER_MEMORY_MIN_BYTES,
        effective_cpu: 8,
        scratch_capacity_bytes: 2 * 1024 * 1024 * 1024,
        scratch_available_bytes: 2 * 1024 * 1024 * 1024,
        memory_source: ResourceSource::Injected,
        cpu_source: ResourceSource::Injected,
    }
}

/// Startup applies a CPU cap before deriving Scribe workers, never raises
/// detected CPU, and refuses a zero observation or cap.
///
/// # Panics
///
/// Panics when a cap is not applied before derivation or an invalid CPU
/// does not refuse startup.
#[test]
fn startup_cpu_cap_applies_before_derivation() {
    let resolve = |observed: usize, cap: Option<usize>| {
        let mut snapshot = snapshot(1024 * MIB);
        snapshot.effective_cpu = observed;
        let mut policy = policy(&[BifrostRole::Scribe]);
        policy.effective_cpu = cap;
        BifrostRuntimeResources::from_snapshot(snapshot, policy).map(|owner| owner.plan())
    };
    let capped = resolve(16, Some(8)).expect("a reducing cap resolves");
    assert_eq!(capped.effective_cpu, 8);
    assert_eq!(
        capped.scribe_workers,
        ScribeWorkers::resolve(8, ScribeWorkerOverrides::default())
    );
    let raised = resolve(4, Some(16)).expect("a cap above detection is ignored");
    assert_eq!(raised.effective_cpu, 4, "a cap never raises detected CPU");
    assert!(matches!(
        resolve(0, None),
        Err(BifrostResourceError::Unavailable { .. })
    ));
    assert!(matches!(
        resolve(8, Some(0)),
        Err(BifrostResourceError::InvalidPlan { .. })
    ));
}

/// Boot composition preserves the selected message bound and rejects a clamp.
///
/// # Panics
///
/// Panics when valid composition loses the selected bound or an invalid
/// message-to-aggregate relationship is silently accepted.
#[test]
fn transport_message_limit_is_frozen_separately_from_aggregate_capacity() {
    let selected = 201 * MIB;
    let resources = BifrostRuntimeResources::from_snapshot_with_transport_message_limit(
        snapshot(2 * 1024 * MIB),
        policy(&[BifrostRole::Scribe]),
        selected,
    )
    .expect("selected maximum fits derived aggregate capacity");
    let admission = resources
        .compose_roles()
        .expect("role composition")
        .transport_admission();
    assert_eq!(admission.message_limit_bytes(), selected);
    assert_eq!(
        admission.limit_bytes(),
        resources.plan().managed_memory_bytes
    );

    let aggregate = resources.plan().managed_memory_bytes;
    assert!(
        BifrostRuntimeResources::from_snapshot_with_transport_message_limit(
            snapshot(2 * 1024 * MIB),
            policy(&[BifrostRole::Scribe]),
            aggregate + 1,
        )
        .is_err(),
        "boot must reject rather than clamp a selected maximum above aggregate capacity"
    );
}

/// Fills the Oracle slot budget with Interactive envelopes, leaving room for
/// `spare` more.
///
/// Admission charges slot units rather than a whole memory grant cap, so a
/// fixture box holds several envelopes. Tests
/// that need a refusal — races for a last slot, refusal telemetry, floor
/// protection — must drive the budget to that edge instead of assuming it.
/// The returned owners must stay alive for the budget to remain full.
///
/// # Panics
///
/// Panics when the governor cannot report a snapshot or refuses an envelope
/// that still fits inside the budget.
fn saturate_oracle_slots(oracle: &OracleResources, spare: usize) -> Vec<OracleQueryResources> {
    let mut held = Vec::new();
    while let Ok(worker) = oracle.try_acquire_query(interactive_query(8)) {
        held.push(worker);
    }
    held.truncate(held.len().saturating_sub(spare));
    held
}

/// A query-ceiling refusal names the consumer that asked and the pod's
/// largest holders, so an operator can see which operator starved which.
///
/// # Panics
///
/// Panics when the refusal is missing or omits either consumer name.
#[test]
fn query_ceiling_refusal_names_the_consumers() {
    let roles = BifrostRuntimeResources::composed_for_test(
        512 * MIB,
        8 * 1024 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("interactive leader");
    let pool = Arc::clone(query.execution().memory_pool());
    let holder = MemoryConsumer::new("ceiling-holder").register(&pool);
    holder.grow(1);
    let refused = MemoryConsumer::new("over-ceiling-sorter").register(&pool);
    let refusal = refused
        .try_grow(query.execution().granted_memory_bytes())
        .expect_err("growth past the query ceiling is refused")
        .to_string();
    assert!(refusal.contains("over-ceiling-sorter"), "{refusal}");
    assert!(refusal.contains("ceiling-holder"), "{refusal}");
}

/// Dropping a query's memory view while it still holds bytes poisons the
/// shared root as an accounting failure.
///
/// Settled graphs release inline with no drain, so the view's drop is the
/// only leak check. Charging the view directly, behind its reservation's
/// back, leaves bytes no consumer will ever return; once the reservation,
/// the pool handle, and the query are gone the view drops holding them.
///
/// # Panics
///
/// Panics when the root is unhealthy before the drop or not poisoned for
/// accounting after it.
#[test]
fn oracle_view_dropped_holding_bytes_poisons_the_root() {
    let roles = BifrostRuntimeResources::composed_for_test(
        512 * MIB,
        8 * 1024 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("interactive leader");
    let pool = Arc::clone(query.execution().memory_pool());
    let reservation = MemoryConsumer::new("leaking-operator").register(&pool);
    pool.grow(&reservation, MIB);
    assert!(oracle.health().reason().is_none());
    drop(reservation);
    drop(pool);
    drop(query);
    assert_eq!(
        oracle.health().reason(),
        Some(BifrostResourcePoisonReason::Accounting)
    );
}

/// Concurrent Oracle queries compete beneath exactly one governed root.
///
/// Independent per-query pools let three admitted ceilings sum above the
/// memory the pod owns. This admits an Interactive query, an Analytical
/// leader, and an Analytical follower whose ceilings do exactly that, then
/// grows spillable and non-spillable consumers on all three concurrently.
/// Aggregate fallible growth must stop at the shared root, a refused
/// reservation must retain nothing, release must restore both the query and
/// the process baselines without poisoning, and the next query must be
/// admitted on the same healthy owner.
///
/// # Panics
///
/// Panics when the fixture does not oversubscribe the root, when aggregate
/// growth exceeds it, when a refusal retains bytes, when a spilling
/// operator fails untyped, or when teardown leaves the process ledger or
/// health changed.
#[tokio::test]
async fn oracle_queries_share_one_governed_memory_root() {
    // Scratch is deliberately generous: this covers the memory root, and a
    // scratch refusal would stop the fixture before it ever contends.
    let roles = BifrostRuntimeResources::composed_for_test(
        512 * MIB,
        8 * 1024 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let baseline = oracle.snapshot().expect("idle baseline");
    let interactive = oracle
        .try_acquire_query(interactive_query(8))
        .expect("interactive leader");
    let analytical = oracle
        .try_acquire_query(analytical_query(8))
        .expect("analytical leader");
    let worker = oracle
        .try_acquire_query(analytical_query(8))
        .expect("analytical follower");
    let root_limit = oracle.shared_memory_limit();
    assert!(
        interactive.execution().granted_memory_bytes()
            + analytical.execution().granted_memory_bytes()
            + worker.execution().granted_memory_bytes()
            > root_limit,
        "the fixture must oversubscribe the shared root for this to prove anything"
    );

    let pools = [
        Arc::clone(interactive.execution().memory_pool()),
        Arc::clone(analytical.execution().memory_pool()),
        Arc::clone(worker.execution().memory_pool()),
    ];
    let step = root_limit / 4;
    let admitted = contend_for_shared_root(&pools, step);
    assert!(admitted > 0, "the shared root must admit some growth");
    assert!(
        admitted <= root_limit,
        "aggregate fallible growth must stop at the shared root"
    );
    assert!(
        admitted < pools.len() * 3 * step,
        "the root must have refused growth the independent ceilings would have allowed"
    );

    // A real spilling operator meets the same root. Pinning the whole root
    // through one query leaves the sort no memory, and a query that also
    // has no scratch cannot spill its runs, so it must fail typed rather
    // than exceed the pod.
    let pin = MemoryConsumer::new("shared-root-pin").register(&pools[1]);
    pin.grow(root_limit);
    assert_eq!(oracle.shared_memory_reserved(), root_limit);
    let failure = sort_over_pool(&pools[0])
        .await
        .expect_err("a sort with neither memory nor scratch cannot succeed");
    assert!(
        matches!(failure.find_root(), DataFusionError::ResourcesExhausted(_)),
        "exhaustion must surface as the typed DataFusion resource error, got {failure:?}"
    );
    assert_eq!(pin.free(), root_limit);
    assert_eq!(
        oracle.shared_memory_reserved(),
        0,
        "every released byte returns to the shared root"
    );
    assert_eq!(
        oracle
            .snapshot()
            .expect("post-growth snapshot")
            .oracle_query_memory_used_bytes,
        0,
        "release restores the query baseline"
    );
    assert!(oracle.health().reason().is_none());

    // DataFusion's infallible path cannot refuse, so the ceiling is the only
    // thing that stops one query governing an idle pod's whole root. Grow
    // past this query's grant while the root is empty and the excess must
    // land in explicit headroom, not in governed capacity a sibling query
    // could otherwise have used.
    let ceiling = interactive.execution().granted_memory_bytes();
    let overshoot = ceiling / 2;
    assert!(
        ceiling + overshoot < root_limit,
        "the pod root must still have free bytes for this to prove the ceiling bound"
    );
    let past_ceiling = MemoryConsumer::new("past-ceiling").register(&pools[0]);
    past_ceiling.grow(ceiling + overshoot);
    let past_grant = oracle.snapshot().expect("infallible growth snapshot");
    assert_eq!(
        past_grant.oracle_query_memory_used_bytes, ceiling,
        "governed bytes stop at the query's immutable grant"
    );
    assert_eq!(
        past_grant.infallible_headroom_bytes, overshoot,
        "every byte above the grant is retained as explicit process headroom"
    );
    assert_eq!(oracle.shared_memory_reserved(), ceiling + overshoot);
    assert_eq!(past_ceiling.free(), ceiling + overshoot);

    let released = oracle.snapshot().expect("post-release snapshot");
    assert_eq!(released.oracle_query_memory_used_bytes, 0);
    assert_eq!(released.infallible_headroom_bytes, 0);
    assert_eq!(oracle.shared_memory_reserved(), 0);
    assert!(oracle.health().reason().is_none());

    drop((interactive, analytical, worker));
    assert_eq!(
        oracle.snapshot().expect("released snapshot"),
        baseline,
        "release restores the process baseline exactly"
    );
    drop(
        oracle
            .try_acquire_query(interactive_query(8))
            .expect("the next query is admitted on the same healthy owner"),
    );
}

/// Grows every supplied query pool concurrently and reports what stuck.
///
/// Each pool registers one consumer, alternating spillable and
/// non-spillable, and attempts three `step` growths once every thread is
/// contending. Returns the aggregate bytes the shared root actually
/// admitted, after every consumer has released again.
///
/// # Panics
///
/// Panics when a refused reservation retains bytes, when release does not
/// return exactly what was granted, or when a grower thread panics.
fn contend_for_shared_root(pools: &[Arc<dyn MemoryPool>], step: usize) -> usize {
    // Both barriers are load-bearing: the first makes the three growers
    // contend, the second holds every accepted byte until all of them have
    // finished, so the sum below really is the aggregate peak.
    let barrier = Arc::new(std::sync::Barrier::new(pools.len()));
    std::thread::scope(|scope| {
        let handles: Vec<_> = pools
            .iter()
            .enumerate()
            .map(|(index, pool)| {
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    let reservation = MemoryConsumer::new(format!("shared-root-{index}"))
                        .with_can_spill(index % 2 == 0)
                        .register(pool);
                    barrier.wait();
                    let mut granted = 0;
                    for _ in 0..3 {
                        if reservation.try_grow(step).is_ok() {
                            granted += step;
                        }
                        assert_eq!(
                            reservation.size(),
                            granted,
                            "a refused reservation must retain no bytes"
                        );
                    }
                    barrier.wait();
                    assert_eq!(reservation.free(), granted);
                    assert_eq!(reservation.size(), 0);
                    granted
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("one grower thread"))
            .sum()
    })
}

/// Runs one real spilling `SortExec` against the supplied query pool.
///
/// The runtime is deliberately scratch-free: with the disk manager disabled
/// the sort cannot convert a memory refusal into a spill, so the pool's own
/// refusal is what the caller observes.
///
/// # Errors
///
/// Returns the `DataFusion` error the sort fails with, which is the typed
/// resource exhaustion when neither memory nor scratch is available.
///
/// # Panics
///
/// Panics when the fixture batch, ordering, or runtime cannot be built.
async fn sort_over_pool(pool: &Arc<dyn MemoryPool>) -> Result<(), DataFusionError> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from_iter_values((0..8_192_i64).rev()))],
    )
    .expect("the fixture batch matches its own schema");
    let source = datafusion::datasource::memory::MemorySourceConfig::try_new_exec(
        &[vec![batch]],
        schema,
        None,
    )
    .expect("a single-partition memory source accepts one matching batch");
    let ordering = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("value", 0)),
        arrow::compute::SortOptions::default(),
    )])
    .expect("a one-column ordering is non-empty");
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(pool))
        .with_disk_manager_builder(
            DiskManagerBuilder::default().with_mode(DiskManagerMode::Disabled),
        )
        .build_arc()
        .expect("a bounded scratch-free runtime is constructible");
    let context = SessionContext::new_with_config_rt(SessionConfig::new(), runtime).task_ctx();
    datafusion::physical_plan::collect(Arc::new(SortExec::new(ordering, source)), context)
        .await
        .map(|_| ())
}

/// Builds one exact interactive query quantum for root-ledger tests.
fn interactive_query(target_partitions: usize) -> OracleResourceRequest {
    OracleResourceRequest::for_class(QueryClass::Interactive, target_partitions)
}

/// Builds one exact analytical query quantum for root-ledger tests.
fn analytical_query(target_partitions: usize) -> OracleResourceRequest {
    OracleResourceRequest::for_class(QueryClass::Analytical, target_partitions)
}

/// Asserts how the one shared cap resolves from an 8-GiB observation.
///
/// The default leaves 1-GiB server headroom and a 7-GiB cap; a raised
/// minimum or a lower operator cap narrows it; impossible settings refuse
/// boot with [`BifrostResourceError::InvalidPlan`].
///
/// # Panics
///
/// Panics when any combination resolves differently.
fn assert_shared_cap_plan_resolution(all: [BifrostRole; 3]) {
    let gib = 1024 * MIB;
    let mut eight = snapshot(0);
    eight.memory_limit_bytes = 8 * gib;
    let plan = |server: Option<usize>, cap: Option<usize>| {
        let mut policy = policy(&all);
        policy.server_memory_min_bytes = server;
        policy.bifrost_memory_limit_bytes = cap;
        BifrostRuntimeResources::from_snapshot(eight, policy).map(|runtime| runtime.plan())
    };
    let default = plan(None, None).expect("default 8-GiB plan");
    assert_eq!(default.server_memory_min_bytes, gib);
    assert_eq!(default.managed_memory_bytes, 7 * gib);
    assert_eq!(
        plan(Some(2 * gib), None)
            .expect("raised minimum")
            .managed_memory_bytes,
        6 * gib
    );
    assert_eq!(
        plan(None, Some(4 * gib))
            .expect("lower cap")
            .managed_memory_bytes,
        4 * gib
    );
    for (server, cap) in [
        (Some(gib - 1), None),
        (Some(8 * gib), None),
        (None, Some(0)),
        (None, Some(7 * gib + 1)),
    ] {
        assert!(
            matches!(
                plan(server, cap),
                Err(BifrostResourceError::InvalidPlan { .. })
            ),
            "server {server:?} cap {cap:?} must refuse boot"
        );
    }
}

/// One process governor holds one shared cap that every role and transport
/// competes for, with no idle-role partition and no precharge.
///
/// An 8-GiB observation yields 1-GiB server headroom and a 7-GiB cap; a
/// raised minimum or a lower operator cap narrows it; impossible settings
/// refuse. Scribe, Oracle, Forge, and transport then charge concurrently
/// until the cap refuses one more byte, the refusal retains nothing, and
/// release re-admits the same charge.
///
/// # Panics
///
/// Panics when a plan resolves differently, a charge is refused below the
/// cap, a refusal retains bytes, or release does not restore the baseline.
#[test]
fn shared_cap_defaults_overrides_and_concurrent_charges() {
    let all = [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge];
    assert_shared_cap_plan_resolution(all);
    let roles = BifrostRuntimeResources::composed_for_test(64 * MIB, 512 * MIB as u64, all);
    let idle = roles.snapshot().expect("idle snapshot");
    assert_eq!(
        idle.governed_memory_used_bytes, 0,
        "idle roles hold nothing"
    );
    let scribe = roles.scribe().expect("Scribe capability");
    let oracle = roles.oracle().expect("Oracle capability");
    let forge = roles.forge().expect("Forge capability");
    let transport = roles.transport_admission();
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("Oracle admission charges no memory");
    let quarter = 16 * MIB;
    let (scribe_owner, oracle_bytes, forge_bytes, transport_lease) = std::thread::scope(|scope| {
        let scribe_owner = scope.spawn(|| {
            scribe
                .try_acquire_memory(ScribeMemoryRequest {
                    bytes: quarter,
                    category: ScribeMemoryCategory::Raw,
                    shard: Some(0),
                })
                .expect("Scribe charge")
        });
        let oracle_pool = Arc::clone(query.execution().memory_pool());
        let oracle_bytes = scope.spawn(move || {
            let consumer = MemoryConsumer::new("shared-cap-oracle").register(&oracle_pool);
            consumer.try_grow(quarter).expect("Oracle charge");
            consumer
        });
        let forge_pool = forge.rewrite_memory_pool();
        let forge_bytes = scope.spawn(move || {
            let consumer = MemoryConsumer::new("shared-cap-forge").register(&forge_pool);
            consumer.try_grow(quarter).expect("Forge charge");
            consumer
        });
        let transport_lease =
            scope.spawn(|| transport.try_acquire(quarter).expect("transport charge"));
        (
            scribe_owner.join().expect("Scribe thread"),
            oracle_bytes.join().expect("Oracle thread"),
            forge_bytes.join().expect("Forge thread"),
            transport_lease.join().expect("transport thread"),
        )
    });
    let full = roles.snapshot().expect("full snapshot");
    assert_eq!(full.governed_memory_used_bytes, 64 * MIB);
    for held in [
        full.scribe_memory_used_bytes,
        full.oracle_memory_used_bytes,
        full.forge_memory_used_bytes,
        full.transport_memory_used_bytes,
    ] {
        assert_eq!(held, quarter, "role attribution is diagnostic only");
    }
    assert!(
        transport.try_acquire(1).is_err(),
        "the cap refuses one more byte"
    );
    assert!(
        MemoryConsumer::new("refused")
            .register(&forge.rewrite_memory_pool())
            .try_grow(1)
            .is_err()
    );
    assert_eq!(
        roles.snapshot().expect("refused snapshot"),
        full,
        "a refused charge retains nothing"
    );
    drop((scribe_owner, oracle_bytes, forge_bytes));
    assert_eq!(
        roles
            .snapshot()
            .expect("partial release")
            .governed_memory_used_bytes,
        quarter
    );
    let readmitted = scribe
        .try_acquire_memory(ScribeMemoryRequest {
            bytes: 3 * quarter,
            category: ScribeMemoryCategory::Raw,
            shard: Some(0),
        })
        .expect("released bytes are re-admitted to any holder");
    drop((readmitted, transport_lease, query));
    assert_eq!(roles.snapshot().expect("released snapshot"), idle);
    assert!(roles.health().reason().is_none());
}

/// Injected runtime construction uses one policy stage and one root owner.
#[test]
fn runtime_resources_live_and_injected_paths_share_one_policy_stage() {
    let policy = policy(&[BifrostRole::Scribe, BifrostRole::Oracle]);
    let runtime = BifrostRuntimeResources::from_snapshot(snapshot(1024 * MIB), policy)
        .expect("complete injected observation must construct");
    let roles = runtime
        .compose_roles()
        .expect("composition must be issued from an unpoisoned root");
    assert!(runtime.shares_root_with(&roles));
    assert_eq!(runtime.plan(), roles.plan());
    assert_eq!(
        roles.plan().managed_memory_bytes,
        1024 * MIB,
        "the role capability projects the sole root plan"
    );
    assert!(roles.oracle().is_some());
    assert_eq!(runtime.sources().memory, ResourceSource::Injected);
}

/// Invalid complete observations fail before any role handle is returned.
#[test]
fn runtime_resources_reject_invalid_snapshot_before_role_activation() {
    let memory_error =
        BifrostRuntimeResources::from_snapshot(snapshot(0), policy(&[BifrostRole::Oracle]));
    assert!(matches!(
        memory_error,
        Err(BifrostResourceError::InvalidPlan { .. })
    ));

    let mut no_scratch = snapshot(768 * MIB);
    no_scratch.scratch_available_bytes = MIN_SCRATCH_FREE_BYTES;
    let scratch_error =
        BifrostRuntimeResources::from_snapshot(no_scratch, policy(&[BifrostRole::Oracle]));
    assert!(matches!(
        scratch_error,
        Err(BifrostResourceError::InvalidPlan { .. })
    ));
}

/// Scribe in mixed topology admits a generation and its sorted candidate up
/// to the whole shared cap, because idle Oracle and Forge roles hold nothing.
///
/// This models the production handoff: the immutable generation remains
/// charged while the writer charges its materialized sorted candidate.
/// Together they consume, but never exceed, the shared cap, and dropping
/// both owners returns root attribution to baseline.
///
/// # Panics
///
/// Panics if exact-floor composition, ingress admission, category transfer,
/// candidate charging, attribution inspection, or release reconciliation
/// violates the Scribe ownership contract.
#[test]
fn scribe_shared_cap_admits_generation_and_transfer() {
    let roles = BifrostRuntimeResources::composed_for_test(
        832 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge],
    );
    let scribe = roles.scribe().expect("Scribe capability");
    let cap = scribe.governor.plan().managed_memory_bytes;
    assert_eq!(cap, 832 * MIB);
    assert_eq!(scribe.ingress_limit_bytes(), cap);

    // One materialized sorted candidate the writer holds while encoding.
    let producer_delta = 72 * MIB;
    let generation_bytes = cap - producer_delta;
    let mut generation = scribe
        .try_reserve_ingress(ScribeMemoryCategory::Active, generation_bytes)
        .expect("representative generation must fit the shared cap");
    generation
        .transfer_category(ScribeMemoryCategory::Immutable)
        .expect("generation ownership must transfer to immutable");
    let producer = scribe
        .try_reserve_maintenance(ScribeMemoryCategory::Persistence, producer_delta)
        .expect("sorted candidate must complete the shared cap");
    // Deriving the generation makes the sum equal the cap by construction,
    // so assert the consequence that is not tautological: the cap is
    // genuinely full and one further byte is refused.
    assert!(
        matches!(
            scribe.try_reserve_ingress(ScribeMemoryCategory::Active, 1),
            Err(crate::contracts::ScribeError::IngestBusy { .. })
        ),
        "generation plus sorted candidate must exactly exhaust the shared cap"
    );

    let occupied = scribe.snapshot().expect("occupied Scribe snapshot");
    assert_eq!(
        occupied.scribe_memory_used_bytes,
        generation_bytes + producer_delta
    );
    assert_eq!(occupied.governed_memory_used_bytes, cap);
    let attribution = scribe
        .governor
        .attribution_snapshot()
        .expect("producer handoff attribution");
    assert_eq!(
        attribution.category_bytes[ScribeMemoryCategory::Immutable as usize],
        generation_bytes
    );
    assert_eq!(
        attribution.category_bytes[ScribeMemoryCategory::Persistence as usize],
        producer_delta
    );

    drop(producer);
    drop(generation);
    assert_eq!(
        scribe
            .snapshot()
            .expect("released Scribe snapshot")
            .scribe_memory_used_bytes,
        0
    );
}

/// Mixed-topology ingress resize is bounded by the shared cap alone.
///
/// # Panics
///
/// Panics if a cap-sized resize is refused, a byte beyond the cap is
/// admitted, or releasing the resized owner fails to restore baseline.
#[test]
fn scribe_ingress_resize_is_bounded_by_shared_cap() {
    let roles = BifrostRuntimeResources::composed_for_test(
        832 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge],
    );
    let scribe = roles.scribe().expect("Scribe capability");
    let mut ingress = scribe
        .try_reserve_ingress(ScribeMemoryCategory::Raw, 1)
        .expect("initial ingress owner");

    ingress
        .resize_ingress(832 * MIB)
        .expect("cap-sized resize must remain admissible");
    assert!(ingress.resize_ingress(832 * MIB + 1).is_err());
    assert_eq!(ingress.bytes(), 832 * MIB);

    drop(ingress);
    assert_eq!(
        scribe
            .snapshot()
            .expect("released ingress snapshot")
            .scribe_memory_used_bytes,
        0
    );
}

/// Concurrent ingress requests enforce their shared sublimit in one root transition.
///
/// # Panics
///
/// Panics when the production-equivalent composition, thread coordination,
/// root admission, or authoritative snapshot violates the ingress ceiling.
#[test]
fn scribe_ingress_sublimit_is_atomic_under_concurrency() {
    let roles = BifrostRuntimeResources::from_snapshot(
        snapshot(1024 * MIB),
        policy(&[BifrostRole::Scribe]),
    )
    .expect("Scribe runtime resources")
    .compose_roles()
    .expect("Scribe role composition");
    let scribe = roles.scribe().expect("Scribe capability");
    let ingress_limit = scribe.ingress_limit_bytes();
    let request_bytes = ingress_limit / 2 + 1;
    let start = Arc::new(std::sync::Barrier::new(3));
    let finish = Arc::new(std::sync::Barrier::new(3));
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut joins = Vec::new();
    for _ in 0..2 {
        let scribe = scribe.clone();
        let start = Arc::clone(&start);
        let finish = Arc::clone(&finish);
        let sender = sender.clone();
        joins.push(std::thread::spawn(move || {
            start.wait();
            let owner = scribe.try_reserve_ingress(ScribeMemoryCategory::Raw, request_bytes);
            sender.send(owner.is_ok()).expect("ingress race result");
            finish.wait();
            drop(owner);
        }));
    }
    start.wait();
    let admitted = [
        receiver.recv().expect("first ingress result"),
        receiver.recv().expect("second ingress result"),
    ];
    assert_eq!(admitted.into_iter().filter(|value| *value).count(), 1);
    assert!(
        scribe
            .snapshot()
            .expect("authoritative ingress snapshot")
            .scribe_memory_used_bytes
            <= ingress_limit
    );
    finish.wait();
    for join in joins {
        join.join().expect("ingress race thread");
    }
    assert_eq!(
        scribe
            .snapshot()
            .expect("released ingress snapshot")
            .scribe_memory_used_bytes,
        0
    );
}

/// Concurrent Oracle owners atomically admit the last slot unit without rollback drift.
///
/// # Panics
///
/// Panics when thread coordination or the saturated fixture fails.
#[test]
fn resource_plan_concurrent_oracle_acquisition_is_atomic() {
    let roles = BifrostRuntimeResources::composed_for_test(
        576 * MIB,
        512 * MIB as u64,
        [BifrostRole::Oracle, BifrostRole::Forge],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let filled = saturate_oracle_slots(&oracle, 1);
    let charged_before = oracle
        .snapshot()
        .expect("saturated to one spare slot")
        .oracle_active_queries;
    let start = Arc::new(std::sync::Barrier::new(3));
    let finish = Arc::new(std::sync::Barrier::new(3));
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut joins = Vec::new();
    for _ in 0..2 {
        let oracle = oracle.clone();
        let start = Arc::clone(&start);
        let finish = Arc::clone(&finish);
        let sender = sender.clone();
        joins.push(std::thread::spawn(move || {
            start.wait();
            let owner = oracle.try_acquire_query(interactive_query(8));
            sender.send(owner.is_ok()).expect("race result");
            finish.wait();
            drop(owner);
        }));
    }
    start.wait();
    let admitted = [
        receiver.recv().expect("first result"),
        receiver.recv().expect("second result"),
    ];
    assert_eq!(admitted.into_iter().filter(|value| *value).count(), 1);
    assert_eq!(
        oracle.snapshot().expect("held owner").oracle_active_queries,
        charged_before + 1,
        "exactly one racer charged the last remaining slot unit"
    );
    finish.wait();
    for join in joins {
        join.join().expect("Oracle race thread");
    }
    drop(filled);
    assert_eq!(
        oracle
            .snapshot()
            .expect("released owners")
            .oracle_memory_used_bytes,
        0
    );
}

/// Registration clears only process-owned claim directories, and a dropped
/// claim leaves its directory for the next registration.
///
/// # Panics
///
/// Panics when deterministic namespace setup or cleanup fails.
#[test]
fn scribe_output_scratch_namespace_is_exactly_scoped() {
    let temp = tempfile::tempdir().expect("temporary volume root");
    let wal = temp.path().join("wal");
    let stage_root = wal.join("scribe-stage");
    let scribe = wal.join("scribe-output-scratch");
    for path in [&wal, &stage_root, &scribe] {
        fs::create_dir_all(path).expect("registered volume root");
    }
    let retained_wal = wal.join("retained.wal");
    let peer = scribe.join("peer-owned");
    let stale = scribe.join("scribe-claim-old-claim-0");
    fs::write(&retained_wal, [1_u8]).expect("retained WAL");
    fs::create_dir(&peer).expect("peer directory");
    fs::create_dir(&stale).expect("stale runtime directory");

    let output = ScratchVolume::register(scribe.clone())
        .expect("registration reconciles process-owned scratch");
    assert!(!stale.exists());
    assert!(peer.exists());
    assert!(retained_wal.exists());

    let scratch = output
        .create_scribe_claim("stream_1", "claim_9")
        .expect("claim scratch");
    let owned = scratch.path().to_owned();
    assert_eq!(owned.parent(), Some(scribe.as_path()));
    assert!(
        owned
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("scribe-claim-stream_1-claim_9-"))
    );
    drop(scratch);
    assert!(owned.exists(), "a dropped claim leaves its directory");
    ScratchVolume::register(scribe).expect("restart reconciles the dropped claim");
    assert!(!owned.exists());
    assert!(peer.exists());
    assert!(retained_wal.exists());
}

/// Scratch cleanup attempts immediately and then after every configured delay.
///
/// # Panics
///
/// Panics when first-attempt success retries, or when any transient failure
/// count does not consume exactly that many retries before succeeding.
#[test]
fn scratch_cleanup_retry_attempts_have_exact_semantics() {
    let immediate_attempts = std::cell::Cell::new(0);
    retry_scratch_cleanup(|| {
        immediate_attempts.set(immediate_attempts.get() + 1);
        Ok(())
    })
    .expect("first cleanup attempt succeeds");
    assert_eq!(immediate_attempts.get(), 1);

    for transient_failures in 1..=SCRATCH_CLEANUP_BACKOFFS.len() {
        let attempts = std::cell::Cell::new(0);
        retry_scratch_cleanup(|| {
            attempts.set(attempts.get() + 1);
            if attempts.get() <= transient_failures {
                Err(std::io::Error::other("transient cleanup failure"))
            } else {
                Ok(())
            }
        })
        .expect("cleanup succeeds after the configured transient failure");
        assert_eq!(attempts.get(), transient_failures + 1);
    }
}

/// Closed resource telemetry covers plans, grants, refusals, and releases.
///
/// # Panics
///
/// Panics when the deterministic owner lifecycle or metric assertions fail.
#[test]
fn resource_plan_metrics_cover_closed_memory_lifecycle() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let roles = BifrostRuntimeResources::composed_for_test(
            576 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle, BifrostRole::Forge],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        // Followers hold slot units rather than root memory, so retained
        // metadata is the owner whose grant and refusal the memory metrics
        // report.
        let filled = oracle
            .metadata()
            .try_reserve_metadata(MIB)
            .expect("the Oracle budget admits one retained MiB");
        assert!(
            oracle
                .metadata()
                .try_reserve_metadata(usize::MAX / 2)
                .is_err(),
            "a reservation beyond the shared cap refuses and records the refusal"
        );
        drop(filled);
    });
    let snapshot = recorder.snapshot();
    let metric_exists = |fragment: &str| {
        snapshot
            .counters
            .keys()
            .chain(snapshot.gauges.keys())
            .any(|name| name.contains(fragment))
    };
    for fragment in [
        "bifrost_resource_planned_bytes",
        "role=\"oracle\"",
        "result=\"acquired\"",
        "result=\"refused\"",
        "result=\"released\"",
        "bifrost_resource_current_bytes",
    ] {
        assert!(
            metric_exists(fragment),
            "missing metric fragment {fragment}"
        );
    }
}

/// Slot and scratch ownership is one atomic Oracle grant and exact release.
#[test]
fn resource_grant_is_atomic_across_memory_and_scratch() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let first = oracle
        .try_acquire_query(interactive_query(8))
        .expect("first query owns one exact grant");
    // Scratch, not memory, is the dimension that saturates this fixture:
    // admission debits no resident memory at all, so each query takes slot
    // units plus a full grant cap of consumable disk.
    let mut held = Vec::new();
    while let Ok(query) = oracle.try_acquire_query(interactive_query(8)) {
        held.push(query);
    }
    assert!(
        oracle.try_acquire_query(interactive_query(8)).is_err(),
        "a saturated dimension refuses further exact grants"
    );
    let occupied = oracle.snapshot().expect("snapshot");
    assert!(occupied.oracle_query_active);
    drop(held);
    drop(first);
    assert_eq!(
        oracle.snapshot().expect("released snapshot"),
        ResourceSnapshot {
            plan: roles.plan(),
            governed_memory_used_bytes: 0,
            scribe_memory_used_bytes: 0,
            oracle_memory_used_bytes: 0,
            forge_memory_used_bytes: 0,
            transport_memory_used_bytes: 0,
            oracle_active_queries: 0,
            oracle_interactive_queries: 0,
            oracle_analytical_queries: 0,
            oracle_query_memory_used_bytes: 0,
            infallible_headroom_bytes: 0,
            oracle_query_active: false,
        }
    );
}

/// A scan earns one partition per started chunk, at least one, at most the
/// cap, by the chunk the policy configured.
///
/// # Panics
///
/// Panics when a partition count differs, or the policy's chunk does not
/// reach the plan or a zero chunk is accepted.
#[test]
fn scan_partitions_follow_scanned_bytes() {
    let chunk = ORACLE_PARTITION_SCAN_BYTES;
    let sizing = |chunk| {
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.oracle_partition_scan_bytes = chunk;
        BifrostRuntimeResources::from_snapshot(snapshot(1280 * MIB), policy)
            .map(|resources| resources.plan().oracle_partitioning())
    };
    let default = sizing(None).expect("default chunk plan");
    assert_eq!(default.scan_partitions(0, 32), 1);
    assert_eq!(default.scan_partitions(chunk, 32), 1);
    assert_eq!(default.scan_partitions(chunk + 1, 32), 2);
    assert_eq!(default.scan_partitions(chunk * 1000, 32), 32);
    assert_eq!(default.scan_partitions(u64::MAX, 8), 8);
    assert_eq!(default.scan_partitions(chunk * 4, 0), 1);
    let one_byte = sizing(Some(1)).expect("one-byte chunk plan");
    assert_eq!(one_byte.scan_partitions(8_398, 4), 4);
    assert!(matches!(
        sizing(Some(0)),
        Err(BifrostResourceError::InvalidPlan { .. })
    ));
}

/// Portable sources come from the host observation unless an operator
/// ceiling lowers it.
#[test]
fn resource_detector_resolves_portable_sources_in_order() {
    let mut injected = snapshot(2 * 1024 * MIB);
    injected.memory_limit_bytes = 1024 * MIB + DEFAULT_SERVER_MEMORY_MIN_BYTES;
    injected.memory_source = ResourceSource::Host;
    injected.effective_cpu = 3;
    injected.cpu_source = ResourceSource::Host;
    let runtime = BifrostRuntimeResources::from_snapshot(injected, policy(&[BifrostRole::Oracle]))
        .expect("injected portable sources must produce a plan");
    assert_eq!(runtime.sources().memory, ResourceSource::Host);
    assert_eq!(runtime.sources().cpu, ResourceSource::Host);
    assert_eq!(runtime.sources().scratch, ResourceSource::Filesystem);
}

/// A process memory ceiling lowers the observed host memory and sizes the
/// process ledger, which Bifrost then borrows in full; a ceiling above
/// the observation cannot raise it.
///
/// # Panics
/// Panics when the ceiling raises discovery or the ledger disagrees with
/// the plan.
#[test]
fn process_memory_ceiling_only_lowers_discovery() {
    let observed = snapshot(4 * 1024 * MIB);
    let mut lowered = policy(&[BifrostRole::Oracle]);
    lowered.process_memory_limit_bytes = Some(3 * 1024 * MIB);
    let runtime = BifrostRuntimeResources::from_snapshot(observed, lowered)
        .expect("a lowering ceiling is a valid assignment");
    assert_eq!(runtime.plan().memory_limit_bytes, 3 * 1024 * MIB);
    assert_eq!(runtime.sources().memory, ResourceSource::Override);
    let process = runtime.process();
    assert_eq!(
        process.memory().limit(),
        u64::try_from(3 * 1024 * MIB - DEFAULT_SERVER_MEMORY_MIN_BYTES).unwrap()
    );
    assert_eq!(
        usize::try_from(process.memory().limit()).unwrap(),
        runtime.plan().managed_memory_bytes,
        "an idle server lends Bifrost the whole process ledger"
    );
    assert_eq!(
        process.scratch().limit(),
        runtime.plan().scratch_limit_bytes
    );
    let mut raised = policy(&[BifrostRole::Oracle]);
    raised.process_memory_limit_bytes = Some(64 * 1024 * MIB);
    assert_eq!(
        BifrostRuntimeResources::from_snapshot(observed, raised)
            .expect("a ceiling above discovery leaves discovery")
            .plan()
            .memory_limit_bytes,
        observed.memory_limit_bytes
    );
    let mut zero = policy(&[BifrostRole::Oracle]);
    zero.process_memory_limit_bytes = Some(0);
    assert!(matches!(
        BifrostRuntimeResources::from_snapshot(observed, zero),
        Err(BifrostResourceError::InvalidPlan { .. })
    ));
}

/// Bifrost charges and the server's other capabilities draw on one
/// process ledger: Bifrost alone borrows all of it, a hosted charge then
/// refuses Bifrost growth, and returning either restores the other.
///
/// # Panics
/// Panics when a Bifrost charge escapes the process ledger or a hosted
/// charge is not visible to Bifrost admission.
#[test]
fn bifrost_charges_share_the_process_ledger() {
    let runtime =
        BifrostRuntimeResources::from_snapshot(snapshot(256 * MIB), policy(&[BifrostRole::Oracle]))
            .expect("plan");
    let process = runtime.process();
    let limit = usize::try_from(process.memory().limit()).unwrap();
    let governor = &runtime.governor;
    governor
        .try_charge_transport(limit)
        .expect("an idle process lends Bifrost everything");
    assert_eq!(process.memory().used(), process.memory().limit());
    assert!(process.memory().try_charge(1).is_err());
    governor.release_transport(limit).expect("release");
    assert_eq!(process.memory().used(), 0);
    let hosted = process
        .memory()
        .try_charge(u64::try_from(limit / 2).unwrap())
        .expect("hosted borrows half");
    assert!(matches!(
        governor.try_charge_transport(limit),
        Err(BifrostResourceError::Occupied { .. })
    ));
    governor
        .try_charge_transport(limit - limit / 2)
        .expect("the rest stays borrowable");
    governor
        .release_transport(limit - limit / 2)
        .expect("release");
    drop(hosted);
    governor
        .try_charge_transport(limit)
        .expect("hosted bytes return to Bifrost");
    governor.release_transport(limit).expect("release");
}

/// Whether new `workload` work would start now rather than wait.
fn starts_now(
    workloads: &wyrd_runtime::resources::WorkloadManager,
    workload: wyrd_runtime::resources::Workload,
) -> bool {
    use futures_util::FutureExt as _;
    workloads
        .admit(workload, None, None)
        .now_or_never()
        .is_some()
}

/// Governed Bifrost memory counts once against Bifrost work and keeps it
/// demanding until released, with no live operation: with Bifrost holding
/// 80% of the budget and gateway work 16%, contention gives each half the
/// target, so new Bifrost work pauses while gateway work still starts,
/// and once the bytes return Bifrost no longer demands a share.
///
/// # Panics
/// Panics when governed bytes are charged twice, counted against no
/// workload, outlive their release, or above-target Bifrost work starts.
#[test]
fn governed_bifrost_memory_is_bifrost_demand_until_released() {
    use wyrd_runtime::resources::{PressureState, Workload};
    let runtime =
        BifrostRuntimeResources::from_snapshot(snapshot(256 * MIB), policy(&[BifrostRole::Oracle]))
            .expect("plan");
    let process = runtime.process();
    let workloads = process.workloads().clone();
    let limit = process.memory().limit();
    let bifrost = usize::try_from(limit / 10 * 8).unwrap();
    runtime
        .governor
        .try_charge_transport(bifrost)
        .expect("Bifrost charges");
    assert_eq!(process.memory().used(), bifrost as u64, "one root debit");
    assert_eq!(workloads.workload_bytes(Workload::Bifrost), bifrost as u64);
    let gateway = workloads.begin(Workload::Gateway, None, None);
    let mut held = process
        .memory()
        .try_charge(limit / 100 * 16)
        .expect("gateway charges");
    held.attribute(&gateway);

    assert_eq!(workloads.sample(0).state, PressureState::Contended);
    let share = (limit - limit / 20) / 2;
    assert_eq!(workloads.target(Workload::Bifrost), Some(share));
    assert_eq!(workloads.target(Workload::Gateway), Some(share));
    assert!(!starts_now(&workloads, Workload::Bifrost), "above target");
    assert!(starts_now(&workloads, Workload::Gateway), "below target");

    runtime
        .governor
        .release_transport(bifrost)
        .expect("release");
    assert_eq!(workloads.workload_bytes(Workload::Bifrost), 0);
    drop(held);
    let mut held = process
        .memory()
        .try_charge(limit / 100 * 96)
        .expect("gateway charges");
    held.attribute(&gateway);
    assert_eq!(workloads.sample(0).state, PressureState::Contended);
    assert_eq!(
        workloads.target(Workload::Bifrost),
        None,
        "released Bifrost no longer demands"
    );
    assert_eq!(
        workloads.target(Workload::Gateway),
        Some(limit - limit / 20)
    );
}

/// An operator-lowered Bifrost cap bounds Bifrost's soft target, and the
/// share it cannot spend goes to the other demanding workloads.
///
/// # Panics
/// Panics when the lowered cap is not Bifrost's target or its unspendable
/// share is not redistributed.
#[test]
fn a_lowered_bifrost_cap_redistributes_its_share() {
    use wyrd_runtime::resources::{PressureState, Workload};
    let mut policy = policy(&[BifrostRole::Oracle]);
    policy.bifrost_memory_limit_bytes = Some(32 * MIB);
    let runtime =
        BifrostRuntimeResources::from_snapshot(snapshot(256 * MIB), policy).expect("plan");
    let process = runtime.process();
    let workloads = process.workloads().clone();
    let limit = process.memory().limit();
    runtime
        .governor
        .try_charge_transport(32 * MIB)
        .expect("Bifrost charges its cap");
    let gateway = workloads.begin(Workload::Gateway, None, None);
    let mut held = process
        .memory()
        .try_charge(limit - 32 * MIB as u64)
        .expect("gateway charges the rest");
    held.attribute(&gateway);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    let total = limit - limit / 20;
    assert_eq!(workloads.target(Workload::Bifrost), Some(32 * MIB as u64));
    assert_eq!(
        workloads.target(Workload::Gateway),
        Some(total - 32 * MIB as u64)
    );
    runtime
        .governor
        .release_transport(32 * MIB)
        .expect("release");
}

/// Absolute overrides can tighten but never inflate detected resources.
#[test]
fn resource_detector_uses_tightest_host_and_override_bound() {
    let mut policy = policy(&[BifrostRole::Oracle]);
    policy.bifrost_memory_limit_bytes = Some(768 * MIB);
    policy.effective_cpu = Some(2);
    let runtime = BifrostRuntimeResources::from_snapshot(snapshot(1024 * MIB), policy)
        .expect("reducing overrides must be accepted");
    assert_eq!(
        runtime.plan().memory_limit_bytes,
        1024 * MIB + DEFAULT_SERVER_MEMORY_MIN_BYTES,
        "the process limit stays the observation"
    );
    assert_eq!(runtime.plan().managed_memory_bytes, 768 * MIB);
    assert_eq!(runtime.plan().effective_cpu, 2);
    assert_eq!(runtime.sources().cpu, ResourceSource::Override);
}

/// Overrides cap one global plan and never create per-role silos.
#[test]
fn resource_detector_applies_absolute_overrides_without_role_silos() {
    let mut policy = policy(&[BifrostRole::Scribe, BifrostRole::Oracle]);
    policy.bifrost_memory_limit_bytes = Some(512 * MIB);
    policy.scratch_limit_bytes = Some(512 * MIB as u64);
    let runtime = BifrostRuntimeResources::from_snapshot(snapshot(1024 * MIB), policy)
        .expect("combined minimum must fit");
    assert_eq!(runtime.plan().managed_memory_bytes, 512 * MIB);
    assert_eq!(runtime.plan().scratch_limit_bytes, 512 * MIB as u64);
    assert_eq!(runtime.sources().scratch, ResourceSource::Override);
}

/// Minimum process and filesystem reserves fail closed before activation.
#[test]
fn resource_plan_enforces_minimum_viable_process_and_disk_floors() {
    assert!(
        BifrostRuntimeResources::from_snapshot(snapshot(0), policy(&[BifrostRole::Oracle]),)
            .is_err()
    );
    let mut insufficient_disk = snapshot(768 * MIB);
    insufficient_disk.scratch_available_bytes = MIN_SCRATCH_FREE_BYTES;
    assert!(
        BifrostRuntimeResources::from_snapshot(insufficient_disk, policy(&[BifrostRole::Oracle]),)
            .is_err()
    );
}

/// One exact Oracle grant owns one finite greedy pool and releases exactly.
#[test]
fn oracle_runtime_pool_is_issued_by_query_lease() {
    let roles = BifrostRuntimeResources::from_snapshot(
        snapshot(1024 * MIB),
        policy(&[BifrostRole::Scribe, BifrostRole::Oracle]),
    )
    .expect("combined plan")
    .compose_roles()
    .expect("combined role composition");
    let oracle = roles.oracle().expect("Oracle capability");
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("complete query grant");
    assert_eq!(
        oracle
            .snapshot()
            .expect("admitted snapshot")
            .oracle_query_memory_used_bytes,
        0,
        "admission grants a ceiling and charges no memory of its own"
    );
    let pool = Arc::clone(query.execution().memory_pool());
    let reservation = MemoryConsumer::new("oracle-test").register(&pool);
    reservation
        .try_grow(query.execution().granted_memory_bytes())
        .expect("the view is sized by the grant this query was admitted with");
    assert!(reservation.try_grow(1).is_err());
    reservation.shrink(query.execution().granted_memory_bytes());
    assert_eq!(pool.reserved(), 0);
    drop(query);
    assert!(!roles.snapshot().expect("snapshot").oracle_query_active);
}

/// Only a slot or scratch return advances the epoch Oracle admission waits on.
///
/// A queued query can be refused only for slots or scratch, so resident
/// query-memory churn must leave the epoch alone: every advance wakes the
/// whole admission queue to re-run a grant pass that cannot succeed.
#[tokio::test]
async fn oracle_capacity_epoch_ignores_query_memory_and_advances_on_release() {
    let roles = BifrostRuntimeResources::from_snapshot(
        snapshot(1024 * MIB),
        policy(&[BifrostRole::Scribe, BifrostRole::Oracle]),
    )
    .expect("combined plan")
    .compose_roles()
    .expect("combined role composition");
    let oracle = roles.oracle().expect("Oracle capability");
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("complete query grant");
    let observed = oracle.capacity_epoch();
    let reservation =
        MemoryConsumer::new("oracle-epoch").register(&Arc::clone(query.execution().memory_pool()));
    reservation.try_grow(MIB).expect("query memory growth");
    reservation.shrink(MIB);
    assert_eq!(
        oracle.capacity_epoch(),
        observed,
        "query-memory churn is not an admission capacity change"
    );
    drop(reservation);
    drop(query);
    let advanced = oracle
        .wait_for_capacity_change(observed)
        .await
        .expect("a query release advances the epoch");
    assert!(advanced > observed);
}

/// Live detection reaches the same checked constructor as an injection.
///
/// `detect` may legitimately fail on a constrained CI host. Scratch free
/// space is sampled independently and may change between observations, so
/// this compares every deterministic plan field while validating both
/// scratch results through the shared checked constructor.
#[test]
fn live_detection_delegates_to_checked_snapshot_construction() {
    let root = tempfile::tempdir().expect("scratch root");
    let mut policy = policy(&[BifrostRole::Oracle]);
    policy.scratch_root = Some(root.path().to_owned());
    policy.bifrost_memory_limit_bytes = Some(512 * MIB);
    match BifrostRuntimeResources::detect(policy.clone()) {
        Ok(runtime) => {
            assert_eq!(runtime.plan().managed_memory_bytes, 512 * MIB);
            assert_eq!(runtime.sources().scratch, ResourceSource::Filesystem);
            let detected =
                detect_snapshot(root.path(), None).expect("detection succeeded once already");
            let replayed = BifrostRuntimeResources::from_snapshot(detected, policy)
                .expect("the injected path accepts the detected observation");
            let live_plan = runtime.plan();
            let replayed_plan = replayed.plan();
            assert_eq!(
                (
                    replayed_plan.memory_limit_bytes,
                    replayed_plan.effective_cpu,
                    replayed_plan.server_memory_min_bytes,
                    replayed_plan.managed_memory_bytes,
                ),
                (
                    live_plan.memory_limit_bytes,
                    live_plan.effective_cpu,
                    live_plan.server_memory_min_bytes,
                    live_plan.managed_memory_bytes,
                ),
                "detection must resolve deterministic fields through one constructor"
            );
            assert!(live_plan.scratch_limit_bytes > 0);
            assert!(replayed_plan.scratch_limit_bytes > 0);
        }
        Err(error) => assert!(
            matches!(
                error,
                BifrostResourceError::Unavailable { .. } | BifrostResourceError::InvalidPlan { .. }
            ),
            "detection may only fail through the shared checked stage: {error}"
        ),
    }
}

/// A query's spill directory ends with its envelope, not its runtime.
///
/// An upstream task context can hold the query runtime after the query has
/// ended; the directory must still go when the envelope drops, so a
/// trailing holder can never leave disk behind its released query.
///
/// # Panics
///
/// Panics when the query's first spill creates no spill directory, or when
/// one survives the envelope while a foreign runtime holder is still alive.
#[test]
fn query_spill_directory_ends_with_its_envelope_not_its_runtime() {
    let root = tempfile::tempdir().expect("scratch root");
    let mut policy = policy(&[BifrostRole::Oracle]);
    policy.scratch_root = Some(root.path().to_owned());
    let runtime = BifrostRuntimeResources::from_snapshot(snapshot(2 * 1024 * MIB), policy)
        .expect("an Oracle plan with a scratch root");
    let roles = runtime.compose_roles().expect("composition");
    let oracle = roles.oracle().expect("Oracle capability");
    let query = oracle
        .try_acquire_query(analytical_query(8))
        .expect("an idle Oracle admits one analytical query");
    let holder = Arc::clone(query.execution().runtime());
    let spill = holder
        .disk_manager
        .create_tmp_file("oracle-query-spill")
        .expect("the first spill creates the spill directory");
    let directories = query.execution().spill_directories();
    assert!(
        !directories.is_empty() && directories.iter().all(|path| path.exists()),
        "a spilling query owns a live spill directory: {directories:?}"
    );

    drop(query);
    assert!(
        directories.iter().all(|path| !path.exists()),
        "the envelope removed its spill directory while a holder kept the runtime"
    );
    drop(spill);
    drop(holder);
}

/// Caches and spill charge the process ledgers only for what they retain:
/// empty caches withhold nothing, a cached range charges its bytes, a
/// reference outliving its cache keeps them charged, and a query's spill
/// charges the process scratch ledger until its file is gone.
///
/// # Panics
/// Panics when an idle cache holds a standing charge, a retained range is
/// uncharged, bytes return while referenced, or spill bypasses scratch.
#[test]
fn cache_and_spill_ownership_share_process_capacity() {
    use std::io::Write as _;

    let root = tempfile::tempdir().expect("test root");
    let mut policy = policy(&[BifrostRole::Oracle]);
    policy.scratch_root = Some(root.path().join("spill"));
    let runtime = BifrostRuntimeResources::from_snapshot(snapshot(2 * 1024 * MIB), policy)
        .expect("an Oracle plan with a scratch root");
    let process = runtime.process();
    let roles = runtime.compose_roles().expect("composition");
    let oracle = roles.oracle().expect("Oracle capability");
    let idle = process.memory().used();
    let storage = crate::storage::BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: root.path().join("warehouse"),
        },
        crate::storage::BifrostStoragePolicy::resolve(
            crate::storage::BifrostStorageConfig::default(),
            2 * 1024 * MIB as u64,
            true,
        )
        .expect("default storage policy"),
    )
    .expect("local store")
    .with_oracle_caches(&oracle.metadata())
    .expect("caches compose");
    assert_eq!(
        process.memory().used(),
        idle,
        "empty caches withhold no process memory"
    );

    let ranges = storage
        .data_cache()
        .expect("an Oracle node has a range cache");
    let path = object_store::path::Path::from("tenant/spans/a.parquet");
    let _ = ranges.put(&path, 0..MIB as u64, bytes::Bytes::from(vec![7; MIB]));
    assert!(
        process.memory().used() >= idle + MIB as u64,
        "a cached range charges its retained bytes"
    );
    let held = ranges
        .get(&path, &(0..MIB as u64))
        .expect("the range is cached");
    drop(storage);
    assert!(
        process.memory().used() >= idle + MIB as u64,
        "a reference outliving its cache keeps the bytes charged"
    );
    drop(held);
    assert_eq!(
        process.memory().used(),
        idle,
        "the last reference returns them"
    );

    let scratch_idle = process.scratch().used();
    let query = oracle
        .try_acquire_query(analytical_query(8))
        .expect("an idle Oracle admits one analytical query");
    let file = query
        .execution()
        .runtime()
        .disk_manager
        .create_tmp_file("cache-and-spill")
        .expect("the query spills");
    file.open_writer()
        .expect("spill writer")
        .write_all(&[0; 4_096])
        .expect("the spill fits");
    assert_eq!(process.scratch().used(), scratch_idle + 4_096);
    drop(file);
    drop(query);
    assert_eq!(process.scratch().used(), scratch_idle);
}

/// One composition issues every capability from the single retained root.
#[test]
fn role_composition_issues_capabilities_from_one_root() {
    let runtime = BifrostRuntimeResources::from_snapshot(
        snapshot(2 * 1024 * MIB),
        policy(&[BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge]),
    )
    .expect("all-role plan must fit");
    let roles = runtime.compose_roles().expect("composition");
    let oracle = roles.oracle().expect("Oracle capability");
    assert!(oracle.shares_root_with(&roles));
    assert!(runtime.shares_root_with(&roles));

    let request = interactive_query(8);
    let lease = oracle
        .try_acquire_query(request)
        .expect("Oracle query lease");
    let occupied = roles.snapshot().expect("the root observes its own lease");
    // Admission itself reserves no memory: the root is charged only as
    // this query's `DataFusion` consumers actually grow.
    assert_eq!(occupied.oracle_memory_used_bytes, 0);
    assert_eq!(occupied.oracle_active_queries, 1);
    let child = lease
        .try_split_memory("root-composition-test", MIB)
        .expect("one named child of the shared root");
    assert_eq!(
        roles
            .snapshot()
            .expect("the root observes a live child")
            .oracle_memory_used_bytes,
        MIB,
        "a query child competes beneath the shared process root"
    );
    drop(child);
    drop(lease);
    assert_eq!(
        oracle
            .snapshot()
            .expect("released")
            .governed_memory_used_bytes,
        0
    );
}

/// Scribe ownership transformations preserve one root and exact attribution.
#[test]
fn material_upper_bound_owns_single_materialization_and_exact_shrink_is_atomic() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle],
    );
    let scribe = roles.scribe().expect("Scribe capability");
    let mut owner = scribe
        .try_acquire_memory(ScribeMemoryRequest {
            bytes: 96 * MIB,
            category: crate::scribe::memory::MemoryCategory::Active,
            shard: Some(3),
        })
        .expect("root admission");
    let child = owner.split(32 * MIB).expect("checked split");
    owner.merge(child).expect("checked merge");
    owner.resize(128 * MIB).expect("checked growth");
    owner
        .reclassify(crate::scribe::memory::MemoryCategory::Immutable)
        .expect("net-zero reclassification");
    let attribution = scribe
        .governor
        .attribution_snapshot()
        .expect("reconciled attribution");
    assert_eq!(
        attribution.category_bytes[crate::scribe::memory::MemoryCategory::Immutable as usize],
        128 * MIB
    );
    assert_eq!(attribution.shard_bytes.get(&3), Some(&(128 * MIB)));
    let before_shrink = scribe.snapshot().expect("pre-shrink snapshot");
    owner.resize(64 * MIB).expect("atomic exact shrink");
    let after_shrink = scribe.snapshot().expect("post-shrink snapshot");
    assert_eq!(
        before_shrink.scribe_memory_used_bytes - after_shrink.scribe_memory_used_bytes,
        64 * MIB
    );
    assert_eq!(owner.bytes(), 64 * MIB);
    drop(owner);
    assert_eq!(
        scribe
            .governor
            .snapshot()
            .expect("released snapshot")
            .scribe_memory_used_bytes,
        0
    );
}

/// The Scribe follower execution is shaped only by this node's own plan.
///
/// A hot-tail fragment runs the fully local Oracle partition count for
/// this pod's CPU, at the engine's default batch size, under the ceiling
/// the Scribe passes, never a value the leader supplied, and it cannot
/// spill: a Scribe owns no Oracle spill directory.
///
/// # Panics
/// Panics when the composed runtime has no Scribe capability, the
/// follower execution or the local partition count cannot be derived, or
/// the execution's shape, partition count, batch size, or disabled spill
/// differs from the node-local plan.
#[test]
fn scribe_follower_execution_shape_contract() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe],
    );
    let scribe = roles.scribe().expect("Scribe capability");
    let execution = scribe
        .follower_execution(ORACLE_PARTITION_MEMORY_BYTES)
        .expect("Scribe follower execution");
    let local = oracle_target_partitions(scribe.governor.plan().effective_cpu, 1.0)
        .expect("local partition count");

    assert_eq!(execution.shape(), OracleSessionShape::new(local));
    assert_eq!(execution.target_partitions(), local);
    let (state, task) = execution.session(datafusion::prelude::SessionConfig::new());
    assert!(Arc::ptr_eq(&task.runtime_env(), execution.runtime()));
    assert_eq!(
        state.config().batch_size(),
        ORACLE_BATCH_SIZE,
        "batch size is the fixed Oracle default, not a grant-derived value"
    );
    assert!(!execution.runtime().disk_manager.tmp_files_enabled());
}

/// A release attribution mismatch poisons the sole root and retains bytes.
#[test]
fn scribe_release_mismatch_poisons_root_without_reusing_capacity() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle],
    );
    let scribe = roles.scribe().expect("Scribe capability");
    let owner = scribe
        .try_acquire_memory(ScribeMemoryRequest {
            bytes: 8,
            category: crate::scribe::memory::MemoryCategory::Queued,
            shard: Some(1),
        })
        .expect("root admission");
    scribe
        .governor
        .inner
        .state
        .lock()
        .expect("test state lock")
        .scribe_category_bytes[crate::scribe::memory::MemoryCategory::Queued as usize] = 0;
    drop(owner);
    assert_eq!(
        roles.health().reason(),
        Some(BifrostResourcePoisonReason::Accounting)
    );
}

/// An admitted leader and follower govern no memory until their pools grow.
///
/// Slot units are the whole admission cost on both paths: a class quantum is
/// a ceiling and a partition-planning input, never resident memory. This
/// pins both halves — zero governed bytes while idle, and exact shared-root
/// reconciliation once each side actually reserves — because reintroducing a
/// synthetic charge would make the pod refuse work it can still serve.
///
/// # Panics
///
/// Panics when admission, growth, or release does not reconcile exactly.
#[test]
fn oracle_leader_and_follower_govern_no_memory_until_their_pools_grow() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let baseline = oracle.snapshot().expect("idle baseline");
    let leader = oracle
        .try_acquire_query(analytical_query(8))
        .expect("analytical leader");
    let follower = oracle
        .try_acquire_query(analytical_query(8))
        .expect("analytical follower");
    let admitted = oracle.snapshot().expect("admitted snapshot");
    assert_eq!(
        admitted.oracle_query_memory_used_bytes, 0,
        "neither an admitted leader nor an admitted follower holds governed bytes"
    );
    assert_eq!(admitted.oracle_memory_used_bytes, 0);
    assert_eq!(
        admitted.oracle_active_queries, 2,
        "both sides charge the one aggregate slot ledger"
    );

    // The first actual consumer growth is the first memory charge, and it is
    // the only figure the shared root reports.
    let leader_pool = Arc::clone(leader.execution().memory_pool());
    let follower_pool = Arc::clone(follower.execution().memory_pool());
    let leader_bytes = MemoryConsumer::new("leader-growth").register(&leader_pool);
    let follower_bytes = MemoryConsumer::new("follower-growth").register(&follower_pool);
    leader_bytes
        .try_grow(8 * MIB)
        .expect("the leader view funds its own growth");
    follower_bytes
        .try_grow(4 * MIB)
        .expect("the follower view funds its own growth");
    let grown = oracle.snapshot().expect("grown snapshot");
    assert_eq!(grown.oracle_query_memory_used_bytes, 12 * MIB);
    assert_eq!(oracle.shared_memory_reserved(), 12 * MIB);

    drop((leader_bytes, follower_bytes));
    assert_eq!(oracle.shared_memory_reserved(), 0);
    drop((leader, follower));
    assert_eq!(
        oracle.snapshot().expect("released snapshot"),
        baseline,
        "release restores every counter exactly"
    );
    assert!(oracle.health().reason().is_none());
}

/// `memory_used` follows a running query's growth and shrink.
///
/// Owner grant and release refresh every capacity series, but a query's
/// memory moves between those two points. This holds one admitted query
/// while its pool grows fallibly, shrinks, and then grows infallibly past
/// its grant, reading `memory_used` at each step: a gauge that only moved at
/// grant or release would show zero while bytes are held, and one that
/// counted only governed bytes would stop at the grant.
///
/// # Panics
///
/// Panics when admission or growth fails or `memory_used` disagrees with
/// the bytes the running query holds.
#[test]
fn oracle_memory_gauges_track_growth_while_a_query_is_held() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("query owner");
        let gauge = |kind: &str| {
            recorder
                .snapshot()
                .gauges
                .get(&format!("bifrost_oracle_local_bytes{{kind=\"{kind}\"}}"))
                .copied()
        };
        let pool = Arc::clone(query.execution().memory_pool());
        let bytes = MemoryConsumer::new("gauge-growth").register(&pool);

        bytes.try_grow(8 * MIB).expect("fallible growth is funded");
        assert_eq!(gauge("memory_used"), (8 * MIB).to_f64());
        bytes.shrink(8 * MIB);
        assert_eq!(
            gauge("memory_used"),
            Some(0.0),
            "shrink lowers the gauge while the query is still held"
        );

        bytes.grow(2048 * MIB);
        let grant = query
            .execution()
            .granted_memory_bytes()
            .to_f64()
            .expect("grant is representable");
        assert!(
            gauge("memory_used").is_some_and(|value| value > grant),
            "infallible growth counts past the query's grant"
        );
        drop(bytes);
        drop(query);
        assert_eq!(gauge("memory_used"), Some(0.0));
    });
}

/// Query memory children nest under the admitted owner and charge the shared root.
#[test]
fn oracle_query_children_remain_nested_under_one_root_owner() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("query owner");
    let root_snapshot = oracle.snapshot().expect("root snapshot");
    let memory = query
        .try_split_memory("nested-query-test", 32 * MIB)
        .expect("nested memory child");
    assert_eq!(memory.bytes(), 32 * MIB);
    // Memory is not reserved at admission, so a memory child is a real
    // charge against the shared process root.
    let nested = oracle.snapshot().expect("nested snapshot");
    assert_eq!(
        nested.oracle_memory_used_bytes,
        root_snapshot.oracle_memory_used_bytes + 32 * MIB
    );
    drop(memory);
    drop(query);
    assert!(!oracle.snapshot().expect("released").oracle_query_active);
}

/// Exact interactive queries overlap until the slot ledger is full.
///
/// Admission reserves neither memory nor disk, so slots are the only
/// dimension that saturates and a refusal changes no counter.
///
/// # Panics
///
/// Panics when admission never saturates or a refusal or release mutates state.
#[test]
fn oracle_exact_queries_overlap_until_slot_exhaustion() {
    let roles = BifrostRuntimeResources::composed_for_test(
        1024 * MIB,
        512 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let mut admitted = Vec::new();
    while let Ok(query) = oracle.try_acquire_query(interactive_query(8)) {
        admitted.push(query);
    }
    assert!(admitted.len() >= 2, "exact queries overlap");
    let occupied = oracle.snapshot().expect("aggregate snapshot");
    assert_eq!(
        occupied.oracle_query_memory_used_bytes, 0,
        "admission reserves no memory; the shared root is charged as consumers grow"
    );
    assert!(oracle.try_acquire_query(interactive_query(8)).is_err());
    assert_eq!(oracle.snapshot().expect("atomic refusal"), occupied);
    admitted.pop();
    admitted.push(
        oracle
            .try_acquire_query(interactive_query(8))
            .expect("release restores exact eligibility"),
    );
    drop(admitted);
    let released = oracle.snapshot().expect("released aggregate snapshot");
    assert_eq!(released.oracle_active_queries, 0);
    assert_eq!(released.oracle_memory_used_bytes, 0);
}

/// Live boot refuses any pod below the 4 GiB floor and accepts the floor
/// itself, and the floor applies to the assigned budget: a process
/// ceiling below it is refused however much memory the host has.
///
/// # Panics
/// Panics when a below-floor budget or ceiling boots, or the floor itself
/// is refused.
#[test]
fn pod_memory_below_the_floor_is_refused() {
    assert!(matches!(
        require_pod_memory_floor(MIN_POD_MEMORY_BYTES - 1),
        Err(BifrostResourceError::InvalidPlan { .. })
    ));
    assert!(require_pod_memory_floor(MIN_POD_MEMORY_BYTES).is_ok());

    let scratch = tempfile::tempdir().expect("scratch root");
    let mut ceiling = policy(&[BifrostRole::Oracle]);
    ceiling.process_memory_limit_bytes = Some(MIN_POD_MEMORY_BYTES - 1);
    ceiling.scratch_root = Some(scratch.path().to_path_buf());
    assert!(matches!(
        BifrostRuntimeResources::detect(ceiling),
        Err(BifrostResourceError::InvalidPlan { .. })
    ));
}

/// Every query receives half the budget, floored and capped.
#[test]
fn oracle_query_memory_limit_is_half_the_budget_within_bounds() {
    assert_eq!(oracle_query_memory_limit(8 * 1024 * MIB), 4 * 1024 * MIB);
    assert_eq!(
        oracle_query_memory_limit(384 * MIB),
        ORACLE_PARTITION_MEMORY_BYTES,
        "the floor wins over half a small budget"
    );
    assert_eq!(
        oracle_query_memory_limit(128 * MIB),
        128 * MIB,
        "the limit never exceeds the budget"
    );
}

/// A session shape sets partitions and Oracle's fixed execution defaults;
/// join preference and sort-spill reservation stay at the `DataFusion`
/// defaults.
#[test]
fn oracle_session_shape_sets_only_partitions() {
    let config = OracleSessionShape::new(16).session_config();
    let defaults = SessionConfig::new();
    assert_eq!(config.target_partitions(), 16);
    assert_eq!(config.batch_size(), ORACLE_BATCH_SIZE);
    assert!(
        (config
            .options()
            .execution
            .skip_partial_aggregation_probe_ratio_threshold
            - ORACLE_SKIP_PARTIAL_AGGREGATION_PROBE_RATIO_THRESHOLD)
            .abs()
            < f64::EPSILON
    );
    assert_eq!(
        config.options().optimizer.prefer_hash_join,
        defaults.options().optimizer.prefer_hash_join
    );
    assert_eq!(
        config.options().execution.sort_spill_reservation_bytes,
        defaults.options().execution.sort_spill_reservation_bytes
    );
}

/// Analytical saturation preserves the derived Interactive slot floor.
///
/// The floor is a slot rule, not a memory rule: nothing in the memory
/// dimension reserves capacity for Interactive work, so this drives
/// Analytical admission to its class maximum and proves an Interactive
/// query still fits afterwards.
#[test]
fn analytical_capacity_preserves_one_interactive_quantum() {
    // Scratch and memory are deliberately generous so the slot ledger is the
    // dimension that binds; a memory refusal would hide the floor this covers.
    let mut policy = policy(&[BifrostRole::Oracle]);
    policy.oracle_query_slot_limit = Some(5);
    let mut probe = snapshot(1280 * MIB);
    probe.scratch_capacity_bytes = 64 * 1024 * MIB as u64;
    probe.scratch_available_bytes = 64 * 1024 * MIB as u64;
    let roles = BifrostRuntimeResources::from_snapshot(probe, policy)
        .expect("analytical reserve plan")
        .compose_roles()
        .expect("analytical reserve composition");
    let oracle = roles.oracle().expect("Oracle capability");
    let split = oracle.class_split();
    assert!(
        split.admits_analytical(),
        "the fixture must expose an analytical class to saturate"
    );
    let mut analytical = vec![
        oracle
            .try_acquire_query(analytical_query(8))
            .expect("analytical query below the class maximum"),
    ];
    while let Ok(query) = oracle.try_acquire_query(analytical_query(8)) {
        analytical.push(query);
    }
    let occupied = oracle.snapshot().expect("analytical owners at the maximum");
    assert!(
        oracle.live_slot_units() <= u64::from(split.analytical_max_units),
        "analytical saturation must never consume the interactive floor"
    );

    let refused = oracle.try_acquire_query(analytical_query(8));
    assert!(matches!(
        refused,
        Err(BifrostResourceError::Occupied { .. })
    ));
    assert_eq!(oracle.snapshot().expect("class refusal"), occupied);
    let interactive = oracle
        .try_acquire_query(interactive_query(8))
        .expect("protected interactive quantum remains available");
    let snapshot = oracle.snapshot().expect("mixed-class snapshot");
    assert_eq!(snapshot.oracle_interactive_queries, 1);
    assert_eq!(
        snapshot.oracle_analytical_queries as usize,
        analytical.len()
    );
    drop((analytical, interactive));
}

/// Query release is exact, idempotent, and outlived safely by a late child.
#[test]
fn oracle_release_paths_are_exact_and_idempotent() {
    let roles = BifrostRuntimeResources::composed_for_test(
        1024 * MIB,
        512 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let mut explicit = oracle
        .try_acquire_query(interactive_query(8))
        .expect("explicit owner");
    let memory = explicit
        .try_split_memory("release-child", 1)
        .expect("memory child");
    drop(memory);
    explicit.release().expect("explicit release");
    explicit.release().expect("idempotent release");
    drop(explicit);
    let dropped = oracle
        .try_acquire_query(interactive_query(8))
        .expect("drop owner");
    drop(dropped);
    assert_eq!(
        oracle
            .snapshot()
            .expect("ordinary release")
            .oracle_active_queries,
        0
    );

    let late_roles = BifrostRuntimeResources::composed_for_test(
        1024 * MIB,
        512 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let late_oracle = late_roles.oracle().expect("late child test capability");
    let owner = late_oracle
        .try_acquire_query(interactive_query(8))
        .expect("late child owner");
    let child = owner
        .try_split_memory("surviving-child", 1)
        .expect("surviving child");
    drop(owner);
    assert_eq!(
        late_roles.health().reason(),
        None,
        "a child still being torn down does not poison its owner's release"
    );
    drop(child);
    assert_eq!(late_roles.health().reason(), None);
    assert_eq!(
        late_oracle
            .snapshot()
            .expect("a late child leaves an unpoisoned root")
            .oracle_query_memory_used_bytes,
        0,
        "the late child returns its bytes through the shared root"
    );

    let underflow_roles = BifrostRuntimeResources::composed_for_test(
        1024 * MIB,
        512 * MIB as u64,
        [BifrostRole::Oracle],
    );
    let underflow_oracle = underflow_roles.oracle().expect("underflow test capability");
    let mut underflow_owner = underflow_oracle
        .try_acquire_query(interactive_query(8))
        .expect("underflow owner");
    underflow_oracle
        .governor
        .inner
        .state
        .lock()
        .expect("underflow state lock")
        .oracle_interactive_queries = 0;
    assert!(matches!(
        underflow_owner.release(),
        Err(BifrostResourceError::Poisoned { .. })
    ));
    assert_eq!(
        underflow_roles.health().reason(),
        Some(BifrostResourcePoisonReason::Accounting)
    );
    drop(underflow_owner);
}

/// A refused Oracle query mutates no counter and leaves the root usable.
#[test]
fn oracle_capability_refusal_is_atomic() {
    let roles = BifrostRuntimeResources::composed_for_test(
        768 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let held = oracle
        .try_acquire_query(interactive_query(8))
        .expect("first query owns one exact grant");
    let mut filled = Vec::new();
    while let Ok(query) = oracle.try_acquire_query(interactive_query(8)) {
        filled.push(query);
    }
    let occupied = oracle.snapshot().expect("occupied snapshot");
    assert!(oracle.try_acquire_query(interactive_query(8)).is_err());
    assert_eq!(
        oracle.snapshot().expect("post-refusal snapshot"),
        occupied,
        "a refusal must not mutate any counter"
    );
    drop(held);
    drop(filled);
    let released = oracle.snapshot().expect("released snapshot");
    assert_eq!(released.governed_memory_used_bytes, 0);
    assert!(!released.oracle_query_active);
    assert!(
        oracle.try_acquire_query(interactive_query(8)).is_ok(),
        "the root remains usable after a refusal"
    );
}

/// The Oracle runtime pool is the lease's own, and drop restores baselines.
#[test]
fn oracle_lease_pool_identity_and_drop_cleanup() {
    let roles = BifrostRuntimeResources::composed_for_test(
        1024 * MIB,
        512 * MIB as u64,
        [BifrostRole::Scribe, BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let baseline = oracle.snapshot().expect("baseline");
    let query = oracle
        .try_acquire_query(interactive_query(8))
        .expect("query lease");
    let pool = Arc::clone(query.execution().memory_pool());
    assert!(
        Arc::ptr_eq(&pool, &Arc::clone(query.execution().memory_pool())),
        "the lease must issue one stable pool"
    );
    let reservation = MemoryConsumer::new("oracle-lease-identity").register(&pool);
    reservation
        .try_grow(query.execution().granted_memory_bytes())
        .expect("the lease pool admits exactly its grant");
    assert!(reservation.try_grow(1).is_err());
    reservation.shrink(query.execution().granted_memory_bytes());
    drop(query);
    assert_eq!(
        oracle.snapshot().expect("released"),
        baseline,
        "dropping the query lease must restore every baseline"
    );
}

/// Metrics recorder that counts handle registrations while delegating storage
/// to a [`wyrd_bench::BenchmarkRecorder`].
struct CountingRecorder {
    inner: wyrd_bench::BenchmarkRecorder,
    registrations: std::sync::atomic::AtomicUsize,
}

impl CountingRecorder {
    /// Returns the number of metric handles registered so far.
    fn registrations(&self) -> usize {
        self.registrations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the current value of the counter at `key`, or zero when unset.
    fn counter(&self, key: &str) -> u64 {
        self.inner
            .snapshot()
            .counters
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// Returns the current value of the gauge at `key`, if set.
    fn gauge(&self, key: &str) -> Option<f64> {
        self.inner.snapshot().gauges.get(key).copied()
    }
}

impl metrics::Recorder for CountingRecorder {
    fn describe_counter(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.inner.describe_counter(key, unit, description);
    }

    fn describe_gauge(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.inner.describe_gauge(key, unit, description);
    }

    fn describe_histogram(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.inner.describe_histogram(key, unit, description);
    }

    fn register_counter(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Counter {
        self.registrations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.register_counter(key, metadata)
    }

    fn register_gauge(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Gauge {
        self.registrations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.register_gauge(key, metadata)
    }

    fn register_histogram(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        self.registrations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.register_histogram(key, metadata)
    }
}

/// Oracle memory `acquired` acquisition counter key.
const MEMORY_ACQ_KEY: &str =
    r#"bifrost_resource_acquisitions_total{resource="memory",result="acquired",role="oracle"}"#;
/// Oracle memory `released` acquisition counter key.
const MEMORY_REL_KEY: &str =
    r#"bifrost_resource_acquisitions_total{resource="memory",result="released",role="oracle"}"#;
/// Oracle memory `refused` acquisition counter key.
const MEMORY_REF_KEY: &str =
    r#"bifrost_resource_acquisitions_total{resource="memory",result="refused",role="oracle"}"#;
/// Oracle current-memory gauge key.
const MEMORY_CUR_KEY: &str = r#"bifrost_resource_current_bytes{resource="memory",role="oracle"}"#;
/// Oracle `memory_used` local-bytes gauge key.
const MEMORY_USED_KEY: &str = r#"bifrost_oracle_local_bytes{kind="memory_used"}"#;

/// Drives 65,536 funded grow/shrink cycles on `bytes` and asserts they allocate
/// nothing, register no new metric handles, and emit one `acquired` and one
/// `released` per cycle. Returns the `acquired` and `released` counters after
/// the cycles.
///
/// # Panics
///
/// Panics when growth is refused or any steady-state invariant is violated.
fn assert_steady_transitions_allocation_free(
    recorder: &CountingRecorder,
    bytes: &datafusion::execution::memory_pool::MemoryReservation,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> (u64, u64) {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;

    let before_regs = recorder.registrations();
    let acq_before = recorder.counter(MEMORY_ACQ_KEY);
    let rel_before = recorder.counter(MEMORY_REL_KEY);
    let ref_before = recorder.counter(MEMORY_REF_KEY);

    let ((), stats) = count_thread_allocation_stats(|| {
        for _ in 0..65_536 {
            bytes.try_grow(64).expect("funded growth");
            bytes.shrink(64);
        }
    });

    let after_regs = recorder.registrations();
    let acq_after = recorder.counter(MEMORY_ACQ_KEY);
    let rel_after = recorder.counter(MEMORY_REL_KEY);
    let ref_after = recorder.counter(MEMORY_REF_KEY);

    assert_eq!(stats.total_calls(), 0);
    assert_eq!(stats.allocated_bytes + stats.reallocated_bytes, 0);
    assert_eq!(after_regs - before_regs, 0);
    assert_eq!(acq_after - acq_before, 65_536);
    assert_eq!(rel_after - rel_before, 65_536);
    assert_eq!(ref_after - ref_before, 0);
    assert_eq!(pool.reserved(), 1);
    (acq_after, rel_after)
}

/// Asserts infallible growth and shrink on `bytes` emit one `acquired` and one
/// `released` against the `acq_after`/`rel_after` baselines, and that a
/// root-cap overflow is refused with one `refused` and unchanged gauges.
///
/// # Panics
///
/// Panics when any counter or gauge differs from the expected transition.
fn assert_infallible_growth_and_root_cap_refusal(
    recorder: &CountingRecorder,
    roles: &BifrostRoleResources,
    bytes: &datafusion::execution::memory_pool::MemoryReservation,
    (acq_after, rel_after): (u64, u64),
) {
    bytes.grow(128);
    assert_eq!(recorder.counter(MEMORY_ACQ_KEY) - acq_after, 1);
    assert_eq!(recorder.gauge(MEMORY_CUR_KEY), Some(129.0));
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(129.0));

    bytes.shrink(128);
    assert_eq!(recorder.counter(MEMORY_REL_KEY) - rel_after, 1);
    assert_eq!(recorder.gauge(MEMORY_CUR_KEY), Some(1.0));
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(1.0));

    let ref_pre = recorder.counter(MEMORY_REF_KEY);
    let refused = roles
        .governor
        .try_reserve_pool_memory(MemoryHolder::Oracle, 768 * MIB + 1);
    assert!(matches!(
        refused,
        Err(BifrostResourceError::Occupied { .. })
    ));
    assert_eq!(recorder.counter(MEMORY_REF_KEY) - ref_pre, 1);
    assert_eq!(recorder.gauge(MEMORY_CUR_KEY), Some(1.0));
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(1.0));
}

/// Asserts a Forge infallible charge lands only in infallible headroom and
/// never in Oracle `memory_used`, then releases it.
///
/// # Panics
///
/// Panics when the Forge charge leaks into Oracle accounting or cannot be
/// reserved or released.
fn assert_forge_headroom_isolated(
    recorder: &CountingRecorder,
    roles: &BifrostRoleResources,
    oracle: &OracleResources,
) {
    let headroom_before = oracle
        .snapshot()
        .expect("pre-forge")
        .infallible_headroom_bytes;
    let forge_charge = roles
        .governor
        .reserve_pool_memory_infallible(MemoryHolder::Forge, 128, 0)
        .expect("forge infallible");
    assert_eq!(forge_charge.governed_bytes, 0);
    assert_eq!(forge_charge.headroom_bytes, 128);
    let mid_snap = oracle.snapshot().expect("mid-forge");
    assert_eq!(mid_snap.infallible_headroom_bytes, headroom_before + 128);
    assert_eq!(mid_snap.oracle_memory_used_bytes, 1);
    assert_eq!(recorder.gauge(MEMORY_USED_KEY), Some(1.0));
    roles
        .governor
        .release_pool_memory(MemoryHolder::Forge, forge_charge)
        .expect("release forge");
    let post_forge = oracle.snapshot().expect("post-forge");
    assert_eq!(post_forge.infallible_headroom_bytes, headroom_before);
    assert_eq!(post_forge.oracle_memory_used_bytes, 1);
}

/// Proves steady-state memory lifecycle transitions reuse cached metric handles
/// with zero heap allocations and zero additional metric registrations, emits
/// `acquired` on infallible growth, refuses root-cap overflow cleanly, and
/// isolates Forge infallible headroom from Oracle `memory_used`.
#[test]
fn memory_transitions_reuse_handles_and_preserve_accounting() {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;

    let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
    assert!(control.total_calls() >= 1);
    assert!(control.allocated_bytes >= 4096);

    let recorder = CountingRecorder {
        inner: wyrd_bench::BenchmarkRecorder::default(),
        registrations: std::sync::atomic::AtomicUsize::new(0),
    };
    metrics::with_local_recorder(&recorder, || {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle, BifrostRole::Forge],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("query owner");
        let pool = Arc::clone(query.execution().memory_pool());
        let bytes = MemoryConsumer::new("steady-transitions").register(&pool);

        // Warm handles and retain a 1-byte floor so the consumer ledger stays live.
        bytes.try_grow(1).expect("floor");
        bytes.try_grow(64).expect("warm grow");
        bytes.shrink(64);

        let baselines = assert_steady_transitions_allocation_free(&recorder, &bytes, &pool);
        assert_infallible_growth_and_root_cap_refusal(&recorder, &roles, &bytes, baselines);
        assert_forge_headroom_isolated(&recorder, &roles, &oracle);

        // Final teardown.
        bytes.shrink(1);
        drop(bytes);
        drop(query);
        let final_snap = oracle.snapshot().expect("final snapshot");
        assert_eq!(oracle.shared_memory_reserved(), 0);
        assert_eq!(final_snap.infallible_headroom_bytes, 0);
        assert_eq!(final_snap.oracle_query_memory_used_bytes, 0);
        assert_eq!(final_snap.oracle_memory_used_bytes, 0);
    });
}
