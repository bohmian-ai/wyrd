//! The per-file Parquet read plan, for tests.
//!
//! Every Oracle file is read by `DataFusion`'s own `ParquetSource`, which plans
//! each file through `DataFusion`'s shared [`PerFileParquetReadPlanner`] and its
//! default expression adapter. [`FileReadPlan`] calls that same planner on one
//! file so tests can assert which leaves, row groups, and pages a Struct field
//! (`get_field`) or Variant path (`variant_get`) selects.

use std::sync::Arc;

use arrow::datatypes::SchemaRef;
use datafusion::datasource::physical_plan::parquet::{
    ParquetAccessPlan, ParquetFileMetrics, PerFileParquetReadInput, PerFileParquetReadPlan,
    PerFileParquetReadPlanner, RowGroupAccess, RowGroupAccessPlanFilter,
};
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::projection::ProjectionExprs;
use datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory;
use datafusion::physical_plan::metrics::ExecutionPlanMetricsSet;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, RowSelection};
use parquet::file::metadata::ParquetMetaData;

/// One row group a page-pruned read keeps: its index, and the selection over
/// exactly its own rows when a page inside it was skipped.
pub(super) type KeptRowGroup = (usize, Option<RowSelection>);

/// One Parquet file's read plan from `DataFusion`'s shared per-file planner.
///
/// Built once the footer is proved, it holds exactly what `ParquetSource`
/// derives for the same file — the projection mask over the closure's leaves,
/// the decoder row filter, and the row-group and page pruning predicates — so
/// a Struct field or Variant path prunes and projects through the same
/// machinery on every reader. Wyrd owns no statistics pruning of its own.
pub(super) struct FileReadPlan {
    /// The facade's owned plan for this file.
    pub(super) plan: PerFileParquetReadPlan,
    /// The file's own Arrow schema the predicates were adapted to.
    physical_schema: SchemaRef,
    /// The file's cached footer.
    metadata: Arc<ParquetMetaData>,
    /// `DataFusion` per-file counters the row filter and pruning record into.
    file_metrics: ParquetFileMetrics,
}

impl FileReadPlan {
    /// Plans evaluating `projection` over `logical_schema` from the file
    /// `reader` describes, filtered by `filter`. Performs no IO.
    ///
    /// # Errors
    ///
    /// Returns the `DataFusion` error raised when a projection or filter
    /// expression cannot be adapted to or evaluated against the file schema.
    pub(super) fn new(
        reader: &ArrowReaderMetadata,
        logical_schema: &SchemaRef,
        projection: ProjectionExprs,
        filter: Option<Arc<dyn PhysicalExpr>>,
        max_in_list_size: usize,
    ) -> DataFusionResult<Self> {
        let physical_schema = Arc::clone(reader.schema());
        let metadata = Arc::clone(reader.metadata());
        let file_metrics = ParquetFileMetrics::new(0, "hot", &ExecutionPlanMetricsSet::new());
        let plan = PerFileParquetReadPlanner::plan(PerFileParquetReadInput {
            projection,
            filter,
            logical_file_schema: Arc::clone(logical_schema),
            physical_file_schema: Arc::clone(&physical_schema),
            metadata: Arc::clone(&metadata),
            expr_adapter_factory: Arc::new(DefaultPhysicalExprAdapterFactory),
            max_in_list_size,
            file_metrics: file_metrics.clone(),
        })?;
        Ok(Self {
            plan,
            physical_schema,
            metadata,
            file_metrics,
        })
    }

    /// Returns an access plan scanning exactly `row_groups` of this file.
    fn access(&self, row_groups: &[usize]) -> ParquetAccessPlan {
        let mut access = ParquetAccessPlan::new_none(self.metadata.num_row_groups());
        for &row_group in row_groups {
            access.scan(row_group);
        }
        access
    }

    /// Keeps the `candidates` whose footer statistics may satisfy the filter,
    /// in order.
    ///
    /// Without a row-group predicate every candidate is retained; absent or
    /// unusable statistics always keep a group.
    pub(super) fn select_row_groups(&self, candidates: Vec<usize>) -> Vec<usize> {
        let Some(predicate) = self.plan.row_group_predicate.as_deref() else {
            return candidates;
        };
        let mut filter = RowGroupAccessPlanFilter::new(self.access(&candidates));
        filter.prune_by_statistics_with_metadata(
            &self.physical_schema,
            &self.metadata,
            predicate,
            &self.file_metrics,
        );
        filter.row_group_indexes().collect()
    }

    /// Narrows `row_groups` to the pages whose page index may satisfy the
    /// filter.
    ///
    /// Returns each row group still read with its row-group-local access —
    /// `None` to read the whole group, or the selection over exactly that
    /// group's rows when a page inside it was skipped — and the number of
    /// rows of `row_groups` no longer read. `DataFusion` validates that each
    /// selection covers exactly its group when the access plan is prepared.
    ///
    /// # Panics
    ///
    /// Panics when the Parquet metadata records a negative row count.
    pub(super) fn select_pages(&self, row_groups: Vec<usize>) -> (Vec<KeptRowGroup>, usize) {
        let group_rows = |group: usize| {
            usize::try_from(self.metadata.row_group(group).num_rows())
                .expect("Parquet metadata row counts are non-negative")
        };
        let total = row_groups
            .iter()
            .map(|&group| group_rows(group))
            .sum::<usize>();
        let Some(pages) = self.plan.page_predicate.as_deref() else {
            return (
                row_groups.into_iter().map(|group| (group, None)).collect(),
                0,
            );
        };
        let access = pages.prune_plan_with_page_index(
            self.access(&row_groups),
            &self.physical_schema,
            self.metadata.file_metadata().schema_descr(),
            &self.metadata,
            &self.file_metrics,
        );
        let mut kept = Vec::new();
        let mut kept_rows = 0_usize;
        for (index, group) in access.into_inner().into_iter().enumerate() {
            let rows = group_rows(index);
            match group {
                RowGroupAccess::Skip => {}
                RowGroupAccess::Scan => {
                    kept_rows += rows;
                    kept.push((index, None));
                }
                RowGroupAccess::Selection(selection) => {
                    kept_rows += selection.row_count();
                    kept.push((index, Some(selection)));
                }
            }
        }
        (kept, total.saturating_sub(kept_rows))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use arrow::array::{Array, ArrayRef, AsArray, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Int64Type, Schema};
    use bytes::Bytes;
    use datafusion::common::DFSchema;
    use datafusion::config::ConfigOptions;
    use datafusion::logical_expr::{Expr, col, lit};
    use datafusion::physical_expr::projection::ProjectionExpr;
    use datafusion::physical_plan::ExecutionPlan;
    use parquet::arrow::ArrowWriter;
    use parquet::arrow::arrow_reader::ArrowReaderOptions;
    use parquet_variant_compute::{ShreddedSchemaBuilder, json_to_variant, shred_variant};
    use serde_json::{Value, json};
    use wyrd_types::variant::variant_field;

    use super::super::exec::tests::{FIXTURE_TENANT, warehouse_objects};
    use super::super::exec::{HotFileSource, HotObjects, hot_parquet_scan};
    use super::*;
    use bifrost_execution::test_fixtures::{
        HotTable, fixture_batch, int64s, json_rows, logical_schema, texts, write_file,
    };

    /// Serves Parquet `file` as table `t` through Oracle's tenant-verified
    /// Parquet hot leaf, registered with `schema`.
    ///
    /// # Panics
    /// Panics when the fixture cannot be stored or registered.
    pub(in crate::oracle) fn parquet_table(file: &Bytes, schema: SchemaRef) -> HotTable {
        HotTable::new_parquet(file, schema, parquet_leaf)
    }

    /// Plans [`hot_parquet_scan`] over `table`'s one Parquet object.
    ///
    /// # Panics
    /// Panics when the scan does not plan.
    fn parquet_leaf(table: &HotTable, options: &ConfigOptions) -> Arc<dyn ExecutionPlan> {
        hot_parquet_scan(
            vec![HotFileSource {
                location: HotTable::OBJECT.to_owned(),
                size_bytes: table.size(),
                row_count: None,
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            }],
            HotObjects::Warehouse(warehouse_objects(table.root())),
            *FIXTURE_TENANT,
            table.schema(),
            None,
            &Arc::new(options.clone()),
            None,
        )
        .expect("hot scan plans")
    }

    /// Plans the logical `expr` over [`logical_schema`].
    ///
    /// # Panics
    ///
    /// Panics when the expression does not plan.
    fn physical(expr: &Expr) -> Arc<dyn PhysicalExpr> {
        let df_schema = DFSchema::try_from(logical_schema()).expect("df schema");
        datafusion::physical_expr::create_physical_expr(
            expr,
            &df_schema,
            &datafusion::execution::context::ExecutionProps::new(),
            &datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext::default(
            ),
        )
        .expect("physical expression")
    }

    /// Plans `exprs` as aliased outputs over `published`, filtered by `filter`.
    ///
    /// # Panics
    ///
    /// Panics when the footer does not decode or an expression does not plan.
    fn plan(published: &Bytes, exprs: &[(&str, Expr)], filter: Option<&Expr>) -> FileReadPlan {
        let schema = logical_schema();
        let projection = ProjectionExprs::new(
            exprs
                .iter()
                .map(|(name, expr)| ProjectionExpr::new(physical(expr), *name)),
        );
        let reader =
            ArrowReaderMetadata::load(published, ArrowReaderOptions::new()).expect("valid footer");
        FileReadPlan::new(&reader, &schema, projection, filter.map(physical), 20)
            .expect("per-file plan")
    }

    /// Builds `v ->> key`, the text of a top-level key of the fixture Variant.
    fn text_at(key: &str) -> Expr {
        datafusion::functions_variant::VARIANT_GET_TEXT.call(vec![col("v"), lit(key)])
    }

    /// Returns the dotted paths of the Parquet leaves `plan` decodes.
    pub(in crate::oracle) fn decoded_leaves(published: &Bytes, plan: &FileReadPlan) -> Vec<String> {
        let reader =
            ArrowReaderMetadata::load(published, ArrowReaderOptions::new()).expect("valid footer");
        let descriptor = reader.metadata().file_metadata().schema_descr();
        (0..descriptor.num_columns())
            .filter(|&leaf| plan.plan.projection_mask.leaf_included(leaf))
            .map(|leaf| descriptor.column(leaf).path().string())
            .collect()
    }

    /// Writes `groups` of JSON documents as one row group each, with `v`
    /// shredded on `a: Int64` and `o.x: Int64` and ids numbered from 1
    /// across groups.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot be shredded or encoded.
    fn write_groups(groups: &[&[&str]]) -> Bytes {
        write_groups_with_a(groups, Some(&DataType::Int64))
    }

    /// [`write_groups`] with `a` shredded as `a_type` instead of `Int64`, or
    /// every document stored unshredded when `a_type` is `None`.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot be shredded or encoded.
    fn write_groups_with_a(groups: &[&[&str]], a_type: Option<&DataType>) -> Bytes {
        let layout = a_type.map(|a_type| {
            ShreddedSchemaBuilder::new()
                .with_path("a", a_type)
                .expect("layout")
                .with_path("o.x", &DataType::Int64)
                .expect("layout")
                .build()
        });
        let mut id = 0_i64;
        let batches = groups
            .iter()
            .map(|documents| {
                let text: ArrayRef = Arc::new(StringArray::from(documents.to_vec()));
                let variant = json_to_variant(&text).expect("encode");
                let variant: ArrayRef = match &layout {
                    Some(layout) => shred_variant(&variant, layout).expect("shred"),
                    None => variant,
                }
                .into();
                let ids = (id + 1
                    ..=id + i64::try_from(documents.len()).expect("group length fits i64"))
                    .collect::<Vec<_>>();
                id += i64::try_from(documents.len()).expect("group length fits i64");
                let schema = Arc::new(Schema::new(vec![
                    Field::new("id", DataType::Int64, false),
                    Field::new("v", variant.data_type().clone(), true)
                        .with_metadata(variant_field("v", true).metadata().clone()),
                ]));
                RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(ids)), variant])
                    .expect("group batch")
            })
            .collect::<Vec<_>>();
        let mut sink = Vec::new();
        let mut writer = ArrowWriter::try_new(
            &mut sink,
            batches[0].schema(),
            Some(super::super::exec::tests::fixture_writer_properties(&[])),
        )
        .expect("writer");
        for batch in &batches {
            writer.write(batch).expect("write");
            writer.flush().expect("row group");
        }
        writer.close().expect("close");
        Bytes::from(sink)
    }

    /// The table schema every [`write_groups`] file is read against: an id
    /// and a canonical unshredded Variant `v`.
    fn groups_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            variant_field("v", true),
        ]))
    }

    /// Struct `get_field` and Variant `variant_get` stay distinct logical
    /// expressions yet plan through the one shared per-file plan: on a
    /// shredded file each decodes only its own leaves (`s.a`; `v.metadata` and
    /// `v.typed_value.a`), and the Variant leaf predicate filters while
    /// decoding. Through the hot scan they return exact values, including a
    /// null struct's field and an incompatibly typed residual, the pushed
    /// predicate keeps exactly its row, whole-Variant reads reconstruct every
    /// row exactly, and an unshredded file reads the Variant root whole.
    ///
    /// # Panics
    ///
    /// Panics when any plan decodes other leaves or any value differs.
    #[tokio::test]
    async fn both_readers_use_shared_per_file_plan() {
        let shredded = write_file(true);
        let variant_a = || text_at("a");
        let struct_a = || datafusion::functions::core::expr_fn::get_field(col("s"), "a");
        let leaves = [("s_a", struct_a()), ("v_a", variant_a())];

        let leaf_plan = plan(&shredded, &leaves, None);
        assert_eq!(
            decoded_leaves(&shredded, &leaf_plan),
            [
                "s.a",
                "v.metadata",
                "v.typed_value.a.value",
                "v.typed_value.a.typed_value"
            ]
        );
        assert!(leaf_plan.plan.fallback.is_none());
        let filtered = plan(
            &shredded,
            &[("id", col("id"))],
            Some(&variant_a().eq(lit("2"))),
        );
        assert!(
            filtered.plan.row_filter.is_some(),
            "the Variant leaf filters while decoding"
        );

        let table = parquet_table(&shredded, logical_schema());
        let batch = table
            .sql("SELECT s['a'] AS s_a, v ->> 'a' AS v_a FROM t ORDER BY id")
            .await;
        assert_eq!(
            batch.column(0).as_primitive::<Int64Type>(),
            &Int64Array::from(vec![Some(1), Some(2), None, Some(4)])
        );
        assert_eq!(
            batch.column(1).as_string::<i32>(),
            &StringArray::from(vec![Some("1"), Some("2"), Some("str"), None])
        );
        assert_eq!(table.ids("v ->> 'a' = '2'", true).await, vec![2]);

        let expected = vec![
            json!({"a": 1, "b": "x"}),
            json!({"a": 2, "c": true}),
            json!({"a": "str"}),
            Value::Null,
        ];
        for published in [&shredded, &write_file(false)] {
            let whole = parquet_table(published, logical_schema())
                .sql("SELECT v FROM t ORDER BY id")
                .await;
            assert_eq!(json_rows(whole.column(0).as_ref()), expected);
        }

        let unshredded = write_file(false);
        let root_plan = plan(&unshredded, &[("v_a", variant_a())], None);
        assert_eq!(
            decoded_leaves(&unshredded, &root_plan),
            ["v.metadata", "v.value"]
        );
    }

    /// Returns the leaves a projection of `v ->> key` for each of `keys`
    /// decodes from `published`, and each key's text read through the hot
    /// scan.
    ///
    /// # Panics
    ///
    /// Panics when the plan does not build, decode, or evaluate.
    async fn read_keys(
        published: &Bytes,
        keys: &[&str],
    ) -> (Vec<String>, Vec<Vec<Option<String>>>) {
        let exprs = keys
            .iter()
            .map(|key| (*key, text_at(key)))
            .collect::<Vec<_>>();
        let select = keys
            .iter()
            .map(|key| format!("v ->> '{key}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let batch = parquet_table(published, logical_schema())
            .sql(&format!("SELECT {select} FROM t ORDER BY id"))
            .await;
        (
            decoded_leaves(published, &plan(published, &exprs, None)),
            texts(&batch),
        )
    }

    /// A Variant read for only some keys decodes just their leaves (a
    /// shredded key's subtree, or the root residual for a key the file did
    /// not shred, plus `metadata`) and never a sibling shredded child, yet
    /// every key reads exactly what an all-residual file returns.
    ///
    /// # Panics
    ///
    /// Panics when a read decodes other leaves or any value differs.
    #[tokio::test]
    async fn variant_key_reads_decode_only_their_leaves() {
        let shredded = write_file(true);
        let unshredded = write_file(false);
        for (keys, leaves) in [
            (
                vec!["a"],
                vec![
                    "v.metadata",
                    "v.typed_value.a.value",
                    "v.typed_value.a.typed_value",
                ],
            ),
            (vec!["c"], vec!["v.metadata", "v.value"]),
            (
                vec!["a", "c"],
                vec![
                    "v.metadata",
                    "v.value",
                    "v.typed_value.a.value",
                    "v.typed_value.a.typed_value",
                ],
            ),
        ] {
            let (decoded, texts) = read_keys(&shredded, &keys).await;
            assert_eq!(decoded, leaves, "{keys:?}");
            let (whole, expected) = read_keys(&unshredded, &keys).await;
            assert_eq!(whole, ["v.metadata", "v.value"]);
            assert_eq!(texts, expected, "{keys:?}");
        }
    }

    /// Returns the Parquet leaves `published` decodes for `sql` as the hot
    /// scan plans it: the projection and predicate `DataFusion` pushed into
    /// the scan's `ParquetSource`, planned through [`FileReadPlan`].
    ///
    /// # Panics
    ///
    /// Panics when the query does not plan to exactly one Parquet scan or the
    /// pushed expressions do not plan over the file.
    async fn scan_leaves(published: &Bytes, sql: &str) -> Vec<String> {
        let plan = parquet_table(published, logical_schema()).plan(sql).await;
        plan_leaves(published, &plan, sql)
    }

    /// Returns the Parquet leaves `published` decodes under `plan`'s one
    /// Parquet scan over [`logical_schema`]: the projection and predicate in
    /// its `ParquetSource`, planned through [`FileReadPlan`], with the leaves
    /// a pushed predicate decodes for its row filter.
    ///
    /// # Panics
    ///
    /// Panics when `plan` (described by `label`) holds other than exactly
    /// one Parquet scan or its pushed expressions do not plan over the file.
    fn plan_leaves(published: &Bytes, plan: &Arc<dyn ExecutionPlan>, label: &str) -> Vec<String> {
        use datafusion::datasource::physical_plan::{
            FileScanConfig, FileSource as _, ParquetSource,
        };
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::physical_plan::ExecutionPlanVisitor;

        /// Collects the one `ParquetSource` of a plan.
        struct Scans(Vec<ParquetSource>);
        impl ExecutionPlanVisitor for Scans {
            type Error = std::convert::Infallible;

            /// Records `plan`'s `ParquetSource` when it is a Parquet scan.
            ///
            /// # Errors
            ///
            /// Never fails.
            fn pre_visit(&mut self, plan: &dyn ExecutionPlan) -> Result<bool, Self::Error> {
                if let Some(source) = plan
                    .downcast_ref::<DataSourceExec>()
                    .and_then(|exec| exec.data_source().downcast_ref::<FileScanConfig>())
                    .and_then(|config| config.file_source().downcast_ref::<ParquetSource>())
                {
                    self.0.push(source.clone());
                }
                Ok(true)
            }
        }

        let schema = logical_schema();
        let mut scans = Scans(Vec::new());
        let Ok(()) = datafusion::physical_plan::accept(plan.as_ref(), &mut scans);
        let [source] = scans.0.as_slice() else {
            panic!("{label} plans one Parquet scan, found {}", scans.0.len());
        };
        let projection = source.projection().cloned().unwrap_or_else(|| {
            ProjectionExprs::from_indices(&(0..schema.fields().len()).collect::<Vec<_>>(), &schema)
        });
        let reader =
            ArrowReaderMetadata::load(published, ArrowReaderOptions::new()).expect("valid footer");
        let file_plan = FileReadPlan::new(&reader, &schema, projection, source.filter(), 20)
            .expect("per-file plan");
        let mut leaves = decoded_leaves(published, &file_plan);
        // The row filter decodes its own leaves, outside the projection mask.
        if let Some(filter) = source.filter() {
            assert!(
                file_plan.plan.row_filter.is_some(),
                "{label} filters while decoding"
            );
            let filtered = FileReadPlan::new(
                &reader,
                &schema,
                ProjectionExprs::new([ProjectionExpr::new(filter, "filter")]),
                None,
                20,
            )
            .expect("filter plan");
            let descriptor = reader.metadata().file_metadata().schema_descr();
            leaves = (0..descriptor.num_columns())
                .filter(|&leaf| {
                    file_plan.plan.projection_mask.leaf_included(leaf)
                        || filtered.plan.projection_mask.leaf_included(leaf)
                })
                .map(|leaf| descriptor.column(leaf).path().string())
                .collect();
        }
        leaves
    }

    /// A Variant key under a list element decodes only that key's leaves,
    /// both through a list index (`events[1]['attributes'] ->> 'k'`) and
    /// through `unnest`: on a shredded file the scan reads the attributes'
    /// `metadata` and the shredded `k` subtree, never the event `name`, the
    /// sibling shredded `x`, or the residual `value`, and on an unshredded file
    /// only the attributes Variant. Both return each event's `k`, identically
    /// from either file.
    ///
    /// # Panics
    ///
    /// Panics when a read decodes other leaves or the two files' values
    /// differ.
    #[tokio::test]
    async fn list_variant_key_reads_decode_only_their_leaf() {
        let shredded = write_file(true);
        let unshredded = write_file(false);
        let attributes = "events.list.element.attributes";
        for (sql, expected) in [
            (
                "SELECT events[1]['attributes'] ->> 'k' AS k FROM t",
                vec![Some("v1"), None, None, None],
            ),
            (
                "SELECT unnest(events)['attributes'] ->> 'k' AS k FROM t",
                vec![Some("v1"), Some("v2"), None, None],
            ),
        ] {
            assert_eq!(
                scan_leaves(&shredded, sql).await,
                [
                    format!("{attributes}.metadata"),
                    format!("{attributes}.typed_value.k.value"),
                    format!("{attributes}.typed_value.k.typed_value"),
                ],
                "{sql}"
            );
            assert_eq!(
                scan_leaves(&unshredded, sql).await,
                [
                    format!("{attributes}.metadata"),
                    format!("{attributes}.value"),
                ],
                "{sql}"
            );
            let read = |published| async move {
                parquet_table(published, logical_schema()).sql(sql).await
            };
            let shredded_rows = read(&shredded).await;
            assert_eq!(
                shredded_rows.column(0).as_string::<i32>(),
                &StringArray::from(expected),
                "{sql}"
            );
            assert_eq!(shredded_rows, read(&unshredded).await, "{sql}");
        }
    }

    /// A key the file did not shred reads as null even when every row's
    /// residual `value` is null: Arrow then reports the key missing, and the
    /// leaf must still be a Variant, so a predicate pushed into the hot scan
    /// keeps no row and the projection is all null instead of failing to
    /// decode.
    ///
    /// # Panics
    ///
    /// Panics when the read fails or the absent key reads non-null.
    #[tokio::test]
    async fn absent_variant_key_reads_null_when_every_residual_is_null() {
        let table = parquet_table(
            &write_groups(&[&[r#"{"a":1}"#, r#"{"a":2}"#]]),
            groups_schema(),
        );
        assert!(table.ids("v ->> 'c' = 'x'", true).await.is_empty());
        assert_eq!(
            texts(&table.sql("SELECT v ->> 'c' FROM t ORDER BY id").await),
            vec![vec![None::<String>, None]]
        );
    }

    /// A nested key reads through whichever leaf holds it: the shredded
    /// `o.x`, the residual of `o` for the unshredded `o.y`, and null for `o.z`
    /// when no row keeps a residual under `o`, so Arrow reports it missing.
    /// The predicate is pushed into the hot scan and keeps exactly its rows.
    ///
    /// # Panics
    ///
    /// Panics when a read fails or a nested filter returns other than its
    /// exact rows.
    #[tokio::test]
    async fn nested_variant_keys_filter_through_shredded_and_residual_leaves() {
        let mixed = parquet_table(
            &write_groups(&[&[
                r#"{"o":{"x":1,"y":"p"}}"#,
                r#"{"o":{"x":2}}"#,
                r#"{"o":{"x":3,"y":"q"}}"#,
            ]]),
            groups_schema(),
        );
        let typed_only = parquet_table(
            &write_groups(&[&[r#"{"o":{"x":1}}"#, r#"{"o":{"x":2}}"#]]),
            groups_schema(),
        );
        for (table, key, text, ids) in [
            (&mixed, "x", "2", vec![2_i64]),
            (&mixed, "y", "q", vec![3]),
            (&typed_only, "z", "q", vec![]),
        ] {
            let filter = format!("v -> 'o' ->> '{key}' = '{text}'");
            assert_eq!(table.ids(&filter, true).await, ids, "{filter}");
        }
    }

    /// A key shredded in one file and residual in another reads identically:
    /// for top-level and nested keys, typed and type-mismatched values, and
    /// keys no file shredded, every filter and projection over the shredded
    /// file returns exactly what the all-residual file returns, and an absent
    /// key reads null and matches nothing instead of failing.
    ///
    /// # Panics
    ///
    /// Panics when a read fails or the shredded and residual reads differ.
    #[tokio::test]
    async fn shredded_and_residual_files_read_identically() {
        let documents: &[&str] = &[
            r#"{"a":1,"o":{"x":1,"y":"p"}}"#,
            r#"{"a":2,"o":{"x":2}}"#,
            r#"{"a":"2","o":{"x":"2","y":"q"}}"#,
            r#"{"b":true}"#,
        ];
        let shredded = parquet_table(&write_groups(&[documents]), groups_schema());
        let residual = parquet_table(&write_groups_with_a(&[documents], None), groups_schema());
        let projection = "SELECT v ->> 'a', v -> 'o' ->> 'x', v -> 'o' ->> 'y', \
                          v ->> 'zz', v -> 'o' ->> 'z' FROM t ORDER BY id";
        let projected = residual.sql(projection).await;
        assert_eq!(shredded.sql(projection).await, projected);
        assert_eq!(
            projected.column(3).as_string::<i32>(),
            &StringArray::from(vec![None::<&str>; 4])
        );
        for (filter, ids) in [
            ("CAST(v ->> 'a' AS BIGINT) = 2", vec![2_i64, 3]),
            ("v ->> 'a' = '2'", vec![2, 3]),
            ("CAST(v -> 'o' ->> 'x' AS BIGINT) = 2", vec![2, 3]),
            ("v -> 'o' ->> 'y' = 'q'", vec![3]),
            ("v ->> 'zz' = 'x'", vec![]),
            ("CAST(v -> 'o' ->> 'z' AS BIGINT) = 1", vec![]),
        ] {
            for table in [&shredded, &residual] {
                let batch = table
                    .sql(&format!("SELECT id FROM t WHERE {filter} ORDER BY id"))
                    .await;
                assert_eq!(int64s(&batch), ids, "{filter}");
            }
        }
    }

    /// Typed Variant statistics prune a row group only when its residual is
    /// all null and the comparison fits the shredded type: the group holding
    /// a residual `"10"` is always read and its row still matches, an
    /// all-typed group outside the literal is skipped whether `a` is shredded
    /// as `Int64` or narrowed to `Int16` or `Int8`, a `Utf8` comparison
    /// against an integer shredding prunes nothing, a `BIGINT` literal
    /// outside an `Int8` leaf's range prunes every all-typed group and matches
    /// nothing, and
    /// the hot scan returns identical rows with statistics pruning on and off.
    ///
    /// # Panics
    ///
    /// Panics when a group is pruned or kept against the rule above, or when
    /// pruned and unpruned reads differ.
    #[tokio::test]
    async fn typed_variant_statistics_prune_only_with_all_null_residuals() {
        for a_type in [DataType::Int64, DataType::Int16, DataType::Int8] {
            typed_statistics_prune_at(&a_type).await;
        }
    }

    /// Runs the typed-statistics cases of
    /// [`typed_variant_statistics_prune_only_with_all_null_residuals`] with
    /// `a` shredded as `a_type`.
    ///
    /// # Panics
    ///
    /// Panics when a group is pruned or kept against that test's rule, or
    /// when pruned and unpruned reads differ.
    async fn typed_statistics_prune_at(a_type: &DataType) {
        let published = write_groups_with_a(
            &[
                &[r#"{"a":1}"#, r#"{"a":2}"#],
                &[r#"{"a":10}"#, r#"{"a":"10"}"#],
                &[r#"{"a":20}"#, r#"{"a":21}"#],
            ],
            Some(a_type),
        );
        let table = parquet_table(&published, groups_schema());
        let text = || text_at("a");
        let number = || {
            Expr::Cast(datafusion::logical_expr::expr::Cast::new(
                Box::new(text()),
                DataType::Int64,
            ))
        };
        for (filter, sql, retained, ids) in [
            (
                number().eq(lit(2_i64)),
                "CAST(v ->> 'a' AS BIGINT) = 2",
                vec![0, 1],
                vec![2],
            ),
            (
                number().eq(lit(10_i64)),
                "CAST(v ->> 'a' AS BIGINT) = 10",
                vec![1],
                vec![3, 4],
            ),
            (
                text().eq(lit("2")),
                "v ->> 'a' = '2'",
                vec![0, 1, 2],
                vec![2],
            ),
            (
                number().eq(lit(1_000_i64)),
                "CAST(v ->> 'a' AS BIGINT) = 1000",
                vec![1],
                vec![],
            ),
        ] {
            assert_eq!(
                plan(&published, &[("id", col("id"))], Some(&filter))
                    .select_row_groups(vec![0, 1, 2]),
                retained,
                "{filter} at {a_type}"
            );
            for pruning in [true, false] {
                assert_eq!(
                    table.ids(sql, pruning).await,
                    ids,
                    "{filter} at {a_type} pruning={pruning}"
                );
            }
        }
    }

    /// A staged run and a published object holding the same rows answer the
    /// same requirements alike: the follower's staged leaf (the
    /// requirements' filter and outputs over the staged Vortex scan) and the
    /// warehouse scan an Oracle session plans for the equivalent SQL return
    /// the same rows for the shredded and unshredded file, including the
    /// residual `"str"` stored under the integer-shredded `a`, a list path's
    /// key, and a filter-only read's row count with zero output columns, as a
    /// COUNT reads it. Both read through the same Vortex source, so they
    /// decode the same leaves by construction.
    ///
    /// # Panics
    ///
    /// Panics when the staged and warehouse reads return different rows.
    #[tokio::test]
    async fn staged_and_warehouse_variant_requirements_return_the_same_rows() {
        let index_k = || {
            datafusion::functions_variant::VARIANT_GET_TEXT.call(vec![
                datafusion::functions::core::expr_fn::get_field(
                    datafusion::functions_nested::expr_fn::array_element(col("events"), lit(1_i64)),
                    "attributes",
                ),
                lit("k"),
            ])
        };
        let cases = [
            (
                "SELECT v ->> 'a' AS a FROM t",
                vec![("a", text_at("a"))],
                None,
            ),
            (
                "SELECT id FROM t WHERE v ->> 'a' = 'str'",
                vec![("id", col("id"))],
                Some(text_at("a").eq(lit("str"))),
            ),
            (
                "SELECT 1 AS one FROM t WHERE v ->> 'a' = '2'",
                Vec::new(),
                Some(text_at("a").eq(lit("2"))),
            ),
            (
                "SELECT events[1]['attributes'] ->> 'k' AS k FROM t",
                vec![("k", index_k())],
                None,
            ),
        ];
        let sealed = |shredded: bool| {
            Bytes::from(crate::vortex::tests::write_sealed(
                &fixture_batch(shredded),
                &[],
                *FIXTURE_TENANT,
            ))
        };
        let shredded = sealed(true);
        let unshredded = sealed(false);
        let schema = logical_schema();
        for (sql, outputs, filter) in cases {
            let requirements = crate::scribe::memtable::ReadRequirements {
                filter: filter.as_ref().map(physical),
                outputs: ProjectionExprs::new(
                    outputs
                        .iter()
                        .map(|(name, expr)| ProjectionExpr::new(physical(expr), *name)),
                ),
            };
            for published in [&shredded, &unshredded] {
                let root = tempfile::tempdir().expect("staged root");
                let run = root.path().join("run.vortex");
                std::fs::write(&run, published).expect("staged run");
                let table = HotTable::new_vortex(published, Arc::clone(&schema));
                let staged = super::super::follower::staged_scan(
                    vec![HotFileSource {
                        location: run.to_str().expect("UTF-8 path").to_owned(),
                        size_bytes: published.len(),
                        row_count: None,
                        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                        ),
                    }],
                    None,
                    None,
                    *FIXTURE_TENANT,
                    &schema,
                    Some(&requirements),
                    table.context().state().config().options(),
                )
                .expect("staged leaf plans");
                let staged_rows = table.run(staged).await;
                let warehouse = table.sql(sql).await;
                if outputs.is_empty() {
                    assert!(staged_rows.iter().all(|batch| batch.num_columns() == 0));
                    let rows: usize = staged_rows.iter().map(RecordBatch::num_rows).sum();
                    assert_eq!(rows, warehouse.num_rows(), "{sql}");
                    assert_eq!(rows, 1, "{sql}");
                } else {
                    let staged_rows =
                        arrow::compute::concat_batches(&staged_rows[0].schema(), &staged_rows)
                            .expect("concat");
                    assert_eq!(staged_rows.columns(), warehouse.columns(), "{sql}");
                }
            }
        }
    }

    /// The fixture rows as a sealed Vortex object for the fixture tenant.
    fn vortex_fixture(shredded: bool) -> Bytes {
        Bytes::from(crate::vortex::tests::write_sealed(
            &fixture_batch(shredded),
            &[],
            *FIXTURE_TENANT,
        ))
    }

    /// A Vortex hot leaf returns exactly what the Parquet hot leaf returns for
    /// the same rows, shredded or not: struct fields and a null struct,
    /// Variant keys across shredded, residual, mistyped and absent values,
    /// whole Variants, span-shaped lists of Variants, and a pushed Variant
    /// predicate.
    #[tokio::test]
    async fn vortex_hot_scan_reads_exactly_what_parquet_reads() {
        for shredded in [true, false] {
            let parquet = parquet_table(&write_file(shredded), logical_schema());
            let vortex = HotTable::new_vortex(&vortex_fixture(shredded), logical_schema());
            for sql in [
                "SELECT s['a'] AS s_a, s['b'] AS s_b, v ->> 'a' AS v_a, v ->> 'b' AS v_b, \
                 v ->> 'c' AS v_c FROM t ORDER BY id",
                "SELECT id, s FROM t ORDER BY id",
                "SELECT id FROM t WHERE v ->> 'a' = '2' ORDER BY id",
            ] {
                let expected = parquet.sql(sql).await;
                let read = vortex.sql(sql).await;
                assert_eq!(
                    read.columns(),
                    expected.columns(),
                    "{sql}, shredded {shredded}"
                );
            }
            assert_eq!(
                json_rows(
                    vortex
                        .sql("SELECT v FROM t ORDER BY id")
                        .await
                        .column(0)
                        .as_ref()
                ),
                [
                    json!({"a": 1, "b": "x"}),
                    json!({"a": 2, "c": true}),
                    json!({"a": "str"}),
                    Value::Null,
                ],
                "shredded {shredded}"
            );
            let events = "SELECT id, events FROM t ORDER BY id";
            let (read, expected) = (vortex.sql(events).await, parquet.sql(events).await);
            assert_eq!(read.num_rows(), expected.num_rows());
            let attributes = |batch: &RecordBatch| {
                let lists = batch.column(1).as_list::<i32>();
                (0..lists.len())
                    .map(|row| {
                        (!lists.is_null(row)).then(|| {
                            let element = lists.value(row);
                            let element = element.as_struct();
                            (
                                texts(
                                    &RecordBatch::from(element.clone())
                                        .project(&[0])
                                        .expect("name"),
                                ),
                                json_rows(element.column(1).as_ref()),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                attributes(&read),
                attributes(&expected),
                "shredded {shredded}"
            );
        }
    }

    /// A table that renamed a column and added a nullable one reads a Vortex
    /// object by field ID exactly as it reads the Parquet object: the renamed
    /// column keeps its values and the added one reads null.
    #[tokio::test]
    async fn vortex_hot_scan_resolves_renames_and_additions_by_field_id() {
        let with_id = |field: &Field, name: &str, id: &str| {
            Field::new(name, field.data_type().clone(), field.is_nullable()).with_metadata(
                std::collections::HashMap::from([(
                    crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                    id.to_owned(),
                )]),
            )
        };
        let logical = logical_schema();
        let evolved = Arc::new(Schema::new(vec![
            with_id(logical.field(0), "ident", "1"),
            with_id(&Field::new("added", DataType::Utf8, true), "added", "99"),
        ]));
        let sql = "SELECT ident, added FROM t ORDER BY ident";
        let read = HotTable::new_vortex(&vortex_fixture(true), Arc::clone(&evolved))
            .sql(sql)
            .await;
        let expected = parquet_table(&write_file(true), evolved).sql(sql).await;
        assert_eq!(read.columns(), expected.columns());
        assert_eq!(
            read.column(0).as_primitive::<Int64Type>().values().to_vec(),
            [1, 2, 3, 4]
        );
        assert_eq!(read.column(1).null_count(), 4);
    }
}
