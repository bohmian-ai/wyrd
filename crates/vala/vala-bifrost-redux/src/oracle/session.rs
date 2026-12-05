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
use datafusion::execution::object_store::ObjectStoreRegistry;
use datafusion::execution::{SessionState, SessionStateBuilder, TaskContext};
use datafusion::logical_expr::Expr;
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
