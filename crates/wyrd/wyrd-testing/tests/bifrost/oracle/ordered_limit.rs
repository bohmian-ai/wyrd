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
use wyrd_client::WyrdClient;
use wyrd_spec::vala::api::{
    BifrostQueryRequest, NullOrderWire, QueryClass, SortDirectionWire, SortKeyWire,
};
use wyrd_testing::bifrost::telemetry::{BifrostMetricKind, BifrostTelemetryDelta};
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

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

/// Encodes one deterministic JSON row for [`ordered_limit_schema`].
fn ordered_limit_row(key: Option<&str>, secondary: Option<i64>, id: i64, keep: bool) -> Vec<u8> {
    serde_json::json!({
        "event_time": "2026-10-06T00:00:01Z",
        "key": key,
        "secondary": secondary,
        "id": id,
        "keep": keep,
    })
    .to_string()
    .into_bytes()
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

    for chunk in rows.chunks(2_000) {
        rw.write(&fqn, &schema, chunk.to_vec()).await?;
    }
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;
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
