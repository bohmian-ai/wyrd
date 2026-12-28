//! SQL planning owner for Oracle's immutable visibility cut.
//!
//! Planning validates read-only requests, reads the query's cut and pins
//! tenant-qualified metadata under one deadline, and builds
//! session-local providers without performing admission, audit, or row
//! execution side effects. The query class is derived
//! later from the physical root alone, so nothing here classifies.

use std::sync::Arc;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, TryLockError};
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

/// Byte ceiling for cached post-bind, post-optimization logical plan templates
/// per [`OraclePlanner`].
const OPTIMIZED_LOGICAL_PLAN_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Byte ceiling for cached local, persisted-only physical plan templates per
/// [`OraclePlanner`].
const PHYSICAL_PLAN_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Hashable, equality-comparable projection of [`QueryParam`] for plan cache
/// keys.
///
/// Floats compare by IEEE-754 bit pattern so `Eq` and `Hash` are total and
/// distinct NaN or signed-zero bindings never alias.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum CacheableQueryParam {
    /// SQL `NULL`.
    Null,
    /// Boolean scalar.
    Bool(bool),
    /// 64-bit signed integer scalar.
    Int(i64),
    /// 64-bit IEEE-754 float scalar stored as raw bits.
    Float(u64),
    /// UTF-8 string scalar.
    String(String),
}

impl CacheableQueryParam {
    /// Converts `params` into their cache-key representation in positional
    /// order.
    #[must_use]
    pub(super) fn from_slice(params: &[QueryParam]) -> Vec<Self> {
        params
            .iter()
            .map(|param| match param {
                QueryParam::Null => Self::Null,
                QueryParam::Bool(value) => Self::Bool(*value),
                QueryParam::Int(value) => Self::Int(*value),
                QueryParam::Float(value) => Self::Float(value.to_bits()),
                QueryParam::String(value) => Self::String(value.clone()),
            })
            .collect()
    }

    /// Estimates heap bytes retained by this parameter value.
    fn heap_bytes(&self) -> usize {
        match self {
            Self::String(value) => value.len(),
            Self::Null | Self::Bool(_) | Self::Int(_) | Self::Float(_) => 0,
        }
    }
}

/// Canonical verification-table row-visibility scope for plan cache keys.
///
/// Queries that touch no `bifrost.verification.*` table use
/// [`Self::NotApplicable`]. Queries that touch managed verification tables
/// carry either [`Self::TenantWide`] or the sorted, deduplicated set of
/// granted card scopes so two principals with different row visibility never
/// share a cached plan.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub(super) enum VerificationRowScope {
    /// Query touches no `bifrost.verification.*` table.
    NotApplicable,
    /// Principal holds tenant-wide `Executions:Read` (`card_objects` is `None`).
    TenantWide,
    /// Principal holds only the listed `(kind_wire_name, card_name, uid)` card
    /// scopes, sorted and deduplicated.
    Scoped(Vec<(&'static str, String, Option<String>)>),
    /// The query reads the published executions as far as the reader is
    /// granted, whose rows are limited as the second scope says.
    Published(super::verification::ExecutionAccess, Box<Self>),
}

impl VerificationRowScope {
    /// Derives the canonical verification row-visibility scope for `context`
    /// over `cuts`, of which it may read the published executions as `access`
    /// says.
    #[must_use]
    pub(super) fn for_query(
        context: &AuthorizedQueryContext,
        cuts: &[PinnedSealedTable],
        access: Option<super::verification::ExecutionAccess>,
    ) -> Self {
        let rows = Self::rows(context, cuts);
        match access {
            Some(access) => Self::Published(access, Box::new(rows)),
            None => rows,
        }
    }

    /// The rows of the parent-scoped tables among `cuts` that `context` sees.
    fn rows(context: &AuthorizedQueryContext, cuts: &[PinnedSealedTable]) -> Self {
        let touches_verification = cuts
            .iter()
            .any(|cut| super::is_parent_scoped_table(&cut.binding.table_ref));
        if !touches_verification {
            return Self::NotApplicable;
        }
        let Some(objects) = context.principal.effective_permissions.card_objects(
            &wyrd_runtime::Resource::Executions,
            &wyrd_runtime::Action::Read,
        ) else {
            return Self::TenantWide;
        };
        let mut scopes: Vec<(&'static str, String, Option<String>)> = objects
            .iter()
            .map(|scope| match scope {
                wyrd_runtime::CardPermissionScope::Family { kind, name } => {
                    (kind.wire_name(), name.as_str().to_owned(), None)
                }
                wyrd_runtime::CardPermissionScope::Version { kind, name, uid } => (
                    kind.wire_name(),
                    name.as_str().to_owned(),
                    Some(uid.as_str().to_owned()),
                ),
            })
            .collect();
        scopes.sort_unstable();
        scopes.dedup();
        Self::Scoped(scopes)
    }

    /// Whether rows of a table the query reads are hidden from its reader.
    fn hides_rows(&self) -> bool {
        match self {
            Self::NotApplicable | Self::TenantWide => false,
            Self::Scoped(_) => true,
            Self::Published(access, rows) => access.omits_history() || rows.hides_rows(),
        }
    }

    /// Estimates heap bytes retained by this scope key.
    fn heap_bytes(&self) -> usize {
        match self {
            Self::NotApplicable | Self::TenantWide => 0,
            Self::Published(_, rows) => std::mem::size_of::<Self>() + rows.heap_bytes(),
            Self::Scoped(entries) => entries
                .iter()
                .map(|(_, name, uid)| {
                    std::mem::size_of::<(&'static str, String, Option<String>)>()
                        + name.len()
                        + uid.as_ref().map_or(0, String::len)
                })
                .sum(),
        }
    }
}

/// Cache key for pre-bind, pre-authorization `LogicalPlan` templates.
///
/// Keyed by `(sql, [(table_uid, current_schema_id)], execution access)` so
/// schema evolution automatically invalidates the template, and one planned
/// over the stored executions never serves a reader of the published ones;
/// tenant isolation, row restriction,
/// parameter binding, and payload-column authorization still run fresh on
/// every query after rebinding `TableScan::source` to the current cut.
pub(super) type LogicalPlanCacheKey = (
    String,
    Vec<(TableUid, i32)>,
    Option<super::verification::ExecutionAccess>,
);

/// Canonical Service-population restriction for plan-cache isolation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum ServicePopulationScope {
    /// Unscoped query (no Service population restriction).
    None,
    /// One exact Service version and its directly declared components.
    Exact {
        /// Exact selected Service UID.
        service_uid: wyrd_spec::ids::CardUid,
        /// Directly declared exact component UIDs.
        component_uids: Vec<wyrd_spec::ids::CardUid>,
    },
    /// Every row recorded under one Service name.
    Family(String),
}

impl ServicePopulationScope {
    /// Projects `context.population` into a hashable cache-key scope.
    pub(super) fn for_context(context: &super::AuthorizedQueryContext) -> Self {
        match context.population.as_deref() {
            None => Self::None,
            Some(wyrd_spec::analytics::ResolvedPopulation::Exact {
                service_uid,
                component_uids,
                ..
            }) => Self::Exact {
                service_uid: service_uid.clone(),
                component_uids: component_uids.clone(),
            },
            Some(wyrd_spec::analytics::ResolvedPopulation::Family { service_name }) => {
                Self::Family(service_name.clone())
            }
        }
    }
}

/// Cache key for post-bind, post-optimization `LogicalPlan` templates.
///
/// Explicitly includes `tenant_id` alongside `(TableUid, current_schema_id)`
/// pairs, bound parameter values, verification row-visibility scope, Service
/// population scope, row limit, and whether distributed planner settings
/// shaped logical optimization. Payload-column authorization still runs fresh
/// on every hit after rebinding `TableScan::source` to the current cut's
/// providers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct OptimizedLogicalPlanCacheKey {
    /// Authenticated tenant isolating every cache lookup.
    pub(super) tenant_id: DataTenantId,
    /// Validated SQL text.
    pub(super) sql: String,
    /// Bound parameter values in positional order.
    pub(super) params: Vec<CacheableQueryParam>,
    /// Pinned table identities and schema revisions.
    pub(super) tables: Vec<(TableUid, i32)>,
    /// Canonical verification row-visibility scope for the caller.
    pub(super) verification_scope: VerificationRowScope,
    /// Canonical Service-population restriction for the caller.
    pub(super) service_population: ServicePopulationScope,
    /// Optional server-side row limit injected into the logical plan.
    pub(super) row_limit: Option<u32>,
    /// Whether distributed planner settings shaped logical optimization.
    pub(super) is_distributed: bool,
}

/// Canonical borrowed key fields shared by [`PhysicalPlanCacheKey`] and
/// [`PhysicalPlanCacheKeyRef`] for `Eq` and `Hash`.
type PhysicalPlanKeyParts<'a> = (
    DataTenantId,
    &'a str,
    &'a [CacheableQueryParam],
    &'a [(TableUid, i32, Option<i64>)],
    &'a VerificationRowScope,
    &'a ServicePopulationScope,
    Option<u32>,
    usize,
);

/// Borrowed lookup view of [`PhysicalPlanCacheKey`] so cache hits and
/// invalidations avoid cloning `sql` and owned key collections.
pub(super) trait PhysicalPlanCacheKeyLookup {
    /// Returns the canonical fields used for equality and hashing.
    fn key_parts(&self) -> PhysicalPlanKeyParts<'_>;
}

impl PartialEq for dyn PhysicalPlanCacheKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn PhysicalPlanCacheKeyLookup + '_ {}

impl std::hash::Hash for dyn PhysicalPlanCacheKeyLookup + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

/// Cache key for local, persisted-only, snapshot-pinned physical plans.
///
/// Keyed by authenticated tenant, SQL text, bound parameter values, pinned
/// `(TableUid, current_schema_id, current_snapshot_id)` tuples, verification
/// row-visibility scope, Service population scope, row limit, and the pod's
/// partition cap. Any snapshot advance, schema evolution, parameter change,
/// or tenant difference misses the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PhysicalPlanCacheKey {
    /// Authenticated tenant isolating every cache lookup.
    pub(super) tenant_id: DataTenantId,
    /// Validated SQL text.
    pub(super) sql: String,
    /// Bound parameter values in positional order.
    pub(super) params: Vec<CacheableQueryParam>,
    /// Pinned table identities, schema revisions, and Iceberg snapshot IDs.
    pub(super) snapshots: Vec<(TableUid, i32, Option<i64>)>,
    /// Canonical verification row-visibility scope for the caller.
    pub(super) verification_scope: VerificationRowScope,
    /// Canonical Service-population restriction for the caller.
    pub(super) service_population: ServicePopulationScope,
    /// Optional server-side row limit injected into the logical plan.
    pub(super) row_limit: Option<u32>,
    /// Pod-level partition cap derived from CPU and locality ratio.
    pub(super) partition_cap: usize,
}

impl PhysicalPlanCacheKeyLookup for PhysicalPlanCacheKey {
    fn key_parts(&self) -> PhysicalPlanKeyParts<'_> {
        (
            self.tenant_id,
            &self.sql,
            &self.params,
            &self.snapshots,
            &self.verification_scope,
            &self.service_population,
            self.row_limit,
            self.partition_cap,
        )
    }
}

impl std::hash::Hash for PhysicalPlanCacheKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

impl<'a> std::borrow::Borrow<dyn PhysicalPlanCacheKeyLookup + 'a> for Arc<PhysicalPlanCacheKey> {
    fn borrow(&self) -> &(dyn PhysicalPlanCacheKeyLookup + 'a) {
        self.as_ref()
    }
}

/// Borrowed lookup key for [`OraclePlanner::get_physical_plan_ref`] and
/// [`OraclePlanner::invalidate_physical_plan_ref`], avoiding cloning `sql` on
/// cache hits.
pub(super) struct PhysicalPlanCacheKeyRef<'a> {
    /// Authenticated tenant isolating every cache lookup.
    pub(super) tenant_id: DataTenantId,
    /// Borrowed validated SQL text.
    pub(super) sql: &'a str,
    /// Bound parameter values in positional order.
    pub(super) params: &'a [CacheableQueryParam],
    /// Pinned table identities, schema revisions, and Iceberg snapshot IDs.
    pub(super) snapshots: &'a [(TableUid, i32, Option<i64>)],
    /// Canonical verification row-visibility scope for the caller.
    pub(super) verification_scope: &'a VerificationRowScope,
    /// Canonical Service-population restriction for the caller.
    pub(super) service_population: &'a ServicePopulationScope,
    /// Optional server-side row limit injected into the logical plan.
    pub(super) row_limit: Option<u32>,
    /// Pod-level partition cap derived from CPU and locality ratio.
    pub(super) partition_cap: usize,
}

impl PhysicalPlanCacheKeyLookup for PhysicalPlanCacheKeyRef<'_> {
    fn key_parts(&self) -> PhysicalPlanKeyParts<'_> {
        (
            self.tenant_id,
            self.sql,
            self.params,
            self.snapshots,
            self.verification_scope,
            self.service_population,
            self.row_limit,
            self.partition_cap,
        )
    }
}

/// Per-leaf binding metadata preserved alongside a cached physical plan so
/// every execution clones each [`vortex_datafusion::VortexSource`] in-memory
/// with fresh metrics and a tenant-bound reader factory.
pub(super) struct CachedVortexLeaf {
    /// Whether this scan admits newly read segments into `RangeCache`.
    pub(super) cache_writes: bool,
    /// Pre-pruned file count from statistics (restored onto fresh `df_metrics`).
    pub(super) pruned_stats: usize,
    /// Pre-pruned file count from Bloom filters (restored onto fresh `df_metrics`).
    pub(super) pruned_bloom: usize,
}

/// Inputs to [`OraclePlanner::put_physical_plan`] describing one local,
/// persisted-only physical plan template ready for snapshot-pinned caching.
pub(super) struct PhysicalPlanTemplate {
    /// Optimized physical plan template (reset per execution before running).
    pub(super) plan: Arc<dyn ExecutionPlan>,
    /// Pre-encoded Vortex scan leaves in post-order traversal order.
    pub(super) vortex_leaves: Vec<CachedVortexLeaf>,
    /// Per-table live-listing scopes needed to prove zero live routes on hit.
    pub(super) listing_scopes: Vec<(String, crate::scan_sizing::ScanScope)>,
    /// Sized target partitions chosen for this snapshot cut.
    pub(super) target_partitions: usize,
    /// Sized row-group count for `oracle_query_row_groups_sized_total`.
    pub(super) sized_row_groups: u64,
    /// Whether the plan touches `bifrost.gateway.calls` sensitive payload
    /// columns.
    pub(super) touches_gateway_payload: bool,
}

/// Cached local, persisted-only physical execution plan coupled with its shared
/// memory-ledger reservation so eviction never releases charges while a
/// borrower holds it.
pub(super) struct ChargedPhysicalPlan {
    /// The cached physical plan template and its per-leaf metadata.
    pub(super) template: PhysicalPlanTemplate,
    /// Conservative retained heap bytes charged to the Oracle memory root.
    retained_bytes: usize,
    /// Ownership of `retained_bytes` on the Oracle memory root.
    _reservation: crate::resources::MetadataReservation,
}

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

/// Estimates conservative retained heap bytes for one Arrow field and any
/// nested child fields.
fn estimate_arrow_field_bytes(field: &arrow::datatypes::Field) -> usize {
    let meta_bytes: usize = field
        .metadata()
        .iter()
        .map(|(k, v)| k.len().saturating_add(v.len()))
        .sum();
    let nested_bytes = match field.data_type() {
        arrow::datatypes::DataType::Struct(children) => children
            .iter()
            .map(|child| estimate_arrow_field_bytes(child))
            .sum(),
        arrow::datatypes::DataType::List(child)
        | arrow::datatypes::DataType::LargeList(child)
        | arrow::datatypes::DataType::ListView(child)
        | arrow::datatypes::DataType::LargeListView(child)
        | arrow::datatypes::DataType::FixedSizeList(child, _)
        | arrow::datatypes::DataType::Map(child, _) => estimate_arrow_field_bytes(child),
        arrow::datatypes::DataType::Union(fields, _) => fields
            .iter()
            .map(|(_, child)| estimate_arrow_field_bytes(child))
            .sum(),
        _ => 0,
    };
    std::mem::size_of::<arrow::datatypes::Field>()
        .saturating_add(field.name().len())
        .saturating_add(meta_bytes)
        .saturating_add(nested_bytes)
}

/// Estimates conservative retained heap bytes for one Arrow schema.
fn estimate_arrow_schema_bytes(schema: &arrow::datatypes::Schema) -> usize {
    let fields_bytes: usize = schema
        .fields()
        .iter()
        .map(|field| estimate_arrow_field_bytes(field))
        .sum();
    let meta_bytes: usize = schema
        .metadata()
        .iter()
        .map(|(k, v)| k.len().saturating_add(v.len()))
        .sum();
    std::mem::size_of::<arrow::datatypes::Schema>()
        .saturating_add(fields_bytes)
        .saturating_add(meta_bytes)
}

/// Estimates conservative retained heap bytes for one logical expression tree,
/// including folded scalar literal buffers and column/alias strings.
fn estimate_logical_expr_bytes(expr: &datafusion::logical_expr::Expr) -> usize {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::logical_expr::Expr;

    let mut total = 0_usize;
    let _ = expr.apply(|node| {
        total = total.saturating_add(std::mem::size_of::<Expr>());
        match node {
            Expr::Literal(scalar, metadata) => {
                total = total.saturating_add(scalar.size());
                if let Some(meta) = metadata {
                    for (k, v) in meta.to_hashmap() {
                        total = total.saturating_add(k.len().saturating_add(v.len()));
                    }
                }
            }
            Expr::Column(col) => {
                total = total.saturating_add(col.name.len());
                if let Some(relation) = &col.relation {
                    total = total.saturating_add(relation.table().len());
                }
            }
            Expr::Alias(alias) => {
                total = total.saturating_add(alias.name.len());
            }
            _ => {}
        }
        Ok(TreeNodeRecursion::Continue)
    });
    total
}

/// Estimates conservative retained heap bytes for one logical plan tree,
/// walking all subqueries, node schemas, and retained expressions.
fn estimate_logical_tree_bytes(plan: &datafusion::logical_expr::LogicalPlan) -> usize {
    use datafusion::common::tree_node::TreeNodeRecursion;

    let mut total = 0_usize;
    let _ = plan.apply_with_subqueries(|node| {
        total = total
            .saturating_add(512)
            .saturating_add(estimate_arrow_schema_bytes(node.schema().as_arrow()));
        let _ = node.apply_expressions(|expr| {
            total = total.saturating_add(estimate_logical_expr_bytes(expr));
            Ok(TreeNodeRecursion::Continue)
        });
        Ok(TreeNodeRecursion::Continue)
    });
    total
}

/// Estimates conservative retained heap bytes for one physical expression tree,
/// including folded scalar literal buffers.
fn estimate_physical_expr_bytes(expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>) -> usize {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::physical_expr::expressions::Literal;

    let mut total = 0_usize;
    let _ = expr.apply(|node| {
        total = total.saturating_add(128);
        if let Some(lit) = (node.as_ref() as &dyn std::any::Any).downcast_ref::<Literal>() {
            total = total.saturating_add(lit.value().size());
        }
        Ok(TreeNodeRecursion::Continue)
    });
    total
}

/// Estimates conservative retained heap bytes for one physical plan tree,
/// walking operators, output schemas, physical expressions, and scan file
/// lists or in-memory batches.
fn estimate_physical_tree_bytes(plan: &Arc<dyn ExecutionPlan>) -> usize {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig};
    use datafusion::datasource::source::DataSourceExec;

    let mut total = 0_usize;
    let _ = plan.apply(|node| {
        total = total
            .saturating_add(1024)
            .saturating_add(estimate_arrow_schema_bytes(node.schema().as_ref()));
        let _ = node.apply_expressions(&mut |expr| {
            total = total.saturating_add(estimate_physical_expr_bytes(expr));
            Ok(TreeNodeRecursion::Continue)
        });
        if let Some(exec) = (node.as_ref() as &dyn std::any::Any).downcast_ref::<DataSourceExec>() {
            let source_any = exec.data_source().as_ref() as &dyn std::any::Any;
            if let Some(config) = source_any.downcast_ref::<FileScanConfig>() {
                total = total
                    .saturating_add(estimate_arrow_schema_bytes(config.file_schema().as_ref()));
                for file in config.file_groups.iter().flat_map(FileGroup::iter) {
                    let partition_bytes: usize = file
                        .partition_values
                        .iter()
                        .map(datafusion::scalar::ScalarValue::size)
                        .sum();
                    total = total
                        .saturating_add(std::mem::size_of::<
                            datafusion::datasource::listing::PartitionedFile,
                        >())
                        .saturating_add(file.object_meta.location.as_ref().len())
                        .saturating_add(partition_bytes);
                }
            } else if let Some(mem) = source_any.downcast_ref::<MemorySourceConfig>() {
                for batch in mem.partitions().iter().flatten() {
                    total = total.saturating_add(batch.get_array_memory_size());
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    });
    total
}

/// Estimates conservative retained heap bytes for one pre-bind logical plan
/// template entry.
fn estimate_logical_plan_bytes(
    key: &LogicalPlanCacheKey,
    plan: &datafusion::logical_expr::LogicalPlan,
) -> usize {
    std::mem::size_of::<ChargedLogicalPlan>()
        .saturating_add(key.0.len())
        .saturating_add(
            key.1
                .len()
                .saturating_mul(std::mem::size_of::<(TableUid, i32)>()),
        )
        .saturating_add(estimate_logical_tree_bytes(plan))
        .max(512)
}

/// Estimates conservative retained heap bytes for one post-optimization logical
/// plan template entry.
fn estimate_optimized_logical_plan_bytes(
    key: &OptimizedLogicalPlanCacheKey,
    plan: &datafusion::logical_expr::LogicalPlan,
) -> usize {
    let params_bytes: usize = key
        .params
        .iter()
        .map(|p| std::mem::size_of::<CacheableQueryParam>() + p.heap_bytes())
        .sum();
    std::mem::size_of::<ChargedLogicalPlan>()
        .saturating_add(key.sql.len())
        .saturating_add(params_bytes)
        .saturating_add(
            key.tables
                .len()
                .saturating_mul(std::mem::size_of::<(TableUid, i32)>()),
        )
        .saturating_add(key.verification_scope.heap_bytes())
        .saturating_add(estimate_logical_tree_bytes(plan))
        .max(512)
}

/// Estimates conservative retained heap bytes for one cached physical plan
/// template entry.
fn estimate_physical_plan_bytes(
    key: &PhysicalPlanCacheKey,
    template: &PhysicalPlanTemplate,
) -> usize {
    let plan_bytes = estimate_physical_tree_bytes(&template.plan);
    let leaves_bytes: usize = template
        .vortex_leaves
        .iter()
        .map(|_| std::mem::size_of::<CachedVortexLeaf>())
        .sum();
    let scopes_bytes: usize = template
        .listing_scopes
        .iter()
        .map(|(fqn, scope)| {
            let cols: usize = scope
                .columns
                .iter()
                .map(|col| std::mem::size_of::<String>().saturating_add(col.len()))
                .sum();
            let filters: usize = scope.filters.iter().map(estimate_logical_expr_bytes).sum();
            fqn.len().saturating_add(cols).saturating_add(filters)
        })
        .sum();
    let params_bytes: usize = key
        .params
        .iter()
        .map(|p| std::mem::size_of::<CacheableQueryParam>().saturating_add(p.heap_bytes()))
        .sum();
    std::mem::size_of::<ChargedPhysicalPlan>()
        .saturating_add(key.sql.len())
        .saturating_add(params_bytes)
        .saturating_add(key.snapshots.len().saturating_mul(std::mem::size_of::<(
            TableUid,
            i32,
            Option<i64>,
        )>()))
        .saturating_add(key.verification_scope.heap_bytes())
        .saturating_add(leaves_bytes)
        .saturating_add(scopes_bytes)
        .saturating_add(plan_bytes)
        .max(1024)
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
    /// Bounded cache of post-bind, post-optimization logical plan templates
    /// keyed by tenant, SQL, params, schema IDs, verification scope, and
    /// distributed planning mode.
    optimized_logical_cache:
        mini_moka::sync::Cache<OptimizedLogicalPlanCacheKey, Arc<ChargedLogicalPlan>>,
    /// Bounded cache of local, persisted-only, snapshot-pinned physical plans
    /// keyed by tenant, SQL, params, snapshot IDs, verification scope, and
    /// partition cap.
    physical_cache: mini_moka::sync::Cache<PhysicalPlanCacheKey, Arc<ChargedPhysicalPlan>>,
    /// Permanent retirement flag shared by every clone, like the caches.
    ///
    /// Every cache read, publication, and invalidation holds the shared guard
    /// across its check and its cache operation; [`Self::retire`] holds the
    /// exclusive guard while it drains, so no operation can queue a strong
    /// reference to a charged entry after the drain.
    retired: Arc<RwLock<bool>>,
    /// Whether the public verification sources read the published lifecycle,
    /// which only an isolated store's tables hold. Shared by every clone.
    #[cfg(feature = "test-support")]
    pub(super) published_sources: Arc<std::sync::atomic::AtomicBool>,
    /// Whether a restricted reader is shown its operators. Shared by every
    /// clone.
    #[cfg(feature = "test-support")]
    pub(super) reveals_operators: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for OraclePlanner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OraclePlanner")
            .field("config", &self.config)
            .field("parse_cache_entries", &self.parse_cache.entry_count())
            .field("logical_cache_entries", &self.logical_cache.entry_count())
            .field(
                "optimized_logical_cache_entries",
                &self.optimized_logical_cache.entry_count(),
            )
            .field("physical_cache_entries", &self.physical_cache.entry_count())
            .finish_non_exhaustive()
    }
}

impl OraclePlanner {
    /// Creates a planner with bounded synchronous validation settings.
    ///
    /// Parse, logical-template, optimized-logical, and physical-plan caches
    /// admit entries only once [`Self::with_metadata_resources`] attaches the
    /// shared Oracle memory root.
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
        let optimized_logical_cache = mini_moka::sync::Cache::builder()
            .max_capacity(OPTIMIZED_LOGICAL_PLAN_CACHE_MAX_BYTES)
            .weigher(|_, entry: &Arc<ChargedLogicalPlan>| {
                u32::try_from(entry.retained_bytes).unwrap_or(u32::MAX)
            })
            .build();
        let physical_cache = mini_moka::sync::Cache::builder()
            .max_capacity(PHYSICAL_PLAN_CACHE_MAX_BYTES)
            .weigher(|_, entry: &Arc<ChargedPhysicalPlan>| {
                u32::try_from(entry.retained_bytes).unwrap_or(u32::MAX)
            })
            .build();
        Self {
            config,
            metadata_resources: None,
            parse_cache,
            logical_cache,
            optimized_logical_cache,
            physical_cache,
            retired: Arc::new(RwLock::new(false)),
            #[cfg(feature = "test-support")]
            published_sources: Arc::default(),
            #[cfg(feature = "test-support")]
            reveals_operators: Arc::default(),
        }
    }

    /// Whether the public verification sources are answered from the private
    /// tables, which makes every managed verification table need its own
    /// grant.
    pub(super) fn publishes_sources(&self) -> bool {
        #[cfg(feature = "test-support")]
        return self
            .published_sources
            .load(std::sync::atomic::Ordering::Acquire);
        #[cfg(not(feature = "test-support"))]
        false
    }

    /// Whether the operators that read `cuts` for `context` are kept from its
    /// plans and profile.
    ///
    /// Operators below the row filter count rows, files and pruning that
    /// include what the reader may not see, and the shape of a plan can follow
    /// them too. Someone who sees every row and kind learns nothing from them.
    fn withholds_operators(
        &self,
        context: &AuthorizedQueryContext,
        cuts: &[PinnedSealedTable],
        access: Option<super::verification::ExecutionAccess>,
    ) -> bool {
        #[cfg(feature = "test-support")]
        if self
            .reveals_operators
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return false;
        }
        VerificationRowScope::for_query(context, cuts, access).hides_rows()
    }

    /// Permanently fences all four caches and releases every entry they hold.
    ///
    /// Oracle shutdown calls this before settling its ledger. Each released
    /// entry frees its metadata reservation before this returns, except one a
    /// live borrower still holds, which frees when that borrower drops. Any
    /// later publication is refused and its reservation dropped at once.
    /// Repeated calls are harmless.
    ///
    /// The exclusive guard waits for every cache operation already past its
    /// retirement check, so the drain observes each of their entries and
    /// queued references; every later operation sees the flag and touches no
    /// cache. A poisoned lock is recovered, since the flag is valid at every
    /// write.
    pub(super) fn retire(&self) {
        let mut retired = self.retired.write().unwrap_or_else(PoisonError::into_inner);
        *retired = true;
        drain_cache(&self.parse_cache);
        drain_cache(&self.logical_cache);
        drain_cache(&self.optimized_logical_cache);
        drain_cache(&self.physical_cache);
    }

    /// Returns the shared lifecycle guard while the planner is live, or `None`
    /// once retirement has begun.
    ///
    /// Callers hold the guard across their whole cache operation so
    /// [`Self::retire`] cannot drain in between. Query threads never wait
    /// here: only retirement takes the exclusive guard, so a contended lock
    /// means retirement is under way and the caller proceeds as if retired —
    /// a read misses, a publication drops its reservation, and an
    /// invalidation skips a cache being drained anyway. A poisoned lock is
    /// recovered, since the flag is valid at every write.
    fn live(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let retired = match self.retired.try_read() {
            Ok(retired) => retired,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        (!*retired).then_some(retired)
    }

    /// Inserts `value` under `key` in `cache` unless the planner is retired.
    ///
    /// A refused value drops here and releases its reservation at once.
    fn publish<K, V>(&self, cache: &mini_moka::sync::Cache<K, V>, key: K, value: V)
    where
        K: std::hash::Hash + Eq + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        if let Some(_live) = self.live() {
            cache.insert(key, value);
        }
    }

    /// Attaches the shared Oracle metadata-memory issuer so parse,
    /// logical-template, optimized-logical, and physical-plan cache entries
    /// are admitted and charged on the process memory ledger.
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
        self.live().and_then(|_live| self.logical_cache.get(key))
    }

    /// Reserves retained bytes on the shared ledger and stores a pre-bind
    /// logical plan template under `key`, skipping caching on ceiling overflow
    /// or ledger refusal.
    pub(super) fn put_logical_plan(
        &self,
        key: LogicalPlanCacheKey,
        plan: datafusion::logical_expr::LogicalPlan,
    ) {
        let Some(resources) = &self.metadata_resources else {
            return;
        };
        let retained_bytes = estimate_logical_plan_bytes(&key, &plan);
        if !u64::try_from(retained_bytes).is_ok_and(|bytes| bytes <= LOGICAL_PLAN_CACHE_MAX_BYTES) {
            return;
        }
        let Ok(reservation) = resources.try_reserve_metadata(retained_bytes) else {
            return;
        };
        self.publish(
            &self.logical_cache,
            key,
            Arc::new(ChargedLogicalPlan {
                plan,
                retained_bytes,
                _reservation: reservation,
            }),
        );
    }

    /// Returns a cached post-bind, post-optimization logical plan template for
    /// `key`, if present.
    #[must_use]
    pub(super) fn get_optimized_logical_plan(
        &self,
        key: &OptimizedLogicalPlanCacheKey,
    ) -> Option<Arc<ChargedLogicalPlan>> {
        self.live()
            .and_then(|_live| self.optimized_logical_cache.get(key))
    }

    /// Reserves retained bytes on the shared ledger and stores a stripped
    /// post-bind, post-optimization logical plan template under `key`,
    /// skipping caching on ceiling overflow or ledger refusal.
    pub(super) fn put_optimized_logical_plan(
        &self,
        key: OptimizedLogicalPlanCacheKey,
        plan: datafusion::logical_expr::LogicalPlan,
    ) {
        let Some(resources) = &self.metadata_resources else {
            return;
        };
        let retained_bytes = estimate_optimized_logical_plan_bytes(&key, &plan);
        if !u64::try_from(retained_bytes)
            .is_ok_and(|bytes| bytes <= OPTIMIZED_LOGICAL_PLAN_CACHE_MAX_BYTES)
        {
            return;
        }
        let Ok(reservation) = resources.try_reserve_metadata(retained_bytes) else {
            return;
        };
        self.publish(
            &self.optimized_logical_cache,
            key,
            Arc::new(ChargedLogicalPlan {
                plan,
                retained_bytes,
                _reservation: reservation,
            }),
        );
    }

    /// Returns a cached snapshot-pinned physical plan template for `key`, if
    /// present.
    #[cfg(test)]
    #[must_use]
    pub(super) fn get_physical_plan(
        &self,
        key: &PhysicalPlanCacheKey,
    ) -> Option<Arc<ChargedPhysicalPlan>> {
        self.live().and_then(|_live| self.physical_cache.get(key))
    }

    /// Returns a cached snapshot-pinned physical plan template for a borrowed
    /// `key`, avoiding cloning `sql` on cache hits.
    #[must_use]
    pub(super) fn get_physical_plan_ref(
        &self,
        key: &PhysicalPlanCacheKeyRef<'_>,
    ) -> Option<Arc<ChargedPhysicalPlan>> {
        self.live().and_then(|_live| {
            self.physical_cache
                .get(key as &dyn PhysicalPlanCacheKeyLookup)
        })
    }

    /// Reserves retained bytes on the shared ledger and stores a
    /// snapshot-pinned physical plan template under `key`, skipping caching on
    /// ceiling overflow or ledger refusal.
    pub(super) fn put_physical_plan(
        &self,
        key: PhysicalPlanCacheKey,
        template: PhysicalPlanTemplate,
    ) {
        let Some(resources) = &self.metadata_resources else {
            return;
        };
        let retained_bytes = estimate_physical_plan_bytes(&key, &template);
        if !u64::try_from(retained_bytes).is_ok_and(|bytes| bytes <= PHYSICAL_PLAN_CACHE_MAX_BYTES)
        {
            return;
        }
        let Ok(reservation) = resources.try_reserve_metadata(retained_bytes) else {
            return;
        };
        self.publish(
            &self.physical_cache,
            key,
            Arc::new(ChargedPhysicalPlan {
                template,
                retained_bytes,
                _reservation: reservation,
            }),
        );
    }

    /// Evicts `key` from the physical plan cache using a borrowed lookup key
    /// when live routes or restore failure invalidate a persisted-only
    /// template.
    pub(super) fn invalidate_physical_plan_ref(&self, key: &PhysicalPlanCacheKeyRef<'_>) {
        if let Some(_live) = self.live() {
            self.physical_cache
                .invalidate(key as &dyn PhysicalPlanCacheKeyLookup);
        }
    }

    /// Evicts `key` from the physical plan cache and flushes pending eviction
    /// tasks for tests.
    #[cfg(test)]
    pub(super) fn invalidate_physical_plan_for_test(&self, key: &PhysicalPlanCacheKey) {
        use mini_moka::sync::ConcurrentCacheExt as _;

        if let Some(_live) = self.live() {
            self.physical_cache.invalidate(key);
            self.physical_cache.sync();
        }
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
        if let Some(cached) = self
            .live()
            .and_then(|_live| self.parse_cache.get(&request.sql))
        {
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
        let within_ceiling =
            u64::try_from(retained_bytes).is_ok_and(|bytes| bytes <= PARSE_CACHE_MAX_BYTES);
        let reservation = if within_ceiling {
            self.metadata_resources
                .as_ref()
                .and_then(|resources| resources.try_reserve_metadata(retained_bytes).ok())
                .map(Arc::new)
        } else {
            None
        };
        let should_cache = reservation.is_some();
        let parsed = ParsedQuery {
            statement: Arc::new(statement),
            tables: Arc::new(tables),
            retained_bytes,
            _reservation: reservation,
        };
        if should_cache {
            self.publish(&self.parse_cache, request.sql.clone(), parsed.clone());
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
    /// always reads Postgres. `access` is what the caller may read of the
    /// published executions.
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
        access: Option<super::verification::ExecutionAccess>,
    ) -> Result<Vec<PinnedSealedTable>, BifrostError> {
        let tenant = context.data_tenant_id;
        let bindings = tables
            .iter()
            .map(|table| {
                TenantTableBinding::resolve((tenant, table.clone())).map_err(|error| {
                    BifrostCatalogError::InvalidBinding(error.to_string()).into_public()
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut reread = false;
        loop {
            let read = profile.cut_read.timer();
            let cut = if reread {
                catalog
                    .read_cut(tenant, tables)
                    .await
                    .map(|cuts| cuts.into_iter().map(Arc::new).collect())
            } else {
                catalog
                    .read_cut_cached_for_bindings(tenant, tables, &bindings, not_before)
                    .await
            };
            let cut = cut.map_err(BifrostCatalogError::into_public)?;
            read.done();
            let identities = cut
                .iter()
                .zip(&bindings)
                .map(|(table_cut, binding)| {
                    (
                        binding.clone(),
                        TableUid::from_bytes(table_cut.identity.table_uid),
                    )
                })
                .collect::<Vec<_>>();
            // Authorized on the resolved identities, before any metadata,
            // manifest, or data object is opened: the first point at which
            // every table has its registered UID.
            super::authorize_resolved_tables(context, &identities, access)?;
            profile.record_sources(context, &identities, access);
            let materialize = profile.cut_materialize.timer();
            let materialized = futures_util::future::try_join_all(
                cut.into_iter()
                    .zip(bindings.iter().cloned())
                    .map(|(table_cut, binding)| {
                        catalog.materialize_cut_for_binding(binding, table_cut)
                    }),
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
    /// `statement` every physical build plans from and what the caller may
    /// read of the published executions, as `access`.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryTimeout`] when the deadline passes first,
    /// and authorization, catalog, or byte-accounting failures otherwise.
    pub(super) async fn pin_cut(
        &self,
        context: &AuthorizedQueryContext,
        (statement, tables): (Arc<DfStatement>, &[TableRef]),
        access: Option<super::verification::ExecutionAccess>,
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
                access,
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
        let authorization =
            super::boundary::AuthorizationBoundary::for_query(context, &cuts, access)?;
        let permission_digest = authorization.digest()?;
        let restricted = self.withholds_operators(context, &cuts, access);
        profile.withhold_operators(restricted);
        Ok(PlannedSqlCut {
            statement,
            cuts,
            access,
            local_ratio,
            profile,
            authorization: Arc::new(authorization),
            permission_digest,
            restricted,
        })
    }
}

/// Removes every entry from `cache` and applies the removals before returning,
/// so each value no borrower holds drops and releases its reservation.
///
/// Keys are collected first because invalidating while iterating would
/// contend with the iterator's shard guard. `sync` also applies insert
/// operations still queued, whose entry handles would otherwise stay alive.
fn drain_cache<K, V>(cache: &mini_moka::sync::Cache<K, V>)
where
    K: std::hash::Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    use mini_moka::sync::ConcurrentCacheExt as _;

    let keys: Vec<K> = cache.iter().map(|entry| entry.key().clone()).collect();
    for key in &keys {
        cache.invalidate(key);
    }
    cache.sync();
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
pub(in crate::oracle) mod tests {
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;
    use datafusion::execution::context::SessionContext;
    use std::sync::Arc;

    use super::{ServicePopulationScope, local_ratio, register_session_table};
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
            profile: false,
            row_limit: None,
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

    /// Exercises admission refusal on `planner` once the shared metadata ledger
    /// is exhausted, verifying parse still succeeds uncached and neither cache
    /// retains refused entries.
    ///
    /// # Panics
    ///
    /// Panics if ledger reservation fails or a refused entry enters either
    /// cache.
    async fn assert_ledger_refusal_keeps_caches_uncached(
        oracle: &crate::resources::OracleResources,
        planner: &super::OraclePlanner,
        workloads: &wyrd_runtime::resources::WorkloadManager,
        tenant: DataTenantId,
        sql: &str,
        plan: datafusion::logical_expr::LogicalPlan,
    ) {
        use std::time::{Duration, Instant};

        let snapshot = oracle.snapshot().expect("snapshot");
        let cap = snapshot.plan.managed_memory_bytes;
        let idle = snapshot.oracle_memory_used_bytes;
        let sql_key = sql.to_owned();
        let key: super::LogicalPlanCacheKey = (sql_key.clone(), vec![], None);
        let fill = oracle
            .metadata()
            .try_reserve_metadata(cap.saturating_sub(idle))
            .expect("exhaust ledger room");
        let (_, uncached_parsed) = planner
            .parse_query(
                workloads,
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
        assert_eq!(
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes,
            idle
        );
    }

    /// Parse and logical-template caches charge retained bytes on the shared
    /// Oracle ledger, continue uncached on admission refusal, and retain
    /// charges across cache eviction until the final borrower drops.
    ///
    /// # Panics
    ///
    /// Panics when an entry is uncharged, a refusal fails the caller, or a
    /// charge is released while borrowed.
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
        let key: super::LogicalPlanCacheKey = (sql.to_owned(), vec![], None);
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
        assert_ledger_refusal_keeps_caches_uncached(
            &oracle, &planner, &workloads, tenant, sql, plan,
        )
        .await;
    }

    /// Builds a minimal pinned cut fixture for `namespace`/`name` under
    /// `tenant` for verification-scope cache tests.
    ///
    /// # Panics
    ///
    /// Panics if the tenant table binding cannot be resolved.
    pub(in crate::oracle) fn make_scope_test_cut(
        tenant: DataTenantId,
        namespace: crate::namespaces::BifrostNamespace,
        name: &str,
    ) -> super::PinnedSealedTable {
        let binding =
            super::TenantTableBinding::resolve((tenant, super::TableRef::new(namespace, name)))
                .expect("tenant table binding");
        super::PinnedSealedTable {
            binding,
            table_uid: super::TableUid::from_bytes([11; 16]),
            iceberg_table: super::super::exec::tests::projection_fixture_table(),
            snapshot_id: Some(1),
            snapshot_digest: "d1".to_owned(),
            iceberg_file_paths: Arc::new(std::collections::BTreeSet::new()),
            iceberg_files: Arc::new(Vec::new()),
            cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
            hot_files: Vec::new(),
            hot_manifest_digest: "h1".to_owned(),
            estimated_bytes: 0,
            publication_revisions: std::collections::HashMap::new(),
        }
    }

    /// Asserts that `scope_wide` hits while `narrower_scopes` miss in both the
    /// optimized logical and physical plan caches for `tenant` and `table_uid`.
    ///
    /// # Panics
    ///
    /// Panics if any narrower scope hits a tenant-wide cached plan.
    fn assert_verification_scope_cache_isolation(
        tenant: DataTenantId,
        table_uid: super::TableUid,
        scope_wide: super::VerificationRowScope,
        narrower_scopes: &[super::VerificationRowScope],
    ) {
        use super::{
            ExecutionPlan, OptimizedLogicalPlanCacheKey, OracleConfig, OraclePlanner,
            PhysicalPlanCacheKey, PhysicalPlanTemplate,
        };

        let oracle = crate::resources::OracleResources::for_test();
        let planner =
            OraclePlanner::new(OracleConfig::default()).with_metadata_resources(oracle.metadata());
        let sql = "SELECT * FROM bifrost.verification.results".to_owned();
        let opt_key = |verification_scope| OptimizedLogicalPlanCacheKey {
            tenant_id: tenant,
            sql: sql.clone(),
            params: Vec::new(),
            tables: vec![(table_uid, 0)],
            verification_scope,
            service_population: super::ServicePopulationScope::None,
            row_limit: None,
            is_distributed: false,
        };
        let empty_logical = datafusion::logical_expr::LogicalPlan::EmptyRelation(
            datafusion::logical_expr::EmptyRelation {
                produce_one_row: false,
                schema: Arc::new(datafusion::common::DFSchema::empty()),
            },
        );
        planner.put_optimized_logical_plan(opt_key(scope_wide.clone()), empty_logical);
        assert!(
            planner
                .get_optimized_logical_plan(&opt_key(scope_wide.clone()))
                .is_some()
        );
        for narrower in narrower_scopes {
            assert!(
                planner
                    .get_optimized_logical_plan(&opt_key(narrower.clone()))
                    .is_none(),
                "narrower verification principal must never hit tenant-wide optimized logical cache"
            );
        }

        let phys_key = |verification_scope| PhysicalPlanCacheKey {
            tenant_id: tenant,
            sql: sql.clone(),
            params: Vec::new(),
            snapshots: vec![(table_uid, 0, Some(1))],
            verification_scope,
            service_population: super::ServicePopulationScope::None,
            row_limit: None,
            partition_cap: 4,
        };
        let empty_phys: Arc<dyn ExecutionPlan> =
            Arc::new(datafusion::physical_plan::empty::EmptyExec::new(Arc::new(
                arrow::datatypes::Schema::empty(),
            )));
        planner.put_physical_plan(
            phys_key(scope_wide.clone()),
            PhysicalPlanTemplate {
                plan: empty_phys,
                vortex_leaves: Vec::new(),
                listing_scopes: Vec::new(),
                target_partitions: 1,
                sized_row_groups: 0,
                touches_gateway_payload: false,
            },
        );
        assert!(planner.get_physical_plan(&phys_key(scope_wide)).is_some());
        for narrower in narrower_scopes {
            assert!(
                planner
                    .get_physical_plan(&phys_key(narrower.clone()))
                    .is_none(),
                "narrower verification principal must never hit tenant-wide physical cache"
            );
        }
    }

    /// Identical SQL queries on `bifrost.verification.*` across tenant-wide,
    /// family-scoped, exact-version-scoped, and revoked principals within the
    /// same tenant produce distinct [`VerificationRowScope`] keys and never
    /// collide in either the optimized logical or physical plan cache.
    ///
    /// # Panics
    ///
    /// Panics if verification scopes collapse to `NotApplicable` or collide
    /// across principals within the same tenant.
    #[tokio::test]
    async fn verification_row_scope_distinguishes_tenant_wide_family_version_and_revoked() {
        use super::VerificationRowScope;
        use crate::namespaces::BifrostNamespace;
        use wyrd_runtime::{CardPermissionScope, Permission, PermissionScope};
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::{CardName, CardUid};

        let tenant = DataTenantId::new_v7();
        let make_ctx = |permissions: &[Permission]| {
            let mut ctx = super::super::tests::payload_context(permissions);
            ctx.principal.tenant_id = tenant;
            ctx.data_tenant_id = tenant;
            ctx
        };

        let verification_cut =
            make_scope_test_cut(tenant, BifrostNamespace::Verification, "results");
        let traces_cut = make_scope_test_cut(tenant, BifrostNamespace::Traces, "spans");

        let tenant_wide_ctx = make_ctx(&[Permission::executions_read_any()]);
        let family_ctx = make_ctx(
            &[Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::family(
                    CardKind::Agent,
                    CardName::new("alpha").expect("card name"),
                ),
            ))],
        );
        let version_ctx = make_ctx(
            &[Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::version(
                    CardKind::Agent,
                    CardName::new("alpha").expect("card name"),
                    CardUid::from_uuid(uuid::Uuid::now_v7()).expect("card uid"),
                ),
            ))],
        );
        let revoked_ctx = make_ctx(&[Permission::bifrost_query_read()]);

        // Non-verification tables stay NotApplicable.
        assert_eq!(
            VerificationRowScope::for_query(
                &tenant_wide_ctx,
                std::slice::from_ref(&traces_cut),
                None
            ),
            VerificationRowScope::NotApplicable
        );

        let scope_wide = VerificationRowScope::for_query(
            &tenant_wide_ctx,
            std::slice::from_ref(&verification_cut),
            None,
        );
        let scope_family = VerificationRowScope::for_query(
            &family_ctx,
            std::slice::from_ref(&verification_cut),
            None,
        );
        let scope_version = VerificationRowScope::for_query(
            &version_ctx,
            std::slice::from_ref(&verification_cut),
            None,
        );
        let scope_revoked = VerificationRowScope::for_query(
            &revoked_ctx,
            std::slice::from_ref(&verification_cut),
            None,
        );

        assert_eq!(scope_wide, VerificationRowScope::TenantWide);
        assert!(
            matches!(scope_family, VerificationRowScope::Scoped(ref entries) if entries.len() == 1)
        );
        assert!(
            matches!(scope_version, VerificationRowScope::Scoped(ref entries) if entries.len() == 1)
        );
        assert_eq!(scope_revoked, VerificationRowScope::Scoped(Vec::new()));

        let all_scopes = [&scope_wide, &scope_family, &scope_version, &scope_revoked];
        for (i, left) in all_scopes.iter().enumerate() {
            assert_ne!(*left, &VerificationRowScope::NotApplicable);
            for (j, right) in all_scopes.iter().enumerate() {
                if i != j {
                    assert_ne!(left, right, "distinct principals must have distinct scopes");
                }
            }
        }

        assert_verification_scope_cache_isolation(
            tenant,
            verification_cut.table_uid,
            scope_wide,
            &[scope_family, scope_version, scope_revoked],
        );
    }

    /// Verifies that an oversized physical plan containing `big_scalar` is
    /// weighed above `oversized_len` and rejected by the physical plan cache
    /// without changing the shared memory ledger.
    ///
    /// # Panics
    ///
    /// Panics if the physical plan estimator undercounts or admits the plan.
    fn assert_oversized_physical_plan_rejected(
        oracle: &crate::resources::OracleResources,
        planner: &super::OraclePlanner,
        big_scalar: datafusion::scalar::ScalarValue,
        oversized_len: usize,
        idle: usize,
    ) {
        use super::{
            ExecutionPlan, PhysicalPlanCacheKey, PhysicalPlanTemplate, VerificationRowScope,
            estimate_physical_plan_bytes,
        };
        use datafusion::physical_expr::expressions::Literal as PhysLiteral;
        use datafusion::physical_plan::empty::EmptyExec;
        use datafusion::physical_plan::projection::ProjectionExec;

        let empty: Arc<dyn ExecutionPlan> =
            Arc::new(EmptyExec::new(Arc::new(arrow::datatypes::Schema::empty())));
        let phys_lit: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
            Arc::new(PhysLiteral::new(big_scalar));
        let proj: Arc<dyn ExecutionPlan> = Arc::new(
            ProjectionExec::try_new(vec![(phys_lit, "huge".to_owned())], empty).expect("proj"),
        );
        let phys_template = PhysicalPlanTemplate {
            plan: proj,
            vortex_leaves: Vec::new(),
            listing_scopes: Vec::new(),
            target_partitions: 1,
            sized_row_groups: 0,
            touches_gateway_payload: false,
        };
        let phys_key = PhysicalPlanCacheKey {
            tenant_id: DataTenantId::new_v7(),
            sql: "SELECT repeat('x', 34603008)".to_owned(),
            params: Vec::new(),
            snapshots: Vec::new(),
            verification_scope: VerificationRowScope::NotApplicable,
            service_population: ServicePopulationScope::None,
            row_limit: None,
            partition_cap: 4,
        };
        let phys_bytes = estimate_physical_plan_bytes(&phys_key, &phys_template);
        assert!(
            phys_bytes >= oversized_len,
            "physical estimator must account for folded literal bytes, got {phys_bytes}"
        );
        planner.put_physical_plan(phys_key.clone(), phys_template);
        assert!(
            planner.get_physical_plan(&phys_key).is_none(),
            "oversized physical plan must be rejected before admission"
        );
        assert_eq!(
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes,
            idle,
            "rejected physical plan must not charge ledger"
        );
    }

    /// Plans retaining oversized folded literals (exceeding the 32 MiB cache
    /// ceiling) are weighed accurately and rejected before admission in all
    /// plan caches without charging the shared memory ledger.
    ///
    /// # Panics
    ///
    /// Panics if an oversized literal is undercounted or admitted to any plan
    /// cache.
    #[test]
    fn oversized_folded_literal_is_weighed_and_rejected_from_plan_caches() {
        use super::{
            LogicalPlanCacheKey, OptimizedLogicalPlanCacheKey, OracleConfig, OraclePlanner,
            VerificationRowScope, estimate_logical_tree_bytes,
        };
        use datafusion::logical_expr::{LogicalPlanBuilder, lit};
        use datafusion::scalar::ScalarValue;

        let oracle = crate::resources::OracleResources::for_test();
        let idle = oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes;
        let planner =
            OraclePlanner::new(OracleConfig::default()).with_metadata_resources(oracle.metadata());

        let oversized_len = (33 * 1024 * 1024) as usize;
        let big_scalar = ScalarValue::Utf8(Some("x".repeat(oversized_len)));

        // 1. Logical plan with oversized folded literal.
        let logical = LogicalPlanBuilder::empty(true)
            .project(vec![lit(big_scalar.clone()).alias("huge")])
            .expect("project")
            .build()
            .expect("build logical");
        let logical_bytes = estimate_logical_tree_bytes(&logical);
        assert!(
            logical_bytes >= oversized_len,
            "logical estimator must account for folded literal bytes, got {logical_bytes}"
        );

        let logical_key: LogicalPlanCacheKey =
            ("SELECT repeat('x', 34603008)".to_owned(), vec![], None);
        planner.put_logical_plan(logical_key.clone(), logical.clone());
        assert!(
            planner.get_logical_plan(&logical_key).is_none(),
            "oversized logical plan must be rejected before admission"
        );

        let opt_key = OptimizedLogicalPlanCacheKey {
            tenant_id: DataTenantId::new_v7(),
            sql: "SELECT repeat('x', 34603008)".to_owned(),
            params: Vec::new(),
            tables: Vec::new(),
            verification_scope: VerificationRowScope::NotApplicable,
            service_population: ServicePopulationScope::None,
            row_limit: None,
            is_distributed: false,
        };
        planner.put_optimized_logical_plan(opt_key.clone(), logical);
        assert!(
            planner.get_optimized_logical_plan(&opt_key).is_none(),
            "oversized optimized logical plan must be rejected before admission"
        );
        assert_eq!(
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes,
            idle,
            "rejected logical plans must not charge ledger"
        );

        // 2. Physical plan with oversized folded literal.
        assert_oversized_physical_plan_rejected(&oracle, &planner, big_scalar, oversized_len, idle);
    }

    /// Exact bytes `oracle`'s ledger charges to Oracle; a fresh test
    /// composition starts at zero.
    ///
    /// # Panics
    ///
    /// Panics when the ledger snapshot is poisoned.
    fn oracle_used(oracle: &crate::resources::OracleResources) -> usize {
        oracle
            .snapshot()
            .expect("ledger snapshot")
            .oracle_memory_used_bytes
    }

    /// A planner charging a fresh Oracle ledger, with that ledger.
    ///
    /// # Panics
    ///
    /// Panics when the fresh ledger does not start at zero bytes.
    fn charged_planner() -> (crate::resources::OracleResources, super::OraclePlanner) {
        let oracle = crate::resources::OracleResources::for_test();
        assert_eq!(oracle_used(&oracle), 0, "a fresh ledger is idle");
        let planner = super::OraclePlanner::new(super::OracleConfig::default())
            .with_metadata_resources(oracle.metadata());
        (oracle, planner)
    }

    /// An empty logical plan, cheap enough to cache many times.
    ///
    /// # Panics
    ///
    /// Panics when DataFusion refuses to build an empty plan.
    fn empty_plan() -> datafusion::logical_expr::LogicalPlan {
        datafusion::logical_expr::LogicalPlanBuilder::empty(false)
            .build()
            .expect("empty plan")
    }

    /// Fixed cache keys for one SQL text across the logical, optimized
    /// logical, and physical plan caches.
    ///
    /// # Panics
    ///
    /// Panics when the fixed test tenant identity is rejected.
    fn plan_keys(
        sql: &str,
    ) -> (
        super::LogicalPlanCacheKey,
        super::OptimizedLogicalPlanCacheKey,
        super::PhysicalPlanCacheKey,
    ) {
        let tenant = DataTenantId::new(uuid::Uuid::from_u128(
            0x0000_0000_0000_7000_8000_0000_0000_0001,
        ))
        .expect("test tenant identity");
        let optimized = super::OptimizedLogicalPlanCacheKey {
            tenant_id: tenant,
            sql: sql.to_owned(),
            params: Vec::new(),
            tables: Vec::new(),
            verification_scope: super::VerificationRowScope::NotApplicable,
            service_population: super::ServicePopulationScope::None,
            row_limit: None,
            is_distributed: false,
        };
        let physical = super::PhysicalPlanCacheKey {
            tenant_id: tenant,
            sql: sql.to_owned(),
            params: Vec::new(),
            snapshots: Vec::new(),
            verification_scope: super::VerificationRowScope::NotApplicable,
            service_population: super::ServicePopulationScope::None,
            row_limit: None,
            partition_cap: 1,
        };
        ((sql.to_owned(), Vec::new(), None), optimized, physical)
    }

    /// Publishes one entry for `sql` into each of `planner`'s four caches and
    /// returns the parse borrower the caller now holds.
    ///
    /// # Panics
    ///
    /// Panics when `sql` does not parse or the empty plan cannot be built.
    async fn fill_every_cache(planner: &super::OraclePlanner, sql: &str) -> super::ParsedQuery {
        use datafusion::physical_plan::empty::EmptyExec;
        use std::time::{Duration, Instant};

        let workloads = wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::MIN,
            1 << 30,
            1 << 30,
        )
        .workloads()
        .clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (_, parsed) = planner
            .parse_query(&workloads, DataTenantId::new_v7(), request(sql), deadline)
            .await
            .expect("query parses");
        let (logical, optimized, physical) = plan_keys(sql);
        planner.put_logical_plan(logical, empty_plan());
        planner.put_optimized_logical_plan(optimized, empty_plan());
        planner.put_physical_plan(
            physical,
            super::PhysicalPlanTemplate {
                plan: Arc::new(EmptyExec::new(Arc::new(Schema::empty()))),
                vortex_leaves: Vec::new(),
                listing_scopes: Vec::new(),
                target_partitions: 1,
                sized_row_groups: 0,
                touches_gateway_payload: false,
            },
        );
        parsed
    }

    /// Reports, per cache, whether `planner` holds an entry for `sql`.
    ///
    /// # Panics
    ///
    /// Panics when [`plan_keys`] does.
    fn cached(planner: &super::OraclePlanner, sql: &str) -> [bool; 4] {
        let (logical, optimized, physical) = plan_keys(sql);
        [
            planner.parse_cache.get(&sql.to_owned()).is_some(),
            planner.get_logical_plan(&logical).is_some(),
            planner.get_optimized_logical_plan(&optimized).is_some(),
            planner.get_physical_plan(&physical).is_some(),
        ]
    }

    /// Retirement releases every byte all four populated caches charged, and
    /// retiring again changes nothing.
    ///
    /// # Panics
    ///
    /// Panics when a cache keeps an entry or the ledger keeps a byte after
    /// either retirement.
    #[tokio::test]
    async fn retire_releases_every_cache_and_is_idempotent() {
        let (oracle, planner) = charged_planner();
        let sql = "SELECT * FROM bifrost.traces.spans";

        drop(fill_every_cache(&planner, sql).await);
        assert_eq!(
            cached(&planner, sql),
            [true; 4],
            "every cache holds an entry"
        );
        assert!(oracle_used(&oracle) > 0, "cached entries charge the ledger");

        for _ in 0..2 {
            planner.retire();
            assert_eq!(
                cached(&planner, sql),
                [false; 4],
                "retirement empties every cache"
            );
            assert_eq!(
                oracle_used(&oracle),
                0,
                "retirement releases every cached byte"
            );
        }
    }

    /// An operation already past its lifecycle check when retirement begins
    /// holds retirement off until it completes, and its insert and the strong
    /// reference its read queued are then drained with everything else.
    ///
    /// # Panics
    ///
    /// Panics when retirement completes while the operation is in flight or
    /// any of the operation's bytes outlive retirement.
    #[test]
    fn retire_waits_for_and_drains_an_in_flight_cache_operation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (oracle, planner) = charged_planner();
        let (key, _, _) = plan_keys("SELECT 1");
        let reservation = oracle
            .metadata()
            .try_reserve_metadata(1024)
            .expect("ledger room");
        let entry = Arc::new(super::ChargedLogicalPlan {
            plan: empty_plan(),
            retained_bytes: 1024,
            _reservation: reservation,
        });
        let retired = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let in_flight = planner.live().expect("a new planner is live");
            let (started, retiring) = std::sync::mpsc::channel();
            let (planner, retired) = (&planner, &retired);
            scope.spawn(move || {
                started.send(()).expect("test thread listens");
                planner.retire();
                retired.store(true, Ordering::SeqCst);
            });
            retiring.recv().expect("retirement started");
            planner.logical_cache.insert(key.clone(), entry);
            assert!(
                planner.logical_cache.get(&key).is_some(),
                "read queues a reference"
            );
            assert!(
                !retired.load(Ordering::SeqCst),
                "retirement waits for the operation"
            );
            assert_eq!(oracle_used(&oracle), 1024, "the in-flight entry is charged");
            drop(in_flight);
        });
        assert!(retired.load(Ordering::SeqCst), "retirement completed");
        assert!(
            planner.get_logical_plan(&key).is_none(),
            "a retired planner reads nothing"
        );
        assert_eq!(oracle_used(&oracle), 0, "the in-flight entry was drained");
    }

    /// Publications and reads racing retirement, and publications after it,
    /// never keep a charge.
    ///
    /// # Panics
    ///
    /// Panics when any racing or refused publication retains a byte or a
    /// retired planner caches an entry.
    #[tokio::test]
    async fn publications_after_or_racing_retire_never_retain_bytes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (oracle, planner) = charged_planner();
        let plan = empty_plan();
        let published = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for writer in 0..4 {
                let (planner, plan, published) = (&planner, &plan, &published);
                scope.spawn(move || {
                    for query in 0..500 {
                        let key = (format!("SELECT {writer}, {query}"), Vec::new(), None);
                        planner.put_logical_plan(key.clone(), plan.clone());
                        drop(planner.get_logical_plan(&key));
                        published.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            // Retire mid-stream so earlier entries are cached and later ones race.
            while published.load(Ordering::Relaxed) < 1_000 {
                std::thread::yield_now();
            }
            planner.retire();
        });
        assert_eq!(
            oracle_used(&oracle),
            0,
            "racing publications retain nothing"
        );

        let sql = "SELECT * FROM bifrost.traces.spans";
        let parsed = fill_every_cache(&planner, sql).await;
        assert_eq!(
            cached(&planner, sql),
            [false; 4],
            "a retired planner caches nothing"
        );
        drop(parsed);
        assert_eq!(
            oracle_used(&oracle),
            0,
            "refused publications retain nothing"
        );
    }

    /// A borrower keeps its entry's charge across retirement, and the charge
    /// is released when the final borrower drops.
    ///
    /// # Panics
    ///
    /// Panics when a borrowed charge is released early or any byte outlives
    /// the final borrower.
    #[tokio::test]
    async fn retire_keeps_borrowed_charges_until_the_final_borrower_drops() {
        let (oracle, planner) = charged_planner();
        let sql = "SELECT * FROM bifrost.traces.spans";
        let (logical, _, physical) = plan_keys(sql);

        let parsed = fill_every_cache(&planner, sql).await;
        let logical = planner.get_logical_plan(&logical).expect("logical cached");
        let physical = planner
            .get_physical_plan(&physical)
            .expect("physical cached");
        let full = oracle_used(&oracle);

        planner.retire();
        let held = oracle_used(&oracle);
        assert!(
            0 < held && held < full,
            "borrowed entries stay charged while the unborrowed one is released"
        );
        drop((parsed, logical));
        let last = oracle_used(&oracle);
        assert!(
            0 < last && last < held,
            "earlier borrowers release only their share"
        );
        drop(physical);
        assert_eq!(
            oracle_used(&oracle),
            0,
            "the final borrower releases the rest"
        );
    }
}
