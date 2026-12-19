//! Real query-attempt cancellation reaching Vortex single-flight preparation
//! waiters through Oracle admission, the audited bind, and follower stage
//! binding.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use async_trait::async_trait;
use bifrost_execution::hot_files::HotObjects;
use bifrost_execution::test_fixtures::{FIXTURE_TENANT, large_batch, logged_warehouse};
use bifrost_execution::vortex_scan::{
    bind_warehouse_source, invalidate_opened_vortex_file_and_sync, oracle_vortex_session,
    vortex_source_with_options,
};
use bytes::Bytes;
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::datasource::physical_plan::FileSource;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_plan::ExecutionPlan;
use datafusion_datasource::TableSchema;
use object_store::ObjectStoreExt as _;
use object_store::path::Path;
use tokio_util::sync::CancellationToken;
use vortex::buffer::ByteBuffer;
use vortex_datafusion::VortexSource;
use wyrd_spec::DataTenantId;

use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::storage::file_cache::{
    CacheOutcome, ImmutableFileCache, ObjectIdentity, UnwrappedSegment, UnwrappedSegmentKey,
};
use crate::vortex::tests::ReadLog;

/// Test stage authority accepting the fixture tenant's signed stage claims so
/// registered follower execution routes through production
/// [`super::analytical::AnalyticalStageIngress`] and
/// [`super::analytical::AnalyticalSessionBuilder`] binding.
struct R3CancelStageAuthority {
    /// Authorized fixture tenant embedded in issued stage ticket claims.
    tenant: DataTenantId,
}

#[async_trait]
impl super::peer::OracleStageAuthority for R3CancelStageAuthority {
    async fn authorize_stage(
        &self,
        _context: &wyrd_spec::vala::api::PeerContext,
        binding: &super::peer::StageBinding,
        body: &[u8],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<super::peer::AuthorizedStage, super::peer::PeerSecurityError> {
        let claims = super::peer::StageTicketClaims::for_binding(
            binding,
            super::peer::stage_body_digest(body)
                .map_err(|_| super::peer::PeerSecurityError::Claims)?,
            (now + chrono::Duration::hours(1)).timestamp_millis(),
            0,
            Vec::new(),
        );
        Ok(super::peer::AuthorizedStage {
            claims,
            tenant_id: self.tenant,
        })
    }
}

/// Ensures an armed [`crate::storage::file_cache::TestFlightPause`] is always
/// released on unwind so blocked leader threads cannot stall Tokio runtime
/// teardown on test failure.
struct R3FlightPauseGuard(
    /// Armed flight pause released on drop.
    Arc<crate::storage::file_cache::TestFlightPause>,
);

impl Drop for R3FlightPauseGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Handle to a spawned query attempt and its bound cancellation trigger.
struct R3SpawnedAttempt {
    /// Background task executing the query attempt.
    handle: tokio::task::JoinHandle<DataFusionResult<Vec<RecordBatch>>>,
    /// Cancellation token published once admission or follower setup completes.
    cancel_token: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    /// Notifier signalled after `cancel_token` has been stored.
    ready: Arc<tokio::sync::Notify>,
}

impl R3SpawnedAttempt {
    /// Waits for cancellation registration, cancels the attempt, and asserts
    /// that the waiter exits promptly with an error while the leader is paused.
    ///
    /// # Panics
    ///
    /// Panics if the cancel token is missing, the waiter times out, the task
    /// panics, or the cancelled attempt succeeds.
    async fn cancel_and_expect_err(self, label: &str) {
        self.ready.notified().await;
        {
            let guard = self.cancel_token.lock().expect("lock");
            guard
                .as_ref()
                .unwrap_or_else(|| panic!("{label}: cancel token bound"))
                .cancel();
        }
        let cancelled_res =
            tokio::time::timeout(std::time::Duration::from_millis(400), self.handle)
                .await
                .unwrap_or_else(|_| {
                    panic!("{label}: cancelled waiter must exit promptly while leader is paused")
                })
                .unwrap_or_else(|e| panic!("{label}: cancelled task join failed: {e}"));
        assert!(
            cancelled_res.is_err(),
            "{label}: cancelled waiter must return cancellation/execution error, not succeed"
        );
    }

    /// Awaits task completion and returns the total row count across output
    /// batches.
    ///
    /// # Panics
    ///
    /// Panics if the task fails to join or returns a query error.
    async fn join_row_count(self, label: &str) -> usize {
        self.handle
            .await
            .unwrap_or_else(|e| panic!("{label}: join failed: {e}"))
            .unwrap_or_else(|e| panic!("{label}: query failed: {e}"))
            .iter()
            .map(RecordBatch::num_rows)
            .sum()
    }
}

/// Authorized follower worker and held reservation returned before stage
/// execution begins.
struct R3AuthorizedFollower {
    /// Follower worker registered on the test ingress.
    worker: datafusion_distributed::Worker,
    /// Signed stage headers for `SetPlan`.
    headers: http::HeaderMap,
    /// Held slot reservation whose drop triggers follower settlement.
    held: super::dispatcher::HeldGraphGrant,
    /// DataFusion query identifier for the stage task.
    df_query_id: uuid::Uuid,
}

/// Shared Oracle admission, follower ingress, and warehouse fixture for R3
/// single-flight cancellation tests.
struct R3CancelTestHarness {
    /// Backing temporary directory kept alive for the warehouse.
    _dir: tempfile::TempDir,
    /// Logged warehouse storage backing Vortex reads.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Immutable file cache under test.
    file_cache: Arc<ImmutableFileCache>,
    /// Composed Oracle resource controller for leader and follower slots.
    oracle_resources: crate::resources::OracleResources,
    /// Local node identity used for admission and follower headers.
    node_id: wyrd_spec::vala::api::NodeId,
    /// Leader admission controller.
    admission: Arc<super::admission::OracleAdmission>,
    /// Follower slot reservation registry.
    reservations: Arc<super::dispatcher::ReservationRegistry>,
    /// Audit sink accepting leader cut audits.
    audit_sink: Arc<dyn super::OracleAudit>,
    /// Follower stage ingress for distributed task binding.
    follower_ingress: Arc<super::analytical::AnalyticalStageIngress>,
    /// Pinned table cut passed to `audit_and_bind_with`.
    fixture_cut: Arc<crate::catalog::PinnedSealedTable>,
    /// Schema of the primary 20,000-row scan fixture file.
    scan_schema: Arc<Schema>,
    /// Object path of the primary scan fixture file.
    scan_path: Path,
    /// Byte length of the primary scan fixture file.
    scan_file_len: usize,
}

/// Writes the 20,000-row two-layer compact Vortex scan fixture into
/// `warehouse` and returns `(schema, path, byte_len)`.
///
/// # Panics
///
/// Panics if Vortex writing or object-store put fails.
async fn r3_cancel_write_scan_file(
    warehouse: &Arc<BifrostIcebergStorage>,
) -> (Arc<Schema>, Path, usize) {
    let batch = large_batch(20_000);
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
    let file_bytes = Bytes::from(
        writer
            .finish(*FIXTURE_TENANT, None)
            .expect("finish cancel")
            .2,
    );
    let file_len = file_bytes.len();
    let path = Path::from("tenant/r3_cancel_waiters.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.into())
        .await
        .expect("put cancel test file");
    (batch.schema(), path, file_len)
}

/// Builds the local Oracle role descriptor used by [`R3CancelTestHarness`].
fn r3_cancel_local_role(node_id: wyrd_spec::vala::api::NodeId) -> crate::cluster::RegisteredRole {
    crate::cluster::RegisteredRole {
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
                    wyrd_spec::vala::api::QueryClass::Interactive,
                    wyrd_spec::vala::api::QueryClass::Analytical,
                ],
                max_workers_per_query: 4,
            },
        ),
    }
}

/// Builds the fixture [`crate::catalog::PinnedSealedTable`] cut used to audit
/// leader attempts in [`R3CancelTestHarness`].
///
/// # Panics
///
/// Panics if tenant table binding resolution fails.
fn r3_cancel_fixture_cut() -> Arc<crate::catalog::PinnedSealedTable> {
    Arc::new(crate::catalog::PinnedSealedTable {
        binding: crate::catalog::TenantTableBinding::resolve((
            *FIXTURE_TENANT,
            crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans"),
        ))
        .expect("binding"),
        table_uid: crate::catalog::TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes()),
        iceberg_table: super::exec::tests::projection_fixture_table(),
        snapshot_id: Some(1),
        snapshot_digest: "r4-snap".to_owned(),
        iceberg_file_paths: Arc::new(std::collections::BTreeSet::new()),
        iceberg_files: Arc::new(Vec::new()),
        cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
        hot_files: Vec::new(),
        hot_manifest_digest: "r4-hot".to_owned(),
        estimated_bytes: 0,
        publication_revisions: HashMap::new(),
    })
}

/// Builds the fused `VortexAggregateExec` plan over a front-coded dictionary
/// fixture file for dictionary single-flight cancellation tests.
///
/// # Panics
///
/// Panics if table registration, SQL planning, or scan substitution fails.
async fn r3_cancel_build_dict_agg_plan(
    warehouse: Arc<BifrostIcebergStorage>,
    schema: Arc<Schema>,
    path_str: String,
    size: usize,
) -> Arc<dyn ExecutionPlan> {
    let df_ctx = datafusion::prelude::SessionContext::new();
    df_ctx
        .register_table(
            "t",
            Arc::new(
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![Vec::new()])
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
    let base_scan = bifrost_execution::hot_files::hot_file_scan(
        source,
        vec![bifrost_execution::hot_files::HotFileSource {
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
        &Arc::new(opts),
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
    bifrost_execution::fused::fuse_vortex_engine_plans_for_test(swapped)
}

impl R3CancelTestHarness {
    /// Initializes the warehouse, scan fixture file, admission controller, and
    /// follower ingress required by the cancellation tests.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup or admission/resource construction fails.
    async fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = Arc::clone(
            warehouse
                .storage()
                .immutable_file_cache()
                .expect("immutable file cache"),
        );
        let (scan_schema, scan_path, scan_file_len) = r3_cancel_write_scan_file(&warehouse).await;
        let oracle_resources = crate::resources::BifrostRuntimeResources::composed_for_test(
            4 << 30,
            1 << 30,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("oracle resources");
        let node_id = wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7());
        let local_role = r3_cancel_local_role(node_id);
        let admission = Arc::new(
            super::admission::OracleAdmission::with_config(
                local_role,
                true,
                super::admission::OracleAdmissionConfig::from(&super::OracleConfig {
                    tenant_interactive_slots: 8,
                    tenant_analytical_slots: 8,
                    ..super::OracleConfig::default()
                }),
                oracle_resources.clone(),
            )
            .expect("oracle admission"),
        );
        let reservations = Arc::new(super::dispatcher::ReservationRegistry::new(64, 64));
        let audit_sink: Arc<dyn super::OracleAudit> = Arc::new(super::AcceptingOracleAudit);
        let stage_authority = Arc::new(R3CancelStageAuthority {
            tenant: *FIXTURE_TENANT,
        });
        let follower_supervisor = Arc::new(super::analytical::AnalyticalSupervisor::new());
        let follower_egress = Arc::new(super::analytical::AnalyticalStageEgress::new(
            node_id,
            1,
            chrono::Duration::seconds(30),
            crate::cluster::BifrostPeerTls::unreachable_for_test(),
        ));
        let follower_ingress = super::analytical::AnalyticalStageIngress::new(
            super::analytical::AnalyticalStageIngressConfig {
                node_id,
                oracle_fence: 1,
                authority: stage_authority as Arc<dyn super::peer::OracleStageAuthority>,
                supervisor: follower_supervisor,
                reservations: Arc::clone(&reservations),
                egress: follower_egress,
                objects: Arc::clone(&warehouse),
                workloads: oracle_resources.workloads().clone(),
            },
        );
        Arc::new(Self {
            _dir: dir,
            warehouse,
            file_cache,
            oracle_resources,
            node_id,
            admission,
            reservations,
            audit_sink,
            follower_ingress,
            fixture_cut: r3_cancel_fixture_cut(),
            scan_schema,
            scan_path,
            scan_file_len,
        })
    }

    /// Builds an authorized query context for the fixture tenant.
    ///
    /// # Panics
    ///
    /// Panics if constructing [`super::AuthorizedQueryContext`] fails.
    fn make_auth_context() -> super::AuthorizedQueryContext {
        let mut perms = wyrd_runtime::PermissionSet::default();
        perms.insert(wyrd_runtime::Permission::bifrost_query_read());
        super::AuthorizedQueryContext::try_new(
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
    }

    /// Plans a hot Vortex file scan for either leader (`tenant_reads` bound) or
    /// follower (unbound source rewritten by follower ingress) execution.
    ///
    /// # Panics
    ///
    /// Panics if [`bifrost_execution::hot_files::hot_file_scan`] fails.
    fn build_scan_plan(&self, scan_v2: bool, follower: bool) -> Arc<dyn ExecutionPlan> {
        let mut opts = vortex_datafusion::VortexTableOptions::default();
        opts.scan_v2 = scan_v2;
        let src = VortexSource::new(
            TableSchema::from(Arc::clone(&self.scan_schema)),
            oracle_vortex_session(),
        )
        .with_options(opts)
        .with_projection_pushdown(true);
        let source: Arc<dyn FileSource> = if follower {
            Arc::new(src)
        } else {
            bind_warehouse_source(&src, &self.warehouse, *FIXTURE_TENANT)
        };
        bifrost_execution::hot_files::hot_file_scan(
            source,
            vec![bifrost_execution::hot_files::HotFileSource {
                location: self.scan_path.to_string(),
                size_bytes: self.scan_file_len,
                row_count: Some(20_000),
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            }],
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            &self.scan_schema,
            None,
            &Arc::new(crate::resources::OracleSessionShape::for_test().config_options()),
            None,
        )
        .expect("plan scan")
    }

    /// Encodes and signs the `SetPlan` stage headers for a follower task.
    ///
    /// # Panics
    ///
    /// Panics if wire-identity encoding, body digesting, or context writing
    /// fails.
    fn build_follower_stage_headers(
        &self,
        graph_key: super::analytical::AnalyticalGraphKey,
        reservation_id: String,
        wall_deadline: chrono::DateTime<chrono::Utc>,
        body: &[u8],
    ) -> http::HeaderMap {
        let wire_identity = super::analytical_transport::StageWireIdentity {
            source_node_id: self.node_id,
            source_fence: 1,
            tenant_id: *FIXTURE_TENANT,
            graph: graph_key,
            snapshot_digest: "r4-snap".to_owned(),
            stage_id: 0,
            task_id: Some(0),
            attempt: 0,
            reservation_id,
            permission_digest: "r4-perms".to_owned(),
        };
        let mut headers = http::HeaderMap::new();
        wire_identity
            .write(&mut headers)
            .expect("encode wire identity");
        let binding =
            wire_identity.to_binding(super::peer::StageOperationV1::SetPlan, self.node_id, 1);
        let claims = super::peer::StageTicketClaims::for_binding(
            &binding,
            super::peer::stage_body_digest(body).expect("body digest"),
            wall_deadline.timestamp_millis(),
            0,
            Vec::new(),
        );
        let peer_ctx = claims
            .to_context(super::peer::StageOperationV1::SetPlan)
            .expect("peer context");
        super::analytical_transport::write_context(&mut headers, &peer_ctx)
            .expect("write peer context");
        headers
    }

    /// Reserves a follower slot, authorizes the stage message through
    /// [`super::analytical::AnalyticalStageIngress`], and returns the
    /// bound follower worker and reservation handle.
    ///
    /// # Panics
    ///
    /// Panics if slot acquisition, header signing, or ingress authorization
    /// fails.
    async fn authorize_follower_graph(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        wall_deadline: chrono::DateTime<chrono::Utc>,
    ) -> R3AuthorizedFollower {
        let query_id = super::QueryId::new(uuid::Uuid::now_v7());
        let df_query_id = uuid::Uuid::now_v7();
        let graph_key = super::analytical::AnalyticalGraphKey {
            public_query_id: super::analytical::PublicQueryId::from_uuid(query_id.as_uuid()),
            datafusion_query_id: super::analytical::DataFusionQueryId::from_uuid(df_query_id),
        };
        let envelope = self
            .oracle_resources
            .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                wyrd_spec::vala::api::QueryClass::Analytical,
                1,
            ))
            .expect("follower envelope");
        let held = self
            .reservations
            .hold(
                &wyrd_spec::vala::api::ReserveNodeSlotsRequest {
                    query_id,
                    leader_node_id: self.node_id,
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
        let body = b"r4-cancel-stage";
        let headers = self.build_follower_stage_headers(
            graph_key,
            held.reservation().reservation_id.as_uuid().to_string(),
            wall_deadline,
            body,
        );
        let _ = self
            .follower_ingress
            .authorize_stage_message(super::peer::StageOperationV1::SetPlan, &headers, body, now)
            .await
            .expect("authorize follower graph");
        let worker = self
            .follower_ingress
            .graph_worker(&graph_key)
            .expect("graph_worker ok")
            .expect("follower worker present");
        R3AuthorizedFollower {
            worker,
            headers,
            held,
            df_query_id,
        }
    }

    /// Executes `plan` on the real follower worker path, wiring `cancel_tx` so
    /// cancelling drops the held reservation and triggers follower settlement.
    ///
    /// # Errors
    ///
    /// Propagates any DataFusion execution or cancellation error from the
    /// follower task.
    ///
    /// # Panics
    ///
    /// Panics if follower authorization or `coordinator_channel` setup fails.
    async fn run_follower_attempt(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        cancel_tx: Arc<std::sync::Mutex<Option<CancellationToken>>>,
        ready_tx: Arc<tokio::sync::Notify>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        use futures_util::StreamExt as _;

        let now = chrono::Utc::now();
        let wall_deadline = now + chrono::Duration::hours(1);
        let R3AuthorizedFollower {
            worker,
            headers,
            held,
            df_query_id,
        } = self.authorize_follower_graph(now, wall_deadline).await;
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
        *cancel_tx.lock().expect("lock") = Some(cancel_trigger);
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
        for mut stream in streams {
            while let Some(item) = stream.next().await {
                out.push(item?);
            }
        }
        Ok(out)
    }

    /// Admits and executes `plan` on the production leader path through
    /// `OracleAdmission` and `audit_and_bind_with`.
    ///
    /// # Errors
    ///
    /// Propagates any DataFusion execution or cancellation error.
    ///
    /// # Panics
    ///
    /// Panics if admission, audit binding, or mutex locking fails.
    async fn run_leader_attempt(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        admission_class: wyrd_spec::vala::api::QueryClass,
        audit_sql: &str,
        audit_label: &str,
        cancel_tx: Arc<std::sync::Mutex<Option<CancellationToken>>>,
        ready_tx: Arc<tokio::sync::Notify>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        let (batches, _owners) = self
            .run_observed_leader_attempt(
                plan,
                (admission_class, audit_sql, audit_label),
                &super::profile::QueryProfile::disabled_shared(),
                move |cancellation| {
                    *cancel_tx.lock().expect("lock") = Some(cancellation.clone());
                    ready_tx.notify_one();
                },
            )
            .await;
        batches
    }

    /// Admits, binds, and executes `plan` exactly as [`Self::run_leader_attempt`]
    /// does, folding the executed root into `profile` as settlement does, and
    /// returns weak handles on every per-attempt owner it bound.
    ///
    /// Every strong handle the attempt took is dropped before return, so a
    /// returned handle that still upgrades names an owner something else
    /// retained past the attempt.
    ///
    /// # Panics
    ///
    /// Panics if admission or audit binding fails.
    async fn run_observed_leader_attempt(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        (admission_class, audit_sql, audit_label): (wyrd_spec::vala::api::QueryClass, &str, &str),
        profile: &super::profile::QueryProfile,
        on_admitted: impl FnOnce(&CancellationToken),
    ) -> (DataFusionResult<Vec<RecordBatch>>, AttemptOwners) {
        let wall_deadline = chrono::Utc::now() + chrono::Duration::hours(1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let attempt_id = super::QueryId::new(uuid::Uuid::now_v7());
        let context = Self::make_auth_context();
        let admitted = self
            .admission
            .admit_for_attempt(
                super::admission::PreparedAdmission {
                    tenant: *FIXTURE_TENANT,
                    query_class: admission_class,
                    target_partitions: 1,
                    deadline,
                    cancellation: CancellationToken::new(),
                },
                attempt_id,
            )
            .await
            .expect("admit leader query");
        on_admitted(&admitted.cancellation);
        let config = super::bindings::with_empty_attempt_lock(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );
        let retained = super::RetainedPhysicalPlan {
            config,
            root: plan,
            analyze: false,
            live_listing_lost: false,
        };
        let request = wyrd_spec::vala::api::BifrostQueryRequest {
            sql: audit_sql.to_owned(),
            params: Vec::new(),
            deadline_ms: None,
        };
        let perm_digest = super::audit_digest(audit_label).expect("audit digest");
        let (live_dispatch, live_dispatcher) = populated_live_dispatch(
            &admitted,
            context.data_tenant_id.as_uuid(),
            &perm_digest,
            deadline,
        );
        let bindings = super::audit_and_bind_with(
            self.audit_sink.as_ref(),
            super::CutAuditInput {
                context: &context,
                request: &request,
                cuts: std::slice::from_ref(self.fixture_cut.as_ref()),
                permission_digest: &perm_digest,
                query_class: wyrd_spec::vala::api::QueryClass::Interactive,
                oracle_count: 1,
                deadline,
                admitted: &admitted,
            },
            &retained,
            wall_deadline,
            Some(live_dispatch),
            profile,
        )
        .expect("production audit_and_bind_with succeeds");
        let exec = admitted.execution().expect("admitted execution");
        let owners = AttemptOwners {
            runtime: Arc::downgrade(exec.runtime()),
            memory_pool: Arc::downgrade(exec.memory_pool()),
            attempt_lock: Arc::downgrade(
                &retained
                    .config
                    .get_extension::<bifrost_execution::attempt::ExecutionAttemptLock>()
                    .expect("the planning session carries the attempt lock"),
            ),
            degraded: Arc::downgrade(bindings.degraded()),
            bindings: Arc::downgrade(&bindings),
            live_dispatcher,
        };
        drop(bindings);
        let task_ctx = Arc::new(datafusion::execution::TaskContext::new(
            None,
            audit_label.to_owned(),
            retained.config,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            Arc::clone(exec.runtime()),
        ));
        let res = datafusion::physical_plan::collect(Arc::clone(&retained.root), task_ctx).await;
        profile.fold_root(retained.root.as_ref());
        admitted.release();
        (res, owners)
    }

    /// Spawns a scan attempt over the 20,000-row fixture file on either the
    /// leader or follower path.
    fn spawn_scan_attempt(self: &Arc<Self>, scan_v2: bool, follower: bool) -> R3SpawnedAttempt {
        let harness = Arc::clone(self);
        let cancel_token = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
        let cancel_tx = Arc::clone(&cancel_token);
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_tx = Arc::clone(&ready);
        let handle = tokio::spawn(async move {
            let plan = harness.build_scan_plan(scan_v2, follower);
            if follower {
                harness
                    .run_follower_attempt(plan, cancel_tx, ready_tx)
                    .await
            } else {
                harness
                    .run_leader_attempt(
                        plan,
                        wyrd_spec::vala::api::QueryClass::Analytical,
                        "SELECT * FROM t",
                        "r4-cancel",
                        cancel_tx,
                        ready_tx,
                    )
                    .await
            }
        });
        R3SpawnedAttempt {
            handle,
            cancel_token,
            ready,
        }
    }

    /// Verifies that cancelling a follower blocked in prepared-index
    /// single-flight wait exits promptly without duplicating work while leader
    /// and survivor complete with all 20,000 rows.
    ///
    /// # Panics
    ///
    /// Panics if pause synchronization, miss-count stability, or row-count
    /// assertions fail.
    async fn verify_prepared_index_cancel(self: &Arc<Self>) {
        self.warehouse.storage().clear_data_cache_for_test();
        invalidate_opened_vortex_file_and_sync(&self.scan_path, *FIXTURE_TENANT);
        let idx_pause = crate::storage::file_cache::TestFlightPause::new();
        let _idx_guard = R3FlightPauseGuard(Arc::clone(&idx_pause));
        self.file_cache
            .set_prepared_index_pause(Some(Arc::clone(&idx_pause)));

        let leader = self.spawn_scan_attempt(true, false);
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            idx_pause.wait_leader_entered(),
        )
        .await
        .expect("idx leader must enter prepared_indexes pause");

        let cancelled = self.spawn_scan_attempt(true, true);
        let survivor = self.spawn_scan_attempt(true, false);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            idx_pause.wait_for_waiters(2),
        )
        .await
        .expect("both followers must enter prepared_indexes single-flight wait");

        let misses_before_cancel = self.file_cache.stats()[1].misses;
        cancelled.cancel_and_expect_err("prepared_indexes").await;
        assert_eq!(
            self.file_cache.stats()[1].misses,
            misses_before_cancel,
            "cancelled waiter must not trigger duplicate index build while leader is held"
        );

        idx_pause.release();
        self.file_cache.set_prepared_index_pause(None);
        assert_eq!(leader.join_row_count("idx leader").await, 20_000);
        assert_eq!(survivor.join_row_count("idx survivor").await, 20_000);
    }

    /// Verifies segment-unwrap single-flight cancellation for one `(label,
    /// scan_v2, follower)` binding mode.
    ///
    /// # Panics
    ///
    /// Panics if pause synchronization, cancellation, miss-count stability, or
    /// surviving row-count assertions fail.
    async fn verify_segment_unwrap_cancel(
        self: &Arc<Self>,
        label: &str,
        scan_v2: bool,
        follower: bool,
    ) {
        self.warehouse.storage().clear_data_cache_for_test();
        invalidate_opened_vortex_file_and_sync(&self.scan_path, *FIXTURE_TENANT);
        let seg_pause = crate::storage::file_cache::TestFlightPause::new();
        let _seg_guard = R3FlightPauseGuard(Arc::clone(&seg_pause));
        self.file_cache
            .set_unwrapped_segment_pause(Some(Arc::clone(&seg_pause)));

        let seg_leader = self.spawn_scan_attempt(scan_v2, follower);
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            seg_pause.wait_leader_entered(),
        )
        .await
        .unwrap_or_else(|_| panic!("{label}: seg leader must enter pause"));

        let seg_cancelled = self.spawn_scan_attempt(scan_v2, follower);
        let seg_survivor = self.spawn_scan_attempt(scan_v2, follower);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            seg_pause.wait_for_waiters(2),
        )
        .await
        .unwrap_or_else(|_| panic!("{label}: followers must enter unwrapped_segments wait"));

        let seg_misses_before = self.file_cache.stats()[0].misses;
        seg_cancelled.cancel_and_expect_err(label).await;
        assert_eq!(
            self.file_cache.stats()[0].misses,
            seg_misses_before,
            "{label}: cancelled segment waiter must not trigger duplicate decode while leader is held"
        );

        seg_pause.release();
        self.file_cache.set_unwrapped_segment_pause(None);
        assert_eq!(
            seg_leader.join_row_count(label).await,
            20_000,
            "{label} leader rows"
        );
        assert_eq!(
            seg_survivor.join_row_count(label).await,
            20_000,
            "{label} survivor rows"
        );
    }

    /// Writes the 8,192-row front-coded dictionary fixture file into the
    /// harness warehouse and returns `(schema, path, byte_len)`.
    ///
    /// # Panics
    ///
    /// Panics if batch construction, Vortex writing, or object-store put fails.
    async fn write_dict_agg_file(&self) -> (Arc<Schema>, Path, usize) {
        use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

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
        let dict_len = dict_bytes.len();
        self.warehouse
            .storage()
            .objects()
            .put(&dict_path, dict_bytes.into())
            .await
            .expect("put dict file");
        (dict_schema, dict_path, dict_len)
    }

    /// Spawns a leader `VortexAggregateExec` attempt over the front-coded
    /// dictionary fixture file.
    fn spawn_dict_agg_attempt(
        self: &Arc<Self>,
        schema: &Arc<Schema>,
        path: &Path,
        size: usize,
    ) -> R3SpawnedAttempt {
        let harness = Arc::clone(self);
        let schema = Arc::clone(schema);
        let path_str = path.to_string();
        let cancel_token = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
        let cancel_tx = Arc::clone(&cancel_token);
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_tx = Arc::clone(&ready);
        let handle = tokio::spawn(async move {
            let fused = r3_cancel_build_dict_agg_plan(
                Arc::clone(&harness.warehouse),
                schema,
                path_str,
                size,
            )
            .await;
            harness
                .run_leader_attempt(
                    fused,
                    wyrd_spec::vala::api::QueryClass::Interactive,
                    "SELECT cat, COUNT(*) FROM t GROUP BY cat",
                    "r4-dict-cancel",
                    cancel_tx,
                    ready_tx,
                )
                .await
        });
        R3SpawnedAttempt {
            handle,
            cancel_token,
            ready,
        }
    }

    /// Verifies that cancelling a waiter blocked on front-coded dictionary
    /// single-flight preparation exits promptly with zero duplicate builds or
    /// legacy fallbacks while leader and survivor return all 8 groups.
    ///
    /// # Panics
    ///
    /// Panics if pause synchronization, counter stability, or group-count
    /// assertions fail.
    async fn verify_dict_agg_cancel(self: &Arc<Self>) {
        let (dict_schema, dict_path, dict_len) = self.write_dict_agg_file().await;
        self.warehouse.storage().clear_data_cache_for_test();
        invalidate_opened_vortex_file_and_sync(&dict_path, *FIXTURE_TENANT);
        let dict_pause = crate::storage::file_cache::TestFlightPause::new();
        let _dict_guard = R3FlightPauseGuard(Arc::clone(&dict_pause));
        self.file_cache
            .set_flat_dict_pause(Some(Arc::clone(&dict_pause)));

        let d_leader = self.spawn_dict_agg_attempt(&dict_schema, &dict_path, dict_len);
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            dict_pause.wait_leader_entered(),
        )
        .await
        .expect("dict leader must enter flat_dicts pause");
        let d_cancelled = self.spawn_dict_agg_attempt(&dict_schema, &dict_path, dict_len);
        let d_survivor = self.spawn_dict_agg_attempt(&dict_schema, &dict_path, dict_len);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            dict_pause.wait_for_waiters(2),
        )
        .await
        .expect("dict followers must enter flat_dicts single-flight wait");

        let dict_misses_before = self.file_cache.stats()[2].misses;
        let dict_builds_before = self.file_cache.dict_hot_path_stats().flat_dict_builds;
        let dict_fallbacks_before = self.file_cache.dict_hot_path_stats().legacy_dict_fallbacks;
        d_cancelled.cancel_and_expect_err("flat_dicts").await;
        assert_eq!(
            self.file_cache.stats()[2].misses,
            dict_misses_before,
            "cancelled dict waiter must not start a duplicate FlatDict miss while leader is held"
        );
        assert_eq!(
            self.file_cache.dict_hot_path_stats().flat_dict_builds,
            dict_builds_before,
            "cancelled dict waiter must not start a duplicate FlatDict build while leader is held"
        );
        assert_eq!(
            self.file_cache.dict_hot_path_stats().legacy_dict_fallbacks,
            dict_fallbacks_before,
            "cancelled dict waiter must not fall back to default decode while leader is held"
        );

        dict_pause.release();
        self.file_cache.set_flat_dict_pause(None);
        assert_eq!(d_leader.join_row_count("d leader").await, 8);
        assert_eq!(d_survivor.join_row_count("d survivor").await, 8);
    }

    /// Verifies that a single-flight leader error wakes waiting followers so
    /// their retry populates the unwrapped-segment cache cleanly.
    ///
    /// # Panics
    ///
    /// Panics if pause synchronization, leader error, or follower retry checks
    /// fail.
    async fn verify_leader_error_recovery(&self) {
        let key_err = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r3_err_panic.vortex", None),
            segment_id: 1,
        };
        let err_pause = crate::storage::file_cache::TestFlightPause::new();
        let _guard = R3FlightPauseGuard(Arc::clone(&err_pause));
        self.file_cache
            .set_unwrapped_segment_pause(Some(Arc::clone(&err_pause)));
        let leader_err = tokio::task::spawn_blocking({
            let fc = Arc::clone(&self.file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(key_err, 64, || {
                    Err::<UnwrappedSegment, _>("boom")
                })
            }
        });
        err_pause.wait_leader_entered().await;
        let waiter_err = tokio::task::spawn_blocking({
            let fc = Arc::clone(&self.file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(key_err, 64, || {
                    Ok::<_, &str>(UnwrappedSegment {
                        bytes: ByteBuffer::copy_from(b"retried-after-error"),
                    })
                })
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            err_pause.wait_for_waiters(1),
        )
        .await
        .expect("waiter must enter");
        err_pause.release();
        self.file_cache.set_unwrapped_segment_pause(None);
        assert!(leader_err.await.expect("join").is_err());
        let retry_res = waiter_err
            .await
            .expect("waiter retry join")
            .expect("retry succeeds after leader error");
        assert!(matches!(retry_res, CacheOutcome::Cached(_)));
    }

    /// Verifies that a single-flight leader panic wakes waiting followers so
    /// their retry populates the unwrapped-segment cache cleanly.
    ///
    /// # Panics
    ///
    /// Panics if pause synchronization, leader panic detection, or follower
    /// retry checks fail.
    async fn verify_leader_panic_recovery(&self) {
        let key_panic = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r3_err_panic.vortex", None),
            segment_id: 2,
        };
        let panic_pause = crate::storage::file_cache::TestFlightPause::new();
        let _guard = R3FlightPauseGuard(Arc::clone(&panic_pause));
        self.file_cache
            .set_unwrapped_segment_pause(Some(Arc::clone(&panic_pause)));
        let leader_panic = tokio::task::spawn_blocking({
            let fc = Arc::clone(&self.file_cache);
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
            let fc = Arc::clone(&self.file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(key_panic, 64, || {
                    Ok::<_, &str>(UnwrappedSegment {
                        bytes: ByteBuffer::copy_from(b"retried-after-panic"),
                    })
                })
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            panic_pause.wait_for_waiters(1),
        )
        .await
        .expect("waiter must enter");
        panic_pause.release();
        self.file_cache.set_unwrapped_segment_pause(None);
        assert!(leader_panic.await.is_err());
        let retry_panic_res = waiter_panic
            .await
            .expect("waiter panic retry join")
            .expect("retry succeeds after leader panic");
        assert!(matches!(retry_panic_res, CacheOutcome::Cached(_)));
    }
}

/// Weak handles on every per-attempt owner one finished leader attempt bound.
///
/// The cancellation token has no weak handle of its own; it lives only in the
/// attempt lock, in the bindings' grant, and in each scan leaf's attempt slot
/// beside the memory pool, so those three releasing is the token releasing.
/// The live-dispatch slot and the degraded accumulator are owned by the
/// bindings; the diagnostic accumulator is the attempt's own query profile.
/// Builds one populated [`super::live::LiveDispatch`] and a weak handle to its
/// underlying [`super::dispatcher::FragmentDispatcher`] for attempt-isolation
/// assertions.
fn populated_live_dispatch(
    admitted: &super::admission::AdmittedQueryGuard,
    tenant_id: uuid::Uuid,
    perm_digest: &super::QueryAuditDigest,
    deadline: std::time::Instant,
) -> (
    super::live::LiveDispatch,
    std::sync::Weak<super::dispatcher::FragmentDispatcher>,
) {
    let dispatcher = Arc::new(super::dispatcher::FragmentDispatcher::new(Arc::new(
        super::dispatcher::OraclePeerTransportDirectory::new(admitted.leader.node_id, None, None),
    )));
    let weak = Arc::downgrade(&dispatcher);
    let dispatch = super::live::LiveDispatch::new(
        dispatcher,
        super::dispatcher::DispatchContext {
            query_id: admitted.query_id,
            leader_node_id: admitted.leader.node_id,
            leader_fence: admitted.leader.fencing_token,
            tenant_id,
            query_class: wyrd_spec::vala::api::QueryClass::Interactive,
            permission_digest: perm_digest.as_str().to_owned(),
            cancellation: admitted.cancellation.clone(),
            deadline: tokio::time::Instant::from_std(deadline),
        },
    );
    (dispatch, weak)
}

/// Weak references to every per-attempt owner bound onto a restored plan.
struct AttemptOwners {
    /// The grant's runtime, owning its private memory view and spill share.
    runtime: std::sync::Weak<datafusion::execution::runtime_env::RuntimeEnv>,
    /// The grant's memory view, bound onto every scan leaf with the token.
    memory_pool: std::sync::Weak<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// The session's one attempt lock, holding the attempt and its token.
    attempt_lock: std::sync::Weak<bifrost_execution::attempt::ExecutionAttemptLock>,
    /// Oracle's bindings: the grant, its token, and the live-dispatch slot.
    bindings: std::sync::Weak<super::bindings::OracleExecutionBindings>,
    /// The degraded-source accumulator the terminal reads.
    degraded: std::sync::Weak<std::sync::Mutex<Vec<super::DegradedPartition>>>,
    /// The populated live fragment dispatcher bound on this attempt.
    live_dispatcher: std::sync::Weak<super::dispatcher::FragmentDispatcher>,
}

impl AttemptOwners {
    /// Asserts nothing retained any of the attempt's owners past it.
    ///
    /// # Panics
    ///
    /// Panics naming the first owner that still upgrades.
    fn assert_released(&self, label: &str) {
        assert!(
            self.runtime.upgrade().is_none(),
            "{label}: runtime retained"
        );
        assert!(
            self.memory_pool.upgrade().is_none(),
            "{label}: memory pool retained"
        );
        assert!(
            self.attempt_lock.upgrade().is_none(),
            "{label}: attempt lock and cancellation retained"
        );
        assert!(
            self.bindings.upgrade().is_none(),
            "{label}: grant and live dispatch retained"
        );
        assert!(
            self.live_dispatcher.upgrade().is_none(),
            "{label}: populated live dispatcher retained"
        );
        assert!(
            self.degraded.upgrade().is_none(),
            "{label}: degraded accumulator retained"
        );
    }
}

impl R3CancelTestHarness {
    /// Runs `plan` as one admitted leader attempt and returns its row count
    /// and the cancellation token the attempt was admitted with.
    ///
    /// # Panics
    ///
    /// Panics if admission, the audited bind, or execution fails.
    async fn run_scan_attempt_to_completion(
        &self,
        plan: Arc<dyn ExecutionPlan>,
    ) -> (usize, CancellationToken) {
        let cancel = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
        let batches = self
            .run_leader_attempt(
                plan,
                wyrd_spec::vala::api::QueryClass::Analytical,
                "SELECT * FROM t",
                "template-attempt",
                Arc::clone(&cancel),
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
            .expect("attempt completes");
        let token = cancel
            .lock()
            .expect("lock")
            .take()
            .expect("admission publishes the attempt token");
        (batches.iter().map(RecordBatch::num_rows).sum(), token)
    }
}

/// A cold plan and two instances restored from its cached template each run
/// under their own admitted attempt. Releasing an attempt cancels its token,
/// so a restore that retained an earlier attempt's cancellation would fail
/// as cancelled; every warm restore instead binds afresh and returns all rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restored_templates_bind_a_fresh_attempt_each_execution() {
    let harness = R3CancelTestHarness::new().await;
    let cold = harness.build_scan_plan(true, false);
    let template = super::prepare_cached_physical_plan(&cold, Vec::new(), 1, 0, false)
        .expect("a Vortex scan is cacheable");
    let (cold_rows, mut stale_cancel) = harness.run_scan_attempt_to_completion(cold).await;
    assert_eq!(cold_rows, 20_000);

    for warm_attempt in 0..2 {
        assert!(
            stale_cancel.is_cancelled(),
            "a released attempt's token is cancelled before warm attempt {warm_attempt}"
        );
        let warm =
            super::restore_cached_physical_plan(&template, &harness.warehouse, *FIXTURE_TENANT)
                .expect("restore cached template");
        let (warm_rows, warm_cancel) = harness.run_scan_attempt_to_completion(warm).await;
        assert_eq!(warm_rows, 20_000, "warm attempt {warm_attempt}");
        stale_cancel = warm_cancel;
    }
}

/// Production caches a template and executes only instances restored from
/// it. Once attempt 1's restored instance and handles drop while the template
/// stays cached, nothing still holds attempt 1's runtime, memory pool, attempt
/// lock (its cancellation), grant, live-dispatch slot, degraded accumulator,
/// or query profile; attempt 2 then runs a second restored instance cleanly on
/// fresh owners, its token live while attempt 1's is cancelled.
///
/// The process's first scan pins its attempt's memory view through an owner
/// outside the template (dropping the template does not release it), so an
/// unrelated warm-up attempt runs first and the template is proved against
/// attempts that only its own retention could pin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cached_template_retains_no_owner_of_a_finished_attempt() {
    let harness = R3CancelTestHarness::new().await;
    let cold = harness.build_scan_plan(true, false);
    let template = super::prepare_cached_physical_plan(&cold, Vec::new(), 1, 0, false)
        .expect("a Vortex scan is cacheable");
    // Production returns the restored instance and drops the cold root.
    drop(cold);
    let (warm_up_rows, _) = harness
        .run_scan_attempt_to_completion(harness.build_scan_plan(true, false))
        .await;
    assert_eq!(warm_up_rows, 20_000);
    let restore = || {
        super::restore_cached_physical_plan(&template, &harness.warehouse, *FIXTURE_TENANT)
            .expect("restore cached template")
    };
    let run = |plan: Arc<dyn ExecutionPlan>, profile: Arc<super::profile::QueryProfile>| {
        let harness = &harness;
        async move {
            let cancel = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
            let published = Arc::clone(&cancel);
            let (batches, owners) = harness
                .run_observed_leader_attempt(
                    plan,
                    (
                        wyrd_spec::vala::api::QueryClass::Analytical,
                        "SELECT * FROM t",
                        "template-isolation",
                    ),
                    &profile,
                    move |token| {
                        assert!(!token.is_cancelled(), "each attempt admits a live token");
                        *published.lock().expect("lock") = Some(token.clone());
                    },
                )
                .await;
            let rows: usize = batches
                .expect("attempt completes")
                .iter()
                .map(RecordBatch::num_rows)
                .sum();
            let token = cancel
                .lock()
                .expect("lock")
                .take()
                .expect("token published");
            (rows, token, owners, Arc::downgrade(&profile))
        }
    };

    let first_profile = Arc::new(super::profile::QueryProfile::with_options(true, true));
    let (first_rows, first_cancel, first_owners, first_profile) =
        run(restore(), first_profile).await;
    assert_eq!(first_rows, 20_000);
    assert!(first_cancel.is_cancelled(), "release cancels attempt 1");
    first_owners.assert_released("attempt 1 with the template cached");
    assert!(
        first_profile.upgrade().is_none(),
        "attempt 1: diagnostic accumulator retained"
    );

    let second_profile = Arc::new(super::profile::QueryProfile::with_options(true, true));
    let (second_rows, second_cancel, second_owners, _) = run(restore(), second_profile).await;
    assert_eq!(
        second_rows, 20_000,
        "attempt 2 never observes attempt 1's cancelled token"
    );
    assert!(second_cancel.is_cancelled(), "release cancels attempt 2");
    // A live weak handle pins its allocation, so equal addresses would mean
    // attempt 2 reused one of attempt 1's owners.
    assert!(!std::sync::Weak::ptr_eq(
        &first_owners.runtime,
        &second_owners.runtime
    ));
    assert!(!std::sync::Weak::ptr_eq(
        &first_owners.memory_pool,
        &second_owners.memory_pool
    ));
    assert!(!std::sync::Weak::ptr_eq(
        &first_owners.attempt_lock,
        &second_owners.attempt_lock
    ));
    assert!(!std::sync::Weak::ptr_eq(
        &first_owners.bindings,
        &second_owners.bindings
    ));
    assert!(!std::sync::Weak::ptr_eq(
        &first_owners.live_dispatcher,
        &second_owners.live_dispatcher
    ));
    second_owners.assert_released("attempt 2 with the template cached");
    drop(template);
}

/// R3 proof for FIND-R12-04: real query-attempt cancellation propagates to
/// waiters blocked in segment, dictionary, and prepared-index single-flight
/// preparation across V2, V1, and follower bindings without starting
/// duplicate work, while surviving attempts receive the leader's result and
/// leader errors/panics wake waiters cleanly for subsequent retries.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn r3_query_attempt_cancel_reaches_preparation_waiters() {
    let harness = R3CancelTestHarness::new().await;
    // 1. Prepared-index single-flight wait on real opener (`validate_file` / `ensure_prepared_index`).
    harness.verify_prepared_index_cancel().await;
    // 2. Segment unwrap wait across V2, V1 (`scan_v2=false`), and follower (`bind_warehouse_source`).
    for (label, scan_v2, follower) in [
        ("V2", true, false),
        ("V1", false, false),
        ("follower", true, true),
    ] {
        harness
            .verify_segment_unwrap_cancel(label, scan_v2, follower)
            .await;
    }
    // 3. Dictionary preparation wait through real front-coded file + VortexAggregateExec.
    harness.verify_dict_agg_cancel().await;
    // 4. Leader error and panic recovery controls wake waiting followers for retry.
    harness.verify_leader_error_recovery().await;
    harness.verify_leader_panic_recovery().await;
}
