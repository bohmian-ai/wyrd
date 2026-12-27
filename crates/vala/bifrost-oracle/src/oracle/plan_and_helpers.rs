/// Key components identifying one snapshot-pinned physical plan template cache
/// entry for a single query execution.
struct PhysicalPlanKeyParts {
    /// Cacheable query parameters bound for the statement.
    params: Vec<planner::CacheableQueryParam>,
    /// Pinned `(table_uid, schema_id, snapshot_id)` tuple per cut table.
    snapshots: Vec<(TableUid, i32, Option<i64>)>,
    /// Verification row-scope discriminator derived from `context` and cuts.
    verification_scope: planner::VerificationRowScope,
    /// Service population discriminator derived from `context`.
    service_population: planner::ServicePopulationScope,
}

impl PhysicalPlanKeyParts {
    /// Computes the snapshot-pinned cache key components for `request` over
    /// what `planned` pinned.
    fn build(
        context: &AuthorizedQueryContext,
        request: &BifrostQueryRequest,
        planned: &PlannedSqlCut,
    ) -> Self {
        let cuts = planned.cuts.as_slice();
        Self {
            params: planner::CacheableQueryParam::from_slice(&request.params),
            snapshots: cuts
                .iter()
                .map(|cut| {
                    (
                        cut.table_uid,
                        cut.iceberg_table.metadata().current_schema_id(),
                        cut.iceberg_table.metadata().current_snapshot_id(),
                    )
                })
                .collect(),
            verification_scope: planner::VerificationRowScope::for_query(
                context,
                cuts,
                planned.access,
            ),
            service_population: planner::ServicePopulationScope::for_context(context),
        }
    }
}

/// Already-probed listing scopes and live discovery reused across cold planning.
type ProbedLiveDiscovery = (Vec<(String, crate::scan_sizing::ScanScope)>, LiveDiscovery);

/// Outcome of probing the persisted-only physical plan template cache before
/// cold planning.
enum PhysicalTemplateProbe {
    /// Cache hit verified against live discovery and freshly restored.
    Restored(RetainedPhysicalPlan),
    /// Live discovery proved at least one pinned table cut stale; caller must
    /// repin from Postgres.
    StaleCut,
    /// Cache miss or live routes present; carries any already-probed live
    /// discovery so cold planning can reuse it when scopes match.
    Miss(Option<ProbedLiveDiscovery>),
}

/// Maps a terminal Scribe live-stream listing refusal to the public
/// [`BifrostError`] contract and logs the diagnostic warning.
fn map_tail_listing_refusal(table: &str, error: TailReadError) -> BifrostError {
    tracing::warn!(
        table = %table,
        ?error,
        "Oracle fails a query whose live stream listing was refused"
    );
    match error {
        TailReadError::DeadlineElapsed => BifrostError::QueryTimeout,
        TailReadError::Authorization { .. } | TailReadError::Binding => {
            BifrostError::QueryPeerSecurity
        }
        _ => BifrostError::QueryExecutionFailed,
    }
}

/// Packages discovered live routes and their owned Scribe capture leases for
/// one table binding against the frozen `roster`.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when a discovered route names
/// a Scribe node absent from `roster`.
fn build_live_table_routes(
    discovery: &Arc<dyn TailStreamDiscovery>,
    roster: &OracleQueryAttemptRoster,
    binding: wyrd_spec::vala::api::TenantTableBinding,
    routes: Vec<tail_discovery::DiscoveredTailRoute>,
    deadline: Instant,
) -> Result<live::LiveTableRoutes, BifrostError> {
    let mut captures = Vec::<(OracleQueryParticipant, uuid::Uuid)>::new();
    for route in &routes {
        if !captures.iter().any(|(_, id)| *id == route.capture_id)
            && let Some(scribe) = roster
                .scribes()
                .iter()
                .find(|scribe| scribe.node_id == route.stream.node_id)
        {
            captures.push((scribe.clone(), route.capture_id));
        }
    }
    // Owned before any fallible step, so an error below releases them.
    let captures = Arc::new(live::LiveCaptures::new(
        Arc::clone(discovery),
        binding.clone(),
        roster.attempt_id().as_uuid(),
        captures,
        deadline,
    ));
    let routes = routes
        .into_iter()
        .map(|route| {
            let endpoint = roster
                .scribes()
                .iter()
                .find(|scribe| scribe.node_id == route.stream.node_id)
                .map(|scribe| scribe.endpoint.clone())
                .ok_or(BifrostError::QueryExecutionFailed)?;
            Ok(live::LiveScribeRoute {
                node_id: route.stream.node_id,
                writer_epoch: route.stream.writer_epoch,
                endpoint,
                time_partition: route.time_partition,
                bytes: route.bytes,
                capture_id: route.capture_id,
            })
        })
        .collect::<Result<Vec<_>, BifrostError>>()?;
    Ok(live::LiveTableRoutes {
        binding,
        routes,
        captures,
    })
}

/// Extracts the underlying [`vortex_datafusion::VortexSource`] and pre-pruned
/// metric set from any supported Vortex leaf operator.
fn extract_vortex_leaf_source(
    any: &dyn std::any::Any,
) -> Option<(
    &vortex_datafusion::VortexSource,
    &datafusion::physical_plan::metrics::ExecutionPlanMetricsSet,
)> {
    if let Some(agg) = any.downcast_ref::<fused::FusedScalarAggregateExec>() {
        return Some((
            agg.vortex_source(),
            agg.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDictGroupExec>() {
        return Some((
            agg.vortex_source(),
            agg.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDistinctRidersExec>() {
        return Some((
            agg.vortex_source(),
            agg.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedTwoPassTopKExec>() {
        return Some((
            agg.vortex_source(),
            agg.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedUnorderedLimitExec>() {
        return Some((
            agg.vortex_source(),
            agg.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(topk) = any.downcast_ref::<fused::VortexTopKScanExec>() {
        return Some((
            topk.phase1_vortex_source(),
            topk.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(agg) = any.downcast_ref::<vortex_engine::VortexAggregateExec>() {
        return Some((
            agg.vortex_source(),
            agg.file_scan_config().file_source().metrics(),
        ));
    }
    if let Some(exec) = any.downcast_ref::<datafusion::datasource::source::DataSourceExec>()
        && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
        )
        && let Some(source) = (config.file_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<vortex_datafusion::VortexSource>()
    {
        return Some((source, config.file_source().metrics()));
    }
    None
}

/// Walks `plan` in post-order (matching `TreeNode::transform_up`), validating
/// that no node prevents safe reset-and-reuse and encoding every `VortexSource`
/// leaf for fresh per-execution decoding.
fn collect_cacheable_vortex_leaves(
    plan: &Arc<dyn ExecutionPlan>,
    leaves: &mut Vec<planner::CachedVortexLeaf>,
) -> bool {
    for child in plan.children() {
        if !collect_cacheable_vortex_leaves(child, leaves) {
            return false;
        }
    }
    let any = plan.as_ref() as &dyn std::any::Any;
    if any.is::<live::LiveScribeExec>()
        || any.is::<datafusion_distributed::DistributedExec>()
        || any.is::<datafusion_distributed::DistributedLeafExec>()
        || any.is::<datafusion::physical_plan::recursive_query::RecursiveQueryExec>()
    {
        return false;
    }
    if let Some(filter) = any.downcast_ref::<datafusion::physical_plan::filter::FilterExec>()
        && physical_expr_has_dynamic_filter(filter.predicate())
    {
        return false;
    }
    if let Some((source, metrics)) = extract_vortex_leaf_source(any) {
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) = extract_pre_pruned_metrics(metrics);
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
    }
    true
}

/// Builds a snapshot-pinned [`planner::PhysicalPlanTemplate`] from `root` when
/// every node in `root` can be safely reset and reused across executions.
fn prepare_cached_physical_plan(
    root: &Arc<dyn ExecutionPlan>,
    listing_scopes: Vec<(String, crate::scan_sizing::ScanScope)>,
    target_partitions: usize,
    sized_row_groups: u64,
    touches_gateway_payload: bool,
) -> Option<planner::PhysicalPlanTemplate> {
    let mut vortex_leaves = Vec::new();
    if !collect_cacheable_vortex_leaves(root, &mut vortex_leaves) {
        return None;
    }
    Some(planner::PhysicalPlanTemplate {
        plan: Arc::clone(root),
        vortex_leaves,
        listing_scopes,
        target_partitions,
        sized_row_groups,
        touches_gateway_payload,
    })
}

/// Consumes the next cached Vortex leaf descriptor in post-order traversal.
///
/// # Errors
///
/// Returns an internal `DataFusion` error when the restored plan visits more
/// Vortex leaves than were captured in `leaves`.
fn next_cached_vortex_leaf<'a>(
    leaves: &'a [planner::CachedVortexLeaf],
    leaf_index: &mut usize,
) -> datafusion::error::Result<&'a planner::CachedVortexLeaf> {
    let leaf = leaves.get(*leaf_index).ok_or_else(|| {
        DataFusionError::Internal("cached physical plan vortex leaf count mismatch".to_owned())
    })?;
    *leaf_index += 1;
    Ok(leaf)
}

/// Rebinds one cached [`vortex_datafusion::VortexSource`] to `storage` and
/// `tenant` with fresh metric registries and restores its pre-pruned counts.
fn bind_restored_vortex_source(
    source: &vortex_datafusion::VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    leaf: &planner::CachedVortexLeaf,
) -> Arc<vortex_datafusion::VortexSource> {
    let bound =
        vortex_scan::bind_warehouse_vortex_source_fresh(source, storage, tenant, leaf.cache_writes);
    restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
    bound
}

/// Rebinds a single cached Vortex leaf operator node when `node` is one of the
/// supported Vortex execution plans, returning `Ok(None)` for non-leaf nodes.
///
/// # Errors
///
/// Returns a `DataFusion` error when `template.vortex_leaves` is exhausted.
fn restore_cached_vortex_node(
    node: &Arc<dyn ExecutionPlan>,
    template: &planner::PhysicalPlanTemplate,
    leaf_index: &mut usize,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) -> datafusion::error::Result<Option<Arc<dyn ExecutionPlan>>> {
    let any = node.as_ref() as &dyn std::any::Any;
    if let Some(agg) = any.downcast_ref::<fused::FusedScalarAggregateExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(agg.vortex_source(), storage, tenant, leaf);
        return Ok(Some(agg.rebind_vortex_source(bound)));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDictGroupExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(agg.vortex_source(), storage, tenant, leaf);
        return Ok(Some(agg.rebind_vortex_source(bound)));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDistinctRidersExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(agg.vortex_source(), storage, tenant, leaf);
        return Ok(Some(agg.rebind_vortex_source(bound)));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedTwoPassTopKExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(agg.vortex_source(), storage, tenant, leaf);
        return Ok(Some(agg.rebind_vortex_source(bound)));
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedUnorderedLimitExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(agg.vortex_source(), storage, tenant, leaf);
        return Ok(Some(agg.rebind_vortex_source(bound)));
    }
    if let Some(topk) = any.downcast_ref::<fused::VortexTopKScanExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let rebound = topk
            .rebind_vortex_sources(|src| bind_restored_vortex_source(src, storage, tenant, leaf));
        return Ok(Some(rebound));
    }
    if let Some(agg) = any.downcast_ref::<vortex_engine::VortexAggregateExec>() {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(agg.vortex_source(), storage, tenant, leaf);
        return Ok(Some(agg.rebind_vortex_source(bound)));
    }
    if let Some(exec) = any.downcast_ref::<datafusion::datasource::source::DataSourceExec>()
        && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
        )
        && let Some(vortex) = (config.file_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<vortex_datafusion::VortexSource>()
    {
        let leaf = next_cached_vortex_leaf(&template.vortex_leaves, leaf_index)?;
        let bound = bind_restored_vortex_source(vortex, storage, tenant, leaf);
        let mut rebound_config = config.clone();
        rebound_config.file_source =
            bound as Arc<dyn datafusion::datasource::physical_plan::FileSource>;
        return Ok(Some(
            datafusion::datasource::source::DataSourceExec::from_data_source(rebound_config),
        ));
    }
    Ok(None)
}

/// Restores a fresh, isolated [`ExecutionPlan`] from `template` for one
/// execution under `tenant`.
///
/// Every `VortexSource` leaf (plain `DataSourceExec`, fused
/// `VortexAggregateExec`, or fused `VortexTopKScanExec`) is cloned in-memory
/// with fresh metric registries and bound to `storage` + `tenant`, avoiding
/// protobuf round-tripping and redundant plan fusion; every other operator is
/// reset via [`ExecutionPlan::reset_state`].
///
/// # Errors
///
/// Returns any `DataFusion` reset error so the caller can fall back to fresh
/// physical planning.
fn restore_cached_physical_plan(
    template: &planner::PhysicalPlanTemplate,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
    use datafusion::common::tree_node::{Transformed, TreeNode as _};

    let mut leaf_index = 0_usize;
    let restored = Arc::clone(&template.plan)
        .transform_up(|node| {
            if let Some(rebound) =
                restore_cached_vortex_node(&node, template, &mut leaf_index, storage, tenant)?
            {
                return Ok(Transformed::yes(rebound));
            }
            let reset = Arc::clone(&node).reset_state()?;
            Ok(Transformed::yes(reset))
        })?
        .data;
    if leaf_index != template.vortex_leaves.len() {
        return Err(DataFusionError::Internal(
            "cached physical plan left unconsumed Vortex leaves".to_owned(),
        ));
    }
    Ok(restored)
}

/// Strips every `TableScan::source` from `plan`, replacing it with DataFusion's
/// schema-only [`LogicalTableSource`](datafusion::logical_expr::LogicalTableSource)
/// so caching the template never retains cut-scoped providers, live captures,
/// or Scribe leases.
fn strip_logical_plan_sources(
    plan: datafusion::logical_expr::LogicalPlan,
) -> Option<datafusion::logical_expr::LogicalPlan> {
    use datafusion::common::tree_node::Transformed;
    use datafusion::logical_expr::{LogicalPlan, LogicalTableSource};

    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::TableScan(mut scan) => {
            let schema = scan.source.schema();
            scan.source = Arc::new(LogicalTableSource::new(schema));
            Ok(Transformed::yes(LogicalPlan::TableScan(scan)))
        }
        other => Ok(Transformed::no(other)),
    })
    .ok()
    .map(|transformed| transformed.data)
}

/// The providers one cut is planned over.
struct CutProviders {
    /// Every pinned table as it is stored, which live routes attach to.
    stored: Vec<Arc<OracleTableProvider>>,
    /// What the statement reads under each qualified table name.
    named: Vec<(String, Arc<dyn TableProvider>)>,
}

/// Rebinds every `TableScan::source` in a cached pre-bind `LogicalPlan` to
/// what the current cut `named` its tables.
///
/// Returns `None` if any `TableScan` cannot be matched to one, so the
/// caller falls back to fresh `statement_to_plan`.
fn rebind_logical_plan_sources(
    plan: datafusion::logical_expr::LogicalPlan,
    named: &[(String, Arc<dyn TableProvider>)],
) -> Option<datafusion::logical_expr::LogicalPlan> {
    use datafusion::common::tree_node::Transformed;
    use datafusion::datasource::provider_as_source;
    use datafusion::logical_expr::LogicalPlan;

    let mut matched_all = true;
    let transformed = plan
        .transform_up_with_subqueries(|node| match node {
            LogicalPlan::TableScan(mut scan) => {
                let target = scan.table_name.to_string();
                if let Some((_, provider)) = named.iter().find(|(name, _)| *name == target) {
                    scan.source = provider_as_source(Arc::clone(provider));
                    Ok(Transformed::yes(LogicalPlan::TableScan(scan)))
                } else {
                    matched_all = false;
                    Ok(Transformed::no(LogicalPlan::TableScan(scan)))
                }
            }
            other => Ok(Transformed::no(other)),
        })
        .ok()?;
    matched_all.then_some(transformed.data)
}

/// Converts the request's typed bind values to DataFusion scalars, in order.
fn bind_values(params: &[QueryParam]) -> Vec<ScalarValue> {
    params
        .iter()
        .map(|param| match param {
            QueryParam::Null => ScalarValue::Null,
            QueryParam::Bool(value) => ScalarValue::Boolean(Some(*value)),
            QueryParam::Int(value) => ScalarValue::Int64(Some(*value)),
            QueryParam::Float(value) => ScalarValue::Float64(Some(*value)),
            QueryParam::String(value) => ScalarValue::Utf8(Some(value.clone())),
        })
        .collect()
}

/// Test-support observation of the one shared physical-build convergence point.
///
/// Process-local because every entry point that can build a root — production
/// classification and the attempt lease alike — runs inside the pod
/// under observation. A journey differences the total across one serialized
/// request, so it needs no per-query key and retains no event list.
#[cfg(feature = "test-support")]
static PHYSICAL_BUILDS: PhysicalBuildObservation = PhysicalBuildObservation {
    total: AtomicU64::new(0),
    latest_cut_fingerprint: std::sync::Mutex::new(String::new()),
};

/// Counted builds and the membership digest the most recent one ran against.
#[cfg(feature = "test-support")]
struct PhysicalBuildObservation {
    /// Physical roots this process has begun building since start.
    total: AtomicU64,
    /// Canonical roster digest the most recent build entered with.
    latest_cut_fingerprint: std::sync::Mutex<String>,
}

/// Records one entry into the shared physical builder.
///
/// Called from [`Oracle::build_physical_root`] alone, before anything in that
/// build can fail, so an attempt that never reaches a root is still counted:
/// the observable fact is that a build was entered, which is what makes a
/// second ordinal, repin, or replan visible without one existing.
#[cfg(feature = "test-support")]
fn record_physical_build(cut_fingerprint: &str) {
    PHYSICAL_BUILDS.total.fetch_add(1, Ordering::Relaxed);
    let mut latest = PHYSICAL_BUILDS
        .latest_cut_fingerprint
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    latest.clear();
    latest.push_str(cut_fingerprint);
}

/// Returns this process's physical-build total and latest membership digest.
#[cfg(feature = "test-support")]
#[must_use]
pub fn physical_build_observation_for_test() -> (u64, String) {
    let total = PHYSICAL_BUILDS.total.load(Ordering::Relaxed);
    let latest = PHYSICAL_BUILDS
        .latest_cut_fingerprint
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (total, latest)
}

/// Physical-template restores served by this process, for journeys that must
/// prove a statement took the warm template path rather than replanning.
#[cfg(feature = "test-support")]
static PHYSICAL_TEMPLATE_RESTORES: AtomicU64 = AtomicU64::new(0);

/// Resets and returns this process's physical-template restore count.
#[cfg(feature = "test-support")]
pub fn reset_physical_template_restores_for_test() -> u64 {
    PHYSICAL_TEMPLATE_RESTORES.swap(0, Ordering::SeqCst)
}

/// Computes the fingerprint a follower scan assignment must carry for a schema.
///
/// Every input is an Iceberg provider schema, which is Iceberg's one Arrow
/// form, so the fingerprint is taken exactly as spelled.
///
/// Every component that builds or validates a `FollowerScanAssignment` must use
/// this function; the follower compares its own result against the assignment's
/// value after resolving the provider, so an independently derived fingerprint
/// is rejected on any spelling difference.
#[must_use]
pub fn assignment_schema_fingerprint(schema: &Schema) -> String {
    hex::encode(SchemaFingerprint::from_arrow_schema(schema).as_ref())
}

/// Registers one table beneath its explicit Wyrd catalog/schema hierarchy.
///
/// `DataFusion` does not synthesize catalog providers when a three-part table
/// reference is registered. Oracle therefore creates the tenant-free logical
/// hierarchy (`bifrost.<domain>.<table>`) explicitly while the provider itself
/// remains bound to the authenticated tenant's physical cut.
///
/// # Errors
///
/// Returns a stable planning failure when the logical namespace is malformed
/// or `DataFusion` rejects a duplicate/incompatible schema or table.
#[cfg(test)]
fn register_session_table(
    session: &SessionContext,
    binding: &TenantTableBinding,
    provider: Arc<dyn TableProvider>,
) -> Result<(), BifrostError> {
    let schema_name = binding
        .logical_namespace
        .strip_prefix("bifrost.")
        .filter(|name| !name.is_empty())
        .ok_or(BifrostError::QueryExecutionFailed)?;
    let catalog = session.catalog("bifrost").unwrap_or_else(|| {
        let catalog: Arc<dyn CatalogProvider> = Arc::new(MemoryCatalogProvider::new());
        session.register_catalog("bifrost", Arc::clone(&catalog));
        catalog
    });
    let schema = if let Some(schema) = catalog.schema(schema_name) {
        schema
    } else {
        let schema = Arc::new(MemorySchemaProvider::new());
        catalog
            .register_schema(schema_name, schema.clone())
            .map_err(|error| map_datafusion_error(&error))?;
        schema
    };
    let alias = Arc::clone(&provider);
    schema
        .register_table(binding.table_name.clone(), provider)
        .map_err(|error| map_datafusion_error(&error))?;
    // DataFusion treats a quoted dotted identifier (`"bifrost.traces.spans"`)
    // as one table in its default `datafusion.public` catalog. Keep this
    // private alias alongside the canonical `bifrost.traces.spans` hierarchy so
    // both public SQL spellings resolve to the same authenticated provider.
    session
        .register_table(TableReference::bare(binding.table_ref.fqn()), alias)
        .map_err(|error| map_datafusion_error(&error))?;
    Ok(())
}

/// Stream of terminal-aware logical query frames.
pub type OracleFrameStream = dyn Stream<Item = Result<QueryStreamFrame, BifrostError>> + Send;

/// Returns a terminal failed frame for a late execution error.
///
/// This entry is for failures that never reached Analytical selection, so the
/// terminal names [`QueryClass::Interactive`]: REQ-002 makes selection
/// irreversible, and a caller must never read a path the server did not run.
#[must_use]
pub fn failed_terminal(error: BifrostError, row_count: u64) -> QueryTerminalFrame {
    failed_terminal_on_path(error, row_count, QueryClass::Interactive)
}

/// Returns a contract-valid failed terminal naming every source tier.
///
/// `query_class` is the path the stream had already selected, so a failure
/// after Analytical selection reports `Analytical` rather than silently
/// presenting itself as an Interactive failure. A failed terminal carries no
/// live-loss warning: the failure, not a degraded source, is the result.
fn failed_terminal_on_path(
    error: BifrostError,
    row_count: u64,
    query_class: QueryClass,
) -> QueryTerminalFrame {
    let source_completion = [
        QuerySource::Iceberg,
        QuerySource::HotSealed,
        QuerySource::LiveTail,
    ]
    .map(|source| SourceCompletion {
        source,
        outcome: SourceCompletionOutcome::Complete,
    })
    .to_vec();
    QueryTerminalFrame {
        outcome: QueryTerminalOutcome::Failed,
        query_class,
        row_count,
        warnings: Vec::new(),
        source_completion,
        error: Some(Box::new(WyrdError::from(error).problem())),
        // A failed stream never finished its Arrow IPC stream, so there is no
        // end-of-stream delta to report.
        arrow_ipc_eos: Vec::new(),
        profile: None,
    }
}

/// Parses one exact SQL query and returns it with its distinct canonical table
/// references.
///
/// The returned statement is the only parse of the request inside the
/// executing Oracle: planning lowers it rather than parsing the SQL again.
///
/// # Errors
///
/// Returns invalid SQL for parse failures, non-query statements, unknown
/// namespaces, unsafe names, or a statement that references no Bifrost table.
fn parse_select(sql: &str) -> Result<(DfStatement, Vec<TableRef>), BifrostError> {
    let statements = DFParser::parse_sql(sql).map_err(|error| BifrostError::QueryInvalidSql {
        detail: format!("parse error: {error}"),
    })?;
    if statements.len() != 1 {
        return Err(BifrostError::QueryInvalidSql {
            detail: format!(
                "exactly one SELECT statement is required; found {}",
                statements.len()
            ),
        });
    }
    let statement = statements
        .into_iter()
        .next()
        .ok_or_else(|| BifrostError::QueryInvalidSql {
            detail: "exactly one SELECT statement is required".to_owned(),
        })?;
    if let DfStatement::Explain(explain) = &statement {
        let options = &explain.options;
        if options.verbose
            || options.format.is_some()
            || options.analyze_level.is_some()
            || options.analyze_categories.is_some()
            || options.show_statistics.is_some()
        {
            return Err(BifrostError::QueryInvalidSql {
                detail: "EXPLAIN accepts only the optional ANALYZE keyword".to_owned(),
            });
        }
    }
    let select = explained_select(&statement);
    if !matches!(select, DfStatement::Statement(inner) if matches!(**inner, SqlStatement::Query(_)))
    {
        return Err(BifrostError::QueryInvalidSql {
            detail: "only a single SELECT statement, or one EXPLAIN [ANALYZE] of it, is supported"
                .to_owned(),
        });
    }
    let (relations, _) =
        resolve_table_references(select, true).map_err(|error| BifrostError::QueryInvalidSql {
            detail: format!("table reference error: {error}"),
        })?;
    if relations.is_empty() {
        return Err(BifrostError::QueryInvalidSql {
            detail: "query must reference at least one Bifrost table".to_owned(),
        });
    }
    relations
        .into_iter()
        .map(|reference| {
            let name = reference.to_string();
            TableRef::parse_fqn(&name).ok_or_else(|| BifrostError::QueryInvalidSql {
                detail: "query contains an invalid Bifrost table reference".to_owned(),
            })
        })
        .collect::<Result<_, _>>()
        .map(|tables| (statement, tables))
}

/// How a validated statement explains its SELECT.
///
/// Plain explanation returns the optimized logical plan and the physical root
/// the SELECT would run, without executing it. Analysis executes that root
/// through the SELECT's own selected path and returns it with its metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Explanation {
    /// `EXPLAIN SELECT ...`.
    Plan,
    /// `EXPLAIN ANALYZE SELECT ...`.
    Analyze,
}

impl Explanation {
    /// Builds the root a plain explanation executes in place of `root`: one
    /// row each for the optimized logical plan and the physical root the
    /// SELECT selected, in `DataFusion`'s `plan_type`/`plan` shape. It reads
    /// no data.
    fn plan_root(
        logical: &datafusion::logical_expr::LogicalPlan,
        root: &dyn ExecutionPlan,
    ) -> Arc<dyn ExecutionPlan> {
        use datafusion::common::display::{PlanType, StringifiedPlan, ToStringifiedPlan as _};
        let physical = redact_locators(
            &datafusion::physical_plan::displayable(root)
                .indent(false)
                .to_string(),
        );
        Arc::new(datafusion::physical_plan::explain::ExplainExec::new(
            datafusion::logical_expr::LogicalPlan::explain_schema(),
            vec![
                logical.to_stringified(PlanType::FinalLogicalPlan),
                StringifiedPlan::new(PlanType::FinalPhysicalPlan, physical),
            ],
            false,
        ))
    }

    /// Executes the root that answers the request: `root` itself, or, for
    /// analysis, `root` run to completion and returned as its plan annotated
    /// with the operator metrics it recorded, object locators redacted.
    ///
    /// Analysis wraps the root only after classification and admission, so the
    /// analyzed SELECT runs on exactly the class and session it selected.
    ///
    /// # Errors
    ///
    /// Returns the `DataFusion` error the root fails to start with.
    fn execute(
        root: &Arc<dyn ExecutionPlan>,
        analyze: bool,
        task: Arc<datafusion::execution::TaskContext>,
    ) -> datafusion::error::Result<SendableRecordBatchStream> {
        if !analyze {
            return execute_stream(Arc::clone(root), task);
        }
        let analyzed = execute_stream(
            Arc::new(
                datafusion::physical_plan::analyze::AnalyzeExec::builder(
                    false,
                    false,
                    Arc::clone(root),
                    datafusion::logical_expr::LogicalPlan::explain_schema(),
                )
                .build(),
            ),
            task,
        )?;
        let schema = analyzed.schema();
        Ok(Box::pin(
            datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(
                schema,
                analyzed.map(|batch| batch.and_then(Self::redact_batch)),
            ),
        ))
    }

    /// Returns the output schema of [`Self::execute`] for `root`.
    fn schema(root: &Arc<dyn ExecutionPlan>, analyze: bool) -> SchemaRef {
        if analyze {
            datafusion::logical_expr::LogicalPlan::explain_schema()
        } else {
            root.schema()
        }
    }

    /// Redacts the `plan` column of one `plan_type`/`plan` batch.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the batch is not that shape.
    fn redact_batch(
        batch: datafusion::arrow::record_batch::RecordBatch,
    ) -> datafusion::error::Result<datafusion::arrow::record_batch::RecordBatch> {
        use datafusion::arrow::array::{Array as _, ArrayRef, StringArray};
        let plans = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| datafusion::error::DataFusionError::Internal("plan text".to_owned()))?;
        let redacted: ArrayRef = Arc::new(
            (0..plans.len())
                .map(|row| (!plans.is_null(row)).then(|| redact_locators(plans.value(row))))
                .collect::<StringArray>(),
        );
        Ok(datafusion::arrow::record_batch::RecordBatch::try_new(
            batch.schema(),
            vec![Arc::clone(batch.column(0)), redacted],
        )?)
    }

    /// Returns the explanation `statement` requests, or `None` for a SELECT.
    fn of(statement: &DfStatement) -> Option<Self> {
        match statement {
            DfStatement::Explain(explain) if explain.options.analyze => Some(Self::Analyze),
            DfStatement::Explain(_) => Some(Self::Plan),
            _ => None,
        }
    }
}

/// Replaces every `file_groups={N groups: [...]}` listing in plan text with
/// `file_groups={N groups}`.
///
/// The listing names tenant object keys, which are storage layout rather than
/// query structure; the group count is what a reader needs. An unterminated
/// listing drops the rest of the text rather than reveal it.
fn redact_locators(plan: &str) -> String {
    const LISTING: &str = "file_groups={";
    let mut redacted = String::with_capacity(plan.len());
    let mut rest = plan;
    while let Some(start) = rest.find(LISTING) {
        let body = start + LISTING.len();
        redacted.push_str(&rest[..body]);
        let tail = &rest[body..];
        let mut depth = 1_usize;
        let end = tail.char_indices().find_map(|(index, character)| {
            match character {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(index)
        });
        let Some(end) = end else {
            redacted.push('}');
            return redacted;
        };
        redacted.push_str(tail[..end].split(':').next().unwrap_or_default().trim());
        redacted.push('}');
        rest = &tail[end + 1..];
    }
    redacted.push_str(rest);
    redacted
}

/// Returns the SELECT a validated statement reads: itself, or the one it explains.
fn explained_select(statement: &DfStatement) -> &DfStatement {
    match statement {
        DfStatement::Explain(explain) => &explain.statement,
        select => select,
    }
}

/// Computes a stable scrubbed digest from whitespace-normalized SQL or plan text.
fn query_digest(value: &str) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "sha256:{}",
        hex::encode(Sha256::digest(normalized.as_bytes()))
    )
}

/// Converts one normalized value into the bounded T1 audit digest type.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when the locked audit scalar
/// rejects the digest.
fn audit_digest(value: &str) -> Result<QueryAuditDigest, BifrostError> {
    QueryAuditDigest::new(query_digest(value)).map_err(|_| BifrostError::QueryExecutionFailed)
}

/// Produces one digest from an ordered list without exposing its source values.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when the locked audit scalar
/// rejects the digest.
fn aggregate_audit_digest<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> Result<QueryAuditDigest, BifrostError> {
    let joined = values.into_iter().collect::<Vec<_>>().join("\n");
    audit_digest(&joined)
}

/// Builds the exact locked read-decision detail for one SQL visibility cut.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when a digest or T1 bounded
/// invariant is invalid, and timeout when no positive settled deadline remains.
fn read_decision(
    context: &AuthorizedQueryContext,
    sql: &str,
    cuts: &[PinnedSealedTable],
    permission_digest: &QueryAuditDigest,
    query_class: QueryClass,
    oracle_count: usize,
    deadline: Instant,
) -> Result<BifrostQueryReadDecision, BifrostError> {
    let (execution, selected_node_count, worker_count) =
        execution_topology(query_class, oracle_count)?;
    let mut binding_digests = cuts
        .iter()
        .map(|cut| audit_digest(&cut.binding.table_ref.fqn()))
        .collect::<Result<Vec<_>, _>>()?;
    binding_digests.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    binding_digests.dedup_by(|left, right| left.as_str() == right.as_str());
    let deadline_ms = u64::try_from(
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(BifrostError::QueryTimeout)?
            .as_millis()
            .max(1),
    )
    .map_err(|_| BifrostError::QueryExecutionFailed)?;
    let query_digest = audit_digest(sql)?;
    BifrostQueryReadDecision::try_new(AuditDetail::BifrostQueryReadDecision {
        query_digest: query_digest.clone(),
        query_class,
        binding_digests,
        snapshot_digest: aggregate_audit_digest(
            cuts.iter().map(|cut| cut.snapshot_digest.as_str()),
        )?,
        manifest_digest: aggregate_audit_digest(
            cuts.iter().map(|cut| cut.hot_manifest_digest.as_str()),
        )?,
        projection_digest: query_digest,
        permission_digest: permission_digest.clone(),
        execution,
        selected_node_count,
        worker_count,
        // Every query holds one local slot unit.
        slot_units: 1,
        // One attempt per logical query: the audit contract still carries the
        // ordinal, and Oracle now only ever writes its first value.
        retry_ordinal: 0,
        deadline_ms,
        delegation_chain: wyrd_runtime::audit_delegation_chain(&context.delegation_chain),
    })
}

/// Projects a query class onto the audited execution topology.
///
/// Interactive runs on the leader alone. Analytical runs as one graph across
/// every Oracle frozen in the attempt's participant cut, so the selected nodes
/// are that cut, leader included, and the workers are the followers.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when an Analytical cut is
/// empty or larger than the audit contract's node field can carry.
fn execution_topology(
    query_class: QueryClass,
    oracle_count: usize,
) -> Result<(QueryExecutionMode, u8, u8), BifrostError> {
    match query_class {
        QueryClass::Interactive => Ok((QueryExecutionMode::Local, 1, 0)),
        QueryClass::Analytical => {
            let nodes = u8::try_from(oracle_count)
                .ok()
                .filter(|nodes| *nodes > 0)
                .ok_or(BifrostError::QueryExecutionFailed)?;
            Ok((QueryExecutionMode::Distributed, nodes, nodes - 1))
        }
    }
}

/// Projects one catalog-resolved table binding into its RBAC object scope.
///
/// The scope is built from the *catalog identity*, never from SQL text: the
/// flattened internal namespace `bifrost.<schema>` is split back into the logical
/// catalog and schema a grant names, and the object identity is the registered
/// [`TableUid`] the catalog resolved. An alias, a view
/// expansion, or a second spelling of the same table therefore cannot present a
/// different object to the checker.
///
/// An acquired identity and the sealed cut it materializes into carry the same
/// binding and UID, so both authorization stages name the same object.
pub(super) fn resolved_table_scope(
    binding: &TenantTableBinding,
    table_uid: &TableUid,
) -> PermissionScope {
    binding.table_ref.permission_scope(table_uid)
}

/// Refuses the whole query unless every resolved table is individually granted.
///
/// This runs on the complete acquired scan set — direct tables, join inputs,
/// and view expansions alike — which is the earliest point at which every
/// requested table has a tenant-bound canonical binding and its registered
/// UID. It therefore precedes every metadata, manifest, and data object read,
/// provider registration, physical planning, admission, read-audit
/// acceptance, and peer dispatch. One uncovered table denies the query
/// outright: there is no partial plan and no silently narrowed result.
///
/// A managed `bifrost.verification` table is covered instead by execution
/// read at any scope: [`restrict_verification_rows`] then keeps only the rows
/// whose trusted parent that read reaches, so a table grant without it reads
/// no row and execution read alone reads no other table.
///
/// With `access`, the execution tables were already granted by kind, before
/// anything was pinned, and are not judged again here by an identity that
/// grants nobody anything. Any other verification table the statement names,
/// such as `evidence` or `approvals`, then needs its own table grant beside
/// the execution read that filters its rows.
///
/// # Errors
///
/// Returns [`BifrostError::QueryForbidden`] for the first resolved table the
/// principal's effective permissions do not cover.
pub(in crate::oracle) fn authorize_resolved_tables(
    context: &AuthorizedQueryContext,
    resolved: &[(TenantTableBinding, TableUid)],
    access: Option<verification::ExecutionAccess>,
) -> Result<(), BifrostError> {
    let parent_reader = context.principal.effective_permissions.covers_operation(
        &wyrd_runtime::Resource::Executions,
        &wyrd_runtime::Action::Read,
    );
    let system = context.principal.kind == wyrd_runtime::PrincipalKind::System;
    for (binding, table_uid) in resolved {
        if access.is_some() && verification::is_private(&binding.table_ref) {
            continue;
        }
        if !system
            && (crate::tables::QueryProfilesTable::is(&binding.table_ref)
                || crate::tables::DestinationTestsTable::is(&binding.table_ref)
                || crate::tables::DeliveriesTable::is(&binding.table_ref))
        {
            tracing::warn!(
                request_id = %context.request_id,
                table = %binding.table_ref,
                "Oracle refused a direct query over a System-only table"
            );
            return Err(BifrostError::QueryForbidden);
        }
        let granted_alone = access.is_some()
            && binding.table_ref.namespace == crate::namespaces::BifrostNamespace::Verification;
        if parent_reader && !granted_alone && is_parent_scoped_table(&binding.table_ref) {
            continue;
        }
        let required = Permission {
            resource: wyrd_runtime::Resource::BifrostQuery,
            action: wyrd_runtime::Action::Read,
            scope: resolved_table_scope(binding, table_uid),
        };
        if !context.principal.effective_permissions.contains(&required) {
            tracing::warn!(
                request_id = %context.request_id,
                table = %binding.table_ref,
                "Oracle refused a query over a table this principal is not granted"
            );
            return Err(BifrostError::QueryForbidden);
        }
    }
    Ok(())
}

/// `exprs` joined by OR as a balanced tree, or `None` when there are none.
fn any_of(
    mut exprs: Vec<datafusion::logical_expr::Expr>,
) -> Option<datafusion::logical_expr::Expr> {
    while exprs.len() > 1 {
        let mut paired = Vec::with_capacity(exprs.len().div_ceil(2));
        let mut items = exprs.into_iter();
        while let Some(left) = items.next() {
            paired.push(match items.next() {
                Some(right) => left.or(right),
                None => left,
            });
        }
        exprs = paired;
    }
    exprs.pop()
}

/// True for every table whose rows are gated by `executions:read` on their
/// trusted parent: every `bifrost.verification.*` table and
/// `bifrost.github.pull_request_reviews`.
pub(super) fn is_parent_scoped_table(table_ref: &crate::catalog::TableRef) -> bool {
    table_ref.namespace == crate::namespaces::BifrostNamespace::Verification
        || crate::tables::PullRequestReviewsTable::is(table_ref)
}

/// Limits every scan of a managed `bifrost.verification` table, and of
/// `bifrost.github.pull_request_reviews`, to the rows whose trusted parent
/// the principal's execution read reaches.
pub(super) fn restrict_verification_rows(
    context: &AuthorizedQueryContext,
    plan: datafusion::logical_expr::LogicalPlan,
) -> Result<datafusion::logical_expr::LogicalPlan, BifrostError> {
    use crate::tables::DomainTable;
    use datafusion::common::Column;
    use datafusion::common::tree_node::Transformed;
    use datafusion::logical_expr::{Cast, Expr, LogicalPlanBuilder, lit, when};
    use wyrd_spec::vala::managed_columns::{SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME};

    let objects = context.principal.effective_permissions.card_objects(
        &wyrd_runtime::Resource::Executions,
        &wyrd_runtime::Action::Read,
    );
    let managed = [
        format!("bifrost.{}.", crate::tables::ResultsTable::NAMESPACE),
        format!(
            "bifrost.{}.{}",
            crate::tables::PullRequestReviewsTable::NAMESPACE,
            crate::tables::PullRequestReviewsTable::NAME
        ),
    ];
    plan.transform_up_with_subqueries(|node| {
        let datafusion::logical_expr::LogicalPlan::TableScan(scan) = &node else {
            return Ok(Transformed::no(node));
        };
        let name = scan.table_name.to_string();
        if !managed
            .iter()
            .any(|managed| name.starts_with(managed.as_str()))
        {
            return Ok(Transformed::no(node));
        }
        let table = scan.table_name.clone();
        let column = |name: &str| Expr::Column(Column::new(Some(table.clone()), name));
        let known = [SUBJECT_KIND, SUBJECT_NAME, SUBJECT_CARD_UID]
            .map(|name| column(name).is_not_null())
            .into_iter()
            .reduce(Expr::and)
            .unwrap_or_else(|| lit(false));
        let Some(objects) = &objects else {
            return LogicalPlanBuilder::from(node)
                .filter(known)?
                .build()
                .map(Transformed::yes);
        };
        let visible = any_of(
            objects
                .iter()
                .map(|scope| {
                    let family = column(SUBJECT_KIND)
                        .eq(lit(scope.kind().wire_name()))
                        .and(column(SUBJECT_NAME).eq(lit(scope.name().as_str())));
                    match scope {
                        wyrd_runtime::CardPermissionScope::Family { .. } => family,
                        wyrd_runtime::CardPermissionScope::Version { uid, .. } => {
                            family.and(column(SUBJECT_CARD_UID).eq(lit(uid.as_str())))
                        }
                    }
                })
                .collect(),
        )
        .map_or_else(|| lit(false), |visible| known.and(visible));
        let masked = scan
            .projected_schema
            .fields()
            .iter()
            .map(|field| {
                when(visible.clone(), column(field.name()))
                    .end()
                    .map(|expr| {
                        let masked = Arc::new(field.as_ref().clone().with_nullable(true));
                        Expr::Cast(Cast::new_from_field(Box::new(expr), masked))
                            .alias_qualified_with_metadata(
                                Some(table.clone()),
                                field.name(),
                                Some(field.metadata().into()),
                            )
                    })
            })
            .collect::<datafusion::common::Result<Vec<_>>>()?;
        LogicalPlanBuilder::from(node)
            .filter(visible.clone())?
            .project(masked)?
            .build()
            .map(Transformed::yes)
    })
    .map(|transformed| transformed.data)
    .map_err(|error| map_datafusion_error(&error))
}

/// Limits every scan of a Service-scoped read to the selected Service's
/// population, before joins and aggregation.
///
/// A scan of a table without the population's column cannot be scoped, so the
/// whole read is refused rather than returning unscoped rows. The filter sits
/// directly on each scan, including scans inside views, joins and subqueries,
/// and only narrows what table authority and [`restrict_verification_rows`]
/// already admit. A read without a population is unchanged.
///
/// # Errors
///
/// Returns [`BifrostError::QueryPopulationUnsupported`] for a scan with no
/// population column, and the mapped planning error when the plan cannot be
/// rewritten.
pub(super) fn restrict_service_population(
    context: &AuthorizedQueryContext,
    plan: datafusion::logical_expr::LogicalPlan,
) -> Result<datafusion::logical_expr::LogicalPlan, BifrostError> {
    use datafusion::common::tree_node::Transformed;
    use datafusion::common::{Column, DataFusionError};
    use datafusion::logical_expr::{Expr, LogicalPlanBuilder, lit};
    use wyrd_spec::analytics::ResolvedPopulation;
    use wyrd_spec::vala::managed_columns::{SERVICE_NAME, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};

    let Some(population) = context.population.as_deref() else {
        return Ok(plan);
    };
    let mut unsupported = false;
    let restricted = plan.transform_up_with_subqueries(|node| {
        let datafusion::logical_expr::LogicalPlan::TableScan(scan) = &node else {
            return Ok(Transformed::no(node));
        };
        let schema = scan.source.schema();
        let column = |name: &str| Expr::Column(Column::new(Some(scan.table_name.clone()), name));
        let has = |name: &str| schema.field_with_name(name).is_ok();
        let filter = match population {
            ResolvedPopulation::Exact {
                service_uid,
                component_uids,
                ..
            } => {
                if !has(WORKLOAD_CARD_UID) && !has(SUBJECT_CARD_UID) {
                    unsupported = true;
                    return Err(DataFusionError::Plan(
                        "scan has no Service population column".to_owned(),
                    ));
                }
                let workload = has(WORKLOAD_CARD_UID)
                    .then(|| column(WORKLOAD_CARD_UID).eq(lit(service_uid.as_str())));
                let subject = (has(SUBJECT_CARD_UID) && !component_uids.is_empty()).then(|| {
                    column(SUBJECT_CARD_UID).in_list(
                        component_uids.iter().map(|uid| lit(uid.as_str())).collect(),
                        false,
                    )
                });
                match (workload, subject) {
                    (Some(workload), Some(subject)) => workload.or(subject),
                    (Some(only), None) | (None, Some(only)) => only,
                    (None, None) => lit(false),
                }
            }
            ResolvedPopulation::Family { service_name } => {
                if !has(SERVICE_NAME) {
                    unsupported = true;
                    return Err(DataFusionError::Plan(
                        "scan has no Service name column".to_owned(),
                    ));
                }
                column(SERVICE_NAME).eq(lit(service_name.as_str()))
            }
        };
        LogicalPlanBuilder::from(node)
            .filter(filter)?
            .build()
            .map(Transformed::yes)
    });
    match restricted {
        Ok(transformed) => Ok(transformed.data),
        Err(_) if unsupported => {
            tracing::info!(
                request_id = %context.request_id,
                "Oracle refused a Service-scoped query over a table without a population column"
            );
            Err(BifrostError::QueryPopulationUnsupported)
        }
        Err(error) => Err(map_datafusion_error(&error)),
    }
}

/// Refuses a plan reaching `bifrost.gateway.calls` payload content without the
/// tenant-wide payload-read permission.
pub(super) fn authorize_payload_columns(
    context: &AuthorizedQueryContext,
    plan: &datafusion::logical_expr::LogicalPlan,
) -> Result<(), BifrostError> {
    if context
        .principal
        .effective_permissions
        .contains(&Permission::gateway_payload_read())
    {
        return Ok(());
    }
    if reaches_payload_columns(plan)? {
        tracing::warn!(
            request_id = %context.request_id,
            "Oracle refused a query reaching gateway payload columns without payload-read authority"
        );
        return Err(BifrostError::QueryForbidden);
    }
    Ok(())
}

/// Whether an optimized logical plan, subqueries included, reaches
/// `bifrost.gateway.calls` payload content.
pub(super) fn reaches_payload_columns(
    plan: &datafusion::logical_expr::LogicalPlan,
) -> Result<bool, BifrostError> {
    use crate::tables::{CallsTable, DomainTable};
    use datafusion::common::tree_node::TreeNodeRecursion;
    use datafusion::logical_expr::LogicalPlan;

    let calls = format!("bifrost.{}.{}", CallsTable::NAMESPACE, CallsTable::NAME);
    let payload = CallsTable::SENSITIVE_PAYLOAD_COLUMNS;
    let mut reached = false;
    plan.apply_with_subqueries(|node| {
        if let LogicalPlan::TableScan(scan) = node
            && scan.table_name.to_string() == calls
        {
            reached = scan
                .projected_schema
                .fields()
                .iter()
                .any(|field| payload.contains(&field.name().as_str()))
                || scan.filters.iter().any(|filter| {
                    filter
                        .column_refs()
                        .iter()
                        .any(|column| payload.contains(&column.name.as_str()))
                });
        }
        Ok(if reached {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })
    .map_err(|error| map_datafusion_error(&error))?;
    Ok(reached)
}

/// Returns `true` when `value` contains only plain ASCII non-whitespace,
/// non-control characters that serialize verbatim inside a JSON string without
/// escaping or whitespace-splitting changes.
fn is_plain_json_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| matches!(byte, b'!'..=b'~') && byte != b'"' && byte != b'\\')
}

/// Digests the coordinator's scoped decision and the exact tables it approved.
///
/// The digest binds the object axis, not just the operation: a peer that
/// received this attempt can only reproduce the value from the same permission
/// *and* the same ordered authorized table identities, so a worker cannot widen
/// the approved table set without failing the existing digest comparison.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when the decision cannot be
/// canonicalized or the digest falls outside the bounded audit contract.
pub(super) fn scoped_permission_digest(
    permission: &Permission,
    scopes: &[PermissionScope],
) -> Result<QueryAuditDigest, BifrostError> {
    // Fast path for the canonical single-table (or unscoped)
    // `bifrost_query:read` decision: streams the exact whitespace-normalized
    // JSON bytes directly into SHA-256 without `serde_json` or intermediate
    // heap strings, producing a digest byte-identical to the general path
    // below.
    if *permission == Permission::bifrost_query_read() {
        const BIFROST_QUERY_READ_JSON: &[u8] =
            br#"{"resource":"bifrost_query","action":"read","scope":"all"}"#;
        match scopes {
            [] => {
                let digest = format!(
                    "sha256:{}",
                    hex::encode(Sha256::digest(BIFROST_QUERY_READ_JSON))
                );
                return QueryAuditDigest::new(digest)
                    .map_err(|_| BifrostError::QueryExecutionFailed);
            }
            [PermissionScope::Bifrost(wyrd_runtime::BifrostPermissionScope::Table(table))]
                if is_plain_json_token(&table.catalog) && is_plain_json_token(&table.schema) =>
            {
                let mut hasher = Sha256::new();
                hasher.update(BIFROST_QUERY_READ_JSON);
                hasher.update(br#" {"bifrost":{"table":{"catalog":""#);
                hasher.update(table.catalog.as_bytes());
                hasher.update(br#"","schema":""#);
                hasher.update(table.schema.as_bytes());
                hasher.update(br#"","table_uid":""#);
                let mut uuid_buf = [0_u8; uuid::fmt::Hyphenated::LENGTH];
                let uuid_str = table.table_uid.hyphenated().encode_lower(&mut uuid_buf);
                hasher.update(uuid_str.as_bytes());
                hasher.update(br#""}}}"#);
                let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
                return QueryAuditDigest::new(digest)
                    .map_err(|_| BifrostError::QueryExecutionFailed);
            }
            _ => {}
        }
    }
    let mut rendered = scopes
        .iter()
        .map(|scope| serde_json::to_string(scope).map_err(|_| BifrostError::QueryExecutionFailed))
        .collect::<Result<Vec<_>, _>>()?;
    rendered.sort_unstable();
    let permission =
        serde_json::to_string(permission).map_err(|_| BifrostError::QueryExecutionFailed)?;
    audit_digest(&format!("{permission}\n{}", rendered.join("\n")))
}

/// Projects every pinned table in one cut into its RBAC object identity. With
/// `access`, the execution tables of `tenant` stand under the grants it names.
pub(in crate::oracle) fn resolved_table_scopes(
    cuts: &[PinnedSealedTable],
    access: Option<verification::ExecutionAccess>,
    tenant: DataTenantId,
) -> Vec<PermissionScope> {
    let granted = access.into_iter().flat_map(|access| access.scopes(tenant));
    cuts.iter()
        .filter(|cut| access.is_none() || !verification::is_private(&cut.binding.table_ref))
        .map(|cut| resolved_table_scope(&cut.binding, &cut.table_uid))
        .chain(granted)
        .collect()
}

/// Everything one executed attempt produced, before its first batch is settled.
///
/// These six values are produced together by a successful attempt and consumed
/// together by settlement, which must be able to release the admitted owner and
/// the running-query terminal on any failure path.
struct AttemptOutput {
    /// Output schema of the leader plan.
    schema: SchemaRef,
    /// Undrained leader output stream.
    batches: SendableRecordBatchStream,
    /// Scan telemetry derived from the planned leader.
    scan_stats: OracleQueryScanStats,
    /// Shared accumulator recording ordered degradation reasons.
    degraded_sources: DegradedSourceAccumulator,
    /// Admitted query owner released on every failure path.
    admitted: AdmittedQueryGuard,
    /// Running-query terminal owner transferred into the returned stream.
    running_query: Option<RunningQueryTerminalOwner>,
    /// Execution path this attempt irreversibly selected before it opened.
    query_class: QueryClass,
}

impl AttemptOutput {
    /// Joins one executed cut with the two owners settlement must be able to release.
    ///
    /// The cut supplies the stream and the path it was executed on; the guard
    /// and the terminal owner are what any failure below must hand back. They
    /// are only ever produced together, so they are joined here rather than
    /// threaded through the caller field by field.
    fn new(
        execution: CutExecution,
        admitted: AdmittedQueryGuard,
        running_query: Option<RunningQueryTerminalOwner>,
    ) -> Self {
        let CutExecution {
            schema,
            batches,
            scan_stats,
            degraded_sources,
            query_class,
        } = execution;
        Self {
            schema,
            batches,
            scan_stats,
            degraded_sources,
            admitted,
            running_query,
            query_class,
        }
    }
}

/// Request-scoped facts settlement needs that do not come from execution.
struct AttemptSettlement {
    /// Absolute whole-query deadline.
    deadline: Instant,
    /// The pinned cut's deadline as a nonnegative Unix epoch millisecond.
    deadline_ms: i64,
}

impl AttemptSettlement {
    /// Derives the terminal settlement values from the attempt's own inputs.
    ///
    /// Every field is fixed once the participant cut is signed: the cut's
    /// deadline is clamped to a nonnegative epoch millisecond because a cut
    /// signed at or before the epoch is not representable on the wire.
    fn new(deadline: Instant, participant_cut: &participant_cut::OracleQueryAttemptCut) -> Self {
        Self {
            deadline,
            deadline_ms: participant_cut.deadline().timestamp_millis().max(0),
        }
    }
}

/// Awaits the first batch and converts one executed attempt into a query stream.
///
/// The first batch is the decision point for the whole attempt. A typed stale
/// object error means a data file the pinned cut referenced was already deleted
/// when the scan reached it; there is no second attempt to move to, so the
/// attempt is cancelled and the query fails. Any other first-batch failure, a
/// missing telemetry guard, or a schema-frame failure breaks to one tail that
/// cancels the attempt and request, drops the batches (releasing the graph
/// inline), and releases the admitted owner before returning. Children still
/// being torn down return their bytes through the shared memory root.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when the first batch does not arrive
/// before the deadline, [`BifrostError::QueryExecutionFailed`] for a stale first
/// batch or a missing telemetry guard, and the mapped first-batch failure
/// otherwise. A returned stream holds `profile` until its terminal, so the
/// profile is emitted only after every descendant settles.
async fn settle_attempt_output(
    output: AttemptOutput,
    settle: AttemptSettlement,
    query_telemetry: &mut Option<QueryTelemetryGuard>,
    profile: Option<Arc<profile::QueryProfile>>,
) -> Result<OracleQueryStream, BifrostError> {
    let AttemptOutput {
        schema,
        mut batches,
        scan_stats,
        degraded_sources,
        admitted,
        running_query,
        query_class,
    } = output;
    let AttemptSettlement {
        deadline,
        deadline_ms,
    } = settle;
    // A cancel before the first batch ends the wait, exactly as a cancel of
    // an open stream ends its next read; the distributed children are then
    // cancelled like any other first-batch failure. It is marked
    // on the query's telemetry as `request_cancel` marks an open stream, so
    // an owner cancelled before its stream opens is recorded as cancelled.
    let (error, phase) = 'failed: {
        let cancellation = admitted.cancellation.clone();
        let next =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), batches.next());
        let Ok(first) = (tokio::select! {
            first = next => first,
            () = cancellation.cancelled() => {
                if let Some(telemetry) = query_telemetry.as_ref() {
                    telemetry.cancellation_marker().store(true, Ordering::Release);
                }
                break 'failed (BifrostError::QueryExecutionFailed, "first-batch cancellation");
            }
        }) else {
            break 'failed (BifrostError::QueryTimeout, "first-batch timeout");
        };
        if first
            .as_ref()
            .is_some_and(|result| result.as_ref().is_err_and(is_stale_iceberg_object_error))
        {
            admitted.cancellation.cancel();
            drop(batches);
            return release_error(
                deadline,
                admitted,
                BifrostError::QueryExecutionFailed,
                "stale first batch",
            );
        }
        if let Some(error) = map_first_batch_failure(first.as_ref()) {
            break 'failed (error, "first-batch rejection");
        }
        let Some(query_telemetry) = query_telemetry.take() else {
            let error = BifrostError::QueryExecutionFailed;
            break 'failed (error, "missing telemetry");
        };
        let (ipc, schema_frame) = match QueryIpcEncoder::new(&schema) {
            Ok(opened) => opened,
            Err(error) => {
                break 'failed (error, "schema preparation");
            }
        };
        return Ok(OracleQueryStream::new(QueryStreamInput {
            query_class,
            schema_frame,
            ipc,
            batches,
            first,
            admitted,
            deadline,
            deadline_ms,
            degraded_sources,
            query_telemetry,
            scan_stats,
            // Gate attaches its own lifecycle to the returned stream through
            // `with_gate_lifecycle`; nothing on the attempt path owns one.
            gate_lifecycle: None,
            running_query,
            profile,
        }));
    };
    // Every failure before the stream opens cancels the attempt and drops the
    // batches, which releases the graph inline; children still being torn
    // down return their bytes through the shared memory root as they free
    // them. Admission is released before the error reaches the caller.
    admitted.cancellation.cancel();
    admitted.request_cancellation.cancel();
    drop(batches);
    #[cfg(feature = "test-support")]
    analytical::analytical_cleanup_pause_for_test().hold().await;
    release_error(deadline, admitted, error, phase)
}

/// Detail of a physical-planning refusal, which names no dependency internals.
const PHYSICAL_PLANNING_REFUSAL: &str =
    "Inspect bifrost.describe_table and submit a supported SELECT query.";

/// Returns the caller-fault cause of a planning failure, if it has one.
///
/// Walks the wrappers `DataFusion` adds around a typed refusal — context,
/// diagnostic, shared, and the collection the SQL planner gathers when several
/// expressions fail (it reports the first) — down to a SQL, plan, schema, or
/// unsupported-feature error. Any other leaf, including resource exhaustion,
/// is not the caller's SQL and yields `None`.
fn caller_planning_fault(error: &DataFusionError) -> Option<&DataFusionError> {
    let mut cause = error;
    loop {
        cause = match cause {
            DataFusionError::Context(_, source) | DataFusionError::Diagnostic(_, source) => source,
            DataFusionError::Shared(source) => source,
            DataFusionError::Collection(errors) => errors.first()?,
            DataFusionError::SQL(..)
            | DataFusionError::Plan(_)
            | DataFusionError::SchemaError(..)
            | DataFusionError::NotImplemented(_) => return Some(cause),
            _ => return None,
        };
    }
}

/// Maps a failure lowering the caller's SQL to its logical plan.
///
/// A caller-fault cause becomes [`BifrostError::QueryInvalidSql`] carrying the
/// planner's own message, such as `No field named r.valeu. Did you mean
/// 'r.value'?`, so the caller can repair the statement. The message can name
/// only what the session registered, and the session registers only the
/// tables authorization already admitted for this caller, so it reveals no
/// table or column the caller cannot see. Every other failure keeps the
/// general mapping and exposes nothing.
fn map_sql_planning_error(error: &DataFusionError) -> BifrostError {
    tracing::debug!(%error, "Oracle SQL planning refused");
    if datafusion_resources_exhausted(error) {
        return map_datafusion_error(error);
    }
    caller_planning_fault(error).map_or_else(
        || map_datafusion_error(error),
        |cause| BifrostError::QueryInvalidSql {
            detail: cause.strip_backtrace(),
        },
    )
}

/// Maps a failure building the physical plan from an accepted logical plan.
///
/// A caller-fault cause is still a repairable invalid query, but its message
/// may describe Oracle's own operators, so only a fixed repair action is
/// exposed; the complete chain is traced at debug level for operators.
/// Resource refusals and every other failure keep the general mapping.
fn map_query_planning_error(error: &DataFusionError) -> BifrostError {
    tracing::debug!(%error, "Oracle query planning refused");
    if datafusion_resources_exhausted(error) || caller_planning_fault(error).is_none() {
        return map_datafusion_error(error);
    }
    BifrostError::QueryInvalidSql {
        detail: PHYSICAL_PLANNING_REFUSAL.to_owned(),
    }
}

/// Maps a `DataFusion` failure into the stable public catalog.
///
/// Both the pre-stream path and a failure after framing began use this one
/// mapping, so a query reports the same catalog error whichever row fails.
/// A typed resource refusal anywhere in the chain is execution-memory
/// exhaustion, never admission or queue overload; otherwise the catalog error
/// [`QueryCatalogError::find`] reconstructs is returned unchanged, and a
/// failure with no catalog identity is a generic execution failure.
fn map_datafusion_error(error: &datafusion::error::DataFusionError) -> BifrostError {
    tracing::error!(error = %error, "Oracle DataFusion operation failed");
    if datafusion_resources_exhausted(error) {
        return BifrostError::QueryResourcesExhausted;
    }
    QueryCatalogError::find(error).unwrap_or(BifrostError::QueryExecutionFailed)
}

pub(crate) use bifrost_execution::errors::QueryCatalogError;

/// Reports whether any typed `DataFusion` source in an execution error chain is
/// a resource-capacity refusal, including contextual wrappers added by plans.
pub(super) fn datafusion_resources_exhausted(error: &datafusion::error::DataFusionError) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if current
            .downcast_ref::<datafusion::error::DataFusionError>()
            .is_some_and(|error| {
                matches!(
                    error,
                    datafusion::error::DataFusionError::ResourcesExhausted(_)
                )
            })
        {
            return true;
        }
        source = current.source();
    }
    false
}

/// Projects a failed first lookahead before any schema frame can be emitted.
fn map_first_batch_failure(
    first: Option<&Result<RecordBatch, datafusion::error::DataFusionError>>,
) -> Option<BifrostError> {
    first
        .as_ref()
        .and_then(|result| result.as_ref().err())
        .map(map_datafusion_error)
}

/// Derives the identity-bound common-plan placeholder for one pinned Scribe stream.
fn scribe_follower_scan_id(table: &str, node_id: NodeId, writer_epoch: u64) -> String {
    format!(
        "oracle:{table}:scribe:{}:{writer_epoch}:live",
        node_id.as_uuid()
    )
}

/// Detects the sole typed Iceberg object-loss race eligible for a pre-byte replan.
pub fn is_stale_iceberg_object_error(error: &datafusion::error::DataFusionError) -> bool {
    exec::is_stale_iceberg_object_error(error)
}

/// Reports whether an execution error carries the footer tenant proof's refusal.
///
/// Re-exported for the private peer service, which classifies follower stream
/// errors outside this crate and must preserve the tenant-invariant outcome
/// instead of reporting a generic worker failure.
#[must_use]
pub fn is_tenant_invariant_error(error: &datafusion::error::DataFusionError) -> bool {
    exec::is_tenant_invariant_error(error)
}

/// Release an admitted query after an attempt-local terminal error.
///
/// # Errors
///
/// Always returns the caller-supplied original error after the cleanup attempt.
fn release_error<T>(
    _deadline: Instant,
    admitted: AdmittedQueryGuard,
    original: BifrostError,
    phase: &'static str,
) -> Result<T, BifrostError> {
    tracing::error!(phase, error = ?original, "Oracle query released after failure");
    admitted.release();
    Err(original)
}

/// Awaits the actual first physical batch while retaining admission ownership.
///
/// A ready batch returns with the unchanged owner for stream transfer. If the
/// absolute query deadline wins, the one-shot cleanup consumes the owner.
/// Production delegates that cleanup to [`release_error`] so it remains bounded
/// by the same absolute deadline and preserves the query-timeout error.
///
/// # Errors
///
/// Returns the cleanup operation's preserved error after the deadline wins.
#[cfg(test)]
async fn await_first_batch_or_release<F, T, O, C, R>(
    deadline: Instant,
    first_batch: F,
    owner: O,
    cleanup: C,
) -> Result<(T, O), BifrostError>
where
    F: std::future::Future<Output = T>,
    C: FnOnce(O) -> R,
    R: std::future::Future<Output = Result<(T, O), BifrostError>>,
{
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), first_batch).await {
        Ok(first) => Ok((first, owner)),
        Err(_) => cleanup(owner).await,
    }
}

/// Converts one attempt's wall-clock deadline into the monotonic instant every
/// later step of that attempt is bounded by.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when the deadline has already passed
/// or the remaining budget cannot form an instant.
fn instant_deadline(deadline: DateTime<Utc>) -> Result<Instant, BifrostError> {
    let remaining = deadline
        .signed_duration_since(Utc::now())
        .to_std()
        .map_err(|_| BifrostError::QueryTimeout)?;
    Instant::now()
        .checked_add(remaining)
        .ok_or(BifrostError::QueryTimeout)
}
/// Stages the read decision, binds the attempt cancellation token and execution
/// memory pool onto every embedded Vortex scan leaf, and publishes the query's
/// [`bifrost_execution::attempt::ExecutionAttempt`], carrying its
/// [`bindings::OracleExecutionBindings`], into `retained.config`'s one lock.
///
/// Shared by [`Oracle::audit_and_bind`] and DB-free unit tests so both exercise
/// the exact production leader audit-and-bind sequence without requiring a live
/// catalog database.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when the deadline has expired, or
/// [`BifrostError::QueryExecutionFailed`] when the audit decision is invalid or
/// the execution attempt lock is missing or already published.
fn audit_and_bind_with(
    audit_sink: &dyn OracleAudit,
    audit: CutAuditInput<'_>,
    retained: &RetainedPhysicalPlan,
    cut_deadline: DateTime<Utc>,
    live: Option<live::LiveDispatch>,
    profile: &profile::QueryProfile,
) -> Result<Arc<bindings::OracleExecutionBindings>, BifrostError> {
    let _audit_bind = profile.audit_bind.timer();
    let decision = read_decision(
        audit.context,
        &audit.request.sql,
        audit.cuts,
        audit.permission_digest,
        audit.query_class,
        audit.oracle_count,
        audit.deadline,
    )
    .inspect_err(|error| tracing::error!(error = %error, "Oracle read decision is invalid"))?;
    audit_sink.stage_read_decision(audit.context, decision);
    let admitted = audit.admitted;
    vortex_scan::bind_plan_attempt_context(
        retained.root.as_ref(),
        Some(admitted.cancellation.clone()),
        admitted
            .execution()
            .map(|exec| Arc::clone(exec.memory_pool())),
    );
    let attempt_lock = retained
        .config
        .get_extension::<bifrost_execution::attempt::ExecutionAttemptLock>()
        .ok_or(BifrostError::QueryExecutionFailed)?;
    let value = bindings::OracleExecutionBindings::new(bindings::OracleExecutionBindingInputs {
        grant: bindings::OracleExecutionGrant {
            query_class: audit.query_class,
            cancellation: admitted.cancellation.clone(),
            deadline: cut_deadline,
        },
        live,
        degraded: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    if retained.live_listing_lost {
        live::record_live_tail_unavailable(value.degraded());
    }
    let (attempt, bound) = value.into_attempt();
    attempt_lock
        .set(attempt)
        .map_err(|_| BifrostError::QueryExecutionFailed)?;
    Ok(bound)
}

/// Executes one retained root, graphless or on the Analytical graph, against
/// explicit resource, Analytical handle, and audit owners.
///
/// Shared by [`Oracle::execute_retained_root`] and the crate-level
/// retained-root dispatch tests so tests exercise the exact Interactive and
/// Analytical admission, leasing, publication, dispatch, and metric-fold path
/// without needing a live catalog database.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when process pressure keeps the
/// query paused past its deadline,
/// [`BifrostError::OracleRoleUnavailable`] when an Analytical root has no
/// handle or attempt identity, and otherwise the stable admission, supervisor,
/// reservation, runtime, or `DataFusion` execution error.
async fn execute_retained_root_with(
    resources: &OracleResources,
    analytical: Option<&analytical::AnalyticalExecutionHandle>,
    audit: &Arc<dyn OracleAudit>,
    input: RetainedExecutionInput<'_>,
) -> Result<CutExecution, BifrostError> {
    let RetainedExecutionInput {
        retained,
        query_class,
        context,
        admitted,
        participant_cut,
        deadline,
        analytical: analytical_attempt,
        running_query,
        profile,
    } = input;
    let RetainedPhysicalPlan {
        config,
        root,
        analyze,
        ..
    } = retained;
    // Process pressure pauses the query before it executes; it then
    // runs as Bifrost work of its tenant on the shared CPU lanes.
    let workloads = resources.workloads();
    let operation = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        workloads.admit(Workload::Bifrost, Some(context.data_tenant_id), None),
    )
    .await
    .map_err(|_| BifrostError::QueryTimeout)?;
    let lanes = workloads.lanes().clone();
    let (handle, attempt) = match query_class {
        // Only a node that composed the handle plans a distributed root, so
        // an Analytical class without one is a broken invariant, never a
        // reason to run the root locally under the wrong class.
        QueryClass::Analytical => analytical
            .zip(analytical_attempt)
            .ok_or(BifrostError::OracleRoleUnavailable)?,
        QueryClass::Interactive => {
            admitted.retain_root(&root, profile);
            let task = admitted.execution_task(config)?;
            let scan_stats = OracleQueryScanStats::from_plan(root.as_ref());
            let schema = Explanation::schema(&root, analyze);
            let batches =
                execute_dispatched_plan(lanes, operation, &root, analyze, task, |batches| {
                    audit_tenant_refusal_with(audit, context, batches)
                })
                .await?;
            return Ok(CutExecution {
                schema,
                batches,
                scan_stats,
                degraded_sources: Arc::new(std::sync::Mutex::new(Vec::new())),
                query_class: QueryClass::Interactive,
            });
        }
    };
    let (leader, ownership) = handle.lease_session(analytical::AnalyticalLeaseInputs {
        attempt,
        cut: participant_cut,
        context,
        admitted,
        config,
        deadline: tokio::time::Instant::from_std(deadline),
    })?;
    let graph = ownership.key().graph();
    admitted.analytical = Some(ownership);
    // Execution moves the public entry onto the graph: from here the graph
    // is what "running" describes, and only its joined cleanup may retire
    // it. A refusal leaves the owner on the stream, which still fails it.
    if let Some(owner) = running_query.take()
        && let Err(returned) = handle.retain_running_query(graph, owner)
    {
        *running_query = Some(*returned);
    }
    // Published only after activation and immediately before dispatch, so
    // no follower is charged for a graph that never opened.
    if let Some(ownership) = admitted.analytical.as_mut() {
        ownership.publish_participants().await?;
    }
    let mut scan_stats = OracleQueryScanStats::from_plan(root.as_ref());
    let schema = Explanation::schema(&root, analyze);
    let batches = execute_dispatched_plan(
        lanes,
        operation,
        &root,
        analyze,
        leader.task_ctx(),
        |batches| audit_tenant_refusal_with(audit, context, batches),
    )
    .await?;
    if let Some(ownership) = admitted.analytical.as_ref() {
        ownership.retain_metric_fold(analytical::AnalyticalGraphMetricFold::new(
            root,
            scan_stats.open_distributed_scan(),
            Arc::clone(profile),
        ))?;
    }
    Ok(CutExecution {
        schema,
        batches,
        scan_stats,
        degraded_sources: Arc::new(std::sync::Mutex::new(Vec::new())),
        query_class: QueryClass::Analytical,
    })
}

/// Audits the first footer-tenant refusal `batches` fails with, once.
///
/// Every tier proves each opened file's footer tenant inside the shared scan,
/// on this leader or on a follower; the refusal reaches the leader as a stream
/// error. Auditing where the authenticated `context` lives ensures one query
/// stages at most one `tenant_file` security event while passing the stream
/// error through unchanged.
fn audit_tenant_refusal_with(
    audit: &Arc<dyn OracleAudit>,
    context: &AuthorizedQueryContext,
    batches: SendableRecordBatchStream,
) -> SendableRecordBatchStream {
    let schema = batches.schema();
    let audit = Arc::clone(audit);
    let mut context = Some(context.clone());
    let stream = batches.inspect(move |item| {
        let Err(error) = item else {
            return;
        };
        if QueryCatalogError::find(error) != Some(BifrostError::QueryTenantInvariant) {
            return;
        }
        let Some(query) = context.take() else {
            return;
        };
        metrics::counter!(
            "bifrost_oracle_security_events_total",
            "event_class" => "tenant_file"
        )
        .increment(1);
        audit.stage_security_violation(
            VerifiedSecurityContext {
                query,
                query_digest: None,
            },
            BifrostSecurityViolation {
                violation: BifrostSecurityViolationKind::TenantFile,
                phase: BifrostSecurityPhase::Source,
            },
        );
    });
    Box::pin(datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(schema, stream))
}

/// Returns `true` when `plan` is a single-partition metadata-only or
/// single-batch scalar aggregate/empty plan that can bypass `laned_batches`'s
/// per-batch lane hop wrapper after starting on a CPU lane.
fn is_single_batch_plan(plan: &dyn ExecutionPlan) -> bool {
    use datafusion::physical_plan::ExecutionPlanProperties as _;

    if plan.output_partitioning().partition_count() > 1 {
        return false;
    }
    let any = plan as &dyn std::any::Any;
    if any.is::<datafusion::physical_plan::empty::EmptyExec>()
        || any.is::<datafusion::physical_plan::placeholder_row::PlaceholderRowExec>()
    {
        return true;
    }
    if let Some(proj) = any.downcast_ref::<datafusion::physical_plan::projection::ProjectionExec>()
    {
        return is_single_batch_plan(proj.input().as_ref());
    }
    if let Some(coalesce) =
        any.downcast_ref::<datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec>()
    {
        return is_single_batch_plan(coalesce.input().as_ref());
    }
    if let Some(limit) = any.downcast_ref::<datafusion::physical_plan::limit::GlobalLimitExec>() {
        return limit.fetch() == Some(0) || is_single_batch_plan(limit.input().as_ref());
    }
    if let Some(agg) = any.downcast_ref::<datafusion::physical_plan::aggregates::AggregateExec>() {
        return agg.group_expr().is_empty();
    }
    if any.is::<fused::FusedScalarAggregateExec>()
        || any.is::<fused::FusedTwoPassTopKExec>()
        || any.is::<fused::FusedUnorderedLimitExec>()
    {
        return true;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDistinctRidersExec>() {
        return agg.is_scalar_aggregate();
    }
    if let Some(agg) = any.downcast_ref::<vortex_engine::VortexAggregateExec>() {
        return agg.is_scalar_aggregate();
    }
    if let Some(dist) = any.downcast_ref::<datafusion_distributed::DistributedExec>() {
        return dist
            .children()
            .first()
            .is_some_and(|child| is_single_batch_plan(child.as_ref()));
    }
    false
}

/// Pass-through stream wrapper that keeps `operation` live until the stream
/// drops without re-acquiring a CPU lane on each `poll_next`.
struct OperationBoundStream {
    /// Underlying single-batch result stream.
    inner: SendableRecordBatchStream,
    /// Admitted Bifrost operation held until the stream drops.
    _operation: wyrd_runtime::resources::Operation,
}

impl futures_util::Stream for OperationBoundStream {
    type Item = datafusion::error::Result<arrow::record_batch::RecordBatch>;

    /// Polls the wrapped single-batch stream directly without re-entering CPU lanes.
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl datafusion::execution::RecordBatchStream for OperationBoundStream {
    /// Returns the underlying stream schema.
    fn schema(&self) -> arrow::datatypes::SchemaRef {
        self.inner.schema()
    }
}

/// Start a query's execution with `start` on the process CPU `lanes` as
/// `operation`'s work, then poll its stream as [`laned_batches`] does, so
/// the entry execution, and any work it spawns, runs laned like every batch.
///
/// # Errors
/// Returns `start`'s error when the query cannot start.
#[cfg(test)]
async fn laned_execution(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    start: impl FnOnce() -> Result<SendableRecordBatchStream, BifrostError>,
) -> Result<SendableRecordBatchStream, BifrostError> {
    laned_execution_with_bypass(lanes, operation, false, start).await
}

/// Executes `root` through Oracle's CPU-lane dispatch boundary, bypassing the
/// per-batch [`laned_batches`] wrapper only when `!analyze` and
/// [`is_single_batch_plan`] proves the physical root is a single-partition
/// metadata or scalar-aggregate plan.
///
/// Shared by both `QueryClass::Interactive` and `QueryClass::Analytical` in
/// [`Oracle::execute_retained_root`].
///
/// # Errors
///
/// Returns the mapped DataFusion execution error when starting `root` fails.
async fn execute_dispatched_plan(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    root: &Arc<dyn ExecutionPlan>,
    analyze: bool,
    task: Arc<datafusion::execution::TaskContext>,
    wrap: impl FnOnce(SendableRecordBatchStream) -> SendableRecordBatchStream,
) -> Result<SendableRecordBatchStream, BifrostError> {
    let bypass_laned_batches = !analyze && is_single_batch_plan(root.as_ref());
    laned_execution_with_bypass(lanes, operation, bypass_laned_batches, || {
        let batches = Explanation::execute(root, analyze, task)
            .map_err(|error| map_datafusion_error(&error))?;
        Ok(wrap(batches))
    })
    .await
}

/// Like `laned_execution`, optionally bypassing the per-batch
/// [`laned_batches`] unfold wrapper for single-batch / metadata-only plans
/// while still starting on a CPU lane and keeping `operation` live until drop.
///
/// # Errors
/// Returns `start`'s error when the query cannot start.
async fn laned_execution_with_bypass(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    bypass_laned_batches: bool,
    start: impl FnOnce() -> Result<SendableRecordBatchStream, BifrostError>,
) -> Result<SendableRecordBatchStream, BifrostError> {
    let batches = lanes
        .laned(operation.context(), async move { start() })
        .await?;
    if bypass_laned_batches {
        Ok(Box::pin(OperationBoundStream {
            inner: batches,
            _operation: operation,
        }))
    } else {
        Ok(laned_batches(lanes, operation, batches))
    }
}

/// `batches` with every poll on the process CPU `lanes` as `operation`'s
/// work, holding no lane between batches; the stream keeps `operation` live
/// until it drops, so the query counts as Bifrost demand while it runs.
fn laned_batches(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    batches: SendableRecordBatchStream,
) -> SendableRecordBatchStream {
    let schema = batches.schema();
    let context = operation.context();
    let stream =
        futures_util::stream::unfold((batches, operation), move |(mut batches, operation)| {
            let lanes = lanes.clone();
            async move {
                let next = lanes.laned(context, batches.next()).await?;
                Some((next, (batches, operation)))
            }
        });
    Box::pin(datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(schema, stream))
}
