//! The session template Oracle's planning and execution sessions start from.
//!
//! `DataFusion`'s default features, including its Variant functions and the
//! `->`/`->>` planner, are built once per process; each query clones the
//! result instead of rebuilding every registry. The template carries
//! [`super::live::LiveUnionBoundary`], so every session that plans a query,
//! interactive or analytical, lets a sorted limit above a live union stop
//! early. It also carries [`YieldingJoins`], so a join that produces rows
//! from memory still yields to the read deadline and to cancellation.
//!
//! The analytical leader's distributed session is the one exception: it is
//! built from `DataFusion`'s default features directly, with the attempt's own
//! runtime and the distributed planner.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use datafusion::catalog::{CatalogProvider, CatalogProviderList, SchemaProvider, TableProvider};
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::config::ConfigOptions;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::context::SessionConfig;
use datafusion::execution::object_store::ObjectStoreRegistry;
use datafusion::execution::{SessionState, SessionStateBuilder, TaskContext};
use datafusion::logical_expr::Expr;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::coop::CooperativeExec;
use datafusion::physical_plan::joins::{
    CrossJoinExec, HashJoinExec, NestedLoopJoinExec, SortMergeJoinExec, SymmetricHashJoinExec,
};
use datafusion_proto::bytes::Serializeable as _;

/// Process-wide empty immutable catalog list used when a session needs no
/// registered tables (avoiding per-query `DashMap` allocations).
static EMPTY_CATALOGS: LazyLock<Arc<dyn CatalogProviderList>> = LazyLock::new(|| {
    Arc::new(QueryCatalogList {
        catalogs: Vec::new(),
    })
});

/// Minimal immutable per-query schema backed by a linear `Vec`.
///
/// An Oracle query touches 1–3 tables, so a small `Vec` avoids allocating a
/// sharded `DashMap` per schema on every query while keeping lookup O(1) in
/// practice.
#[derive(Debug)]
pub(crate) struct QuerySchema {
    /// Registered `(table_name, provider)` entries for this schema.
    tables: Vec<(String, Arc<dyn TableProvider>)>,
}

#[async_trait]
impl SchemaProvider for QuerySchema {
    fn table_names(&self) -> Vec<String> {
        self.tables.iter().map(|(name, _)| name.clone()).collect()
    }

    async fn table(&self, name: &str) -> DataFusionResult<Option<Arc<dyn TableProvider>>> {
        Ok(self
            .tables
            .iter()
            .find(|(table_name, _)| table_name == name)
            .map(|(_, provider)| Arc::clone(provider)))
    }

    fn table_exist(&self, name: &str) -> bool {
        self.tables.iter().any(|(table_name, _)| table_name == name)
    }
}

/// Minimal immutable per-query catalog backed by a linear `Vec`.
#[derive(Debug)]
pub(crate) struct QueryCatalog {
    /// Registered `(schema_name, schema)` entries for this catalog.
    schemas: Vec<(String, Arc<QuerySchema>)>,
}

impl CatalogProvider for QueryCatalog {
    fn schema_names(&self) -> Vec<String> {
        self.schemas.iter().map(|(name, _)| name.clone()).collect()
    }

    fn schema(&self, name: &str) -> Option<Arc<dyn SchemaProvider>> {
        self.schemas
            .iter()
            .find(|(schema_name, _)| schema_name == name)
            .map(|(_, schema)| Arc::clone(schema) as Arc<dyn SchemaProvider>)
    }
}

/// Minimal immutable per-query catalog list backed by a linear `Vec`.
#[derive(Debug)]
pub(crate) struct QueryCatalogList {
    /// Registered `(catalog_name, catalog)` entries for one query.
    catalogs: Vec<(String, Arc<QueryCatalog>)>,
}

impl QueryCatalogList {
    /// Builds one immutable catalog list containing every table under its
    /// canonical `bifrost.<schema>.<table>` path plus its quoted bare alias
    /// (`"bifrost.<schema>.<table>"`) in `default_catalog.default_schema`.
    #[must_use]
    pub(crate) fn from_tables(
        default_catalog: &str,
        default_schema: &str,
        tables: Vec<(String, String, String, Arc<dyn TableProvider>)>,
    ) -> Self {
        type TableEntries = Vec<(String, Arc<dyn TableProvider>)>;
        let mut bifrost_schemas: Vec<(String, TableEntries)> = Vec::with_capacity(tables.len());
        let mut default_aliases: TableEntries = Vec::with_capacity(tables.len());

        for (schema_name, table_name, fqn, provider) in tables {
            default_aliases.push((fqn, Arc::clone(&provider)));
            if let Some((_, entries)) = bifrost_schemas
                .iter_mut()
                .find(|(existing, _)| *existing == schema_name)
            {
                entries.push((table_name, provider));
            } else {
                bifrost_schemas.push((schema_name, vec![(table_name, provider)]));
            }
        }

        let catalogs = vec![
            (
                default_catalog.to_owned(),
                Arc::new(QueryCatalog {
                    schemas: vec![(
                        default_schema.to_owned(),
                        Arc::new(QuerySchema {
                            tables: default_aliases,
                        }),
                    )],
                }),
            ),
            (
                "bifrost".to_owned(),
                Arc::new(QueryCatalog {
                    schemas: bifrost_schemas
                        .into_iter()
                        .map(|(name, entries)| (name, Arc::new(QuerySchema { tables: entries })))
                        .collect(),
                }),
            ),
        ];
        Self { catalogs }
    }
}

impl CatalogProviderList for QueryCatalogList {
    fn register_catalog(
        &self,
        _name: String,
        _catalog: Arc<dyn CatalogProvider>,
    ) -> Option<Arc<dyn CatalogProvider>> {
        None
    }

    fn catalog_names(&self) -> Vec<String> {
        self.catalogs.iter().map(|(name, _)| name.clone()).collect()
    }

    fn catalog(&self, name: &str) -> Option<Arc<dyn CatalogProvider>> {
        self.catalogs
            .iter()
            .find(|(catalog_name, _)| catalog_name == name)
            .map(|(_, catalog)| Arc::clone(catalog) as Arc<dyn CatalogProvider>)
    }
}

/// The process-wide template; it holds no tables and never changes.
static SHARED: LazyLock<OracleSessionTemplate> = LazyLock::new(|| {
    let template = super::live::LiveUnionBoundary::install(
        SessionStateBuilder::new()
            .with_scalar_functions(vec![super::registered_output::udf()])
            .with_default_features()
            .with_physical_optimizer_rule(Arc::new(YieldingJoins)),
    )
    .build();
    OracleSessionTemplate {
        functions: TaskContext::from(&template),
        template,
    }
});

/// A default-featured session state every Oracle session is cloned from.
#[derive(Debug)]
pub(crate) struct OracleSessionTemplate {
    /// `DataFusion`'s default features, built once.
    ///
    /// It is never wrapped in a context and never holds a table: its catalog
    /// list is replaced in every session built from it.
    template: SessionState,
    /// The template's function registry as a task context, the shape
    /// `datafusion-proto` resolves a decoded expression's functions against.
    functions: TaskContext,
}

impl OracleSessionTemplate {
    /// Returns the process-wide template.
    #[must_use]
    pub(crate) fn shared() -> &'static Self {
        &SHARED
    }

    /// Returns the shared read-only `ObjectStoreRegistry` so per-query
    /// `RuntimeEnv`s reuse it instead of allocating a fresh `DashMap`.
    #[must_use]
    pub(crate) fn object_store_registry(&self) -> Arc<dyn ObjectStoreRegistry> {
        Arc::clone(&self.template.runtime_env().object_store_registry)
    }

    /// Decodes one `datafusion-proto` logical expression, resolving its
    /// functions against Oracle's default registry.
    ///
    /// # Errors
    ///
    /// Returns the `DataFusion` error of malformed bytes or a function the
    /// registry lacks.
    pub(crate) fn decode_expr(&self, bytes: &[u8]) -> datafusion::error::Result<Expr> {
        Expr::from_bytes_with_ctx(bytes, &self.functions)
    }

    /// Returns the process-wide template's function-bearing [`TaskContext`] for
    /// decoding protobuf physical plan leaves without allocating a fresh
    /// session.
    #[must_use]
    pub(crate) fn task_context(&self) -> &TaskContext {
        &self.functions
    }

    /// Returns one Oracle session state under `config` with an empty immutable
    /// catalog list so one query's tables never reach another.
    #[must_use]
    pub(crate) fn session(&self, config: SessionConfig) -> SessionState {
        self.session_with_catalog(config, Arc::clone(&EMPTY_CATALOGS))
    }

    /// Returns one Oracle session state under `config` with `catalogs`
    /// installed directly, allocating zero `DashMap` registries.
    #[must_use]
    pub(crate) fn session_with_catalog(
        &self,
        config: SessionConfig,
        catalogs: Arc<dyn CatalogProviderList>,
    ) -> SessionState {
        let mut state = self.template.clone();
        *state.config_mut() = config;
        state.register_catalog_list(catalogs);
        state
    }
}

/// Makes every join in an Oracle plan spend the task's cooperative budget.
///
/// A join emits many batches from memory for one batch of input: a cross
/// join of six rows fourteen times never runs out. `DataFusion` makes only
/// leaf scans cooperative, so once they are drained a join above them is
/// always ready, and an aggregate above that consumes the whole join inside
/// a single poll. The Oracle's read deadline and its caller's cancellation
/// are raced against that poll, so neither could fire and an abandoned run
/// kept its worker. Wrapped in [`CooperativeExec`], the join returns
/// `Pending` once the task's budget is spent; the deadline, cancellation,
/// and every other task on the worker then get their turn, and a dropped
/// stream stops the join. Results are unchanged.
///
/// The template installs it, so every planning session carries it; the
/// wrapper is a built-in `DataFusion` node, so a fragment shipped to a
/// follower keeps it.
#[derive(Debug)]
struct YieldingJoins;

impl PhysicalOptimizerRule for YieldingJoins {
    /// Wraps each join node in a [`CooperativeExec`].
    ///
    /// # Errors
    ///
    /// Never fails; the signature is the rule trait's.
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        plan.transform_up(|node| {
            let join = node.downcast_ref::<CrossJoinExec>().is_some()
                || node.downcast_ref::<NestedLoopJoinExec>().is_some()
                || node.downcast_ref::<HashJoinExec>().is_some()
                || node.downcast_ref::<SortMergeJoinExec>().is_some()
                || node.downcast_ref::<SymmetricHashJoinExec>().is_some();
            Ok(if join {
                Transformed::yes(Arc::new(CooperativeExec::new(node)) as Arc<dyn ExecutionPlan>)
            } else {
                Transformed::no(node)
            })
        })
        .map(|transformed| transformed.data)
    }

    fn name(&self) -> &'static str {
        "wyrd_yielding_joins"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use datafusion::prelude::{SessionConfig, SessionContext};

    use super::OracleSessionTemplate;

    /// A query whose join never runs out of rows still yields: a short
    /// timeout around it elapses instead of the run holding its thread.
    ///
    /// # Panics
    /// Panics when the table cannot be registered or the query cannot be
    /// planned, or when the run is still holding its thread after the
    /// timeout.
    #[test]
    fn an_endless_join_yields_to_a_timeout() {
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("runtime builds");
            let elapsed = runtime.block_on(async {
                let context = SessionContext::new_with_state(
                    OracleSessionTemplate::shared().session(SessionConfig::new()),
                );
                context
                    .sql("CREATE TABLE t AS VALUES (1), (2), (3), (4), (5), (6)")
                    .await
                    .expect("table registers");
                let joined = (0..14)
                    .map(|at| format!("t t{at}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let frame = context
                    .sql(&format!("SELECT sum(t0.column1) FROM {joined}"))
                    .await
                    .expect("query plans");
                tokio::time::timeout(Duration::from_millis(200), frame.collect())
                    .await
                    .is_err()
            });
            let _ = sent.send(elapsed);
        });
        let elapsed = received
            .recv_timeout(Duration::from_secs(30))
            .expect("the join held its thread past the timeout");
        assert!(elapsed, "the endless join finished");
    }
}
