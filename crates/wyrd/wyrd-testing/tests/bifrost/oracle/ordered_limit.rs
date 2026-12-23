//! Oracle journeys — Journey 3.6 ordered row Top-K (Option-A per-part/per-granule
//! ZoneWalk with late payload gather, overlapping sorted parts, `LIMIT 0`, and
//! null order) and unordered grouped LIMIT completion.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::sync::Arc;

use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::catalog::{TableRef, TenantTableBinding};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::oracle::inspect_persisted_vortex_dict_values;
use futures_util::TryStreamExt as _;
use wyrd_client::WyrdClient;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::vala::api::{
    BifrostQueryRequest, NullOrderWire, QueryClass, SortDirectionWire, SortKeyWire,
};
use wyrd_testing::bifrost::telemetry::{BifrostMetricKind, BifrostTelemetryDelta};
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

use crate::analytical_activation::{COORDINATOR, PEER_FOLLOWERS, PEER_SCRIBE};
use crate::support::*;

/// Pinned REQ-011 work-diagnostic counter name for payload rows gathered after
/// ordered Top-K locator admission (including any locators needed for OFFSET).
const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// Pinned REQ-011 work-diagnostic counter name for candidate groups locked and
/// completed across all contributing spans/files under unordered grouped LIMIT.
const UNORDERED_LIMIT_LOCKED_GROUPS_METRIC: &str = "unordered_limit_locked_groups";

/// Schema for Journey 3.6 ordered Top-K and grouped LIMIT tables:
/// `(event_time, key, secondary, id, keep)`.
fn ordered_limit_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            EVENT_TIME,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("key", DataType::Utf8, true),
        Field::new("secondary", DataType::Int64, true),
        Field::new("id", DataType::Int64, false),
        Field::new("keep", DataType::Boolean, false),
    ]))
}

/// Encodes one deterministic JSON row for [`ordered_limit_schema`] at an
/// explicit `event_time` timestamp (controlling its hourly partition).
fn ordered_limit_row_at(
    event_time: &str,
    key: Option<&str>,
    secondary: Option<i64>,
    id: i64,
    keep: bool,
) -> Vec<u8> {
    serde_json::json!({
        "event_time": event_time,
        "key": key,
        "secondary": secondary,
        "id": id,
        "keep": keep,
    })
    .to_string()
    .into_bytes()
}

/// Encodes one deterministic JSON row for [`ordered_limit_schema`] in the
/// default `"2026-10-06T00:00:01Z"` hour partition.
fn ordered_limit_row(key: Option<&str>, secondary: Option<i64>, id: i64, keep: bool) -> Vec<u8> {
    ordered_limit_row_at("2026-10-06T00:00:01Z", key, secondary, id, keep)
}

/// Registers one tenant-owned table with [`ordered_limit_schema`] and leading
/// `key ASC NULLS LAST` sort layout.
///
/// # Errors
///
/// Returns the catalog error when registration fails.
async fn register_sorted_ordered_limit_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let fields = ordered_limit_schema()
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    let layout = timed_layout_with(
        vec![SortKeyWire {
            column: "key".to_owned(),
            direction: SortDirectionWire::Asc,
            null_order: NullOrderWire::Last,
        }],
        Vec::new(),
    );
    register(server, tenant, table, fields, Some(layout)).await
}

/// Inspects every promoted Iceberg compacted data file of `table` and returns
/// each file's decoded sorted front-coded `DictLayout` values for `col_name`.
///
/// # Errors
///
/// Returns catalog, file-IO, or Vortex `DictLayout` inspection errors.
async fn inspect_promoted_vortex_dicts(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
    col_name: &str,
) -> Result<Vec<Vec<Option<String>>>, JourneyError> {
    let catalog = server
        .state()
        .bifrost_catalog()
        .ok_or("server missing Bifrost catalog")?
        .iceberg_catalog();
    let binding =
        TenantTableBinding::resolve((tenant, TableRef::new(BifrostNamespace::Bifrost, table)))?;
    let promoted = catalog.load_table(&binding.table_ident()).await?;
    let mut tasks = promoted.scan().select_all().build()?.plan_files().await?;
    let mut dicts = Vec::new();
    while let Some(task) = tasks.try_next().await? {
        let bytes = promoted
            .file_io()
            .new_input(&task.data_file_path)?
            .read()
            .await?;
        let values = inspect_persisted_vortex_dict_values(&bytes, col_name)
            .await
            .map_err(JourneyError::from)?;
        dicts.push(values);
    }
    Ok(dicts)
}

/// Sums every `oracle_query_profile_count_total` counter sample in `delta`
/// whose `event` label equals `metric_name` or ends with `.<metric_name>`.
fn profile_count_metric(delta: &BifrostTelemetryDelta, metric_name: &str) -> f64 {
    let suffix = format!(".{metric_name}");
    delta
        .metrics
        .iter()
        .filter(|sample| {
            sample.family == "oracle_query_profile_count_total"
                && sample.kind == BifrostMetricKind::Counter
                && sample
                    .labels
                    .get("event")
                    .is_some_and(|event| event == metric_name || event.ends_with(&suffix))
        })
        .map(|sample| sample.value)
        .sum()
}

/// Runs one SQL query through the public SDK and returns `(query_class, batches)`.
///
/// # Errors
///
/// Returns any SDK, transport, or missing-terminal error.
async fn run_ordered_limit_query(
    client: &WyrdClient,
    sql: &str,
) -> Result<(QueryClass, Vec<RecordBatch>), JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(30_000),
            row_limit: None,
            profile: false,
        })
        .await?;
    let mut batches = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        if batch.num_rows() > 0 {
            batches.push(batch);
        }
    }
    let terminal = stream.terminal().ok_or("query terminal missing")?;
    Ok((terminal.query_class, batches))
}

/// Collects all `Int64` values from column 0 across `batches`.
///
/// # Errors
///
/// Returns an error if column 0 is not `Int64`.
fn collect_ids(batches: &[RecordBatch]) -> Result<Vec<i64>, JourneyError> {
    let mut out = Vec::new();
    for batch in batches {
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("column 0 must be Int64")?;
        for row in 0..batch.num_rows() {
            out.push(col.value(row));
        }
    }
    Ok(out)
}

/// Collects `(String, i64)` group-count pairs from `batches`.
///
/// # Errors
///
/// Returns an error if column 0 is not `Utf8` or column 1 is not `Int64`.
fn collect_group_counts(batches: &[RecordBatch]) -> Result<Vec<(String, i64)>, JourneyError> {
    let mut out = Vec::new();
    for batch in batches {
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or("column 0 must be Utf8")?;
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("column 1 must be Int64")?;
        for row in 0..batch.num_rows() {
            out.push((keys.value(row).to_owned(), counts.value(row)));
        }
    }
    Ok(out)
}

/// Tier-1 Acceptance 3.6 journey: ordered row Top-K with late payload gather
/// across overlapping independently sorted Option-A parts, plus `LIMIT 0` and
/// null-ordering verification.
///
/// # Panics
///
/// Panics if ordered IDs, `LIMIT 0`, null-order output, or REQ-011 late payload
/// gather bounds fail.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn ordered_topk_late_payload_gather_across_overlapping_parts_and_null_order() {
    prove_ordered_topk_overlapping_parts()
        .await
        .expect("ordered Top-K overlapping Option-A parts journey holds");
}

/// Drives [`ordered_topk_late_payload_gather_across_overlapping_parts_and_null_order`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_ordered_topk_overlapping_parts() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("ordered_topk_overlap");
    let fqn = format!("bifrost.bifrost.{table}");
    register_sorted_ordered_limit_table(server, tenant, &table).await?;
    let rw = writer(server, "ordered-topk-overlap-writer").await?;
    let schema = ordered_limit_schema();

    // Part 1: leading-key range ["a", "d"] plus filtered-out NULL keys.
    let mut part1 = vec![
        ordered_limit_row(Some("a"), Some(0), 99, false),
        ordered_limit_row(Some("a"), Some(4), 40, true),
        ordered_limit_row(Some("a"), Some(3), 30, true),
        ordered_limit_row(None, Some(2), 902, false),
        ordered_limit_row(None, Some(1), 901, false),
    ];
    for i in 0..200_i64 {
        part1.push(ordered_limit_row(Some("c"), Some(1 + i), 10_000 + i, true));
        part1.push(ordered_limit_row(Some("d"), Some(1 + i), 20_000 + i, true));
    }
    rw.write(&fqn, &schema, part1).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;

    // Part 2: overlapping leading-key range ["a", "e"].
    let mut part2 = vec![
        ordered_limit_row(Some("a"), Some(1), 11, true),
        ordered_limit_row(Some("a"), Some(2), 20, true),
        ordered_limit_row(Some("b"), Some(1), 10, true),
    ];
    for i in 0..200_i64 {
        part2.push(ordered_limit_row(Some("b"), Some(2 + i), 30_000 + i, true));
        part2.push(ordered_limit_row(Some("e"), Some(1 + i), 40_000 + i, true));
    }
    rw.write(&fqn, &schema, part2).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let telemetry = cluster.telemetry();

    // 1. Primary Acceptance 3.6 query: ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1.
    let topk_cp = telemetry.checkpoint()?;
    let sql = format!(
        "SELECT id FROM {fqn} WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1"
    );
    let (_class, batches) = run_ordered_limit_query(rw.client(), &sql).await?;
    let ids = collect_ids(&batches)?;
    assert_eq!(
        ids,
        vec![20, 30],
        "overlapping Option-A sorted parts must return exact ordered payload IDs [20, 30]"
    );

    wait_for_spans(telemetry, &topk_cp, &["bifrost.oracle.stream"]).await?;
    let topk_delta = telemetry.delta_since(&topk_cp)?;
    assert_eq!(
        metric_value(
            &topk_delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "ordered Top-K query must emit one QueryProfile"
    );
    let gathered = profile_count_metric(&topk_delta, TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert!(
        gathered > 0.0 && gathered <= 3.0,
        "ordered Top-K late gather must report 0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 3, got {gathered}"
    );

    // 2. LIMIT 0: zero rows returned and zero payload rows gathered.
    let zero_cp = telemetry.checkpoint()?;
    let zero_sql =
        format!("SELECT id FROM {fqn} WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 0");
    let (_class, zero_batches) = run_ordered_limit_query(rw.client(), &zero_sql).await?;
    assert!(
        collect_ids(&zero_batches)?.is_empty(),
        "LIMIT 0 must return zero rows"
    );
    wait_for_spans(telemetry, &zero_cp, &["bifrost.oracle.stream"]).await?;
    let zero_delta = telemetry.delta_since(&zero_cp)?;
    assert_eq!(
        profile_count_metric(&zero_delta, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        0.0,
        "LIMIT 0 must gather zero payload rows"
    );

    // 3. Null order: ORDER BY key ASC NULLS FIRST, secondary ASC LIMIT 2.
    let nulls_cp = telemetry.checkpoint()?;
    let nulls_sql =
        format!("SELECT id FROM {fqn} ORDER BY key ASC NULLS FIRST, secondary ASC LIMIT 2");
    let (_class, nulls_batches) = run_ordered_limit_query(rw.client(), &nulls_sql).await?;
    assert_eq!(
        collect_ids(&nulls_batches)?,
        vec![901, 902],
        "ASC NULLS FIRST must surface NULL-key rows ordered by secondary ASC"
    );
    wait_for_spans(telemetry, &nulls_cp, &["bifrost.oracle.stream"]).await?;
    let nulls_delta = telemetry.delta_since(&nulls_cp)?;
    let nulls_gathered = profile_count_metric(&nulls_delta, TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert!(
        nulls_gathered > 0.0 && nulls_gathered <= 2.0,
        "NULLS FIRST Top-2 must report 0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 2, got {nulls_gathered}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.6 journey: single compacted file sorted on leading `key`
/// alone spanning two 8,192-row granules with repeated leading `"a"` values and
/// late payload gather bounded to `<= 3`.
///
/// # Panics
///
/// Panics if ordered IDs or REQ-011 late payload gather bounds fail.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn ordered_topk_single_file_multi_span_late_gather() {
    prove_ordered_topk_single_file_multi_span()
        .await
        .expect("ordered Top-K single-file multi-span journey holds");
}

/// Drives [`ordered_topk_single_file_multi_span_late_gather`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_ordered_topk_single_file_multi_span() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("ordered_topk_spans");
    let fqn = format!("bifrost.bifrost.{table}");
    register_sorted_ordered_limit_table(server, tenant, &table).await?;
    let rw = writer(server, "ordered-topk-spans-writer").await?;
    let schema = ordered_limit_schema();

    // Write > 8,192 rows so compaction produces a single file spanning 2+
    // 8,192-row granules sorted on leading `key` ASC alone.
    let mut rows = Vec::with_capacity(10_395);
    rows.push(ordered_limit_row(Some("a"), Some(0), 99, false));
    rows.push(ordered_limit_row(Some("a"), Some(4), 40, true));
    rows.push(ordered_limit_row(Some("a"), Some(3), 30, true));
    for i in 0..8_189_i64 {
        rows.push(ordered_limit_row(
            Some("a"),
            Some(100 + i),
            10_000 + i,
            false,
        ));
    }
    rows.push(ordered_limit_row(Some("a"), Some(1), 11, true));
    rows.push(ordered_limit_row(Some("a"), Some(2), 20, true));
    rows.push(ordered_limit_row(Some("b"), Some(1), 10, true));
    for i in 0..1_100_i64 {
        rows.push(ordered_limit_row(Some("b"), Some(2 + i), 20_000 + i, true));
    }
    for i in 0..1_100_i64 {
        rows.push(ordered_limit_row(Some("c"), Some(1 + i), 30_000 + i, true));
    }

    // Flush two Scribe batches into the same hour partition so Forge's
    // `SmallFiles` policy rewrites them through `VortexFormatWriterFactory`
    // (`two_layer_compact: true`) into one sorted multi-span Vortex file with a
    // real sorted front-coded `DictLayout` on `key`.
    let mid = rows.len() / 2;
    for chunk in rows[..mid].chunks(2_000) {
        rw.write(&fqn, &schema, chunk.to_vec()).await?;
    }
    server.flush_bifrost().await?;
    for chunk in rows[mid..].chunks(2_000) {
        rw.write(&fqn, &schema, chunk.to_vec()).await?;
    }
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    await_rewrite(
        &cluster,
        server,
        &[(BifrostNamespace::Bifrost, table.as_str())],
    )
    .await?;

    // Inspect the actual persisted compacted Vortex file's DictLayout on `key`
    // before executing the query (reading via Iceberg FileIO so Oracle caches
    // stay cold). Confirm a single compacted file with sorted front-coded
    // U32-code DictLayout ["a", "b", "c"] whose leading code 0 is "a".
    let dicts = inspect_promoted_vortex_dicts(server, tenant, &table, "key").await?;
    assert_eq!(
        dicts.len(),
        1,
        "single-file multi-span fixture must compact into one promoted Vortex file, saw {}",
        dicts.len()
    );
    let non_null_dict: Vec<&str> = dicts[0].iter().filter_map(Option::as_deref).collect();
    assert_eq!(
        non_null_dict,
        vec!["a", "b", "c"],
        "persisted key DictLayout must hold sorted values [\"a\", \"b\", \"c\"], got {:?}",
        dicts[0]
    );
    assert_eq!(
        dicts[0].first().and_then(Option::as_deref),
        Some("a"),
        "leading dictionary code 0 must be \"a\", got {:?}",
        dicts[0]
    );

    cluster.refresh_oracle_snapshots().await?;

    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;
    let sql = format!(
        "SELECT id FROM {fqn} WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1"
    );
    let (_class, batches) = run_ordered_limit_query(rw.client(), &sql).await?;
    assert_eq!(
        collect_ids(&batches)?,
        vec![20, 30],
        "single-file multi-span Top-K must return exact payload IDs [20, 30]"
    );

    wait_for_spans(telemetry, &cp, &["bifrost.oracle.stream"]).await?;
    let delta = telemetry.delta_since(&cp)?;
    let gathered = profile_count_metric(&delta, TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert!(
        gathered > 0.0 && gathered <= 3.0,
        "single-file multi-span late gather must report 0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 3, got {gathered}"
    );

    // Post-query verification over the persisted sorted file: confirm 8,194
    // occurrences of leading code 0 ("a") out of 10,395 total rows so "a"
    // repeats across both the earlier 8,192-row granule and the last granule.
    let (_cnt_class, cnt_batches) = run_ordered_limit_query(
        rw.client(),
        &format!("SELECT key, COUNT(*) AS cnt FROM {fqn} GROUP BY key ORDER BY key ASC"),
    )
    .await?;
    let key_counts = collect_group_counts(&cnt_batches)?;
    assert_eq!(
        key_counts,
        vec![
            ("a".to_owned(), 8_194),
            ("b".to_owned(), 1_101),
            ("c".to_owned(), 1_100),
        ],
        "persisted sorted multi-span file must repeat leading code 0 (\"a\") 8,194 times \
         (spanning granule 0 [0..8,192) and granule 1 [8,192..10,395)), got {key_counts:?}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.6 journey: unordered grouped LIMIT completes the chosen
/// candidate group across all contributing files (`("g1", 3)` or `("g2", 3)`,
/// never count 1) and reports `unordered_limit_locked_groups >= 1`.
///
/// # Panics
///
/// Panics if the chosen group count is incomplete or if
/// `unordered_limit_locked_groups` is absent from the settled `QueryProfile`.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn unordered_grouped_limit_completes_locked_group() {
    prove_unordered_grouped_limit()
        .await
        .expect("unordered grouped LIMIT completion journey holds");
}

/// Drives [`unordered_grouped_limit_completes_locked_group`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_unordered_grouped_limit() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("unordered_grouped_limit");
    let fqn = format!("bifrost.bifrost.{table}");
    register_sorted_ordered_limit_table(server, tenant, &table).await?;
    let rw = writer(server, "unordered-grouped-limit-writer").await?;
    let schema = ordered_limit_schema();

    // Early compacted file: 1 row for "g1" and 1 row for "g2".
    rw.write(
        &fqn,
        &schema,
        vec![
            ordered_limit_row(Some("g1"), Some(1), 1, true),
            ordered_limit_row(Some("g2"), Some(1), 2, true),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;

    // Later compacted file: 2 more rows for "g1" and 2 more rows for "g2".
    rw.write(
        &fqn,
        &schema,
        vec![
            ordered_limit_row(Some("g1"), Some(2), 3, true),
            ordered_limit_row(Some("g1"), Some(3), 4, true),
            ordered_limit_row(Some("g2"), Some(2), 5, true),
            ordered_limit_row(Some("g2"), Some(3), 6, true),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;
    let sql = format!("SELECT key, COUNT(*) AS cnt FROM {fqn} GROUP BY key LIMIT 1");
    let (_class, batches) = run_ordered_limit_query(rw.client(), &sql).await?;
    let groups = collect_group_counts(&batches)?;
    assert_eq!(
        groups.len(),
        1,
        "GROUP BY key LIMIT 1 must emit exactly one group, got {groups:?}"
    );
    let (ref key, count) = groups[0];
    assert!(
        (key == "g1" || key == "g2") && count == 3,
        "unordered grouped LIMIT must complete the chosen group to (\"g1\", 3) or (\"g2\", 3) — never count 1; got {groups:?}"
    );

    wait_for_spans(telemetry, &cp, &["bifrost.oracle.stream"]).await?;
    let delta = telemetry.delta_since(&cp)?;
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "unordered grouped LIMIT must emit one QueryProfile"
    );
    let locked = profile_count_metric(&delta, UNORDERED_LIMIT_LOCKED_GROUPS_METRIC);
    assert!(
        locked >= 1.0,
        "unordered grouped LIMIT must report {UNORDERED_LIMIT_LOCKED_GROUPS_METRIC} >= 1, got {locked}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.6 `PeerCluster` follower journey:
///
/// Uses a 5-pod cluster (coordinator + 2 followers + ingest + maintenance) to
/// prove remote follower execution for both:
/// 1. Ordered row Top-K (`ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1`)
///    across two overlapping Forge-compacted sorted Vortex parts with real
///    persisted `DictLayout`s, asserting `QueryClass::Analytical`, exact
///    payload IDs `[20, 30]`, remote follower graph leases + ranged object
///    reads + authorized `ExecuteTask` stages, and bounded late payload gather
///    (`0 < topk_payload_rows_gathered <= 6`).
/// 2. Unordered grouped LIMIT (`GROUP BY key LIMIT 1`) across two
///    Forge-compacted parts on remote followers, asserting
///    `QueryClass::Analytical`, remote follower execution, and exact completed
///    group count `("g1", 3)` or `("g2", 3)` (never incomplete count `1`).
///
/// # Panics
///
/// Panics if follower distribution does not activate, persisted `DictLayout`
/// inspection fails, SQL results diverge, or late payload gather bounds fail.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn ordered_topk_and_unordered_limit_peer_cluster_follower() {
    prove_peer_cluster_follower_ordered_topk_and_unordered_limit()
        .await
        .expect("ordered Top-K and unordered grouped LIMIT PeerCluster follower journey holds");
}

/// Drives [`ordered_topk_and_unordered_limit_peer_cluster_follower`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, remote-work, or telemetry errors.
async fn prove_peer_cluster_follower_ordered_topk_and_unordered_limit() -> Result<(), JourneyError>
{
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::for_targets(&[
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostIngest,
            ServerTarget::BifrostMaintenance,
        ]),
    )
    .await?;
    let tenant = cluster.data_tenant_id();
    let ingest = cluster.server(PEER_SCRIBE).ok_or("missing ingest pod")?;
    let coordinator = cluster
        .server(COORDINATOR)
        .ok_or("missing coordinator pod")?;
    let rw = writer_for_tenant(ingest, tenant, "ordered-limit-peer-writer").await?;
    let query_client = client(coordinator, "ordered-limit-peer-caller").await?;
    let schema = ordered_limit_schema();
    let telemetry = cluster.telemetry();

    // 1. Distributed ordered row Top-K across two overlapping sorted parts.
    let topk_table = unique_table("ordered_topk_peer");
    let topk_fqn = format!("bifrost.bifrost.{topk_table}");
    register_sorted_ordered_limit_table(ingest, tenant, &topk_table).await?;

    // Part 1 (hour 00): flush 2 Scribe batches so Forge rewrites them into one
    // sorted two-layer compacted Vortex file with DictLayout ["a", "c", "d"].
    let mut part1 = vec![
        ordered_limit_row_at("2026-10-06T00:00:01Z", Some("a"), Some(0), 99, false),
        ordered_limit_row_at("2026-10-06T00:00:01Z", Some("a"), Some(4), 40, true),
        ordered_limit_row_at("2026-10-06T00:00:01Z", Some("a"), Some(3), 30, true),
    ];
    for i in 0..200_i64 {
        part1.push(ordered_limit_row_at(
            "2026-10-06T00:00:01Z",
            Some("c"),
            Some(1 + i),
            10_000 + i,
            true,
        ));
        part1.push(ordered_limit_row_at(
            "2026-10-06T00:00:01Z",
            Some("d"),
            Some(1 + i),
            20_000 + i,
            true,
        ));
    }
    let part1_mid = part1.len() / 2;
    rw.write(&topk_fqn, &schema, part1[..part1_mid].to_vec())
        .await?;
    ingest.flush_bifrost().await?;
    rw.write(&topk_fqn, &schema, part1[part1_mid..].to_vec())
        .await?;
    ingest.flush_bifrost().await?;

    // Part 2 (hour 01): distinct hour partition with 2 Scribe batches so Forge
    // rewrites them into a second sorted two-layer compacted Vortex file with
    // DictLayout ["a", "b", "e"] without merging across partitions.
    let mut part2 = vec![
        ordered_limit_row_at("2026-10-06T01:00:01Z", Some("a"), Some(1), 11, true),
        ordered_limit_row_at("2026-10-06T01:00:01Z", Some("a"), Some(2), 20, true),
        ordered_limit_row_at("2026-10-06T01:00:01Z", Some("b"), Some(1), 10, true),
    ];
    for i in 0..200_i64 {
        part2.push(ordered_limit_row_at(
            "2026-10-06T01:00:01Z",
            Some("b"),
            Some(2 + i),
            30_000 + i,
            true,
        ));
        part2.push(ordered_limit_row_at(
            "2026-10-06T01:00:01Z",
            Some("e"),
            Some(1 + i),
            40_000 + i,
            true,
        ));
    }
    let part2_mid = part2.len() / 2;
    rw.write(&topk_fqn, &schema, part2[..part2_mid].to_vec())
        .await?;
    ingest.flush_bifrost().await?;
    rw.write(&topk_fqn, &schema, part2[part2_mid..].to_vec())
        .await?;
    ingest.flush_bifrost().await?;

    compact_sealed_batch(&cluster, tenant, &topk_table, 4).await?;
    await_rewrite(
        &cluster,
        ingest,
        &[(BifrostNamespace::Bifrost, topk_table.as_str())],
    )
    .await?;

    let dicts = inspect_promoted_vortex_dicts(ingest, tenant, &topk_table, "key").await?;
    assert_eq!(
        dicts.len(),
        2,
        "peer ordered Top-K fixture must compact into two promoted DictLayout files, saw {}",
        dicts.len()
    );
    cluster.refresh_oracle_snapshots().await?;

    let topk_leases_before: Vec<u64> = PEER_FOLLOWERS
        .iter()
        .map(|&idx| {
            let server = cluster.server(idx).ok_or("missing follower pod")?;
            Ok(server
                .state()
                .bifrost_query()
                .map_or((0, 0), |oracle| oracle.engine().graph_lease_counts())
                .0)
        })
        .collect::<Result<_, JourneyError>>()?;
    let topk_reads_before: Vec<usize> = PEER_FOLLOWERS
        .iter()
        .map(|&idx| {
            let server = cluster.server(idx).ok_or("missing follower pod")?;
            Ok(server.object_reads_for_test().ranged_reads())
        })
        .collect::<Result<_, JourneyError>>()?;
    let topk_polls_before = wyrd_server::grpc::peer_body_polls();
    let topk_cp = telemetry.checkpoint()?;

    let topk_sql = format!(
        "SELECT id FROM {topk_fqn} WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1"
    );
    let (topk_class, topk_batches) = run_ordered_limit_query(&query_client, &topk_sql).await?;
    assert_eq!(
        topk_class,
        QueryClass::Analytical,
        "two-part ordered Top-K in PeerCluster must distribute as Analytical"
    );
    assert_eq!(
        collect_ids(&topk_batches)?,
        vec![20, 30],
        "distributed ordered Top-K across overlapping sorted parts must return [20, 30]"
    );

    for (offset, &idx) in PEER_FOLLOWERS.iter().enumerate() {
        let server = cluster.server(idx).ok_or("missing follower pod")?;
        let activated = server
            .state()
            .bifrost_query()
            .map_or((0, 0), |oracle| oracle.engine().graph_lease_counts())
            .0;
        assert!(
            activated > topk_leases_before[offset],
            "follower {idx} must execute a remote graph lease for ordered Top-K \
             (was {}, now {activated})",
            topk_leases_before[offset]
        );
        let reads_after = server.object_reads_for_test().ranged_reads();
        assert!(
            reads_after > topk_reads_before[offset],
            "follower {idx} must perform ranged object reads for ordered Top-K \
             (was {}, now {reads_after})",
            topk_reads_before[offset]
        );
    }
    assert!(
        wyrd_server::grpc::peer_body_polls() > topk_polls_before,
        "peer body polls must advance on distributed ordered Top-K"
    );

    wait_for_spans(
        telemetry,
        &topk_cp,
        &[
            "bifrost.gate.query.stream",
            "bifrost.oracle.stream",
            "bifrost.oracle.analytical.stage",
        ],
    )
    .await?;
    let topk_delta = telemetry.delta_since(&topk_cp)?;
    assert_eq!(
        metric_value(
            &topk_delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "distributed ordered Top-K must emit one settled leader QueryProfile"
    );
    for &idx in &PEER_FOLLOWERS {
        let expected_node = uuid::Uuid::from_u128(idx as u128 + 1).to_string();
        let executed_stage = topk_delta.spans.iter().any(|span| {
            span.name == "bifrost.oracle.analytical.stage"
                && span.attributes.get("node_id").map(String::as_str)
                    == Some(expected_node.as_str())
                && span.attributes.get("operation").map(String::as_str) == Some("execute_task")
                && span.attributes.get("outcome").map(String::as_str) == Some("authorized")
        });
        assert!(
            executed_stage,
            "follower {idx} ({expected_node}) must execute an authorized ExecuteTask stage for ordered Top-K"
        );
    }
    let gathered = profile_count_metric(&topk_delta, TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert!(
        gathered > 0.0 && gathered <= 6.0,
        "distributed ordered Top-K across 2 followers must bound late payload gather \
         (0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 6, far below 800+ surviving rows), got {gathered}"
    );

    // 2. Distributed unordered grouped LIMIT across two compacted parts.
    let limit_table = unique_table("unordered_limit_peer");
    let limit_fqn = format!("bifrost.bifrost.{limit_table}");
    register_sorted_ordered_limit_table(ingest, tenant, &limit_table).await?;

    rw.write(
        &limit_fqn,
        &schema,
        vec![
            ordered_limit_row_at("2026-10-06T00:00:01Z", Some("g1"), Some(1), 1, true),
            ordered_limit_row_at("2026-10-06T00:00:01Z", Some("g2"), Some(1), 2, true),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &limit_table, 1).await?;

    rw.write(
        &limit_fqn,
        &schema,
        vec![
            ordered_limit_row_at("2026-10-06T01:00:01Z", Some("g1"), Some(2), 3, true),
            ordered_limit_row_at("2026-10-06T01:00:01Z", Some("g1"), Some(3), 4, true),
            ordered_limit_row_at("2026-10-06T01:00:01Z", Some("g2"), Some(2), 5, true),
            ordered_limit_row_at("2026-10-06T01:00:01Z", Some("g2"), Some(3), 6, true),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &limit_table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let lim_leases_before: Vec<u64> = PEER_FOLLOWERS
        .iter()
        .map(|&idx| {
            let server = cluster.server(idx).ok_or("missing follower pod")?;
            Ok(server
                .state()
                .bifrost_query()
                .map_or((0, 0), |oracle| oracle.engine().graph_lease_counts())
                .0)
        })
        .collect::<Result<_, JourneyError>>()?;
    let lim_reads_before: Vec<usize> = PEER_FOLLOWERS
        .iter()
        .map(|&idx| {
            let server = cluster.server(idx).ok_or("missing follower pod")?;
            Ok(server.object_reads_for_test().ranged_reads())
        })
        .collect::<Result<_, JourneyError>>()?;
    let lim_polls_before = wyrd_server::grpc::peer_body_polls();
    let lim_cp = telemetry.checkpoint()?;

    let lim_sql = format!("SELECT key, COUNT(*) AS cnt FROM {limit_fqn} GROUP BY key LIMIT 1");
    let (lim_class, lim_batches) = run_ordered_limit_query(&query_client, &lim_sql).await?;
    assert_eq!(
        lim_class,
        QueryClass::Analytical,
        "two-part unordered grouped LIMIT in PeerCluster must distribute as Analytical"
    );
    let groups = collect_group_counts(&lim_batches)?;
    assert_eq!(
        groups.len(),
        1,
        "distributed GROUP BY key LIMIT 1 must return one group, got {groups:?}"
    );
    let (ref key, count) = groups[0];
    assert!(
        (key == "g1" || key == "g2") && count == 3,
        "distributed unordered grouped LIMIT must complete the chosen group across followers \
         to (\"g1\", 3) or (\"g2\", 3) — never count 1; got {groups:?}"
    );

    for (offset, &idx) in PEER_FOLLOWERS.iter().enumerate() {
        let server = cluster.server(idx).ok_or("missing follower pod")?;
        let activated = server
            .state()
            .bifrost_query()
            .map_or((0, 0), |oracle| oracle.engine().graph_lease_counts())
            .0;
        assert!(
            activated > lim_leases_before[offset],
            "follower {idx} must execute a remote graph lease for unordered grouped LIMIT \
             (was {}, now {activated})",
            lim_leases_before[offset]
        );
        let reads_after = server.object_reads_for_test().ranged_reads();
        assert!(
            reads_after > lim_reads_before[offset],
            "follower {idx} must perform ranged object reads for unordered grouped LIMIT \
             (was {}, now {reads_after})",
            lim_reads_before[offset]
        );
    }
    assert!(
        wyrd_server::grpc::peer_body_polls() > lim_polls_before,
        "peer body polls must advance on distributed unordered grouped LIMIT"
    );

    wait_for_spans(
        telemetry,
        &lim_cp,
        &["bifrost.gate.query.stream", "bifrost.oracle.stream"],
    )
    .await?;
    let lim_delta = telemetry.delta_since(&lim_cp)?;
    assert_eq!(
        metric_value(
            &lim_delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "distributed unordered grouped LIMIT must emit one settled leader QueryProfile"
    );

    cluster.shutdown().await?;
    Ok(())
}
