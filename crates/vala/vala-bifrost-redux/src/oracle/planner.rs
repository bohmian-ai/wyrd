//! SQL planning owner for Oracle's immutable visibility cut.
//!
//! Planning validates read-only requests, reads the query's cut and pins
//! tenant-qualified metadata under one deadline, and builds
//! session-local providers without performing admission, audit, or row
//! execution side effects. The query class is derived
//! later from the physical root alone, so nothing here classifies.

use std::sync::Arc;
use std::time::Instant;

use num_traits::ToPrimitive;

use super::*;
use super::{
    AuthorizedQueryContext, BifrostCatalog, BifrostCatalogError, BifrostError, PlannedSqlCut,
    TableRef,
};
use crate::catalog::{PinnedSealedTable, TableUid, TenantTableBinding};

/// Byte ceiling for cached parsed SQL statements per [`OraclePlanner`].
const PARSE_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Byte ceiling for cached pre-bind logical plan templates per [`OraclePlanner`].
const LOGICAL_PLAN_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Cache key for pre-bind, pre-authorization `LogicalPlan` templates.
///
/// Keyed by `(sql, [(table_uid, current_schema_id)])` so schema evolution
/// automatically invalidates the template; tenant isolation, row restriction,
/// parameter binding, and payload-column authorization still run fresh on
/// every query after rebinding `TableScan::source` to the current cut.
pub(super) type LogicalPlanCacheKey = (String, Vec<(TableUid, i32)>);

/// Cached pre-bind logical plan template coupled with its shared memory-ledger
/// reservation so eviction never releases charges while a borrower holds it.
pub(super) struct ChargedLogicalPlan {
    /// The stripped pre-bind logical plan template.
    pub(super) plan: datafusion::logical_expr::LogicalPlan,
    /// Conservative retained heap bytes charged to the Oracle memory root.
    retained_bytes: usize,
    /// Ownership of `retained_bytes` on the Oracle memory root.
    _reservation: crate::resources::MetadataReservation,
}

/// Estimates conservative retained heap bytes for one parsed SQL entry.
fn estimate_parsed_query_bytes(sql: &str, tables: &[TableRef]) -> usize {
    let tables_bytes: usize = tables
        .iter()
        .map(|table| std::mem::size_of::<TableRef>() + table.name.capacity())
        .sum();
    std::mem::size_of::<ParsedQuery>()
        .saturating_add(sql.len().saturating_mul(4))
        .saturating_add(tables_bytes)
        .max(256)
}

/// Estimates conservative retained heap bytes for one pre-bind logical plan
/// template entry.
fn estimate_logical_plan_bytes(
    key: &LogicalPlanCacheKey,
    plan: &datafusion::logical_expr::LogicalPlan,
) -> usize {
    use datafusion::common::tree_node::TreeNode as _;

    let mut nodes = 0_usize;
    let _ = plan.apply(|_| {
        nodes = nodes.saturating_add(1);
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    });
    std::mem::size_of::<ChargedLogicalPlan>()
        .saturating_add(key.0.len())
        .saturating_add(
            key.1
                .len()
                .saturating_mul(std::mem::size_of::<(TableUid, i32)>()),
        )
        .saturating_add(nodes.saturating_mul(512))
        .max(512)
}

/// One validated request's only parse: the statement planning lowers and the
/// distinct canonical tables it reads.
///
/// Only [`OraclePlanner::parse_query`] builds one, so holding it proves the
/// request passed the query floor. Whoever passes it on keeps it with the
/// request it was parsed from.
#[derive(Debug, Clone)]
pub struct ParsedQuery {
    /// The validated statement.
    pub(super) statement: Arc<DfStatement>,
    /// The statement's distinct canonical table references.
    pub(super) tables: Arc<Vec<TableRef>>,
    /// Conservative retained heap bytes charged when cached.
    retained_bytes: usize,
    /// Shared memory-ledger ownership held until the last borrower drops.
    _reservation: Option<Arc<crate::resources::MetadataReservation>>,
}

/// Query floor and logical-plan preparation owner.
///
/// Snapshot preparation has no admission bound of its own: concurrent pins
/// wait for a connection from the bounded runtime Postgres pool inside their
/// leader deadline, and execution is bounded later by Oracle's query
/// admission.
#[derive(Clone)]
pub struct OraclePlanner {
    /// Synchronous floor, deadline, and capacity configuration.
    pub(super) config: OracleConfig,
    /// Shared Oracle metadata-memory issuer; when absent, parse and logical
    /// caches skip insertion so no retained heap escapes ledger admission.
    metadata_resources: Option<crate::resources::OracleMetadataResources>,
    /// Bounded cache of validated parsed SQL statements keyed by SQL text.
    parse_cache: mini_moka::sync::Cache<String, ParsedQuery>,
    /// Bounded cache of pre-bind logical plan templates keyed by SQL text and
    /// table `(TableUid, current_schema_id)` pairs.
    logical_cache: mini_moka::sync::Cache<LogicalPlanCacheKey, Arc<ChargedLogicalPlan>>,
}

impl std::fmt::Debug for OraclePlanner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OraclePlanner")
            .field("config", &self.config)
            .field("parse_cache_entries", &self.parse_cache.entry_count())
            .field("logical_cache_entries", &self.logical_cache.entry_count())
            .finish_non_exhaustive()
    }
}

impl OraclePlanner {
    /// Creates a planner with bounded synchronous validation settings.
    ///
    /// Parse and logical-template caches admit entries only once
    /// [`Self::with_metadata_resources`] attaches the shared Oracle memory root.
    #[must_use]
    pub fn new(config: OracleConfig) -> Self {
        let parse_cache = mini_moka::sync::Cache::builder()
            .max_capacity(PARSE_CACHE_MAX_BYTES)
            .weigher(|_, parsed: &ParsedQuery| {
                u32::try_from(parsed.retained_bytes).unwrap_or(u32::MAX)
            })
            .build();
        let logical_cache = mini_moka::sync::Cache::builder()
            .max_capacity(LOGICAL_PLAN_CACHE_MAX_BYTES)
            .weigher(|_, entry: &Arc<ChargedLogicalPlan>| {
                u32::try_from(entry.retained_bytes).unwrap_or(u32::MAX)
            })
            .build();
        Self {
            config,
            metadata_resources: None,
            parse_cache,
            logical_cache,
        }
    }

    /// Attaches the shared Oracle metadata-memory issuer so parse and
    /// logical-template cache entries are admitted and charged on the process
    /// memory ledger.
    #[must_use]
    pub fn with_metadata_resources(
        mut self,
        resources: crate::resources::OracleMetadataResources,
    ) -> Self {
        self.metadata_resources = Some(resources);
        self
    }

    /// Returns a cached pre-bind logical plan template for `key`, if present.
    #[must_use]
    pub(super) fn get_logical_plan(
        &self,
        key: &LogicalPlanCacheKey,
    ) -> Option<Arc<ChargedLogicalPlan>> {
        self.logical_cache.get(key)
    }

    /// Reserves retained bytes on the shared ledger and stores a pre-bind
    /// logical plan template under `key`, skipping caching on refusal.
    pub(super) fn put_logical_plan(
        &self,
        key: LogicalPlanCacheKey,
        plan: datafusion::logical_expr::LogicalPlan,
    ) {
        let Some(resources) = &self.metadata_resources else {
            return;
        };
        let retained_bytes = estimate_logical_plan_bytes(&key, &plan);
        let Ok(reservation) = resources.try_reserve_metadata(retained_bytes) else {
            return;
        };
        self.logical_cache.insert(
            key,
            Arc::new(ChargedLogicalPlan {
                plan,
                retained_bytes,
                _reservation: reservation,
            }),
        );
    }

    /// Checks one request against the floor that needs no parse: its public
    /// shape and this planner's SQL byte limit.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryInvalidSql`] for either violation.
    pub(super) fn check_floor(&self, request: &BifrostQueryRequest) -> Result<(), BifrostError> {
        request
            .validate()
            .map_err(|error| BifrostError::QueryInvalidSql {
                detail: error.to_string(),
            })?;
        if request.sql.len() > self.config.max_sql_bytes {
            return Err(BifrostError::QueryInvalidSql {
                detail: "query exceeds configured SQL byte limit".to_owned(),
            });
        }
        Ok(())
    }

    /// Validates one non-empty, single-statement `SELECT` request and parses
    /// it once, off the calling async worker.
    ///
    /// The parse is synchronous CPU work, so it runs on a blocking worker
    /// holding one of the process CPU lanes as `tenant`'s Bifrost work. The
    /// caller waits for that lane here, inside `deadline`, so a blocking
    /// worker is taken only once a lane is granted. The lane is returned
    /// before this resolves, ahead of any catalog or storage wait. A parse
    /// still running at `deadline` cannot be interrupted: the caller gets a
    /// timeout, and the parse keeps its lane and operation until it returns,
    /// when its result is dropped. The request travels through the parse and
    /// back so its SQL is never copied.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryInvalidSql`] for floor violations,
    /// [`BifrostError::QueryTimeout`] when `deadline` passes first, and
    /// [`BifrostError::QueryExecutionFailed`] when the parse did not finish.
    pub async fn parse_query(
        &self,
        workloads: &wyrd_runtime::resources::WorkloadManager,
        tenant: wyrd_spec::DataTenantId,
        request: BifrostQueryRequest,
        deadline: Instant,
    ) -> Result<(BifrostQueryRequest, ParsedQuery), BifrostError> {
        self.check_floor(&request)?;
        if let Some(cached) = self.parse_cache.get(&request.sql) {
            return Ok((request, cached));
        }
        let operation = workloads.begin(
            wyrd_runtime::resources::Workload::Bifrost,
            Some(tenant),
            None,
        );
        let parse = workloads
            .lanes()
            .dispatch_blocking(operation.context(), move || {
                let _operation = operation;
                let parsed = parse_select(&request.sql);
                (request, parsed)
            });
        let (request, parsed) =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), parse)
                .await
                .map_err(|_| BifrostError::QueryTimeout)?
                .map_err(|_| BifrostError::QueryExecutionFailed)?;
        let (statement, tables) = parsed?;
        let retained_bytes = estimate_parsed_query_bytes(&request.sql, &tables);
        let reservation = self
            .metadata_resources
            .as_ref()
            .and_then(|resources| resources.try_reserve_metadata(retained_bytes).ok())
            .map(Arc::new);
        let should_cache = reservation.is_some();
        let parsed = ParsedQuery {
            statement: Arc::new(statement),
            tables: Arc::new(tables),
            retained_bytes,
            _reservation: reservation,
        };
        if should_cache {
            self.parse_cache.insert(request.sql.clone(), parsed.clone());
        }
        Ok((request, parsed))
    }

    /// Projects one request's `deadline_ms` to the total budget it runs under.
    ///
    /// A positive value is honored up to this planner's maximum deadline and
    /// clamped to it above. An omitted, zero, or negative value takes the
    /// configured default, so every entry that owns a planner built from the
    /// boot-resolved configuration — local Oracle entry and public forwarding
    /// alike — resolves the same budget. The maximum is what Forge's snapshot
    /// retention is sized against, so no query outlives the snapshot it read.
    #[must_use]
    pub fn request_deadline(&self, requested_ms: Option<i64>) -> Duration {
        requested_ms
            .and_then(|deadline_ms| u64::try_from(deadline_ms).ok())
            .filter(|deadline_ms| *deadline_ms != 0)
            .map_or(self.config.default_deadline, Duration::from_millis)
            .min(self.config.max_deadline)
    }
}

impl OraclePlanner {
    /// Reads the complete cut and materializes every table from it, rereading
    /// once if a selected metadata document is already gone.
    ///
    /// One read-only SQL statement returns every pointer and hot candidate.
    /// The resolved tables are authorized next, still before any object IO,
    /// and then every table's metadata and manifests are read concurrently.
    /// Only an object-store `NotFound` on a selected document — a catalog move
    /// that already deleted it — rereads, and only once. The first read may
    /// come from the node's cut cache, bounded by `not_before`; the reread
    /// always reads Postgres.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryForbidden`] when the caller's grants do not
    /// cover every resolved table, the public catalog error for an
    /// unregistered table or a failed read or materialization, and the second
    /// `NotFound` as the catalog's public failure.
    async fn read_and_materialize(
        tables: &[TableRef],
        context: &AuthorizedQueryContext,
        catalog: &BifrostCatalog,
        profile: &super::profile::QueryProfile,
        not_before: Option<Instant>,
    ) -> Result<Vec<PinnedSealedTable>, BifrostError> {
        let tenant = context.data_tenant_id;
        let mut reread = false;
        loop {
            let read = profile.cut_read.timer();
            let cut = if reread {
                catalog.read_cut(tenant, tables).await
            } else {
                catalog.read_cut_cached(tenant, tables, not_before).await
            };
            let cut = cut.map_err(BifrostCatalogError::into_public)?;
            read.done();
            let identities = cut
                .iter()
                .zip(tables)
                .map(|(table_cut, table)| {
                    TenantTableBinding::resolve((tenant, table.clone()))
                        .map(|binding| {
                            (binding, TableUid::from_bytes(table_cut.identity.table_uid))
                        })
                        .map_err(|error| {
                            BifrostCatalogError::InvalidBinding(error.to_string()).into_public()
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            // Authorized on the resolved identities, before any metadata,
            // manifest, or data object is opened: the first point at which
            // every table has its registered UID.
            super::authorize_resolved_tables(context, &identities)?;
            let materialize = profile.cut_materialize.timer();
            let materialized = futures_util::future::try_join_all(
                cut.into_iter()
                    .zip(tables)
                    .map(|(table_cut, table)| catalog.materialize_cut(tenant, table, table_cut)),
            )
            .await;
            materialize.done();
            match materialized {
                Ok(cuts) => return Ok(cuts),
                Err(error) if error.is_missing_object() && !reread => {
                    tracing::warn!(
                        tables = tables.len(),
                        "Oracle reread its cut after a selected metadata document was removed"
                    );
                    reread = true;
                }
                Err(error) => return Err(error.into_public()),
            }
        }
    }

    /// Pins the immutable source cut for one SQL attempt.
    ///
    /// The planner owns parsing-adjacent metadata work and never executes rows;
    /// provider installation remains an Oracle composition concern after audit.
    /// The whole pin — cut read, authorization, and materialization — runs
    /// under the leader deadline. Nothing durable is recorded, so a failed or
    /// dropped pin leaves nothing to release. Nothing here derives a class —
    /// the class comes from the physical root built on top of this cut. The
    /// pin times its reads into `profile`, which a selection retry passes
    /// again so one query emits one profile, along with the validated
    /// `statement` every physical build plans from.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryTimeout`] when the deadline passes first,
    /// and authorization, catalog, or byte-accounting failures otherwise.
    pub(super) async fn pin_cut(
        &self,
        context: &AuthorizedQueryContext,
        (statement, tables): (Arc<DfStatement>, &[TableRef]),
        deadline: Instant,
        catalog: &Arc<BifrostCatalog>,
        profile: Arc<super::profile::QueryProfile>,
    ) -> Result<PlannedSqlCut, BifrostError> {
        let cuts = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            Self::read_and_materialize(
                tables,
                context,
                catalog,
                &profile,
                deadline.checked_sub(self.config.max_deadline),
            ),
        )
        .await
        .map_err(|_| BifrostError::QueryTimeout)??;
        let warehouse_local = matches!(
            catalog.storage().backend(),
            wyrd_storage::BackendConfig::Local { .. }
        );
        let local_ratio = local_ratio(&cuts, warehouse_local)?;
        tracing::debug!(
            tables = tables.len(),
            hot_files = cuts.iter().map(|cut| cut.hot_files.len()).sum::<usize>(),
            iceberg_files = cuts
                .iter()
                .map(|cut| cut.iceberg_files.len())
                .sum::<usize>(),
            "Oracle pinned one sealed cut"
        );
        Ok(PlannedSqlCut {
            statement,
            cuts,
            local_ratio,
            profile,
        })
    }
}

/// Derives the fraction of a cut's pinned bytes this node reads from local disk.
///
/// Hot (staged) files are always local. Published and compacted Iceberg files
/// are local only when the warehouse itself is the local filesystem, and
/// remote on S3, GCS, or Azure. A cut with no sealed bytes reads nothing
/// remote, so it is fully local: extra partitions would only hide IO latency
/// that does not exist.
///
/// # Errors
/// Returns [`BifrostError::QueryAdmissionRejected`] when a persisted size is
/// negative or the byte totals overflow.
fn local_ratio(cuts: &[PinnedSealedTable], warehouse_local: bool) -> Result<f64, BifrostError> {
    let local_bytes = cuts.iter().try_fold(0_u64, |total, cut| {
        cut.hot_files.iter().try_fold(total, |total, file| {
            let bytes =
                u64::try_from(file.file_size).map_err(|_| BifrostError::QueryAdmissionRejected)?;
            total
                .checked_add(bytes)
                .ok_or(BifrostError::QueryAdmissionRejected)
        })
    })?;
    let remote_bytes = cuts.iter().try_fold(0_u64, |total, cut| {
        cut.iceberg_files.iter().try_fold(total, |total, file| {
            total
                .checked_add(file.file_size)
                .ok_or(BifrostError::QueryAdmissionRejected)
        })
    })?;
    let total_bytes = local_bytes
        .checked_add(remote_bytes)
        .ok_or(BifrostError::QueryAdmissionRejected)?;
    if warehouse_local || total_bytes == 0 {
        return Ok(1.0);
    }
    local_bytes
        .to_f64()
        .zip(total_bytes.to_f64())
        .map(|(local, total)| local / total)
        .ok_or(BifrostError::QueryAdmissionRejected)
}

#[cfg(test)]
mod tests {
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;
    use datafusion::execution::context::SessionContext;
    use std::sync::Arc;

    use super::{local_ratio, register_session_table};
    use crate::catalog::{TableRef, TenantTableBinding};
    use crate::namespaces::BifrostNamespace;
    use wyrd_spec::DataTenantId;

    /// A cut with no sealed bytes reads nothing remote, so it is fully local
    /// on every warehouse backend.
    #[test]
    fn empty_cut_is_fully_local() {
        assert!((local_ratio(&[], false).expect("empty remote cut") - 1.0).abs() < f64::EPSILON);
        assert!((local_ratio(&[], true).expect("empty local cut") - 1.0).abs() < f64::EPSILON);
    }

    /// One query request over `sql`.
    fn request(sql: &str) -> wyrd_spec::vala::api::BifrostQueryRequest {
        wyrd_spec::vala::api::BifrostQueryRequest {
            sql: sql.to_owned(),
            params: Vec::new(),
            deadline_ms: None,
        }
    }

    /// A parse waits for a CPU lane inside the request deadline, returns its
    /// lane before it resolves, and hands the request back with its tables.
    ///
    /// # Panics
    ///
    /// Panics when a parse runs without a lane, outlives its deadline, keeps
    /// a lane after resolving, or loses the request or its tables.
    #[tokio::test]
    async fn parse_takes_one_lane_inside_the_deadline_and_returns_it() {
        use std::time::{Duration, Instant};
        use wyrd_runtime::resources::{ProcessResources, Workload};

        let workloads = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30)
            .workloads()
            .clone();
        let planner = super::OraclePlanner::new(super::OracleConfig::default());
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("test tenant identity");
        let sql = "SELECT * FROM bifrost.traces.spans";

        let busy = workloads
            .lanes()
            .acquire(workloads.begin(Workload::Gateway, None, None).context())
            .await;
        let refused = planner
            .parse_query(
                &workloads,
                tenant,
                request(sql),
                Instant::now() + Duration::from_millis(20),
            )
            .await;
        assert!(
            matches!(refused, Err(super::BifrostError::QueryTimeout)),
            "a parse with no lane times out at the deadline: {refused:?}"
        );
        assert_eq!(
            workloads.lanes().waiting(),
            0,
            "a timed-out parse stops waiting"
        );
        // Floor violations that need no parse are refused without a lane.
        for invalid in [
            String::new(),
            " ".repeat(super::OracleConfig::default().max_sql_bytes + 1),
        ] {
            let refused = planner
                .parse_query(&workloads, tenant, request(&invalid), Instant::now())
                .await;
            assert!(matches!(
                refused,
                Err(super::BifrostError::QueryInvalidSql { .. })
            ));
        }
        drop(busy);

        let deadline = Instant::now() + Duration::from_secs(30);
        let (returned, parsed) = planner
            .parse_query(&workloads, tenant, request(sql), deadline)
            .await
            .expect("a valid query parses once a lane is free");
        assert_eq!(returned.sql, sql, "the request comes back unchanged");
        assert_eq!(
            parsed.tables.iter().map(TableRef::fqn).collect::<Vec<_>>(),
            ["bifrost.traces.spans"]
        );
        assert_eq!(
            workloads.lanes().free(),
            1,
            "the lane is returned before any IO"
        );
        let refused = planner
            .parse_query(&workloads, tenant, request("UPDATE x SET y = 1"), deadline)
            .await;
        assert!(matches!(
            refused,
            Err(super::BifrostError::QueryInvalidSql { .. })
        ));
        assert_eq!(
            workloads.lanes().free(),
            1,
            "a refused parse returns its lane"
        );
    }

    /// Both canonical hierarchy and quoted dotted-FQN SQL resolve identically.
    ///
    /// # Panics
    ///
    /// Panics when the tenant, binding, or provider cannot be built, registration
    /// fails, or either the hierarchical or the quoted dotted query fails to plan.
    #[tokio::test]
    async fn quoted_dotted_identifier_resolves_alongside_canonical_name() {
        let session = SessionContext::new();
        let binding = TenantTableBinding::resolve((
            DataTenantId::new(uuid::Uuid::now_v7()).expect("test tenant identity"),
            TableRef::new(BifrostNamespace::Traces, "spans"),
        ))
        .expect("test table binding");
        let provider = MemTable::try_new(
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)])),
            vec![Vec::new()],
        )
        .expect("schema-only provider");
        register_session_table(&session, &binding, Arc::new(provider))
            .expect("register canonical and quoted aliases");

        for sql in [
            "SELECT * FROM bifrost.traces.spans",
            "SELECT * FROM \"bifrost.traces.spans\"",
        ] {
            session
                .sql(sql)
                .await
                .unwrap_or_else(|error| panic!("{sql} must resolve: {error}"));
        }
    }

    /// Parse and logical-template caches charge retained bytes on the shared
    /// Oracle ledger, continue uncached on admission refusal, and retain
    /// charges across cache eviction until the final borrower drops.
    #[tokio::test]
    async fn parse_and_logical_caches_charge_ledger_handle_refusal_and_retain_until_drop() {
        use mini_moka::sync::ConcurrentCacheExt as _;
        use std::time::{Duration, Instant};
        use wyrd_runtime::resources::ProcessResources;

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let cap = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes;
        let idle = used();

        let workloads = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30)
            .workloads()
            .clone();
        let planner = super::OraclePlanner::new(super::OracleConfig::default())
            .with_metadata_resources(oracle.metadata());
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("test tenant identity");
        let sql = "SELECT * FROM bifrost.traces.spans";

        // 1. Parse cache miss -> inserts charged entry.
        let (_, parsed_held) = planner
            .parse_query(
                &workloads,
                tenant,
                request(sql),
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .expect("parse succeeds");
        let after_parse = used();
        assert!(
            after_parse > idle,
            "parse cache entry must charge the shared ledger"
        );

        // Eviction retains charge while caller holds `parsed_held`.
        let sql_key = sql.to_owned();
        planner.parse_cache.invalidate(&sql_key);
        planner.parse_cache.sync();
        assert_eq!(
            used(),
            after_parse,
            "evicted parse entry stays charged until final borrower drops"
        );
        drop(parsed_held);
        assert_eq!(
            used(),
            idle,
            "dropping final parse borrower releases charge"
        );

        // 2. Logical plan cache miss -> inserts charged entry.
        let plan = datafusion::logical_expr::LogicalPlan::EmptyRelation(
            datafusion::logical_expr::EmptyRelation {
                produce_one_row: false,
                schema: Arc::new(datafusion::common::DFSchema::empty()),
            },
        );
        let key: super::LogicalPlanCacheKey = (sql.to_owned(), vec![]);
        planner.put_logical_plan(key.clone(), plan.clone());
        let after_logical = used();
        assert!(
            after_logical > idle,
            "logical plan template must charge the shared ledger"
        );
        let held_plan = planner
            .get_logical_plan(&key)
            .expect("logical template is cached");
        planner.logical_cache.invalidate(&key);
        planner.logical_cache.sync();
        assert_eq!(
            used(),
            after_logical,
            "evicted logical template stays charged until final borrower drops"
        );
        drop(held_plan);
        assert_eq!(
            used(),
            idle,
            "dropping final logical borrower releases charge"
        );

        // 3. Admission refusal preserves valid uncached operation for both caches.
        let fill = oracle
            .metadata()
            .try_reserve_metadata(cap.saturating_sub(idle))
            .expect("exhaust ledger room");
        let (_, uncached_parsed) = planner
            .parse_query(
                &workloads,
                tenant,
                request(sql),
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .expect("refusal must still parse query");
        assert_eq!(uncached_parsed.tables.len(), 1);
        assert!(
            planner.parse_cache.get(&sql_key).is_none(),
            "refused parse must not enter cache"
        );
        planner.put_logical_plan(key.clone(), plan);
        assert!(
            planner.get_logical_plan(&key).is_none(),
            "refused logical plan must not enter cache"
        );
        drop(uncached_parsed);
        drop(fill);
        assert_eq!(used(), idle);
    }
}
