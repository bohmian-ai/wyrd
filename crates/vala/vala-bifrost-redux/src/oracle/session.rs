//! The session template Oracle's planning and execution sessions start from.
//!
//! `DataFusion`'s default features, including its Variant functions and the
//! `->`/`->>` planner, are built once per process; each query clones the
//! result instead of rebuilding every registry.
//!
//! The analytical leader's distributed session is the one exception: it is
//! built from `DataFusion`'s default features directly, with the attempt's own
//! runtime and the distributed planner.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use datafusion::catalog::{CatalogProvider, CatalogProviderList, SchemaProvider, TableProvider};
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::context::SessionConfig;
use datafusion::execution::{SessionState, SessionStateBuilder, TaskContext};
use datafusion::logical_expr::Expr;
use datafusion_proto::bytes::Serializeable as _;

use crate::resources::OracleExecution;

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
    let template = SessionStateBuilder::new().with_default_features().build();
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

    /// Returns the shared template's session identifier so execution-only task
    /// contexts carry the same identifier as cloned sessions without cloning
    /// the template `SessionState`.
    #[must_use]
    pub(crate) fn session_id(&self) -> &str {
        self.template.session_id()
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

    /// Builds one session under `execution`'s grant: the Oracle session state
    /// for `config` (see [`Self::session`]), which plans and decodes, and the
    /// task context that executes its plans on the grant's runtime.
    ///
    /// The state keeps the template's process runtime; only the task context
    /// carries the grant's runtime, memory pool, and spill limit, and the task
    /// context is all execution reads. Rebuilding the state around the
    /// grant's runtime instead would re-register every built-in function on
    /// every query. Sessions that need upstream's distributed builder hooks
    /// compose [`OracleExecution::configure`] and [`OracleExecution::runtime`]
    /// themselves; every other session under a grant is built here.
    #[must_use]
    pub(crate) fn grant_session(
        &self,
        execution: &OracleExecution,
        config: SessionConfig,
    ) -> (SessionState, Arc<TaskContext>) {
        let state = self.session(execution.configure(config));
        let task =
            Arc::new(TaskContext::from(&state).with_runtime(Arc::clone(execution.runtime())));
        (state, task)
    }

    /// Builds one execution [`TaskContext`] under `execution`'s grant
    /// directly, without cloning the template's `SessionState` or its
    /// built-in function registries.
    ///
    /// Already-built physical plans carry bound `Arc<ScalarUDF>`,
    /// `Arc<AggregateUDF>`, and `Arc<WindowUDF>` handles, so execution only
    /// needs the configured [`SessionConfig`] (preserving attached extensions
    /// such as `OracleExecutionLock`) and the grant's governed runtime.
    /// Callers that plan SQL or decode `datafusion-proto` plans still use
    /// [`Self::grant_session`].
    #[must_use]
    pub(crate) fn grant_task_context(
        &self,
        execution: &OracleExecution,
        config: SessionConfig,
    ) -> Arc<TaskContext> {
        Arc::new(TaskContext::new(
            None,
            self.session_id().to_owned(),
            execution.configure(config),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            Arc::clone(execution.runtime()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int32Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::catalog::{
        CatalogProvider as _, CatalogProviderList as _, SchemaProvider as _,
    };
    use datafusion::datasource::MemTable;
    use datafusion::prelude::{SessionConfig, SessionContext};

    use super::OracleSessionTemplate;

    /// Verifies that Bifrost's [`OracleSessionTemplate`] carries both
    /// `FoldSumConstant` (`Q29` `SUM(col + k)`) and `EliminateGroupByConstant`
    /// (`Q34` `GROUP BY 1, col` / `Q35` `GROUP BY col, col - 1`) in its active
    /// logical optimizer rule set and rewrites both queries with exact SQL
    /// result parity.
    ///
    /// # Panics
    ///
    /// Panics if either optimizer rule is absent, does not simplify the
    /// logical plan, or produces wrong query output.
    /// Builds an [`OracleSessionTemplate`]-backed `SessionContext` with a
    /// four-row `hits(w, url)` in-memory table registered.
    ///
    /// # Panics
    ///
    /// Panics if the fixture batch or catalog registration fails.
    fn hits_optimizer_test_context() -> SessionContext {
        let schema = Arc::new(Schema::new(vec![
            Field::new("w", DataType::Int32, true),
            Field::new("url", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(vec![Some(10), Some(20), None, Some(30)])),
                Arc::new(StringArray::from(vec!["a", "b", "a", "a"])),
            ],
        )
        .expect("batch");
        let table = MemTable::try_new(schema, vec![vec![batch]]).expect("mem table");

        let catalog_list = Arc::new(datafusion::catalog::MemoryCatalogProviderList::new());
        let catalog = Arc::new(datafusion::catalog::MemoryCatalogProvider::new());
        let schema_provider = Arc::new(datafusion::catalog::MemorySchemaProvider::new());
        schema_provider
            .register_table("hits".to_owned(), Arc::new(table))
            .expect("register table");
        catalog
            .register_schema("public", schema_provider)
            .expect("register schema");
        catalog_list.register_catalog("datafusion".to_owned(), catalog);
        let state = OracleSessionTemplate::shared()
            .session_with_catalog(SessionConfig::new(), catalog_list);
        SessionContext::new_with_state(state)
    }

    #[tokio::test]
    async fn oracle_session_applies_fold_sum_constant_and_eliminate_group_by_constant() {
        let state = OracleSessionTemplate::shared().session(SessionConfig::new());
        let rule_names: Vec<&str> = state.optimizer().rules.iter().map(|r| r.name()).collect();
        assert!(
            rule_names.contains(&"fold_sum_constant"),
            "OracleSessionTemplate must register fold_sum_constant; got {rule_names:?}"
        );
        assert!(
            rule_names.contains(&"eliminate_group_by_constant"),
            "OracleSessionTemplate must register eliminate_group_by_constant; got {rule_names:?}"
        );

        let ctx = hits_optimizer_test_context();

        // Q29-shape: SUM(w), SUM(w + 1), SUM(w + 2) folds to one SUM(w) + COUNT(w).
        let q29_sql = "SELECT SUM(w), SUM(w + 1), SUM(w + 2) FROM hits";
        let q29_plan = ctx
            .sql(q29_sql)
            .await
            .expect("plan q29")
            .into_optimized_plan()
            .expect("optimize q29");
        let q29_plan_str = format!("{}", q29_plan.display_indent());
        assert!(
            !q29_plan_str.contains("sum(hits.w + Int32(1))"),
            "FoldSumConstant should fold SUM(w + 1) out of the Aggregate node:\n{q29_plan_str}"
        );
        let q29_batches = ctx
            .sql(q29_sql)
            .await
            .expect("sql q29")
            .collect()
            .await
            .expect("collect q29");
        let q29_row = &q29_batches[0];
        let val = |col: usize| {
            q29_row
                .column(col)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("i64")
                .value(0)
        };
        assert_eq!((val(0), val(1), val(2)), (60, 63, 66));

        // Q34-shape: GROUP BY 1, url eliminates the literal `1` from group_expr.
        let q34_sql = "SELECT 1, url, COUNT(*) AS c FROM hits GROUP BY 1, url ORDER BY c DESC";
        let q34_plan = ctx
            .sql(q34_sql)
            .await
            .expect("plan q34")
            .into_optimized_plan()
            .expect("optimize q34");
        let q34_plan_str = format!("{}", q34_plan.display_indent());
        assert!(
            !q34_plan_str.contains("groupBy=[[Int64(1),"),
            "EliminateGroupByConstant should drop literal 1 from groupBy:\n{q34_plan_str}"
        );
        let q34_batches = ctx
            .sql(q34_sql)
            .await
            .expect("sql q34")
            .collect()
            .await
            .expect("collect q34");
        assert_eq!(q34_batches[0].num_rows(), 2);
    }

    /// A Scribe follower execution granted through the shared template runs on
    /// the execution's own runtime with the fixed Oracle batch size.
    ///
    /// # Panics
    ///
    /// Panics when the composed runtime has no Scribe capability or the
    /// follower execution cannot be derived.
    #[test]
    fn scribe_follower_session_uses_its_execution_runtime() {
        use crate::resources::{
            BifrostRole, BifrostRuntimeResources, ORACLE_BATCH_SIZE, ORACLE_PARTITION_MEMORY_BYTES,
        };

        let roles =
            BifrostRuntimeResources::composed_for_test(768 << 20, 512 << 20, [BifrostRole::Scribe]);
        let scribe = roles.scribe().expect("Scribe capability");
        let execution = scribe
            .follower_execution(ORACLE_PARTITION_MEMORY_BYTES)
            .expect("Scribe follower execution");
        let (state, task) =
            OracleSessionTemplate::shared().grant_session(&execution, SessionConfig::new());
        assert!(Arc::ptr_eq(&task.runtime_env(), execution.runtime()));
        assert_eq!(
            state.config().batch_size(),
            ORACLE_BATCH_SIZE,
            "batch size is the fixed Oracle default, not a grant-derived value"
        );
    }

    /// Steady-state grow/shrink cycles on an Oracle query pool allocate
    /// nothing while a metrics recorder is installed.
    ///
    /// # Panics
    ///
    /// Panics when the counting allocator is inactive, growth is refused, or
    /// any cycle allocates.
    #[test]
    fn oracle_memory_transitions_allocate_nothing() {
        use datafusion::execution::memory_pool::MemoryConsumer;
        use wyrd_spec::vala::api::QueryClass;

        use crate::oracle::fused::test_support::count_thread_allocation_stats;
        use crate::resources::{BifrostRole, BifrostRuntimeResources, OracleResourceRequest};

        let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
        assert!(control.total_calls() >= 1);
        assert!(control.allocated_bytes >= 4096);

        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            let roles = BifrostRuntimeResources::composed_for_test(
                768 << 20,
                512 << 20,
                [BifrostRole::Oracle],
            );
            let oracle = roles.oracle().expect("Oracle capability");
            let query = oracle
                .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Interactive, 8))
                .expect("query owner");
            let pool = Arc::clone(query.execution().memory_pool());
            let bytes = MemoryConsumer::new("steady-transitions").register(&pool);
            bytes.try_grow(1).expect("floor");
            bytes.try_grow(64).expect("warm grow");
            bytes.shrink(64);

            let ((), stats) = count_thread_allocation_stats(|| {
                for _ in 0..65_536 {
                    bytes.try_grow(64).expect("funded growth");
                    bytes.shrink(64);
                }
            });
            assert_eq!(stats.total_calls(), 0);
            assert_eq!(stats.allocated_bytes + stats.reallocated_bytes, 0);
            assert_eq!(pool.reserved(), 1);
        });
    }
}
