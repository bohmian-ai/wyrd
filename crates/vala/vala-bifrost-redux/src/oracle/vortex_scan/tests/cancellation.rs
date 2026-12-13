/// R3 proof for FIND-R12-04: real query-attempt cancellation propagates to
/// waiters blocked in segment, dictionary, and prepared-index single-flight
/// preparation across V2, V1, and follower bindings without starting
/// duplicate work, while surviving attempts receive the leader's result and
/// leader errors/panics wake waiters cleanly for subsequent retries.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn r3_query_attempt_cancel_reaches_preparation_waiters() {
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    /// Test stage authority accepting the fixture tenant's signed stage
    /// claims so registered follower execution routes through production
    /// [`AnalyticalStageIngress`] and [`AnalyticalSessionBuilder`] binding.
    struct AllowFixtureStageAuthority {
        /// Authorized fixture tenant embedded in issued stage ticket claims.
        tenant: DataTenantId,
    }
    #[async_trait]
    impl super::super::peer::OracleStageAuthority for AllowFixtureStageAuthority {
        async fn authorize_stage(
            &self,
            _context: &wyrd_spec::vala::api::PeerContext,
            binding: &super::super::peer::StageBinding,
            body: &[u8],
            now: chrono::DateTime<chrono::Utc>,
        ) -> Result<super::super::peer::AuthorizedStage, super::super::peer::PeerSecurityError>
        {
            let claims = super::super::peer::StageTicketClaims::for_binding(
                binding,
                super::super::peer::stage_body_digest(body)
                    .map_err(|_| super::super::peer::PeerSecurityError::Claims)?,
                (now + chrono::Duration::hours(1)).timestamp_millis(),
                0,
                Vec::new(),
            );
            Ok(super::super::peer::AuthorizedStage {
                claims,
                tenant_id: self.tenant,
            })
        }
    }

    /// Ensures an armed [`TestFlightPause`] is always released on unwind so
    /// blocked leader threads cannot stall Tokio runtime teardown on test failure.
    struct PauseGuard(
        /// Armed flight pause released on drop.
        Arc<crate::storage::file_cache::TestFlightPause>,
    );
    impl Drop for PauseGuard {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");

    let batch = large_batch(20_000);
    let file_bytes = {
        let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            "test-r3-cancel-waiters",
            crate::vortex::VortexWriterOptions {
                two_layer_compact: true,
                ..crate::vortex::VortexWriterOptions::default()
            },
        )
        .expect("open cancel writer");
        writer.write(&batch).expect("write cancel batch");
        Bytes::from(
            writer
                .finish(*FIXTURE_TENANT, None)
                .expect("finish cancel")
                .2,
        )
    };
    let path = Path::from("tenant/r3_cancel_waiters.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.clone().into())
        .await
        .expect("put cancel test file");

    let oracle_resources = crate::resources::BifrostRuntimeResources::composed_for_test(
        4 << 30,
        1 << 30,
        [crate::resources::BifrostRole::Oracle],
    )
    .oracle()
    .expect("oracle resources");
    let node_id = wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7());
    let local_role = crate::cluster::RegisteredRole {
        key: wyrd_spec::vala::api::ClusterNodeKey {
            node_id,
            role: wyrd_spec::vala::api::ClusterRole::Oracle,
        },
        fencing_token: 1,
        capabilities: wyrd_spec::vala::api::ClusterCapabilities::OracleV1(
            wyrd_spec::vala::api::OracleCapabilitiesV1 {
                storage_protocol_version: 1,
                cpu_cores: 4.0,
                memory_budget_bytes: 512 * 1024 * 1024,
                cpu_cores_per_slot: 1.0,
                memory_bytes_per_slot: 128 * 1024 * 1024,
                raw_slots: 4,
                usable_slots: 4,
                supported_classes: vec![
                    crate::oracle::QueryClass::Interactive,
                    crate::oracle::QueryClass::Analytical,
                ],
                max_workers_per_query: 4,
            },
        ),
    };
    let admission = Arc::new(
        super::super::admission::OracleAdmission::with_config(
            local_role.clone(),
            true,
            super::super::admission::OracleAdmissionConfig::from(&super::super::OracleConfig {
                tenant_interactive_slots: 8,
                tenant_analytical_slots: 8,
                ..super::super::OracleConfig::default()
            }),
            oracle_resources.clone(),
        )
        .expect("oracle admission"),
    );
    let reservations = Arc::new(super::super::dispatcher::ReservationRegistry::new(64, 64));
    let audit_sink: Arc<dyn super::super::OracleAudit> =
        Arc::new(super::super::AcceptingOracleAudit);

    let stage_authority = Arc::new(AllowFixtureStageAuthority {
        tenant: *FIXTURE_TENANT,
    });
    let follower_supervisor = Arc::new(super::super::analytical::AnalyticalSupervisor::new());
    let follower_egress = Arc::new(super::super::analytical::AnalyticalStageEgress::new(
        node_id,
        1,
        chrono::Duration::seconds(30),
        super::super::dispatcher::BifrostPeerTls::unreachable_for_test(),
    ));
    let follower_ingress = super::super::analytical::AnalyticalStageIngress::new(
        super::super::analytical::AnalyticalStageIngressConfig {
            node_id,
            oracle_fence: 1,
            authority: Arc::clone(&stage_authority)
                as Arc<dyn super::super::peer::OracleStageAuthority>,
            supervisor: Arc::clone(&follower_supervisor),
            reservations: Arc::clone(&reservations),
            egress: Arc::clone(&follower_egress),
            objects: Arc::clone(&warehouse),
            workloads: oracle_resources.workloads().clone(),
        },
    );

    let make_auth_context = || {
        let mut perms = wyrd_runtime::PermissionSet::default();
        perms.insert(wyrd_runtime::Permission::bifrost_query_read());
        super::super::AuthorizedQueryContext::try_new(
            wyrd_runtime::Principal::new(
                wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
                wyrd_runtime::PrincipalKind::User,
                *FIXTURE_TENANT,
                perms,
            ),
            *FIXTURE_TENANT,
            wyrd_spec::request_id::RequestId::now_v7(),
            None,
            wyrd_spec::vala::api::AuthMethod::Internal,
            wyrd_runtime::Permission::bifrost_query_read(),
        )
        .expect("authorized query context")
    };

    let fixture_cut = Arc::new(crate::catalog::PinnedSealedTable {
        binding: crate::catalog::TenantTableBinding::resolve((
            *FIXTURE_TENANT,
            crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans"),
        ))
        .expect("binding"),
        table_uid: crate::catalog::TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes()),
        iceberg_table: super::super::exec::tests::projection_fixture_table(),
        snapshot_id: Some(1),
        snapshot_digest: "r4-snap".to_owned(),
        iceberg_file_paths: Arc::new(std::collections::BTreeSet::new()),
        iceberg_files: Arc::new(Vec::new()),
        cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
        hot_files: Vec::new(),
        hot_manifest_digest: "r4-hot".to_owned(),
        estimated_bytes: 0,
        publication_revisions: HashMap::new(),
    });

    let spawn_scan_attempt = |scan_v2: bool, follower: bool| {
        let warehouse = Arc::clone(&warehouse);
        let admission = Arc::clone(&admission);
        let audit_sink = Arc::clone(&audit_sink);
        let fixture_cut = Arc::clone(&fixture_cut);
        let oracle_resources = oracle_resources.clone();
        let follower_ingress = Arc::clone(&follower_ingress);
        let reservations = Arc::clone(&reservations);
        let schema = batch.schema();
        let path_str = path.to_string();
        let size = file_bytes.len();
        let attempt_cancel_tx = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
        let attempt_cancel_rx = Arc::clone(&attempt_cancel_tx);
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_tx = Arc::clone(&ready);
        let handle = tokio::spawn(async move {
            let source: Arc<dyn FileSource> = if follower {
                let mut opts = vortex_datafusion::VortexTableOptions::default();
                opts.scan_v2 = scan_v2;
                Arc::new(
                    VortexSource::new(
                        TableSchema::from(Arc::clone(&schema)),
                        oracle_vortex_session(),
                    )
                    .with_options(opts)
                    .with_projection_pushdown(true),
                )
            } else {
                let mut opts = vortex_datafusion::VortexTableOptions::default();
                opts.scan_v2 = scan_v2;
                let src = VortexSource::new(
                    TableSchema::from(Arc::clone(&schema)),
                    oracle_vortex_session(),
                )
                .with_options(opts)
                .with_projection_pushdown(true);
                tenant_reads(
                    src,
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    *FIXTURE_TENANT,
                    true,
                )
            };
            let plan = super::super::exec::hot_file_scan(
                source,
                vec![super::super::exec::HotFileSource {
                    location: path_str,
                    size_bytes: size,
                    row_count: Some(20_000),
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                }],
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                &schema,
                None,
                &Arc::new(crate::resources::OracleSessionShape::for_test().config_options()),
                None,
            )
            .expect("plan scan");

            let now = chrono::Utc::now();
            let wall_deadline = now + chrono::Duration::hours(1);
            let deadline = std::time::Instant::now() + Duration::from_secs(3600);
            if follower {
                use futures_util::StreamExt as _;

                // Register a real follower reservation + authorize graph via
                // `AnalyticalStageIngress`, then execute through the follower `Worker`
                // which invokes the registered `AnalyticalSessionBuilder` +
                // `TenantWarehouseReads` `WorkerPlanRewriteHandler`.
                let query_id = super::super::QueryId::new(uuid::Uuid::now_v7());
                let df_query_id = uuid::Uuid::now_v7();
                let graph_key = super::super::analytical::AnalyticalGraphKey {
                    public_query_id: super::super::analytical::PublicQueryId::from_uuid(
                        query_id.as_uuid(),
                    ),
                    datafusion_query_id: super::super::analytical::DataFusionQueryId::from_uuid(
                        df_query_id,
                    ),
                };
                let envelope = oracle_resources
                    .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                        crate::oracle::QueryClass::Analytical,
                        1,
                    ))
                    .expect("follower envelope");
                let held = reservations
                    .hold(
                        &wyrd_spec::vala::api::ReserveNodeSlotsRequest {
                            query_id,
                            leader_node_id: node_id,
                            leader_fencing_token: 1,
                            expires_at: wall_deadline,
                            graph: wyrd_spec::vala::api::AnalyticalGraphRef {
                                public_query_id: query_id.as_uuid(),
                                datafusion_query_id: df_query_id,
                            },
                        },
                        now,
                        Box::new(envelope),
                    )
                    .expect("hold follower grant");
                let res_id_str = held.reservation().reservation_id.as_uuid().to_string();
                let wire_identity = super::super::analytical_transport::StageWireIdentity {
                    source_node_id: node_id,
                    source_fence: 1,
                    tenant_id: *FIXTURE_TENANT,
                    graph: graph_key,
                    snapshot_digest: "r4-snap".to_owned(),
                    stage_id: 0,
                    task_id: Some(0),
                    attempt: 0,
                    reservation_id: res_id_str,
                    permission_digest: "r4-perms".to_owned(),
                };
                let mut headers = http::HeaderMap::new();
                wire_identity
                    .write(&mut headers)
                    .expect("encode wire identity");
                let binding = wire_identity.to_binding(
                    super::super::peer::StageOperationV1::SetPlan,
                    node_id,
                    1,
                );
                let body = b"r4-cancel-stage";
                let claims = super::super::peer::StageTicketClaims::for_binding(
                    &binding,
                    super::super::peer::stage_body_digest(body).expect("body digest"),
                    wall_deadline.timestamp_millis(),
                    0,
                    Vec::new(),
                );
                let peer_ctx = claims
                    .to_context(super::super::peer::StageOperationV1::SetPlan)
                    .expect("peer context");
                super::super::analytical_transport::write_context(&mut headers, &peer_ctx)
                    .expect("write peer context");
                let _ = follower_ingress
                    .authorize_stage_message(
                        super::super::peer::StageOperationV1::SetPlan,
                        &headers,
                        body,
                        now,
                    )
                    .await
                    .expect("authorize follower graph");
                let worker = follower_ingress
                    .graph_worker(&graph_key)
                    .expect("graph_worker ok")
                    .expect("follower worker present");
                let task_key = datafusion_distributed::TaskKey {
                    query_id: df_query_id,
                    stage_id: 0,
                    task_number: 0,
                };
                let set_plan_req = datafusion_distributed::SetPlanRequest {
                    task_key,
                    task_count: 1,
                    plan: datafusion_distributed::MaybeEncoded::Decoded(plan),
                    work_unit_feed_declarations: Vec::new(),
                    target_worker_url: url::Url::parse("http://follower.invalid").expect("url"),
                    query_start_time_ns: 0,
                };
                let _metrics_stream = worker
                    .coordinator_channel(
                        headers,
                        set_plan_req,
                        futures_util::stream::pending().boxed(),
                    )
                    .await
                    .expect("follower coordinator_channel sets and rewrites plan");
                // Dropping `held` settles the follower graph through the real
                // `AnalyticalStageIngress` settlement driver, cancelling its token.
                let cancel_trigger = CancellationToken::new();
                let cancel_watcher = cancel_trigger.clone();
                tokio::spawn(async move {
                    cancel_watcher.cancelled().await;
                    drop(held);
                });
                *attempt_cancel_tx.lock().expect("lock") = Some(cancel_trigger);
                ready_tx.notify_one();
                let (streams, _task_ctx) = worker
                    .execute_task(datafusion_distributed::ExecuteTaskRequest {
                        task_key,
                        target_partition_start: 0,
                        target_partition_end: 1,
                        producer_head: datafusion_distributed::ProducerHead::None,
                    })
                    .await?;
                let mut out = Vec::new();
                for mut s in streams {
                    while let Some(item) = s.next().await {
                        out.push(item?);
                    }
                }
                Ok(out)
            } else {
                // Production leader path: admit via `OracleAdmission`, bind via `audit_and_bind_with`.
                let attempt_id = super::super::QueryId::new(uuid::Uuid::now_v7());
                let context = make_auth_context();
                let admitted = admission
                    .admit_for_attempt(
                        super::super::admission::PreparedAdmission {
                            tenant: *FIXTURE_TENANT,
                            query_class: crate::oracle::QueryClass::Analytical,
                            target_partitions: 1,
                            deadline,
                            cancellation: CancellationToken::new(),
                        },
                        attempt_id,
                    )
                    .await
                    .expect("admit leader query");
                let cancel_token = admitted.cancellation.clone();
                *attempt_cancel_tx.lock().expect("lock") = Some(cancel_token);
                ready_tx.notify_one();
                let config = crate::resources::OracleSessionShape::for_test()
                    .session_config()
                    .with_extension(Arc::new(super::super::OracleExecutionLock::new()));
                let retained = super::super::RetainedPhysicalPlan {
                    config,
                    root: plan,
                    analyze: false,
                    live_listing_lost: false,
                };
                let profile = super::super::profile::QueryProfile::disabled_shared();
                let request = wyrd_spec::vala::api::BifrostQueryRequest {
                    sql: "SELECT * FROM t".to_owned(),
                    params: Vec::new(),
                    deadline_ms: None,
                };
                let perm_digest = super::super::audit_digest("r4-cancel").expect("audit digest");
                let _lock = super::super::audit_and_bind_with(
                    audit_sink.as_ref(),
                    super::super::CutAuditInput {
                        context: &context,
                        request: &request,
                        cuts: std::slice::from_ref(fixture_cut.as_ref()),
                        permission_digest: &perm_digest,
                        query_class: crate::oracle::QueryClass::Interactive,
                        oracle_count: 1,
                        deadline,
                        admitted: &admitted,
                    },
                    &retained,
                    wall_deadline,
                    None,
                    &profile,
                )
                .expect("production audit_and_bind_with succeeds");
                let exec = admitted.execution().expect("admitted execution");
                let task_ctx = Arc::new(datafusion::execution::TaskContext::new(
                    None,
                    "r4-leader".to_owned(),
                    retained.config,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    Arc::clone(exec.runtime()),
                ));
                let res = datafusion::physical_plan::collect(retained.root, task_ctx).await;
                admitted.release();
                res
            }
        });
        (handle, attempt_cancel_rx, ready)
    };

    // 1. Prepared-index single-flight wait on real opener (`validate_file` / `ensure_prepared_index`).
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let idx_pause = crate::storage::file_cache::TestFlightPause::new();
    let _idx_guard = PauseGuard(Arc::clone(&idx_pause));
    file_cache.set_prepared_index_pause(Some(Arc::clone(&idx_pause)));

    let (leader, _leader_cancel, _leader_ready) = spawn_scan_attempt(true, false);
    tokio::time::timeout(Duration::from_secs(3), idx_pause.wait_leader_entered())
        .await
        .expect("idx leader must enter prepared_indexes pause");

    let (cancelled, cancelled_token_cell, cancelled_ready) = spawn_scan_attempt(true, true);
    let (survivor, _surv_cancel, _surv_ready) = spawn_scan_attempt(true, false);
    tokio::time::timeout(Duration::from_secs(2), idx_pause.wait_for_waiters(2))
        .await
        .expect("both followers must enter prepared_indexes single-flight wait");

    let misses_before_cancel = file_cache.stats()[1].misses;
    cancelled_ready.notified().await;
    cancelled_token_cell
        .lock()
        .expect("lock")
        .as_ref()
        .expect("cancel token bound")
        .cancel();
    let cancelled_res = tokio::time::timeout(Duration::from_millis(400), cancelled)
        .await
        .expect("cancelled preparation waiter must exit promptly while leader is paused")
        .expect("cancelled task join");
    assert!(
        cancelled_res.is_err(),
        "cancelled preparation waiter must return cancellation/execution error, not succeed"
    );
    assert_eq!(
        file_cache.stats()[1].misses,
        misses_before_cancel,
        "cancelled waiter must not trigger duplicate index build while leader is held"
    );

    idx_pause.release();
    file_cache.set_prepared_index_pause(None);
    let leader_rows: usize = leader
        .await
        .expect("leader join")
        .expect("leader rows")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    let survivor_rows: usize = survivor
        .await
        .expect("survivor join")
        .expect("survivor rows")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(leader_rows, 20_000);
    assert_eq!(survivor_rows, 20_000);

    // 2. Segment unwrap wait across V2, V1 (`scan_v2=false`), and follower (`bind_warehouse_source`).
    for (label, scan_v2, follower) in [
        ("V2", true, false),
        ("V1", false, false),
        ("follower", true, true),
    ] {
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let seg_pause = crate::storage::file_cache::TestFlightPause::new();
        let _seg_guard = PauseGuard(Arc::clone(&seg_pause));
        file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&seg_pause)));

        let (seg_leader, _, _) = spawn_scan_attempt(scan_v2, follower);
        tokio::time::timeout(Duration::from_secs(3), seg_pause.wait_leader_entered())
            .await
            .unwrap_or_else(|_| panic!("{label}: seg leader must enter pause"));

        let (seg_cancelled, seg_cancel_cell, seg_cancel_ready) =
            spawn_scan_attempt(scan_v2, follower);
        let (seg_survivor, _, _) = spawn_scan_attempt(scan_v2, follower);
        tokio::time::timeout(Duration::from_secs(2), seg_pause.wait_for_waiters(2))
            .await
            .unwrap_or_else(|_| panic!("{label}: followers must enter unwrapped_segments wait"));

        let seg_misses_before = file_cache.stats()[0].misses;
        seg_cancel_ready.notified().await;
        seg_cancel_cell
            .lock()
            .expect("lock")
            .as_ref()
            .expect("seg cancel token bound")
            .cancel();
        let seg_cancelled_res = tokio::time::timeout(Duration::from_millis(400), seg_cancelled)
            .await
            .unwrap_or_else(|_| panic!("{label}: cancelled segment waiter must exit promptly"))
            .expect("seg cancel join");
        assert!(
            seg_cancelled_res.is_err(),
            "{label}: cancelled waiter must error"
        );
        assert_eq!(
            file_cache.stats()[0].misses,
            seg_misses_before,
            "{label}: cancelled segment waiter must not trigger duplicate decode while leader is held"
        );

        seg_pause.release();
        file_cache.set_unwrapped_segment_pause(None);
        let l_rows: usize = seg_leader
            .await
            .expect("seg leader join")
            .expect("seg leader")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        let s_rows: usize = seg_survivor
            .await
            .expect("seg survivor join")
            .expect("seg survivor")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert_eq!(l_rows, 20_000, "{label} leader rows");
        assert_eq!(s_rows, 20_000, "{label} survivor rows");
    }

    // 3. Dictionary preparation wait through real front-coded file + VortexAggregateExec.
    let dict_schema = Arc::new(Schema::new(vec![
        Field::new("cat", DataType::Utf8, false),
        Field::new("val", DataType::Int64, false),
    ]));
    let dict_batch = RecordBatch::try_new(
        Arc::clone(&dict_schema),
        vec![
            Arc::new(StringArray::from(
                (0..8_192)
                    .map(|i| format!("dict-cancel-{:02}-long-prefix", i % 8))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from((0..8_192).collect::<Vec<_>>())),
        ],
    )
    .expect("dict batch");
    let mut dict_writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        dict_schema.as_ref(),
        "test-r3-cancel-dict",
        VortexWriterOptions {
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("dict writer");
    dict_writer.write(&dict_batch).expect("write dict batch");
    let (_, _, dict_bytes) = dict_writer.finish(*FIXTURE_TENANT, None).expect("finish");
    let dict_path = Path::from("tenant/r3_cancel_dict.vortex");
    warehouse
        .storage()
        .objects()
        .put(&dict_path, dict_bytes.clone().into())
        .await
        .expect("put dict file");

    let spawn_dict_agg_attempt = || {
        let warehouse = Arc::clone(&warehouse);
        let admission = Arc::clone(&admission);
        let audit_sink = Arc::clone(&audit_sink);
        let fixture_cut = Arc::clone(&fixture_cut);
        let schema = Arc::clone(&dict_schema);
        let path_str = dict_path.to_string();
        let size = dict_bytes.len();
        let cancel_cell = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
        let cancel_cell_tx = Arc::clone(&cancel_cell);
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_tx = Arc::clone(&ready);
        let handle = tokio::spawn(async move {
            use datafusion::common::tree_node::{Transformed, TreeNode as _};

            let df_ctx = datafusion::prelude::SessionContext::new();
            df_ctx
                .register_table(
                    "t",
                    Arc::new(
                        datafusion::datasource::MemTable::try_new(
                            Arc::clone(&schema),
                            vec![Vec::new()],
                        )
                        .expect("memtable"),
                    ),
                )
                .expect("register");
            let opts = crate::resources::OracleSessionShape::for_test().config_options();
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                *FIXTURE_TENANT,
                &schema,
                true,
                None,
            );
            let base_scan = super::super::exec::hot_file_scan(
                source,
                vec![super::super::exec::HotFileSource {
                    location: path_str,
                    size_bytes: size,
                    row_count: Some(8_192),
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                }],
                &HotObjects::Warehouse(warehouse),
                &schema,
                None,
                &Arc::new(opts.clone()),
                None,
            )
            .expect("base scan");
            let swapped = df_ctx
                .sql("SELECT cat, COUNT(*) FROM t GROUP BY cat")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan")
                .transform_up(|node| {
                    if !node.children().is_empty() {
                        return Ok(Transformed::no(node));
                    }
                    let cols = node
                        .schema()
                        .fields()
                        .iter()
                        .map(|f| {
                            let idx = schema.index_of(f.name()).expect("col");
                            datafusion::physical_expr::projection::ProjectionExpr::new(
                                Arc::new(datafusion::physical_expr::expressions::Column::new(
                                    f.name(),
                                    idx,
                                )),
                                f.name(),
                            )
                        })
                        .collect::<Vec<_>>();
                    Ok(Transformed::yes(Arc::new(
                        datafusion::physical_plan::projection::ProjectionExec::try_new(
                            cols,
                            Arc::clone(&base_scan),
                        )?,
                    )))
                })
                .expect("swap")
                .data;
            let fused = super::super::vortex_engine::planner::fuse_vortex_plans(swapped);
            let wall_deadline = chrono::Utc::now() + chrono::Duration::hours(1);
            let deadline = std::time::Instant::now() + Duration::from_secs(3600);
            let attempt_id = super::super::QueryId::new(uuid::Uuid::now_v7());
            let context = make_auth_context();
            let admitted = admission
                .admit_for_attempt(
                    super::super::admission::PreparedAdmission {
                        tenant: *FIXTURE_TENANT,
                        query_class: crate::oracle::QueryClass::Interactive,
                        target_partitions: 1,
                        deadline,
                        cancellation: CancellationToken::new(),
                    },
                    attempt_id,
                )
                .await
                .expect("admit dict leader query");
            *cancel_cell_tx.lock().expect("lock") = Some(admitted.cancellation.clone());
            ready_tx.notify_one();
            let config = crate::resources::OracleSessionShape::for_test()
                .session_config()
                .with_extension(Arc::new(super::super::OracleExecutionLock::new()));
            let retained = super::super::RetainedPhysicalPlan {
                config,
                root: fused,
                analyze: false,
                live_listing_lost: false,
            };
            let profile = super::super::profile::QueryProfile::disabled_shared();
            let request = wyrd_spec::vala::api::BifrostQueryRequest {
                sql: "SELECT cat, COUNT(*) FROM t GROUP BY cat".to_owned(),
                params: Vec::new(),
                deadline_ms: None,
            };
            let perm_digest = super::super::audit_digest("r4-dict-cancel").expect("audit digest");
            let _lock = super::super::audit_and_bind_with(
                audit_sink.as_ref(),
                super::super::CutAuditInput {
                    context: &context,
                    request: &request,
                    cuts: std::slice::from_ref(fixture_cut.as_ref()),
                    permission_digest: &perm_digest,
                    query_class: crate::oracle::QueryClass::Interactive,
                    oracle_count: 1,
                    deadline,
                    admitted: &admitted,
                },
                &retained,
                wall_deadline,
                None,
                &profile,
            )
            .expect("production audit_and_bind_with for dict agg");
            let exec = admitted.execution().expect("admitted dict execution");
            let task_ctx = Arc::new(datafusion::execution::TaskContext::new(
                None,
                "r4-dict-leader".to_owned(),
                retained.config,
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                Arc::clone(exec.runtime()),
            ));
            let res = datafusion::physical_plan::collect(retained.root, task_ctx).await;
            admitted.release();
            res
        });
        (handle, cancel_cell, ready)
    };

    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&dict_path, *FIXTURE_TENANT);
    let dict_pause = crate::storage::file_cache::TestFlightPause::new();
    let _dict_guard = PauseGuard(Arc::clone(&dict_pause));
    file_cache.set_flat_dict_pause(Some(Arc::clone(&dict_pause)));

    let (d_leader, _, _) = spawn_dict_agg_attempt();
    tokio::time::timeout(Duration::from_secs(3), dict_pause.wait_leader_entered())
        .await
        .expect("dict leader must enter flat_dicts pause");
    let (d_cancelled, d_cancel_cell, d_cancel_ready) = spawn_dict_agg_attempt();
    let (d_survivor, _, _) = spawn_dict_agg_attempt();
    tokio::time::timeout(Duration::from_secs(2), dict_pause.wait_for_waiters(2))
        .await
        .expect("dict followers must enter flat_dicts single-flight wait");

    let dict_misses_before = file_cache.stats()[2].misses;
    let dict_builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
    let dict_fallbacks_before = file_cache.dict_hot_path_stats().legacy_dict_fallbacks;
    d_cancel_ready.notified().await;
    d_cancel_cell
        .lock()
        .expect("lock")
        .as_ref()
        .expect("dict cancel token bound")
        .cancel();
    let d_cancelled_res = tokio::time::timeout(Duration::from_millis(400), d_cancelled)
        .await
        .expect("cancelled dict waiter must exit promptly")
        .expect("dict cancel join");
    assert!(d_cancelled_res.is_err());
    assert_eq!(
        file_cache.stats()[2].misses,
        dict_misses_before,
        "cancelled dict waiter must not start a duplicate FlatDict miss while leader is held"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        dict_builds_before,
        "cancelled dict waiter must not start a duplicate FlatDict build while leader is held"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().legacy_dict_fallbacks,
        dict_fallbacks_before,
        "cancelled dict waiter must not fall back to default decode while leader is held"
    );

    dict_pause.release();
    file_cache.set_flat_dict_pause(None);
    let d_l_rows: usize = d_leader
        .await
        .expect("d leader join")
        .expect("d leader")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    let d_s_rows: usize = d_survivor
        .await
        .expect("d survivor join")
        .expect("d survivor")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(d_l_rows, 8);
    assert_eq!(d_s_rows, 8);

    // 4. Leader error and panic recovery controls wake waiting followers for retry.
    let key_err = UnwrappedSegmentKey {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_path("tenant/r3_err_panic.vortex", None),
        segment_id: 1,
    };
    let err_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&err_pause)));
    let leader_err = tokio::task::spawn_blocking({
        let fc = Arc::clone(file_cache);
        move || {
            fc.get_or_insert_unwrapped_segment(key_err, 64, || Err::<UnwrappedSegment, _>("boom"))
        }
    });
    err_pause.wait_leader_entered().await;
    let waiter_err = tokio::task::spawn_blocking({
        let fc = Arc::clone(file_cache);
        move || {
            fc.get_or_insert_unwrapped_segment(key_err, 64, || {
                Ok::<_, &str>(UnwrappedSegment {
                    bytes: ByteBuffer::copy_from(b"retried-after-error"),
                })
            })
        }
    });
    tokio::time::timeout(Duration::from_secs(2), err_pause.wait_for_waiters(1))
        .await
        .expect("waiter must enter");
    err_pause.release();
    file_cache.set_unwrapped_segment_pause(None);
    assert!(leader_err.await.expect("join").is_err());
    let retry_res = waiter_err
        .await
        .expect("waiter retry join")
        .expect("retry succeeds after leader error");
    assert!(matches!(retry_res, CacheOutcome::Cached(_)));

    let key_panic = UnwrappedSegmentKey {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_path("tenant/r3_err_panic.vortex", None),
        segment_id: 2,
    };
    let panic_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&panic_pause)));
    let leader_panic = tokio::task::spawn_blocking({
        let fc = Arc::clone(file_cache);
        move || {
            fc.get_or_insert_unwrapped_segment(
                key_panic,
                64,
                || -> Result<UnwrappedSegment, &str> {
                    panic!("simulated leader panic");
                },
            )
        }
    });
    panic_pause.wait_leader_entered().await;
    let waiter_panic = tokio::task::spawn_blocking({
        let fc = Arc::clone(file_cache);
        move || {
            fc.get_or_insert_unwrapped_segment(key_panic, 64, || {
                Ok::<_, &str>(UnwrappedSegment {
                    bytes: ByteBuffer::copy_from(b"retried-after-panic"),
                })
            })
        }
    });
    tokio::time::timeout(Duration::from_secs(2), panic_pause.wait_for_waiters(1))
        .await
        .expect("waiter must enter");
    panic_pause.release();
    file_cache.set_unwrapped_segment_pause(None);
    assert!(leader_panic.await.is_err());
    let retry_panic_res = waiter_panic
        .await
        .expect("waiter panic retry join")
        .expect("retry succeeds after leader panic");
    assert!(matches!(retry_panic_res, CacheOutcome::Cached(_)));
}

/// Deterministic hot-path invariant and Layer-1 refusal regression matrix
/// for `FrontCodedDictCache` + `ImmutableFileCache`:
/// - Parameterized over (a) non-nullable `Utf8` and (b) nullable `Utf8`
///   all-valid: warm reads assert `flat_dict_builds == 0`,
///   `legacy_dict_fallbacks == 0`, `prefix_scans == 0`, `flat_dict_hits > 0`,
///   and warm `flat_dicts` byte delta `== 0`, plus zero-copy `as_ptr()`
///   identity on Vortex `VarBinArray` payload bytes and `Buffer<u32>` offsets.
/// - Case (e): Layer-1 unwrapped-segment cache refusal (`cap = 0`) with a
///   bound query `MemoryPool` preserves `SegmentIdentity` via
///   `SegmentExternalOwner::tag_buffer`, so `FrontCodedDictCache` still
///   admits into `flat_dicts` with `legacy_dict_fallbacks == 0` and hits on
///   the warm repeat query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_warm_read_invariants_and_layer1_refusal_matrix() {
    use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
    use vortex::array::arrays::{Primitive, VarBin};
    use vortex::array::dtype::{DType, Nullability};

    for nullable in [false, true] {
        let (schema, file_bytes) = build_front_coded_test_file(nullable).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");
        let path = Path::from(if nullable {
            "tenant/r3_matrix_nullable.vortex"
        } else {
            "tenant/r3_matrix_non_nullable.vortex"
        });
        warehouse
            .storage()
            .objects()
            .put(&path, file_bytes.clone().into())
            .await
            .expect("put file");

        let sql = "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
                   WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
            .to_owned();

        // Cold read: builds FlatDicts with prefix scans, zero legacy fallbacks.
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let before_cold = file_cache.dict_hot_path_stats();
        let q1 = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            sql.clone(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        assert_eq!(extract_front_coded_group_rows(&q1).len(), 2);
        let after_cold = file_cache.dict_hot_path_stats();
        assert!(
            after_cold.flat_dict_builds > before_cold.flat_dict_builds,
            "nullable={nullable}: cold query must build FlatDicts"
        );
        assert!(
            after_cold.prefix_scans > before_cold.prefix_scans,
            "nullable={nullable}: cold query must run 1 prefix scan per cold front-coded dict"
        );
        assert_eq!(
            after_cold.legacy_dict_fallbacks - before_cold.legacy_dict_fallbacks,
            0,
            "nullable={nullable}: all-valid front-coded dicts must not fall back"
        );

        // Warm read: clear RangeCache, keep ImmutableFileCache warm.
        let (bytes_before_warm, _) = file_cache.flat_dicts_accounted_bytes();
        assert!(bytes_before_warm > 0);
        warehouse
            .storage()
            .data_cache()
            .expect("data cache")
            .clear_for_test();
        let q2 = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            sql.clone(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        assert_eq!(extract_front_coded_group_rows(&q2).len(), 2);
        let after_warm = file_cache.dict_hot_path_stats();
        let (bytes_after_warm, _) = file_cache.flat_dicts_accounted_bytes();
        assert_eq!(
            after_warm.flat_dict_builds - after_cold.flat_dict_builds,
            0,
            "nullable={nullable}: warm read must execute 0 FlatDict builds"
        );
        assert_eq!(
            after_warm.legacy_dict_fallbacks - after_cold.legacy_dict_fallbacks,
            0,
            "nullable={nullable}: warm read must execute 0 legacy fallbacks"
        );
        assert_eq!(
            after_warm.prefix_scans - after_cold.prefix_scans,
            0,
            "nullable={nullable}: warm read must execute 0 prefix scans"
        );
        assert!(
            after_warm.flat_dict_hits > after_cold.flat_dict_hits,
            "nullable={nullable}: warm read must hit flat_dicts"
        );
        assert_eq!(
            bytes_after_warm, bytes_before_warm,
            "nullable={nullable}: warm read must have 0 cache byte delta"
        );

        // Zero-copy pointer identity on a cached FlatDict from this file.
        let cached_entry = file_cache
            .get_flat_dict(&FlatDictKey {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                col_id: 501,
                dict_slice_id: 0,
            })
            .expect("col 501 slice 0 FlatDict must be resident");
        let expected_bytes_ptr = cached_entry.value().bytes.as_ptr();
        let expected_offsets_ptr = cached_entry.value().offsets.as_ptr();
        let dtype = DType::Utf8(if nullable {
            Nullability::Nullable
        } else {
            Nullability::NonNullable
        });
        let vx_arr =
            varbin_array_from_retained_flat_dict(RetainedFlatDict::Cached(cached_entry), dtype);
        let vb = vx_arr.as_opt::<VarBin>().expect("VarBinArray");
        assert_eq!(
            vb.bytes().as_ptr(),
            expected_bytes_ptr,
            "nullable={nullable}: VarBin payload must share FlatDict::bytes zero-copy"
        );
        let offsets_prim = vb
            .offsets()
            .as_opt::<Primitive>()
            .expect("Primitive offsets");
        assert_eq!(
            offsets_prim.as_slice::<u32>().as_ptr(),
            expected_offsets_ptr,
            "nullable={nullable}: VarBin offsets must share FlatDict::offsets Buffer<u32> zero-copy"
        );
    }

    // Case (e): Layer-1 cache refusal (`unwrapped_segments` cap = 0) with a
    // bound query MemoryPool must preserve `SegmentIdentity` via
    // `SegmentExternalOwner::tag_buffer` so `flat_dicts` still caches & hits.
    let (schema, file_bytes) = build_front_coded_test_file(false).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let path = Path::from("tenant/r3_layer1_refusal_preserves_identity.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.clone().into())
        .await
        .expect("put file");

    file_cache.set_unwrapped_segments_cap_for_test(Some(0));
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let sql = "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
               WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
        .to_owned();
    let l1_before = file_cache.stats()[0];
    let dict_before = file_cache.dict_hot_path_stats();
    let q1 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_bytes.len(),
        sql.clone(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(extract_front_coded_group_rows(&q1).len(), 2);
    let l1_after = file_cache.stats()[0];
    let dict_after_q1 = file_cache.dict_hot_path_stats();
    let (flat_bytes_after_q1, _) = file_cache.flat_dicts_accounted_bytes();
    assert!(
        l1_after.refusals > l1_before.refusals,
        "Layer-1 unwrapped_segments cap=0 must trigger refusals ({l1_after:?})"
    );
    assert!(
        dict_after_q1.flat_dict_builds > dict_before.flat_dict_builds && flat_bytes_after_q1 > 0,
        "Layer-1 refusal must preserve SegmentIdentity into flat_dicts ({dict_after_q1:?})"
    );
    assert_eq!(
        dict_after_q1.legacy_dict_fallbacks - dict_before.legacy_dict_fallbacks,
        0,
        "Layer-1 refusal must not silently bypass FlatDict caching"
    );

    // Warm repeat query under continued Layer-1 refusal still hits flat_dicts
    // with 0 builds, 0 prefix scans, 0 legacy fallbacks, and 0 byte delta.
    let q2 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_bytes.len(),
        sql,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    file_cache.set_unwrapped_segments_cap_for_test(None);
    assert_eq!(extract_front_coded_group_rows(&q2).len(), 2);
    let dict_after_q2 = file_cache.dict_hot_path_stats();
    let (flat_bytes_after_q2, _) = file_cache.flat_dicts_accounted_bytes();
    assert_eq!(
        dict_after_q2.flat_dict_builds,
        dict_after_q1.flat_dict_builds
    );
    assert_eq!(dict_after_q2.prefix_scans, dict_after_q1.prefix_scans);
    assert_eq!(
        dict_after_q2.legacy_dict_fallbacks,
        dict_after_q1.legacy_dict_fallbacks
    );
    assert!(dict_after_q2.flat_dict_hits > dict_after_q1.flat_dict_hits);
    assert_eq!(flat_bytes_after_q2, flat_bytes_after_q1);
}

/// Verifies `bind_source_attempt_context` does not clobber an already-bound
/// `CancellationToken` when a caller passes `cancel = None`.
#[test]
fn bind_source_attempt_context_none_preserves_existing_cancellation() {
    use vortex::session::SessionExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Utf8, false)]));
    let file_source = vortex_source_with_options(
        &HotObjects::Warehouse(warehouse),
        *FIXTURE_TENANT,
        &schema,
        true,
        None,
    );
    let source = (file_source.as_ref() as &dyn std::any::Any)
        .downcast_ref::<VortexSource>()
        .expect("VortexSource");
    let cancel = tokio_util::sync::CancellationToken::new();
    bind_source_attempt_context(source, Some(cancel.clone()), None);
    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        RecordingMemoryPool::new(1024 * 1024);
    bind_source_attempt_context(source, None, Some(pool));
    let attempt = source
        .vortex_session()
        .get_opt::<VortexAttemptSession>()
        .expect("VortexAttemptSession");
    assert!(!attempt.0.cancellation_token().is_cancelled());
    cancel.cancel();
    assert!(
        attempt.0.cancellation_token().is_cancelled(),
        "cancel = None must preserve the previously bound CancellationToken"
    );
}
