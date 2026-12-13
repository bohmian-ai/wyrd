//! Work diagnostics for unordered grouped LIMIT.

use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};

use super::work_diagnostics_enabled;

/// Pinned DataFusion `MetricValue::Count` name for locked unordered-LIMIT
/// pilot groups when work diagnostics are explicitly enabled.
pub(crate) const UNORDERED_LIMIT_LOCKED_GROUPS_METRIC: &str = "unordered_limit_locked_groups";

/// Records `locked_groups` under [`UNORDERED_LIMIT_LOCKED_GROUPS_METRIC`] on
/// `metrics` ONLY when [`work_diagnostics_enabled`] is `true`.
///
/// Allocates zero metric state when work diagnostics are disabled.
#[inline]
pub(crate) fn record_unordered_limit_locked_groups(
    metrics: &ExecutionPlanMetricsSet,
    partition: usize,
    locked_groups: usize,
) {
    if work_diagnostics_enabled() {
        let counter =
            MetricBuilder::new(metrics).counter(UNORDERED_LIMIT_LOCKED_GROUPS_METRIC, partition);
        counter.add(locked_groups);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::vortex_engine::{
        dict_eval::SharedDictEvalRegistry,
        german_str::SharedBorrowedDictRegistry,
        key_layout::KeyLayout,
        morsel::MorselScheduler,
        unordered_limit::{LockedKeys, PilotContext, run_unordered_limit_pilot},
    };
    use arrow::array::StringArray;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::datasource::physical_plan::FileScanConfig;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::object_store::ObjectStore;
    use datafusion::physical_plan::collect;
    use datafusion::physical_plan::metrics::MetricValue;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use std::sync::Arc;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;
    use vortex_datafusion::VortexSource;

    use crate::oracle::vortex_engine::key_layout::StrKeySchema;

    /// Writes each input partition as one independently schedulable Vortex file.
    async fn build_multi_part_string_fixture(
        parts: &[Vec<&str>],
    ) -> (
        SessionContext,
        Arc<dyn ObjectStore>,
        FileScanConfig,
        VortexSource,
        vortex::session::VortexSession,
    ) {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
        for (idx, keys) in parts.iter().enumerate() {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(keys.clone()))],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("ulim/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://ulim/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim/ulim/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");
        let plan = ctx
            .sql("SELECT key FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let dse = plan
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec");
        let fsc = dse
            .data_source()
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig")
            .clone();
        let vs = fsc
            .file_source()
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();
        (ctx, store, fsc, vs, session)
    }

    /// Required Acceptance 3.6 (unordered grouped LIMIT):
    /// Give each of two pilot groups ("alpha", "beta") one early row in part 0
    /// and two later rows across parts 1 and 2, and run `GROUP BY key LIMIT 1`.
    /// Either group may be locked, and its completed count across replayed
    /// batches + remaining morsels MUST be 3 (a partial first-span count of 1
    /// fails). Also verifies `unordered_limit_locked_groups` metric gating.
    #[tokio::test]
    async fn unordered_limit_pilot_completes_all_contributing_rows_across_spans_and_files() {
        let (ctx, ..) = build_multi_part_string_fixture(&[
            vec!["alpha", "beta"],
            vec!["alpha", "beta", "gamma"],
            vec!["alpha", "beta", "delta"],
        ])
        .await;

        let plan = ctx
            .sql("SELECT key, COUNT(*) FROM t GROUP BY key LIMIT 1")
            .await
            .expect("SQL")
            .create_physical_plan()
            .await
            .expect("physical plan");
        let fused = super::super::fuse_vortex_plans(plan);
        let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(Arc::clone(&fused), ctx.task_ctx())
            .await
            .expect("execute");
        let batch = arrow::compute::concat_batches(&fused.schema(), &batches).expect("output");
        assert_eq!(batch.num_rows(), 1);
        let locked_name =
            arrow::util::display::array_value_to_string(batch.column(0), 0).expect("key");
        let locked_count = batch
            .column(1)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("count")
            .value(0);
        let count = if fused
            .downcast_ref::<super::super::FusedUnorderedLimitExec>()
            .is_some()
        {
            &fused
        } else {
            fused
                .children()
                .into_iter()
                .find(|child| {
                    child
                        .downcast_ref::<super::super::FusedUnorderedLimitExec>()
                        .is_some()
                })
                .expect("count-only LIMIT operator")
        };
        let metrics = count.metrics().expect("fused operator metrics");
        let recorded = metrics
            .iter()
            .find_map(|m| match m.value() {
                MetricValue::Count { name, count }
                    if name.as_ref() == UNORDERED_LIMIT_LOCKED_GROUPS_METRIC =>
                {
                    Some(count.value())
                }
                _ => None,
            })
            .expect("metric recorded when work diagnostics enabled");
        assert_eq!(recorded, 1);

        assert!(
            locked_name == "alpha" || locked_name == "beta",
            "locked pilot key must be one of the two early pilot groups, got {locked_name}"
        );
        assert_eq!(
            locked_count, 3,
            "locked group '{locked_name}' must complete all 3 contributing rows across spans/files (never partial count 1)"
        );
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Verifies `LIMIT 0` short-circuits without opening any morsels.
    #[tokio::test]
    async fn unordered_limit_zero_short_circuits_without_scanning() {
        let (_, object_store, fsc, vs, session) =
            build_multi_part_string_fixture(&[vec!["alpha", "beta"]]).await;
        let layout = KeyLayout::GermanStr(StrKeySchema {
            proj_col: 0,
            data_type: DataType::Utf8,
            nullable: false,
        });
        let scheduler = MorselScheduler::new(&fsc, 1);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let shared_eval = SharedDictEvalRegistry::new(&pool);

        let pilot = run_unordered_limit_pilot(PilotContext {
            limit: 0,
            layout: &layout,
            needed_cols: &[0],
            computed_cols: &[],
            scheduler: &scheduler,
            vortex_source: &vs,
            file_scan_config: &fsc,
            object_store: &object_store,
            shared_dicts: &shared_dicts,
            shared_eval: &shared_eval,
            session: &session,
            memory_pool: &pool,
        })
        .await
        .expect("limit 0");
        assert!(matches!(pilot.locked.as_deref(), Some(LockedKeys::Empty)));
        assert!(pilot.replayed_batches.is_empty());
        assert_eq!(pilot.files_opened, 0);
        assert!(scheduler.pop_pilot().is_some());
        drop(pilot);
        assert_eq!(pool.reserved(), 0);
    }
}
