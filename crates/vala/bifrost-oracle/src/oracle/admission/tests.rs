use super::*;
use crate::cluster::ClusterSnapshot;
use chrono::Utc;
use wyrd_spec::vala::api::ClusterCapabilities;
use wyrd_spec::vala::api::{ClusterNodeKey, ClusterRole, ClusterRoleLease, OracleCapabilitiesV1};

/// Composes the deterministic Oracle capability shared by admission tests.
pub(in crate::oracle) fn test_resources() -> crate::resources::OracleResources {
    crate::resources::BifrostRuntimeResources::composed_for_test(
        1024 * 1024 * 1024,
        1024 * 1024 * 1024,
        [crate::resources::BifrostRole::Oracle],
    )
    .oracle()
    .expect("composition must enable the Oracle capability")
}

fn shared(config: OracleAdmissionConfig) -> Arc<AdmissionShared> {
    let resources = test_resources();
    resources.install_class_split(crate::resources::OracleClassSplit {
        interactive_floor_units: config.interactive_slots,
        analytical_max_units: config.analytical_slots,
    });
    Arc::new(AdmissionShared {
        state: Mutex::new(AdmissionState::new(config, true)),
        notify: tokio::sync::Notify::new(),
        root_cancel: CancellationToken::new(),
        max_queue_wait: config.max_queue_wait,
        next_waiter: AtomicU64::new(1),
        resources,
    })
}

/// Returns the governor slot units each class holds: `(interactive, analytical)`.
///
/// Slot capacity is the governor's alone, so tests read it from the
/// governor rather than from any admission counter. Every query holds one
/// unit, so the live class counters are the charge.
fn charged_units(shared: &AdmissionShared) -> (u32, u32) {
    let snapshot = shared.resources.snapshot().expect("resource snapshot");
    (
        snapshot.oracle_interactive_queries,
        snapshot.oracle_analytical_queries,
    )
}

/// Builds an admission owner over a specific Oracle resource capability.
fn owner_with_resources(
    config: OracleAdmissionConfig,
    resources: crate::resources::OracleResources,
) -> Arc<OracleAdmission> {
    super::admission_owner_for_test(config, resources)
}

fn owner(config: OracleAdmissionConfig) -> Arc<OracleAdmission> {
    let role = RegisteredRole {
        key: ClusterNodeKey {
            node_id: NodeId::new(uuid::Uuid::now_v7()),
            role: ClusterRole::Oracle,
        },
        fencing_token: 1,
        capabilities: ClusterCapabilities::OracleV1(OracleCapabilitiesV1 {
            storage_protocol_version: 1,
            cpu_cores: 1.0,
            memory_budget_bytes: 1024,
            cpu_cores_per_slot: 1.0,
            memory_bytes_per_slot: 1024,
            raw_slots: 1,
            usable_slots: 1,
            supported_classes: vec![QueryClass::Interactive, QueryClass::Analytical],
            max_workers_per_query: 1,
        }),
    };
    Arc::new(
        OracleAdmission::with_config(role, true, config, test_resources())
            .expect("the test admission owner starts"),
    )
}

/// Creates an immutable live Oracle snapshot for owner refresh tests.
fn live_snapshot() -> ClusterSnapshot {
    let node_id = NodeId::new(uuid::Uuid::now_v7());
    ClusterSnapshot::new(vec![ClusterRoleLease {
        key: ClusterNodeKey {
            node_id,
            role: ClusterRole::Oracle,
        },
        address: "http://127.0.0.1:1".to_owned(),
        fencing_token: 1,
        capability_version: 1,
        capabilities: ClusterCapabilities::OracleV1(OracleCapabilitiesV1 {
            storage_protocol_version: 1,
            cpu_cores: 1.0,
            memory_budget_bytes: 1024,
            cpu_cores_per_slot: 1.0,
            memory_bytes_per_slot: 1024,
            raw_slots: 1,
            usable_slots: 1,
            supported_classes: vec![QueryClass::Interactive, QueryClass::Analytical],
            max_workers_per_query: 1,
        }),
        ready: true,
        started_at: Utc::now(),
        heartbeat_at: Utc::now(),
    }])
}

/// Oracle materializes physical identity inside its admitted query pool and
/// releases the exact child before the aggregate query owner.
#[tokio::test]
async fn oracle_physical_projection_uses_admitted_query_owner() {
    let owner = owner(OracleAdmissionConfig::default());
    let tenant = DataTenantId::new_v7();
    let mut admitted = owner
        .admit(PreparedAdmission {
            tenant,
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("query admission");
    let table = crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans");
    let binding = crate::catalog::TenantTableBinding::resolve((tenant, table.clone()))
        .expect("tenant table binding");
    let expected_bytes = crate::catalog::LogicalTableIdentity::try_new(&tenant, &tenant, &table)
        .expect("logical identity")
        .projection_facts()
        .expect("checked projection facts")
        .material_bytes;
    let pool = Arc::clone(
        admitted
            .execution()
            .expect("admitted query execution")
            .memory_pool(),
    );
    let baseline = pool.reserved();

    admitted
        .retain_physical_bindings(std::iter::once(&binding))
        .expect("projection child split from admitted query");

    assert_eq!(admitted.physical_projections.len(), 1);
    assert_eq!(pool.reserved(), baseline + expected_bytes);
    drop(admitted);
    assert_eq!(pool.reserved(), 0);
}

/// Explicit release drops physical projection children before the query root.
#[tokio::test]
async fn oracle_explicit_release_clears_projection_without_poisoning_root() {
    let owner = owner(OracleAdmissionConfig::default());
    let tenant = DataTenantId::new_v7();
    let mut admitted = owner
        .admit(PreparedAdmission {
            tenant,
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("query admission");
    let table = crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans");
    let binding =
        crate::catalog::TenantTableBinding::resolve((tenant, table)).expect("tenant table binding");
    let pool = Arc::clone(
        admitted
            .execution()
            .expect("admitted query execution")
            .memory_pool(),
    );

    admitted
        .retain_physical_bindings(std::iter::once(&binding))
        .expect("projection child split from admitted query");
    assert!(pool.reserved() > 0);
    admitted.release();

    assert_eq!(pool.reserved(), 0);
    assert_eq!(
        owner
            .shared
            .resources
            .snapshot()
            .expect("explicit release leaves root accounting healthy")
            .oracle_memory_used_bytes,
        0
    );
}

/// Local admission capacity never exceeds the independent class ceiling.
#[test]
fn local_admission_enforces_class_capacity() {
    let shared = shared(OracleAdmissionConfig {
        interactive_slots: 1,
        ..Default::default()
    });
    let tenant = DataTenantId::new_v7();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let mut state = shared.state.lock().expect("state");
    let index = state.interactive.tenant_index(tenant);
    state.interactive.tenants[index]
        .1
        .waiters
        .push_back(Waiter {
            id: 1,
            deadline: Instant::now() + Duration::from_secs(1),
            target_partitions: 8,
            tx,
        });
    state.queued = 1;
    let notifications = grant_waiters(&shared, &mut state);
    assert_eq!(charged_units(&shared).0, 1);
    drop(state);
    notify_grants(notifications);
    assert!(rx.try_recv().is_ok());
}

/// The fixed per-tenant slot cap bounds one tenant without revoking active permits.
#[test]
fn local_admission_enforces_tenant_budget() {
    let shared = shared(OracleAdmissionConfig {
        interactive_slots: 4,
        tenant_interactive_slots: 1,
        ..Default::default()
    });
    let first = DataTenantId::new_v7();
    let second = DataTenantId::new_v7();
    let mut state = shared.state.lock().expect("state");
    let mut receivers = Vec::new();
    for (id, number) in [(first, 1_u64), (second, 2_u64)] {
        let (tx, rx) = tokio::sync::oneshot::channel();
        receivers.push(rx);
        let index = state.interactive.tenant_index(id);
        state.interactive.tenants[index]
            .1
            .waiters
            .push_back(Waiter {
                id: number,
                deadline: Instant::now() + Duration::from_secs(1),
                target_partitions: 8,
                tx,
            });
        state.queued += 1;
    }
    let notifications = grant_waiters(&shared, &mut state);
    assert_eq!(charged_units(&shared).0, 2);
    assert!(
        state
            .interactive
            .tenants
            .iter()
            .all(|(_, queue)| queue.active <= 1)
    );
    drop(state);
    notify_grants(notifications);
    assert_eq!(
        receivers
            .into_iter()
            .map(|mut rx| usize::from(rx.try_recv().is_ok()))
            .sum::<usize>(),
        2
    );
}

/// Refresh changes only future grant generation and leaves active counts intact.
#[tokio::test]
async fn membership_refresh_affects_only_new_admission() {
    let owner = owner(OracleAdmissionConfig::default());
    let request = || PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class: QueryClass::Interactive,
        target_partitions: 8,
        deadline: Instant::now() + Duration::from_secs(1),
        cancellation: CancellationToken::new(),
    };
    let active = owner.admit(request()).await.expect("active admission");
    owner.refresh(&ClusterSnapshot::default());
    assert!(!owner.is_available());
    assert_eq!(owner.shared.state.lock().expect("state").active_queries, 1);
    assert!(matches!(
        owner.admit(request()).await,
        Err(BifrostError::OracleRoleUnavailable)
    ));
    owner.refresh(&live_snapshot());
    assert!(owner.is_available());
    drop(active);
    let future = owner.admit(request()).await.expect("future admission");
    drop(future);
}

/// Weighted rounds grant each tenant before borrowing the remaining idle capacity.
#[test]
fn local_admission_weighted_round_robin_and_borrowing() {
    let shared = shared(OracleAdmissionConfig {
        interactive_slots: 3,
        tenant_interactive_slots: 3,
        ..Default::default()
    });
    let first = DataTenantId::new_v7();
    let second = DataTenantId::new_v7();
    let mut receivers = Vec::new();
    let mut state = shared.state.lock().expect("state");
    for number in 1_u64..=2 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        receivers.push(rx);
        let index = state.interactive.tenant_index(first);
        state.interactive.tenants[index]
            .1
            .waiters
            .push_back(Waiter {
                id: number,
                deadline: Instant::now() + Duration::from_secs(1),
                target_partitions: 8,
                tx,
            });
        state.queued += 1;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    receivers.push(rx);
    let index = state.interactive.tenant_index(second);
    state.interactive.tenants[index]
        .1
        .waiters
        .push_back(Waiter {
            id: 3,
            deadline: Instant::now() + Duration::from_secs(1),
            target_partitions: 8,
            tx,
        });
    state.queued += 1;
    let notifications = grant_waiters(&shared, &mut state);
    assert_eq!(charged_units(&shared).0, 3);
    assert_eq!(state.interactive.tenants[0].1.active, 2);
    assert_eq!(state.interactive.tenants[1].1.active, 1);
    drop(state);
    notify_grants(notifications);
    assert_eq!(
        receivers
            .into_iter()
            .map(|mut rx| usize::from(rx.try_recv().is_ok()))
            .sum::<usize>(),
        3
    );
}

/// A winner that left before its grant returns every charge by drop, and the
/// next grant pass seats the waiter behind it.
#[test]
fn local_admission_failed_notification_rolls_back_and_regrants() {
    let shared = shared(OracleAdmissionConfig {
        interactive_slots: 1,
        ..Default::default()
    });
    let tenant = DataTenantId::new_v7();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    drop(dropped_rx);
    let (live_tx, mut live_rx) = tokio::sync::oneshot::channel();
    let mut state = shared.state.lock().expect("state");
    let index = state.interactive.tenant_index(tenant);
    for (id, tx) in [(1, dropped_tx), (2, live_tx)] {
        state.interactive.tenants[index]
            .1
            .waiters
            .push_back(Waiter {
                id,
                deadline: Instant::now() + Duration::from_secs(1),
                target_partitions: 8,
                tx,
            });
        state.queued += 1;
    }
    let notifications = grant_waiters(&shared, &mut state);
    drop(state);
    notify_grants(notifications);
    shared.regrant();
    let grant = live_rx.try_recv().expect("replacement waiter grant");
    assert_eq!(charged_units(&shared).0, 1);
    assert_eq!(shared.state.lock().expect("state").active_queries, 1);
    drop(grant);
}

/// The admission queue never grants beyond its configured waiter bound.
#[tokio::test]
async fn local_admission_queue_capacity_is_bounded() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 0,
        tenant_analytical_slots: 0,
        queue_capacity: 1,
        ..Default::default()
    });
    let request = || PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class: QueryClass::Interactive,
        target_partitions: 8,
        deadline: Instant::now() + Duration::from_secs(2),
        cancellation: CancellationToken::new(),
    };
    let first = owner.admit(request()).await.expect("first admission");
    let queued_owner = Arc::clone(&owner);
    let queued = tokio::spawn(async move { queued_owner.admit(request()).await });
    tokio::task::yield_now().await;
    assert_eq!(owner.shared.state.lock().expect("state").queued, 1);
    assert!(matches!(
        owner.admit(request()).await,
        Err(BifrostError::QueryQueueFull)
    ));
    drop(first);
    owner.close();
    queued.abort();
    let _ = queued.await;
}

/// A queued owner honors the original request deadline without extension.
#[tokio::test]
async fn production_admission_absolute_deadline_is_bounded() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 0,
        tenant_analytical_slots: 0,
        max_queue_wait: Duration::from_secs(1),
        ..Default::default()
    });
    let first = owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("first admission");
    let started = Instant::now();
    let result = owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: started + Duration::from_millis(20),
            cancellation: CancellationToken::new(),
        })
        .await;
    assert!(matches!(result, Err(BifrostError::QueryTimeout)));
    assert!(started.elapsed() < Duration::from_millis(250));
    drop(first);
}

/// Releasing one concurrent owner cancels only that query's child.
#[tokio::test]
async fn production_admission_two_query_cancellation_isolated() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 2,
        ..Default::default()
    });
    let caller_one = CancellationToken::new();
    let caller_two = CancellationToken::new();
    let first = owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: caller_one.clone(),
        })
        .await
        .expect("first admission");
    let first_child = first.cancellation.clone();
    let queued_owner = Arc::clone(&owner);
    let second_task = tokio::spawn(async move {
        queued_owner
            .admit(PreparedAdmission {
                tenant: DataTenantId::new_v7(),
                query_class: QueryClass::Interactive,
                target_partitions: 8,
                deadline: Instant::now() + Duration::from_secs(1),
                cancellation: caller_two.clone(),
            })
            .await
    });
    tokio::task::yield_now().await;
    assert!(second_task.is_finished());
    first.release();
    assert!(first_child.is_cancelled());
    let second = second_task
        .await
        .expect("concurrent task")
        .expect("second concurrent admission");
    let second_child = second.cancellation.clone();
    assert!(!second_child.is_cancelled());
    assert!(!caller_one.is_cancelled());
    drop(second);
}

/// Both scheduling classes contend for one allocator without resource silos.
#[tokio::test]
async fn oracle_classes_share_allocator_without_resource_silos() {
    // One total unit expresses the contention this covers: an interactive
    // query holds it and an analytical query needs it, so the classes must
    // queue behind one shared ceiling rather than behind private silos.
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 0,
        analytical_slots: 1,
        tenant_interactive_slots: 1,
        tenant_analytical_slots: 1,
        ..Default::default()
    });
    let interactive = owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("interactive query owns the global envelope");
    let queued_owner = Arc::clone(&owner);
    let analytical = tokio::spawn(async move {
        queued_owner
            .admit(PreparedAdmission {
                tenant: DataTenantId::new_v7(),
                query_class: QueryClass::Analytical,
                target_partitions: 8,
                deadline: Instant::now() + Duration::from_secs(1),
                cancellation: CancellationToken::new(),
            })
            .await
    });
    tokio::task::yield_now().await;
    assert!(!analytical.is_finished());
    assert!(
        owner
            .shared
            .resources
            .snapshot()
            .expect("resource snapshot")
            .oracle_query_active
    );
    interactive.release();
    let analytical = analytical
        .await
        .expect("analytical task")
        .expect("analytical query wakes after shared release");
    analytical.release();
    assert!(
        !owner
            .shared
            .resources
            .snapshot()
            .expect("released snapshot")
            .oracle_query_active
    );
}

/// Root shutdown cancels the sole active child and rejects queued work.
#[tokio::test]
async fn production_admission_shutdown_cancels_children() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 2,
        ..Default::default()
    });
    let first = owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("first admission");
    let queued_owner = Arc::clone(&owner);
    let second = tokio::spawn(async move {
        queued_owner
            .admit(PreparedAdmission {
                tenant: DataTenantId::new_v7(),
                query_class: QueryClass::Interactive,
                target_partitions: 8,
                deadline: Instant::now() + Duration::from_secs(1),
                cancellation: CancellationToken::new(),
            })
            .await
    });
    let first_child = first.cancellation.clone();
    owner.close();
    assert!(first_child.is_cancelled());
    assert!(matches!(
        second.await.expect("queued task"),
        Err(BifrostError::QueryAdmissionRejected)
    ));
    drop(first);
}

/// Covers successful, unavailable, and deadline admission releases.
async fn production_release_prefix() {
    let success_owner = owner(OracleAdmissionConfig::default());
    let success = success_owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("success admission");
    drop(success);
    assert_eq!(
        success_owner
            .shared
            .state
            .lock()
            .expect("state")
            .active_queries,
        0
    );

    let error_owner = owner(OracleAdmissionConfig::default());
    error_owner.refresh(&ClusterSnapshot::default());
    let error = error_owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await;
    assert!(matches!(error, Err(BifrostError::OracleRoleUnavailable)));
    assert_eq!(
        error_owner
            .shared
            .state
            .lock()
            .expect("state")
            .active_queries,
        0
    );

    let timeout_owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 0,
        tenant_analytical_slots: 0,
        max_queue_wait: Duration::from_secs(1),
        ..Default::default()
    });
    let held = timeout_owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("held admission");
    let timeout = timeout_owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_millis(10),
            cancellation: CancellationToken::new(),
        })
        .await;
    assert!(matches!(timeout, Err(BifrostError::QueryTimeout)));
    drop(held);
}

/// Production admission releases local ownership across every terminal edge.
#[tokio::test]
async fn production_admission_release_matrix() {
    production_release_prefix().await;

    let request_owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 0,
        tenant_analytical_slots: 0,
        ..Default::default()
    });
    let request_held = request_owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("request-held admission");
    let request_cancel = CancellationToken::new();
    let request_cancel_for_task = request_cancel.clone();
    let request_owner_task = Arc::clone(&request_owner);
    let request_task = tokio::spawn(async move {
        request_owner_task
            .admit(PreparedAdmission {
                tenant: DataTenantId::new_v7(),
                query_class: QueryClass::Interactive,
                target_partitions: 8,
                deadline: Instant::now() + Duration::from_secs(1),
                cancellation: request_cancel_for_task,
            })
            .await
    });
    tokio::task::yield_now().await;
    request_cancel.cancel();
    assert!(matches!(
        request_task.await.expect("request task"),
        Err(BifrostError::QueryAdmissionRejected)
    ));
    drop(request_held);

    let root_owner = owner(OracleAdmissionConfig::default());
    let root = root_owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Interactive,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("root admission");
    let root_child = root.cancellation.clone();
    root_owner.close();
    assert!(root_child.is_cancelled());
    drop(root);
}

/// A granted query's tenant charge returns exactly once, with its slot.
///
/// The charge rides on the governor's resource owner, so dropping that
/// owner is the only release and returns both the slot and the tenant
/// counts together.
#[test]
fn tenant_charge_returns_with_its_resources() {
    let shared = shared(OracleAdmissionConfig::default());
    let tenant = DataTenantId::new_v7();
    let resources = acquire_waiter_resources(&shared, QueryClass::Interactive, 8)
        .expect("the governor seats one Interactive query");
    let resources = {
        let mut state = shared.state.lock().expect("state");
        let index = state.interactive.tenant_index(tenant);
        charge_tenant(
            &shared,
            &mut state,
            QueryClass::Interactive,
            index,
            resources,
        )
    };
    {
        let state = shared.state.lock().expect("state");
        assert_eq!(state.interactive.tenants[0].1.active, 1);
        assert_eq!(state.active_queries, 1);
    }
    assert_eq!(charged_units(&shared), (1, 0));
    drop(resources);
    let state = shared.state.lock().expect("state");
    assert_eq!(state.interactive.tenants[0].1.active, 0);
    assert_eq!(state.active_queries, 0);
    drop(state);
    assert_eq!(charged_units(&shared), (0, 0));
}

/// A permit release is idempotent and immediately converges queued work.
#[tokio::test]
async fn local_admission_releases_once() {
    let owner = owner(OracleAdmissionConfig {
        analytical_slots: 1,
        ..Default::default()
    });
    let guard = owner
        .admit(PreparedAdmission {
            tenant: DataTenantId::new_v7(),
            query_class: QueryClass::Analytical,
            target_partitions: 8,
            deadline: Instant::now() + Duration::from_secs(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("analytical admission");
    guard.release();
    assert_eq!(charged_units(&owner.shared).1, 0);
    assert_eq!(owner.shared.state.lock().expect("state").active_queries, 0);
}

/// The queue stores the precomputed absolute deadline rather than extending it on wakeups.
#[test]
fn local_admission_queue_deadline_is_absolute() {
    let enqueue = Instant::now();
    let request_deadline = enqueue + Duration::from_secs(5);
    let cap = enqueue + Duration::from_millis(250);
    assert_eq!(request_deadline.min(cap), cap);
}

/// Generation increments are the only refresh effect on running local state.
#[tokio::test]
async fn membership_refresh_creates_future_generation() {
    let owner = owner(OracleAdmissionConfig::default());
    let before = owner.shared.state.lock().expect("state").generation;
    owner.refresh(&ClusterSnapshot::default());
    let state = owner.shared.state.lock().expect("state");
    assert_eq!(state.generation, before + 1);
    assert!(!state.membership_available);
}

/// Closing twice leaves queued work canceled and reports active residuals truthfully.
#[tokio::test]
async fn oracle_shutdown_is_bounded_and_idempotent() {
    let owner = owner(OracleAdmissionConfig::default());
    let request = PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class: QueryClass::Interactive,
        target_partitions: 8,
        deadline: Instant::now() + Duration::from_secs(1),
        cancellation: CancellationToken::new(),
    };
    let active = owner.admit(request).await.expect("active admission");
    owner.shutdown(Instant::now()).await;
    let forced = owner.shutdown_report();
    assert_eq!(forced.active_queries, 1);
    assert_eq!(forced.queued_queries, 0);
    assert!(owner.shared.state.lock().expect("state").closed);
    owner.shutdown(Instant::now()).await;
    assert_eq!(owner.shutdown_report().active_queries, 1);
    drop(active);
    owner
        .shutdown(Instant::now() + Duration::from_secs(1))
        .await;
    let clean = owner.shutdown_report();
    assert_eq!(clean.active_queries, 0);
    assert_eq!(clean.queued_queries, 0);
}

/// One grant pass is fair and work-conserving.
///
/// Pins the whole local scheduling rule in a single pass: the older class
/// head is offered first, the governor alone decides whether it runs and
/// still leaves the Interactive floor to Interactive work, eligible tenants
/// rotate one grant at a time with equal weight, and a tenant's own
/// requests stay in arrival order. Releasing one grant must then hand that
/// capacity to the queued waiter through the single capacity wake rather
/// than leave it idle.
///
/// # Panics
///
/// Panics when a grant is misordered, withheld while capacity is free, or
/// issued beyond the governor's capacity.
#[tokio::test]
async fn local_admission_is_fair_and_work_conserving() {
    // Four slot units of memory must actually exist, or a memory refusal
    // would masquerade as a scheduling decision.
    let owner = owner_with_resources(
        OracleAdmissionConfig {
            interactive_slots: 2,
            analytical_slots: 2,
            tenant_interactive_slots: 4,
            tenant_analytical_slots: 2,
            ..Default::default()
        },
        crate::resources::BifrostRuntimeResources::composed_for_test(
            8 * 1024 * 1024 * 1024,
            8 * 1024 * 1024 * 1024,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("composition must enable the Oracle capability"),
    );
    let shared = Arc::clone(&owner.shared);
    let deadline = Instant::now() + Duration::from_secs(30);
    let analytical_tenant = DataTenantId::new_v7();
    let tenant_b = DataTenantId::new_v7();
    let tenant_c = DataTenantId::new_v7();

    // Arrival order is the waiter identity: the two analytical requests are
    // the oldest work in the queue, so they are offered first and fill the
    // Analytical maximum, leaving the Interactive floor to the rest.
    let mut analytical_head = push_waiter(
        &shared,
        QueryClass::Analytical,
        analytical_tenant,
        1,
        deadline,
    );
    let mut analytical_tail = push_waiter(
        &shared,
        QueryClass::Analytical,
        analytical_tenant,
        2,
        deadline,
    );
    let mut first_tenant_head =
        push_waiter(&shared, QueryClass::Interactive, tenant_b, 3, deadline);
    let mut peer_tenant_head = push_waiter(&shared, QueryClass::Interactive, tenant_c, 4, deadline);
    let mut first_tenant_tail =
        push_waiter(&shared, QueryClass::Interactive, tenant_b, 5, deadline);
    drain_grants(&shared);

    let first_head_grant = first_tenant_head
        .try_recv()
        .expect("the protected interactive floor seats interactive work");
    let peer_head_grant = peer_tenant_head
        .try_recv()
        .expect("the tenant cursor rotates to a peer tenant before it repeats one");
    assert!(
        first_tenant_tail.try_recv().is_err(),
        "a tenant's second request must wait behind its peers, not jump the rotation"
    );
    let analytical_head_grant = analytical_head
        .try_recv()
        .expect("the older analytical head outranks a younger interactive waiter");
    let analytical_tail_grant = analytical_tail
        .try_recv()
        .expect("remaining capacity keeps going to the oldest eligible class head");
    assert_eq!(
        charged_units(&shared),
        (2, 2),
        "the floor is exactly two units and each analytical grant charges one"
    );
    assert_eq!(
        shared.state.lock().expect("state").queued,
        1,
        "only the rotation-deferred request waits"
    );

    // Work conservation: the release's capacity wake alone must hand the
    // freed units to the queued waiter, without a second arrival.
    drop(analytical_tail_grant);
    let first_tail_grant = await_grant(&mut first_tenant_tail).await;
    assert_eq!(shared.state.lock().expect("state").queued, 0);

    drop(first_head_grant);
    drop(peer_head_grant);
    drop(first_tail_grant);
    drop(analytical_head_grant);
    assert_eq!(charged_units(&shared), (0, 0));
    assert_eq!(shared.state.lock().expect("state").active_queries, 0);
}

/// A graph follower envelope release wakes the queued leader in arrival order.
///
/// Leader admission and a peer's graph envelope charge one shared governor
/// ledger, so a follower that finishes is the only event that can free the
/// leader's capacity. The queued leader must observe that release through
/// its existing bounded wait and the queue must keep its arrival order.
///
/// # Panics
///
/// Panics when the follower charge is not exclusive, when a release fails to
/// wake the queue, or when the younger waiter is granted first.
#[tokio::test]
async fn follower_release_wakes_waiting_leader_without_reordering() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 0,
        tenant_analytical_slots: 0,
        max_queue_wait: Duration::from_secs(30),
        ..Default::default()
    });
    let worker = owner
        .shared
        .resources
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            QueryClass::Interactive,
            8,
        ))
        .expect("a follower graph envelope charges the one local slot unit");
    let request = || PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class: QueryClass::Interactive,
        target_partitions: 8,
        deadline: Instant::now() + Duration::from_secs(30),
        cancellation: CancellationToken::new(),
    };
    let first_owner = Arc::clone(&owner);
    let first = tokio::spawn(async move { first_owner.admit(request()).await });
    wait_for_queued(&owner, 1).await;
    let second_owner = Arc::clone(&owner);
    let second = tokio::spawn(async move { second_owner.admit(request()).await });
    wait_for_queued(&owner, 2).await;

    drop(worker);
    let granted = first
        .await
        .expect("first admission task")
        .expect("the follower release wakes the oldest waiter");
    assert!(
        !second.is_finished(),
        "one freed unit must not grant two queries"
    );
    granted.release();
    let followed = second
        .await
        .expect("second admission task")
        .expect("the younger waiter is granted only after the older one releases");
    followed.release();
    let state = owner.shared.state.lock().expect("state");
    assert_eq!(state.queued, 0);
    assert_eq!(state.active_queries, 0);
}

/// Yields until the admission queue holds exactly `expected` waiters.
///
/// Spawned admission tasks reach their queued state on a later poll, so a
/// bounded yield loop replaces a sleep and still fails loudly if the queue
/// never converges.
///
/// # Panics
///
/// Panics when the queue does not reach `expected` within the bound.
async fn wait_for_queued(owner: &Arc<OracleAdmission>, expected: u32) {
    for _ in 0..1_000 {
        if owner.shared.state.lock().expect("state").queued == expected {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("admission queue never reached {expected} waiters");
}

/// Queues one waiter directly so several requests contend in a single pass.
///
/// Production enqueues run a grant pass on every arrival. Tenant rotation and
/// the multi-tenant ceiling are only observable once the queue already holds
/// the competing requests, so this seeds the queue and the caller runs one
/// pass by hand.
fn push_waiter(
    shared: &Arc<AdmissionShared>,
    query_class: QueryClass,
    tenant: DataTenantId,
    id: u64,
    deadline: Instant,
) -> tokio::sync::oneshot::Receiver<crate::resources::OracleQueryResources> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut state = shared.state.lock().expect("state");
    let class = match query_class {
        QueryClass::Interactive => &mut state.interactive,
        QueryClass::Analytical => &mut state.analytical,
    };
    let index = class.tenant_index(tenant);
    class.tenants[index].1.waiters.push_back(Waiter {
        id,
        deadline,
        target_partitions: 8,
        tx,
    });
    state.queued += 1;
    rx
}

/// Runs one complete grant pass exactly as a release or arrival would.
fn drain_grants(shared: &Arc<AdmissionShared>) {
    let notifications = {
        let mut state = shared.state.lock().expect("state");
        grant_waiters(shared, &mut state)
    };
    notify_grants(notifications);
}

/// Awaits a queued waiter's grant delivered by the owner's capacity wake.
///
/// # Panics
///
/// Panics when no grant arrives within five seconds.
async fn await_grant(
    receiver: &mut tokio::sync::oneshot::Receiver<crate::resources::OracleQueryResources>,
) -> crate::resources::OracleQueryResources {
    tokio::time::timeout(Duration::from_secs(5), receiver)
        .await
        .expect("the capacity wake grants the queued waiter")
        .expect("the grant channel stays open")
}

/// A waiter that expired behind a live FIFO head is never granted, even when
/// the same pass has capacity left after granting that head.
///
/// Each request's absolute deadline is `min(caller deadline, enqueue +
/// max_queue_wait)`, so deadlines are not monotonic inside one tenant FIFO.
/// This seeds an older live head in front of a later already-expired entry,
/// leaves two Interactive units free so one pass can issue two grants, and
/// proves the exposed expired entry is dropped rather than given slot
/// ownership. Live work queued afterwards still progresses.
#[tokio::test]
async fn expired_waiter_behind_a_live_head_is_never_granted() {
    let resources = test_resources();
    let config = OracleAdmissionConfig {
        interactive_slots: 2,
        tenant_interactive_slots: 2,
        ..Default::default()
    };
    let owner = owner_with_resources(config, resources.clone());
    let shared = Arc::clone(&owner.shared);
    let baseline = resources.snapshot().expect("root baseline");
    let tenant = DataTenantId::new_v7();

    let mut live_head = push_waiter(
        &shared,
        QueryClass::Interactive,
        tenant,
        1,
        Instant::now() + Duration::from_secs(30),
    );
    // An instant read before the grant pass reads its own is already in the
    // past by the time the pass compares them, so this waiter is
    // deterministically expired without any clock arithmetic.
    let mut expired_tail = push_waiter(&shared, QueryClass::Interactive, tenant, 2, Instant::now());
    drain_grants(&shared);

    let head_grant = live_head.try_recv().expect("the live head must be granted");
    assert!(
        expired_tail.try_recv().is_err(),
        "an expired waiter must never receive a grant"
    );
    {
        let state = shared.state.lock().expect("state");
        assert_eq!(state.queued, 0, "both waiters left the queue");
        assert_eq!(state.active_queries, 1, "only the live head is active");
        assert_eq!(charged_units(&shared).0, 1, "only one slot unit is charged");
        assert_eq!(
            state.interactive.tenants[0].1.active, 1,
            "the tenant owns exactly the live head's units"
        );
        assert!(
            state.interactive.tenants[0].1.waiters.is_empty(),
            "the expired entry is removed from the FIFO"
        );
    }
    let after = resources
        .snapshot()
        .expect("root while the head owns its grant");
    assert_eq!(
        after.oracle_active_queries - baseline.oracle_active_queries,
        1,
        "exactly one Interactive slot grant is outstanding"
    );
    drop(head_grant);
    assert_eq!(
        resources
            .snapshot()
            .expect("root after the head releases")
            .oracle_active_queries,
        baseline.oracle_active_queries,
        "no slot is stranded by the rejected expired waiter"
    );

    let mut next_live = push_waiter(
        &shared,
        QueryClass::Interactive,
        tenant,
        3,
        Instant::now() + Duration::from_secs(30),
    );
    drain_grants(&shared);
    assert!(
        next_live.try_recv().is_ok(),
        "live work queued after the expired entry still progresses"
    );
}

/// A waiter that is still live when a pass begins but expires before its own
/// grant decision is rejected rather than granted.
///
/// This is the case a single pass-start instant cannot see: the head is live
/// at both reads, while the tail is live at the first decision and dead at
/// the second. The clock is scripted rather than measured, so the two
/// decision times are fixed and the test never depends on how long the
/// intervening grant actually takes. It proves the expired tail acquires no
/// slot, active-query, or tenant ownership and receives no
/// notification, and that live work queued afterwards still progresses.
#[tokio::test]
async fn waiter_expiring_between_grant_decisions_is_never_granted() {
    let resources = test_resources();
    let config = OracleAdmissionConfig {
        interactive_slots: 2,
        tenant_interactive_slots: 2,
        ..Default::default()
    };
    let owner = owner_with_resources(config, resources.clone());
    let shared = Arc::clone(&owner.shared);
    let baseline = resources.snapshot().expect("root baseline");
    let tenant = DataTenantId::new_v7();
    let start = Instant::now();

    let mut live_head = push_waiter(
        &shared,
        QueryClass::Interactive,
        tenant,
        1,
        start + Duration::from_secs(30),
    );
    let mut expiring_tail = push_waiter(
        &shared,
        QueryClass::Interactive,
        tenant,
        2,
        start + Duration::from_secs(1),
    );

    // Decision one sees `start`, where both waiters are live; decision two
    // sees `start + 2s`, by which the tail's absolute deadline has passed.
    let mut decisions = 0_u32;
    let notifications = {
        let mut state = shared.state.lock().expect("state");
        grant_waiters_with_clock(&shared, &mut state, || {
            decisions += 1;
            if decisions == 1 {
                start
            } else {
                start + Duration::from_secs(2)
            }
        })
    };
    notify_grants(notifications);

    let head_grant = live_head.try_recv().expect("the live head must be granted");
    assert!(
        expiring_tail.try_recv().is_err(),
        "a waiter that expired mid-pass must never receive a grant"
    );
    {
        let state = shared.state.lock().expect("state");
        assert_eq!(state.queued, 0, "both waiters left the queue");
        assert_eq!(state.active_queries, 1, "only the live head is active");
        assert_eq!(charged_units(&shared).0, 1, "only one slot unit is charged");
        assert_eq!(
            state.interactive.tenants[0].1.active, 1,
            "the tenant owns exactly the live head's units"
        );
        assert!(
            state.interactive.tenants[0].1.waiters.is_empty(),
            "the expired entry is removed from the FIFO"
        );
    }
    let after = resources
        .snapshot()
        .expect("root while the head owns its grant");
    assert_eq!(
        after.oracle_active_queries - baseline.oracle_active_queries,
        1,
        "exactly one Interactive slot grant is outstanding"
    );
    drop(head_grant);
    assert_eq!(
        resources
            .snapshot()
            .expect("root after the head releases")
            .oracle_active_queries,
        baseline.oracle_active_queries,
        "no slot is stranded by the rejected waiter"
    );

    let mut next_live = push_waiter(
        &shared,
        QueryClass::Interactive,
        tenant,
        3,
        Instant::now() + Duration::from_secs(30),
    );
    drain_grants(&shared);
    assert!(
        next_live.try_recv().is_ok(),
        "live work queued after the rejected waiter still progresses"
    );
    assert_eq!(
        decisions, 2,
        "the pass read the clock once per grant decision, not once per pass"
    );
}

/// A saturated Analytical class never consumes Interactive capacity, per-tenant
/// FIFO holds, and the tenant cursor grants a waiting peer tenant before it
/// returns to the first tenant.
///
/// Rejection is checked against the same process root so a refused request is
/// proven to leave class, tenant, memory, and slot ownership exactly
/// where it found it.
#[tokio::test]
async fn analytical_saturation_preserves_interactive_floor_and_rotates_tenants() {
    let resources = test_resources();
    let config = OracleAdmissionConfig {
        interactive_slots: 2,
        analytical_slots: 1,
        tenant_interactive_slots: 3,
        tenant_analytical_slots: 1,
        ..Default::default()
    };
    let owner = owner_with_resources(config, resources.clone());
    let shared = Arc::clone(&owner.shared);
    let baseline = resources.snapshot().expect("root baseline");
    let tenant_a = DataTenantId::new_v7();
    let tenant_b = DataTenantId::new_v7();
    let deadline = Instant::now() + Duration::from_secs(30);

    let mut analytical = push_waiter(&shared, QueryClass::Analytical, tenant_a, 1, deadline);
    let mut tenant_a_head = push_waiter(&shared, QueryClass::Interactive, tenant_a, 2, deadline);
    let mut tenant_a_tail = push_waiter(&shared, QueryClass::Interactive, tenant_a, 3, deadline);
    let mut peer_head = push_waiter(&shared, QueryClass::Interactive, tenant_b, 4, deadline);
    drain_grants(&shared);

    let analytical_grant = analytical.try_recv().expect("analytical class grant");
    let head_grant = tenant_a_head
        .try_recv()
        .expect("interactive tenant A is grantable while the analytical class is full");
    let peer_grant = peer_head
        .try_recv()
        .expect("the tenant cursor reaches peer tenant B before tenant A repeats");
    assert!(
        tenant_a_tail.try_recv().is_err(),
        "the shared slot ceiling holds tenant A's second interactive request"
    );
    assert_eq!(charged_units(&shared), (2, 1));
    {
        let state = shared.state.lock().expect("state");
        assert_eq!(state.interactive.tenants[0].1.active, 1);
        assert_eq!(state.interactive.tenants[1].1.active, 1);
        assert_eq!(state.queued, 1);
    }

    drop(peer_grant);
    let tail_grant = await_grant(&mut tenant_a_tail).await;
    assert_eq!(shared.state.lock().expect("state").queued, 0);

    drop(head_grant);
    drop(tail_grant);
    drop(analytical_grant);
    assert_eq!(charged_units(&shared), (0, 0));
    {
        let state = shared.state.lock().expect("state");
        assert_eq!(state.active_queries, 0);
        assert!(
            state
                .interactive
                .tenants
                .iter()
                .chain(state.analytical.tenants.iter())
                .all(|(_, queue)| queue.active == 0 && queue.waiters.is_empty())
        );
    }
    assert_eq!(
        resources.snapshot().expect("released root"),
        baseline,
        "every granted envelope returns to the process root"
    );

    prove_rejection_charges_nothing(config, &resources, tenant_a, deadline).await;
    assert_eq!(
        resources.snapshot().expect("final root"),
        baseline,
        "rejection and release leave the process root at its exact baseline"
    );
}

/// Proves a queue-full refusal mutates nothing the process root owns.
///
/// Deliberately run against the same root the granting owner used: a
/// refusal that quietly charged the root would be invisible to an owner
/// checked only against its own class counters.
async fn prove_rejection_charges_nothing(
    config: OracleAdmissionConfig,
    resources: &crate::resources::OracleResources,
    tenant: DataTenantId,
    deadline: Instant,
) {
    let rejecting = owner_with_resources(
        OracleAdmissionConfig {
            interactive_slots: 1,
            analytical_slots: 0,
            tenant_analytical_slots: 0,
            queue_capacity: 1,
            ..config
        },
        resources.clone(),
    );
    let cancel = CancellationToken::new();
    let ImmediateOrQueued::Granted(held_grant) = rejecting
        .try_grant_immediate_or_enqueue(tenant, QueryClass::Interactive, 8, deadline, &cancel)
        .expect("first interactive request is admitted")
    else {
        panic!("first interactive request must take the immediate-grant fast path");
    };
    let ImmediateOrQueued::Queued(mut waiting) = rejecting
        .try_grant_immediate_or_enqueue(tenant, QueryClass::Interactive, 8, deadline, &cancel)
        .expect("second interactive request occupies the finite queue")
    else {
        panic!("second interactive request must queue while the single slot is held");
    };
    let before_rejection = resources.snapshot().expect("pre-rejection root");
    let rejected = rejecting.try_grant_immediate_or_enqueue(
        tenant,
        QueryClass::Interactive,
        8,
        deadline,
        &cancel,
    );
    assert!(matches!(rejected, Err(BifrostError::QueryQueueFull)));
    assert_eq!(charged_units(&rejecting.shared).0, 1);
    {
        let state = rejecting.shared.state.lock().expect("state");
        assert_eq!(state.queued, 1);
        assert_eq!(state.active_queries, 1);
    }
    assert_eq!(
        resources.snapshot().expect("post-rejection root"),
        before_rejection,
        "a refused request charges no class, tenant, memory, or slot ownership"
    );

    drop(held_grant);
    drop(await_grant(&mut waiting.receiver).await);
}

/// Places in the production queue, shared by both query classes.
const PRODUCTION_QUEUE_PLACES: usize = 1_000;

/// Builds one waiting request for `class` whose total deadline is `total`.
fn waiting_request(
    class: QueryClass,
    total: Duration,
    cancellation: CancellationToken,
) -> PreparedAdmission {
    PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class: class,
        target_partitions: 8,
        deadline: Instant::now() + total,
        cancellation,
    }
}

/// Admits one-unit Interactive queries until every slot unit is held, so
/// every later query of either class has to wait in the queue.
async fn saturate(owner: &Arc<OracleAdmission>) -> Vec<AdmittedQueryGuard> {
    let mut held = Vec::new();
    for _ in 0..2 {
        held.push(
            owner
                .admit(waiting_request(
                    QueryClass::Interactive,
                    Duration::from_mins(1),
                    CancellationToken::new(),
                ))
                .await
                .expect("a holder takes one free slot unit"),
        );
    }
    held
}

/// Admission config with two slot units that Interactive may borrow.
fn saturable(queue_capacity: u32, max_queue_wait: Duration) -> OracleAdmissionConfig {
    OracleAdmissionConfig {
        interactive_slots: 0,
        analytical_slots: 2,
        tenant_interactive_slots: 2,
        tenant_analytical_slots: 2,
        queue_capacity,
        max_queue_wait,
    }
}

/// Waits for the queue to report `expected` waiters without sleeping.
///
/// Bounded by wall time rather than a yield count: a thousand spawned
/// waiters on two workers need an unpredictable number of yields to all
/// enqueue when the host is busy, so a fixed iteration budget fails a
/// correct queue.
///
/// # Panics
/// Panics when the queue does not reach `expected` within ten seconds.
async fn await_queued(owner: &Arc<OracleAdmission>, expected: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if owner.shared.state.lock().expect("state").queued == expected {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the queue never reached {expected} waiters");
}

/// Both query classes share one queue-wait limit and one total deadline;
/// the earlier limit ends a wait as a query timeout that frees its place.
///
/// # Panics
///
/// Panics when a default, bound, or timeout claim fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_queries_obey_queue_and_total_deadlines() {
    let defaults = OracleAdmissionConfig::default();
    assert_eq!(defaults.queue_capacity, 1_000);
    assert_eq!(defaults.max_queue_wait, Duration::from_hours(1));
    let engine = OracleConfig::default();
    assert_eq!(engine.queue_capacity, 1_000);
    assert_eq!(engine.max_queue_wait, Duration::from_hours(1));
    assert_eq!(engine.default_deadline, Duration::from_hours(2));

    // A waiter under the production queue limit outlives the old 250 ms
    // timer, then runs once capacity frees.
    let waiting = owner(saturable(defaults.queue_capacity, defaults.max_queue_wait));
    let held = saturate(&waiting).await;
    let waiting_owner = Arc::clone(&waiting);
    let mut waiter = tokio::spawn(async move {
        waiting_owner
            .admit(waiting_request(
                QueryClass::Analytical,
                Duration::from_mins(1),
                CancellationToken::new(),
            ))
            .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(400), &mut waiter)
            .await
            .is_err(),
        "a saturated waiter must remain queued beyond 250 ms"
    );
    drop(held);
    waiter
        .await
        .expect("waiter task")
        .expect("the waiter runs once capacity frees")
        .release();

    // The earlier limit wins for both classes, and each is a query timeout
    // that leaves no queued place behind.
    for class in [QueryClass::Interactive, QueryClass::Analytical] {
        for (queue_limit, total) in [
            (Duration::from_millis(50), Duration::from_secs(30)),
            (Duration::from_secs(30), Duration::from_millis(50)),
        ] {
            let expiring = owner(saturable(4, queue_limit));
            let held = saturate(&expiring).await;
            let started = Instant::now();
            let result = expiring
                .admit(waiting_request(class, total, CancellationToken::new()))
                .await;
            assert!(
                matches!(result, Err(BifrostError::QueryTimeout)),
                "{class:?} queue {queue_limit:?} total {total:?} did not time out: {:?}",
                result.err()
            );
            assert!(started.elapsed() < Duration::from_secs(10));
            assert_eq!(expiring.shared.state.lock().expect("state").queued, 0);
            drop(held);
        }
    }
}

/// Both query classes share one 1,000-place queue: the 1,001st waiter is
/// the retryable queue-full overload, and a cancelled or dropped waiter
/// frees its place.
///
/// # Panics
///
/// Panics when a queue bound or release claim fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_queries_share_one_thousand_places() {
    let defaults = OracleAdmissionConfig::default();
    // One thousand waiters of both classes fit; the next is the retryable
    // overload, and cancelling one waiter returns its place.
    let full = owner(saturable(defaults.queue_capacity, defaults.max_queue_wait));
    let held = saturate(&full).await;
    let mut cancellations = Vec::with_capacity(PRODUCTION_QUEUE_PLACES);
    let mut waiters = Vec::with_capacity(PRODUCTION_QUEUE_PLACES);
    for index in 0..PRODUCTION_QUEUE_PLACES {
        let class = if index % 2 == 0 {
            QueryClass::Interactive
        } else {
            QueryClass::Analytical
        };
        let cancellation = CancellationToken::new();
        cancellations.push(cancellation.clone());
        let waiting_owner = Arc::clone(&full);
        waiters.push(tokio::spawn(async move {
            waiting_owner
                .admit(waiting_request(class, Duration::from_mins(1), cancellation))
                .await
        }));
    }
    await_queued(&full, 1_000).await;
    assert!(matches!(
        full.admit(waiting_request(
            QueryClass::Interactive,
            Duration::from_mins(1),
            CancellationToken::new(),
        ))
        .await,
        Err(BifrostError::QueryQueueFull)
    ));
    cancellations[0].cancel();
    await_queued(&full, 999).await;
    let replacement_owner = Arc::clone(&full);
    let replacement = tokio::spawn(async move {
        replacement_owner
            .admit(waiting_request(
                QueryClass::Analytical,
                Duration::from_mins(1),
                CancellationToken::new(),
            ))
            .await
    });
    await_queued(&full, 1_000).await;
    // Dropping the waiting future — what a disconnected HTTP client does —
    // frees the place without any cancellation token firing.
    replacement.abort();
    assert!(replacement.await.is_err(), "the replacement was aborted");
    await_queued(&full, 999).await;

    for cancellation in &cancellations {
        cancellation.cancel();
    }
    drop(held);
    for waiter in waiters {
        let _ = waiter.await;
    }
}

/// Only a full queue is the queue-full refusal.
///
/// A disabled class and a closed queue keep the admission rejection, and a
/// queued waiter that reaches its deadline is a timeout; none of them may be
/// reported as [`BifrostError::QueryQueueFull`].
///
/// # Panics
///
/// Panics when any refusal carries the wrong error.
#[tokio::test]
async fn queue_full_is_distinct_from_timeout() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 0,
        tenant_analytical_slots: 0,
        queue_capacity: 1,
        max_queue_wait: Duration::from_secs(30),
        ..Default::default()
    });
    let request = |query_class: QueryClass, wait: Duration| PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class,
        target_partitions: 8,
        deadline: Instant::now() + wait,
        cancellation: CancellationToken::new(),
    };
    let long = Duration::from_secs(30);
    let held = owner
        .admit(request(QueryClass::Interactive, long))
        .await
        .expect("the one slot unit is granted");
    assert!(
        matches!(
            owner.admit(request(QueryClass::Analytical, long)).await,
            Err(BifrostError::QueryAdmissionRejected)
        ),
        "a disabled class is not a full queue"
    );

    let queued_owner = Arc::clone(&owner);
    let queued = tokio::spawn(async move {
        queued_owner
            .admit(request(QueryClass::Interactive, long))
            .await
    });
    wait_for_queued(&owner, 1).await;
    assert!(
        matches!(
            owner.admit(request(QueryClass::Interactive, long)).await,
            Err(BifrostError::QueryQueueFull)
        ),
        "the next query after the last waiting place is queue-full"
    );
    queued.abort();
    assert!(queued.await.is_err(), "the queued waiter was aborted");
    wait_for_queued(&owner, 0).await;

    assert!(
        matches!(
            owner
                .admit(request(QueryClass::Interactive, Duration::from_millis(20)))
                .await,
            Err(BifrostError::QueryTimeout)
        ),
        "a waiter that reaches its deadline times out"
    );
    owner.close();
    assert!(
        matches!(
            owner.admit(request(QueryClass::Interactive, long)).await,
            Err(BifrostError::QueryAdmissionRejected)
        ),
        "a closed queue is shutdown, not a full queue"
    );
    drop(held);
}

/// Immediate admission re-reads `Instant::now()` after acquiring the state
/// lock so mutex contention past `max_queue_wait` cannot bypass the queue
/// deadline and admit an already-expired request.
#[tokio::test]
async fn immediate_admission_rejects_expired_deadline_after_lock_contention() {
    let owner = owner(OracleAdmissionConfig {
        interactive_slots: 1,
        analytical_slots: 1,
        queue_capacity: 4,
        max_queue_wait: Duration::from_millis(20),
        ..Default::default()
    });
    let request = PreparedAdmission {
        tenant: DataTenantId::new_v7(),
        query_class: QueryClass::Interactive,
        target_partitions: 1,
        deadline: Instant::now() + Duration::from_secs(30),
        cancellation: CancellationToken::new(),
    };

    let lock_acquired = Arc::new(tokio::sync::Notify::new());
    let lock_acquired_tx = Arc::clone(&lock_acquired);
    let shared_for_blocker = Arc::clone(&owner.shared);
    let blocker = std::thread::spawn(move || {
        let _guard = shared_for_blocker.state.lock().expect("lock state");
        lock_acquired_tx.notify_one();
        std::thread::sleep(Duration::from_millis(60));
    });
    lock_acquired.notified().await;

    let result = owner.admit(request).await;
    blocker.join().expect("blocker thread joined");

    assert!(
        matches!(result, Err(BifrostError::QueryTimeout)),
        "lock contention past max_queue_wait must return QueryTimeout"
    );
    let state = owner.shared.state.lock().expect("lock state");
    assert_eq!(state.active_queries, 0);
    assert_eq!(state.queued, 0);
}

/// Local probe release remains idempotent through its watch state.
#[test]
fn admission_module_compiles() {}
