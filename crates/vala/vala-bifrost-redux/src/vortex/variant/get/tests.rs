// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::error::Error;
use std::sync::Arc;

use arrow::array::{ArrayRef as ArrowArrayRef, RecordBatch, StringArray};
use arrow::util::pretty::pretty_format_batches;
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use datafusion::common::ScalarValue;
use datafusion::common::config::ConfigOptions;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::functions_variant::get::VariantGet;
use datafusion::logical_expr::{Expr, ScalarUDF, col, lit};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_plan::{collect, expressions as df_expr};
use datafusion::prelude::SessionContext;
use object_store::ObjectStoreExt;
use object_store::memory::InMemory;
use object_store::path::Path;
use vortex::VortexSessionDefault;
use vortex::array::arrays::ConstantArray;
use vortex::array::builtins::ArrayBuiltins;
use vortex::array::{Canonical, IntoArray, VortexSessionExecute};
use vortex::arrow::ArrowSessionExt;
use vortex::expr::ArrayExprExt;
use vortex::session::VortexSession;
use vortex_datafusion::{VortexFormat, VortexTableOptions};

use super::expression_converter;
use crate::oracle::vortex_scan::tests::{LoggedStore, ReadLog, overlaps, payload_ranges};
use crate::vortex::edition::initialize;
use crate::vortex::test_session::assert_arrays_eq;

type TestResult = Result<(), Box<dyn Error>>;

/// A session that knows the Wyrd layouts and [`super::WyrdVariantGet`].
fn session() -> Result<VortexSession, Box<dyn Error>> {
    let session = VortexSession::default();
    initialize(&session)?;
    Ok(session)
}

/// A Variant column of objects, arrays, scalars, a Variant null and a SQL null row, unshredded or
/// shredded on `a.b` and `s`.
fn variant_batch(shredded: bool) -> Result<RecordBatch, Box<dyn Error>> {
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(
            r#"{"a": {"b": 1}, "a.b": "dot", "": "empty", "arr": [10, "x", {"k": true}], "s": "hi", "n": null}"#,
        ),
        Some(r#"{"a": {"b": "two"}, "arr": [], "s": 5}"#),
        None,
        Some(r#""scalar""#),
        Some(r#"{"a": null, "arr": [1.5, null], "s": {"nested": [1, 2]}}"#),
    ]));
    let mut variant = parquet_variant_compute::json_to_variant(&json)?;
    if shredded {
        let shredding = DataType::Struct(
            vec![
                Field::new(
                    "a",
                    DataType::Struct(vec![Field::new("b", DataType::Int64, true)].into()),
                    true,
                ),
                Field::new("s", DataType::Utf8, true),
            ]
            .into(),
        );
        variant = parquet_variant_compute::shred_variant(&variant, &shredding)?;
    }
    let field = variant.field("v");
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(vec![field])),
        vec![ArrowArrayRef::from(variant)],
    )?)
}

/// `variant_get` (`text` false) or `variant_get_text` over column `v` and `path`.
fn variant_get_expr(
    text: bool,
    path: Vec<Arc<dyn PhysicalExpr>>,
    schema: &Schema,
) -> Result<Arc<dyn PhysicalExpr>, Box<dyn Error>> {
    let mut args: Vec<Arc<dyn PhysicalExpr>> = vec![Arc::new(df_expr::Column::new("v", 0))];
    args.extend(path);
    Ok(Arc::new(ScalarFunctionExpr::try_new(
        Arc::new(ScalarUDF::from(VariantGet::new(text))),
        args,
        schema,
        Arc::new(ConfigOptions::default()),
    )?))
}

/// Converts `expr` with the Bifrost converter, then evaluates it in Vortex over `batch`, whole
/// and as one constant row at a time, and asserts each result equals DataFusion's, or that both
/// fail.
fn assert_converted_matches(expr: &Arc<dyn PhysicalExpr>, batch: &RecordBatch) -> TestResult {
    let session = session()?;
    let converted = expression_converter(&session)
        .try_convert(expr, &batch.schema())?
        .ok_or_else(|| format!("expected native conversion for {expr}"))?;
    for constant in [false, true] {
        let batches = if constant {
            (0..batch.num_rows())
                .map(|row| batch.slice(row, 1))
                .collect()
        } else {
            vec![batch.clone()]
        };
        for batch in batches {
            let mut ctx = session.create_execution_ctx();
            let mut input = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())?;
            if constant {
                input = ConstantArray::new(input.execute_scalar(0, &mut ctx)?, 1).into_array();
            }
            let actual = input
                .apply(&converted)?
                .execute::<Canonical>(&mut ctx)
                .map(IntoArray::into_array);
            let expected = expr
                .evaluate(&batch)
                .and_then(|value| value.into_array(batch.num_rows()));
            match (actual, expected) {
                (Ok(actual), Ok(expected)) => {
                    let expected = session
                        .arrow()
                        .from_arrow_array(expected, expr.return_field(&batch.schema())?.as_ref())?;
                    let (actual_dtype, expected_dtype) =
                        (actual.dtype().as_nullable(), expected.dtype().as_nullable());
                    assert_arrays_eq(
                        &actual.cast(actual_dtype)?,
                        &expected.cast(expected_dtype)?,
                        &mut ctx,
                    );
                }
                (Err(_), Err(_)) => {}
                (actual, expected) => {
                    return Err(format!(
                        "evaluation mismatch for {expr}: Vortex {actual:?}, DataFusion {expected:?}"
                    )
                    .into());
                }
            }
        }
    }
    Ok(())
}

/// `variant_get` and `variant_get_text` over a literal path run in Vortex and return what
/// DataFusion returns, for shredded and unshredded storage, literal dotted and empty keys,
/// indexes, missing steps, Variant nulls and null rows.
#[test]
fn test_variant_get_matches_datafusion() -> TestResult {
    let paths: [(&str, Vec<ScalarValue>); 12] = [
        ("nested_key", vec!["a".into(), "b".into()]),
        ("dotted_key", vec!["a.b".into()]),
        ("empty_key", vec!["".into()]),
        ("shredded_leaf", vec!["s".into()]),
        ("object", vec!["a".into()]),
        ("array", vec!["arr".into()]),
        ("index", vec!["arr".into(), ScalarValue::Int64(Some(1))]),
        (
            "index_then_key",
            vec!["arr".into(), ScalarValue::Int32(Some(2)), "k".into()],
        ),
        (
            "negative_index",
            vec!["arr".into(), ScalarValue::Int64(Some(-1))],
        ),
        (
            "out_of_range_index",
            vec!["arr".into(), ScalarValue::Int64(Some(9))],
        ),
        ("missing_key", vec!["missing".into()]),
        ("variant_null", vec!["n".into()]),
    ];
    let mut cases = 0;
    for (name, path) in paths {
        for text in [false, true] {
            for shredded in [false, true] {
                let batch = variant_batch(shredded)?;
                let literals = path
                    .iter()
                    .map(|step| {
                        Arc::new(df_expr::Literal::new(step.clone())) as Arc<dyn PhysicalExpr>
                    })
                    .collect();
                let expr = variant_get_expr(text, literals, &batch.schema())?;
                assert_converted_matches(&expr, &batch).map_err(|error| {
                    format!("case {name}, text {text}, shredded {shredded}: {error}")
                })?;
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 48);
    Ok(())
}

/// A path DataFusion must resolve row by row, or one with a SQL null step, stays in DataFusion.
#[test]
fn test_variant_get_with_non_literal_path_is_not_converted() -> TestResult {
    let batch = variant_batch(false)?;
    let mut fields = batch.schema().fields().to_vec();
    fields.push(Arc::new(Field::new("key", DataType::Utf8, true)));
    let schema = Schema::new(fields);
    let session = session()?;
    let converter = expression_converter(&session);
    let paths: [(&str, Vec<Arc<dyn PhysicalExpr>>); 2] = [
        (
            "null_key",
            vec![Arc::new(df_expr::Literal::new(ScalarValue::Utf8(None)))],
        ),
        (
            "column_key",
            vec![
                Arc::new(df_expr::Literal::new(ScalarValue::from("a"))),
                Arc::new(df_expr::Column::new("key", 1)),
            ],
        ),
    ];
    for (name, path) in paths {
        for text in [false, true] {
            let expr = variant_get_expr(text, path.clone(), &schema)?;
            assert_eq!(
                converter.try_convert(&expr, &schema)?,
                None,
                "case {name}, text {text}"
            );
        }
    }
    Ok(())
}

fn variant_get(text: bool, path: Vec<Expr>) -> Expr {
    let mut args = vec![col("v")];
    args.extend(path);
    ScalarUDF::from(VariantGet::new(text)).call(args)
}

/// Projected and filtered `variant_get` and `variant_get_text` calls over a file the Bifrost
/// writer wrote return DataFusion's own rows with projection pushdown off and on, and the filter
/// runs in the Vortex scan.
#[tokio::test]
async fn test_variant_get_query_matches_datafusion() -> TestResult {
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"a": {"b": 1}, "a.b": "dot", "arr": [10, "x"], "s": "hi", "n": null}"#),
        Some(r#"{"a": {"b": "two"}, "arr": [], "s": 5}"#),
        None,
        Some(r#"{"a": null, "arr": [1.5, null], "s": "hi"}"#),
    ]));
    let variant = parquet_variant_compute::json_to_variant(&json)?;
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![variant.field("v")])),
        vec![ArrowArrayRef::from(variant)],
    )?;
    let bytes = crate::vortex::tests::write_sealed(&batch, &[], wyrd_spec::DataTenantId::new_v7());

    for projection_pushdown in [false, true] {
        let store = Arc::new(InMemory::new());
        store
            .put(
                &Path::from("files/variant.vortex"),
                Bytes::from(bytes.clone()).into(),
            )
            .await?;
        let ctx = SessionContext::new();
        let url = ListingTableUrl::parse("memory:///files/")?;
        ctx.runtime_env()
            .register_object_store(url.object_store().as_ref(), store);
        let session = session()?;
        let mut options = VortexTableOptions::default();
        options.projection_pushdown = projection_pushdown;
        let format = VortexFormat::new_with_options(session.clone(), options)
            .with_expression_converter(expression_converter(&session));
        let config = ListingTableConfig::new(url)
            .with_listing_options(
                ListingOptions::new(Arc::new(format)).with_file_extension("vortex"),
            )
            .with_schema(batch.schema());
        let provider = Arc::new(ListingTable::try_new(config)?);

        let projection = vec![
            variant_get(true, vec![lit("a"), lit("b")]).alias("ab"),
            variant_get(true, vec![lit("a.b")]).alias("dotted"),
            variant_get(true, vec![lit("arr"), lit(1i64)]).alias("second"),
            variant_get(false, vec![lit("n")]).alias("n"),
        ];
        let filter = variant_get(true, vec![lit("s")]).eq(lit("hi"));
        let plan = ctx
            .read_table(provider)?
            .filter(filter.clone())?
            .select(projection.clone())?
            .create_physical_plan()
            .await?;
        let vortex = collect(Arc::clone(&plan), ctx.task_ctx()).await?;
        let expected = ctx
            .read_batch(batch.clone())?
            .filter(filter)?
            .select(projection)?
            .collect()
            .await?;

        assert_eq!(
            pretty_format_batches(&vortex)?.to_string(),
            pretty_format_batches(&expected)?.to_string(),
            "projection pushdown {projection_pushdown}"
        );
        assert!(
            crate::vortex::tests::filter_in_vortex_scan(plan.as_ref()),
            "the variant_get filter runs in the Vortex scan"
        );
    }
    Ok(())
}

/// A projected `variant_get_text` of one shredded key runs natively when projection pushdown is
/// on: the scan reads that key's typed leaf and neither its shredded sibling nor the residual
/// `value`, which a scan that projects the whole Variant reads.
#[tokio::test]
async fn test_variant_get_projection_reads_only_the_selected_shredded_key() -> TestResult {
    let rows = 50_000_i64;
    let hash = |row: i64, salt: u8| {
        hex::encode(blake3::hash(&[&row.to_le_bytes()[..], &[salt]].concat()).as_bytes())
    };
    let json: ArrowArrayRef = Arc::new(StringArray::from_iter_values((0..rows).map(|row| {
        format!(
            r#"{{"a":{row},"b":"{}","c":"{}"}}"#,
            hash(row, 0),
            hash(row, 1)
        )
    })));
    let shredding = DataType::Struct(
        vec![
            Field::new("a", DataType::Int64, true),
            Field::new("b", DataType::Utf8, true),
        ]
        .into(),
    );
    let variant = parquet_variant_compute::shred_variant(
        &parquet_variant_compute::json_to_variant(&json)?,
        &shredding,
    )?;
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![variant.field("v")])),
        vec![ArrowArrayRef::from(variant)],
    )?;
    let file = Bytes::from(crate::vortex::tests::write_sealed(
        &batch,
        &[],
        wyrd_spec::DataTenantId::new_v7(),
    ));
    let own = payload_ranges(&file, &["v", "typed_value", "a"]);
    let sibling = payload_ranges(&file, &["v", "typed_value", "b"]);
    let residual = payload_ranges(&file, &["v", "value"]);
    assert!(
        !own.is_empty() && !sibling.is_empty() && !residual.is_empty(),
        "every storage path precedes the footer"
    );

    for projection_pushdown in [false, true] {
        let log = Arc::new(ReadLog::default());
        let store = Arc::new(LoggedStore {
            inner: Arc::new(InMemory::new()),
            log: Arc::clone(&log),
        });
        store
            .put(&Path::from("files/variant.vortex"), file.clone().into())
            .await?;
        let ctx = SessionContext::new();
        let url = ListingTableUrl::parse("memory:///files/")?;
        ctx.runtime_env()
            .register_object_store(url.object_store().as_ref(), store);
        let session = session()?;
        let mut options = VortexTableOptions::default();
        options.projection_pushdown = projection_pushdown;
        let format = VortexFormat::new_with_options(session.clone(), options)
            .with_expression_converter(expression_converter(&session));
        let config = ListingTableConfig::new(url)
            .with_listing_options(
                ListingOptions::new(Arc::new(format)).with_file_extension("vortex"),
            )
            .with_schema(batch.schema());
        let provider = Arc::new(ListingTable::try_new(config)?);
        let projection = vec![variant_get(true, vec![lit("a")]).alias("a")];

        let vortex = ctx
            .read_table(provider)?
            .select(projection.clone())?
            .collect()
            .await?;
        let expected = ctx
            .read_batch(batch.clone())?
            .select(projection)?
            .collect()
            .await?;
        assert_eq!(
            pretty_format_batches(&vortex)?.to_string(),
            pretty_format_batches(&expected)?.to_string(),
            "projection pushdown {projection_pushdown}"
        );
        let reads = log.ranges(file.len() as u64);
        assert!(overlaps(&reads, &own), "the key's own leaf is read");
        assert_eq!(
            (overlaps(&reads, &sibling), overlaps(&reads, &residual)),
            (!projection_pushdown, !projection_pushdown),
            "projection pushdown {projection_pushdown}: whether the sibling leaf and the residual \
             are read"
        );
    }
    Ok(())
}

/// Builds `rows` Variant rows shredded on `region` (whose path-local residual is all-null),
/// mixed-type `mixed`, and `sibling`, with a 64-byte-hash long-tail `custom.tag`, a nested
/// `arr`, absent keys, and periodic SQL `NULL` rows.
///
/// # Errors
/// Returns the Arrow error when the JSON cannot be parsed or shredded into a batch.
fn all_null_residual_batch(rows: i64) -> Result<RecordBatch, Box<dyn Error>> {
    let hash = |row: i64, salt: u8| {
        hex::encode(blake3::hash(&[&row.to_le_bytes()[..], &[salt]].concat()).as_bytes())
    };
    let json: ArrowArrayRef = Arc::new(StringArray::from((0..rows).map(|row| {
        if row % 10_000 == 0 {
            return None;
        }
        let region = match row % 4 {
            0 => r#""us-east-1""#,
            1 => r#""eu-west-1""#,
            2 => r#""us-west-2""#,
            _ => "",
        };
        let region_field = if region.is_empty() {
            String::new()
        } else {
            format!(r#""region":{region},"#)
        };
        let mixed = match row % 5 {
            0 => r#""mixed":null"#.to_owned(),
            1 => r#""mixed":"text""#.to_owned(),
            _ => format!(r#""mixed":{row}"#),
        };
        Some(format!(
            r#"{{{region_field}{mixed},"sibling":"{}","custom.tag":"{}","arr":[1,{{"k":{row}}}]}}"#,
            hash(row, 0),
            hash(row, 1),
        ))
    }).collect::<Vec<_>>()));
    let shredding = DataType::Struct(
        vec![
            Field::new("region", DataType::Utf8, true),
            Field::new("mixed", DataType::Int64, true),
            Field::new("sibling", DataType::Utf8, true),
        ]
        .into(),
    );
    let variant = parquet_variant_compute::shred_variant(
        &parquet_variant_compute::json_to_variant(&json)?,
        &shredding,
    )?;
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![variant.field("v")])),
        vec![ArrowArrayRef::from(variant)],
    )?;
    Ok(batch)
}

/// Runs `filter` and `projection` over the sealed `file` through a projection-pushdown Vortex
/// listing table, asserts the result matches DataFusion over `batch`, and returns the byte
/// ranges the scan read.
///
/// # Errors
/// Returns the object-store, DataFusion, or Vortex error from registering or querying the table.
///
/// # Panics
/// Panics when the Vortex result differs from DataFusion's.
async fn logged_query_matches_datafusion(
    file: &Bytes,
    batch: &RecordBatch,
    filter: Expr,
    projection: Vec<Expr>,
) -> Result<Vec<std::ops::Range<u64>>, Box<dyn Error>> {
    let log = Arc::new(ReadLog::default());
    let store = Arc::new(LoggedStore {
        inner: Arc::new(InMemory::new()),
        log: Arc::clone(&log),
    });
    store
        .put(&Path::from("files/variant.vortex"), file.clone().into())
        .await?;
    let ctx = SessionContext::new();
    let url = ListingTableUrl::parse("memory:///files/")?;
    ctx.runtime_env()
        .register_object_store(url.object_store().as_ref(), store);
    let session = session()?;
    let mut options = VortexTableOptions::default();
    options.projection_pushdown = true;
    let format = VortexFormat::new_with_options(session.clone(), options)
        .with_expression_converter(expression_converter(&session));
    let config = ListingTableConfig::new(url)
        .with_listing_options(ListingOptions::new(Arc::new(format)).with_file_extension("vortex"))
        .with_schema(batch.schema());
    let provider = Arc::new(ListingTable::try_new(config)?);

    let vortex = ctx
        .read_table(provider)?
        .filter(filter.clone())?
        .select(projection.clone())?
        .collect()
        .await?;
    let expected = ctx
        .read_batch(batch.clone())?
        .filter(filter)?
        .select(projection)?
        .collect()
        .await?;
    assert_eq!(
        pretty_format_batches(&vortex)?.to_string(),
        pretty_format_batches(&expected)?.to_string(),
    );
    Ok(log.ranges(file.len() as u64))
}

/// For a shredded key whose path-local residual `value` is all-null (`region`), both
/// `attributes ->> 'region' = 'us-east-1'` and `attributes -> 'region' IS NOT NULL` skip
/// `metadata`, root residual `value`, and sibling shredded leaves completely, while mixed-type,
/// long-tail `custom.*`, JSON `null`, SQL `NULL`, absent-key, and nested list queries match
/// DataFusion exactly.
#[tokio::test]
async fn test_all_null_residual_skips_metadata_and_matches_datafusion() -> TestResult {
    // Use 50_000 rows with 64-byte hashes in `custom.tag` so the root residual `value` exceeds
    // object_store's range-coalescing gap between `validity` and `typed_value.region`.
    let rows = 50_000_i64;
    let batch = all_null_residual_batch(rows)?;
    let file = Bytes::from(crate::vortex::tests::write_sealed(
        &batch,
        &[],
        wyrd_spec::DataTenantId::new_v7(),
    ));
    let metadata_ranges = payload_ranges(&file, &["v", "metadata"]);
    let root_value_ranges = payload_ranges(&file, &["v", "value"]);
    let region_typed_ranges = payload_ranges(&file, &["v", "typed_value", "region", "typed_value"]);
    let sibling_ranges = payload_ranges(&file, &["v", "typed_value", "sibling"]);
    assert!(
        !metadata_ranges.is_empty()
            && !root_value_ranges.is_empty()
            && !region_typed_ranges.is_empty()
            && !sibling_ranges.is_empty(),
        "every storage path precedes the footer"
    );

    let run_query = |filter: Expr, projection: Vec<Expr>| {
        logged_query_matches_datafusion(&file, &batch, filter, projection)
    };

    // 1. Shredded all-null-residual equality filter + text projection skips metadata, root value,
    //    and sibling leaves completely.
    let reads = run_query(
        variant_get(true, vec![lit("region")]).eq(lit("us-east-1")),
        vec![variant_get(true, vec![lit("region")]).alias("region")],
    )
    .await?;
    assert!(
        overlaps(&reads, &region_typed_ranges),
        "reads region typed_value"
    );
    assert!(
        !overlaps(&reads, &metadata_ranges),
        "all-null residual path must skip metadata"
    );
    assert!(
        !overlaps(&reads, &root_value_ranges),
        "all-null residual path must skip root residual value"
    );
    assert!(
        !overlaps(&reads, &sibling_ranges),
        "all-null residual path must skip sibling typed leaves"
    );

    // 2. Shredded all-null-residual `variant_get IS NOT NULL` skips metadata, root value, and
    //    sibling leaves completely.
    let reads = run_query(
        variant_get(false, vec![lit("region")]).is_not_null(),
        vec![variant_get(true, vec![lit("region")]).alias("region")],
    )
    .await?;
    assert!(
        overlaps(&reads, &region_typed_ranges),
        "reads region typed_value"
    );
    assert!(
        !overlaps(&reads, &metadata_ranges),
        "variant_get IS NOT NULL with all-null residual must skip metadata"
    );
    assert!(
        !overlaps(&reads, &root_value_ranges),
        "variant_get IS NOT NULL with all-null residual must skip root residual value"
    );
    assert!(
        !overlaps(&reads, &sibling_ranges),
        "variant_get IS NOT NULL with all-null residual must skip sibling typed leaves"
    );

    // 3. Mixed-type + JSON null (`mixed`), long-tail (`custom.tag`), and nested list (`arr[1].k`)
    //    match DataFusion reference exactly.
    let _ = run_query(
        variant_get(false, vec![lit("mixed")]).is_not_null(),
        vec![
            variant_get(true, vec![lit("mixed")]).alias("mixed_text"),
            variant_get(true, vec![lit("custom.tag")]).alias("custom_tag"),
            variant_get(true, vec![lit("arr"), lit(1i64), lit("k")]).alias("arr_k"),
        ],
    )
    .await?;
    let _ = run_query(
        variant_get(true, vec![lit("mixed")]).is_not_null(),
        vec![variant_get(true, vec![lit("mixed")]).alias("mixed_text")],
    )
    .await?;
    Ok(())
}
