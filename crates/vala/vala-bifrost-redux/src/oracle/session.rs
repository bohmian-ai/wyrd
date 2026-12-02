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

use datafusion::catalog::{CatalogProviderList, MemoryCatalogProviderList};
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::config::ConfigOptions;
use datafusion::execution::context::SessionConfig;
use datafusion::execution::{SessionState, SessionStateBuilder, SessionStateDefaults, TaskContext};
use datafusion::logical_expr::Expr;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::coop::CooperativeExec;
use datafusion::physical_plan::joins::{
    CrossJoinExec, HashJoinExec, NestedLoopJoinExec, SortMergeJoinExec, SymmetricHashJoinExec,
};
use datafusion_proto::bytes::Serializeable as _;

/// The process-wide template; it holds no tables and never changes.
static SHARED: LazyLock<OracleSessionTemplate> = LazyLock::new(|| {
    let template = super::live::LiveUnionBoundary::install(
        SessionStateBuilder::new()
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

    /// Returns one Oracle session state under `config`: a clone of the
    /// template, as `SessionContext::state` hands out per query, with its own
    /// catalog list so one query's tables never reach another.
    #[must_use]
    pub(crate) fn session(&self, config: SessionConfig) -> SessionState {
        let mut state = self.template.clone();
        *state.config_mut() = config;
        let catalogs = MemoryCatalogProviderList::new();
        catalogs.register_catalog(
            state.config().options().catalog.default_catalog.clone(),
            Arc::new(SessionStateDefaults::default_catalog(
                state.config(),
                state.table_factories(),
                state.runtime_env(),
            )),
        );
        state.register_catalog_list(Arc::new(catalogs));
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
